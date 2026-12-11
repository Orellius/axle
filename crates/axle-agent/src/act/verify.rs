//! Post-step verification probes and batch finalization.

use axle_core::verify::{classify_step, summarize_diff, ActionKind, StepEvidence, TargetKind};
use axle_core::{flatten, Node};
use axle_proto::{Settle, SettleResult, Step, StepResult, Target};

use crate::ax::{self, Ax, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES};
use crate::observe::Observer;
use crate::stop;

use super::context::BatchContext;

// ---------- post-step verification probes ----------

pub(super) struct FocusProbe {
    pub(super) front: bool,
    pub(super) el: Option<Ax>,
    pub(super) value: Option<String>,
    pub(super) selected: Option<String>,
}

pub(super) struct PreStepSnap {
    pub(super) ev0: u64,
    pub(super) ed0: u64,
    pub(super) in_bg0: bool,
    pub(super) foc0: Option<FocusProbe>,
    pub(super) wins0: Vec<u32>,
    pub(super) pops0: Vec<u32>,
    pub(super) has_custom_ui: bool,
    pub(super) passive_verify: bool,
}

pub(super) struct StepProbe {
    pub(super) action: ActionKind,
    pub(super) target: TargetKind,
    pub(super) ev: StepEvidence,
    pub(super) foc0: Option<FocusProbe>,
    pub(super) pops0: Vec<u32>,
    pub(super) pending_final_diff: bool,
    pub(super) passive_verify: bool,
}

pub(super) fn is_passive_step(s: &Step) -> bool {
    matches!(
        s,
        Step::Read { .. }
            | Step::WaitFor { .. }
            | Step::WaitForChange { .. }
            | Step::Wait { .. }
            | Step::Raise { .. }
    )
}

