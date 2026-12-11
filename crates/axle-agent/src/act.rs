//! `act`: a batch of steps against one window, in one request.
//!
//! Before every step that names an element, the window is walked again and the target is
//! resolved on that fresh walk: an index by its fingerprint (unique match only), a query by
//! text/role/id (unique unless `nth`), a point by hit-testing. Input follows the spike order:
//! AX action or attribute → focus + keys to the pid → foreground click (one `Foreground` per
//! batch, so the user's front app and cursor come back once, at the end). An AX observer
//! registered before the first step gives the settle wait between steps and after the batch.
//! The batch stops at the first failed step; the settle and the snapshot still run.

use std::time::{Duration, Instant};

use axle_core::execution::{
    check_native_effect, BackgroundBackend, ExecutionPolicy, ExecutionPolicyLock, ExecutionState,
    ExecutionStateMachine, NativeEffect,
};
use axle_core::input::{
    plan_input, point_in_window, FallbackBlock, IdleDecision, InputPolicy, Intent, Method, PointerRoute,
};
use axle_core::integrity::{
    BatchFence, BatchIntegrity, BatchOutcome, InterruptedStep, StepEffect, StepPhase,
};
use axle_core::policy::Gate;
use axle_core::prefs::UseMode;
use axle_core::query::{self, Spec};
use axle_core::serialize::describe;
use axle_core::verify::{classify_step, summarize_diff, ActionKind, StepEvidence, TargetKind};
use axle_core::{flatten, resolve, Node, Resolved};
use axle_proto::{
    codes, ActParams, ActResult, AppInfo, Button, Caret, Direction, Query, RpcError, Settle,
    SettleResult, Step, StepResult, Target, TextTarget, WindowSel,
};
use serde_json::{json, Value};

use crate::ax::{self, Ax, Walk, AX_ERR_CANNOT_COMPLETE, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES};
use crate::bg_input::{
    self, AuthOutcome, BgInputError, BgPostEngine, BgPostReport, BgTarget, SmartPointerOutcome,
};
use crate::input::{self, Foreground};
use crate::observe::Observer;
use crate::prompt::Answer;
use crate::stop;
use crate::{clip, drawn, logf, menu, policy};

const AX_ERR_ACTION_UNSUPPORTED: i32 = -25206;
const WAIT_CAP_MS: u64 = 30_000;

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

type R<T> = Result<T, Fail>;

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

/// A resolved element on a fresh walk.
struct El {
    i: usize,
    el: Ax,
    node: Node,
    resolved: Option<Resolved>,
}

enum Tgt {
    El(Box<El>),
    /// Window points.
    Point(f64, f64),
}

struct Ctx {
    info: AppInfo,
    ae: Ax,
    win: Ax,
    fg: Option<Foreground>,
    obs: Option<Observer>,
    /// What a text target matched at this step (for the step's note).
    notes: std::cell::RefCell<Vec<String>>,
    /// Immutable execution policy locked at batch entry; cannot be upgraded mid-batch.
    policy_lock: ExecutionPolicyLock,
    /// Explicit batch lifecycle state machine, decoupled from `ExecutionPolicy`.
    exec_state: ExecutionStateMachine,
    /// Explicit opt-in flag for `BackgroundBackend::ExperimentalSkyLight`.
    experimental_skylight: bool,
}

impl Ctx {
    fn pid(&self) -> i32 {
        self.info.pid
    }

    fn origin(&self) -> (f64, f64) {
        ax::screen_frame(self.win.0).map_or((0.0, 0.0), |r| (r.x, r.y))
    }

    fn global(&self, x: f64, y: f64) -> (f64, f64) {
        let o = self.origin();
        (o.0 + x, o.1 + y)
    }

    fn fresh(&self) -> R<Walk> {
        if !ax::alive(self.win.0) {
            return Err(fail(codes::WINDOW_GONE, "the window closed during the batch"));
        }
        Ok(ax::walk(
            &self.ae,
            &self.win,
            DEFAULT_MAX_NODES,
            DEFAULT_MAX_DEPTH,
        ))
    }

    fn bg_target(&self) -> Option<BgTarget> {
        let wid = ax::window_id(&self.win);
        let f = ax::screen_frame(self.win.0)?;
        if wid == 0 || f.is_empty() {
            return None;
        }
        Some(BgTarget {
            pid: self.pid(),
            window_id: wid,
            win_origin: (f.x, f.y),
            win_size: (f.w, f.h),
        })
    }

    fn bg_target_containing(&self, wx: f64, wy: f64) -> Option<BgTarget> {
        let tgt = self.bg_target()?;
        point_in_window(wx, wy, tgt.win_size.0, tgt.win_size.1).then_some(tgt)
    }

    fn has_foreground(&self) -> bool {
        self.fg.as_ref().is_some_and(Foreground::is_active)
    }

    /// Release a transient foreground lease (one not explicitly pinned via `keep_front` / `raise`)
    /// so waits, settles, and post-batch snapshots never hold the user's focus or physical cursor.
    fn release_transient_foreground(&mut self) {
        if self.fg.as_ref().is_some_and(|fg| !fg.keep_front) {
            drop(self.fg.take());
        }
    }

    fn use_mode(&self) -> UseMode {
        crate::prefs::use_mode()
    }

    fn policy(&self) -> ExecutionPolicy {
        self.policy_lock.policy()
    }

    fn allows_experimental_skylight(&self) -> bool {
        BackgroundBackend::ExperimentalSkyLight.is_allowed(self.policy(), self.experimental_skylight)
    }

    fn require_effect(&self, effect: NativeEffect) -> R<()> {
        check_native_effect(self.policy(), effect, self.experimental_skylight).map_err(|denied| {
            fail_data(
                codes::POLICY,
                denied.to_string(),
                json!({
                    "reason": "native_effect_denied",
                    "policy": self.policy().as_str(),
                    "effect": effect.as_str(),
                }),
            )
        })
    }

    /// Check hardware HID modifier keys and mouse buttons before modifier-sensitive background
    /// actions. Returns `physical_modifier_conflict` without ever posting a global key-up.
    fn check_physical_modifiers(&self) -> R<()> {
        axle_core::input::check_physical_modifier_conflict(input::physical_input_state())
            .map_err(|c| bg_err_to_fail(BgInputError::PhysicalModifierConflict(c)))
    }

    fn idle_guard_for(&self, explicit_foreground: bool) -> bg_input::UserIdleGuard {
        if self.has_foreground() {
            bg_input::UserIdleGuard::bypassed()
        } else {
            bg_input::UserIdleGuard::from_env_for_mode(self.use_mode(), explicit_foreground)
        }
    }

    fn input_policy(
        &self,
        force_foreground: bool,
        explicit_foreground: bool,
        bg_mouse_eligible: bool,
    ) -> InputPolicy {
        let mode = self.use_mode();
        let idle = self.idle_guard_for(explicit_foreground).check();
        let smart_pref = self.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
        let bg_ok = bg_mouse_eligible
            && smart_pref
            && bg_input::bg_pointer_active(smart_pref)
            && self.bg_target().is_some_and(|tgt| {
                bg_input::decide_system_pointer_route(
                    smart_pref,
                    mode,
                    force_foreground || self.has_foreground(),
                    0,
                    tgt.window_id,
                ) != PointerRoute::ForegroundLease
            });
        effective_input_policy(mode, force_foreground, self.has_foreground(), bg_ok, idle)
    }

    fn foreground_with(&mut self, explicit: bool) -> R<&mut Foreground> {
        self.require_effect(NativeEffect::ForegroundLease)?;
        self.require_effect(NativeEffect::AppActivate)?;
        self.exec_state
            .transition(ExecutionState::ForegroundAcquiring)
            .map_err(|e| fail(codes::POLICY, e.to_string()))?;
        let idle_guard = self.idle_guard_for(explicit);
        let win = self.win.clone();
        if !self.has_foreground() {
            let mut fg = Foreground::new(self.pid());
            fg.enter_guarded(&win, &idle_guard).map_err(bg_err_to_fail)?;
            self.fg = Some(fg);
        } else {
            self.fg
                .as_mut()
                .unwrap()
                .enter_guarded(&win, &idle_guard)
                .map_err(bg_err_to_fail)?;
        }
        let _ = self.exec_state.transition(ExecutionState::ForegroundExecuting);
        Ok(self.fg.as_mut().unwrap())
    }

    fn foreground(&mut self) -> R<&mut Foreground> {
        self.foreground_with(false)
    }

    fn foreground_explicit(&mut self) -> R<&mut Foreground> {
        self.foreground_with(true)
    }

    /// Run the observer's run loop for `d` whatever happens: for waits that guard correctness
    /// (the clipboard paste must not restore before the app has pasted).
    fn pump_always(&self, d: Duration) {
        match &self.obs {
            Some(o) => o.pump(d),
            None => std::thread::sleep(d),
        }
    }

    /// Run the observer's run loop for `d`, in slices, so a stop ends it early.
    fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while !stop::stopped() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let slice = left.min(Duration::from_millis(30));
            match &self.obs {
                Some(o) => o.pump(slice),
                None => std::thread::sleep(slice),
            }
        }
    }

    fn settle(&self, since: Instant, s: Settle) -> SettleResult {
        match &self.obs {
            Some(o) => o.settle(since, s),
            None => {
                let left = Duration::from_millis(s.min_ms).saturating_sub(since.elapsed());
                std::thread::sleep(left);
                SettleResult {
                    waited_ms: since.elapsed().as_millis() as u64,
                    events: 0,
                    capped: false,
                }
            }
        }
    }

    /// Keys posted to the pid go to the app's key window: make ours main first. Setting
    /// AXMain does not activate the app. True when it reads back as main.
    fn make_main(&self) -> bool {
        if ax::attr_bool(self.win.0, "AXMain") != Some(true) {
            ax::set_bool(self.win.0, "AXMain", true);
            std::thread::sleep(Duration::from_millis(30));
        }
        ax::attr_bool(self.win.0, "AXMain") == Some(true)
    }

    fn front(&self) -> bool {
        ax::frontmost_pid() == self.pid()
    }

    /// Enter the foreground and check that the app's focused window is ours (at most 400 ms):
    /// a key, a menu item or a press that acts on the key window must not hit another document.
    fn foreground_on_window(&mut self) -> R<()> {
        self.foreground_on_window_with(false)
    }

    fn foreground_on_window_with(&mut self, explicit: bool) -> R<()> {
        self.require_effect(NativeEffect::AxRaise)?;
        self.foreground_with(explicit)?;
        let id = ax::window_id(&self.win);
        let t = Instant::now();
        loop {
            let fw = ax::attr_elem(self.ae.0, "AXFocusedWindow").map(|w| ax::window_id(&w));
            let wins: Vec<u32> = ax::children_of(self.ae.0, "AXWindows")
                .iter()
                .map(ax::window_id)
                .collect();
            if focused_window_ready(id, fw, &wins, t.elapsed().as_millis() as u64) {
                return Ok(());
            }
            if t.elapsed() > Duration::from_millis(400) {
                return Err(fail(codes::ACTION_FAILED, format!("brought the app to the front, but its focused window is {}, not this one ({id}); nothing was sent", fw.unwrap_or(0))));
            }
            ax::set_bool(self.win.0, "AXMain", true);
            ax::perform(&self.win, "AXRaise", None);
            self.pump_always(Duration::from_millis(30));
        }
    }

    /// Another standard window of the app is main and ours could not be made main: a menu item
    /// that acts on the main window (Save, Close, Bold) would act on that one.
    fn other_main(&self) -> Option<(u32, String)> {
        if self.make_main()
            || ax::attr_str(self.win.0, "AXSubrole").as_deref() != Some("AXStandardWindow")
        {
            return None;
        }
        let m = ax::attr_elem(self.ae.0, "AXMainWindow")?;
        let id = ax::window_id(&m);
        (id != 0
            && id != ax::window_id(&self.win)
            && ax::attr_str(m.0, "AXSubrole").as_deref() == Some("AXStandardWindow"))
        .then(|| (id, ax::attr_str(m.0, "AXTitle").unwrap_or_default()))
    }
}

/// Pure mode-aware `InputPolicy` selection used by `Ctx::input_policy`:
/// - `UseMode::Front`: brings target windows forward directly (`force_foreground = true`,
///   skipping experimental `BgPost`, with `IdleDecision::Bypassed`).
/// - `UseMode::Background`: preserves the S9 background-first policy (`AX -> BgPost -> idle-gated FG`).
pub(crate) fn effective_input_policy(
    use_mode: UseMode,
    force_foreground: bool,
    has_foreground: bool,
    bg_mouse_ok: bool,
    idle: IdleDecision,
) -> InputPolicy {
    if use_mode == UseMode::Front {
        InputPolicy::foreground_forced(IdleDecision::Bypassed)
    } else if force_foreground || has_foreground {
        InputPolicy::foreground_forced(idle)
    } else {
        InputPolicy::background_first(bg_mouse_ok, idle)
    }
}

/// Pure readiness check for `Ctx::foreground_on_window_with`:
/// - `Some(target_id)` -> target window is key.
/// - `Some(other)` not in `app_window_ids` (e.g. an attached sheet) -> keys stay on our window.
/// - `None` or `Some(0)` -> right after activation on macOS 26, AppKit can transiently report no
///   focused window before the key window settles; keep raising for up to 200 ms, then allow (for
///   apps that never expose `AXFocusedWindow`).
/// - `Some(other)` in `app_window_ids` -> another window of the app is still focused; not ready.
pub(crate) fn focused_window_ready(
    target_id: u32,
    focused_win: Option<u32>,
    app_window_ids: &[u32],
    elapsed_ms: u64,
) -> bool {
    match focused_win {
        Some(fw) if fw == target_id => true,
        None | Some(0) => target_id == 0 || elapsed_ms >= 200,
        Some(fw) => !app_window_ids.contains(&fw),
    }
}

fn spec(q: &Query) -> Spec<'_> {
    Spec {
        text: q.text.as_deref(),
        role: q.role.as_deref(),
        id: q.id.as_deref(),
    }
}

/// Resolve a query on a walk: unique, or the `nth` match.
fn query_index(w: &Walk, q: &Query) -> R<usize> {
    let flat = flatten(&w.root);
    let s = spec(q);
    if s.is_empty() {
        return Err(fail(codes::INVALID_PARAMS, "a query needs text, role or id"));
    }
    let hits = query::find(&flat, &s);
    let list = |hits: &[usize]| -> Vec<String> {
        hits.iter()
            .take(8)
            .map(|&i| format!("[{i}] {}", describe(flat[i].node)))
            .collect()
    };
    match (hits.len(), q.nth) {
        (0, _) => Err(fail_data(
            codes::QUERY,
            format!("nothing matches {}", show_query(q)),
            json!({"matches": 0}),
        )),
        (_, Some(n)) if n < hits.len() => Ok(hits[n]),
        (k, Some(n)) => Err(fail_data(
            codes::QUERY,
            format!("nth {n} but only {k} match {}", show_query(q)),
            json!({"candidates": list(&hits)}),
        )),
        (1, None) => Ok(hits[0]),
        (k, None) => Err(fail_data(
            codes::QUERY,
            format!(
                "{k} elements match {}; add role/id or nth: {}",
                show_query(q),
                list(&hits).join("; ")
            ),
            json!({"candidates": list(&hits)}),
        )),
    }
}

fn show_query(q: &Query) -> String {
    let mut parts = Vec::new();
    if let Some(t) = &q.text {
        parts.push(format!("text={t:?}"));
    }
    if let Some(r) = &q.role {
        parts.push(format!("role={r}"));
    }
    if let Some(i) = &q.id {
        parts.push(format!("id={i}"));
    }
    format!("{{{}}}", parts.join(" "))
}

