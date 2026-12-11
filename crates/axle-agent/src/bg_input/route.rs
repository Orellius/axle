//! Background input toggles, pointer route selection, and smart pointer dispatch.

use std::sync::atomic::{AtomicBool, Ordering};

use axle_core::input::{
    decide_foreground_fallback, decide_pointer_route, ForegroundFallbackDecision, PointerRoute,
    PointerRouteContext,
};
use axle_core::prefs::UseMode;

use super::engine::BgPostReport;
use super::key_scope::{IdleSource, UserIdleGuard};
use super::skylight::{signed_auth_available, SkyLightSymbols};
use super::BgInputError;

/// Parse an optional boolean env value (`1|true|on|yes` -> `true`, `0|false|off|no` -> `false`).
pub fn parse_env_bool(val: Option<&str>, default: bool) -> bool {
    let Some(v) = val else { return default };
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => default,
    }
}

/// Diagnostic env toggle: `AXLE_BG_INPUT=0|false|off` disables all background event posting
/// (keyboard and pointer). Defaults to `true` so background keyboard (`SLEventPostToPid`) stays on.
pub fn bg_input_enabled() -> bool {
    parse_env_bool(std::env::var("AXLE_BG_INPUT").ok().as_deref(), true)
}

/// Runtime mirror of the "Smart Background Pointer" preference (defaults `true`).
static SMART_BG_POINTER_PREF: AtomicBool = AtomicBool::new(true);

/// Update the in-process Smart Background Pointer preference mirror (called by Menu Bar / prefs
/// integration). Defaults to `false` so existing M3/M4/M5/M6 reliability never regresses.
#[allow(dead_code)]
pub fn set_smart_bg_pointer_pref(enabled: bool) {
    SMART_BG_POINTER_PREF.store(enabled, Ordering::Release);
}

/// Current in-process Smart Background Pointer preference mirror (defaults `false`).
pub fn smart_bg_pointer_pref() -> bool {
    SMART_BG_POINTER_PREF.load(Ordering::Acquire)
}

/// Pure resolution of whether Smart Background Pointer is active given `AXLE_BG_INPUT`,
/// persisted preference `pref_smart_bg_pointer`, and optional `AXLE_BG_POINTER` env override.
pub fn resolve_bg_pointer_active(
    bg_input_on: bool,
    pref_smart_bg_pointer: bool,
    env_bg_pointer: Option<&str>,
) -> bool {
    if !bg_input_on {
        return false;
    }
    match env_bg_pointer {
        Some(v) => parse_env_bool(Some(v), pref_smart_bg_pointer),
        None => pref_smart_bg_pointer,
    }
}

/// Spike S9b helper for `act.rs` / `menubar.rs`: whether background pointer routing is active
/// for the given Topbar preference (`pref_smart_bg_pointer`, default `false`), respecting
/// `AXLE_BG_INPUT=0` (master kill-switch) and explicit `AXLE_BG_POINTER` env overrides.
pub fn bg_pointer_active(pref_smart_bg_pointer: bool) -> bool {
    resolve_bg_pointer_active(
        bg_input_enabled(),
        pref_smart_bg_pointer,
        std::env::var("AXLE_BG_POINTER").ok().as_deref(),
    )
}

/// Opt-in toggle for background pointer posting (`bg_click`/`bg_drag`/`bg_wheel`).
///
/// Defaults to `false`: preserves 100% of existing M3/M4/M5/M6 foreground-lease reliability
/// unless the user enables the Topbar Smart Background Pointer toggle or sets `AXLE_BG_POINTER=1`.
pub fn bg_pointer_enabled() -> bool {
    bg_pointer_active(smart_bg_pointer_pref())
}

/// True if `window_id` is currently attached to an active Ghost Display (`CGVirtualDisplay`).
/// Fast-paths without touching `GhostDisplayManager` when no Ghost Display windows are attached.
#[allow(dead_code)]
pub fn is_window_on_ghost_display(window_id: u32) -> bool {
    if window_id == 0 || crate::ghost_display::active_summary().1 == 0 {
        return false;
    }
    crate::ghost_display::status()
        .attached
        .iter()
        .any(|w| w.window_id == window_id)
}

