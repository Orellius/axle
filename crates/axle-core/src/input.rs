//! Which input method to use, in order (spike S2 + spike S9, decision 0005):
//!
//! 1. a semantic AX action or attribute set (works in the background, every app tested),
//! 2. targeted background posting (`BgPost`: `SLEventPostToPid` + `CGEventSetWindowLocation` +
//!    `WindowKeyScope` + optional `SLSEventAuthenticationMessage`; zero focus steal),
//!    or focus-by-AX + keystrokes posted to the pid (`FocusThenKeysToPid`),
//! 3. a foreground fallback (`ForegroundClick` under `ActivationLease`), **strictly gated by
//!    `UserIdleGuard`**: allowed only when the user has been HID-idle for at least the
//!    configured threshold; refused with `UserActive` otherwise so focus is never stolen.
//!
//! A HID click lands on whatever window is on top at that point, so it may only fire when the
//! target app is frontmost and its window is the one under the point ([`hid_click_allowed`]).

use serde::{Deserialize, Serialize};

use crate::node::Node;
use crate::prefs::UseMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intent {
    /// Activate a control (button, checkbox, menu item).
    Press,
    /// Replace the element's value.
    SetValue,
    /// Type text into the element.
    Type,
    /// Click at a point; no element semantics available (canvas, viewport, custom-drawn panel).
    ClickPoint,
    /// Drag along a path inside the target window.
    Drag,
    /// Scroll wheel at a point when AX scroll bar/page actions are unavailable.
    Scroll,
    /// Send a keyboard chord.
    Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// `AXUIElementPerformAction(AXPress)`.
    AxPress,
    /// `AXUIElementSetAttributeValue(AXValue)`.
    AxSetValue,
    /// Set `AXFocused`, then `SLEventPostToPid` / `CGEventPostToPid` keystrokes.
    FocusThenKeysToPid,
    /// Targeted background input via SkyLight (`SLEventPostToPid` + `CGEventSetWindowLocation`
    /// + fields 91/92 + `WindowKeyScope`), zero focus steal.
    BgPost,
    /// Activate (gated by `UserIdleGuard`, wrapped in `ActivationLease`), hover, HID input,
    /// then restore the previous app and cursor.
    ForegroundClick,
}

/// Outcome of evaluating the user-idle guard before permitting a foreground fallback.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IdleDecision {
    /// User has been HID-idle for at least `threshold_secs`; foreground fallback is allowed.
    Idle { idle_secs: f64, threshold_secs: f64 },
    /// User interacted within `threshold_secs`; foreground fallback MUST be refused/deferred.
    UserActive { idle_secs: f64, threshold_secs: f64 },
    /// Idle guard explicitly disabled (`threshold_secs <= 0.0`).
    Bypassed,
}

impl IdleDecision {
    pub fn allows_foreground(&self) -> bool {
        matches!(self, IdleDecision::Idle { .. } | IdleDecision::Bypassed)
    }

    pub fn is_user_active(&self) -> bool {
        matches!(self, IdleDecision::UserActive { .. })
    }
}

/// Pure evaluation of user HID idle seconds against `threshold_secs`.
///
/// Non-finite or negative `idle_secs` is treated conservatively as `0.0` (user active) so a
/// broken sensor reading never steals focus from a user at the keyboard.
pub fn evaluate_idle(idle_secs: f64, threshold_secs: f64) -> IdleDecision {
    if !threshold_secs.is_finite() || threshold_secs <= 0.0 {
        return IdleDecision::Bypassed;
    }
    let clamped = if idle_secs.is_finite() && idle_secs >= 0.0 {
        idle_secs
    } else {
        0.0
    };
    if clamped >= threshold_secs {
        IdleDecision::Idle {
            idle_secs: clamped,
            threshold_secs,
        }
    } else {
        IdleDecision::UserActive {
            idle_secs: clamped,
            threshold_secs,
        }
    }
}

/// Runtime capabilities and guard state fed into [`plan_input`] and [`InputPolicy::pointer_route`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputPolicy {
    /// Whether `BgPost` is available for this target (required SkyLight/CoreGraphics symbols
    /// resolved and target is eligible for background delivery).
    pub bg_available: bool,
    /// Whether the caller explicitly demanded foreground delivery (`front: true` / `raise`).
    pub force_foreground: bool,
    /// Result of evaluating `UserIdleGuard`.
    pub idle: IdleDecision,
    /// Opt-in Spike S9b Smart Background Pointer toggle (Topbar preference, defaults `false`).
    pub smart_bg_pointer: bool,
    /// Whether dynamic SkyLight event signing (`SLSSigningKeyCreate` +
    /// `SLSSigningKeyCreateAuthenticationMessageForEvent` + `SLEventSetAuthenticationMessage`)
    /// is available for `PointerRoute::SignedBgPost`.
    pub signed_auth_available: bool,
    /// Whether the target window is currently attached to an active Ghost Display.
    pub ghost_attached: bool,
}