fn el_at(w: &Walk, i: usize, resolved: Option<Resolved>) -> El {
    let flat = flatten(&w.root);
    El {
        i,
        el: w.elements[i].clone(),
        node: strip(flat[i].node),
        resolved,
    }
}

/// A node without its children (callers only need its own fields).
fn strip(n: &Node) -> Node {
    Node {
        children: vec![],
        ..n.clone()
    }
}

fn target(c: &Ctx, w: &Walk, t: &Target) -> R<Tgt> {
    match t {
        Target::Index { index, fingerprint } => {
            let flat = flatten(&w.root);
            match resolve(&flat, *index, fingerprint) {
                Ok(r) => {
                    let i = r.index();
                    Ok(Tgt::El(Box::new(el_at(w, i, Some(r)))))
                }
                Err(e) => Err(fail_data(
                    codes::RESOLVE,
                    e.to_string(),
                    serde_json::to_value(&e).unwrap_or(Value::Null),
                )),
            }
        }
        Target::Query(q) => {
            let i = query_index(w, q)?;
            Ok(Tgt::El(Box::new(el_at(w, i, None))))
        }
        Target::Point { x, y } => {
            inside(w, *x, *y)?;
            Ok(Tgt::Point(*x, *y))
        }
        Target::Text(tt) => {
            let h = text_hit(c, w, tt)?;
            Ok(Tgt::Point(h.x, h.y))
        }
    }
}

/// Resolve a text target on what is on screen now (decision 0003 §2).
fn text_hit(c: &Ctx, w: &Walk, tt: &TextTarget) -> R<drawn::Hit> {
    if !ax::grants().screen_recording {
        return Err(fail(
            codes::CAPTURE,
            "a text target needs OCR, and Axle.app has no Screen Recording grant; run `axle doctor`",
        ));
    }
    let size = w.root.frame.map_or((0.0, 0.0), |f| (f.w, f.h));
    let regions = axle_core::custom::custom_regions(&w.root);
    let h = drawn::resolve(c.pid(), ax::window_id(&c.win), c.origin(), size, &regions, tt)
        .map_err(|m| fail(codes::QUERY, m))?;
    let f = h.line.frame;
    let wh = h.popup.map(|p| format!(" in pop-up {p}")).unwrap_or_default();
    let fz = if h.fuzzy {
        format!(
            " (close match for {:?}: OCR misread?)",
            axle_core::serialize::clip(&tt.text, 60)
        )
    } else {
        String::new()
    };
    c.notes.borrow_mut().push(format!(
        "ocr {:?} @{},{},{},{}{wh}{fz}",
        axle_core::serialize::clip(&h.line.text, 60),
        f.x,
        f.y,
        f.w,
        f.h
    ));
    Ok(h)
}

/// A point target must fall inside the window (window points run from 0,0 at its top-left).
fn inside(w: &Walk, x: f64, y: f64) -> R<()> {
    match w.root.frame {
        Some(f) if !f.is_empty() && (x < 0.0 || y < 0.0 || x >= f.w || y >= f.h) => Err(fail(
            codes::INVALID_PARAMS,
            format!("point {x:.0},{y:.0} is outside the window ({:.0}x{:.0}; window points start at 0,0 top-left)", f.w, f.h),
        )),
        _ => Ok(()),
    }
}

/// Like `target`, but a point becomes the element under it.
fn element(c: &Ctx, w: &Walk, t: &Target) -> R<El> {
    match target(c, w, t)? {
        Tgt::El(e) => Ok(*e),
        Tgt::Point(x, y) => {
            let flat = flatten(&w.root);
            let i = query::hit(&flat, x, y)
                .ok_or_else(|| fail(codes::QUERY, format!("no element at {x:.0},{y:.0}")))?;
            Ok(el_at(w, i, None))
        }
    }
}

fn center(e: &El) -> R<(f64, f64)> {
    match e.node.frame {
        Some(f) if !f.is_empty() => Ok(f.center()),
        _ => Err(fail(
            codes::NO_METHOD,
            format!("[{}] {} has no frame to click", e.i, describe(&e.node)),
        )),
    }
}

fn is_secure(n: &Node) -> bool {
    n.role == "AXSecureTextField" || n.subrole.as_deref() == Some("AXSecureTextField")
}

fn secure_guard(n: &Node) -> R<()> {
    if is_secure(n) {
        Err(fail(
            codes::POLICY,
            "refused: secure text field (axle never types passwords)",
        ))
    } else {
        Ok(())
    }
}

/// The app's focused element is a secure field.
fn focused_is_secure(c: &Ctx) -> bool {
    ax::attr_elem(c.ae.0, "AXFocusedUIElement").is_some_and(|f| {
        ax::attr_str(f.0, "AXRole").as_deref() == Some("AXSecureTextField")
            || ax::attr_str(f.0, "AXSubrole").as_deref() == Some("AXSecureTextField")
    })
}

fn ax_name(name: &str) -> String {
    if name.starts_with("AX") {
        name.to_string()
    } else {
        let mut c = name.chars();
        match c.next() {
            Some(f) => format!("AX{}{}", f.to_uppercase(), c.as_str()),
            None => String::new(),
        }
    }
}

fn with(mut d: Done, e: &El) -> Done {
    d.index = Some(e.i);
    d.resolved = e.resolved.clone();
    d
}

// ---------- steps ----------

/// A control next to a focused text element may act on that element: a format bar's bold or
/// alignment segment sends its action to the first responder, and a background app has no key
/// window, so the press would flip the segment and change nothing else (trial 1). Such presses
/// go to the foreground. Returns why, or None to press in the background.
fn acts_on_focused_text(c: &Ctx, w: &Walk, e: &El) -> Option<String> {
    let segment = matches!(e.node.role.as_str(), "AXCheckBox" | "AXRadioButton")
        && e.node.subrole.as_deref().is_some_and(|s| s.contains("Segment"));
    if !segment || c.front() {
        return None;
    }
    focused_text_next_to(c, w, e)
}

/// The window's focused element is an editable text element other than `e`, and neither sits
/// in a sheet: why a control next to it goes to the foreground.
fn focused_text_next_to(c: &Ctx, w: &Walk, e: &El) -> Option<String> {
    let flat = flatten(&w.root);
    if in_sheet(&flat, e.i) {
        return None;
    }
    let f = ax::attr_elem(c.ae.0, "AXFocusedUIElement")?;
    let fi = w.elements.iter().position(|x| ax::same(x, &f))?;
    let n = flat[fi].node;
    let editable = n.role == "AXTextArea"
        || (matches!(n.role.as_str(), "AXTextField" | "AXComboBox") && n.settable);
    if !editable || fi == e.i || in_sheet(&flat, fi) {
        return None;
    }
    Some(format!("with the app in front: [{fi}] {} has the keyboard focus, and this control may act on it, which the app ignores while in the background", short(n)))
}

/// Pure verification predicate for Spike S9b `PointerRoute::SignedBgPost`:
/// - Zero posted events never count as effective.
/// - Even with `AuthOutcome::Attached`, macOS 26 AppKit windows can silently drop inactive
///   `SLEventPostToPid` mouse events, so an observed `AXObserver` delta is always required.
fn signed_pointer_effect_confirmed(events_posted: usize, _auth: AuthOutcome, ax_delta: u64) -> bool {
    events_posted > 0 && ax_delta > 0
}

fn verify_signed_pointer_effect(obs: Option<&Observer>, before_ax: u64, rep: &BgPostReport) -> bool {
    if rep.events_posted == 0 {
        return false;
    }
    let ax_delta = match obs {
        Some(o) => {
            o.pump(Duration::from_millis(35));
            o.events().saturating_sub(before_ax)
        }
        None => 0,
    };
    signed_pointer_effect_confirmed(rep.events_posted, rep.auth, ax_delta)
}

/// Dispatch a point click via safe idle-gated `Foreground` (`ActivationLease`, restoring front app
/// and cursor) by default, or via opt-in Spike S9b smart pointer routing (`prefs.smart_bg_pointer`
/// or `AXLE_BG_POINTER=1`, with `hold_ms == 0`).
/// Preserves M3 same-app floating-window occlusion checks and M4 `hold_ms` crash-marker semantics.
#[allow(clippy::too_many_arguments)]
fn dispatch_click(
    c: &mut Ctx,
    x: f64,
    y: f64,
    button: Button,
    count: u32,
    flags: u64,
    hold_ms: u64,
    front: bool,
) -> R<(&'static str, String)> {
    let (gx, gy) = c.global(x, y);
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = c.bg_target_containing(x, y);
    let wid = bg_tgt.map_or(0, |t| t.window_id);
    let route = bg_input::decide_system_pointer_route(
        smart_pref,
        c.use_mode(),
        front || c.has_foreground(),
        hold_ms,
        wid,
    );
    if route == PointerRoute::ForegroundLease {
        c.require_effect(NativeEffect::HidEventPost)?;
        c.foreground_with(front)?
            .click(gx, gy, button, count, flags, hold_ms)
            .map_err(|m| fail(codes::POLICY, m))?;
        return Ok(("foreground_click", String::new()));
    }
    if let Some(tgt) = bg_tgt {
        input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
            .map_err(|m| fail(codes::POLICY, m))?;
    }
    let idle_guard = c.idle_guard_for(front);
    let pid = c.pid();
    let win = c.win.clone();
    let before_ax = c.obs.as_ref().map_or(0, Observer::events);
    let obs_ref = c.obs.as_ref();
    let fg_slot = &mut c.fg;
    let out = bg_input::dispatch_smart_pointer(
        route,
        &idle_guard,
        || {
            let tgt = bg_tgt.ok_or_else(|| {
                BgInputError::InvalidTarget(
                    "point outside target window or no CGWindowID (popup?)".into(),
                )
            })?;
            let r = BgPostEngine::system().click_signed(tgt, x, y, button, count, flags, hold_ms)?;
            crate::overlay::pulse_click(gx, gy);
            if !verify_signed_pointer_effect(obs_ref, before_ax, &r) {
                return Err(BgInputError::DeliveryFailed(
                    axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                ));
            }
            Ok(Some(r.transport))
        },
        || {
            let tgt = bg_tgt.ok_or_else(|| {
                BgInputError::InvalidTarget(
                    "point outside target window or no CGWindowID (popup?)".into(),
                )
            })?;
            let r = BgPostEngine::system().click_signed(tgt, x, y, button, count, flags, hold_ms)?;
            crate::overlay::pulse_click(gx, gy);
            Ok((Some(r.transport), r))
        },
        |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
        || {
            let mut fg = Foreground::new(pid);
            fg.enter_guarded(&win, &idle_guard)?;
            *fg_slot = Some(fg);
            fg_slot
                .as_mut()
                .unwrap()
                .click(gx, gy, button, count, flags, hold_ms)
                .map_err(|m| {
                    if stop::stopped() {
                        BgInputError::Stopped(m)
                    } else {
                        BgInputError::Refused(m)
                    }
                })?;
            Ok(None)
        },
    )
    .map_err(bg_err_to_fail)?;
    match out {
        SmartPointerOutcome::GhostDisplay { value } => Ok((
            "bg_click",
            format!("via ghost_display ({})", value.unwrap_or("SLEventPostToPid")),
        )),
        SmartPointerOutcome::SignedBackground { report, .. } => {
            Ok(("bg_click", format!("via {}", report.transport)))
        }
        SmartPointerOutcome::Foreground { reason, .. } => {
            Ok(("foreground_click", format!("foreground fallback ({reason})")))
        }
    }
}

/// Enforce action-level Destructive Hardlock on a resolved AX node (buttons, menu items, links).
fn destructive_node_guard(node: &Node) -> R<()> {
    let mut labels: Vec<&str> = Vec::with_capacity(3);
    if let Some(t) = node.title.as_deref().filter(|s| !s.is_empty()) {
        labels.push(t);
    }
    if let Some(d) = node.description.as_deref().filter(|s| !s.is_empty()) {
        labels.push(d);
    }
    if let Some(v) = node.value.as_deref().filter(|s| !s.is_empty()) {
        labels.push(v);
    }
    if let Some(reason) = axle_core::policy::destructive_control_label(&node.role, &labels) {
        return Err(fail(codes::POLICY, reason));
    }
    Ok(())
}

/// Enforce action-level Destructive Hardlock on explicit OCR text targets (`Target::Text`).
fn destructive_text_target_guard(t: &Target) -> R<()> {
    if let Target::Text(tt) = t {
        if let Some(reason) = axle_core::policy::destructive_control_label("", &[tt.text.as_str()]) {
            return Err(fail(codes::POLICY, reason));
        }
    }
    Ok(())
}

fn press(c: &mut Ctx, t: &Target, front: bool) -> R<Done> {
    destructive_text_target_guard(t)?;
    let w = c.fresh()?;
    match target(c, &w, t)? {
        Tgt::Point(x, y) => {
            let (method, note) = dispatch_click(c, x, y, Button::Left, 1, 0, 0, front)?;
            let mut d = done(method);
            d.note = note;
            Ok(d)
        }
        Tgt::El(e) => {
            destructive_node_guard(&e.node)?;
            // In front when asked, or when the press may act on the focused text.
            let why = if front && !c.front() {
                Some("with the app in front (front: true)".to_string())
            } else {
                acts_on_focused_text(c, &w, &e)
            };
            let planned = plan_input(
                &Intent::Press,
                Some(&e.node),
                c.input_policy(front || why.is_some(), front, true),
            );
            if planned.methods.is_empty() {
                if let Some(FallbackBlock::UserActive {
                    idle_secs,
                    threshold_secs,
                }) = planned.foreground_blocked
                {
                    return Err(user_active_fail(
                        idle_secs,
                        threshold_secs,
                        "foreground click fallback blocked",
                    ));
                }
                return Err(fail(
                    codes::NO_METHOD,
                    format!(
                        "[{}] {} cannot be pressed (disabled, or no AXPress and no frame)",
                        e.i,
                        describe(&e.node)
                    ),
                ));
            }
            if why.is_some() {
                c.foreground_on_window_with(front)?;
            }
            let mut last = String::new();
            for m in planned.methods {
                match m {
                    Method::AxPress => {
                        if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
                            let (cx, cy) = f.center();
                            let (gx, gy) = c.global(cx, cy);
                            crate::overlay::pulse_click(gx, gy);
                        }
                        let err = ax::perform(&e.el, "AXPress", Some(0.5));
                        if e.node.role == "AXMenuItem" && (err == 0 || err == AX_ERR_CANNOT_COMPLETE) {
                            // The item's action runs once the menu has closed; wait for that, so
                            // the next step does not open another menu first (actions reorder).
                            wait_menu_closed(c, &e.el, Duration::from_millis(1000));
                        }
                        let method = if why.is_some() {
                            "ax_press_front"
                        } else {
                            "ax_press"
                        };
                        if err == 0 {
                            let mut d = with(done(method), &e);
                            d.note = why.clone().map(|w| format!("pressed {w}")).unwrap_or_default();
                            return Ok(d);
                        }
                        if err == AX_ERR_CANNOT_COMPLETE {
                            let mut d = with(done(method), &e);
                            d.note = "sent; the app is still handling it (a menu or dialog may be open)"
                                .into();
                            return Ok(d);
                        }
                        last = format!("AXPress failed with AXError {err}");
                    }
                    Method::BgPost => {
                        if !c.allows_experimental_skylight() {
                            last = "experimental_skylight backend is disabled".into();
                            continue;
                        }
                        let (x, y) = center(&e)?;
                        let (gx, gy) = c.global(x, y);
                        if let Some(tgt) = c.bg_target_containing(x, y) {
                            input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
                                .map_err(|m| fail(codes::POLICY, m))?;
                            let before_ax = c.obs.as_ref().map_or(0, Observer::events);
                            match BgPostEngine::system().click_signed(tgt, x, y, Button::Left, 1, 0, 0) {
                                Ok(rep) => {
                                    crate::overlay::pulse_click(gx, gy);
                                    if verify_signed_pointer_effect(c.obs.as_ref(), before_ax, &rep) {
                                        let mut d = with(done("bg_click"), &e);
                                        d.note = if last.is_empty() {
                                            format!("via {}", rep.transport)
                                        } else {
                                            format!("{last}; via {}", rep.transport)
                                        };
                                        return Ok(d);
                                    }
                                    last = axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into();
                                }
                                Err(err) if err.is_terminal() => return Err(bg_err_to_fail(err)),
                                Err(err) => {
                                    last = err.to_string();
                                }
                            }
                        } else {
                            last = "target center outside window or no CGWindowID".into();
                        }
                    }
                    Method::ForegroundClick => {
                        let (x, y) = center(&e)?;
                        let (gx, gy) = c.global(x, y);
                        c.foreground_with(front)?
                            .click(gx, gy, Button::Left, 1, 0, 0)
                            .map_err(|m| fail(codes::POLICY, m))?;
                        let mut d = with(done("foreground_click"), &e);
                        d.note = last;
                        return Ok(d);
                    }
                    _ => {}
                }
            }
            if let Some(FallbackBlock::UserActive {
                idle_secs,
                threshold_secs,
            }) = planned.foreground_blocked
            {
                return Err(user_active_fail(idle_secs, threshold_secs, &last));
            }
            Err(fail(codes::ACTION_FAILED, last))
        }
    }
}

