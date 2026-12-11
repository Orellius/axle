//! Pure, deterministic post-step verification and actionable recovery hints.
//!
//! Each executed `act` step is classified into one of three states from pre/post evidence
//! (AX tree diff counts, target value/focus change, new windows, pop-ups/menus, pixel/dirty
//! deltas, clipboard confirmation, and settle saturation):
//!
//! - [`VerificationStatus::Confirmed`]: positive evidence that the step had its expected effect
//!   (or was an intentional no-op, e.g. checkbox already set). Never emits noisy hints.
//! - [`VerificationStatus::Unverified`]: insufficient observability to prove or disprove an
//!   effect (e.g. a coordinate click on custom-drawn UI with no AX tree and no pixel comparison,
//!   or settle timed out before UI stabilized). Always attaches a concise `hint` and concrete
//!   [`NextCall`].
//! - [`VerificationStatus::SuspectedNoop`]: observability was available (AX tree and/or pixel
//!   comparison) and reported zero change after a mutating action. Always attaches a concise
//!   `hint` and concrete [`NextCall`].

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::diff::{self, Change, Field, JITTER_PT};
use crate::node::{Node, Rect};

/// Verification outcome for a single step in an `act` batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Confirmed,
    Unverified,
    SuspectedNoop,
}

impl VerificationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerificationStatus::Confirmed => "confirmed",
            VerificationStatus::Unverified => "unverified",
            VerificationStatus::SuspectedNoop => "suspected_noop",
        }
    }
}

/// A concrete follow-up MCP tool call suggested when a step is `unverified` or `suspected_noop`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NextCall {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

impl NextCall {
    pub fn new(tool: impl Into<String>, args: Value) -> Self {
        NextCall {
            tool: tool.into(),
            args,
        }
    }
}

/// Structured verification result attached to a `StepResult`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepVerification {
    pub status: VerificationStatus,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_call: Option<NextCall>,
}

/// Which `act` operation ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Press,
    Click,
    Drag,
    SetValue,
    SelectText,
    Action,
    Focus,
    Scroll,
    Key,
    Type,
    Paste,
    Menu,
    WaitFor,
    Wait,
    Read,
    Raise,
}

impl ActionKind {
    pub fn from_op(op: &str) -> Option<Self> {
        match op {
            "press" => Some(Self::Press),
            "click" => Some(Self::Click),
            "drag" => Some(Self::Drag),
            "set_value" => Some(Self::SetValue),
            "select_text" => Some(Self::SelectText),
            "action" => Some(Self::Action),
            "focus" => Some(Self::Focus),
            "scroll" => Some(Self::Scroll),
            "key" => Some(Self::Key),
            "type" => Some(Self::Type),
            "paste" => Some(Self::Paste),
            "menu" => Some(Self::Menu),
            "wait_for" => Some(Self::WaitFor),
            "wait" => Some(Self::Wait),
            "read" => Some(Self::Read),
            "raise" => Some(Self::Raise),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Click => "click",
            Self::Drag => "drag",
            Self::SetValue => "set_value",
            Self::SelectText => "select_text",
            Self::Action => "action",
            Self::Focus => "focus",
            Self::Scroll => "scroll",
            Self::Key => "key",
            Self::Type => "type",
            Self::Paste => "paste",
            Self::Menu => "menu",
            Self::WaitFor => "wait_for",
            Self::Wait => "wait",
            Self::Read => "read",
            Self::Raise => "raise",
        }
    }
}

/// How the step addressed its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// Resolved AX element (index or query).
    AxElement,
    /// Raw window-point coordinates (x, y).
    Point,
    /// Screen OCR match (typically custom-drawn UI or pop-ups).
    OcrText,
    /// Menu bar item path.
    MenuPath,
    /// Whole window or implicit keyboard focus (no explicit element target).
    WindowOrFocus,
}

/// Pre/post AX diff counts extracted from two walks of the same window (layout jitter excluded).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    pub value_changed: bool,
    pub focus_changed: bool,
    pub selection_changed: bool,
}

impl DiffSummary {
    pub fn total(&self) -> usize {
        self.added + self.removed + self.changed
    }
}

fn is_layout_jitter(c: &Change) -> bool {
    match c {
        Change::Changed { fields, .. } => matches!(
            fields.as_slice(),
            [Field::Frame { old: Some(a), new: Some(b) }] if a.near(b, JITTER_PT)
        ),
        _ => false,
    }
}

/// Summarize meaningful AX changes between `old` and `new`, ignoring sub-tolerance layout jitter.
pub fn summarize_diff(old: &Node, new: &Node) -> DiffSummary {
    let changes = diff::diff(old, new);
    summarize_changes(&changes)
}