impl InputPolicy {
    /// Legacy S2 ordering (no `BgPost`, foreground permitted). Used by [`plan`].
    pub fn legacy() -> Self {
        Self {
            bg_available: false,
            force_foreground: false,
            idle: IdleDecision::Bypassed,
            smart_bg_pointer: false,
            signed_auth_available: false,
            ghost_attached: false,
        }
    }

    /// Standard S9 background-first policy (`AX -> BgPost -> idle-gated ForegroundClick`).
    /// `smart_bg_pointer` defaults to `false` to preserve M3/M4/M5/M6 reliability.
    pub fn background_first(bg_available: bool, idle: IdleDecision) -> Self {
        Self {
            bg_available,
            force_foreground: false,
            idle,
            smart_bg_pointer: false,
            signed_auth_available: false,
            ghost_attached: false,
        }
    }

    /// Explicit foreground request (`front: true`), still gated by `UserIdleGuard`.
    pub fn foreground_forced(idle: IdleDecision) -> Self {
        Self {
            bg_available: false,
            force_foreground: true,
            idle,
            smart_bg_pointer: false,
            signed_auth_available: false,
            ghost_attached: false,
        }
    }

    /// Attach Spike S9b Smart Background Pointer & Ghost Display routing metadata.
    pub fn with_smart_bg_pointer(
        mut self,
        smart_bg_pointer: bool,
        signed_auth_available: bool,
        ghost_attached: bool,
    ) -> Self {
        self.smart_bg_pointer = smart_bg_pointer;
        self.signed_auth_available = signed_auth_available;
        self.ghost_attached = ghost_attached;
        self
    }

    /// Compute the Spike S9b [`PointerRoute`] for a pointer operation (`click`/`drag`/`wheel`)
    /// under this policy.
    pub fn pointer_route(&self, use_mode: UseMode, hold_ms: u64) -> PointerRoute {
        decide_pointer_route(PointerRouteContext {
            smart_bg_pointer: self.smart_bg_pointer,
            use_mode,
            force_foreground: self.force_foreground,
            hold_ms,
            ghost_attached: self.ghost_attached,
            bg_mouse_symbols_ok: self.bg_available,
            signed_auth_ok: self.signed_auth_available,
        })
    }
}

/// Spike S9b pointer delivery route selected by [`decide_pointer_route`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerRoute {
    /// Post background pointer events signed with a dynamic SkyLight `SLSEventAuthenticationMessage`
    /// (`SLSSigningKeyCreate` + `SLSSigningKeyCreateAuthenticationMessageForEvent` +
    /// `SLEventSetAuthenticationMessage`) + `CGEventSetWindowLocation` + `WindowKeyScope`.
    SignedBgPost,
    /// Target window is attached to an off-screen Ghost Display (`CGVirtualDisplay`): route
    /// pointer interaction on the Ghost Display without touching physical monitors or user focus.
    GhostDisplayRoute,
    /// Standard idle-gated foreground `ActivationLease` (restores front app and cursor on drop).
    ForegroundLease,
}

/// Pure inputs to [`decide_pointer_route`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointerRouteContext {
    /// Opt-in Smart Background Pointer toggle (`prefs.smart_bg_pointer`, default `false`).
    pub smart_bg_pointer: bool,
    /// Persistent interaction mode (`UseMode::Background` vs `UseMode::Front`).
    pub use_mode: UseMode,
    /// Explicit foreground request (`front: true` or batch already holding foreground).
    pub force_foreground: bool,
    /// Click hold duration in milliseconds (`hold_ms > 0` MUST stay on `ForegroundLease` for M4).
    pub hold_ms: u64,
    /// Target window is currently attached to an active Ghost Display.
    pub ghost_attached: bool,
    /// SkyLight/CoreGraphics background mouse symbols (`SLEventPostToPid`/`CGEventPostToPid` +
    /// `CGEventSetWindowLocation`) are dynamically resolved.
    pub bg_mouse_symbols_ok: bool,
    /// SkyLight event signing (`SLSSigningKeyCreate` + `SLSSigningKeyCreateAuthenticationMessageForEvent`
    /// + `SLEventSetAuthenticationMessage`) is dynamically resolved and ready.
    pub signed_auth_ok: bool,
}