/// After pressing an item of an open menu (context or pop-up; a right-click menu sits under its
/// view, not under the app): the item's action runs once the menu has closed, so wait for that
/// (≤ cap). Menu-bar menus pressed without opening have a 0×0 frame and need no wait.
fn wait_menu_closed(c: &Ctx, item: &Ax, cap: Duration) {
    let Some(menu) = ax::attr_elem(item.0, "AXParent") else {
        return;
    };
    let open = |m: &Ax| ax::alive(m.0) && ax::screen_frame(m.0).is_some_and(|f| !f.is_empty());
    let t = Instant::now();
    while open(&menu) && t.elapsed() < cap {
        c.pump(Duration::from_millis(15));
    }
    c.pump(Duration::from_millis(30));
}

fn click(
    c: &mut Ctx,
    t: &Target,
    button: Button,
    count: u32,
    modifiers: &[String],
    hold_ms: u64,
) -> R<Done> {
    destructive_text_target_guard(t)?;
    let flags = input::flags_of(modifiers).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let w = c.fresh()?;
    let (pt, el) = match target(c, &w, t)? {
        Tgt::Point(x, y) => ((x, y), None),
        Tgt::El(e) => {
            destructive_node_guard(&e.node)?;
            (center(&e)?, Some(e))
        }
    };
    let (method, note) = dispatch_click(
        c,
        pt.0,
        pt.1,
        button,
        count.clamp(1, 3),
        flags,
        hold_ms.min(5000),
        false,
    )?;
    let mut d = done(method);
    d.note = note;
    Ok(match el {
        Some(e) => with(d, &e),
        None => d,
    })
}

/// A drop lands in whatever app owns the release point. Into another app only if that app is
/// in full mode: never a hard-denied one (System Settings accepts drops), never Axle's prompt.
fn check_drop_for_pid(pid: i32, (x, y): (f64, f64)) -> R<()> {
    let Some((owner, _)) = crate::apps::window_owner_at(x, y, &stop::overlay_window_ids()) else {
        return Ok(()); // no window there: nothing receives the drop
    };
    if owner == pid {
        return Ok(());
    }
    let ra = ax::running_app(owner);
    let info = if ra.is_null() {
        AppInfo {
            name: format!("pid {owner}"),
            pid: owner,
            bundle_id: None,
        }
    } else {
        ax::app_info(ra)
    };
    let (mode, why) = policy::decide(&info);
    if mode < policy::Mode::Full {
        return Err(fail(
            codes::POLICY,
            format!("refused: the drop point {x:.0},{y:.0} is over {} (pid {owner}), in {} mode ({why}); dropping into another app needs full; nothing was pressed", info.name, mode.as_str()),
        ));
    }
    Ok(())
}

fn check_drop(c: &Ctx, pt: (f64, f64)) -> R<()> {
    check_drop_for_pid(c.pid(), pt)
}

fn drag(
    c: &mut Ctx,
    path: &[Target],
    modifiers: &[String],
    duration_ms: Option<u64>,
    to_app: Option<&str>,
    to_window: Option<&WindowSel>,
) -> R<Done> {
    if path.len() < 2 {
        return Err(fail(
            codes::INVALID_PARAMS,
            "a drag path needs at least two points",
        ));
    }
    let flags = input::flags_of(modifiers).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let w = c.fresh()?;
    let cross_window = to_app.is_some() || to_window.is_some();
    let last_k = path.len() - 1;
    let mut local_pts = Vec::new();
    let mut pts = Vec::new();
    for (k, t) in path.iter().enumerate() {
        if cross_window && k == last_k {
            let dest_app = to_app.unwrap_or(&c.info.name);
            let dest_sel = to_window.cloned().unwrap_or_default();
            crate::server::denied_first(dest_app).map_err(Fail)?;
            let (dest_info, dest_ae, dest_win) =
                ax::pick(dest_app, &dest_sel).map_err(|f| Fail(crate::server::ax_fail(f, dest_app)))?;
            policy::check_observe(&dest_info).map_err(|m| fail(codes::POLICY, m))?;
            let dest_ctx = Ctx {
                info: dest_info,
                ae: dest_ae,
                win: dest_win,
                fg: None,
                obs: None,
                notes: Default::default(),
                policy_lock: c.policy_lock,
                exec_state: ExecutionStateMachine::new(c.policy_lock),
                experimental_skylight: c.experimental_skylight,
            };
            let dest_w = dest_ctx.fresh()?;
            let dest_local = match target(&dest_ctx, &dest_w, t)? {
                Tgt::Point(x, y) => (x, y),
                Tgt::El(e) => center(&e)?,
            };
            local_pts.push(dest_local);
            pts.push(dest_ctx.global(dest_local.0, dest_local.1));
            continue;
        }
        // Only the start must be in the window; a drag may end on another window or app.
        let p = match (k, t) {
            (k, Target::Point { x, y }) if k > 0 => (*x, *y),
            _ => match target(c, &w, t)? {
                Tgt::Point(x, y) => (x, y),
                Tgt::El(e) => center(&e)?,
            },
        };
        local_pts.push(p);
        pts.push(c.global(p.0, p.1));
    }
    let dur = duration_ms.unwrap_or(300).clamp(50, 10_000);
    // Opt-in in-window Smart Background Pointer drags (`prefs.smart_bg_pointer` or `AXLE_BG_POINTER=1`)
    // preserve same-app occlusion checks; default drags and cross-window/cross-app drops use
    // idle-gated foreground + `check_drop`.
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = if cross_window {
        None
    } else {
        c.bg_target().filter(|tgt| {
            local_pts
                .iter()
                .all(|&(lx, ly)| point_in_window(lx, ly, tgt.win_size.0, tgt.win_size.1))
        })
    };
    let route = bg_tgt.map_or(PointerRoute::ForegroundLease, |tgt| {
        bg_input::decide_system_pointer_route(
            smart_pref,
            c.use_mode(),
            c.has_foreground(),
            0,
            tgt.window_id,
        )
    });
    if route != PointerRoute::ForegroundLease {
        if let Some(tgt) = bg_tgt {
            input::check_same_app_occlusion(c.pid(), tgt.window_id, pts[0].0, pts[0].1)
                .map_err(|m| fail(codes::POLICY, m))?;
            crate::overlay::move_to(pts[0].0, pts[0].1);
            let idle_guard = c.idle_guard_for(false);
            let pid = c.pid();
            let win = c.win.clone();
            let before_ax = c.obs.as_ref().map_or(0, Observer::events);
            let obs_ref = c.obs.as_ref();
            let fg_slot = &mut c.fg;
            let end_pt = *pts.last().unwrap();
            let out = bg_input::dispatch_smart_pointer(
                route,
                &idle_guard,
                || {
                    let rep = BgPostEngine::system().drag_signed(tgt, &local_pts, flags, dur)?;
                    crate::overlay::move_to(end_pt.0, end_pt.1);
                    if !verify_signed_pointer_effect(obs_ref, before_ax, &rep) {
                        return Err(BgInputError::DeliveryFailed(
                            axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                        ));
                    }
                    Ok(Some(rep.transport))
                },
                || {
                    let rep = BgPostEngine::system().drag_signed(tgt, &local_pts, flags, dur)?;
                    crate::overlay::move_to(end_pt.0, end_pt.1);
                    Ok((Some(rep.transport), rep))
                },
                |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
                || {
                    // Check drop policy before stealing focus so a refused cross-app drop never activates the target.
                    check_drop_for_pid(pid, end_pt).map_err(|f| BgInputError::Refused(f.0.message))?;
                    let mut fg = Foreground::new(pid);
                    fg.enter_guarded(&win, &idle_guard)?;
                    *fg_slot = Some(fg);
                    check_drop_for_pid(pid, end_pt).map_err(|f| BgInputError::Refused(f.0.message))?;
                    fg_slot.as_mut().unwrap().drag(&pts, flags, dur).map_err(|m| {
                        if stop::stopped() {
                            BgInputError::Stopped(m)
                        } else {
                            BgInputError::Refused(m)
                        }
                    })?;
                    Ok(None)
                },
            )
            .map_err(bg_err_to_fail)?;
            return match out {
                SmartPointerOutcome::GhostDisplay { value } => {
                    let mut d = done("bg_drag");
                    d.note = format!(
                        "{} points over {dur} ms via ghost_display ({})",
                        pts.len(),
                        value.unwrap_or("SLEventPostToPid")
                    );
                    Ok(d)
                }
                SmartPointerOutcome::SignedBackground { report, .. } => {
                    let mut d = done("bg_drag");
                    d.note = format!("{} points over {dur} ms via {}", pts.len(), report.transport);
                    Ok(d)
                }
                SmartPointerOutcome::Foreground { .. } => {
                    let mut d = done("foreground_drag");
                    d.note = format!("{} points over {dur} ms", pts.len());
                    Ok(d)
                }
            };
        }
    }
    // Pre-check drop point before stealing focus so a refused cross-app drop never activates the target.
    check_drop(c, *pts.last().unwrap())?;
    c.foreground()?;
    check_drop(c, *pts.last().unwrap())?;
    c.foreground()?
        .drag(&pts, flags, dur)
        .map_err(|m| fail(codes::POLICY, m))?;
    let mut d = done("foreground_drag");
    d.note = format!("{} points over {dur} ms", pts.len());
    Ok(d)
}

const NUMERIC_ROLES: &[&str] = &[
    "AXCheckBox",
    "AXRadioButton",
    "AXSlider",
    "AXIncrementor",
    "AXScrollBar",
    "AXLevelIndicator",
    "AXValueIndicator",
    "AXStepper",
    "AXDisclosureTriangle",
];

fn parse_num(v: &str) -> Option<f64> {
    match v.trim().to_lowercase().as_str() {
        "true" | "on" | "yes" | "checked" => Some(1.0),
        "false" | "off" | "no" | "unchecked" => Some(0.0),
        s => s.parse().ok(),
    }
}

fn set_value(c: &mut Ctx, t: &Target, value: &str) -> R<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    secure_guard(&e.node)?;
    if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
        let (cx, cy) = f.center();
        let (gx, gy) = c.global(cx, cy);
        crate::overlay::move_to(gx, gy);
    }
    let role = e.node.role.as_str();
    if role == "AXPopUpButton" || (role == "AXMenuButton" && !e.node.settable) {
        // A format bar's style or font pop-up acts on the focused text, as its segments do.
        let why = if c.front() {
            None
        } else {
            focused_text_next_to(c, &w, &e)
        };
        if why.is_some() {
            c.foreground_on_window()?;
        }
        let note =
            menu::choose_in_popup(&e.el, c.pid(), value).map_err(|m| fail(codes::ACTION_FAILED, m))?;
        let mut d = with(
            done(if why.is_some() {
                "popup_menu_front"
            } else {
                "popup_menu"
            }),
            &e,
        );
        d.note = match why {
            Some(w) => format!("{note}; chosen {w}"),
            None => note,
        };
        return Ok(d);
    }
    if NUMERIC_ROLES.contains(&role) {
        let want = parse_num(value).ok_or_else(|| {
            fail(
                codes::INVALID_PARAMS,
                format!("{role} needs a number or true/false, got {value:?}"),
            )
        })?;
        if e.node.settable
            && ax::set_number(e.el.0, "AXValue", want) == 0
            && ax::attr_f64(e.el.0, "AXValue").is_some_and(|v| (v - want).abs() < 1e-6)
        {
            return Ok(with(done("ax_set_value"), &e));
        }
        // Checkboxes and radio buttons: press when the state differs.
        if matches!(role, "AXCheckBox" | "AXRadioButton" | "AXDisclosureTriangle") {
            let cur = ax::attr_f64(e.el.0, "AXValue").unwrap_or(-1.0);
            if (cur - want).abs() < 1e-6 {
                let mut d = with(done("none"), &e);
                d.note = "already set".into();
                return Ok(d);
            }
            let why = acts_on_focused_text(c, &w, &e);
            if why.is_some() {
                c.foreground_on_window()?;
            }
            let err = ax::perform(&e.el, "AXPress", Some(0.5));
            if err == 0 || err == AX_ERR_CANNOT_COMPLETE {
                let mut d = with(
                    done(if why.is_some() {
                        "ax_press_front"
                    } else {
                        "ax_press"
                    }),
                    &e,
                );
                d.note = why.map(|w| format!("pressed {w}")).unwrap_or_default();
                return Ok(d);
            }
            return Err(fail(
                codes::ACTION_FAILED,
                format!("AXPress failed with AXError {err}"),
            ));
        }
        return Err(fail(
            codes::ACTION_FAILED,
            format!("could not set {role} to {want}"),
        ));
    }
    if e.node.settable {
        let err = ax::set_string(e.el.0, "AXValue", value);
        let back = ax::attr_full_string(e.el.0, "AXValue");
        if err == 0 && back.as_deref() == Some(value) {
            return Ok(with(done("ax_set_value"), &e));
        }
    }
    // Fallback: focus, select all, type.
    c.make_main();
    ax::set_bool(e.el.0, "AXFocused", true);
    std::thread::sleep(Duration::from_millis(40));
    if focused_is_secure(c) {
        return Err(fail(
            codes::POLICY,
            "refused: focus landed in a secure text field",
        ));
    }
    let k = focus_here(c)?;
    if k.index.is_some() && k.el.as_ref().is_some_and(|f| !ax_related(&e.el, f)) {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "refused: [{}] did not take the keyboard focus (it is on {}); nothing was typed",
                e.i,
                k.describe()
            ),
        ));
    }
    let before = ax::attr_full_string(e.el.0, "AXValue");
    // Select all: by AX range when the element allows it (background), else cmd+a.
    let len = ax::attr_full_string(e.el.0, "AXValue").map_or(0, |v| v.encode_utf16().count() as isize);
    let ranged = ax::is_settable(e.el.0, "AXSelectedTextRange")
        && ax::set_range(
            e.el.0,
            "AXSelectedTextRange",
            ax::CFRange {
                location: 0,
                length: len,
            },
        ) == 0;
    if !ranged && !matches!(menu_shortcut(c, "cmd+a", 1, false), Ok(Some(_))) {
        input::chord_to_pid(c.pid(), "cmd+a", 1).map_err(|m| fail(codes::INTERNAL, m))?;
    }
    let n = input::type_to_pid(c.pid(), value);
    if crate::stop::stopped() {
        return Err(stopped_fail(format!(
            "typed {n} of {} chars",
            value.chars().count()
        )));
    }
    let t0 = Instant::now();
    let mut now = ax::attr_full_string(e.el.0, "AXValue");
    while before.is_some() && now == before && t0.elapsed() < Duration::from_millis(600) {
        c.pump_always(Duration::from_millis(25));
        now = ax::attr_full_string(e.el.0, "AXValue");
    }
    if before.is_some() && now == before && before.as_deref() != Some(value) {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "selected all and typed {n} chars, but [{}] did not change: the keys did not reach it",
                e.i
            ),
        ));
    }
    let mut d = with(done("focus_keys"), &e);
    d.note = "AXValue not settable; selected all and typed".into();
    Ok(d)
}

