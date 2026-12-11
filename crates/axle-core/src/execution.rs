//! Immutable execution policy, explicit state machine, native effect allowlist,
//! and background backend classification (Phase 1: Input Isolation).
//!
//! Pure domain model: zero macOS FFI calls, fully unit-tested.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::prefs::UseMode;

/// Immutable execution policy for an `act` batch or `run` script session.
///
/// Ordered from strictest (`StrictBackground`) to most permissive (`ForegroundExplicit`).
/// Once locked at batch/session entry, a policy may never be upgraded mid-batch or from
/// inside a QuickJS `run` script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPolicy {
    /// Host default: zero focus steals, zero cursor warp/disassociation, zero pasteboard
    /// mutation, zero window/display moves, and zero silent foreground fallback.
    #[default]
    StrictBackground,
    /// Background-preferred execution (allows opt-in background backends, still refuses
    /// unrequested silent foreground fallback).
    Background,
    /// Explicitly authorized foreground execution (user-selected Front mode or dedicated
    /// headless VM gate runner).
    ForegroundExplicit,
}

impl ExecutionPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExecutionPolicy::StrictBackground => "strict_background",
            ExecutionPolicy::Background => "background",
            ExecutionPolicy::ForegroundExplicit => "foreground_explicit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "strict_background" | "strict-background" | "strict" => {
                Some(ExecutionPolicy::StrictBackground)
            }
            "background" | "bg" => Some(ExecutionPolicy::Background),
            "foreground_explicit" | "foreground-explicit" | "foreground" | "front" | "fg" => {
                Some(ExecutionPolicy::ForegroundExplicit)
            }
            _ => None,
        }
    }

    /// Derive the default Host `ExecutionPolicy` from user `UseMode` and an optional
    /// environment override (`AXLE_EXECUTION_POLICY`).
    ///
    /// On the Host, `UseMode::Background` defaults to `StrictBackground`.
    pub fn resolve_host_default(use_mode: UseMode, env_override: Option<&str>) -> Self {
        if let Some(p) = env_override.and_then(Self::parse) {
            return p;
        }
        match use_mode {
            UseMode::Background => ExecutionPolicy::StrictBackground,
            UseMode::Front => ExecutionPolicy::ForegroundExplicit,
        }
    }

    /// True if `requested` would escalate privileges beyond `self`.
    pub const fn would_escalate(self, requested: ExecutionPolicy) -> bool {
        (requested as u8) > (self as u8)
    }

    /// True if foreground acquisition (`ForegroundLease`, `AXRaise`, `activate`, HID posts)
    /// is permitted under this policy.
    pub const fn allows_foreground(self) -> bool {
        matches!(self, ExecutionPolicy::ForegroundExplicit)
    }
}

impl fmt::Display for ExecutionPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!("unknown execution policy {s:?}: expected `strict_background`, `background`, or `foreground_explicit`")
        })
    }
}

/// Error returned when a caller or script attempts to escalate an immutable `ExecutionPolicy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyEscalationError {
    pub locked: ExecutionPolicy,
    pub requested: ExecutionPolicy,
}

impl fmt::Display for PolicyEscalationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "policy escalation denied: batch/session is locked to `{}` and cannot upgrade to `{}`",
            self.locked, self.requested
        )
    }
}

impl std::error::Error for PolicyEscalationError {}

/// Immutable policy token bound at batch or script start.
///
/// Guarantees a batch or QuickJS `run` session can only keep or narrow its policy, never
/// escalate it mid-flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionPolicyLock {
    policy: ExecutionPolicy,
}

impl ExecutionPolicyLock {
    pub const fn new(policy: ExecutionPolicy) -> Self {
        Self { policy }
    }

    pub const fn policy(self) -> ExecutionPolicy {
        self.policy
    }

    /// Derive a child lock for a nested call (e.g. `app.act()` inside QuickJS `run`).
    /// Rejects any attempt to escalate above `self.policy`.
    pub fn derive_child(
        self,
        requested: Option<ExecutionPolicy>,
    ) -> Result<Self, PolicyEscalationError> {
        match requested {
            None => Ok(self),
            Some(req) if self.policy.would_escalate(req) => Err(PolicyEscalationError {
                locked: self.policy,
                requested: req,
            }),
            Some(req) => Ok(Self { policy: req }),
        }
    }
}