/// Pure Spike S9b pointer routing decision:
/// - When `hold_ms > 0` (M4 crash-marker / SIGKILL contract), `force_foreground == true`, or
///   `use_mode == UseMode::Front`: strictly routes to [`PointerRoute::ForegroundLease`].
/// - When `ghost_attached == true` in `UseMode::Background`: routes to
///   [`PointerRoute::GhostDisplayRoute`] regardless of `smart_bg_pointer` (the window is
///   isolated on an off-screen Ghost Display).
/// - When `smart_bg_pointer == true` in `UseMode::Background`: routes to
///   [`PointerRoute::SignedBgPost`] if background mouse symbols AND SkyLight event signing
///   are available, else auto-falls back cleanly to [`PointerRoute::ForegroundLease`].
pub fn decide_pointer_route(ctx: PointerRouteContext) -> PointerRoute {
    if ctx.hold_ms > 0 || ctx.force_foreground || ctx.use_mode == UseMode::Front {
        return PointerRoute::ForegroundLease;
    }
    if ctx.ghost_attached {
        return PointerRoute::GhostDisplayRoute;
    }
    if !ctx.smart_bg_pointer {
        return PointerRoute::ForegroundLease;
    }
    if ctx.bg_mouse_symbols_ok && ctx.signed_auth_ok {
        return PointerRoute::SignedBgPost;
    }
    PointerRoute::ForegroundLease
}

/// Reason string logged when a background pointer event produced no immediate AX delta.
/// Note: lack of AX delta does NOT prove delivery failure and never triggers silent foreground fallback.
pub const POINTER_VERIFICATION_MISSED_REASON: &str =
    "signed background pointer produced no observable UI/pixel effect";

/// Phase 2 pointer fallback decision:
/// - `delivery_error == None` -> `FallbackDecision::BackgroundSucceeded` (even if no immediate AX
///   delta was observed; lack of AX delta does not prove failure and must never silently escalate).
/// - `delivery_error == Some(err)` -> `FallbackDecision::RequiresForeground` (explicit refusal,
///   zero silent foreground fallback).
pub fn decide_pointer_fallback(
    delivery_error: Option<&str>,
    _verification_missed: bool,
    _idle: IdleDecision,
) -> FallbackDecision {
    if let Some(err) = delivery_error {
        return FallbackDecision::RequiresForeground {
            reason: err.to_string(),
        };
    }
    FallbackDecision::BackgroundSucceeded
}

/// Snapshot of physical hardware HID modifier keys and mouse buttons held by the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalInputState {
    pub shift: bool,
    pub control: bool,
    pub option: bool,
    pub command: bool,
    pub left_button: bool,
    pub right_button: bool,
    pub other_button: bool,
}

impl PhysicalInputState {
    pub const fn has_conflict(self) -> bool {
        self.shift
            || self.control
            || self.option
            || self.command
            || self.left_button
            || self.right_button
            || self.other_button
    }
}

/// Structured conflict returned when the user is physically holding a modifier key or mouse
/// button before a modifier-sensitive background action. Axle NEVER posts a global key-up to
/// clear the user's physical modifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalModifierConflict {
    pub modifiers: Vec<String>,
    pub buttons: Vec<String>,
}

impl std::fmt::Display for PhysicalModifierConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "physical_modifier_conflict: user is holding physical input (modifiers={:?}, buttons={:?}); refusing without synthetic key-up",
            self.modifiers, self.buttons
        )
    }
}

impl std::error::Error for PhysicalModifierConflict {}

/// Check whether physical hardware HID modifiers or buttons conflict with a background action.
pub fn check_physical_modifier_conflict(
    state: PhysicalInputState,
) -> Result<(), PhysicalModifierConflict> {
    if !state.has_conflict() {
        return Ok(());
    }
    let mut modifiers = Vec::new();
    if state.shift {
        modifiers.push("shift".to_string());
    }
    if state.control {
        modifiers.push("ctrl".to_string());
    }
    if state.option {
        modifiers.push("opt".to_string());
    }
    if state.command {
        modifiers.push("cmd".to_string());
    }
    let mut buttons = Vec::new();
    if state.left_button {
        buttons.push("left".to_string());
    }
    if state.right_button {
        buttons.push("right".to_string());
    }
    if state.other_button {
        buttons.push("other".to_string());
    }
    Err(PhysicalModifierConflict { modifiers, buttons })
}

/// Reason a foreground fallback was withheld from an [`InputPlan`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum FallbackBlock {
    UserActive { idle_secs: f64, threshold_secs: f64 },
}

/// Ordered candidate methods (`AX -> BgPost -> ForegroundClick`) plus whether foreground
/// fallback was blocked by the user-idle guard.
#[derive(Clone, Debug, PartialEq)]
pub struct InputPlan {
    pub methods: Vec<Method>,
    pub foreground_blocked: Option<FallbackBlock>,
}

/// Decision for fallback after a background delivery attempt finishes or cannot run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FallbackDecision {
    /// Background delivery succeeded; no foreground activation needed.
    BackgroundSucceeded,
    /// Background delivery failed or is unavailable; caller must explicitly opt into
    /// `ForegroundExplicit` (zero silent foreground fallback).
    RequiresForeground { reason: String },
    /// Background delivery failed/unavailable and user is active: refuse instead of stealing
    /// focus.
    RefuseUserActive {
        reason: String,
        idle_secs: f64,
        threshold_secs: f64,
    },
}