fn select_text(c: &mut Ctx, t: &Target, text: &str, occurrence: Option<usize>, caret: Caret) -> R<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    let full = ax::attr_full_string(e.el.0, "AXValue").ok_or_else(|| {
        fail(
            codes::NO_METHOD,
            format!("[{}] {} has no text value", e.i, describe(&e.node)),
        )
    })?;
    let n = occurrence.unwrap_or(0);
    let find_all =
        |hay: &str, needle: &str| -> Vec<usize> { hay.match_indices(needle).map(|m| m.0).collect() };
    let mut hits = find_all(&full, text);
    if hits.is_empty() {
        // Case-insensitive retry (lowercasing can change byte lengths for some scripts; map by chars).
        let lower = full.to_lowercase();
        if lower.len() == full.len() {
            hits = find_all(&lower, &text.to_lowercase());
        }
    }
    let at = *hits.get(n).ok_or_else(|| {
        fail(
            codes::QUERY,
            format!(
                "{text:?} occurs {} times in [{}]; occurrence {n} asked",
                hits.len(),
                e.i
            ),
        )
    })?;
    let loc = full[..at].encode_utf16().count() as isize;
    let len = full[at..at + text.len()].encode_utf16().count() as isize;
    let range = match caret {
        Caret::Select => ax::CFRange {
            location: loc,
            length: len,
        },
        Caret::Before => ax::CFRange {
            location: loc,
            length: 0,
        },
        Caret::After => ax::CFRange {
            location: loc + len,
            length: 0,
        },
    };
    ax::set_bool(e.el.0, "AXFocused", true);
    let err = ax::set_range(e.el.0, "AXSelectedTextRange", range);
    if err != 0 {
        return Err(fail_data(
            codes::ACTION_FAILED,
            format!("setting AXSelectedTextRange failed with AXError {err}"),
            json!({"ax_error": err}),
        ));
    }
    let mut d = with(done("ax_selected_text_range"), &e);
    d.note = format!("range {}+{}", range.location, range.length);
    Ok(d)
}

fn action(c: &mut Ctx, t: &Target, name: &str) -> R<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    // A standard action by label or AX name, or a custom action by its name.
    let name = e
        .node
        .action_named(name)
        .map(str::to_string)
        .unwrap_or_else(|| ax_name(name));
    let err = ax::perform(&e.el, &name, Some(0.5));
    match err {
        0 => Ok(with(done(&name), &e)),
        AX_ERR_CANNOT_COMPLETE => {
            let mut d = with(done(&name), &e);
            d.note = "sent; the app is still handling it (a menu may be open)".into();
            Ok(d)
        }
        AX_ERR_ACTION_UNSUPPORTED => Err(fail_data(
            codes::NO_METHOD,
            format!(
                "[{}] does not support {name}; it has: {}",
                e.i,
                e.node.actions.join(", ")
            ),
            json!({"actions": e.node.actions}),
        )),
        _ => Err(fail_data(
            codes::ACTION_FAILED,
            format!("{name} failed with AXError {err}"),
            json!({"ax_error": err}),
        )),
    }
}

fn focus(c: &mut Ctx, t: &Target) -> R<Done> {
    let w = c.fresh()?;
    let e = element(c, &w, t)?;
    if e.node.role == "AXWindow" {
        c.require_effect(NativeEffect::AxRaise)?;
        ax::set_bool(e.el.0, "AXMain", true);
        ax::perform(&e.el, "AXRaise", None);
        return Ok(with(done("ax_raise"), &e));
    }
    c.make_main();
    let err = ax::set_bool(e.el.0, "AXFocused", true);
    if err != 0 {
        return Err(fail_data(
            codes::ACTION_FAILED,
            format!("setting AXFocused failed with AXError {err}"),
            json!({"ax_error": err}),
        ));
    }
    Ok(with(done("ax_focused"), &e))
}

fn scroll(c: &mut Ctx, t: Option<&Target>, dir: Direction, pages: f64) -> R<Done> {
    let w = c.fresh()?;
    let flat = flatten(&w.root);
    let area_of = |i: usize| -> Option<usize> {
        let mut p = Some(i);
        while let Some(k) = p {
            if flat[k].node.role == "AXScrollArea" {
                return Some(k);
            }
            p = flat[k].parent;
        }
        // Below the element.
        flat.iter()
            .skip(i + 1)
            .take_while(|f| f.depth > flat[i].depth)
            .find(|f| f.node.role == "AXScrollArea")
            .map(|f| f.index)
    };
    let largest = || {
        flat.iter()
            .filter(|f| f.node.role == "AXScrollArea")
            .max_by(|a, b| area(a.node).total_cmp(&area(b.node)))
            .map(|f| f.index)
    };
    let (area_i, at) = match t {
        Some(t) => {
            let e = element(c, &w, t)?;
            (area_of(e.i), Some(e))
        }
        None => (largest(), None),
    };
    let vertical = matches!(dir, Direction::Up | Direction::Down);
    let forward = matches!(dir, Direction::Down | Direction::Right);
    let none = |ai: usize, note: String| -> R<Done> {
        let mut d = done("none");
        d.index = Some(ai);
        d.note = note;
        Ok(d)
    };
    let mut bar = None;
    if let Some(ai) = area_i {
        let afr = flat[ai].node.frame.unwrap_or_default();
        let kids: Vec<usize> = flat
            .iter()
            .filter(|f| f.parent == Some(ai))
            .map(|f| f.index)
            .collect();
        bar = kids.iter().copied().find(|&k| {
            flat[k].node.role == "AXScrollBar" && {
                let o = ax::attr_str(w.elements[k].0, "AXOrientation").unwrap_or_default();
                o == if vertical {
                    "AXVerticalOrientation"
                } else {
                    "AXHorizontalOrientation"
                }
            }
        });
        // 1. The scroll bar's value: exact, background, verified by reading it back.
        if let Some(b) = bar {
            if !flat[b].node.enabled {
                return none(
                    ai,
                    "nothing to scroll: the scroll bar is disabled (the content fits)".into(),
                );
            }
            let content = kids
                .iter()
                .copied()
                .filter(|&k| flat[k].node.role != "AXScrollBar")
                .filter_map(|k| flat[k].node.frame)
                .max_by(|a, b| (a.w * a.h).total_cmp(&(b.w * b.h)));
            let el = &w.elements[b];
            if let (Some(cf), Some(cur)) = (content, ax::attr_f64(el.0, "AXValue")) {
                let (vis, total) = if vertical { (afr.h, cf.h) } else { (afr.w, cf.w) };
                if total <= vis + 1.0 {
                    return none(ai, "nothing to scroll: the content fits".into());
                }
                let step = pages * vis * 0.9 / (total - vis);
                let want = (cur + if forward { step } else { -step }).clamp(0.0, 1.0);
                if (want - cur).abs() < 1e-6 {
                    return none(
                        ai,
                        format!("already at the {}", if forward { "end" } else { "start" }),
                    );
                }
                if ax::set_number(el.0, "AXValue", want) == 0
                    && ax::attr_f64(el.0, "AXValue").is_some_and(|v| (v - cur).abs() > 1e-6)
                {
                    let mut d = done("ax_scroll_bar");
                    d.index = Some(ai);
                    d.note = format!(
                        "position {:.2} → {:.2}",
                        cur,
                        ax::attr_f64(el.0, "AXValue").unwrap_or(want)
                    );
                    return Ok(d);
                }
            }
        }
        // 2. The scroll area's page actions (macOS 26 exposes them), whole pages only.
        let name = match dir {
            Direction::Up => "AXScrollUpByPage",
            Direction::Down => "AXScrollDownByPage",
            Direction::Left => "AXScrollLeftByPage",
            Direction::Right => "AXScrollRightByPage",
        };
        if flat[ai].node.has_action(name) && (pages - pages.round()).abs() < 1e-6 {
            let n = (pages.round() as usize).max(1);
            let mut err = 0;
            for _ in 0..n {
                err = ax::perform(&w.elements[ai], name, Some(1.0));
                if err != 0 {
                    break;
                }
            }
            if err == 0 {
                let mut d = done("ax_scroll_by_page");
                d.index = Some(ai);
                d.note = format!("{n} × {name}");
                return Ok(d);
            }
            if bar.is_none() {
                return none(
                    ai,
                    format!(
                        "nothing to scroll: no {} scroll bar and {name} refused (AXError {err})",
                        if vertical { "vertical" } else { "horizontal" }
                    ),
                );
            }
        }
    }
    // 3. A wheel at the point asked for, else the area, the element, or the window center
    //    (foreground). A point matters for custom views (a 3D viewport zooms where it is).
    let point = match t {
        Some(Target::Point { x, y }) => Some((*x, *y)),
        _ => None,
    };
    let (x, y) = match (point, area_i.and_then(|a| flat[a].node.frame), &at) {
        (Some(p), _, _) => p,
        (None, Some(f), _) => f.center(),
        (None, None, Some(e)) => center(e)?,
        (None, None, None) => w
            .root
            .frame
            .map(|f| (f.w / 2.0, f.h / 2.0))
            .unwrap_or((100.0, 100.0)),
    };
    let vis = area_i
        .and_then(|a| flat[a].node.frame)
        .map_or(400.0, |f| if vertical { f.h } else { f.w });
    let px = (pages * vis * 0.9).round() as i32;
    let sign = if forward { -1 } else { 1 };
    let (dy, dx) = if vertical { (sign * px, 0) } else { (0, sign * px) };
    let (gx, gy) = c.global(x, y);
    let smart_pref = c.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
    let bg_tgt = c.bg_target_containing(x, y);
    let wid = bg_tgt.map_or(0, |t| t.window_id);
    let route =
        bg_input::decide_system_pointer_route(smart_pref, c.use_mode(), c.has_foreground(), 0, wid);
    let (method, extra) = if route == PointerRoute::ForegroundLease {
        c.require_effect(NativeEffect::HidEventPost)?;
        c.foreground()?
            .wheel(gx, gy, dy, dx)
            .map_err(|m| fail(codes::POLICY, m))?;
        ("foreground_wheel", String::new())
    } else {
        if let Some(tgt) = bg_tgt {
            input::check_same_app_occlusion(c.pid(), tgt.window_id, gx, gy)
                .map_err(|m| fail(codes::POLICY, m))?;
        }
        let idle_guard = c.idle_guard_for(false);
        let pid = c.pid();
        let win = c.win.clone();
        let before_ax = c.obs.as_ref().map_or(0, Observer::events);
        let obs_ref = c.obs.as_ref();
        let fg_slot = &mut c.fg;
        let out = bg_input::dispatch_smart_pointer(
            route,
            &idle_guard,
            || {
                let tgt = bg_tgt.ok_or_else(|| {
                    BgInputError::InvalidTarget("scroll point outside window or no CGWindowID".into())
                })?;
                crate::overlay::move_to(gx, gy);
                let rep = BgPostEngine::system().scroll_signed(tgt, x, y, dy, dx)?;
                if !verify_signed_pointer_effect(obs_ref, before_ax, &rep) {
                    return Err(BgInputError::DeliveryFailed(
                        axle_core::input::POINTER_VERIFICATION_MISSED_REASON.into(),
                    ));
                }
                Ok(Some(rep.transport))
            },
            || {
                let tgt = bg_tgt.ok_or_else(|| {
                    BgInputError::InvalidTarget("scroll point outside window or no CGWindowID".into())
                })?;
                crate::overlay::move_to(gx, gy);
                BgPostEngine::system()
                    .scroll_signed(tgt, x, y, dy, dx)
                    .map(|r| (Some(r.transport), r))
            },
            |_, rep| verify_signed_pointer_effect(obs_ref, before_ax, rep),
            || {
                let mut fg = Foreground::new(pid);
                fg.enter_guarded(&win, &idle_guard)?;
                *fg_slot = Some(fg);
                fg_slot.as_mut().unwrap().wheel(gx, gy, dy, dx).map_err(|m| {
                    if stop::stopped() {
                        BgInputError::Stopped(m)
                    } else {
                        BgInputError::Refused(m)
                    }
                })?;
                Ok(None)
            },
        )
        .map_err(bg_err_to_fail)?;
        match out {
            SmartPointerOutcome::GhostDisplay { value } => (
                "bg_wheel",
                format!(" via ghost_display ({})", value.unwrap_or("SLEventPostToPid")),
            ),
            SmartPointerOutcome::SignedBackground { report, .. } => {
                ("bg_wheel", format!(" via {}", report.transport))
            }
            SmartPointerOutcome::Foreground { .. } => ("foreground_wheel", String::new()),
        }
    };
    let mut d = done(method);
    d.index = area_i;
    d.note = format!(
        "{px} px{}{extra}",
        if bar.is_some() {
            ""
        } else {
            " (no scroll bar seen)"
        }
    );
    Ok(d)
}

fn area(n: &Node) -> f64 {
    n.frame.map_or(0.0, |f| f.w * f.h)
}

