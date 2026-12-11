//! True macOS background input without focus stealing (Spike S9, decision 0005).
//!
//! Inspired by MIT-licensed `trycua/cua` (`cua-driver`, `platform-macos/src/input/skylight.rs`)
//! and `yabai` focus-without-raise patterns:
//!
//! - [`SkyLightSymbols`]: runtime `dlopen`/`dlsym` symbol table with zero hard link
//!   dependencies on `SkyLight.framework` or any private Apple framework. Degrades cleanly
//!   when symbols are unavailable on any macOS version.
//! - [`SkyLightAuthenticator`]: probes `SLSEventAuthenticationMessage` and companion SkyLight
//!   signing/attachment SPIs dynamically with fail-safe degradation.
//! - [`WindowKeyScope`]: RAII guard that scopes a target window as key/input-eligible inside
//!   its owning process via `SLPSPostEventRecordTo` (`0xf8` event record, never calling
//!   `SLPSSetFrontProcessWithOptions`) and restores state on `Drop`.
//! - [`ActivationLease`]: thread-safe RAII AppKit activation lease (foreground fallback and
//!   background suppression).
//! - [`UserIdleGuard`]: queries hardware HID idle seconds via public
//!   `CGEventSourceSecondsSinceLastEventType` (with a testable [`IdleSource`] trait) and
//!   gates every auto-fallback to foreground input so focus is never stolen from an active user.
//! - [`BgPostEngine`]: mouse click/move/drag/scroll and keyboard/shortcut posting via
//!   `SLEventPostToPid` / `CGEventPostToPid` + `CGEventSetWindowLocation` + fields 91/92.

mod engine;
mod key_scope;
mod route;
mod skylight;
#[cfg(test)]
mod tests;

pub use engine::{BgPostEngine, BgPostReport, BgTarget};
pub use key_scope::{raw_os_hid_idle_secs, ActivationLease, AppKitActivationBackend, UserIdleGuard};
pub use route::{
    bg_pointer_active, decide_system_pointer_route, dispatch_smart_pointer, parse_env_bool,
    set_smart_bg_pointer_pref, SmartPointerOutcome,
};
pub use skylight::{AuthOutcome, SkyLightSymbols};

// ---------- structured errors ----------

/// Structured error returned by background input, idle guard, and activation lease paths.
#[derive(Clone, Debug, PartialEq)]
pub enum BgInputError {
    /// Required SkyLight / CoreGraphics symbols could not be resolved on this macOS version.
    SymbolsUnavailable { missing: &'static str },
    /// Target pid or window id is invalid (e.g. `pid <= 0`, own pid, or `window_id == 0`).
    InvalidTarget(String),
    /// Invalid step parameters (unknown chord, empty drag path, point outside window).
    InvalidInput(String),
    /// Blocked by an Axle safety invariant (system chord, own process, etc.).
    Refused(String),
    /// The user is actively using keyboard/mouse (`idle_secs < threshold_secs`); foreground
    /// fallback was refused/deferred instead of stealing focus.
    UserActive {
        idle_secs: f64,
        threshold_secs: f64,
        reason: String,
    },
    /// Aborted by the Esc kill switch or `axle stop`.
    Stopped(String),
    /// Underlying delivery or activation call failed (eligible for idle-gated fallback).
    DeliveryFailed(String),
    /// Background delivery is unavailable or failed; caller must explicitly opt into
    /// `ForegroundExplicit` (zero silent foreground fallback).
    RequiresForeground { reason: String },
    /// User is physically holding a modifier key or mouse button; refused without synthetic key-up.
    PhysicalModifierConflict(axle_core::input::PhysicalModifierConflict),
}

impl BgInputError {
    /// Terminal errors (kill switch, safety refusal, bad params, requires_foreground,
    /// physical_modifier_conflict) must NEVER trigger a foreground fallback.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            BgInputError::Stopped(_)
                | BgInputError::Refused(_)
                | BgInputError::InvalidInput(_)
                | BgInputError::UserActive { .. }
                | BgInputError::RequiresForeground { .. }
                | BgInputError::PhysicalModifierConflict(_)
        )
    }
}

impl std::fmt::Display for BgInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BgInputError::SymbolsUnavailable { missing } => write!(f, "background input unavailable: missing symbol {missing}"),
            BgInputError::InvalidTarget(m) | BgInputError::InvalidInput(m) | BgInputError::Refused(m) | BgInputError::Stopped(m) | BgInputError::DeliveryFailed(m) => {
                f.write_str(m)
            }
            BgInputError::UserActive { idle_secs, threshold_secs, reason } => write!(
                f,
                "refused foreground fallback (user active: last input {idle_secs:.1}s ago, requires >= {threshold_secs:.1}s idle; {reason})"
            ),
            BgInputError::RequiresForeground { reason } => {
                write!(f, "requires_foreground: {reason}")
            }
            BgInputError::PhysicalModifierConflict(c) => write!(f, "{c}"),
        }
    }
}

impl std::error::Error for BgInputError {}