/// Decision when background delivery has already failed or was bypassed.
#[derive(Clone, Debug, PartialEq)]
pub enum ForegroundFallbackDecision {
    /// Explicit foreground policy is required (no silent fallback from Background).
    RequiresForeground { reason: String },
    /// Foreground was explicitly authorized (`IdleDecision::Bypassed` / `ForegroundExplicit`).
    AllowExplicitForeground { reason: String },
    RefuseUserActive {
        reason: String,
        idle_secs: f64,
        threshold_secs: f64,
    },
}

/// Phase 2 foreground decision:
/// - `IdleDecision::Bypassed` (explicit `ForegroundExplicit` policy) -> `AllowExplicitForeground`
/// - `IdleDecision::Idle` (Background mode, even if user is idle) -> `RequiresForeground` (NO silent fallback!)
/// - `IdleDecision::UserActive` -> `RefuseUserActive`
pub fn decide_foreground_fallback(reason: &str, idle: IdleDecision) -> ForegroundFallbackDecision {
    match idle {
        IdleDecision::Bypassed => ForegroundFallbackDecision::AllowExplicitForeground {
            reason: reason.to_string(),
        },
        IdleDecision::Idle { .. } => ForegroundFallbackDecision::RequiresForeground {
            reason: reason.to_string(),
        },
        IdleDecision::UserActive {
            idle_secs,
            threshold_secs,
        } => ForegroundFallbackDecision::RefuseUserActive {
            reason: reason.to_string(),
            idle_secs,
            threshold_secs,
        },
    }
}

/// Pure fallback decision tree (Phase 2: zero silent foreground fallback):
/// - `bg_error == None` -> [`FallbackDecision::BackgroundSucceeded`]
/// - `bg_error == Some(why)` and `IdleDecision::UserActive` -> [`FallbackDecision::RefuseUserActive`]
/// - `bg_error == Some(why)` otherwise -> [`FallbackDecision::RequiresForeground`]
pub fn decide_fallback(bg_error: Option<&str>, idle: IdleDecision) -> FallbackDecision {
    let Some(reason) = bg_error else {
        return FallbackDecision::BackgroundSucceeded;
    };
    match decide_foreground_fallback(reason, idle) {
        ForegroundFallbackDecision::AllowExplicitForeground { reason }
        | ForegroundFallbackDecision::RequiresForeground { reason } => {
            FallbackDecision::RequiresForeground { reason }
        }
        ForegroundFallbackDecision::RefuseUserActive {
            reason,
            idle_secs,
            threshold_secs,
        } => FallbackDecision::RefuseUserActive {
            reason,
            idle_secs,
            threshold_secs,
        },
    }
}

/// Candidate methods for `intent` on `node` under `policy`, best first (`AX -> BgPost ->
/// idle-gated ForegroundClick`).
pub fn plan_input(intent: &Intent, node: Option<&Node>, policy: InputPolicy) -> InputPlan {
    let has_frame = node.and_then(|n| n.frame).is_some_and(|f| !f.is_empty());
    let enabled = node.is_none_or(|n| n.enabled);
    let mut methods = Vec::new();
    let mut foreground_blocked = None;

    let push_fg = |methods: &mut Vec<Method>, blocked: &mut Option<FallbackBlock>| match policy.idle {
        IdleDecision::Idle { .. } | IdleDecision::Bypassed => methods.push(Method::ForegroundClick),
        IdleDecision::UserActive {
            idle_secs,
            threshold_secs,
        } => {
            *blocked = Some(FallbackBlock::UserActive {
                idle_secs,
                threshold_secs,
            });
        }
    };

    match intent {
        Intent::Press => {
            if let Some(n) = node {
                if enabled && n.has_action("AXPress") {
                    methods.push(Method::AxPress);
                }
            }
            if enabled && has_frame {
                if !policy.force_foreground && policy.bg_available {
                    methods.push(Method::BgPost);
                }
                push_fg(&mut methods, &mut foreground_blocked);
            }
        }
        Intent::SetValue => {
            if let Some(n) = node {
                if enabled && n.settable {
                    methods.push(Method::AxSetValue);
                }
                if enabled {
                    if !policy.force_foreground && policy.bg_available {
                        methods.push(Method::BgPost);
                    }
                    methods.push(Method::FocusThenKeysToPid);
                }
            }
        }
        Intent::Type => {
            if enabled {
                if !policy.force_foreground && policy.bg_available {
                    methods.push(Method::BgPost);
                }
                if !policy.force_foreground {
                    methods.push(Method::FocusThenKeysToPid);
                } else {
                    push_fg(&mut methods, &mut foreground_blocked);
                }
            }
        }
        Intent::Key => {
            if !policy.force_foreground && policy.bg_available {
                methods.push(Method::BgPost);
            } else if !policy.force_foreground {
                methods.push(Method::FocusThenKeysToPid);
            }
            push_fg(&mut methods, &mut foreground_blocked);
        }
        Intent::ClickPoint | Intent::Drag | Intent::Scroll => {
            if !policy.force_foreground && policy.bg_available {
                methods.push(Method::BgPost);
            }
            push_fg(&mut methods, &mut foreground_blocked);
        }
    }

    InputPlan {
        methods,
        foreground_blocked,
    }
}