/// Press a menu item by AX. An item that is disabled while the app is in the background (it
/// acts on the front window: Bold, Save, Close) is pressed with the app in front, when
/// `allow_front`; AXPress on a disabled item answers 0 and does nothing, so it is never sent.
/// On macOS 26+, AppKit may keep `AXEnabled = false` cached on a closed `NSMenu` even after the
/// window becomes key, so if the item stays disabled after activation we open its parent menu
/// chain (`parents`) once to force `-[NSMenu update]` / `validateMenuItem:`. Returns a note on how.
fn press_menu_item(
    c: &mut Ctx,
    find: &dyn Fn(&Ctx) -> Result<Ax, String>,
    parents: &[&str],
    what: &str,
    repeat: u32,
    allow_front: bool,
) -> R<String> {
    let mut item = find(c).map_err(|m| fail(codes::ACTION_FAILED, m))?;
    let mut note = String::new();
    let mut opened_top: Option<&str> = None;
    if !menu::enabled(&item) {
        if !allow_front {
            return Err(fail(
                codes::ACTION_FAILED,
                format!(
                    "{what} is disabled now{}",
                    if c.front() {
                        ""
                    } else {
                        " (some menu items act only on the app's front window: try front: true)"
                    }
                ),
            ));
        }
        let was_front = c.front();
        if !was_front {
            c.foreground_on_window()?;
        } else if let Some((id, title)) = c.other_main() {
            return Err(fail(
                codes::ACTION_FAILED,
                format!("refused: {what} would act on the app's main window {id} {:?}, and this window could not be made main; nothing was pressed", axle_core::serialize::clip(&title, 60)),
            ));
        }
        let t = Instant::now();
        let refresh_at = if was_front {
            Duration::from_millis(0)
        } else {
            Duration::from_millis(250)
        };
        let cap = if was_front {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(650)
        };
        loop {
            item = match find(c) {
                Ok(it) => it,
                Err(m) => {
                    if let Some(top) = opened_top {
                        menu::close_top(&c.ae, c.pid(), top);
                    }
                    return Err(fail(codes::ACTION_FAILED, m));
                }
            };
            if menu::enabled(&item) {
                break;
            }
            if opened_top.is_none()
                && !parents.is_empty()
                && t.elapsed() >= refresh_at
                && menu::open_chain(&c.ae, parents)
            {
                opened_top = parents.first().copied();
                c.pump_always(Duration::from_millis(120));
                continue;
            }
            if t.elapsed() > cap {
                if let Some(top) = opened_top {
                    menu::close_top(&c.ae, c.pid(), top);
                }
                return Err(fail(
                    codes::ACTION_FAILED,
                    if was_front {
                        format!("{what} is disabled now")
                    } else {
                        format!("{what} is disabled, also with the app in front; nothing was pressed")
                    },
                ));
            }
            c.pump_always(Duration::from_millis(30));
        }
        if !was_front {
            note = "disabled while the app is in the background (it acts on the front window), so pressed with the app in front".into();
        }
    } else {
        // In front or not, the item acts on the main window: make it ours first (Save, Close).
        if let Some((id, title)) = c.other_main() {
            return Err(fail(
                codes::ACTION_FAILED,
                format!("refused: {what} would act on the app's main window {id} {:?}, and this window could not be made main; nothing was pressed", axle_core::serialize::clip(&title, 60)),
            ));
        }
    }
    for _ in 0..repeat.max(1) {
        let e = ax::perform(&item, "AXPress", Some(0.5));
        if e != 0 && e != ax::AX_ERR_CANNOT_COMPLETE {
            if let Some(top) = opened_top.take() {
                menu::close_top(&c.ae, c.pid(), top);
            }
            return Err(fail(
                codes::ACTION_FAILED,
                format!("pressing {what} failed: AX error {e}"),
            ));
        }
        if opened_top.take().is_some() {
            wait_menu_closed(c, &item, Duration::from_millis(1000));
        } else {
            c.pump(Duration::from_millis(30));
        }
    }
    Ok(note)
}

/// Press the menu item that carries `chord` as its shortcut, by AX (works in the background,
/// where shortcuts posted to the pid are ignored). `Ok(None)`: no menu item carries it.
/// `Some((path, note))` otherwise.
fn menu_shortcut(
    c: &mut Ctx,
    chord: &str,
    repeat: u32,
    allow_front: bool,
) -> R<Option<(String, String)>> {
    let (flags, code, _) = input::parse_chord(chord).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    let key_name = if chord.ends_with("++") || chord == "+" {
        "+"
    } else {
        chord.rsplit('+').next().unwrap_or(chord)
    };
    let has = |f: u64| flags & f != 0;
    let (shift, opt, ctrl, cmd) = (
        has(input::FLAG_SHIFT),
        has(input::FLAG_OPT),
        has(input::FLAG_CTRL),
        has(input::FLAG_CMD),
    );
    let Some(s) = menu::find_shortcut(&c.ae, key_name, code, shift, opt, ctrl, cmd) else {
        return Ok(None);
    };
    let path_segs: Vec<&str> = s
        .path
        .split(" > ")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(reason) = axle_core::policy::destructive_menu_path(&path_segs) {
        return Err(fail(codes::POLICY, reason));
    }
    let parents = menu::parent_chain(&s.path);
    let find = |c: &Ctx| {
        menu::find_shortcut(&c.ae, key_name, code, shift, opt, ctrl, cmd)
            .map(|s| s.item)
            .ok_or_else(|| "the menu item went away".to_string())
    };
    let note = press_menu_item(
        c,
        &find,
        &parents,
        &format!("{:?} (the item for {chord})", s.path),
        repeat,
        allow_front,
    )?;
    Ok(Some((s.path, note)))
}

/// `menu` step: press the item at `path` (see `press_menu_item`).
fn menu_path(c: &mut Ctx, path: &[String]) -> R<Done> {
    let find = |c: &Ctx| menu::item(&c.ae, c.pid(), path);
    let parents: Vec<&str> = if path.len() > 1 {
        path[..path.len() - 1].iter().map(String::as_str).collect()
    } else {
        Vec::new()
    };
    let what = format!("menu item {:?}", path.join(" > "));
    let note = press_menu_item(c, &find, &parents, &what, 1, true)?;
    let mut d = done(if note.is_empty() { "menu" } else { "menu_front" });
    d.note = note;
    Ok(d)
}

/// A chord. A shortcut that a menu item carries presses that item by AX (background, and a
/// disabled item says so); `front` sends it at the HID level with the app in front; anything
/// else goes to the pid (text editing keys reach the focused element that way). Background
/// apps ignore menu shortcuts posted to their pid, so the menu lookup comes first.
fn key(c: &mut Ctx, chord: &str, repeat: u32, front: bool) -> R<Done> {
    let (flags, code, _) = input::parse_chord(chord).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    // Enforce system_chord and Destructive Hardlock on ALL paths (front, remote sheet,
    // menu_shortcut, and pid fallback) using parsed flags and key code.
    let mods = input::mods_of(flags);
    if let Some(why) = axle_core::input::system_chord(mods, code) {
        return Err(fail(
            codes::POLICY,
            format!("refused: {chord} {why} (a system shortcut)"),
        ));
    }
    if let Some(why) =
        axle_core::policy::destructive_chord_for_app(&policy::keys_of(&c.info), mods, code)
    {
        return Err(fail(codes::POLICY, format!("destructive hardlock: {why}")));
    }
    let printable = chord.chars().count() == 1 || chord.eq_ignore_ascii_case("space");
    let cmdish = flags & (input::FLAG_CMD | input::FLAG_CTRL) != 0;
    if printable && !cmdish && focused_is_secure(c) {
        return Err(fail(codes::POLICY, "refused: typing into a secure text field"));
    }
    let repeat = repeat.clamp(1, 100);
    // An out-of-process panel (the save panel) on this window takes every chord, as it would
    // from the keyboard: ⇧⌘G is its Go To, ⌘A selects its field, not the app's menu items.
    let remote_open = !front && remote_sheet(c);
    if cmdish && !front && !remote_open {
        if let Some((path, how)) = menu_shortcut(c, chord, repeat, true)? {
            let mut d = done(if how.is_empty() {
                "menu_shortcut"
            } else {
                "menu_shortcut_front"
            });
            d.note = if how.is_empty() {
                format!("pressed {path:?}")
            } else {
                format!("pressed {path:?}; {how}")
            };
            return Ok(d);
        }
    }
    if front {
        // On the parsed flags and key code, so spellings cannot slip past ("cmd+ ", "⌘+tab",
        // "cmd+$" is cmd+shift+4).
        if let Some(why) = axle_core::input::system_chord(input::mods_of(flags), code) {
            return Err(fail(
                codes::POLICY,
                format!("refused: {chord} {why} (a system shortcut)"),
            ));
        }
        let fg = c.foreground_explicit()?;
        fg.keys(chord, repeat).map_err(|m| fail(codes::POLICY, m))?;
        return Ok(done("foreground_keys"));
    }
    // Plain keys go where the app's keyboard focus is: it must be in this window.
    let k = if cmdish { None } else { Some(focus_here(c)?) };
    if remote_open || k.as_ref().is_some_and(|k| k.remote) {
        if let Some(why) = axle_core::input::system_chord(input::mods_of(flags), code) {
            return Err(fail(
                codes::POLICY,
                format!("refused: {chord} {why} (a system shortcut)"),
            ));
        }
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(100));
        // In the background the panel reported no focus, so the secure check had nothing to test.
        if printable && !cmdish && focused_is_secure(c) {
            return Err(fail(codes::POLICY, "refused: typing into a secure text field"));
        }
        let to = key_focus(c).ok().filter(|k| k.el.is_some() && !k.nothing);
        c.fg.as_mut()
            .unwrap()
            .keys(chord, repeat)
            .map_err(|m| fail(codes::POLICY, m))?;
        let mut d = done("foreground_keys");
        d.index = to.as_ref().and_then(|k| k.index);
        let what = to
            .map(|k| format!("to {}, in an out-of-process panel", k.describe()))
            .unwrap_or_else(|| "an out-of-process panel is open on this window".into());
        d.note = format!(
            "{what}: keys posted to the app do not reach it, so it was sent with the app in front"
        );
        return Ok(d);
    }
    c.make_main();
    c.check_physical_modifiers()?;
    if let Some(tgt) = c.bg_target() {
        if c.allows_experimental_skylight() && BgPostEngine::system().is_bg_keyboard_available() {
            BgPostEngine::system()
                .key_chord(tgt, chord, repeat)
                .map_err(bg_err_to_fail)?;
        } else {
            input::chord_to_pid(c.pid(), chord, repeat).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
        }
    } else {
        input::chord_to_pid(c.pid(), chord, repeat).map_err(|e| fail(codes::INVALID_PARAMS, e))?;
    }
    let mut d = done("keys_to_pid");
    if cmdish {
        d.note = "no menu item carries this shortcut; sent to the pid (if nothing changed, retry with front: true)".into();
    } else if let Some(k) = k.filter(|k| k.el.is_some()) {
        d.index = k.index;
        d.note = format!("to {}", k.describe());
    }
    Ok(d)
}

/// Focus the target (if any) and refuse secure fields.
fn focus_for_text(c: &mut Ctx, t: Option<&Target>) -> R<Option<El>> {
    c.make_main();
    let e = match t {
        Some(t) => {
            let w = c.fresh()?;
            let e = element(c, &w, t)?;
            secure_guard(&e.node)?;
            if let Some(f) = e.node.frame.filter(|f| !f.is_empty()) {
                let (cx, cy) = f.center();
                let (gx, gy) = c.global(cx, cy);
                crate::overlay::move_to(gx, gy);
            }
            ax::set_bool(e.el.0, "AXFocused", true);
            std::thread::sleep(Duration::from_millis(40));
            Some(e)
        }
        None => None,
    };
    if focused_is_secure(c) {
        return Err(fail(
            codes::POLICY,
            "refused: the focused element is a secure text field",
        ));
    }
    Ok(e)
}

// ---------- keyboard focus ----------

/// Where the app's keyboard focus is (`AXFocusedUIElement`) relative to the batch's window:
/// keys posted to the pid go there.
struct KeyFocus {
    el: Option<Ax>,
    /// Its index in a fresh walk of the batch's window, when it is inside it.
    index: Option<usize>,
    node: Option<Node>,
    /// It sits in another window of the app: that window's id and title.
    elsewhere: Option<(u32, String)>,
    /// An out-of-process panel has the keys: the focus is inside a sheet of the batch's window
    /// but in no AX window of its own, or such a sheet is open on the window (the save panel
    /// and its Go To sheet; while the app is in the background it may report no focus at all).
    /// Keys posted to the pid never reach it; HID keys with the app in front do.
    remote: bool,
    /// Only a window or a sheet has the focus: no element inside it does.
    nothing: bool,
}

/// `TextField "name"`: a node's role and label, for notes.
fn short(n: &Node) -> String {
    let role = n.role.trim_start_matches("AX");
    match n.label() {
        Some(l) => format!("{role} {:?}", axle_core::serialize::clip(l, 40)),
        None => role.to_string(),
    }
}

impl KeyFocus {
    fn describe(&self) -> String {
        match (&self.index, &self.node, &self.elsewhere) {
            (Some(i), Some(n), _) => format!("[{i}] {}", short(n)),
            (_, Some(n), Some((id, _))) => format!("{} in window {id}", short(n)),
            (_, Some(n), None) => short(n),
            _ => "no element".into(),
        }
    }

    /// The focused element's text, when it is a text input that shows one.
    fn text(&self) -> Option<String> {
        let el = self.el.as_ref()?;
        let n = self.node.as_ref()?;
        let texty = matches!(
            n.role.as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
        );
        texty.then(|| ax::attr_full_string(el.0, "AXValue")).flatten()
    }
}