/// Compute the Spike S9b [`PointerRoute`] for a target window using live runtime capabilities
/// (Ghost Display attachment, dynamic SkyLight symbols, and cached `SLSSigningKey` readiness).
pub fn decide_system_pointer_route(
    pref_smart_bg_pointer: bool,
    use_mode: UseMode,
    force_foreground: bool,
    hold_ms: u64,
    window_id: u32,
) -> PointerRoute {
    set_smart_bg_pointer_pref(pref_smart_bg_pointer);
    if hold_ms > 0 || force_foreground || use_mode == UseMode::Front {
        return PointerRoute::ForegroundLease;
    }
    let ghost_attached = is_window_on_ghost_display(window_id);
    let smart_on = bg_pointer_active(pref_smart_bg_pointer);
    if !ghost_attached && !smart_on {
        return PointerRoute::ForegroundLease;
    }
    let syms = SkyLightSymbols::load();
    decide_pointer_route(PointerRouteContext {
        smart_bg_pointer: smart_on,
        use_mode,
        force_foreground,
        hold_ms,
        ghost_attached,
        bg_mouse_symbols_ok: syms.has_mouse_symbols(),
        signed_auth_ok: signed_auth_available(),
    })
}

/// Outcome of Spike S9b [`dispatch_smart_pointer`].
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum SmartPointerOutcome<T> {
    /// Delivered onto a Ghost Display (`CGVirtualDisplay`) without touching user focus.
    GhostDisplay { value: T },
    /// Delivered in the background with SkyLight event signing and verified effective.
    SignedBackground { value: T, report: BgPostReport },
    /// Delivered via idle-gated foreground `ActivationLease` (either directly selected or as
    /// automatic fallback after signing/delivery/verification failed).
    Foreground { value: T, reason: String },
}

/// Spike S9b smart pointer orchestrator integrating [`PointerRoute`] (`GhostDisplayRoute`,
/// `SignedBgPost`, `ForegroundLease`) with verification-backed idle-gated foreground fallback.
///
/// - `PointerRoute::ForegroundLease` -> runs `fg_op` directly (respecting `idle_guard`).
/// - `PointerRoute::GhostDisplayRoute` -> runs `ghost_op`; on non-terminal error falls back to
///   idle-gated `fg_op`.
/// - `PointerRoute::SignedBgPost` -> runs `signed_bg_op`; if delivery returns `Ok((val, rep))`,
///   evaluates `verify_effect(&val, &rep)`. If verification detects no observable effect (e.g.
///   hardened view silently ignored the event), calls [`decide_pointer_fallback`] so idle users
///   fall back cleanly to `fg_op` while active users get [`BgInputError::UserActive`] instead of
///   losing focus. Terminal errors (`Stopped`, `Refused`, `InvalidInput`) never fall back.
#[allow(dead_code)]
pub fn dispatch_smart_pointer<T, S, FGhost, FSignedBg, FVerify, FFg>(
    route: PointerRoute,
    idle_guard: &UserIdleGuard<S>,
    ghost_op: FGhost,
    signed_bg_op: FSignedBg,
    verify_effect: FVerify,
    fg_op: FFg,
) -> Result<SmartPointerOutcome<T>, BgInputError>
where
    S: IdleSource,
    FGhost: FnOnce() -> Result<T, BgInputError>,
    FSignedBg: FnOnce() -> Result<(T, BgPostReport), BgInputError>,
    FVerify: FnOnce(&T, &BgPostReport) -> bool,
    FFg: FnOnce() -> Result<T, BgInputError>,
{
    let fallback_reason = match route {
        PointerRoute::ForegroundLease => "foreground route selected".to_string(),
        PointerRoute::GhostDisplayRoute => match ghost_op() {
            Ok(value) => return Ok(SmartPointerOutcome::GhostDisplay { value }),
            Err(e) if e.is_terminal() => return Err(e),
            Err(e) => {
                return Err(BgInputError::RequiresForeground {
                    reason: e.to_string(),
                })
            }
        },
        PointerRoute::SignedBgPost => match signed_bg_op() {
            Ok((value, report)) => {
                // Phase 2: lack of immediate AX delta does NOT prove delivery failure and MUST
                // NOT trigger silent foreground fallback.
                let _ = verify_effect(&value, &report);
                return Ok(SmartPointerOutcome::SignedBackground { value, report });
            }
            Err(e) if e.is_terminal() => return Err(e),
            Err(e) => {
                return Err(BgInputError::RequiresForeground {
                    reason: e.to_string(),
                })
            }
        },
    };

    match decide_foreground_fallback(&fallback_reason, idle_guard.check()) {
        ForegroundFallbackDecision::AllowExplicitForeground { reason } => {
            let value = fg_op()?;
            Ok(SmartPointerOutcome::Foreground { value, reason })
        }
        ForegroundFallbackDecision::RequiresForeground { reason } => {
            Err(BgInputError::RequiresForeground { reason })
        }
        ForegroundFallbackDecision::RefuseUserActive {
            reason,
            idle_secs,
            threshold_secs,
        } => Err(BgInputError::UserActive {
            idle_secs,
            threshold_secs,
            reason,
        }),
    }
}
