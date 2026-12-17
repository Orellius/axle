//! `act`: a batch of steps against one window, in one request.
//!
//! Before every step that names an element, the window is walked again and the target is
//! resolved on that fresh walk: an index by its fingerprint (unique match only), a query by
//! text/role/id (unique unless `nth`), a point by hit-testing. Input follows the spike order:
//! AX action or attribute -> focus + keys to the pid -> foreground click (one `Foreground` per
//! batch, so the user's front app and cursor come back once, at the end). An AX observer
//! registered before the first step gives the settle wait between steps and after the batch.
//! The batch stops at the first failed step; the settle and the snapshot still run.

mod context;
mod resolve;
mod steps;
mod verify;

use std::time::{Duration, Instant};

use axle_core::execution::{ExecutionPolicyLock, ExecutionState, ExecutionStateMachine};
use axle_core::integrity::{
    BatchFence, BatchIntegrity, BatchOutcome, InterruptedStep, StepEffect, StepPhase,
};
use axle_core::policy::Gate;
use axle_core::{Node, Resolved};
use axle_proto::{codes, ActParams, ActResult as ProtoActResult, RpcError, Settle, Step, StepResult};
use serde_json::{json, Value};

use crate::ax::{self, Ax, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES};
use crate::bg_input::BgInputError;
use crate::observe::Observer;
use crate::prompt::Answer;
use crate::stop;
use crate::{drawn, logf, policy};

use context::BatchContext;
use steps::{
    action, click, drag, focus, key, menu_path, paste, press, raise, read, scroll, select_text,
    set_value, type_text, wait_for, wait_for_change, wait_for_text,
};
use verify::{
    collect_step_probe, finalize_verifications, focus_probe, inter_step_settle_spec, is_passive_step,
    popup_ids, window_ids, FinalizeBatch, PreStepSnap, StepProbe,
};

const AX_ERR_ACTION_UNSUPPORTED: i32 = -25206;
const WAIT_CAP_MS: u64 = 30_000;