fn in_sheet(flat: &[axle_core::Flat<'_>], mut i: usize) -> bool {
    while let Some(p) = flat[i].parent {
        if flat[p].node.role == "AXSheet" {
            return true;
        }
        i = p;
    }
    false
}

/// An out-of-process sheet is open on the batch's window (the system save panel on macOS 26):
/// an AXSheet whose elements report no AXWindow. An in-process sheet's elements report the
/// window they sit in; both kinds are windows of the app's own pid, so that cannot tell them apart.
fn remote_sheet(c: &Ctx) -> bool {
    ax::children_of(c.win.0, "AXChildren").iter().any(|k| {
        ax::attr_str(k.0, "AXRole").as_deref() == Some("AXSheet") && {
            let kids = ax::children_of(k.0, "AXChildren");
            !kids.is_empty()
                && kids
                    .iter()
                    .take(4)
                    .all(|x| ax::attr_elem(x.0, "AXWindow").is_none())
        }
    })
}

fn key_focus(c: &Ctx) -> R<KeyFocus> {
    let mut k = KeyFocus {
        el: None,
        index: None,
        node: None,
        elsewhere: None,
        remote: remote_sheet(c),
        nothing: false,
    };
    let Some(f) = ax::attr_elem(c.ae.0, "AXFocusedUIElement") else {
        return Ok(k);
    };
    let w = c.fresh()?;
    let flat = flatten(&w.root);
    k.index = w.elements.iter().position(|e| ax::same(e, &f));
    let fwin = ax::attr_elem(f.0, "AXWindow");
    k.node = Some(match k.index {
        Some(i) => strip(flat[i].node),
        None => {
            let mut n = Node::new(&ax::attr_str(f.0, "AXRole").unwrap_or_else(|| "AXUnknown".into()));
            n.title = ax::attr_str(f.0, "AXTitle");
            n.description = ax::attr_str(f.0, "AXDescription");
            n.identifier = ax::attr_str(f.0, "AXIdentifier");
            n
        }
    });
    if k.index.is_none() {
        if let Some(fw) = &fwin {
            let id = ax::window_id(fw);
            if id != 0
                && id != ax::window_id(&c.win)
                && ax::children_of(c.ae.0, "AXWindows")
                    .iter()
                    .any(|x| ax::window_id(x) == id)
            {
                k.elsewhere = Some((id, ax::attr_str(fw.0, "AXTitle").unwrap_or_default()));
            }
        }
    }
    k.remote |= fwin.is_none() && k.index.is_some_and(|i| in_sheet(&flat, i));
    k.nothing = k
        .node
        .as_ref()
        .is_some_and(|n| matches!(n.role.as_str(), "AXWindow" | "AXSheet" | "AXApplication"));
    k.el = Some(f);
    Ok(k)
}

/// Before sending keys to the pid: the focus must be in this window. If it is in another window
/// of the app, make ours main and look again; if it stays there, refuse (the keys would land in
/// another document).
fn focus_here(c: &mut Ctx) -> R<KeyFocus> {
    let mut k = key_focus(c)?;
    if k.remote {
        // Keys go with the app in front, to this window (foreground_on_window checks that).
        return Ok(k);
    }
    if k.elsewhere.is_some() {
        c.make_main();
        c.pump_always(Duration::from_millis(40));
        k = key_focus(c)?;
    }
    if let Some((id, title)) = &k.elsewhere {
        return Err(fail(
            codes::ACTION_FAILED,
            format!(
                "refused: the app's keyboard focus is in its window {id} {:?}, not this one ({}), so the keys would land there; nothing was sent. Act on window {id}, or click into this window first",
                axle_core::serialize::clip(title, 60),
                ax::window_id(&c.win)
            ),
        ));
    }
    Ok(k)
}

/// Is `d` the element `a` or inside it (by AXParent).
fn ax_within(a: &Ax, d: &Ax) -> bool {
    if ax::same(a, d) {
        return true;
    }
    let mut p = ax::attr_elem(d.0, "AXParent");
    for _ in 0..40 {
        match p {
            Some(x) if ax::same(a, &x) => return true,
            Some(x) => p = ax::attr_elem(x.0, "AXParent"),
            None => return false,
        }
    }
    false
}

/// One element holds the other (a field and its inner text view, a web area and its field).
fn ax_related(a: &Ax, b: &Ax) -> bool {
    ax_within(a, b) || ax_within(b, a)
}

/// Type text, then check it arrived: the focused element's text must change (polled, as the
/// app may apply keys late). Keys go to the pid; a field in an out-of-process panel gets HID
/// keys with the app in front. Refused before sending when the focus is in another window or
/// on no element, or when a target did not take the focus.
fn type_text(c: &mut Ctx, text: &str, t: Option<&Target>) -> R<Done> {
    let target = focus_for_text(c, t)?;
    let mut k = focus_here(c)?;
    let remote = k.remote;
    if remote {
        // In front, the panel reports its focused field: look again, to check the typing.
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(150));
        // In the background the panel reported no focus, so the secure check had nothing to test.
        if focused_is_secure(c) {
            return Err(fail(
                codes::POLICY,
                "refused: the focused element is a secure text field",
            ));
        }
        k = key_focus(c)?;
    }
    // Elements, not indices: the walks before and after focusing may number them differently.
    if let (Some(e), Some(f), Some(_)) = (&target, &k.el, k.index) {
        if !ax_related(&e.el, f) {
            return Err(fail(
                codes::ACTION_FAILED,
                format!(
                    "refused: [{}] did not take the keyboard focus (it is on {}); nothing was typed",
                    e.i,
                    k.describe()
                ),
            ));
        }
    }
    if k.nothing {
        return Err(fail(
            codes::ACTION_FAILED,
            format!("refused: no element has the keyboard focus (only {}), so the keys would go nowhere; give `type` a target, or wait_for the field to take the focus; nothing was typed", k.describe()),
        ));
    }
    let before = k.text();
    let sel_before =
        k.el.as_ref()
            .and_then(|f| ax::attr_full_string(f.0, "AXSelectedText"));
    let (n, method) = if remote {
        let n =
            c.fg.as_mut()
                .unwrap()
                .type_text(text)
                .map_err(|m| fail(codes::POLICY, m))?;
        (n, "foreground_keys")
    } else if let Some(tgt) = c.bg_target() {
        c.check_physical_modifiers()?;
        let n = if c.allows_experimental_skylight() && BgPostEngine::system().is_bg_keyboard_available()
        {
            BgPostEngine::system()
                .type_text(tgt, text)
                .map_err(bg_err_to_fail)?
        } else {
            input::type_to_pid(c.pid(), text)
        };
        (n, "keys_to_pid")
    } else {
        c.check_physical_modifiers()?;
        (input::type_to_pid(c.pid(), text), "keys_to_pid")
    };
    if crate::stop::stopped() {
        return Err(stopped_fail(format!(
            "typed {n} of {} chars",
            text.chars().count()
        )));
    }
    let mut d = done(method);
    let into = format!("into {}", k.describe());
    let route = if remote {
        "; the field is in an out-of-process panel, which keys posted to the app do not reach, so it was typed with the app in front"
    } else {
        ""
    };
    d.note = match (&k.el, before) {
        (Some(f), Some(b)) => {
            let t0 = Instant::now();
            let mut now = ax::attr_full_string(f.0, "AXValue");
            while now.as_deref() == Some(b.as_str()) && t0.elapsed() < Duration::from_millis(600) {
                c.pump_always(Duration::from_millis(25));
                now = ax::attr_full_string(f.0, "AXValue");
            }
            let same_text = sel_before.as_deref() == Some(text);
            let moves_focus = text.contains(['\n', '\r', '\t']);
            if now.as_deref() == Some(b.as_str()) && !same_text && !moves_focus {
                return Err(fail(
                    codes::ACTION_FAILED,
                    format!(
                        "typed {n} chars, but {} did not change: the keys did not reach it ({method}). Use set_value on it, or paste; check the field before going on",
                        k.describe()
                    ),
                ));
            }
            if now.is_none() && !ax::alive(f.0) {
                format!("{into}, which went away while typing{route}")
            } else if now.as_deref() == Some(b.as_str()) {
                format!("{into}; unverified: its text did not change (the text has Return or Tab, or already was selected){route}")
            } else {
                format!("{into}{route}")
            }
        }
        (Some(_), None) => format!("{into}; unverified: it shows no text to check{route}"),
        (None, _) => format!("unverified: the app reports no focused element{route}"),
    };
    Ok(match target {
        Some(e) => with(d, &e),
        None => {
            d.index = k.index;
            d
        }
    })
}

fn focused_value(c: &Ctx) -> Option<String> {
    ax::attr_elem(c.ae.0, "AXFocusedUIElement").and_then(|f| ax::attr_full_string(f.0, "AXValue"))
}

/// Insert `text` at the selection. In order: set AXSelectedText on the focused element
/// (background, the pasteboard is never touched); press Edit > Paste by AX when enabled; cmd+v
/// with the app in front. The last two put the text on the pasteboard and restore the user's
/// items once the paste visibly landed.
fn paste(c: &mut Ctx, text: &str, t: Option<&Target>) -> R<Done> {
    let e = focus_for_text(c, t)?;
    let finish = |d: Done, e: Option<El>| match e {
        Some(e) => with(d, &e),
        None => d,
    };
    if let Some(f) = ax::attr_elem(c.ae.0, "AXFocusedUIElement") {
        if ax::is_settable(f.0, "AXSelectedText") {
            // The selection already is the text: pasting it changes nothing, and the value
            // check below could not see the paste.
            if ax::attr_full_string(f.0, "AXSelectedText").as_deref() == Some(text) {
                let mut d = done("ax_selected_text");
                d.note = "the selection already is this text; nothing to change".into();
                return Ok(finish(d, e));
            }
            let before = ax::attr_full_string(f.0, "AXValue");
            if ax::set_string(f.0, "AXSelectedText", text) == 0 {
                c.pump_always(Duration::from_millis(30));
                let now = ax::attr_full_string(f.0, "AXValue");
                // Any change means the insert happened: never fall through and paste twice.
                if now != before {
                    let mut d = done("ax_selected_text");
                    d.note = if now.as_deref().is_some_and(|v| v.contains(text)) {
                        "inserted at the selection by AX; the pasteboard was not used".into()
                    } else {
                        "inserted by AX, but the field changed the text (a single-line field drops newlines, for one); the pasteboard was not used".into()
                    };
                    return Ok(finish(d, e));
                }
            }
        }
    }
    // An out-of-process panel (the save panel) takes the paste only from the keyboard with the
    // app in front; the app's Edit > Paste would go to the document. In front the panel reports
    // its field, so the secure check and the value check see it.
    let remote = remote_sheet(c);
    if remote {
        c.foreground_on_window()?;
        c.pump_always(Duration::from_millis(100));
        if focused_is_secure(c) {
            return Err(fail(
                codes::POLICY,
                "refused: the focused element is a secure text field",
            ));
        }
    }
    // Read right before the clipboard path, so a change above cannot count as evidence.
    c.require_effect(NativeEffect::PasteboardMutate)?;
    let before = focused_value(c);
    let edits0 = c.obs.as_ref().map_or(0, Observer::edits);
    let mut saved = clip::save();
    clip::put_text(&mut saved, text);
    // Edit > Paste by AX when enabled (background); else cmd+v with the app in front (a
    // background app ignores shortcuts posted to its pid, and its Paste item is disabled).
    let r: Result<&'static str, Fail> = match if remote {
        Ok(None)
    } else {
        menu_shortcut(c, "cmd+v", 1, true)
    } {
        Ok(Some(_)) => Ok("paste_menu"),
        Ok(None) | Err(_) => c
            .foreground()
            .and_then(|fg| fg.keys("cmd+v", 1).map_err(|m| fail(codes::POLICY, m)))
            .map(|_| "paste_foreground_keys"),
    };
    // Put the user's items back only once the paste visibly landed (the focused value changed,
    // or the app reported an edit): restoring too early would paste the user's own clipboard.
    // A stop does not cut this wait short (bounded at 3 s).
    let since = Instant::now();
    let mut landed = false;
    while r.is_ok() && since.elapsed() < Duration::from_millis(3000) {
        c.pump_always(Duration::from_millis(20));
        let edited = c.obs.as_ref().is_some_and(|o| o.edits() > edits0);
        if focused_value(c) != before || (edited && since.elapsed() > Duration::from_millis(100)) {
            landed = true;
            break;
        }
    }
    c.pump_always(Duration::from_millis(80));
    let restored = clip::restore(&saved);
    let how = r?;
    let check = if restored {
        clip::verify(&saved)
    } else {
        Err("someone else changed the pasteboard meanwhile; left as is".into())
    };
    let mut d = done(how);
    d.note = format!(
        "{}; pasteboard: {}",
        if landed {
            "paste landed"
        } else {
            "paste NOT confirmed within 3 s"
        },
        match &check {
            Ok(m) | Err(m) => m.as_str(),
        }
    );
    if !landed {
        return Err(fail(codes::ACTION_FAILED, d.note));
    }
    Ok(finish(d, e))
}