/// Summarize an already-computed diff slice, ignoring sub-tolerance layout jitter.
pub fn summarize_changes(changes: &[Change]) -> DiffSummary {
    let mut s = DiffSummary::default();
    for c in changes {
        if is_layout_jitter(c) {
            continue;
        }
        match c {
            Change::Added { .. } => s.added += 1,
            Change::Removed { .. } => s.removed += 1,
            Change::Changed { fields, .. } => {
                s.changed += 1;
                for f in fields {
                    match f {
                        Field::Value { .. } => s.value_changed = true,
                        Field::Flag { name: "focused", .. } => s.focus_changed = true,
                        Field::Flag { name: "selected", .. } => s.selection_changed = true,
                        _ => {}
                    }
                }
            }
        }
    }
    s
}

/// Evidence collected before and after a single `act` step.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepEvidence {
    /// Optional app identifier used to populate concrete `next_call.args`.
    pub app: Option<String>,
    /// Execution method reported by the agent (e.g. `"ax_press"`, `"foreground_click"`, `"keys_to_pid"`).
    pub method: Option<String>,
    /// Whether the step itself returned an error before verification.
    pub step_failed: bool,
    /// True when the step intentionally did nothing because the target was already in the requested state.
    pub intentional_noop: bool,
    /// AX nodes added in the pre→post tree diff.
    pub ax_added: usize,
    /// AX nodes removed in the pre→post tree diff.
    pub ax_removed: usize,
    /// Meaningful AX node changes in the pre→post tree diff (excluding layout jitter).
    pub ax_changed: usize,
    /// AX observer notifications observed during/after the step.
    pub ax_events: u64,
    /// AX edit notifications (`AXValueChanged` / `AXSelectedTextChanged`) observed during/after the step.
    pub ax_edits: u64,
    /// Whether the target or focused element's value changed (`Some(true)` = changed, `Some(false)` = checked & unchanged, `None` = unavailable).
    pub target_value_changed: Option<bool>,
    /// Whether keyboard focus or selection changed (`Some(true)` = changed, `Some(false)` = checked & unchanged, `None` = unavailable).
    pub focus_changed: Option<bool>,
    /// Whether a new window opened during the step/batch.
    pub new_window_opened: bool,
    /// Whether a pop-up or menu opened/closed during the step.
    pub menu_or_popup_changed: bool,
    /// Whether a paste/clipboard insertion was confirmed landed.
    pub clipboard_confirmed: bool,
    /// Pixel / dirty-rect delta when capture comparison ran (`Some(n)` with `n > 0` = visible change, `Some(0)` = compared and zero change, `None` = no pixel comparison).
    pub pixel_changes: Option<usize>,
    /// Whether the target window contains custom-drawn (non-AX) regions.
    pub has_custom_ui: bool,
    /// Whether the AX tree was observed before and after the step.
    pub ax_tree_observed: bool,
    /// Whether the target window closed during the step.
    pub window_closed: bool,
    /// Whether the settle wait hit its timeout cap with events still arriving.
    pub settle_capped: bool,
    /// Whether the action ran while the target app was in the background.
    pub in_background: bool,
    /// Optional window-point coordinate acted on (used to construct a concrete `zoom` next_call).
    pub target_point: Option<(f64, f64)>,
    /// Optional window-point rect of the target (used for `zoom` / `state` next_call).
    pub target_rect: Option<Rect>,
    /// Optional AX index of the element acted on (used for retry `act` next_call).
    pub target_index: Option<usize>,
    /// Optional key chord for `Key` steps (used for `front: true` retry next_call).
    pub chord: Option<String>,
}

impl StepEvidence {
    pub fn apply_diff(&mut self, d: DiffSummary) {
        self.ax_added = d.added;
        self.ax_removed = d.removed;
        self.ax_changed = d.changed;
        if d.value_changed {
            self.target_value_changed = Some(true);
        }
        if d.focus_changed || d.selection_changed {
            self.focus_changed = Some(true);
        }
        self.ax_tree_observed = true;
    }

    pub fn ax_diff_total(&self) -> usize {
        self.ax_added + self.ax_removed + self.ax_changed
    }
}

fn confirmed(reason: impl Into<String>) -> StepVerification {
    StepVerification {
        status: VerificationStatus::Confirmed,
        reason: reason.into(),
        hint: None,
        next_call: None,
    }
}

fn unverified(
    reason: impl Into<String>,
    hint: impl Into<String>,
    next_call: NextCall,
) -> StepVerification {
    StepVerification {
        status: VerificationStatus::Unverified,
        reason: reason.into(),
        hint: Some(hint.into()),
        next_call: Some(next_call),
    }
}

fn suspected_noop(
    reason: impl Into<String>,
    hint: impl Into<String>,
    next_call: NextCall,
) -> StepVerification {
    StepVerification {
        status: VerificationStatus::SuspectedNoop,
        reason: reason.into(),
        hint: Some(hint.into()),
        next_call: Some(next_call),
    }
}