pub(super) fn focus_probe(c: &BatchContext) -> FocusProbe {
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

pub(super) fn window_ids(ae: &Ax) -> Vec<u32> {
    ax::children_of(ae.0, "AXWindows")
        .iter()
        .map(ax::window_id)
        .filter(|&id| id != 0)
        .collect()
}

pub(super) fn popup_ids(c: &BatchContext) -> Vec<u32> {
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
struct FocusDelta<'a> {
    same_activation: bool,
    has_pre: bool,
    has_post: bool,
    same_el: bool,
    val0: Option<&'a str>,
    val1: Option<&'a str>,
    sel0: Option<&'a str>,
    sel1: Option<&'a str>,
}

fn apply_focus_values(ev: &mut StepEvidence, d: FocusDelta<'_>) {
    let both = d.has_pre && d.has_post;
    let el_changed = if both {
        !d.same_el
    } else if d.same_activation {
        d.has_pre != d.has_post
    } else {
        // Mismatched activation state: (None, Some) or (Some, None) is often just AppKit
        // exposing AXFocusedUIElement only while active, not a real focus change.
        false
    };
    let same_focus_el = both && d.same_el;
    let sel_changed = same_focus_el && d.sel0 != d.sel1;
    if el_changed || sel_changed {
        ev.focus_changed = Some(true);
    }
    if same_focus_el && d.val0 != d.val1 {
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
        FocusDelta {
            same_activation: foc0.front == foc1.front,
            has_pre: foc0.el.is_some(),
            has_post: foc1.el.is_some(),
            same_el,
            val0: foc0.value.as_deref(),
            val1: foc1.value.as_deref(),
            sel0: foc0.selected.as_deref(),
            sel1: foc1.selected.as_deref(),
        },
    );
}

pub(super) fn collect_step_probe(
    c: &BatchContext,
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

pub(super) struct FinalizeBatch<'a> {
    pub(super) ctx: &'a BatchContext,
    pub(super) prev_root: Option<&'a Node>,
    pub(super) pre_drop_focus: Option<&'a FocusProbe>,
    pub(super) snapshot: Option<&'a axle_proto::Snapshot>,
    pub(super) pixels: Option<&'a axle_proto::Pixels>,
    pub(super) settle: &'a SettleResult,
    pub(super) new_windows: &'a [axle_proto::WindowInfo],
    pub(super) popups: &'a [axle_proto::Popup],
}

pub(super) fn finalize_verifications(
    batch: &FinalizeBatch<'_>,
    results: &mut [StepResult],
    mut probes: Vec<Option<StepProbe>>,
) {
    // Finalize the last step's post-settle AX diff (reusing `snapshot` when available).
    let any_new_win = probes.iter().flatten().any(|p| p.ev.new_window_opened);
    if let Some(last_idx) = probes.iter().rposition(|p| p.is_some()) {
        if let Some(probe) = probes[last_idx].as_mut() {
            finalize_last_probe(batch, probe, results.get(last_idx), any_new_win);
        }
    }

    // Apply batch-level pixel comparison evidence when available.
    if let Some(px) = batch.pixels {
        apply_batch_pixels(&mut probes, px.changed.len());
    }

    for (res, probe) in results.iter_mut().zip(probes) {
        if res.ok && res.verification.is_none() {
            if let Some(p) = probe {
                res.verification = Some(classify_step(p.action, p.target, &p.ev));
            }
        }
    }
}

fn finalize_last_probe(
    batch: &FinalizeBatch<'_>,
    probe: &mut StepProbe,
    last_result: Option<&StepResult>,
    any_new_win: bool,
) {
    if batch.settle.capped {
        probe.ev.settle_capped = true;
    }
    if !batch.new_windows.is_empty() && !any_new_win {
        probe.ev.new_window_opened = true;
    }
    if !probe.pending_final_diff {
        return;
    }
    let c = batch.ctx;
    if !ax::alive(c.win.0) {
        probe.ev.window_closed = true;
        return;
    }

    let final_pops: Vec<u32> = batch.popups.iter().map(|p| p.id).collect();
    if final_pops != probe.pops0 {
        probe.ev.menu_or_popup_changed = true;
    }
    if let Some(f0) = &probe.foc0 {
        // Compare against a post-settle focus probe taken in the same activation state:
        // if pre-step was frontmost, prefer `pre_drop_focus` (captured while still front);
        // if pre-step was background, probe now after `drop(c.fg.take())` restored focus.
        if f0.front {
            if let Some(f1) = batch.pre_drop_focus {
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

    let win_id = ax::window_id(&c.win);
    let owned_walk =
        if batch.snapshot.is_some_and(|sn| sn.window.cg_window_id == win_id) || stop::stopped() {
            None
        } else {
            Some(ax::walk(&c.ae, &c.win, DEFAULT_MAX_NODES, DEFAULT_MAX_DEPTH))
        };
    let final_root = batch
        .snapshot
        .filter(|sn| sn.window.cg_window_id == win_id)
        .map(|sn| &sn.root)
        .or_else(|| owned_walk.as_ref().map(|w| &w.root));

    let (Some(old), Some(new)) = (batch.prev_root, final_root) else {
        return;
    };
    probe.ev.apply_diff(summarize_diff(old, new));
    if let Some(res) = last_result {
        apply_final_diff_noop(probe, res, old, new);
    }
}

fn apply_final_diff_noop(probe: &mut StepProbe, res: &StepResult, old: &Node, new: &Node) {
    if probe.ev.ax_diff_total() != 0 {
        return;
    }
    match probe.action {
        ActionKind::SetValue if res.method.as_deref() == Some("ax_set_value") => {
            probe.ev.intentional_noop = true;
        }
        ActionKind::Press => {
            let Some(ix) = res.index else { return };
            let (fo, fnw) = (flatten(old), flatten(new));
            let (Some(o), Some(n)) = (fo.get(ix), fnw.get(ix)) else {
                return;
            };
            let radio_or_segment = o.node.role == "AXRadioButton"
                || o.node.subrole.as_deref().is_some_and(|sr| sr.contains("Segment"));
            let already_active =
                o.node.value.as_deref() == Some("1") && n.node.value.as_deref() == Some("1");
            if radio_or_segment && already_active {
                probe.ev.intentional_noop = true;
            }
        }
        ActionKind::Focus => {
            let Some(ix) = res.index else { return };
            let (fo, fnw) = (flatten(old), flatten(new));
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
        _ => {}
    }
}

fn apply_batch_pixels(probes: &mut [Option<StepProbe>], changed: usize) {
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

#[cfg(test)]
mod verify_tests {
    use super::super::context::{effective_input_policy, focused_window_ready};
    use super::super::log_detail;
    use super::super::steps::signed_pointer_effect_confirmed;
    use super::*;
    use crate::bg_input::{self, AuthOutcome};
    use axle_core::input::{plan_input, IdleDecision, Intent, Method, PointerRoute};
    use axle_core::prefs::UseMode;
    use axle_proto::{Button, Query, TextTarget};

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
            FocusDelta {
                same_activation: true,
                has_pre: true,
                has_post: true,
                same_el: false,
                val0: Some("old field"),
                val1: Some("other field"),
                sel0: None,
                sel1: None,
            },
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Moving focus from None to an existing field in same activation sets focus_changed, NOT target_value_changed.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            FocusDelta {
                same_activation: true,
                has_pre: false,
                has_post: true,
                same_el: false,
                val0: None,
                val1: Some("existing"),
                sel0: None,
                sel1: None,
            },
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Same element whose value actually changed sets target_value_changed without focus_changed.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            FocusDelta {
                same_activation: true,
                has_pre: true,
                has_post: true,
                same_el: true,
                val0: Some("before"),
                val1: Some("after"),
                sel0: None,
                sel1: None,
            },
        );
        assert_eq!(ev.focus_changed, None);
        assert_eq!(ev.target_value_changed, Some(true));

        // Same element whose selection changed sets focus_changed (selection delta) without value delta.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            FocusDelta {
                same_activation: true,
                has_pre: true,
                has_post: true,
                same_el: true,
                val0: Some("hello world"),
                val1: Some("hello world"),
                sel0: None,
                sel1: Some("hello"),
            },
        );
        assert_eq!(ev.focus_changed, Some(true));
        assert_eq!(ev.target_value_changed, None);

        // Mismatched activation (background None -> foreground Some) must NOT false-positive focus or value change.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            FocusDelta {
                same_activation: false,
                has_pre: false,
                has_post: true,
                same_el: false,
                val0: None,
                val1: Some("existing"),
                sel0: None,
                sel1: None,
            },
        );
        assert_eq!(ev.focus_changed, None);
        assert_eq!(ev.target_value_changed, None);

        // Mismatched activation (foreground Some -> background None) must NOT false-positive.
        let mut ev = StepEvidence::default();
        apply_focus_values(
            &mut ev,
            FocusDelta {
                same_activation: false,
                has_pre: true,
                has_post: false,
                same_el: false,
                val0: Some("existing"),
                val1: None,
                sel0: None,
                sel1: None,
            },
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