/// Explicit lifecycle state of an `act` batch, decoupled from `ExecutionPolicy`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    #[default]
    Idle,
    Preflight,
    BackgroundExecuting,
    ForegroundAcquiring,
    ForegroundExecuting,
    Verifying,
    YieldRequested,
    Aborting,
    Reconciling,
    Completed,
    Failed,
}

impl ExecutionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExecutionState::Idle => "idle",
            ExecutionState::Preflight => "preflight",
            ExecutionState::BackgroundExecuting => "background_executing",
            ExecutionState::ForegroundAcquiring => "foreground_acquiring",
            ExecutionState::ForegroundExecuting => "foreground_executing",
            ExecutionState::Verifying => "verifying",
            ExecutionState::YieldRequested => "yield_requested",
            ExecutionState::Aborting => "aborting",
            ExecutionState::Reconciling => "reconciling",
            ExecutionState::Completed => "completed",
            ExecutionState::Failed => "failed",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, ExecutionState::Completed | ExecutionState::Failed)
    }

    pub const fn is_foreground(self) -> bool {
        matches!(
            self,
            ExecutionState::ForegroundAcquiring | ExecutionState::ForegroundExecuting
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateTransitionError {
    PolicyForbidsForeground {
        policy: ExecutionPolicy,
        target: ExecutionState,
    },
    TerminalState {
        from: ExecutionState,
        to: ExecutionState,
    },
}

impl fmt::Display for StateTransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateTransitionError::PolicyForbidsForeground { policy, target } => {
                write!(
                    f,
                    "execution policy `{policy}` forbids entering state `{}`",
                    target.as_str()
                )
            }
            StateTransitionError::TerminalState { from, to } => {
                write!(
                    f,
                    "cannot transition from terminal state `{}` to `{}`",
                    from.as_str(),
                    to.as_str()
                )
            }
        }
    }
}

impl std::error::Error for StateTransitionError {}

/// Tracks `ExecutionState` under an immutable `ExecutionPolicyLock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionStateMachine {
    lock: ExecutionPolicyLock,
    state: ExecutionState,
}

impl ExecutionStateMachine {
    pub const fn new(lock: ExecutionPolicyLock) -> Self {
        Self {
            lock,
            state: ExecutionState::Idle,
        }
    }

    pub const fn policy(&self) -> ExecutionPolicy {
        self.lock.policy()
    }

    pub const fn state(&self) -> ExecutionState {
        self.state
    }

    pub fn transition(&mut self, next: ExecutionState) -> Result<(), StateTransitionError> {
        if self.state.is_terminal() {
            return Err(StateTransitionError::TerminalState {
                from: self.state,
                to: next,
            });
        }
        if next.is_foreground() && !self.lock.policy().allows_foreground() {
            return Err(StateTransitionError::PolicyForbidsForeground {
                policy: self.lock.policy(),
                target: next,
            });
        }
        self.state = next;
        Ok(())
    }
}

/// Explicit background delivery backends.
///
/// Separates public Accessibility and `CGEventPostToPid` from the private SkyLight SPI
/// (`WindowKeyScope` / `SLPSPostEventRecordTo` `0xf8` / `SLSSigningKey`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundBackend {
    /// Public macOS Accessibility API (`AXUIElementPerformAction`, `AXUIElementSetAttributeValue`).
    Accessibility,
    /// Public CoreGraphics per-PID event posting (`CGEventPostToPid`).
    PublicPidEvents,
    /// Opt-in experimental SkyLight SPIs (`SLPSPostEventRecordTo` `0xf8`, `SLSSigningKey`,
    /// `SLEventPostToPid`). Never enabled implicitly under `StrictBackground`.
    ExperimentalSkyLight,
}

impl BackgroundBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            BackgroundBackend::Accessibility => "accessibility",
            BackgroundBackend::PublicPidEvents => "public_pid_events",
            BackgroundBackend::ExperimentalSkyLight => "experimental_skylight",
        }
    }

    /// True if this backend is permitted under `policy` and `experimental_skylight_opt_in`.
    pub const fn is_allowed(self, policy: ExecutionPolicy, experimental_skylight_opt_in: bool) -> bool {
        match self {
            BackgroundBackend::Accessibility | BackgroundBackend::PublicPidEvents => true,
            BackgroundBackend::ExperimentalSkyLight => {
                experimental_skylight_opt_in && !matches!(policy, ExecutionPolicy::StrictBackground)
            }
        }
    }
}