fn with_app(ev: &StepEvidence, mut m: Map<String, Value>) -> Value {
    if let Some(app) = ev.app.as_deref().filter(|s| !s.trim().is_empty()) {
        m.insert("app".into(), json!(app));
    }
    Value::Object(m)
}

fn next_state(ev: &StepEvidence, mode: &str) -> NextCall {
    let mut m = Map::new();
    m.insert("mode".into(), json!(mode));
    NextCall::new("state", with_app(ev, m))
}

fn next_find(ev: &StepEvidence, role: Option<&str>) -> NextCall {
    let mut m = Map::new();
    if let Some(r) = role {
        m.insert("role".into(), json!(r));
    }
    NextCall::new("find", with_app(ev, m))
}

fn next_zoom(ev: &StepEvidence) -> Option<NextCall> {
    let rect = if let Some(r) = ev.target_rect.filter(|r| !r.is_empty()) {
        let pad = 24.0;
        Rect::new(
            (r.x - pad).max(0.0),
            (r.y - pad).max(0.0),
            (r.w + pad * 2.0).max(80.0),
            (r.h + pad * 2.0).max(60.0),
        )
    } else if let Some((x, y)) = ev.target_point {
        let w = 240.0;
        let h = 160.0;
        Rect::new((x - w / 2.0).max(0.0), (y - h / 2.0).max(0.0), w, h)
    } else {
        return None;
    };
    let mut m = Map::new();
    m.insert("x".into(), json!(rect.x.round() as i64));
    m.insert("y".into(), json!(rect.y.round() as i64));
    m.insert("w".into(), json!(rect.w.round() as i64));
    m.insert("h".into(), json!(rect.h.round() as i64));
    Some(NextCall::new("zoom", with_app(ev, m)))
}

fn next_act_steps(ev: &StepEvidence, steps: Vec<Value>) -> NextCall {
    let mut m = Map::new();
    m.insert("steps".into(), Value::Array(steps));
    NextCall::new("act", with_app(ev, m))
}

fn next_raise(ev: &StepEvidence) -> NextCall {
    next_act_steps(ev, vec![json!({"op": "raise"})])
}