/// "60 s", "2.5 s".
fn secs(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

/// The step error for a stop (Esc or `axle stop`).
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

fn wait_for(c: &mut Ctx, q: &Query, gone: bool, timeout_ms: Option<u64>) -> R<Done> {
    let cap = Duration::from_millis(timeout_ms.unwrap_or(5000).min(WAIT_CAP_MS));
    let t = Instant::now();
    loop {
        if stop::stopped() {
            return Err(stopped_fail(format!("while waiting for {}", show_query(q))));
        }
        let w = c.fresh()?;
        let flat = flatten(&w.root);
        let hits = query::find(&flat, &spec(q));
        let hit = match q.nth {
            Some(n) => hits.get(n).copied(),
            None => hits.first().copied(),
        };
        if hit.is_some() != gone {
            let mut d = done("poll");
            d.index = hit;
            d.note = format!("after {} ms", t.elapsed().as_millis());
            return Ok(d);
        }
        if t.elapsed() >= cap {
            return Err(fail(
                codes::TIMEOUT,
                format!(
                    "{} {} within {} ms",
                    show_query(q),
                    if gone { "still there" } else { "did not appear" },
                    cap.as_millis()
                ),
            ));
        }
        c.pump(Duration::from_millis(100));
    }
}

fn wait_for_text(c: &mut Ctx, tt: &TextTarget, gone: bool, timeout_ms: Option<u64>) -> R<Done> {
    let cap = Duration::from_millis(timeout_ms.unwrap_or(5000).min(WAIT_CAP_MS));
    let t = Instant::now();
    // Any match counts, so the first one is enough (nth 0); offsets do not matter here.
    let probe = TextTarget {
        nth: Some(tt.nth.unwrap_or(0)),
        dx: 0.0,
        dy: 0.0,
        ..tt.clone()
    };
    loop {
        if stop::stopped() {
            return Err(stopped_fail(format!(
                "while waiting for text {:?}",
                axle_core::serialize::clip(&tt.text, 60)
            )));
        }
        let w = c.fresh()?;
        let found = match text_hit(c, &w, &probe) {
            Ok(_) => true,
            Err(Fail(e)) if e.code == codes::QUERY => {
                c.notes.borrow_mut().clear();
                false
            }
            Err(f) => return Err(f),
        };
        if found != gone {
            let mut d = done("ocr_poll");
            d.note = format!("after {} ms", t.elapsed().as_millis());
            if gone {
                c.notes.borrow_mut().clear();
            }
            return Ok(d);
        }
        if t.elapsed() >= cap {
            c.notes.borrow_mut().clear();
            let what = format!("text {:?}", axle_core::serialize::clip(&tt.text, 60));
            return Err(fail(
                codes::TIMEOUT,
                format!(
                    "{what} {} within {} ms",
                    if gone { "still there" } else { "did not appear" },
                    cap.as_millis()
                ),
            ));
        }
        c.pump(Duration::from_millis(150));
    }
}

/// Lines of an element's text (its value, else its title or description): the last `tail`
/// (default 40) or the first `head`, at most `READ_CAP` characters. A text target reads the
/// matched OCR line. Secure fields are refused.
fn read(c: &mut Ctx, t: &Target, tail: Option<usize>, head: Option<usize>) -> R<Done> {
    let w = c.fresh()?;
    let (text, mut d) = match t {
        Target::Text(tt) => {
            let h = text_hit(c, &w, tt)?;
            (h.line.text, done("ocr"))
        }
        _ => {
            let e = element(c, &w, t)?;
            if is_secure(&e.node) {
                return Err(fail(
                    codes::POLICY,
                    format!("refused: [{}] is a secure text field; axle never reads one", e.i),
                ));
            }
            let n = &e.node;
            // The walked value is clipped (start and end); a log needs all of it.
            // A heading reads as its section; an element with no text of its own (a web
            // paragraph: runs and links) as the text inside it.
            let flat = flatten(&w.root);
            if let Some(t) = axle_core::readtext::read_text(&flat, e.i) {
                let how = if n.role == "AXHeading" {
                    "ax_section"
                } else {
                    "ax_subtree"
                };
                (t, with(done(how), &e))
            } else {
                let value = ax::full_value(e.el.0)
                    .filter(|s| !s.is_empty())
                    .or_else(|| n.value.clone());
                let text = [&value, &n.title, &n.description]
                    .into_iter()
                    .find_map(|v| v.clone().filter(|s| !s.is_empty()))
                    .unwrap_or_default();
                (text, with(done("ax_value"), &e))
            }
        }
    };
    // A log is read from its end; a section or a paragraph from its start.
    let head = if tail.is_none()
        && head.is_none()
        && matches!(d.method.as_deref(), Some("ax_section" | "ax_subtree"))
    {
        Some(40)
    } else {
        head
    };
    let all: Vec<&str> = text.lines().collect();
    let total = all.len();
    let picked: Vec<&str> = match head {
        Some(hn) => all.iter().take(hn.max(1)).copied().collect(),
        None => {
            let k = tail.unwrap_or(40).max(1);
            all[total.saturating_sub(k)..].to_vec()
        }
    };
    let mut out = picked.join("\n");
    let mut cut = false;
    if out.chars().count() > READ_CAP {
        cut = true;
        out = if head.is_some() {
            out.chars().take(READ_CAP).collect()
        } else {
            let n = out.chars().count();
            out.chars().skip(n - READ_CAP).collect()
        };
    }
    d.note = format!(
        "{} of {} lines{}",
        picked.len(),
        total,
        if cut {
            format!(", clipped to {READ_CAP} chars")
        } else {
            String::new()
        }
    );
    d.text = Some(out);
    Ok(d)
}

const READ_CAP: usize = 4000;

/// The app and this window in front for the rest of the batch; the user's front app comes back
/// after it, unless `stay`.
fn raise(c: &mut Ctx, stay: bool) -> R<Done> {
    c.require_effect(NativeEffect::AxRaise)?;
    c.foreground_explicit()?;
    if let Some(fg) = c.fg.as_mut() {
        fg.keep_front |= stay;
    }
    ax::perform(&c.win, "AXRaise", None);
    let mut d = done("activate_raise");
    d.note = if stay {
        "the app stays in front after the batch".into()
    } else {
        "brought to front under ForegroundExplicit (no automatic host focus reactivation on release)"
            .into()
    };
    Ok(d)
}

fn wait_for_change(c: &mut Ctx, watch: &axle_proto::WatchKind, timeout_ms: Option<u64>) -> R<Done> {
    match crate::watcher::run_watch(&c.info.name, &c.win, c.obs.as_ref(), watch, timeout_ms) {
        Ok(ok) => {
            let mut d = done(ok.method);
            d.note = format!("{} ({} ms)", ok.reason, ok.elapsed_ms);
            d.verification = Some(axle_core::watch::format_watch_confirmation(
                ok.elapsed_ms,
                &ok.reason,
            ));
            Ok(d)
        }
        Err(crate::watcher::WatchError::Invalid(m)) => Err(fail(codes::INVALID_PARAMS, m)),
        Err(crate::watcher::WatchError::Capture(m)) => Err(fail(codes::CAPTURE, m)),
        Err(crate::watcher::WatchError::WindowGone) => {
            Err(fail(codes::WINDOW_GONE, "the window closed while watching"))
        }
        Err(crate::watcher::WatchError::Stopped { elapsed_ms }) => Err(stopped_fail(format!(
            "while watching {} after {elapsed_ms} ms",
            watch.log_safe_description()
        ))),
        Err(crate::watcher::WatchError::Cancelled { elapsed_ms }) => Err(fail(
            codes::STOPPED,
            format!(
                "watcher cancelled by user after {elapsed_ms} ms; the rest of the batch did not run"
            ),
        )),
        Err(crate::watcher::WatchError::TimedOut { reason, .. }) => Err(fail(codes::TIMEOUT, reason)),
        Err(crate::watcher::WatchError::Failed(m)) => Err(fail(codes::ACTION_FAILED, m)),
    }
}

fn run_step(c: &mut Ctx, s: &Step) -> R<Done> {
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

pub fn act(p: &ActParams) -> Result<ActResult, RpcError> {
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
    crate::overlay::set_target_window_frame(ax::screen_frame(win.0));
    ax::warm(&ae, &win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH);
    // Windows that existed before the batch: the snapshot follows focus only to a new one.
    let before: Vec<u32> = ax::children_of(ae.0, "AXWindows")
        .iter()
        .map(ax::window_id)
        .collect();
    let obs = Observer::new(info.pid);
    let _ = exec_state.transition(ExecutionState::BackgroundExecuting);
    let mut c = Ctx {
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
        &c,
        &mut results,
        probes,
        prev_root.as_ref(),
        pre_drop_focus.as_ref(),
        snapshot.as_ref(),
        pixels.as_ref(),
        &settle,
        &new_windows,
        &popups,
    );
    let _ = fence.evaluate(stop::input_epochs());
    let integrity: BatchIntegrity = fence.integrity();
    let test_valid = integrity.is_clean();
    let _ = c.exec_state.transition(if stopped_at.is_none() && test_valid {
        ExecutionState::Completed
    } else {
        ExecutionState::Failed
    });
    Ok(ActResult {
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

// ---------- post-step verification probes ----------

struct FocusProbe {
    front: bool,
    el: Option<Ax>,
    value: Option<String>,
    selected: Option<String>,
}

struct PreStepSnap {
    ev0: u64,
    ed0: u64,
    in_bg0: bool,
    foc0: Option<FocusProbe>,
    wins0: Vec<u32>,
    pops0: Vec<u32>,
    has_custom_ui: bool,
    passive_verify: bool,
}

struct StepProbe {
    action: ActionKind,
    target: TargetKind,
    ev: StepEvidence,
    foc0: Option<FocusProbe>,
    pops0: Vec<u32>,
    pending_final_diff: bool,
    passive_verify: bool,
}

fn is_passive_step(s: &Step) -> bool {
    matches!(
        s,
        Step::Read { .. }
            | Step::WaitFor { .. }
            | Step::WaitForChange { .. }
            | Step::Wait { .. }
            | Step::Raise { .. }
    )
}

fn focus_probe(c: &Ctx) -> FocusProbe {
    let front = c.front();
    let el = ax::attr_elem(c.ae.0, "AXFocusedUIElement");
    let (value, selected) = match &el {
        Some(f) => {
            let secure = ax::attr_str(f.0, "AXRole").as_deref() == Some("AXSecureTextField")
                || ax::attr_str(f.0, "AXSubrole").as_deref() == Some("AXSecureTextField");
            if secure {
                (None, None)
            } else {
                (
                    ax::attr_full_string(f.0, "AXValue"),
                    ax::attr_full_string(f.0, "AXSelectedText"),
                )
            }
        }
        None => (None, None),
    };
    FocusProbe {
        front,
        el,
        value,
        selected,
    }
}

fn window_ids(ae: &Ax) -> Vec<u32> {
    ax::children_of(ae.0, "AXWindows")
        .iter()
        .map(ax::window_id)
        .filter(|&id| id != 0)
        .collect()
}

fn popup_ids(c: &Ctx) -> Vec<u32> {
    if ax::alive(c.win.0) {
        ax::popup_infos(&c.ae, c.info.pid, c.origin())
            .into_iter()
            .map(|p| p.id)
            .collect()
    } else {
        Vec::new()
    }
}

fn target_kind_of_target(t: &Target) -> TargetKind {
    match t {
        Target::Index { .. } | Target::Query(_) => TargetKind::AxElement,
        Target::Point { .. } => TargetKind::Point,
        Target::Text(_) => TargetKind::OcrText,
    }
}

fn target_kind_of(s: &Step) -> TargetKind {
    match s {
        Step::Press { target, .. }
        | Step::Click { target, .. }
        | Step::SetValue { target, .. }
        | Step::SelectText { target, .. }
        | Step::Action { target, .. }
        | Step::Focus { target }
        | Step::Read { target, .. } => target_kind_of_target(target),
        Step::Drag { path, .. } => path
            .first()
            .map(target_kind_of_target)
            .unwrap_or(TargetKind::Point),
        Step::Scroll { target: Some(t), .. }
        | Step::Type { target: Some(t), .. }
        | Step::Paste { target: Some(t), .. } => target_kind_of_target(t),
        Step::Menu { .. } => TargetKind::MenuPath,
        Step::Scroll { target: None, .. }
        | Step::Key { .. }
        | Step::Type { target: None, .. }
        | Step::Paste { target: None, .. }
        | Step::WaitFor { .. }
        | Step::WaitForChange { .. }
        | Step::Wait { .. }
        | Step::Raise { .. } => TargetKind::WindowOrFocus,
    }
}

fn target_point_of(s: &Step) -> Option<(f64, f64)> {
    let pt = |t: &Target| match t {
        Target::Point { x, y } => Some((*x, *y)),
        _ => None,
    };
    match s {
        Step::Press { target, .. }
        | Step::Click { target, .. }
        | Step::Scroll {
            target: Some(target), ..
        } => pt(target),
        Step::Drag { path, .. } => path.first().and_then(pt),
        _ => None,
    }
}

/// Pure focus-delta classification used by `apply_focus_delta` (kept pure for headless unit tests).
///
/// Rules:
/// - `focus_changed`: when pre and post activation states match, any element-presence or identity
///   change counts. When activation states differ (e.g. background vs temporarily frontmost), ignore
///   `(None, Some)` / `(Some, None)` transitions because apps often hide `AXFocusedUIElement` in
///   background; only distinct `Some` elements or selection changes on the same element count.
/// - `target_value_changed`: only inferred when pre and post refer to the **same** focused element
///   (never when focus moved to a different element or from `None`).
#[allow(clippy::too_many_arguments)]
fn apply_focus_values(
    ev: &mut StepEvidence,
    same_activation: bool,
    has_pre: bool,
    has_post: bool,
    same_el: bool,
    val0: Option<&str>,
    val1: Option<&str>,
    sel0: Option<&str>,
    sel1: Option<&str>,
) {
    let both = has_pre && has_post;
    let el_changed = if both {
        !same_el
    } else if same_activation {
        has_pre != has_post
    } else {
        // Mismatched activation state: (None, Some) or (Some, None) is often just AppKit
        // exposing AXFocusedUIElement only while active, not a real focus change.
        false
    };
    let same_focus_el = both && same_el;
    let sel_changed = same_focus_el && sel0 != sel1;
    if el_changed || sel_changed {
        ev.focus_changed = Some(true);
    }
    if same_focus_el && val0 != val1 {
        ev.target_value_changed = Some(true);
    }
}

fn apply_focus_delta(ev: &mut StepEvidence, foc0: &FocusProbe, foc1: &FocusProbe) {
    let same_el = match (&foc0.el, &foc1.el) {
        (Some(a), Some(b)) => ax::same(a, b),
        _ => false,
    };
    apply_focus_values(
        ev,
        foc0.front == foc1.front,
        foc0.el.is_some(),
        foc1.el.is_some(),
        same_el,
        foc0.value.as_deref(),
        foc1.value.as_deref(),
        foc0.selected.as_deref(),
        foc1.selected.as_deref(),
    );
}

fn collect_step_probe(
    c: &Ctx,
    s: &Step,
    res: &StepResult,
    pre: PreStepSnap,
    step_settle: Option<&SettleResult>,
    prev_root: &mut Option<Node>,
    is_last: bool,
) -> StepProbe {
    let action = ActionKind::from_op(s.op()).unwrap_or(if matches!(s, Step::WaitForChange { .. }) {
        ActionKind::WaitFor
    } else {
        ActionKind::Action
    });
    let target = target_kind_of(s);
    let mut ev = StepEvidence {
        app: Some(c.info.name.clone()),
        method: res.method.clone(),
        has_custom_ui: pre.has_custom_ui,
        ax_tree_observed: prev_root.is_some(),
        in_background: pre.in_bg0
            && !res.method.as_deref().is_some_and(|m| {
                m.contains("front") || m.contains("foreground") || m.contains("activate")
            }),
        target_point: target_point_of(s),
        target_index: res.index,
        chord: match s {
            Step::Key { chord, .. } => Some(chord.clone()),
            _ => None,
        },
        ..Default::default()
    };

    if res.method.as_deref() == Some("none") {
        ev.intentional_noop = true;
    }

    if pre.passive_verify {
        return StepProbe {
            action,
            target,
            ev,
            foc0: None,
            pops0: Vec::new(),
            pending_final_diff: false,
            passive_verify: true,
        };
    }

    ev.ax_events = c.obs.as_ref().map_or(0, Observer::events).saturating_sub(pre.ev0);
    ev.ax_edits = c.obs.as_ref().map_or(0, Observer::edits).saturating_sub(pre.ed0);
    if let Some(st) = step_settle {
        ev.settle_capped |= st.capped;
    }

    let win_alive = ax::alive(c.win.0);
    if !win_alive {
        ev.window_closed = true;
    } else {
        let wins1 = window_ids(&c.ae);
        if wins1.iter().any(|id| !pre.wins0.contains(id)) {
            ev.new_window_opened = true;
        }
        let pops1 = popup_ids(c);
        if pops1 != pre.pops0 {
            ev.menu_or_popup_changed = true;
        }
        // For the last step, defer focus comparison until `finalize_verifications` so it compares
        // post-settle focus in a matching activation state (after `c.fg` restores background apps).
        if !is_last {
            if let Some(f0) = &pre.foc0 {
                let f1 = focus_probe(c);
                apply_focus_delta(&mut ev, f0, &f1);
            }
        }
    }

    // Method-specific verified signals already checked inside step execution.
    match s {
        Step::Paste { .. } => {
            if res.note.contains("already is this text") {
                ev.intentional_noop = true;
            } else if res.method.as_deref() == Some("ax_selected_text")
                || res.note.contains("paste landed")
            {
                ev.clipboard_confirmed = true;
            }
        }
        Step::Type { .. } => {
            if res.note.contains("unverified: its text did not change") {
                ev.target_value_changed = Some(false);
            } else if !res.note.contains("unverified:") {
                ev.target_value_changed = Some(true);
            }
        }
        Step::SetValue { .. } if res.method.as_deref() == Some("focus_keys") => {
            ev.target_value_changed = Some(true);
        }
        _ => {}
    }

    let mut pending_final_diff = false;
    let already_has_positive_evidence = ev.ax_events > 0
        || ev.target_value_changed == Some(true)
        || ev.focus_changed == Some(true)
        || ev.new_window_opened
        || ev.menu_or_popup_changed
        || ev.clipboard_confirmed
        || ev.intentional_noop
        || matches!(s, Step::SelectText { .. } | Step::Raise { .. });
    if !is_last && win_alive && !stop::stopped() && !already_has_positive_evidence {
        let post = ax::walk(&c.ae, &c.win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH);
        if let Some(old) = prev_root.as_ref() {
            ev.apply_diff(summarize_diff(old, &post.root));
            mark_already_satisfied(s, res, old, &post.root, &mut ev);
        }
        *prev_root = Some(post.root);
    } else if !is_last && already_has_positive_evidence {
        ev.ax_tree_observed = false;
    } else if is_last && win_alive {
        pending_final_diff = true;
    }

    StepProbe {
        action,
        target,
        ev,
        foc0: pre.foc0,
        pops0: pre.pops0,
        pending_final_diff,
        passive_verify: false,
    }
}

/// Choose a fast inter-step settle window based on whether the step is synchronous in AX.
pub(crate) fn inter_step_settle_spec(s: &Step, res: &StepResult, batch: Settle) -> Settle {
    let sync_ax = matches!(
        s,
        Step::SelectText { .. } | Step::Raise { .. } | Step::Read { .. }
    ) || (matches!(s, Step::SetValue { .. })
        && res.method.as_deref() == Some("ax_set_value"));
    if sync_ax {
        Settle {
            quiet_ms: batch.quiet_ms.min(20),
            min_ms: 5,
            cap_ms: batch.cap_ms.min(150),
        }
    } else {
        Settle {
            quiet_ms: batch.quiet_ms.min(45),
            min_ms: 10,
            cap_ms: batch.cap_ms.min(500),
        }
    }
}

/// Distinguish an already-satisfied `set_value` (read back equal to requested value), `focus`
/// (target already focused), or idempotent radio/segment `press` (already `"1"`) from a genuine
/// suspected no-op.
fn mark_already_satisfied(s: &Step, res: &StepResult, old: &Node, new: &Node, ev: &mut StepEvidence) {
    if ev.ax_diff_total() > 0 {
        return;
    }
    match s {
        Step::SetValue { .. } if res.method.as_deref() == Some("ax_set_value") => {
            // `ax_set_value` only returns Ok when AXValue read back equal to the requested value.
            ev.intentional_noop = true;
        }
        Step::Press { .. } => {
            if let Some(ix) = res.index {
                let fo = flatten(old);
                let fnw = flatten(new);
                if let (Some(o), Some(n)) = (fo.get(ix), fnw.get(ix)) {
                    let radio_or_segment = o.node.role == "AXRadioButton"
                        || o.node.subrole.as_deref().is_some_and(|sr| sr.contains("Segment"));
                    let already_active =
                        o.node.value.as_deref() == Some("1") && n.node.value.as_deref() == Some("1");
                    if radio_or_segment && already_active {
                        ev.intentional_noop = true;
                    }
                }
            }
        }
        Step::Focus { .. } => {
            if let Some(ix) = res.index {
                let fo = flatten(old);
                let fnw = flatten(new);
                let was_focused = fo.get(ix).is_some_and(|f| f.node.focused);
                let now_focused = fnw.get(ix).is_some_and(|f| f.node.focused);
                if now_focused && was_focused {
                    ev.intentional_noop = true;
                } else if now_focused {
                    ev.focus_changed = Some(true);
                } else {
                    ev.focus_changed = Some(false);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_verifications(
    c: &Ctx,
    results: &mut [StepResult],
    mut probes: Vec<Option<StepProbe>>,
    prev_root: Option<&Node>,
    pre_drop_focus: Option<&FocusProbe>,
    snapshot: Option<&axle_proto::Snapshot>,
    pixels: Option<&axle_proto::Pixels>,
    settle: &SettleResult,
    new_windows: &[axle_proto::WindowInfo],
    popups: &[axle_proto::Popup],
) {
    // Finalize the last step's post-settle AX diff (reusing `snapshot` when available).
    let any_new_win = probes.iter().flatten().any(|p| p.ev.new_window_opened);
    if let Some(last_idx) = probes.iter().rposition(|p| p.is_some()) {
        if let Some(probe) = probes[last_idx].as_mut() {
            if settle.capped {
                probe.ev.settle_capped = true;
            }
            if !new_windows.is_empty() && !any_new_win {
                probe.ev.new_window_opened = true;
            }
            if probe.pending_final_diff {
                let win_alive = ax::alive(c.win.0);
                if !win_alive {
                    probe.ev.window_closed = true;
                } else {
                    let final_pops: Vec<u32> = popups.iter().map(|p| p.id).collect();
                    if final_pops != probe.pops0 {
                        probe.ev.menu_or_popup_changed = true;
                    }
                    if let Some(f0) = &probe.foc0 {
                        // Compare against a post-settle focus probe taken in the same activation state:
                        // if pre-step was frontmost, prefer `pre_drop_focus` (captured while still front);
                        // if pre-step was background, probe now after `drop(c.fg.take())` restored focus.
                        if f0.front {
                            if let Some(f1) = pre_drop_focus {
                                apply_focus_delta(&mut probe.ev, f0, f1);
                            } else {
                                let f1 = focus_probe(c);
                                apply_focus_delta(&mut probe.ev, f0, &f1);
                            }
                        } else {
                            let f1 = focus_probe(c);
                            apply_focus_delta(&mut probe.ev, f0, &f1);
                        }
                    }
                    let owned_walk = if snapshot
                        .is_some_and(|sn| sn.window.cg_window_id == ax::window_id(&c.win))
                        || stop::stopped()
                    {
                        None
                    } else {
                        Some(ax::walk(&c.ae, &c.win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH))
                    };
                    let final_root = snapshot
                        .filter(|sn| sn.window.cg_window_id == ax::window_id(&c.win))
                        .map(|sn| &sn.root)
                        .or_else(|| owned_walk.as_ref().map(|w| &w.root));
                    if let (Some(old), Some(new)) = (prev_root, final_root) {
                        probe.ev.apply_diff(summarize_diff(old, new));
                        if let Some(res) = results.get(last_idx) {
                            let step_kind = probe.action;
                            if step_kind == ActionKind::SetValue
                                && res.method.as_deref() == Some("ax_set_value")
                                && probe.ev.ax_diff_total() == 0
                            {
                                probe.ev.intentional_noop = true;
                            } else if step_kind == ActionKind::Press && probe.ev.ax_diff_total() == 0 {
                                if let Some(ix) = res.index {
                                    let fo = flatten(old);
                                    let fnw = flatten(new);
                                    if let (Some(o), Some(n)) = (fo.get(ix), fnw.get(ix)) {
                                        let radio_or_segment = o.node.role == "AXRadioButton"
                                            || o.node
                                                .subrole
                                                .as_deref()
                                                .is_some_and(|sr| sr.contains("Segment"));
                                        let already_active = o.node.value.as_deref() == Some("1")
                                            && n.node.value.as_deref() == Some("1");
                                        if radio_or_segment && already_active {
                                            probe.ev.intentional_noop = true;
                                        }
                                    }
                                }
                            } else if step_kind == ActionKind::Focus && probe.ev.ax_diff_total() == 0 {
                                if let Some(ix) = res.index {
                                    let fo = flatten(old);
                                    let fnw = flatten(new);
                                    let was = fo.get(ix).is_some_and(|f| f.node.focused);
                                    let now = fnw.get(ix).is_some_and(|f| f.node.focused);
                                    if now && was {
                                        probe.ev.intentional_noop = true;
                                    } else if now {
                                        probe.ev.focus_changed = Some(true);
                                    } else {
                                        probe.ev.focus_changed = Some(false);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Apply batch-level pixel comparison evidence when available.
    if let Some(px) = pixels {
        let changed = px.changed.len();
        for probe in probes.iter_mut().flatten() {
            if probe.passive_verify {
                continue;
            }
            if changed == 0 {
                probe.ev.pixel_changes = Some(0);
            } else if matches!(probe.target, TargetKind::Point | TargetKind::OcrText)
                || probe.ev.has_custom_ui
                || probe.ev.ax_diff_total() == 0
            {
                probe.ev.pixel_changes = Some(changed);
            }
        }
    }

    for (res, probe) in results.iter_mut().zip(probes) {
        if res.ok && res.verification.is_none() {
            if let Some(p) = probe {
                res.verification = Some(classify_step(p.action, p.target, &p.ev));
            }
        }
    }
}

#[cfg(test)]
mod verify_tests {
    use super::*;

    #[test]
    fn step_target_classification_and_passive_detection() {
        let q = Target::Query(Query {
            text: Some("Save".into()),
            ..Default::default()
        });
        let pt = Target::Point { x: 120.0, y: 80.0 };
        let ocr = Target::Text(TextTarget {
            text: "SpikePart".into(),
            ..Default::default()
        });

        assert_eq!(
            target_kind_of(&Step::Press {
                target: q.clone(),
                front: false
            }),
            TargetKind::AxElement
        );
        assert_eq!(
            target_kind_of(&Step::Click {
                target: pt.clone(),
                button: Button::Left,
                count: 1,
                modifiers: vec![],
                hold_ms: 0
            }),
            TargetKind::Point
        );
        assert_eq!(
            target_point_of(&Step::Click {
                target: pt,
                button: Button::Left,
                count: 1,
                modifiers: vec![],
                hold_ms: 0
            }),
            Some((120.0, 80.0))
        );
        assert_eq!(
            target_kind_of(&Step::Click {
                target: ocr,
                button: Button::Left,
                count: 1,
                modifiers: vec![],
                hold_ms: 0
            }),
            TargetKind::OcrText
        );
        assert_eq!(
            target_kind_of(&Step::Menu {
                path: vec!["File".into(), "Save".into()]
            }),
            TargetKind::MenuPath
        );
        assert_eq!(
            target_kind_of(&Step::Key {
                chord: "cmd+s".into(),
                repeat: 1,
                front: false
            }),
            TargetKind::WindowOrFocus
        );

        assert!(is_passive_step(&Step::Read {
            target: q,
            tail: None,
            head: None
        }));
        assert!(is_passive_step(&Step::Wait { ms: 100 }));
        assert!(is_passive_step(&Step::Raise { stay: false }));
        let wc = Step::WaitForChange {
            watch: axle_proto::WatchKind::TextAppear {
                text: "SecretWord".into(),
            },
            timeout_ms: Some(5000),
        };
        assert!(is_passive_step(&wc));
        assert_eq!(target_kind_of(&wc), TargetKind::WindowOrFocus);
        let ld = log_detail(&wc);
        assert!(
            !ld.contains("SecretWord"),
            "wait_for_change log_detail must not leak raw text: {ld}"
        );
        assert!(!is_passive_step(&Step::Key {
            chord: "return".into(),
            repeat: 1,
            front: false
        }));
    }

    #[test]
    fn already_satisfied_set_value_and_focus_do_not_false_alarm() {
        let mut root = Node::new("AXWindow");
        let mut tf = Node::new("AXTextField");
        tf.value = Some("same".into());
        tf.focused = true;
        root.children.push(tf);

        let sv = Step::SetValue {
            target: Target::Query(Query::default()),
            value: "same".into(),
        };
        let res = StepResult {
            op: "set_value".into(),
            ok: true,
            method: Some("ax_set_value".into()),
            index: Some(1),
            resolved: None,
            note: String::new(),
            text: None,
            error: None,
            verification: None,
            ms: 2,
        };
        let mut ev = StepEvidence {
            ax_tree_observed: true,
            ..Default::default()
        };
        mark_already_satisfied(&sv, &res, &root, &root, &mut ev);
        assert!(ev.intentional_noop);
        assert_eq!(
            classify_step(ActionKind::SetValue, TargetKind::AxElement, &ev).status,
            axle_core::VerificationStatus::Confirmed
        );

        let foc = Step::Focus {
            target: Target::Query(Query::default()),
        };
        let res_f = StepResult {
            op: "focus".into(),
            ok: true,
            method: Some("ax_focused".into()),
            index: Some(1),
            resolved: None,
            note: String::new(),
            text: None,
            error: None,
            verification: None,
            ms: 2,
        };
        let mut ev_f = StepEvidence {
            ax_tree_observed: true,
            ..Default::default()
        };
        mark_already_satisfied(&foc, &res_f, &root, &root, &mut ev_f);
        assert!(ev_f.intentional_noop);
        assert_eq!(
            classify_step(ActionKind::Focus, TargetKind::AxElement, &ev_f).status,
            axle_core::VerificationStatus::Confirmed
        );
    }

    #[test]
    fn focus_delta_requires_same_element_for_value_and_matching_activation_for_presence() {
        // Moving focus to a DIFFERENT existing text field sets focus_changed, NOT target_value_changed.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            true,
            true,
            true,
            false,
            Some("old field"),
            Some("other field"),
            None,
            None,
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Moving focus from None to an existing field in same activation sets focus_changed, NOT target_value_changed.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            true,
            false,
            true,
            false,
            None,
            Some("existing"),
            None,
            None,
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Same element whose value actually changed sets target_value_changed without focus_changed.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            true,
            true,
            true,
            true,
            Some("before"),
            Some("after"),
            None,
            None,
        );
        assert_eq!(ev.focus_changed, None);
        assert_eq!(ev.target_value_changed, Some(true));

        // Same element whose selection changed sets focus_changed (selection delta) without value delta.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            true,
            true,
            true,
            true,
            Some("hello world"),
            Some("hello world"),
            None,
            Some("hello"),
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Mismatched activation (background None -> foreground Some) must NOT false-positive focus or value change.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            false,
            false,
            true,
            false,
            None,
            Some("existing"),
            None,
            None,
        );
        assert_eq!(ev.focus_changed, None);
        assert_eq!(ev.target_value_changed, None);

        // Mismatched activation (foreground Some -> background None) must NOT false-positive.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            false,
            true,
            false,
            false,
            Some("existing"),
            None,
            None,
            None,
        );
        assert_eq!(ev.focus_changed, None);
        assert_eq!(ev.target_value_changed, None);
    }

    #[test]
    fn focused_window_ready_waits_for_transient_none_and_rejects_other_window() {
        let wins = [100u32, 200u32];
        // Target window is focused -> ready immediately.
        assert!(focused_window_ready(100, Some(100), &wins, 0));
        // Attached sheet (not in AXWindows) -> ready immediately.
        assert!(focused_window_ready(100, Some(999), &wins, 0));
        // Another standard window of the same app is focused -> NOT ready even after 200ms.
        assert!(!focused_window_ready(100, Some(200), &wins, 0));
        assert!(!focused_window_ready(100, Some(200), &wins, 350));
        // Transient None/0 right after activation -> wait until >= 200ms so AppKit makes window key.
        assert!(!focused_window_ready(100, None, &wins, 0));
        assert!(!focused_window_ready(100, Some(0), &wins, 120));
        assert!(focused_window_ready(100, None, &wins, 200));
        assert!(focused_window_ready(100, Some(0), &wins, 250));
        // Unknown target_id 0 -> ready immediately.
        assert!(focused_window_ready(0, None, &wins, 0));
    }

    #[test]
    fn effective_input_policy_routes_background_vs_front_use_mode() {
        let active = IdleDecision::UserActive {
            idle_secs: 0.2,
            threshold_secs: 3.0,
        };
        let idle = IdleDecision::Idle {
            idle_secs: 10.0,
            threshold_secs: 3.0,
        };

        // Background mode: protects active user, keeps background-first ordering when available.
        let bg_active = effective_input_policy(UseMode::Background, false, false, true, active);
        assert!(bg_active.bg_available);
        assert!(!bg_active.force_foreground);
        assert_eq!(bg_active.idle, active);

        let bg_idle = effective_input_policy(UseMode::Background, false, false, true, idle);
        assert!(bg_idle.bg_available);
        assert!(!bg_idle.force_foreground);
        assert_eq!(bg_idle.idle, idle);

        // Background mode with explicit force_foreground still carries the passed idle decision.
        let bg_forced = effective_input_policy(UseMode::Background, true, false, true, active);
        assert!(!bg_forced.bg_available);
        assert!(bg_forced.force_foreground);
        assert_eq!(bg_forced.idle, active);

        // Front mode: forces foreground directly and bypasses UserIdleGuard even if user is active.
        let front = effective_input_policy(UseMode::Front, false, false, true, active);
        assert!(!front.bg_available);
        assert!(front.force_foreground);
        assert_eq!(front.idle, IdleDecision::Bypassed);

        // Verify plan_input behavior on a frame-only control (no AXPress):
        let mut canvas = Node::new("AXGroup");
        canvas.frame = Some(axle_core::Rect::new(10.0, 20.0, 100.0, 40.0));
        canvas.enabled = true;
        let bg_plan = plan_input(
            &Intent::Press,
            Some(&canvas),
            effective_input_policy(UseMode::Background, false, false, false, active),
        );
        assert!(bg_plan.methods.is_empty());
        assert!(bg_plan.foreground_blocked.is_some());

        let front_plan = plan_input(
            &Intent::Press,
            Some(&canvas),
            effective_input_policy(UseMode::Front, false, false, false, active),
        );
        assert_eq!(front_plan.methods, vec![Method::ForegroundClick]);
        assert_eq!(front_plan.foreground_blocked, None);
    }

    #[test]
    fn signed_pointer_verification_and_default_foreground_route_behave_safely() {
        // Default pref (smart_bg_pointer=false), hold_ms>0, or UseMode::Front strictly route to ForegroundLease.
        assert_eq!(
            bg_input::decide_system_pointer_route(false, UseMode::Background, false, 0, 100),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            bg_input::decide_system_pointer_route(true, UseMode::Background, false, 50, 100),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            bg_input::decide_system_pointer_route(true, UseMode::Front, false, 0, 100),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            bg_input::decide_system_pointer_route(true, UseMode::Background, true, 0, 100),
            PointerRoute::ForegroundLease
        );

        // Verification predicate: Attached signing is accepted directly (no double-click);
        // zero events fail; degraded signing requires an AX delta.
        assert!(!signed_pointer_effect_confirmed(2, AuthOutcome::Attached, 0));
        assert!(signed_pointer_effect_confirmed(2, AuthOutcome::Attached, 1));
        assert!(!signed_pointer_effect_confirmed(0, AuthOutcome::Attached, 5));
        assert!(!signed_pointer_effect_confirmed(
            2,
            AuthOutcome::DelegatedToWindowServer,
            0
        ));
        assert!(signed_pointer_effect_confirmed(
            2,
            AuthOutcome::DelegatedToWindowServer,
            1
        ));
        assert!(!signed_pointer_effect_confirmed(
            2,
            AuthOutcome::Unavailable("missing"),
            0
        ));
        assert!(signed_pointer_effect_confirmed(
            2,
            AuthOutcome::Unavailable("missing"),
            2
        ));
    }
}