/// Every side-effecting native macOS operation gated by the ExecutionPolicy allowlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeEffect {
    AxRead,
    AxAction,
    AxSetValue,
    PublicPidEvent,
    ExperimentalSkyLightEvent,
    ForegroundLease,
    AxRaise,
    AppActivate,
    HidEventPost,
    CursorWarp,
    CursorDisassociate,
    PasteboardMutate,
    InputSourceChange,
    WindowOrDisplayMove,
}

impl NativeEffect {
    pub const fn as_str(self) -> &'static str {
        match self {
            NativeEffect::AxRead => "ax_read",
            NativeEffect::AxAction => "ax_action",
            NativeEffect::AxSetValue => "ax_set_value",
            NativeEffect::PublicPidEvent => "public_pid_event",
            NativeEffect::ExperimentalSkyLightEvent => "experimental_skylight_event",
            NativeEffect::ForegroundLease => "foreground_lease",
            NativeEffect::AxRaise => "ax_raise",
            NativeEffect::AppActivate => "app_activate",
            NativeEffect::HidEventPost => "hid_event_post",
            NativeEffect::CursorWarp => "cursor_warp",
            NativeEffect::CursorDisassociate => "cursor_disassociate",
            NativeEffect::PasteboardMutate => "pasteboard_mutate",
            NativeEffect::InputSourceChange => "input_source_change",
            NativeEffect::WindowOrDisplayMove => "window_or_display_move",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeEffectDenied {
    pub policy: ExecutionPolicy,
    pub effect: NativeEffect,
}

impl fmt::Display for NativeEffectDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "native effect `{}` is forbidden under execution policy `{}`",
            self.effect.as_str(),
            self.policy.as_str()
        )
    }
}

impl std::error::Error for NativeEffectDenied {}