/// Legacy candidate planner (no `BgPost`, foreground permitted). Prefer [`plan_input`] when
/// `BgPost` capabilities and `UserIdleGuard` state are known.
pub fn plan(intent: &Intent, node: Option<&Node>) -> Vec<Method> {
    plan_input(intent, node, InputPolicy::legacy()).methods
}

/// Convert a global screen point (Quartz/AX top-left origin) into window-local coordinates for
/// `CGEventSetWindowLocation` (`window_local = screen_point - window_origin`).
pub fn window_local_point(
    screen_x: f64,
    screen_y: f64,
    win_origin_x: f64,
    win_origin_y: f64,
) -> (f64, f64) {
    (screen_x - win_origin_x, screen_y - win_origin_y)
}

/// Whether a window-local point lies strictly within a non-empty window of size `(win_w, win_h)`.
pub fn point_in_window(local_x: f64, local_y: f64, win_w: f64, win_h: f64) -> bool {
    local_x.is_finite()
        && local_y.is_finite()
        && win_w.is_finite()
        && win_h.is_finite()
        && win_w > 0.0
        && win_h > 0.0
        && local_x >= 0.0
        && local_y >= 0.0
        && local_x < win_w
        && local_y < win_h
}

/// A HID click goes to whatever window is on top at that point. Allow it only when the target
/// app is frontmost and the window under the point belongs to it.
pub fn hid_click_allowed(
    target_pid: i32,
    frontmost_pid: i32,
    window_owner_at_point: Option<i32>,
) -> bool {
    target_pid > 0 && frontmost_pid == target_pid && window_owner_at_point == Some(target_pid)
}

/// Chords the system acts on before any app sees them (log out, lock, force quit, app
/// switcher, Spotlight, Mission Control, screenshots). Sent with the app in front they would
/// leave the app, so axle refuses them. Matched on the parsed modifiers and the virtual key
/// code, not on names, so aliases cannot slip through. Returns why.
pub fn system_chord(m: Mods, code: u16) -> Option<&'static str> {
    // macOS virtual key codes (Carbon kVK_*).
    match code {
        12 if m.cmd && m.shift => Some("logs out"),
        12 if m.cmd && m.ctrl => Some("locks the screen"),
        53 if m.cmd && m.opt => Some("opens Force Quit"),
        48 if m.cmd => Some("switches apps"),
        49 if m.cmd || m.ctrl => Some("opens Spotlight, the emoji picker or switches input source"),
        123..=126 if m.ctrl && !m.cmd && !m.opt => Some("Mission Control and Spaces"),
        2 if m.cmd && m.opt => Some("toggles the Dock"),
        20..=23 if m.cmd && m.shift => Some("takes a screenshot"),
        103 => Some("shows the desktop"),
        96 if m.cmd => Some("toggles VoiceOver"),
        _ => None,
    }
}

/// Modifiers of a parsed chord (aliases such as `command`, `⌘`, `alt` already resolved, and
/// shift added for shifted characters such as `$`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mods {
    pub cmd: bool,
    pub shift: bool,
    pub opt: bool,
    pub ctrl: bool,
}

/// The window under the point is the target window. Unknown target (0) or a point in no window
/// (an open menu) passes; another window of the same app does not: the model saw only the
/// target window's image, so a click landing elsewhere would be blind.
pub fn same_window(target_window: u32, window_at_point: Option<u32>) -> bool {
    target_window == 0 || window_at_point.is_none_or(|w| w == target_window)
}