/// Classify a step's post-execution verification status deterministically from pre/post evidence.
pub fn classify_step(action: ActionKind, target: TargetKind, ev: &StepEvidence) -> StepVerification {
    if ev.step_failed {
        let next = if ev.has_custom_ui || matches!(target, TargetKind::OcrText | TargetKind::Point) {
            next_state(ev, "ocr")
        } else {
            next_state(ev, "diff")
        };
        return unverified(
            "step returned an error before verification",
            "Inspect the current window state before retrying.",
            next,
        );
    }

    // Read-only / synchronization / explicit raise operations.
    match action {
        ActionKind::Read => return confirmed("read completed"),
        ActionKind::WaitFor => return confirmed("wait condition met"),
        ActionKind::Raise => return confirmed("window raised"),
        ActionKind::Wait => {
            return if ev.settle_capped {
                unverified(
                    "wait finished while UI was still busy at settle cap",
                    "Inspect the window state or wait longer before acting.",
                    next_state(ev, if ev.has_custom_ui { "ocr" } else { "diff" }),
                )
            } else {
                confirmed("wait elapsed")
            };
        }
        _ => {}
    }

    // Explicit intentional no-op (e.g., checkbox already checked, scroll already at limit).
    if ev.intentional_noop || ev.method.as_deref() == Some("none") {
        return confirmed("already in requested state");
    }

    // Collect positive confirmation signals in priority order.
    let mut reasons: Vec<String> = Vec::new();
    if ev.window_closed {
        reasons.push("window closed".into());
    }
    if ev.new_window_opened {
        reasons.push("new window opened".into());
    }
    if ev.menu_or_popup_changed {
        reasons.push("menu/pop-up changed".into());
    }
    if ev.clipboard_confirmed {
        reasons.push("paste confirmed".into());
    }
    if ev.target_value_changed == Some(true) {
        reasons.push("target value changed".into());
    }
    if ev.focus_changed == Some(true) {
        reasons.push("focus/selection changed".into());
    }
    let ax_total = ev.ax_diff_total();
    if ax_total > 0 {
        reasons.push(format!(
            "AX diff +{} -{} ~{}",
            ev.ax_added, ev.ax_removed, ev.ax_changed
        ));
    }
    if let Some(px) = ev.pixel_changes.filter(|&n| n > 0) {
        reasons.push(format!("{px} pixel region(s) changed"));
    }
    if reasons.is_empty()
        && ev.ax_edits > 0
        && matches!(
            action,
            ActionKind::Type
                | ActionKind::Paste
                | ActionKind::SetValue
                | ActionKind::SelectText
                | ActionKind::Key
        )
    {
        reasons.push(format!("{} AX edit notification(s)", ev.ax_edits));
    }
    if reasons.is_empty()
        && ev.ax_events > 0
        && (matches!(
            action,
            ActionKind::Scroll | ActionKind::SelectText | ActionKind::Focus
        ) || (!ev.ax_tree_observed && matches!(action, ActionKind::Press | ActionKind::Menu)))
    {
        reasons.push(format!("{} AX event(s)", ev.ax_events));
    }

    if !reasons.is_empty() {
        let mut r = reasons.join(", ");
        if ev.settle_capped {
            r.push_str(" (settle hit cap)");
        }
        return confirmed(r);
    }

    // No positive effect observed. First handle settle timeout: UI may still be mid-transition.
    if ev.settle_capped {
        let mode = if ev.has_custom_ui || matches!(target, TargetKind::OcrText) {
            "ocr"
        } else {
            "diff"
        };
        return unverified(
            "settle timed out while UI was still busy; effect not confirmed",
            "Wait briefly or inspect the current window state before retrying.",
            next_state(ev, mode),
        );
    }

    let zero_pixels_proven = ev.pixel_changes == Some(0);
    let no_pixel_check = ev.pixel_changes.is_none();
    let opaque_surface = ev.has_custom_ui || !ev.ax_tree_observed;

    // Coordinate or OCR actions on custom-drawn / opaque surfaces.
    if matches!(target, TargetKind::Point | TargetKind::OcrText) {
        if zero_pixels_proven {
            let next = next_zoom(ev).unwrap_or_else(|| next_state(ev, "ocr"));
            return suspected_noop(
                format!("{} on {} target produced no AX diff and zero pixel delta", action.as_str(), target_name(target)),
                "No visible or AX change occurred. Zoom into the area or run OCR to verify coordinates, or raise the window first.",
                next,
            );
        }
        if no_pixel_check {
            let next = if target == TargetKind::Point && !ev.ax_tree_observed {
                next_zoom(ev).unwrap_or_else(|| next_state(ev, "ocr"))
            } else if opaque_surface || target == TargetKind::OcrText {
                next_state(ev, "ocr")
            } else {
                next_zoom(ev).unwrap_or_else(|| next_state(ev, "diff"))
            };
            let reason = if !ev.ax_tree_observed {
                format!(
                    "{} on {} target with no AX tree and no pixel comparison",
                    action.as_str(),
                    target_name(target)
                )
            } else {
                format!(
                    "{} on {} target showed no AX diff and no pixel comparison ran",
                    action.as_str(),
                    target_name(target)
                )
            };
            return unverified(
                reason,
                "Inspect the target region with OCR, diff, or zoom to verify whether the action took effect.",
                next,
            );
        }
    }

    // Action-specific classification when zero positive signals were observed.
    match action {
        ActionKind::Press | ActionKind::Action | ActionKind::Click => {
            if zero_pixels_proven || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui) {
                let reason = if zero_pixels_proven {
                    format!("{} produced zero AX diff and zero pixel delta", action.as_str())
                } else {
                    format!("{} produced no AX diff, focus, or window change", action.as_str())
                };
                if ev.in_background && matches!(action, ActionKind::Press | ActionKind::Action) {
                    let next = match (action, ev.target_index) {
                        (ActionKind::Press, Some(ix)) => {
                            next_act_steps(ev, vec![json!({"op": "press", "index": ix, "front": true})])
                        }
                        _ => next_raise(ev),
                    };
                    return suspected_noop(
                        reason,
                        "Background AX activation may be ignored by this control. Retry with front: true or raise the window first.",
                        next,
                    );
                }
                if ev.has_custom_ui {
                    return suspected_noop(
                        reason,
                        "No AX or pixel change detected. Read custom-drawn regions with OCR or zoom into the target.",
                        next_zoom(ev).unwrap_or_else(|| next_state(ev, "ocr")),
                    );
                }
                let next = match ev.target_index {
                    Some(ix) if action == ActionKind::Press => {
                        next_act_steps(ev, vec![json!({"op": "click", "index": ix})])
                    }
                    _ => next_find(ev, None),
                };
                return suspected_noop(
                    reason,
                    "No observable UI change. Verify the element with find or retry with a physical click / raised window.",
                    next,
                );
            }
            // AX events occurred or custom UI without pixel check -> cannot prove no-op.
            let next = if opaque_surface {
                next_state(ev, "ocr")
            } else {
                next_state(ev, "diff")
            };
            unverified(
                format!(
                    "{} produced no AX tree diff and no pixel confirmation",
                    action.as_str()
                ),
                "Inspect the window state to verify the action took effect.",
                next,
            )
        }

        ActionKind::Type | ActionKind::SetValue | ActionKind::Paste => {
            // If value was explicitly checked unchanged, or both AX and pixel diff are 0 -> suspected_noop.
            if ev.target_value_changed == Some(false)
                || zero_pixels_proven
                || (ev.ax_tree_observed
                    && ev.ax_events == 0
                    && !ev.has_custom_ui
                    && target == TargetKind::AxElement)
            {
                let reason = if zero_pixels_proven {
                    format!(
                        "{} produced no value/AX change and zero pixel delta",
                        action.as_str()
                    )
                } else {
                    format!("{} produced no value or AX tree change", action.as_str())
                };
                let next = if ev.in_background {
                    next_raise(ev)
                } else if ev.target_index.is_some() {
                    next_state(ev, "diff")
                } else {
                    next_find(ev, Some("textfield"))
                };
                return suspected_noop(
                    reason,
                    "The target field did not reflect the input. Focus/raise the window first or target the input explicitly with set_value or paste.",
                    next,
                );
            }
            // Custom UI or opaque focused field where AXValue is not exposed and no pixel diff ran.
            let next = if opaque_surface {
                next_state(ev, "ocr")
            } else {
                next_state(ev, "diff")
            };
            unverified(
                format!(
                    "{} could not verify a value change (no readable AXValue or pixel comparison)",
                    action.as_str()
                ),
                "Inspect the field with OCR or state diff to confirm the text landed.",
                next,
            )
        }

        ActionKind::Key => {
            let bg_pid_key = ev.in_background && ev.method.as_deref() == Some("keys_to_pid");
            if zero_pixels_proven
                || bg_pid_key
                || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui)
            {
                let reason = if bg_pid_key {
                    "background key sent to pid produced no observable AX or pixel change".to_string()
                } else if zero_pixels_proven {
                    "key chord produced zero AX diff and zero pixel delta".to_string()
                } else {
                    "key chord produced no AX diff, focus, or window change".to_string()
                };
                let next = match &ev.chord {
                    Some(ch) if ev.in_background => {
                        next_act_steps(ev, vec![json!({"op": "key", "chord": ch, "front": true})])
                    }
                    _ if ev.in_background => next_raise(ev),
                    _ => next_state(ev, if ev.has_custom_ui { "ocr" } else { "diff" }),
                };
                let hint = if ev.in_background {
                    "Background apps often ignore shortcuts sent to their pid. Retry with front: true or raise the window first."
                } else {
                    "Verify keyboard focus in the target window before retrying the key chord."
                };
                return suspected_noop(reason, hint, next);
            }
            unverified(
                "key chord produced no AX diff and no pixel comparison ran",
                "Check window state or OCR to confirm the shortcut took effect.",
                next_state(ev, if opaque_surface { "ocr" } else { "diff" }),
            )
        }

        ActionKind::Menu => {
            if zero_pixels_proven || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui) {
                let next = if ev.in_background {
                    next_raise(ev)
                } else {
                    next_state(ev, "diff")
                };
                return suspected_noop(
                    "menu item produced no AX diff, window, or pixel change",
                    "The menu action may require the window to be frontmost or have an active selection. Try raise first or inspect state.",
                    next,
                );
            }
            unverified(
                "menu action produced no AX diff and no pixel confirmation",
                "Inspect the window state or open windows to confirm the menu action.",
                next_state(ev, if opaque_surface { "ocr" } else { "diff" }),
            )
        }

        ActionKind::Focus | ActionKind::SelectText => {
            if ev.focus_changed == Some(false)
                || zero_pixels_proven
                || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui)
            {
                let next = match ev.target_index {
                    Some(ix) => next_act_steps(ev, vec![json!({"op": "click", "index": ix})]),
                    None => next_raise(ev),
                };
                return suspected_noop(
                    format!("{} produced no focus, selection, or AX change", action.as_str()),
                    "The target may refuse background focus or range selection. Try clicking it physically or raising the window.",
                    next,
                );
            }
            unverified(
                format!("{} could not confirm focus or selection change", action.as_str()),
                "Inspect the window diff to verify which element has focus.",
                next_state(ev, "diff"),
            )
        }

        ActionKind::Scroll => {
            if zero_pixels_proven || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui) {
                return suspected_noop(
                    "scroll produced no AX or pixel change",
                    "The container may already be at its boundary or not scrollable. Inspect the view or scroll at a specific point inside the scroll area.",
                    next_state(ev, if ev.has_custom_ui { "ocr" } else { "tree" }),
                );
            }
            unverified(
                "scroll produced no AX diff and no pixel comparison ran",
                "Inspect the window with OCR or tree view to confirm the scroll moved.",
                next_state(ev, if opaque_surface { "ocr" } else { "diff" }),
            )
        }

        ActionKind::Drag => {
            if zero_pixels_proven || (ev.ax_tree_observed && ev.ax_events == 0 && !ev.has_custom_ui) {
                let next = if ev.in_background {
                    next_raise(ev)
                } else if ev.has_custom_ui {
                    next_state(ev, "ocr")
                } else {
                    next_state(ev, "diff")
                };
                return suspected_noop(
                    "drag produced no AX diff or pixel change",
                    "Drag-and-drop may need the window raised first or a longer duration_ms. Inspect state before retrying.",
                    next,
                );
            }
            unverified(
                "drag produced no AX diff and no pixel comparison ran",
                "Inspect the window with OCR or state diff to confirm the drag landed.",
                next_state(ev, if opaque_surface { "ocr" } else { "diff" }),
            )
        }

        ActionKind::Read | ActionKind::WaitFor | ActionKind::Wait | ActionKind::Raise => unreachable!(),
    }
}