/// Enforce the native-layer allowlist for `effect` under `policy`.
///
/// In `StrictBackground`:
/// - ALLOWED: `AxRead`, `AxAction`, `AxSetValue`, `PublicPidEvent`.
/// - FORBIDDEN: `ForegroundLease`, `AxRaise`, `AppActivate`, `HidEventPost`, `CursorWarp`,
///   `CursorDisassociate`, `PasteboardMutate`, `InputSourceChange`, `WindowOrDisplayMove`,
///   and `ExperimentalSkyLightEvent`.
pub const fn check_native_effect(
    policy: ExecutionPolicy,
    effect: NativeEffect,
    experimental_skylight_opt_in: bool,
) -> Result<(), NativeEffectDenied> {
    let allowed = match policy {
        ExecutionPolicy::StrictBackground => matches!(
            effect,
            NativeEffect::AxRead
                | NativeEffect::AxAction
                | NativeEffect::AxSetValue
                | NativeEffect::PublicPidEvent
        ),
        ExecutionPolicy::Background => match effect {
            NativeEffect::AxRead
            | NativeEffect::AxAction
            | NativeEffect::AxSetValue
            | NativeEffect::PublicPidEvent
            | NativeEffect::WindowOrDisplayMove => true,
            NativeEffect::ExperimentalSkyLightEvent => experimental_skylight_opt_in,
            NativeEffect::ForegroundLease
            | NativeEffect::AxRaise
            | NativeEffect::AppActivate
            | NativeEffect::HidEventPost
            | NativeEffect::CursorWarp
            | NativeEffect::CursorDisassociate
            | NativeEffect::PasteboardMutate
            | NativeEffect::InputSourceChange => false,
        },
        ExecutionPolicy::ForegroundExplicit => match effect {
            NativeEffect::ExperimentalSkyLightEvent => experimental_skylight_opt_in,
            _ => true,
        },
    };
    if allowed {
        Ok(())
    } else {
        Err(NativeEffectDenied { policy, effect })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_default_is_strict_background() {
        assert_eq!(ExecutionPolicy::default(), ExecutionPolicy::StrictBackground);
        assert_eq!(
            ExecutionPolicy::resolve_host_default(UseMode::Background, None),
            ExecutionPolicy::StrictBackground
        );
        assert_eq!(
            ExecutionPolicy::resolve_host_default(UseMode::Front, None),
            ExecutionPolicy::ForegroundExplicit
        );
        assert_eq!(
            ExecutionPolicy::resolve_host_default(UseMode::Background, Some("foreground_explicit")),
            ExecutionPolicy::ForegroundExplicit
        );
    }

    #[test]
    fn policy_lock_forbids_escalation_and_allows_narrowing() {
        let strict = ExecutionPolicyLock::new(ExecutionPolicy::StrictBackground);
        assert_eq!(strict.derive_child(None), Ok(strict));
        assert_eq!(
            strict.derive_child(Some(ExecutionPolicy::StrictBackground)),
            Ok(strict)
        );
        assert!(strict.derive_child(Some(ExecutionPolicy::Background)).is_err());
        assert!(strict
            .derive_child(Some(ExecutionPolicy::ForegroundExplicit))
            .is_err());

        let fg = ExecutionPolicyLock::new(ExecutionPolicy::ForegroundExplicit);
        assert_eq!(
            fg.derive_child(Some(ExecutionPolicy::StrictBackground)),
            Ok(ExecutionPolicyLock::new(ExecutionPolicy::StrictBackground))
        );
    }

    #[test]
    fn strict_background_forbids_all_host_disruptive_native_effects() {
        let allowed = [
            NativeEffect::AxRead,
            NativeEffect::AxAction,
            NativeEffect::AxSetValue,
            NativeEffect::PublicPidEvent,
        ];
        for eff in allowed {
            assert!(
                check_native_effect(ExecutionPolicy::StrictBackground, eff, true).is_ok(),
                "{eff:?} should be allowed in StrictBackground"
            );
        }

        let forbidden = [
            NativeEffect::ForegroundLease,
            NativeEffect::AxRaise,
            NativeEffect::AppActivate,
            NativeEffect::HidEventPost,
            NativeEffect::CursorWarp,
            NativeEffect::CursorDisassociate,
            NativeEffect::PasteboardMutate,
            NativeEffect::InputSourceChange,
            NativeEffect::WindowOrDisplayMove,
            NativeEffect::ExperimentalSkyLightEvent,
        ];
        for eff in forbidden {
            assert!(
                check_native_effect(ExecutionPolicy::StrictBackground, eff, true).is_err(),
                "{eff:?} must be forbidden in StrictBackground even with experimental opt-in"
            );
        }
    }

    #[test]
    fn state_machine_blocks_foreground_states_under_strict_background() {
        let mut sm =
            ExecutionStateMachine::new(ExecutionPolicyLock::new(ExecutionPolicy::StrictBackground));
        assert!(sm.transition(ExecutionState::Preflight).is_ok());
        assert!(sm.transition(ExecutionState::BackgroundExecuting).is_ok());
        assert!(matches!(
            sm.transition(ExecutionState::ForegroundAcquiring),
            Err(StateTransitionError::PolicyForbidsForeground { .. })
        ));
        assert!(matches!(
            sm.transition(ExecutionState::ForegroundExecuting),
            Err(StateTransitionError::PolicyForbidsForeground { .. })
        ));
        assert!(sm.transition(ExecutionState::Verifying).is_ok());
        assert!(sm.transition(ExecutionState::Completed).is_ok());
        assert!(matches!(
            sm.transition(ExecutionState::Idle),
            Err(StateTransitionError::TerminalState { .. })
        ));
    }

    #[test]
    fn background_backend_isolates_experimental_skylight() {
        assert!(BackgroundBackend::Accessibility.is_allowed(ExecutionPolicy::StrictBackground, false));
        assert!(BackgroundBackend::PublicPidEvents.is_allowed(ExecutionPolicy::StrictBackground, false));
        assert!(
            !BackgroundBackend::ExperimentalSkyLight.is_allowed(ExecutionPolicy::StrictBackground, true)
        );
        assert!(!BackgroundBackend::ExperimentalSkyLight.is_allowed(ExecutionPolicy::Background, false));
        assert!(BackgroundBackend::ExperimentalSkyLight.is_allowed(ExecutionPolicy::Background, true));
    }
}