/// Whether a point inside `target_window` of `target_pid` is occluded by a different, non-popup
/// window of the same app (e.g. a floating utility panel overlapping the target window).
/// Returns `Some(covering_window_id)` when occluded, `None` otherwise.
pub fn same_app_occlusion_window(
    target_pid: i32,
    target_window: u32,
    hit: Option<(i32, Option<u32>)>,
    is_own_popup: bool,
) -> Option<u32> {
    if target_window == 0 || is_own_popup {
        return None;
    }
    let (owner_pid, under_win) = hit?;
    if owner_pid != target_pid {
        return None;
    }
    let under = under_win?;
    (under != target_window).then_some(under)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Rect;

    fn button(with_press: bool, enabled: bool) -> Node {
        let mut n = Node::new("AXButton");
        n.title = Some("Save".into());
        n.frame = Some(Rect::new(10.0, 20.0, 80.0, 24.0));
        n.enabled = enabled;
        if with_press {
            n.actions = vec!["AXPress".into()];
        }
        n
    }

    #[test]
    fn evaluate_idle_handles_thresholds_and_invalid_readings() {
        assert_eq!(
            evaluate_idle(5.0, 3.0),
            IdleDecision::Idle {
                idle_secs: 5.0,
                threshold_secs: 3.0
            }
        );
        assert_eq!(
            evaluate_idle(3.0, 3.0),
            IdleDecision::Idle {
                idle_secs: 3.0,
                threshold_secs: 3.0
            }
        );
        assert_eq!(
            evaluate_idle(2.99, 3.0),
            IdleDecision::UserActive {
                idle_secs: 2.99,
                threshold_secs: 3.0
            }
        );
        assert_eq!(
            evaluate_idle(0.0, 3.0),
            IdleDecision::UserActive {
                idle_secs: 0.0,
                threshold_secs: 3.0
            }
        );
        // Sensor glitches (NaN / negative / inf) must conservatively report active (0.0).
        assert_eq!(
            evaluate_idle(f64::NAN, 3.0),
            IdleDecision::UserActive {
                idle_secs: 0.0,
                threshold_secs: 3.0
            }
        );
        assert_eq!(
            evaluate_idle(-1.5, 3.0),
            IdleDecision::UserActive {
                idle_secs: 0.0,
                threshold_secs: 3.0
            }
        );
        assert_eq!(
            evaluate_idle(f64::INFINITY, 3.0),
            IdleDecision::UserActive {
                idle_secs: 0.0,
                threshold_secs: 3.0
            }
        );
        // Non-positive threshold disables the guard explicitly.
        assert_eq!(evaluate_idle(0.1, 0.0), IdleDecision::Bypassed);
        assert_eq!(evaluate_idle(0.1, -1.0), IdleDecision::Bypassed);
        assert!(IdleDecision::Idle {
            idle_secs: 3.0,
            threshold_secs: 3.0
        }
        .allows_foreground());
        assert!(IdleDecision::Bypassed.allows_foreground());
        assert!(!IdleDecision::UserActive {
            idle_secs: 0.5,
            threshold_secs: 3.0
        }
        .allows_foreground());
    }

    #[test]
    fn plan_input_orders_ax_then_bg_post_then_foreground_when_idle() {
        let btn = button(true, true);
        let p = plan_input(
            &Intent::Press,
            Some(&btn),
            InputPolicy::background_first(true, evaluate_idle(5.0, 3.0)),
        );
        assert_eq!(
            p.methods,
            vec![Method::AxPress, Method::BgPost, Method::ForegroundClick]
        );
        assert_eq!(p.foreground_blocked, None);

        let canvas = button(false, true);
        let p = plan_input(
            &Intent::Press,
            Some(&canvas),
            InputPolicy::background_first(true, evaluate_idle(5.0, 3.0)),
        );
        assert_eq!(p.methods, vec![Method::BgPost, Method::ForegroundClick]);
        assert_eq!(p.foreground_blocked, None);

        for intent in [Intent::ClickPoint, Intent::Drag, Intent::Scroll] {
            let p = plan_input(
                &intent,
                None,
                InputPolicy::background_first(true, evaluate_idle(4.0, 3.0)),
            );
            assert_eq!(p.methods, vec![Method::BgPost, Method::ForegroundClick]);
            assert_eq!(p.foreground_blocked, None);
        }
    }

    #[test]
    fn plan_input_withholds_foreground_when_user_is_active() {
        let active = evaluate_idle(0.4, 3.0);
        let btn = button(true, true);
        let p = plan_input(
            &Intent::Press,
            Some(&btn),
            InputPolicy::background_first(true, active),
        );
        assert_eq!(p.methods, vec![Method::AxPress, Method::BgPost]);
        assert_eq!(
            p.foreground_blocked,
            Some(FallbackBlock::UserActive {
                idle_secs: 0.4,
                threshold_secs: 3.0
            })
        );

        // If background symbols are unavailable AND user is active, ClickPoint yields empty methods + block.
        let p = plan_input(
            &Intent::ClickPoint,
            None,
            InputPolicy::background_first(false, active),
        );
        assert!(p.methods.is_empty());
        assert_eq!(
            p.foreground_blocked,
            Some(FallbackBlock::UserActive {
                idle_secs: 0.4,
                threshold_secs: 3.0
            })
        );

        // Forced foreground still respects user-idle guard.
        let p = plan_input(&Intent::ClickPoint, None, InputPolicy::foreground_forced(active));
        assert!(p.methods.is_empty());
        assert_eq!(
            p.foreground_blocked,
            Some(FallbackBlock::UserActive {
                idle_secs: 0.4,
                threshold_secs: 3.0
            })
        );
    }

    #[test]
    fn decide_foreground_fallback_matrix() {
        assert_eq!(
            decide_foreground_fallback("bg failed", evaluate_idle(5.0, 3.0)),
            ForegroundFallbackDecision::RequiresForeground {
                reason: "bg failed".into()
            }
        );
        assert_eq!(
            decide_foreground_fallback("bg failed", IdleDecision::Bypassed),
            ForegroundFallbackDecision::AllowExplicitForeground {
                reason: "bg failed".into()
            }
        );
        assert_eq!(
            decide_foreground_fallback("bg failed", evaluate_idle(0.5, 3.0)),
            ForegroundFallbackDecision::RefuseUserActive {
                reason: "bg failed".into(),
                idle_secs: 0.5,
                threshold_secs: 3.0,
            }
        );
    }

    #[test]
    fn plan_input_respects_disabled_controls_and_key_intents() {
        let disabled = button(true, false);
        let p = plan_input(
            &Intent::Press,
            Some(&disabled),
            InputPolicy::background_first(true, evaluate_idle(10.0, 3.0)),
        );
        assert!(p.methods.is_empty());
        assert_eq!(p.foreground_blocked, None);

        let p = plan_input(
            &Intent::Key,
            None,
            InputPolicy::background_first(true, evaluate_idle(10.0, 3.0)),
        );
        assert_eq!(p.methods, vec![Method::BgPost, Method::ForegroundClick]);

        let p = plan_input(
            &Intent::Key,
            None,
            InputPolicy::background_first(false, evaluate_idle(0.2, 3.0)),
        );
        assert_eq!(p.methods, vec![Method::FocusThenKeysToPid]);
        assert_eq!(
            p.foreground_blocked,
            Some(FallbackBlock::UserActive {
                idle_secs: 0.2,
                threshold_secs: 3.0
            })
        );
    }

    #[test]
    fn decide_fallback_matrix() {
        assert_eq!(
            decide_fallback(None, evaluate_idle(0.0, 3.0)),
            FallbackDecision::BackgroundSucceeded
        );
        assert_eq!(
            decide_fallback(Some("symbols missing"), evaluate_idle(6.0, 3.0)),
            FallbackDecision::RequiresForeground {
                reason: "symbols missing".into()
            }
        );
        assert_eq!(
            decide_fallback(Some("symbols missing"), IdleDecision::Bypassed),
            FallbackDecision::RequiresForeground {
                reason: "symbols missing".into()
            }
        );
        assert_eq!(
            decide_fallback(Some("symbols missing"), evaluate_idle(1.2, 3.0)),
            FallbackDecision::RefuseUserActive {
                reason: "symbols missing".into(),
                idle_secs: 1.2,
                threshold_secs: 3.0
            }
        );
    }

    #[test]
    fn window_local_coordinate_math_and_bounds() {
        assert_eq!(window_local_point(350.0, 225.0, 100.0, 50.0), (250.0, 175.0));
        assert!(point_in_window(0.0, 0.0, 800.0, 600.0));
        assert!(point_in_window(799.5, 599.5, 800.0, 600.0));
        assert!(!point_in_window(-0.1, 10.0, 800.0, 600.0));
        assert!(!point_in_window(800.0, 10.0, 800.0, 600.0));
        assert!(!point_in_window(10.0, 10.0, 0.0, 600.0));
        assert!(!point_in_window(f64::NAN, 10.0, 800.0, 600.0));
    }

    #[test]
    fn same_app_occlusion_detects_floating_same_app_windows_and_allows_popups() {
        // Another window of the same app covers the point -> occluded.
        assert_eq!(
            same_app_occlusion_window(100, 500, Some((100, Some(501))), false),
            Some(501)
        );
        // Own popup (menu / dropdown) of the same app -> allowed.
        assert_eq!(
            same_app_occlusion_window(100, 500, Some((100, Some(501))), true),
            None
        );
        // Same window -> allowed.
        assert_eq!(
            same_app_occlusion_window(100, 500, Some((100, Some(500))), false),
            None
        );
        // Different app's window -> not same-app occlusion.
        assert_eq!(
            same_app_occlusion_window(100, 500, Some((200, Some(999))), false),
            None
        );
        // Unknown target window (0) or no window under point -> allowed.
        assert_eq!(
            same_app_occlusion_window(100, 0, Some((100, Some(501))), false),
            None
        );
        assert_eq!(
            same_app_occlusion_window(100, 500, Some((100, None)), false),
            None
        );
        assert_eq!(same_app_occlusion_window(100, 500, None, false), None);
    }

    #[test]
    fn decide_pointer_route_preserves_default_foreground_and_routes_s9b_cleanly() {
        let base = PointerRouteContext {
            smart_bg_pointer: false,
            use_mode: UseMode::Background,
            force_foreground: false,
            hold_ms: 0,
            ghost_attached: true,
            bg_mouse_symbols_ok: true,
            signed_auth_ok: true,
        };
        // Ghost Display windows always route to GhostDisplayRoute even when smart_bg_pointer == false.
        assert_eq!(decide_pointer_route(base), PointerRoute::GhostDisplayRoute);

        // Non-ghost window with smart_bg_pointer == false routes strictly to ForegroundLease.
        let non_ghost_off = PointerRouteContext {
            ghost_attached: false,
            ..base
        };
        assert_eq!(decide_pointer_route(non_ghost_off), PointerRoute::ForegroundLease);

        // With smart_bg_pointer == true + ghost_attached == true -> prefers GhostDisplayRoute!
        let ghost = PointerRouteContext {
            smart_bg_pointer: true,
            ..base
        };
        assert_eq!(decide_pointer_route(ghost), PointerRoute::GhostDisplayRoute);

        // GhostDisplayRoute wins even if signed_auth_ok is false (window is isolated off-screen).
        let ghost_no_sign = PointerRouteContext {
            signed_auth_ok: false,
            ..ghost
        };
        assert_eq!(
            decide_pointer_route(ghost_no_sign),
            PointerRoute::GhostDisplayRoute
        );

        // hold_ms > 0 MUST ALWAYS route to ForegroundLease (M4 crash-marker + SIGKILL contract).
        assert_eq!(
            decide_pointer_route(PointerRouteContext { hold_ms: 1, ..ghost }),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                hold_ms: 1500,
                ghost_attached: false,
                ..ghost
            }),
            PointerRoute::ForegroundLease
        );

        // force_foreground or UseMode::Front ALWAYS route to ForegroundLease.
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                force_foreground: true,
                ..ghost
            }),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                use_mode: UseMode::Front,
                ..ghost
            }),
            PointerRoute::ForegroundLease
        );

        // Not on Ghost Display + symbols ok + signed auth ok -> SignedBgPost.
        let signed = PointerRouteContext {
            ghost_attached: false,
            ..ghost
        };
        assert_eq!(decide_pointer_route(signed), PointerRoute::SignedBgPost);

        // Missing signing or missing bg mouse symbols -> auto-fallback to ForegroundLease.
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                signed_auth_ok: false,
                ..signed
            }),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                bg_mouse_symbols_ok: false,
                ..signed
            }),
            PointerRoute::ForegroundLease
        );

        // InputPolicy builder + pointer_route integration:
        let idle = evaluate_idle(5.0, 3.0);
        let default_pol = InputPolicy::background_first(true, idle);
        assert!(!default_pol.smart_bg_pointer);
        assert_eq!(
            default_pol.pointer_route(UseMode::Background, 0),
            PointerRoute::ForegroundLease
        );

        let s9b_signed = default_pol.with_smart_bg_pointer(true, true, false);
        assert_eq!(
            s9b_signed.pointer_route(UseMode::Background, 0),
            PointerRoute::SignedBgPost
        );
        assert_eq!(
            s9b_signed.pointer_route(UseMode::Background, 200),
            PointerRoute::ForegroundLease
        );

        let s9b_ghost = default_pol.with_smart_bg_pointer(true, true, true);
        assert_eq!(
            s9b_ghost.pointer_route(UseMode::Background, 0),
            PointerRoute::GhostDisplayRoute
        );
    }

    #[test]
    fn decide_pointer_fallback_refuses_silent_escalation_and_ignores_ax_delta_absence() {
        let idle = evaluate_idle(6.0, 3.0);
        let active = evaluate_idle(0.3, 3.0);

        // Delivered & verified -> no fallback.
        assert_eq!(
            decide_pointer_fallback(None, false, active),
            FallbackDecision::BackgroundSucceeded
        );
        // Delivery error -> explicit RequiresForeground (never silent Foreground fallback).
        assert_eq!(
            decide_pointer_fallback(Some("signing null"), false, idle),
            FallbackDecision::RequiresForeground {
                reason: "signing null".into()
            }
        );
        assert_eq!(
            decide_pointer_fallback(Some("signing null"), false, active),
            FallbackDecision::RequiresForeground {
                reason: "signing null".into()
            }
        );
        // Lack of AX delta does NOT prove failure and MUST NOT trigger foreground fallback.
        assert_eq!(
            decide_pointer_fallback(None, true, idle),
            FallbackDecision::BackgroundSucceeded
        );
        assert_eq!(
            decide_pointer_fallback(None, true, active),
            FallbackDecision::BackgroundSucceeded
        );
    }

    #[test]
    fn physical_modifier_conflict_detects_held_keys_and_buttons() {
        assert!(check_physical_modifier_conflict(PhysicalInputState::default()).is_ok());

        let shift_held = PhysicalInputState {
            shift: true,
            ..Default::default()
        };
        let err = check_physical_modifier_conflict(shift_held).unwrap_err();
        assert_eq!(err.modifiers, vec!["shift"]);
        assert!(err.buttons.is_empty());

        let combo = PhysicalInputState {
            command: true,
            left_button: true,
            ..Default::default()
        };
        let err = check_physical_modifier_conflict(combo).unwrap_err();
        assert_eq!(err.modifiers, vec!["cmd"]);
        assert_eq!(err.buttons, vec!["left"]);
    }
}