fn target_name(t: TargetKind) -> &'static str {
    match t {
        TargetKind::AxElement => "AX",
        TargetKind::Point => "coordinate",
        TargetKind::OcrText => "OCR",
        TargetKind::MenuPath => "menu",
        TargetKind::WindowOrFocus => "window",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ax_evidence() -> StepEvidence {
        StepEvidence {
            app: Some("TextEdit".into()),
            ax_tree_observed: true,
            ..Default::default()
        }
    }

    #[test]
    fn verified_value_focus_window_and_pixel_deltas_confirm_without_hint() {
        // Value changed
        let mut ev = base_ax_evidence();
        ev.target_value_changed = Some(true);
        let v = classify_step(ActionKind::SetValue, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.hint.is_none());
        assert!(v.next_call.is_none());

        // Focus changed
        let mut ev = base_ax_evidence();
        ev.focus_changed = Some(true);
        let v = classify_step(ActionKind::Focus, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.hint.is_none());
        assert!(v.next_call.is_none());

        // New window opened
        let mut ev = base_ax_evidence();
        ev.new_window_opened = true;
        let v = classify_step(ActionKind::Press, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("new window"));
        assert!(v.hint.is_none());

        // Pixel delta on custom-drawn UI
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: false,
            pixel_changes: Some(2),
            ..Default::default()
        };
        let v = classify_step(ActionKind::Click, TargetKind::OcrText, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("2 pixel region"));
        assert!(v.hint.is_none());
        assert!(v.next_call.is_none());

        // Clipboard / paste confirmed
        let mut ev = base_ax_evidence();
        ev.clipboard_confirmed = true;
        let v = classify_step(ActionKind::Paste, TargetKind::WindowOrFocus, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("paste confirmed"));

        // Menu / popup changed
        let mut ev = base_ax_evidence();
        ev.menu_or_popup_changed = true;
        let v = classify_step(ActionKind::Menu, TargetKind::MenuPath, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("menu/pop-up"));
    }

    #[test]
    fn ax_press_type_set_value_with_zero_diff_and_zero_pixels_are_suspected_noop() {
        // Background AX press with zero diff and zero pixel delta -> suggests front: true
        let mut ev = base_ax_evidence();
        ev.method = Some("ax_press".into());
        ev.in_background = true;
        ev.target_index = Some(7);
        ev.pixel_changes = Some(0);
        let v = classify_step(ActionKind::Press, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert!(v.hint.as_deref().unwrap().contains("front: true"));
        let nc = v.next_call.expect("next_call");
        assert_eq!(nc.tool, "act");
        assert_eq!(nc.args["app"], "TextEdit");
        assert_eq!(nc.args["steps"][0]["front"], true);
        assert_eq!(nc.args["steps"][0]["index"], 7);

        // Type with zero value change and zero pixels -> suspected_noop
        let mut ev = base_ax_evidence();
        ev.target_value_changed = Some(false);
        ev.pixel_changes = Some(0);
        ev.in_background = true;
        let v = classify_step(ActionKind::Type, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert!(v.hint.is_some());
        let nc = v.next_call.expect("next_call");
        assert_eq!(nc.tool, "act");
        assert_eq!(nc.args["steps"][0]["op"], "raise");

        // SetValue with zero diff and zero pixels -> suspected_noop
        let mut ev = base_ax_evidence();
        ev.pixel_changes = Some(0);
        ev.target_index = Some(3);
        let v = classify_step(ActionKind::SetValue, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert!(v.hint.is_some());
        assert_eq!(v.next_call.as_ref().unwrap().tool, "state");
    }

    #[test]
    fn coordinate_click_on_custom_ui_without_ax_or_pixels_is_unverified_with_zoom_or_ocr() {
        // Coordinate click with concrete point, no AX tree, no pixel comparison -> Unverified + zoom
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: false,
            pixel_changes: None,
            target_point: Some((300.0, 200.0)),
            ..Default::default()
        };
        let v = classify_step(ActionKind::Click, TargetKind::Point, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);
        assert!(v.hint.is_some());
        let nc = v.next_call.expect("next_call");
        assert_eq!(nc.tool, "zoom");
        assert_eq!(nc.args["app"], "Roblox Studio");
        assert_eq!(nc.args["w"], 240);
        assert_eq!(nc.args["h"], 160);

        // OCR click on custom UI without pixel comparison -> Unverified + state mode=ocr
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: true,
            pixel_changes: None,
            ..Default::default()
        };
        let v = classify_step(ActionKind::Click, TargetKind::OcrText, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);
        let nc = v.next_call.expect("next_call");
        assert_eq!(nc.tool, "state");
        assert_eq!(nc.args["mode"], "ocr");

        // Coordinate click on custom UI WITH pixel comparison showing 0 delta -> SuspectedNoop
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: false,
            pixel_changes: Some(0),
            target_point: Some((300.0, 200.0)),
            ..Default::default()
        };
        let v = classify_step(ActionKind::Click, TargetKind::Point, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert_eq!(v.next_call.unwrap().tool, "zoom");
    }

    #[test]
    fn settle_timeout_with_no_delta_is_unverified() {
        let mut ev = base_ax_evidence();
        ev.settle_capped = true;
        let v = classify_step(ActionKind::Press, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);
        assert!(v.reason.contains("settle timed out"));
        assert_eq!(v.next_call.unwrap().tool, "state");
    }

    #[test]
    fn background_key_to_pid_without_effect_suggests_front_true() {
        let mut ev = base_ax_evidence();
        ev.in_background = true;
        ev.method = Some("keys_to_pid".into());
        ev.chord = Some("cmd+k".into());
        let v = classify_step(ActionKind::Key, TargetKind::WindowOrFocus, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        let nc = v.next_call.unwrap();
        assert_eq!(nc.tool, "act");
        assert_eq!(nc.args["steps"][0]["chord"], "cmd+k");
        assert_eq!(nc.args["steps"][0]["front"], true);
    }

    #[test]
    fn read_wait_raise_and_intentional_noop_confirm_cleanly() {
        let ev = StepEvidence::default();
        assert_eq!(
            classify_step(ActionKind::Read, TargetKind::AxElement, &ev).status,
            VerificationStatus::Confirmed
        );
        assert_eq!(
            classify_step(ActionKind::WaitFor, TargetKind::AxElement, &ev).status,
            VerificationStatus::Confirmed
        );
        assert_eq!(
            classify_step(ActionKind::Wait, TargetKind::WindowOrFocus, &ev).status,
            VerificationStatus::Confirmed
        );
        assert_eq!(
            classify_step(ActionKind::Raise, TargetKind::WindowOrFocus, &ev).status,
            VerificationStatus::Confirmed
        );

        let mut noop_ev = base_ax_evidence();
        noop_ev.intentional_noop = true;
        let v = classify_step(ActionKind::SetValue, TargetKind::AxElement, &noop_ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("already in requested state"));
        assert!(v.hint.is_none());
    }

    #[test]
    fn summarize_diff_ignores_layout_jitter_and_tracks_value_and_focus() {
        let mut old = Node::new("AXWindow");
        let mut b = Node::new("AXButton");
        b.title = Some("OK".into());
        b.frame = Some(Rect::new(10.0, 10.0, 60.0, 24.0));
        let mut tf = Node::new("AXTextField");
        tf.title = Some("Name".into());
        tf.value = Some("old".into());
        tf.frame = Some(Rect::new(10.0, 50.0, 200.0, 24.0));
        old.children = vec![b, tf];

        // Pure 1 pt jitter -> zero meaningful changes
        let mut jitter = old.clone();
        jitter.children[0].frame = Some(Rect::new(11.0, 10.5, 60.0, 24.0));
        let d0 = summarize_diff(&old, &jitter);
        assert_eq!(d0.total(), 0);
        assert!(!d0.value_changed);
        assert!(!d0.focus_changed);

        // Real value + focus change + added node
        let mut new = old.clone();
        new.children[1].value = Some("new".into());
        new.children[1].focused = true;
        let mut st = Node::new("AXStaticText");
        st.value = Some("Saved".into());
        new.children.push(st);
        let d1 = summarize_diff(&old, &new);
        assert_eq!(d1.added, 1);
        assert_eq!(d1.removed, 0);
        assert_eq!(d1.changed, 1);
        assert!(d1.value_changed);
        assert!(d1.focus_changed);
    }

    #[test]
    fn verification_serde_snake_case_and_omits_none_fields() {
        let c = confirmed("target value changed");
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains("\"status\":\"confirmed\""), "{s}");
        assert!(!s.contains("\"hint\""), "{s}");
        assert!(!s.contains("\"next_call\""), "{s}");
        assert_eq!(serde_json::from_str::<StepVerification>(&s).unwrap(), c);

        let sn = suspected_noop(
            "zero delta",
            "retry front",
            NextCall::new("state", json!({"mode": "ocr"})),
        );
        let s2 = serde_json::to_string(&sn).unwrap();
        assert!(s2.contains("\"status\":\"suspected_noop\""), "{s2}");
        assert!(s2.contains("\"hint\":\"retry front\""), "{s2}");
        assert!(s2.contains("\"tool\":\"state\""), "{s2}");
        assert_eq!(serde_json::from_str::<StepVerification>(&s2).unwrap(), sn);

        let uv = unverified(
            "no pixel check",
            "inspect",
            NextCall::new("zoom", json!({"x": 0, "y": 0, "w": 100, "h": 100})),
        );
        let s3 = serde_json::to_string(&uv).unwrap();
        assert!(s3.contains("\"status\":\"unverified\""), "{s3}");
        assert_eq!(serde_json::from_str::<StepVerification>(&s3).unwrap(), uv);
    }

    #[test]
    fn menu_scroll_drag_select_and_edge_cases_classify_precisely() {
        // Menu zero diff in background -> suspected_noop suggesting raise
        let mut ev = base_ax_evidence();
        ev.in_background = true;
        let v = classify_step(ActionKind::Menu, TargetKind::MenuPath, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert_eq!(v.next_call.unwrap().tool, "act");

        // Menu with AX events and no pixel check -> unverified (not false suspected_noop)
        let mut ev = base_ax_evidence();
        ev.ax_events = 3;
        let v = classify_step(ActionKind::Menu, TargetKind::MenuPath, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);

        // Scroll with zero AX diff and zero events -> suspected_noop
        let ev = base_ax_evidence();
        let v = classify_step(ActionKind::Scroll, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert_eq!(v.next_call.unwrap().tool, "state");

        // Scroll with AX events -> confirmed
        let mut ev = base_ax_evidence();
        ev.ax_events = 2;
        let v = classify_step(ActionKind::Scroll, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);

        // Drag in background with zero diff -> suspected_noop suggesting raise
        let mut ev = base_ax_evidence();
        ev.in_background = true;
        let v = classify_step(ActionKind::Drag, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::SuspectedNoop);
        assert_eq!(v.next_call.unwrap().args["steps"][0]["op"], "raise");

        // Drag on custom UI without pixel comparison -> unverified
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: false,
            pixel_changes: None,
            ..Default::default()
        };
        let v = classify_step(ActionKind::Drag, TargetKind::Point, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);

        // SelectText with AX edit notification -> confirmed; without -> suspected_noop
        let mut ev = base_ax_evidence();
        ev.ax_edits = 1;
        assert_eq!(
            classify_step(ActionKind::SelectText, TargetKind::AxElement, &ev).status,
            VerificationStatus::Confirmed
        );
        let mut ev2 = base_ax_evidence();
        ev2.target_index = Some(4);
        let v2 = classify_step(ActionKind::SelectText, TargetKind::AxElement, &ev2);
        assert_eq!(v2.status, VerificationStatus::SuspectedNoop);
        assert_eq!(v2.next_call.unwrap().args["steps"][0]["op"], "click");

        // Type into opaque/custom focused field (no AXValue, no pixel check) -> unverified
        let ev = StepEvidence {
            app: Some("Roblox Studio".into()),
            has_custom_ui: true,
            ax_tree_observed: true,
            target_value_changed: None,
            pixel_changes: None,
            ..Default::default()
        };
        let v = classify_step(ActionKind::Type, TargetKind::WindowOrFocus, &ev);
        assert_eq!(v.status, VerificationStatus::Unverified);
        assert_eq!(v.next_call.unwrap().args["mode"], "ocr");

        // Window closed during press -> confirmed
        let mut ev = base_ax_evidence();
        ev.window_closed = true;
        let v = classify_step(ActionKind::Press, TargetKind::AxElement, &ev);
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert!(v.reason.contains("window closed"));

        // Wait capped -> unverified
        let ev = StepEvidence {
            settle_capped: true,
            ..Default::default()
        };
        assert_eq!(
            classify_step(ActionKind::Wait, TargetKind::WindowOrFocus, &ev).status,
            VerificationStatus::Unverified
        );

        // Step failed -> unverified
        let ev = StepEvidence {
            step_failed: true,
            ..Default::default()
        };
        assert_eq!(
            classify_step(ActionKind::Press, TargetKind::AxElement, &ev).status,
            VerificationStatus::Unverified
        );

        // All 16 ops round-trip through from_op / as_str
        for op in [
            "press",
            "click",
            "drag",
            "set_value",
            "select_text",
            "action",
            "focus",
            "scroll",
            "key",
            "type",
            "paste",
            "menu",
            "wait_for",
            "wait",
            "read",
            "raise",
        ] {
            let kind = ActionKind::from_op(op).expect(op);
            assert_eq!(kind.as_str(), op);
        }
        assert!(ActionKind::from_op("unknown").is_none());
    }
}