fn secs(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

pub struct Fail(pub RpcError);

fn fail(code: i32, msg: impl Into<String>) -> Fail {
    Fail(RpcError {
        code,
        message: msg.into(),
        data: None,
    })
}
fn fail_data(code: i32, msg: impl Into<String>, data: Value) -> Fail {
    Fail(RpcError {
        code,
        message: msg.into(),
        data: Some(data),
    })
}

fn user_active_fail(idle_secs: f64, threshold_secs: f64, reason: &str) -> Fail {
    fail_data(
        codes::POLICY,
        format!("refused foreground fallback: user is active (last input {idle_secs:.1}s ago, requires >= {threshold_secs:.1}s idle; {reason}); retry when idle"),
        json!({ "reason": "user_active", "idle_secs": idle_secs, "threshold_secs": threshold_secs }),
    )
}

fn bg_err_to_fail(e: BgInputError) -> Fail {
    match e {
        BgInputError::UserActive {
            idle_secs,
            threshold_secs,
            reason,
        } => user_active_fail(idle_secs, threshold_secs, &reason),
        BgInputError::RequiresForeground { reason } => fail_data(
            codes::POLICY,
            format!("requires_foreground: {reason}"),
            json!({ "reason": "requires_foreground", "detail": reason }),
        ),
        BgInputError::PhysicalModifierConflict(c) => fail_data(
            codes::POLICY,
            c.to_string(),
            json!({
                "reason": "physical_modifier_conflict",
                "modifiers": c.modifiers,
                "buttons": c.buttons,
            }),
        ),
        BgInputError::Stopped(m) => stopped_fail(m),
        BgInputError::Refused(m) => fail(codes::POLICY, m),
        BgInputError::InvalidInput(m) => fail(codes::INVALID_PARAMS, m),
        other => fail(codes::ACTION_FAILED, other.to_string()),
    }
}

type ActResult<T> = Result<T, Fail>;

#[derive(Default)]
struct Done {
    method: Option<String>,
    index: Option<usize>,
    resolved: Option<Resolved>,
    note: String,
    text: Option<String>,
    verification: Option<axle_proto::StepVerification>,
}

fn done(method: &str) -> Done {
    Done {
        method: Some(method.into()),
        ..Default::default()
    }
}

fn stopped_fail(detail: String) -> Fail {
    let how = if stop::esc_available() {
        "Esc or `axle stop`"
    } else {
        "`axle stop`"
    };
    fail(
        codes::STOPPED,
        format!("stopped by the user ({how}): {detail}; the rest of the batch did not run"),
    )
}

fn run_step(c: &mut BatchContext, s: &Step) -> ActResult<Done> {
    match s {
        Step::Press { target, front } => press(c, target, *front),
        Step::Click {
            target,
            button,
            count,
            modifiers,
            hold_ms,
        } => click(c, target, *button, *count, modifiers, *hold_ms),
        Step::Drag {
            path,
            modifiers,
            duration_ms,
            to_app,
            to_window,
        } => drag(
            c,
            path,
            modifiers,
            *duration_ms,
            to_app.as_deref(),
            to_window.as_ref(),
        ),
        Step::SetValue { target, value } => set_value(c, target, value),
        Step::SelectText {
            target,
            text,
            occurrence,
            caret,
        } => select_text(c, target, text, *occurrence, *caret),
        Step::Action { target, name } => action(c, target, name),
        Step::Focus { target } => focus(c, target),
        Step::Scroll {
            target,
            direction,
            pages,
        } => scroll(
            c,
            target.as_ref(),
            *direction,
            pages.unwrap_or(1.0).clamp(0.05, 50.0),
        ),
        Step::Key { chord, repeat, front } => key(c, chord, *repeat, *front),
        Step::Type { text, target } => type_text(c, text, target.as_ref()),
        Step::Paste { text, target } => paste(c, text, target.as_ref()),
        Step::Menu { path } => menu_path(c, path),
        Step::WaitFor {
            query,
            text: Some(tt),
            gone,
            timeout_ms,
        } => {
            let _ = query;
            wait_for_text(c, tt, *gone, *timeout_ms)
        }
        Step::WaitFor {
            query,
            text: None,
            gone,
            timeout_ms,
        } => wait_for(c, query, *gone, *timeout_ms),
        Step::WaitForChange { watch, timeout_ms } => wait_for_change(c, watch, *timeout_ms),
        Step::Read { target, tail, head } => read(c, target, *tail, *head),
        Step::Wait { ms } => {
            let t = Instant::now();
            c.pump(Duration::from_millis((*ms).min(WAIT_CAP_MS)));
            if stop::stopped() {
                return Err(stopped_fail(format!(
                    "after {} of {ms} ms",
                    t.elapsed().as_millis()
                )));
            }
            Ok(done("wait"))
        }
        Step::Raise { stay } => raise(c, *stay),
    }
}

/// What the log keeps of a step: never typed or pasted text, only its length.
fn log_detail(s: &Step) -> String {
    match s {
        Step::Type { text, .. } | Step::Paste { text, .. } => format!("{} chars", text.chars().count()),
        Step::SetValue { value, .. } => format!("value of {} chars", value.chars().count()),
        Step::Key { chord, repeat, front } => {
            format!("{chord} x{repeat}{}", if *front { " front" } else { "" })
        }
        Step::Menu { path } => path.join(" > "),
        Step::Action { name, .. } => name.clone(),
        Step::WaitForChange { watch, .. } => watch.log_safe_description(),
        _ => String::new(),
    }
}

pub fn act(p: &ActParams) -> Result<ProtoActResult, RpcError> {
    let total = Instant::now();
    if !crate::shutdown::can_start_act_batch(crate::shutdown::is_shutting_down()) {
        return Err(RpcError {
            code: codes::STOPPED,
            message: "Axle is shutting down; nothing ran".into(),
            data: None,
        });
    }
    let host_lock = ExecutionPolicyLock::new(crate::prefs::execution_policy());
    let policy_lock = host_lock.derive_child(p.execution_policy).map_err(|e| RpcError {
        code: codes::POLICY,
        message: e.to_string(),
        data: Some(json!({
            "reason": "policy_escalation",
            "locked": e.locked.as_str(),
            "requested": e.requested.as_str(),
        })),
    })?;
    let mut exec_state = ExecutionStateMachine::new(policy_lock);
    let _ = exec_state.transition(ExecutionState::Preflight);
    let experimental_skylight = crate::prefs::experimental_skylight_enabled();
    crate::server::denied_first(&p.target)?;
    let (info, ae, win) =
        ax::pick(&p.target, &p.window).map_err(|f| crate::server::ax_fail(f, &p.target))?;
    policy::check_observe(&info).map_err(|m| RpcError {
        code: codes::POLICY,
        message: m,
        data: None,
    })?;
    // Nothing acts while Axle's grant prompt is on screen (axle must never answer it).
    if crate::prompt::showing() {
        return Err(RpcError {
            code: codes::POLICY,
            message:
                "a grant prompt from Axle is on screen; nothing ran (try again once it is answered)"
                    .into(),
            data: None,
        });
    }
    if !crate::shutdown::can_start_act_batch(crate::shutdown::is_shutting_down()) {
        return Err(RpcError {
            code: codes::STOPPED,
            message: "Axle is shutting down; nothing ran".into(),
            data: None,
        });
    }
    // Pre-flight: check policy and show any interactive grant prompt BEFORE acquiring ACT_LOCK
    // so a 90s prompt never blocks unrelated batches.
    if let Some((k, need)) = policy::batch_needs(&p.steps) {
        let (mode, why) = policy::decide(&info);
        let refuse = |tail: String| RpcError {
            code: codes::POLICY,
            message: format!(
                "policy: {} is in {} mode ({why}); step {} `{}` needs {}; {tail}; nothing ran",
                info.name,
                mode.as_str(),
                k + 1,
                p.steps[k].op(),
                need.as_str()
            ),
            data: None,
        };
        match crate::prompt::gate(&info, mode, need, p.prompt_timeout_ms) {
            Gate::Run => {}
            Gate::Refuse(r) => return Err(refuse(r)),
            Gate::Prompt { timeout_ms } => match crate::prompt::ask(&info, mode, need, &why, timeout_ms)
            {
                Answer::Session | Answer::Always => {}
                Answer::Deny => return Err(refuse("the user denied it in Axle's prompt".into())),
                Answer::Timeout => {
                    return Err(refuse(format!(
                        "no one answered Axle's prompt within {}",
                        secs(timeout_ms)
                    )))
                }
            },
        }
    }
    // Re-check after prompt: nothing acts while Axle's grant prompt is on screen.
    if crate::prompt::showing() {
        return Err(RpcError {
            code: codes::POLICY,
            message:
                "a grant prompt from Axle is on screen; nothing ran (try again once it is answered)"
                    .into(),
            data: None,
        });
    }
    // One batch at a time: two would fight over the front app and the cursor.
    let _one = match stop::ACT_LOCK.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err(RpcError {
                code: codes::ACTION_FAILED,
                message: "another act batch is running; nothing ran".into(),
                data: None,
            });
        }
    };
    if !crate::shutdown::can_start_act_batch(crate::shutdown::is_shutting_down()) {
        return Err(RpcError {
            code: codes::STOPPED,
            message: "Axle is shutting down; nothing ran".into(),
            data: None,
        });
    }
    // The overlay and the Esc kill switch, for the length of the batch (dropped last).
    let _batch = stop::Batch::begin(&info.name);
    let _policy_guard = crate::capture::BatchPolicyGuard::enter(policy_lock.policy());
    ax::warm(&ae, &win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH);
    // Windows that existed before the batch: the snapshot follows focus only to a new one.
    let before: Vec<u32> = ax::children_of(ae.0, "AXWindows")
        .iter()
        .map(ax::window_id)
        .collect();
    let obs = Observer::new(info.pid);
    let _ = exec_state.transition(ExecutionState::BackgroundExecuting);
    let mut c = BatchContext {
        info,
        ae,
        win,
        fg: None,
        obs,
        notes: Default::default(),
        policy_lock,
        exec_state,
        experimental_skylight,
    };
    // Pixels: only for windows with custom-drawn regions (decision 0003 §5).
    // Reuse the initial walk as the pre-step AX baseline for verification.
    let needs_verify_walk = p.steps.iter().any(|s| !is_passive_step(s));
    let mut prev_root: Option<Node> = None;
    let mut has_custom_ui = false;
    let baseline = if ax::grants().screen_recording {
        let w = ax::walk(&c.ae, &c.win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH);
        let regions = axle_core::custom::custom_regions(&w.root);
        has_custom_ui = !regions.is_empty();
        prev_root = Some(w.root);
        drawn::begin(ax::window_id(&c.win), c.origin(), &regions)
    } else {
        if needs_verify_walk {
            let w = ax::walk(&c.ae, &c.win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH);
            has_custom_ui = !axle_core::custom::custom_regions(&w.root).is_empty();
            prev_root = Some(w.root);
        }
        None
    };
    let mut results = Vec::new();
    let mut probes: Vec<Option<StepProbe>> = Vec::with_capacity(p.steps.len());
    let mut stopped_at = None;
    let mut interrupted_step: Option<InterruptedStep> = None;
    let mut outcome = BatchOutcome::Completed;
    let watch_fg = c.policy().allows_foreground();
    let mut fence = BatchFence::new(stop::input_epochs(), watch_fg, watch_fg);
    let mut last_end = Instant::now();
    let n = p.steps.len();
    for (k, s) in p.steps.iter().enumerate() {
        crate::overlay::set_step_narration(k, n, &crate::overlay::narrate_step(s));
        let paused_stopped = !stop::wait_if_paused();
        let passive_verify = is_passive_step(s);
        // Never hold a transient foreground lease across passive wait/poll steps.
        if passive_verify {
            c.release_transient_foreground();
        }
        let ev0 = c.obs.as_ref().map_or(0, Observer::events);
        let ed0 = c.obs.as_ref().map_or(0, Observer::edits);
        let in_bg0 = !c.front();
        let foc0 = (!passive_verify && !paused_stopped).then(|| focus_probe(&c));
        let wins0 = if !passive_verify && !paused_stopped {
            window_ids(&c.ae)
        } else {
            Vec::new()
        };
        let pops0 = if !passive_verify && !paused_stopped {
            popup_ids(&c)
        } else {
            Vec::new()
        };

        // Unified dispatch_step fence: check monotonic epochs + kill switch before every native step.
        let t = Instant::now();
        let pre_tripped = fence.evaluate(stop::input_epochs());
        let r = if let Some(tripped) = pre_tripped {
            interrupted_step = Some(InterruptedStep::before_dispatch(k, s.op()));
            outcome = BatchOutcome::AbortedBeforeStep;
            Err(fail_data(
                codes::STOPPED,
                format!(
                    "aborted before step {}: {} ({})",
                    k + 1,
                    tripped.as_str(),
                    fence.integrity().as_str()
                ),
                json!({
                    "reason": tripped.as_str(),
                    "integrity": fence.integrity().as_str(),
                    "phase": "preflight",
                    "effect": "not_applied",
                    "retry_safe": false,
                }),
            ))
        } else if paused_stopped || stop::stopped() {
            interrupted_step = Some(InterruptedStep::before_dispatch(k, s.op()));
            outcome = BatchOutcome::AbortedBeforeStep;
            Err(stopped_fail(if paused_stopped {
                "stopped while paused".into()
            } else {
                "this step did not run".into()
            }))
        } else {
            policy::check_step(&c.info, s)
                .map_err(|m| fail(codes::POLICY, m))
                .and_then(|_| run_step(&mut c, s))
        };
        // Re-evaluate sticky fence after step execution to catch mid-step taint or monitor fault.
        let post_tripped = if pre_tripped.is_none() {
            fence.evaluate(stop::input_epochs())
        } else {
            None
        };
        // A stop during the step wins over whatever error it caused (a refused key, a half
        // drag): the caller sees STOPPED.
        let r = match r {
            Err(Fail(e)) if stop::stopped() && e.code != codes::STOPPED => {
                if interrupted_step.is_none() {
                    interrupted_step = Some(InterruptedStep::mid_step(
                        k,
                        s.op(),
                        StepPhase::Dispatched,
                        StepEffect::Unknown,
                    ));
                    outcome = BatchOutcome::AbortedMidStep;
                }
                Err(stopped_fail(e.message))
            }
            Ok(d) if post_tripped.is_some() => {
                let tripped = post_tripped.unwrap();
                interrupted_step = Some(InterruptedStep::mid_step(
                    k,
                    s.op(),
                    StepPhase::Dispatched,
                    StepEffect::Applied,
                ));
                outcome = BatchOutcome::AbortedMidStep;
                let _ = d;
                Err(fail_data(
                    codes::STOPPED,
                    format!(
                        "aborted mid-step {}: {} ({})",
                        k + 1,
                        tripped.as_str(),
                        fence.integrity().as_str()
                    ),
                    json!({
                        "reason": tripped.as_str(),
                        "integrity": fence.integrity().as_str(),
                        "phase": "dispatched",
                        "effect": "applied",
                        "retry_safe": false,
                    }),
                ))
            }
            Err(e) if post_tripped.is_some() => {
                interrupted_step = Some(InterruptedStep::mid_step(
                    k,
                    s.op(),
                    StepPhase::Dispatched,
                    StepEffect::Unknown,
                ));
                outcome = BatchOutcome::AbortedMidStep;
                Err(e)
            }
            Err(e) => {
                if outcome == BatchOutcome::Completed {
                    outcome = BatchOutcome::Failed;
                }
                Err(e)
            }
            Ok(d) => Ok(d),
        };
        let ms = t.elapsed().as_millis() as u64;
        let ok = r.is_ok();
        // What a text target matched goes first in the note.
        let mut matched: Vec<String> = c.notes.borrow_mut().drain(..).collect();
        let res = match r {
            Ok(d) => {
                if !d.note.is_empty() {
                    matched.push(d.note);
                }
                StepResult {
                    op: s.op().into(),
                    ok: true,
                    method: d.method,
                    index: d.index,
                    resolved: d.resolved,
                    note: matched.join("; "),
                    text: d.text,
                    error: None,
                    verification: d.verification,
                    ms,
                }
            }
            Err(Fail(e)) => StepResult {
                op: s.op().into(),
                ok: false,
                method: None,
                index: None,
                resolved: None,
                note: matched.join("; "),
                text: None,
                error: Some(e),
                verification: None,
                ms,
            },
        };
        logf!(
            "act app={} pid={} step={}/{} op={} ok={} method={:?} index={:?} {} {}ms{}",
            c.info.name,
            c.info.pid,
            k + 1,
            n,
            s.op(),
            ok,
            res.method,
            res.index,
            log_detail(s),
            ms,
            res.error
                .as_ref()
                .map(|e| format!(" error={} {}", e.code, e.message))
                .unwrap_or_default()
        );
        results.push(res);
        last_end = Instant::now();
        if !ok {
            probes.push(None);
            stopped_at = Some(k);
            break;
        }
        // Let the UI catch up before the next step resolves its target.
        let passive = matches!(
            s,
            Step::Wait { .. } | Step::WaitFor { .. } | Step::WaitForChange { .. }
        );
        let step_settle = if k + 1 < n && !passive {
            let spec = inter_step_settle_spec(s, results.last().unwrap(), p.settle);
            Some(c.settle(last_end, spec))
        } else {
            None
        };
        let is_last = k + 1 == n;
        let probe = collect_step_probe(
            &c,
            s,
            results.last().unwrap(),
            PreStepSnap {
                ev0,
                ed0,
                in_bg0,
                foc0,
                wins0,
                pops0,
                has_custom_ui,
                passive_verify,
            },
            step_settle.as_ref(),
            &mut prev_root,
            is_last,
        );
        probes.push(Some(probe));
    }
    // Release any foreground lease BEFORE post-batch settle and snapshot walks so focus and the
    // physical cursor return to the user immediately after the last input step.
    let pre_drop_focus = if ax::alive(c.win.0) {
        Some(focus_probe(&c))
    } else {
        None
    };
    drop(c.fg.take());
    // After a stop, no long settle: the user wants control back.
    let settle_spec = if stop::stopped() {
        Settle {
            quiet_ms: 0,
            min_ms: 0,
            cap_ms: 0,
        }
    } else {
        p.settle
    };
    let settle = c.settle(last_end, settle_spec);
    // Windows the batch opened (a new document, a dialog, a panel).
    let new_wins: Vec<Ax> = ax::children_of(c.ae.0, "AXWindows")
        .into_iter()
        .filter(|w| {
            let id = ax::window_id(w);
            id != 0
                && !before.contains(&id)
                && ax::attr_str(w.0, "AXRole").as_deref() == Some("AXWindow")
                && ax::screen_frame(w.0).is_some_and(|f| !f.is_empty())
        })
        .collect();
    let new_windows: Vec<axle_proto::WindowInfo> = new_wins
        .iter()
        .map(|w| axle_proto::WindowInfo {
            title: ax::attr_str(w.0, "AXTitle").unwrap_or_default(),
            frame: ax::screen_frame(w.0).unwrap_or_default(),
            cg_window_id: ax::window_id(w),
        })
        .collect();
    let snapshot = if p.snapshot_after {
        let win = if ax::alive(c.win.0) {
            Some(c.win.clone())
        } else {
            ax::main_window(&c.ae)
        };
        // A window the batch opened that became the app's main or focused window (a new
        // document, even in a background app, where none is focused) takes the snapshot. A
        // window that already existed, or a new panel that is neither, does not.
        let followed = new_wins
            .iter()
            .find(|w| {
                ax::attr_bool(w.0, "AXMain") == Some(true)
                    || ax::attr_bool(w.0, "AXFocused") == Some(true)
            })
            .cloned();
        let win = match (followed, win) {
            (Some(f), Some(w)) if ax::window_id(&f) != ax::window_id(&w) => Some(f),
            (f, w) => w.or(f),
        };
        win.map(|w| {
            let mode = policy::mode_for(&c.info).as_str();
            ax::snapshot_of(
                c.info.clone(),
                &c.ae,
                &w,
                DEFAULT_MAX_NODES,
                DEFAULT_MAX_DEPTH,
                mode,
            )
            .0
        })
    } else {
        None
    };
    // Compared after the focus went back, so before and after are taken in the same state.
    let pixels = baseline.and_then(|b| {
        std::thread::sleep(Duration::from_millis(60));
        drawn::finish(b)
    });
    let popups = if ax::alive(c.win.0) {
        ax::popup_infos(&c.ae, c.info.pid, c.origin())
    } else {
        vec![]
    };
    finalize_verifications(
        &FinalizeBatch {
            ctx: &c,
            prev_root: prev_root.as_ref(),
            pre_drop_focus: pre_drop_focus.as_ref(),
            snapshot: snapshot.as_ref(),
            pixels: pixels.as_ref(),
            settle: &settle,
            new_windows: &new_windows,
            popups: &popups,
        },
        &mut results,
        probes,
    );
    let _ = fence.evaluate(stop::input_epochs());
    let integrity: BatchIntegrity = fence.integrity();
    let test_valid = integrity.is_clean();
    let _ = c.exec_state.transition(if stopped_at.is_none() && test_valid {
        ExecutionState::Completed
    } else {
        ExecutionState::Failed
    });
    Ok(ProtoActResult {
        results,
        stopped_at,
        settle,
        snapshot,
        pixels,
        popups,
        new_windows,
        total_ms: total.elapsed().as_millis() as u64,
        integrity,
        outcome,
        interrupted_step,
        test_valid,
    })
}
