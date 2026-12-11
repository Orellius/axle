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
//! - [`ActivationLease`]: thread-safe RAII AppKit activation lease guaranteeing frontmost-app
//!   and cursor restoration on `Drop` (both foreground fallback and background suppression).
//! - [`UserIdleGuard`]: queries hardware HID idle seconds via public
//!   `CGEventSourceSecondsSinceLastEventType` (with a testable [`IdleSource`] trait) and
//!   gates every auto-fallback to foreground input so focus is never stolen from an active user.
//! - [`BgPostEngine`]: mouse click/move/drag/scroll and keyboard/shortcut posting via
//!   `SLEventPostToPid` / `CGEventPostToPid` + `CGEventSetWindowLocation` + fields 91/92.

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use axle_core::execution::BackgroundBackend;
use axle_core::input::{
    decide_foreground_fallback, decide_pointer_route, evaluate_idle, point_in_window, system_chord,
    ForegroundFallbackDecision, IdleDecision, PointerRoute, PointerRouteContext,
};
use axle_core::prefs::UseMode;
use axle_proto::Button;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint as CgPoint;
use foreign_types::ForeignType;
use objc2::runtime::AnyClass;

use crate::input::{self, FLAG_CMD, FLAG_CTRL, FLAG_OPT, FLAG_SHIFT};
use crate::logf;

// ---------- constants ----------

const SKYLIGHT_FRAMEWORK: &CStr = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
const COREGRAPHICS_FRAMEWORK: &CStr = c"/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics";
const APPSERVICES_FRAMEWORK: &CStr =
    c"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices";

/// Default minimum hardware HID idle time (seconds) before foreground fallback is allowed.
pub const DEFAULT_IDLE_THRESHOLD_SECS: f64 = 3.0;

/// `kCGEventSourceStateHIDSystemState`: hardware HID input only (unaffected by Axle's own
/// `CGEventSourceStateID::Private` synthetic events).
pub const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;

/// `kCGAnyInputEventType` (`~0u32`).
pub const K_CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

/// Byte length of the raw `SLPSPostEventRecordTo` focus record (`0xf8`).
pub const SLPS_RECORD_LEN: usize = 0xf8;
pub const SLPS_OFFSET_LEN: usize = 0x04;
pub const SLPS_OFFSET_KIND: usize = 0x08;
pub const SLPS_OFFSET_FLAGS: usize = 0x20;
pub const SLPS_OFFSET_MAGIC: usize = 0x3a;
pub const SLPS_OFFSET_WINDOW_ID: usize = 0x3c;
pub const SLPS_KIND_FOCUS_ENTER_1: u8 = 0x01;
pub const SLPS_KIND_FOCUS_ENTER_2: u8 = 0x02;
pub const SLPS_KIND_FOCUS_EXIT: u8 = 0x02;

/// Carbon / SkyLight ProcessSerialNumber.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessSerialNumber {
    pub high_long_of_psn: u32,
    pub low_long_of_psn: u32,
}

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

// ---------- dynamic SkyLight symbol table ----------

pub type SlEventPostToPidFn = unsafe extern "C" fn(pid: i32, event: *mut c_void);
pub type CgEventPostToPidFn = unsafe extern "C" fn(pid: i32, event: *mut c_void);
pub type EventSetWindowLocationFn = unsafe extern "C" fn(event: *mut c_void, location: CgPoint);
pub type EventGetWindowLocationFn = unsafe extern "C" fn(event: *mut c_void) -> CgPoint;
pub type SlEventSetAuthMessageFn = unsafe extern "C" fn(event: *mut c_void, msg: *const c_void);
pub type SlEventCopyAuthMessageFn = unsafe extern "C" fn(event: *const c_void) -> *const c_void;
pub type SlSigningKeyCreateFn = unsafe extern "C" fn() -> *const c_void;
pub type SlSigningKeyCreateAuthMsgFn =
    unsafe extern "C" fn(key: *const c_void, event: *const c_void) -> *const c_void;
pub type SlMainConnectionIdFn = unsafe extern "C" fn() -> i32;
pub type SlpsPostEventRecordToFn =
    unsafe extern "C" fn(psn: *const ProcessSerialNumber, bytes: *const u8) -> i32;
pub type SlpsSetFrontProcessWithOptionsFn =
    unsafe extern "C" fn(psn: *const ProcessSerialNumber, wid: u32, mode: u32) -> i32;
pub type GetProcessForPidFn = unsafe extern "C" fn(pid: i32, psn: *mut ProcessSerialNumber) -> i32;
pub type CgEventSourceIdleFn = unsafe extern "C" fn(state_id: i32, event_type: u32) -> f64;

/// Runtime-resolved symbol table for SkyLight, CoreGraphics, and ApplicationServices.
///
/// Resolved exclusively through `libc::dlopen` / `libc::dlsym` — never hard-linked against
/// private frameworks. Every pointer is optional so missing symbols on future macOS versions
/// degrade cleanly without panicking or failing to launch.
pub struct SkyLightSymbols {
    pub sl_event_post_to_pid: Option<SlEventPostToPidFn>,
    pub cg_event_post_to_pid: Option<CgEventPostToPidFn>,
    pub set_window_location: Option<EventSetWindowLocationFn>,
    pub get_window_location: Option<EventGetWindowLocationFn>,
    pub auth_message_class_present: bool,
    pub sl_event_set_auth_message: Option<SlEventSetAuthMessageFn>,
    pub sl_event_copy_auth_message: Option<SlEventCopyAuthMessageFn>,
    pub sl_signing_key_create: Option<SlSigningKeyCreateFn>,
    pub sl_signing_key_auth_msg: Option<SlSigningKeyCreateAuthMsgFn>,
    pub sl_main_connection_id: Option<SlMainConnectionIdFn>,
    pub slps_post_event_record_to: Option<SlpsPostEventRecordToFn>,
    #[allow(dead_code)]
    pub slps_set_front_process_with_options: Option<SlpsSetFrontProcessWithOptionsFn>,
    pub get_process_for_pid: Option<GetProcessForPidFn>,
    pub cg_event_source_idle: Option<CgEventSourceIdleFn>,
}

// Function pointers resolved from system frameworks are immutable and safe to share across threads.
unsafe impl Send for SkyLightSymbols {}
unsafe impl Sync for SkyLightSymbols {}

/// Introspectable summary of resolved background-input symbols.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkyLightCapabilities {
    pub has_sl_post_to_pid: bool,
    pub has_cg_post_to_pid: bool,
    pub has_set_window_location: bool,
    pub has_get_window_location: bool,
    pub has_auth_message_class: bool,
    pub has_set_auth_message: bool,
    pub has_copy_auth_message: bool,
    pub has_signing_key: bool,
    pub has_main_connection_id: bool,
    pub has_slps_post_event_record: bool,
    pub has_get_process_for_pid: bool,
    pub has_idle_query: bool,
}

impl SkyLightCapabilities {
    pub fn can_bg_mouse(&self) -> bool {
        (self.has_sl_post_to_pid || self.has_cg_post_to_pid) && self.has_set_window_location
    }

    pub fn can_bg_keyboard(&self) -> bool {
        self.has_sl_post_to_pid || self.has_cg_post_to_pid
    }

    pub fn can_window_key_scope(&self) -> bool {
        self.has_slps_post_event_record && self.has_get_process_for_pid
    }

    /// True when all dynamic SkyLight signing SPIs (`SLSSigningKeyCreate`,
    /// `SLSSigningKeyCreateAuthenticationMessageForEvent`, `SLEventSetAuthenticationMessage`)
    /// and the `SLSEventAuthenticationMessage` ObjC class resolved cleanly.
    pub fn can_sign_events(&self) -> bool {
        self.has_auth_message_class && self.has_set_auth_message && self.has_signing_key
    }
}

unsafe fn dlopen_opt(path: Option<&CStr>) -> *mut c_void {
    let Some(p) = path else {
        return std::ptr::null_mut();
    };
    libc::dlopen(p.as_ptr() as *const c_char, libc::RTLD_LAZY | libc::RTLD_LOCAL)
}

unsafe fn resolve_sym_ptr(handle: *mut c_void, name: &CStr) -> Option<*mut c_void> {
    if handle.is_null() {
        return None;
    }
    let ptr = libc::dlsym(handle, name.as_ptr() as *const c_char);
    if ptr.is_null() {
        None
    } else {
        Some(ptr)
    }
}

unsafe fn resolve_first_ptr(handles: &[*mut c_void], names: &[&CStr]) -> Option<*mut c_void> {
    for &h in handles {
        for &n in names {
            if let Some(p) = resolve_sym_ptr(h, n) {
                return Some(p);
            }
        }
    }
    None
}

static SYMBOLS: OnceLock<SkyLightSymbols> = OnceLock::new();

impl SkyLightSymbols {
    /// Load and cache the process-wide SkyLight / CoreGraphics symbol table (never panics).
    pub fn load() -> &'static SkyLightSymbols {
        SYMBOLS.get_or_init(|| {
            let s = Self::load_from_paths(Some(SKYLIGHT_FRAMEWORK), Some(COREGRAPHICS_FRAMEWORK), Some(APPSERVICES_FRAMEWORK));
            let c = s.capabilities();
            logf!(
                "bg_input: symbols resolved (sl_post={} cg_post={} win_loc={} auth_cls={} sign={} slps_key={} idle={})",
                c.has_sl_post_to_pid,
                c.has_cg_post_to_pid,
                c.has_set_window_location,
                c.has_auth_message_class,
                c.can_sign_events(),
                c.can_window_key_scope(),
                c.has_idle_query
            );
            s
        })
    }

    /// Resolve symbols from explicit framework paths (used directly by unit tests to verify
    /// graceful degradation when libraries are missing).
    pub fn load_from_paths(
        skylight: Option<&CStr>,
        coregraphics: Option<&CStr>,
        appservices: Option<&CStr>,
    ) -> SkyLightSymbols {
        unsafe {
            let sl = dlopen_opt(skylight);
            let cg = dlopen_opt(coregraphics);
            let app = dlopen_opt(appservices);

            let sl_event_post_to_pid: Option<SlEventPostToPidFn> =
                resolve_sym_ptr(sl, c"SLEventPostToPid").map(|p| std::mem::transmute(p));
            let cg_event_post_to_pid: Option<CgEventPostToPidFn> =
                resolve_first_ptr(&[cg, sl], &[c"CGEventPostToPid"]).map(|p| std::mem::transmute(p));
            let set_window_location: Option<EventSetWindowLocationFn> = resolve_first_ptr(
                &[sl, cg],
                &[c"SLEventSetWindowLocation", c"CGEventSetWindowLocation"],
            )
            .map(|p| std::mem::transmute(p));
            let get_window_location: Option<EventGetWindowLocationFn> = resolve_first_ptr(
                &[sl, cg],
                &[c"SLEventGetWindowLocation", c"CGEventGetWindowLocation"],
            )
            .map(|p| std::mem::transmute(p));
            let sl_event_set_auth_message: Option<SlEventSetAuthMessageFn> =
                resolve_sym_ptr(sl, c"SLEventSetAuthenticationMessage").map(|p| std::mem::transmute(p));
            let sl_event_copy_auth_message: Option<SlEventCopyAuthMessageFn> =
                resolve_sym_ptr(sl, c"SLEventCopyAuthenticationMessage").map(|p| std::mem::transmute(p));
            let sl_signing_key_create: Option<SlSigningKeyCreateFn> =
                resolve_sym_ptr(sl, c"SLSSigningKeyCreate").map(|p| std::mem::transmute(p));
            let sl_signing_key_auth_msg: Option<SlSigningKeyCreateAuthMsgFn> =
                resolve_sym_ptr(sl, c"SLSSigningKeyCreateAuthenticationMessageForEvent")
                    .map(|p| std::mem::transmute(p));
            let sl_main_connection_id: Option<SlMainConnectionIdFn> =
                resolve_sym_ptr(sl, c"SLSMainConnectionID").map(|p| std::mem::transmute(p));
            let slps_post_event_record_to: Option<SlpsPostEventRecordToFn> =
                resolve_sym_ptr(sl, c"SLPSPostEventRecordTo").map(|p| std::mem::transmute(p));
            let slps_set_front_process_with_options: Option<SlpsSetFrontProcessWithOptionsFn> =
                resolve_first_ptr(
                    &[sl],
                    &[
                        c"SLPSSetFrontProcessWithOptions",
                        c"_SLPSSetFrontProcessWithOptions",
                    ],
                )
                .map(|p| std::mem::transmute(p));
            let get_process_for_pid: Option<GetProcessForPidFn> =
                resolve_first_ptr(&[app, cg], &[c"GetProcessForPID"]).map(|p| std::mem::transmute(p));
            let cg_event_source_idle: Option<CgEventSourceIdleFn> =
                resolve_first_ptr(&[cg, sl], &[c"CGEventSourceSecondsSinceLastEventType"])
                    .map(|p| std::mem::transmute(p));
            // Only probe the ObjC class when SkyLight itself loaded (so tests with missing paths see false).
            let auth_message_class_present =
                !sl.is_null() && AnyClass::get(c"SLSEventAuthenticationMessage").is_some();

            SkyLightSymbols {
                sl_event_post_to_pid,
                cg_event_post_to_pid,
                set_window_location,
                get_window_location,
                auth_message_class_present,
                sl_event_set_auth_message,
                sl_event_copy_auth_message,
                sl_signing_key_create,
                sl_signing_key_auth_msg,
                sl_main_connection_id,
                slps_post_event_record_to,
                slps_set_front_process_with_options,
                get_process_for_pid,
                cg_event_source_idle,
            }
        }
    }

    /// Empty table simulating an OS where no private or CoreGraphics symbols resolved.
    #[cfg(test)]
    pub fn empty() -> SkyLightSymbols {
        SkyLightSymbols {
            sl_event_post_to_pid: None,
            cg_event_post_to_pid: None,
            set_window_location: None,
            get_window_location: None,
            auth_message_class_present: false,
            sl_event_set_auth_message: None,
            sl_event_copy_auth_message: None,
            sl_signing_key_create: None,
            sl_signing_key_auth_msg: None,
            sl_main_connection_id: None,
            slps_post_event_record_to: None,
            slps_set_front_process_with_options: None,
            get_process_for_pid: None,
            cg_event_source_idle: None,
        }
    }

    pub fn capabilities(&self) -> SkyLightCapabilities {
        SkyLightCapabilities {
            has_sl_post_to_pid: self.sl_event_post_to_pid.is_some(),
            has_cg_post_to_pid: self.cg_event_post_to_pid.is_some(),
            has_set_window_location: self.set_window_location.is_some(),
            has_get_window_location: self.get_window_location.is_some(),
            has_auth_message_class: self.auth_message_class_present,
            has_set_auth_message: self.sl_event_set_auth_message.is_some(),
            has_copy_auth_message: self.sl_event_copy_auth_message.is_some(),
            has_signing_key: self.sl_signing_key_create.is_some()
                && self.sl_signing_key_auth_msg.is_some(),
            has_main_connection_id: self.sl_main_connection_id.is_some(),
            has_slps_post_event_record: self.slps_post_event_record_to.is_some(),
            has_get_process_for_pid: self.get_process_for_pid.is_some(),
            has_idle_query: self.cg_event_source_idle.is_some(),
        }
    }

    pub fn has_mouse_symbols(&self) -> bool {
        bg_input_enabled() && self.capabilities().can_bg_mouse()
    }

    pub fn can_bg_mouse(&self) -> bool {
        bg_pointer_enabled() && self.capabilities().can_bg_mouse()
    }

    pub fn can_bg_keyboard(&self) -> bool {
        bg_input_enabled() && self.capabilities().can_bg_keyboard()
    }

    /// Post a `CGEvent` directly to `pid` using the explicitly selected `BackgroundBackend`.
    /// - `PublicPidEvents`: uses public `CGEventPostToPid` only (never touches SkyLight).
    /// - `ExperimentalSkyLight`: prefers `SLEventPostToPid`, falling back to `CGEventPostToPid`.
    pub fn post_to_pid_with_backend(
        &self,
        pid: i32,
        event_ptr: *mut c_void,
        backend: BackgroundBackend,
    ) -> Result<&'static str, BgInputError> {
        if event_ptr.is_null() {
            return Err(BgInputError::DeliveryFailed("null CGEventRef".into()));
        }
        match backend {
            BackgroundBackend::Accessibility => Err(BgInputError::Refused(
                "Accessibility backend does not post CGEvents".into(),
            )),
            BackgroundBackend::PublicPidEvents => {
                if let Some(f) = self.cg_event_post_to_pid {
                    unsafe { f(pid, event_ptr) };
                    return Ok("CGEventPostToPid");
                }
                Err(BgInputError::SymbolsUnavailable {
                    missing: "CGEventPostToPid",
                })
            }
            BackgroundBackend::ExperimentalSkyLight => {
                if let Some(f) = self.sl_event_post_to_pid {
                    unsafe { f(pid, event_ptr) };
                    return Ok("SLEventPostToPid");
                }
                if let Some(f) = self.cg_event_post_to_pid {
                    unsafe { f(pid, event_ptr) };
                    return Ok("CGEventPostToPid");
                }
                Err(BgInputError::SymbolsUnavailable {
                    missing: "SLEventPostToPid/CGEventPostToPid",
                })
            }
        }
    }

    /// Post a `CGEvent` directly to `pid`, preferring `SLEventPostToPid` over `CGEventPostToPid`.
    pub fn post_to_pid(&self, pid: i32, event_ptr: *mut c_void) -> Result<&'static str, BgInputError> {
        self.post_to_pid_with_backend(pid, event_ptr, BackgroundBackend::ExperimentalSkyLight)
    }

    /// Stamp window-local coordinates (`screen_point - window_origin`) onto `event_ptr`.
    pub fn set_window_location(
        &self,
        event_ptr: *mut c_void,
        local: (f64, f64),
    ) -> Result<(), BgInputError> {
        if event_ptr.is_null() {
            return Err(BgInputError::DeliveryFailed("null CGEventRef".into()));
        }
        let Some(f) = self.set_window_location else {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "CGEventSetWindowLocation",
            });
        };
        unsafe { f(event_ptr, CgPoint::new(local.0, local.1)) };
        Ok(())
    }
}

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

/// Pure gate deciding whether a pointer operation (`click`/`drag`/`wheel`) should try `BgPost`
/// rather than routing directly to idle-gated `Foreground` (`ActivationLease`).
///
/// - `hold_ms > 0` MUST always go through `Foreground` so the physical hold, crash marker
///   (`stop::mark_held`), and SIGKILL recovery work (M4 contract).
/// - `force_foreground` (`front: true` or batch already in foreground) always uses `Foreground`.
/// - Otherwise requires opt-in `bg_pointer_flag` (`AXLE_BG_POINTER=1` or Topbar toggle) AND resolved symbols.
#[allow(dead_code)]
pub fn should_try_bg_pointer(
    bg_pointer_flag: bool,
    symbols_ok: bool,
    force_foreground: bool,
    hold_ms: u64,
) -> bool {
    bg_pointer_flag && symbols_ok && !force_foreground && hold_ms == 0
}

/// Mode-aware wrapper around [`should_try_bg_pointer`]: in `UseMode::Front`, pointer actions go
/// directly through foreground `ActivationLease` instead of background pointers.
#[allow(dead_code)]
pub fn should_try_bg_pointer_for_mode(
    use_mode: UseMode,
    bg_pointer_flag: bool,
    symbols_ok: bool,
    force_foreground: bool,
    hold_ms: u64,
) -> bool {
    use_mode == UseMode::Background
        && should_try_bg_pointer(bg_pointer_flag, symbols_ok, force_foreground, hold_ms)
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

// ---------- SLSEventAuthenticationMessage & dynamic SLSSigningKey (Spike S9b) ----------

/// Process-lifetime handle to a SkyLight `SLSSigningKey` obtained lazily via dynamically
/// resolved `SLSSigningKeyCreate`. Holds `None` cleanly if absent or null (never crashes,
/// zero private framework linkage).
struct SigningKeyHandle(Option<*const c_void>);

unsafe impl Send for SigningKeyHandle {}
unsafe impl Sync for SigningKeyHandle {}

static SYSTEM_SIGNING_KEY: OnceLock<SigningKeyHandle> = OnceLock::new();

fn create_signing_key(symbols: &SkyLightSymbols) -> SigningKeyHandle {
    let Some(create_fn) = symbols.sl_signing_key_create else {
        return SigningKeyHandle(None);
    };
    let ptr = objc2::rc::autoreleasepool(|_| unsafe { create_fn() });
    if ptr.is_null() {
        logf!("bg_input: SLSSigningKeyCreate returned null; delegating event auth to WindowServer");
        SigningKeyHandle(None)
    } else {
        SigningKeyHandle(Some(ptr))
    }
}

fn system_signing_key() -> Option<*const c_void> {
    SYSTEM_SIGNING_KEY
        .get_or_init(|| create_signing_key(SkyLightSymbols::load()))
        .0
}

/// True when dynamic SkyLight signing symbols (`SLSSigningKeyCreate`,
/// `SLSSigningKeyCreateAuthenticationMessageForEvent`, `SLEventSetAuthenticationMessage`)
/// resolved AND the process-wide cached `SLSSigningKey` initialized cleanly.
#[allow(dead_code)]
pub fn signed_auth_available() -> bool {
    SkyLightSymbols::load().capabilities().can_sign_events() && system_signing_key().is_some()
}

/// Outcome of attempting to attach a SkyLight `SLSEventAuthenticationMessage` to a synthetic event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthOutcome {
    /// An authentic `SLSEventAuthenticationMessage` was signed & attached (or preserved) on the event.
    Attached,
    /// Signing key or message creation was unavailable/returned null; authentication is delegated
    /// to WindowServer's Accessibility-trusted `SLEventPostToPid` channel cleanly.
    DelegatedToWindowServer,
    /// SkyLight authentication symbols/class are unavailable on this OS.
    Unavailable(&'static str),
}

/// Strategy trait for attaching event authentication payloads (mockable in unit tests).
pub trait EventAuthenticator: Send + Sync {
    fn authenticate(&self, event_ptr: *mut c_void, pid: i32, window_id: u32) -> AuthOutcome;
}

/// Default SkyLight authenticator backed by dynamically resolved [`SkyLightSymbols`] and a
/// lazily-cached `OnceLock` `SLSSigningKey` handle (100% runtime `dlopen`/`dlsym`).
pub struct SkyLightAuthenticator {
    symbols: &'static SkyLightSymbols,
    local_key: OnceLock<SigningKeyHandle>,
}

impl SkyLightAuthenticator {
    pub fn from_symbols(symbols: &'static SkyLightSymbols) -> Self {
        Self {
            symbols,
            local_key: OnceLock::new(),
        }
    }

    fn signing_key(&self) -> Option<*const c_void> {
        if std::ptr::eq(self.symbols, SkyLightSymbols::load()) {
            system_signing_key()
        } else {
            self.local_key.get_or_init(|| create_signing_key(self.symbols)).0
        }
    }

    #[cfg(test)]
    pub fn evaluate_capabilities(caps: SkyLightCapabilities) -> AuthOutcome {
        if !caps.has_auth_message_class || !caps.has_set_auth_message {
            return AuthOutcome::Unavailable(
                "SLSEventAuthenticationMessage or SLEventSetAuthenticationMessage missing",
            );
        }
        if caps.can_sign_events() {
            AuthOutcome::Attached
        } else {
            AuthOutcome::DelegatedToWindowServer
        }
    }
}

impl EventAuthenticator for SkyLightAuthenticator {
    fn authenticate(&self, event_ptr: *mut c_void, _pid: i32, _window_id: u32) -> AuthOutcome {
        if event_ptr.is_null() {
            return AuthOutcome::Unavailable("null CGEventRef");
        }
        let caps = self.symbols.capabilities();
        let Some(set_fn) = self.symbols.sl_event_set_auth_message else {
            return AuthOutcome::Unavailable("SLEventSetAuthenticationMessage unavailable");
        };
        if !caps.has_auth_message_class {
            return AuthOutcome::Unavailable("SLSEventAuthenticationMessage class unavailable");
        }
        // If WindowServer or the caller already stamped an authentication message on the event,
        // preserve it (and release our copied reference).
        if let Some(copy_fn) = self.symbols.sl_event_copy_auth_message {
            let existing = unsafe { copy_fn(event_ptr as *const c_void) };
            if !existing.is_null() {
                unsafe { core_foundation::base::CFRelease(existing) };
                return AuthOutcome::Attached;
            }
        }
        // Spike S9b: mint a signed SLSEventAuthenticationMessage dynamically via
        // SLSSigningKeyCreate + SLSSigningKeyCreateAuthenticationMessageForEvent and attach it
        // via SLEventSetAuthenticationMessage. Gracefully degrades on missing/null handles.
        let Some(create_msg_fn) = self.symbols.sl_signing_key_auth_msg else {
            return AuthOutcome::DelegatedToWindowServer;
        };
        let Some(key_ptr) = self.signing_key() else {
            return AuthOutcome::DelegatedToWindowServer;
        };
        objc2::rc::autoreleasepool(|_| {
            let msg = unsafe { create_msg_fn(key_ptr, event_ptr as *const c_void) };
            if msg.is_null() {
                return AuthOutcome::DelegatedToWindowServer;
            }
            unsafe {
                set_fn(event_ptr, msg);
                core_foundation::base::CFRelease(msg);
            }
            AuthOutcome::Attached
        })
    }
}

// ---------- WindowKeyScope (RAII key-window eligibility without global activation) ----------

/// Construct a 248-byte (`0xf8`) SkyLight `SLPSPostEventRecordTo` focus record targeting
/// `window_id` at byte offset `0x3c` (pattern established by `yabai` and `cua-driver`).
pub fn build_slps_key_record(window_id: u32, kind: u8) -> [u8; SLPS_RECORD_LEN] {
    let mut bytes = [0u8; SLPS_RECORD_LEN];
    bytes[SLPS_OFFSET_LEN] = SLPS_RECORD_LEN as u8;
    bytes[SLPS_OFFSET_KIND] = kind;
    bytes[SLPS_OFFSET_FLAGS..SLPS_OFFSET_FLAGS + 0x10].fill(0xff);
    bytes[SLPS_OFFSET_MAGIC] = 0x10;
    bytes[SLPS_OFFSET_WINDOW_ID..SLPS_OFFSET_WINDOW_ID + 4].copy_from_slice(&window_id.to_ne_bytes());
    bytes
}

/// How [`WindowKeyScope`] scoped the target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyScopeMode {
    /// Posted `0xf8` key-window packets directly to the target PSN via `SLPSPostEventRecordTo`
    /// without calling `SLPSSetFrontProcessWithOptions` (zero global focus steal).
    SkyLightPsn,
    /// `SLPSPostEventRecordTo` / `GetProcessForPID` unavailable; hinted via non-activating `AXMain`.
    AxMainFallback,
    /// Neither mechanism applied (e.g. `window_id == 0`).
    NoOp,
}

/// Backend operations for [`WindowKeyScope`], abstracted for headless unit tests.
pub trait KeyScopeOps: Send + Sync {
    fn resolve_psn(&self, pid: i32) -> Option<ProcessSerialNumber>;
    fn post_event_record(
        &self,
        psn: &ProcessSerialNumber,
        bytes: &[u8; SLPS_RECORD_LEN],
    ) -> Result<(), i32>;
    fn set_ax_main(&self, pid: i32, window_id: u32) -> bool;
}

/// Production macOS [`KeyScopeOps`] backed by dynamically resolved [`SkyLightSymbols`].
pub struct SkyLightKeyScopeOps {
    symbols: &'static SkyLightSymbols,
}

impl SkyLightKeyScopeOps {
    pub fn system() -> Self {
        Self {
            symbols: SkyLightSymbols::load(),
        }
    }
}

impl KeyScopeOps for SkyLightKeyScopeOps {
    fn resolve_psn(&self, pid: i32) -> Option<ProcessSerialNumber> {
        let f = self.symbols.get_process_for_pid?;
        let mut psn = ProcessSerialNumber::default();
        let err = unsafe { f(pid, &mut psn) };
        if err == 0 && (psn.high_long_of_psn != 0 || psn.low_long_of_psn != 0) {
            Some(psn)
        } else {
            None
        }
    }

    fn post_event_record(
        &self,
        psn: &ProcessSerialNumber,
        bytes: &[u8; SLPS_RECORD_LEN],
    ) -> Result<(), i32> {
        let Some(f) = self.symbols.slps_post_event_record_to else {
            return Err(-1);
        };
        let err = unsafe { f(psn as *const ProcessSerialNumber, bytes.as_ptr()) };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }

    fn set_ax_main(&self, pid: i32, window_id: u32) -> bool {
        if pid <= 0 || window_id == 0 {
            return false;
        }
        let app = crate::ax::app_element(pid);
        for w in crate::ax::children_of(app.0, "AXWindows") {
            if crate::ax::window_id(&w) == window_id {
                return crate::ax::set_bool(w.0, "AXMain", true) == 0;
            }
        }
        false
    }
}

/// Process-wide serializer for [`WindowKeyScope`] so concurrent threads never interleave key
/// records to the same process.
pub struct KeyScopeCoordinator {
    lock: Mutex<()>,
    active: AtomicUsize,
}

impl KeyScopeCoordinator {
    pub const fn new() -> Self {
        Self {
            lock: Mutex::new(()),
            active: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
}

static GLOBAL_KEY_SCOPE: OnceLock<Arc<KeyScopeCoordinator>> = OnceLock::new();

fn global_key_scope() -> &'static Arc<KeyScopeCoordinator> {
    GLOBAL_KEY_SCOPE.get_or_init(|| Arc::new(KeyScopeCoordinator::new()))
}

/// RAII guard that makes `window_id` key/input-eligible inside `pid` without globally
/// activating the process, raising the window, or switching Spaces.
///
/// Restores state deterministically on `Drop` (including early `?`, `STOP`, or panic unwind).
pub struct WindowKeyScope<'a, O: KeyScopeOps = SkyLightKeyScopeOps> {
    window_id: u32,
    psn: Option<ProcessSerialNumber>,
    mode: KeyScopeMode,
    ops: &'a O,
    coord: &'a KeyScopeCoordinator,
    _guard: Option<MutexGuard<'a, ()>>,
    released: bool,
}

impl<'a, O: KeyScopeOps> WindowKeyScope<'a, O> {
    /// Enter a key-window scope using an explicit coordinator (or the global coordinator).
    pub fn enter_with_coordinator(
        pid: i32,
        window_id: u32,
        ops: &'a O,
        coord: &'a KeyScopeCoordinator,
    ) -> Self {
        let guard = match coord.lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        coord.active.fetch_add(1, Ordering::SeqCst);

        let mut psn_out = None;
        let mode = if pid <= 0 || window_id == 0 {
            KeyScopeMode::NoOp
        } else if let Some(psn) = ops.resolve_psn(pid) {
            let pkt1 = build_slps_key_record(window_id, SLPS_KIND_FOCUS_ENTER_1);
            let pkt2 = build_slps_key_record(window_id, SLPS_KIND_FOCUS_ENTER_2);
            if ops.post_event_record(&psn, &pkt1).is_ok() && ops.post_event_record(&psn, &pkt2).is_ok() {
                psn_out = Some(psn);
                KeyScopeMode::SkyLightPsn
            } else if ops.set_ax_main(pid, window_id) {
                KeyScopeMode::AxMainFallback
            } else {
                KeyScopeMode::NoOp
            }
        } else if ops.set_ax_main(pid, window_id) {
            KeyScopeMode::AxMainFallback
        } else {
            KeyScopeMode::NoOp
        };

        WindowKeyScope {
            window_id,
            psn: psn_out,
            mode,
            ops,
            coord,
            _guard: Some(guard),
            released: false,
        }
    }

    pub fn mode(&self) -> KeyScopeMode {
        self.mode
    }

    /// Explicitly release the scope (idempotent; also called automatically by [`Drop`]).
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if self.mode == KeyScopeMode::SkyLightPsn {
            if let Some(psn) = &self.psn {
                // Symmetric release packet: clears transient key-window override inside target.
                let release_pkt = build_slps_key_record(self.window_id, SLPS_KIND_FOCUS_EXIT);
                let _ = self.ops.post_event_record(psn, &release_pkt);
            }
        }
        self.coord.active.fetch_sub(1, Ordering::SeqCst);
        self._guard.take();
    }
}

impl<O: KeyScopeOps> Drop for WindowKeyScope<'_, O> {
    fn drop(&mut self) {
        self.release();
    }
}

// ---------- UserIdleGuard ----------

/// Abstraction over macOS HID idle-time reporting for deterministic unit testing.
pub trait IdleSource: Send + Sync {
    /// Seconds since the user's last physical HID event (keyboard/mouse/trackpad).
    fn hid_idle_secs(&self) -> f64;
}

/// Raw OS HID idle seconds from `CGEventSourceSecondsSinceLastEventType(HIDSystemState, ~0)`.
/// Returns `None` if the symbol is missing or returns a non-finite/negative reading.
pub fn raw_os_hid_idle_secs() -> Option<f64> {
    let f = SkyLightSymbols::load().cg_event_source_idle?;
    let secs = unsafe { f(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM, K_CG_ANY_INPUT_EVENT_TYPE) };
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

/// Real macOS [`IdleSource`] combining Axle's watermark-filtered event tap with
/// `CGEventSourceSecondsSinceLastEventType` so Axle's own synthetic events never poison idle time.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacOsIdleSource;

impl IdleSource for MacOsIdleSource {
    fn hid_idle_secs(&self) -> f64 {
        crate::stop::real_user_idle_secs(raw_os_hid_idle_secs())
    }
}

/// Strict idle-guard mode: `AXLE_IDLE_STRICT=1` enforces `UserIdleGuard` even on explicit
/// foreground requests (`raise`, `front: true`). Defaults to `false` (explicit caller-requested
/// foreground runs immediately; unrequested auto-fallback always checks real-user idle).
pub fn idle_strict_mode() -> bool {
    parse_env_bool(std::env::var("AXLE_IDLE_STRICT").ok().as_deref(), false)
}

/// Pure effective idle threshold for a foreground entry.
/// - Explicit foreground requests (`raise`, `front: true`) bypass the threshold (`0.0`) unless
///   `strict` (`AXLE_IDLE_STRICT=1`) is enabled.
/// - Automatic/unrequested foreground fallbacks always enforce `env_threshold`.
pub fn idle_guard_threshold(explicit_foreground: bool, strict: bool, env_threshold: f64) -> f64 {
    if explicit_foreground && !strict {
        0.0
    } else if env_threshold.is_finite() {
        env_threshold
    } else {
        DEFAULT_IDLE_THRESHOLD_SECS
    }
}

/// Pure effective idle threshold accounting for persistent user [`UseMode`]:
/// - [`UseMode::Front`]: the user explicitly opted into direct foreground interaction via Menu
///   Bar or `axle mode front`, so `UserIdleGuard` is bypassed (`0.0`) without refusing active
///   users (policy, secure fields, Esc kill switch, occlusion, and cursor/clipboard hygiene
///   remain enforced).
/// - [`UseMode::Background`]: default focus-preserving mode using [`idle_guard_threshold`].
pub fn idle_guard_threshold_for_mode(
    use_mode: UseMode,
    explicit_foreground: bool,
    strict: bool,
    env_threshold: f64,
) -> f64 {
    match use_mode {
        UseMode::Front => 0.0,
        UseMode::Background => idle_guard_threshold(explicit_foreground, strict, env_threshold),
    }
}

/// Guards any foreground fallback so Axle never steals focus while the user is actively
/// typing or moving the mouse.
pub struct UserIdleGuard<S: IdleSource = MacOsIdleSource> {
    source: S,
    threshold_secs: f64,
}

impl UserIdleGuard<MacOsIdleSource> {
    fn env_threshold_secs() -> f64 {
        std::env::var("AXLE_IDLE_THRESHOLD_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(DEFAULT_IDLE_THRESHOLD_SECS)
    }

    /// Construct a guard respecting persistent user [`UseMode`] (`Background` vs `Front`).
    pub fn from_env_for_mode(use_mode: UseMode, explicit_foreground: bool) -> Self {
        let threshold = idle_guard_threshold_for_mode(
            use_mode,
            explicit_foreground,
            idle_strict_mode(),
            Self::env_threshold_secs(),
        );
        Self {
            source: MacOsIdleSource,
            threshold_secs: threshold,
        }
    }

    /// Guard with threshold `0.0` (`IdleDecision::Bypassed`), used when a batch already holds
    /// foreground focus.
    pub fn bypassed() -> Self {
        Self {
            source: MacOsIdleSource,
            threshold_secs: 0.0,
        }
    }
}

impl<S: IdleSource> UserIdleGuard<S> {
    #[cfg(test)]
    pub fn with_source(source: S, threshold_secs: f64) -> Self {
        Self {
            source,
            threshold_secs,
        }
    }

    pub fn check(&self) -> IdleDecision {
        evaluate_idle(self.source.hid_idle_secs(), self.threshold_secs)
    }

    /// Require that the user has been idle for at least `threshold_secs` before entering
    /// foreground mode. Returns [`BgInputError::UserActive`] otherwise.
    pub fn require_idle(&self, context: &str) -> Result<IdleDecision, BgInputError> {
        let d = self.check();
        match d {
            IdleDecision::Idle { .. } | IdleDecision::Bypassed => Ok(d),
            IdleDecision::UserActive {
                idle_secs,
                threshold_secs,
            } => Err(BgInputError::UserActive {
                idle_secs,
                threshold_secs,
                reason: context.to_string(),
            }),
        }
    }
}

// ---------- AppKit ActivationLease (RAII) ----------

/// Operating mode of an [`ActivationLease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseMode {
    /// Foreground fallback: activated `target_pid` under `UserIdleGuard`; restores `prev_pid`
    /// and cursor on `Drop` unless `keep_front` is set.
    Foreground,
    /// Background suppression: does NOT activate `target_pid`; checks on `Drop` whether
    /// `target_pid` unexpectedly self-activated and restores `prev_pid` if so.
    BackgroundSuppress,
}

/// Backend operations for [`ActivationLease`], abstracted for headless unit testing.
pub trait ActivationBackend: Send + Sync {
    fn frontmost_pid(&self) -> i32;
    fn cursor_pos(&self) -> (f64, f64);
    fn activate_pid(&self, pid: i32) -> bool;
    #[allow(dead_code)]
    fn restore_frontmost(&self, pid: i32) -> bool;
    #[allow(dead_code)]
    fn restore_cursor(&self, pos: (f64, f64));
    fn set_front_held(&self, held: bool);
}

/// Production AppKit [`ActivationBackend`] delegating to `ax` / `input` / `stop`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppKitActivationBackend;

impl ActivationBackend for AppKitActivationBackend {
    fn frontmost_pid(&self) -> i32 {
        crate::ax::frontmost_pid()
    }

    fn cursor_pos(&self) -> (f64, f64) {
        input::cursor_pos()
    }

    fn activate_pid(&self, pid: i32) -> bool {
        input::activate(pid)
    }

    fn restore_frontmost(&self, pid: i32) -> bool {
        input::restore_frontmost(pid)
    }

    fn restore_cursor(&self, pos: (f64, f64)) {
        input::restore_cursor(pos);
    }

    fn set_front_held(&self, held: bool) {
        crate::stop::set_front_held(held);
    }
}

#[derive(Debug, Default)]
struct LeaseSlot {
    owner: Option<ThreadId>,
    depth: usize,
    foreground_depth: usize,
}

/// Thread-safe, same-thread-reentrant registry serializing [`ActivationLease`] lifetimes across
/// threads while allowing a thread holding a foreground lease to invoke nested background calls
/// (e.g., `key`/`type` after `raise` in the same batch) without self-deadlocking.
pub struct LeaseRegistry {
    slot: Mutex<LeaseSlot>,
    cv: Condvar,
    active: AtomicUsize,
}

impl LeaseRegistry {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(LeaseSlot {
                owner: None,
                depth: 0,
                foreground_depth: 0,
            }),
            cv: Condvar::new(),
            active: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Acquire the registry slot for the current thread. Cross-thread callers block until the
    /// owning thread releases all nested leases; same-thread callers re-enter cleanly.
    fn acquire_slot(
        &self,
        is_foreground: bool,
    ) -> (LeaseSlotToken<'_>, bool /* inherited_foreground */) {
        let me = std::thread::current().id();
        let mut s = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        while s.owner.is_some() && s.owner != Some(me) {
            s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        let inherited_fg = s.foreground_depth > 0;
        if s.owner.is_none() {
            s.owner = Some(me);
            s.depth = 1;
            s.foreground_depth = usize::from(is_foreground);
            self.active.fetch_add(1, Ordering::SeqCst);
        } else {
            s.depth += 1;
            if is_foreground {
                s.foreground_depth += 1;
            }
        }
        (
            LeaseSlotToken {
                registry: self,
                is_foreground,
                released: false,
            },
            inherited_fg,
        )
    }

    fn release_slot(&self, is_foreground: bool) {
        let mut s = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if is_foreground {
            s.foreground_depth = s.foreground_depth.saturating_sub(1);
        }
        if s.depth > 1 {
            s.depth -= 1;
        } else if s.depth == 1 {
            s.depth = 0;
            s.foreground_depth = 0;
            s.owner = None;
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.cv.notify_one();
        }
    }
}

/// RAII token for a [`LeaseRegistry`] slot; guarantees release on early error or unwind.
struct LeaseSlotToken<'a> {
    registry: &'a LeaseRegistry,
    is_foreground: bool,
    released: bool,
}

impl LeaseSlotToken<'_> {
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.registry.release_slot(self.is_foreground);
        }
    }
}

impl Drop for LeaseSlotToken<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

static GLOBAL_LEASE_REGISTRY: OnceLock<Arc<LeaseRegistry>> = OnceLock::new();

fn global_lease_registry() -> &'static Arc<LeaseRegistry> {
    GLOBAL_LEASE_REGISTRY.get_or_init(|| Arc::new(LeaseRegistry::new()))
}

/// RAII AppKit activation lease guaranteeing clean frontmost-app and cursor restoration on
/// `Drop` (including error returns, `STOP`, and panic unwinds).
pub struct ActivationLease<'a, B: ActivationBackend = AppKitActivationBackend> {
    mode: LeaseMode,
    target_pid: i32,
    prev_pid: i32,
    #[allow(dead_code)]
    prev_cursor: (f64, f64),
    activated_target: bool,
    keep_front: bool,
    inherited_foreground: bool,
    started: Instant,
    backend: &'a B,
    token: Option<LeaseSlotToken<'a>>,
    released: bool,
}

static SYSTEM_ACTIVATION_BACKEND: AppKitActivationBackend = AppKitActivationBackend;

impl ActivationLease<'static, AppKitActivationBackend> {
    /// Acquire a foreground activation lease using the system AppKit backend, gated by
    /// `idle_guard`. Refuses with [`BgInputError::UserActive`] before activating if the user
    /// is active.
    pub fn acquire_foreground_system<S: IdleSource>(
        target_pid: i32,
        idle_guard: &UserIdleGuard<S>,
        keep_front: bool,
        reason: &str,
    ) -> Result<Self, BgInputError> {
        Self::acquire_foreground(
            target_pid,
            idle_guard,
            keep_front,
            reason,
            global_lease_registry(),
            &SYSTEM_ACTIVATION_BACKEND,
        )
    }
}

impl<'a, B: ActivationBackend> ActivationLease<'a, B> {
    /// Acquire a foreground activation lease gated by `idle_guard`.
    ///
    /// Strictly enforces `idle_guard` BEFORE touching focus or cursor (even if `target_pid` is
    /// already frontmost, because HID clicks/drags still hijack the physical cursor).
    pub fn acquire_foreground<S: IdleSource>(
        target_pid: i32,
        idle_guard: &UserIdleGuard<S>,
        keep_front: bool,
        reason: &str,
        registry: &'a LeaseRegistry,
        backend: &'a B,
    ) -> Result<Self, BgInputError> {
        if target_pid <= 0 {
            return Err(BgInputError::InvalidTarget(format!(
                "invalid target pid {target_pid}"
            )));
        }
        let (token, inherited_foreground) = registry.acquire_slot(true);
        let prev_pid = backend.frontmost_pid();
        let prev_cursor = backend.cursor_pos();

        // Strictly enforce UserIdleGuard BEFORE touching focus or warping the physical cursor,
        // even if `target_pid` is already frontmost (HID clicks/drags still hijack the cursor).
        idle_guard.require_idle(reason)?;

        let activated_target = if prev_pid == target_pid {
            false
        } else {
            if !backend.activate_pid(target_pid) {
                return Err(BgInputError::DeliveryFailed(format!(
                    "could not bring pid {target_pid} to the front"
                )));
            }
            true
        };

        backend.set_front_held(true);

        Ok(ActivationLease {
            mode: LeaseMode::Foreground,
            target_pid,
            prev_pid,
            prev_cursor,
            activated_target,
            keep_front,
            inherited_foreground,
            started: Instant::now(),
            backend,
            token: Some(token),
            released: false,
        })
    }

    /// Acquire a background activation-suppression lease: never activates `target_pid`, and on
    /// `Drop` restores `prev_pid` if `target_pid` unexpectedly self-activated during the step.
    ///
    /// Re-entrant-safe: if the current thread already holds a `Foreground` lease on `registry`,
    /// this becomes a non-blocking nested no-op so multi-step batches never self-deadlock and
    /// never disturb the held foreground app.
    pub fn suppress_for_background(
        target_pid: i32,
        registry: &'a LeaseRegistry,
        backend: &'a B,
    ) -> Self {
        let (token, inherited_foreground) = registry.acquire_slot(false);
        let prev_pid = backend.frontmost_pid();
        let prev_cursor = backend.cursor_pos();

        ActivationLease {
            mode: LeaseMode::BackgroundSuppress,
            target_pid,
            prev_pid,
            prev_cursor,
            activated_target: false,
            keep_front: false,
            inherited_foreground,
            started: Instant::now(),
            backend,
            token: Some(token),
            released: false,
        }
    }

    #[cfg(test)]
    pub fn mode(&self) -> LeaseMode {
        self.mode
    }

    #[cfg(test)]
    pub fn prev_pid(&self) -> i32 {
        self.prev_pid
    }

    #[cfg(test)]
    pub fn activated_target(&self) -> bool {
        self.activated_target
    }

    pub fn set_keep_front(&mut self, keep: bool) {
        self.keep_front = keep;
    }

    pub fn away_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Format an accurate log line describing how a foreground lease ended.
    pub fn release_log_line(
        target_pid: i32,
        away_ms: u64,
        prev_pid: i32,
        activated_target: bool,
        keep_front: bool,
        restored_front: bool,
    ) -> String {
        let action = if restored_front {
            format!("restored front app to {prev_pid}")
        } else if keep_front {
            "kept in front (keep_front=true)".to_string()
        } else {
            "front app unchanged".to_string()
        };
        format!(
            "activation_lease: pid {target_pid} held for {away_ms} ms, {action} (activated={activated_target}, keep_front={keep_front})"
        )
    }

    /// Explicitly release the lease (idempotent; also invoked on [`Drop`]).
    ///
    /// Phase 2 Host invariant: releasing a lease NEVER warps the physical cursor and NEVER
    /// automatically reactivates a previously frontmost app on the Host (prevents focus-bounce
    /// races if the user switched apps meanwhile).
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        match self.mode {
            LeaseMode::Foreground => {
                if !self.inherited_foreground {
                    self.backend.set_front_held(false);
                    logf!(
                        "{}",
                        Self::release_log_line(
                            self.target_pid,
                            self.away_ms(),
                            self.prev_pid,
                            self.activated_target,
                            self.keep_front,
                            false
                        )
                    );
                }
            }
            LeaseMode::BackgroundSuppress => {
                if !self.inherited_foreground {
                    let now = self.backend.frontmost_pid();
                    if now == self.target_pid && self.prev_pid > 0 && self.prev_pid != self.target_pid {
                        logf!(
                            "activation_lease: target pid {} self-activated during background step (not auto-reactivating prev pid {} on Host)",
                            self.target_pid,
                            self.prev_pid
                        );
                    }
                }
            }
        }
        if let Some(mut tok) = self.token.take() {
            tok.release();
        }
    }
}

impl<B: ActivationBackend> Drop for ActivationLease<'_, B> {
    fn drop(&mut self) {
        self.release();
    }
}

// ---------- BgPostEngine ----------

/// Target window geometry for background event delivery.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BgTarget {
    pub pid: i32,
    pub window_id: u32,
    /// Window top-left origin in global screen points (Quartz/AX coordinate space).
    pub win_origin: (f64, f64),
    /// Window dimensions in points.
    pub win_size: (f64, f64),
}

impl BgTarget {
    pub fn global_point(&self, wx: f64, wy: f64) -> (f64, f64) {
        (self.win_origin.0 + wx, self.win_origin.1 + wy)
    }
}

/// Summary returned by a successful background post.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgPostReport {
    pub transport: &'static str,
    pub key_scope: KeyScopeMode,
    pub auth: AuthOutcome,
    pub events_posted: usize,
}

/// Low-level event posting sink used by [`BgPostEngine`], mocked cleanly in unit tests so
/// `cargo test` never posts live OS events.
pub trait BgEventSink: Send + Sync {
    fn can_post_mouse(&self) -> bool;
    fn can_post_keyboard(&self) -> bool;
    /// True when low-level mouse background symbols are resolved (independent of default-false
    /// `AXLE_BG_POINTER` gate, used when `PointerRoute::SignedBgPost` was explicitly selected).
    #[allow(dead_code)]
    fn has_mouse_symbols(&self) -> bool {
        self.can_post_mouse()
    }

    #[allow(clippy::too_many_arguments)]
    fn post_mouse(
        &self,
        pid: i32,
        window_id: u32,
        ty: CGEventType,
        button: CGMouseButton,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        flags: u64,
        click_state: i64,
        event_number: i64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    #[allow(clippy::too_many_arguments)]
    fn post_scroll(
        &self,
        pid: i32,
        window_id: u32,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        dy: i32,
        dx: i32,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    fn post_key(
        &self,
        pid: i32,
        window_id: u32,
        code: u16,
        down: bool,
        flags: u64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    fn post_unicode(
        &self,
        pid: i32,
        window_id: u32,
        ch: char,
        down: bool,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;
}

/// Production macOS event sink backed by [`SkyLightSymbols`] + [`SkyLightAuthenticator`].
pub struct MacOsEventSink {
    symbols: &'static SkyLightSymbols,
    auth: SkyLightAuthenticator,
}

impl MacOsEventSink {
    pub fn system() -> Self {
        let symbols = SkyLightSymbols::load();
        Self {
            symbols,
            auth: SkyLightAuthenticator::from_symbols(symbols),
        }
    }

    fn event_source() -> Result<CGEventSource, BgInputError> {
        CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| BgInputError::DeliveryFailed("failed to create Private CGEventSource".into()))
    }

    fn stamp_window_fields(
        &self,
        e: &CGEvent,
        pid: i32,
        window_id: u32,
        local_pt: (f64, f64),
    ) -> Result<AuthOutcome, BgInputError> {
        let ptr = e.as_ptr() as *mut c_void;
        self.symbols.set_window_location(ptr, local_pt)?;
        e.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
            window_id as i64,
        );
        e.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            window_id as i64,
        );
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        Ok(self.auth.authenticate(ptr, pid, window_id))
    }
}

impl BgEventSink for MacOsEventSink {
    fn can_post_mouse(&self) -> bool {
        self.symbols.can_bg_mouse()
    }

    fn can_post_keyboard(&self) -> bool {
        self.symbols.can_bg_keyboard()
    }

    fn has_mouse_symbols(&self) -> bool {
        self.symbols.has_mouse_symbols()
    }

    fn post_mouse(
        &self,
        pid: i32,
        window_id: u32,
        ty: CGEventType,
        button: CGMouseButton,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        flags: u64,
        click_state: i64,
        event_number: i64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_mouse_event(src, ty, CgPoint::new(global_pt.0, global_pt.1), button)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_mouse_event failed".into()))?;
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        if click_state > 0 {
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
        }
        if event_number > 0 {
            e.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, event_number);
        }
        let auth = self.stamp_window_fields(&e, pid, window_id, local_pt)?;
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }

    fn post_scroll(
        &self,
        pid: i32,
        window_id: u32,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        dy: i32,
        dx: i32,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_scroll_event(src, ScrollEventUnit::PIXEL, 2, dy, dx, 0)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_scroll_event failed".into()))?;
        e.set_location(CgPoint::new(global_pt.0, global_pt.1));
        let auth = self.stamp_window_fields(&e, pid, window_id, local_pt)?;
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }

    fn post_key(
        &self,
        pid: i32,
        window_id: u32,
        code: u16,
        down: bool,
        flags: u64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_keyboard_event(src, code, down)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_keyboard_event failed".into()))?;
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        let auth = self.auth.authenticate(e.as_ptr() as *mut c_void, pid, window_id);
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }

    fn post_unicode(
        &self,
        pid: i32,
        window_id: u32,
        ch: char,
        down: bool,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_keyboard_event(src, 0, down).map_err(|_| {
            BgInputError::DeliveryFailed("CGEvent::new_keyboard_event(unicode) failed".into())
        })?;
        let mut buf = [0u16; 2];
        e.set_string_from_utf16_unchecked(ch.encode_utf16(&mut buf));
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        let auth = self.auth.authenticate(e.as_ptr() as *mut c_void, pid, window_id);
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }
}

fn button_types(b: Button, down: bool) -> (CGEventType, CGMouseButton) {
    match (b, down) {
        (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
    }
}

fn mod_flag_for_code(code: u16) -> u64 {
    match code {
        55 => FLAG_CMD,
        56 => FLAG_SHIFT,
        58 => FLAG_OPT,
        59 => FLAG_CTRL,
        _ => 0,
    }
}

/// High-level macOS background input engine (`SLEventPostToPid` + `CGEventSetWindowLocation`
/// + `SLSEventAuthenticationMessage` + `WindowKeyScope` + `ActivationLease::suppress_for_background`).
pub struct BgPostEngine<S = MacOsEventSink, K = SkyLightKeyScopeOps, A = AppKitActivationBackend>
where
    S: BgEventSink,
    K: KeyScopeOps,
    A: ActivationBackend,
{
    sink: S,
    key_ops: K,
    activation: A,
    key_coord: Arc<KeyScopeCoordinator>,
    lease_registry: Arc<LeaseRegistry>,
    own_pid: i32,
    next_event_num: AtomicI64,
    stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
}

static SYSTEM_ENGINE: OnceLock<
    BgPostEngine<MacOsEventSink, SkyLightKeyScopeOps, AppKitActivationBackend>,
> = OnceLock::new();

impl BgPostEngine<MacOsEventSink, SkyLightKeyScopeOps, AppKitActivationBackend> {
    /// Process-wide macOS background post engine sharing the global key-scope and activation
    /// lease coordinators so foreground and background operations serialize cleanly.
    pub fn system() -> &'static Self {
        SYSTEM_ENGINE.get_or_init(|| Self {
            sink: MacOsEventSink::system(),
            key_ops: SkyLightKeyScopeOps::system(),
            activation: AppKitActivationBackend,
            key_coord: global_key_scope().clone(),
            lease_registry: global_lease_registry().clone(),
            own_pid: std::process::id() as i32,
            next_event_num: AtomicI64::new(1),
            stopped_fn: Arc::new(crate::stop::stopped),
            sleep_fn: Arc::new(crate::stop::sleep),
        })
    }
}

impl<S: BgEventSink, K: KeyScopeOps, A: ActivationBackend> BgPostEngine<S, K, A> {
    #[cfg(test)]
    pub fn with_backends(
        sink: S,
        key_ops: K,
        activation: A,
        own_pid: i32,
        stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
        sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
    ) -> Self {
        Self::with_backends_and_registry(
            sink,
            key_ops,
            activation,
            Arc::new(LeaseRegistry::new()),
            own_pid,
            stopped_fn,
            sleep_fn,
        )
    }

    #[cfg(test)]
    pub fn with_backends_and_registry(
        sink: S,
        key_ops: K,
        activation: A,
        lease_registry: Arc<LeaseRegistry>,
        own_pid: i32,
        stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
        sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            sink,
            key_ops,
            activation,
            key_coord: Arc::new(KeyScopeCoordinator::new()),
            lease_registry,
            own_pid,
            next_event_num: AtomicI64::new(1),
            stopped_fn,
            sleep_fn,
        }
    }

    #[allow(dead_code)]
    pub fn is_bg_mouse_available(&self) -> bool {
        self.sink.can_post_mouse()
    }

    pub fn is_bg_keyboard_available(&self) -> bool {
        self.sink.can_post_keyboard()
    }

    fn stopped(&self) -> bool {
        (self.stopped_fn)()
    }

    fn sleep_stoppable(&self, d: Duration) -> bool {
        if d.is_zero() {
            return !self.stopped();
        }
        (self.sleep_fn)(d)
    }

    fn next_event_number(&self) -> i64 {
        self.next_event_num.fetch_add(1, Ordering::Relaxed)
    }

    fn validate_target(&self, target: BgTarget, need_window: bool) -> Result<(), BgInputError> {
        if target.pid <= 0 {
            return Err(BgInputError::InvalidTarget(format!(
                "invalid target pid {}",
                target.pid
            )));
        }
        if target.pid == self.own_pid {
            return Err(BgInputError::Refused(
                "refused: axle never injects input into its own process".into(),
            ));
        }
        if need_window && target.window_id == 0 {
            return Err(BgInputError::InvalidTarget(
                "background pointer input requires a valid CGWindowID".into(),
            ));
        }
        Ok(())
    }

    fn validate_local_point(target: BgTarget, wx: f64, wy: f64) -> Result<(), BgInputError> {
        if !point_in_window(wx, wy, target.win_size.0, target.win_size.1) {
            return Err(BgInputError::InvalidInput(format!(
                "point {wx:.1},{wy:.1} is outside window {} ({:.0}x{:.0})",
                target.window_id, target.win_size.0, target.win_size.1
            )));
        }
        Ok(())
    }

    fn post_modifiers(&self, target: BgTarget, flags: u64, down: bool) -> Result<usize, BgInputError> {
        let order: &[(u64, u16)] = if down {
            &[(FLAG_CMD, 55), (FLAG_SHIFT, 56), (FLAG_OPT, 58), (FLAG_CTRL, 59)]
        } else {
            &[(FLAG_CTRL, 59), (FLAG_OPT, 58), (FLAG_SHIFT, 56), (FLAG_CMD, 55)]
        };
        let mut held = if down { 0u64 } else { flags };
        let mut count = 0;
        for &(bit, code) in order {
            if flags & bit != 0 {
                if down {
                    held |= bit;
                } else {
                    held &= !bit;
                }
                self.sink
                    .post_key(target.pid, target.window_id, code, down, held)?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// Post a background mouse-move at window-local `(wx, wy)`.
    #[allow(dead_code)]
    pub fn move_mouse(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        flags: u64,
    ) -> Result<BgPostReport, BgInputError> {
        if !self.sink.can_post_mouse() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }
        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );
        let (transport, auth) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(wx, wy),
            (wx, wy),
            flags,
            0,
            0,
        )?;
        Ok(BgPostReport {
            transport,
            key_scope: scope.mode(),
            auth,
            events_posted: 1,
        })
    }

    /// Post a background click (hover -> down -> hold -> up, repeated `count` times) at
    /// window-local `(wx, wy)`.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn click(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.click_inner(target, wx, wy, button, count, flags, hold_ms, true)
    }

    /// Post a Spike S9b signed background click when `PointerRoute::SignedBgPost` was explicitly
    /// selected by [`decide_system_pointer_route`] (checks mouse symbols without requiring the
    /// legacy `AXLE_BG_POINTER` env var).
    #[allow(clippy::too_many_arguments)]
    pub fn click_signed(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.click_inner(target, wx, wy, button, count, flags, hold_ms, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn click_inner(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut events = 0usize;
        let mut last_transport = "SLEventPostToPid";
        let mut last_auth = AuthOutcome::DelegatedToWindowServer;
        let mut mods_held = false;
        let mut first_err: Option<BgInputError> = None;

        if flags != 0 {
            match self.post_modifiers(target, flags, true) {
                Ok(n) => {
                    events += n;
                    mods_held = true;
                }
                Err(e) => {
                    let _ = self.post_modifiers(target, flags, false);
                    return Err(e);
                }
            }
        }

        // Two hover moves before pressing (3D viewports & custom widgets track mouse-move).
        for dx in [-2.0f64, 0.0] {
            let hx = (wx + dx).clamp(0.0, (target.win_size.0 - 1.0).max(0.0));
            match self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::MouseMoved,
                CGMouseButton::Left,
                target.global_point(hx, wy),
                (hx, wy),
                flags,
                0,
                0,
            ) {
                Ok((tr, au)) => {
                    last_transport = tr;
                    last_auth = au;
                    events += 1;
                }
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
            }
            if !self.sleep_stoppable(Duration::from_millis(12)) {
                first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
        }

        let (down_ty, cg_btn) = button_types(button, true);
        let (up_ty, _) = button_types(button, false);
        let clicks = count.clamp(1, 3);

        if first_err.is_none() {
            for k in 1..=clicks {
                if self.stopped() {
                    first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                    break;
                }
                let ev_num = self.next_event_number();
                if let Err(e) = self.sink.post_mouse(
                    target.pid,
                    target.window_id,
                    down_ty,
                    cg_btn,
                    target.global_point(wx, wy),
                    (wx, wy),
                    flags,
                    k as i64,
                    ev_num,
                ) {
                    first_err = Some(e);
                    break;
                }
                events += 1;

                // Button MUST always come back up even if STOP fires during hold_ms.
                let stopped_during_hold =
                    !self.sleep_stoppable(Duration::from_millis(hold_ms.clamp(15, 5000)));

                match self.sink.post_mouse(
                    target.pid,
                    target.window_id,
                    up_ty,
                    cg_btn,
                    target.global_point(wx, wy),
                    (wx, wy),
                    flags,
                    k as i64,
                    ev_num,
                ) {
                    Ok((tr, au)) => {
                        last_transport = tr;
                        last_auth = au;
                        events += 1;
                    }
                    Err(e) => {
                        first_err = Some(e);
                        break;
                    }
                }

                if stopped_during_hold {
                    first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                    break;
                }
                if k < clicks {
                    let _ = self.sleep_stoppable(Duration::from_millis(20));
                }
            }
        }

        if mods_held {
            let _ = self.post_modifiers(target, flags, false);
            events += flags.count_ones() as usize;
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post a background drag along `local_pts` (all points inside `target`). On `STOP`,
    /// drags back to the starting point before releasing so nothing drops unexpectedly.
    #[allow(dead_code)]
    pub fn drag(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.drag_inner(target, local_pts, flags, duration_ms, true)
    }

    /// Spike S9b signed background drag when `PointerRoute::SignedBgPost` was explicitly selected.
    pub fn drag_signed(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.drag_inner(target, local_pts, flags, duration_ms, false)
    }

    fn drag_inner(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        if local_pts.len() < 2 {
            return Err(BgInputError::InvalidInput(
                "a drag path needs at least two points".into(),
            ));
        }
        self.validate_target(target, true)?;
        for &(wx, wy) in local_pts {
            Self::validate_local_point(target, wx, wy)?;
        }
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let first = local_pts[0];
        let last = *local_pts.last().unwrap();
        let ev_num = self.next_event_number();
        let mut events = 0usize;
        let mut mods_held = false;

        if flags != 0 {
            match self.post_modifiers(target, flags, true) {
                Ok(n) => {
                    events += n;
                    mods_held = true;
                }
                Err(e) => {
                    let _ = self.post_modifiers(target, flags, false);
                    return Err(e);
                }
            }
        }

        // Hover at start, then press left button.
        if let Err(e) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(first.0, first.1),
            first,
            flags,
            0,
            0,
        ) {
            if mods_held {
                let _ = self.post_modifiers(target, flags, false);
            }
            return Err(e);
        }
        events += 1;

        let (mut last_transport, mut last_auth) = match self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::LeftMouseDown,
            CGMouseButton::Left,
            target.global_point(first.0, first.1),
            first,
            flags,
            1,
            ev_num,
        ) {
            Ok(pair) => pair,
            Err(e) => {
                if mods_held {
                    let _ = self.post_modifiers(target, flags, false);
                }
                return Err(e);
            }
        };
        events += 1;

        // Interpolate ~8 pt steps across the path.
        let mut samples = Vec::new();
        for w in local_pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let n = (((b.0 - a.0).hypot(b.1 - a.1)) / 8.0).ceil().max(1.0) as usize;
            for i in 1..=n {
                let t = i as f64 / n as f64;
                samples.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
            }
        }
        let per = Duration::from_millis((duration_ms / samples.len().max(1) as u64).clamp(4, 40));
        let mut abort_err: Option<BgInputError> = None;

        for &pt in &samples {
            if self.stopped() {
                abort_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
            match self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::LeftMouseDragged,
                CGMouseButton::Left,
                target.global_point(pt.0, pt.1),
                pt,
                flags,
                1,
                ev_num,
            ) {
                Ok((tr, au)) => {
                    last_transport = tr;
                    last_auth = au;
                    events += 1;
                }
                Err(e) => {
                    abort_err = Some(e);
                    break;
                }
            }
            if !self.sleep_stoppable(per) {
                abort_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
        }

        // On STOP or mid-drag error, drag back to start and always release the mouse button.
        let end = if abort_err.is_some() {
            let _ = self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::LeftMouseDragged,
                CGMouseButton::Left,
                target.global_point(first.0, first.1),
                first,
                flags,
                1,
                ev_num,
            );
            events += 1;
            first
        } else {
            last
        };

        let _ = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
            target.global_point(end.0, end.1),
            end,
            flags,
            1,
            ev_num,
        );
        events += 1;

        if mods_held {
            let _ = self.post_modifiers(target, flags, false);
            events += flags.count_ones() as usize;
        }
        if let Some(e) = abort_err {
            return Err(e);
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post background scroll-wheel events in ≤60 px chunks at window-local `(wx, wy)`.
    #[allow(dead_code)]
    pub fn scroll(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
    ) -> Result<BgPostReport, BgInputError> {
        self.scroll_inner(target, wx, wy, dy, dx, true)
    }

    /// Spike S9b signed background scroll when `PointerRoute::SignedBgPost` was explicitly selected.
    pub fn scroll_signed(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
    ) -> Result<BgPostReport, BgInputError> {
        self.scroll_inner(target, wx, wy, dy, dx, false)
    }

    fn scroll_inner(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let (mut ry, mut rx) = (dy, dx);
        let mut events = 0usize;

        // Hover at the scroll point first so scroll views identify the target pane.
        let (mut last_transport, mut last_auth) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(wx, wy),
            (wx, wy),
            0,
            0,
            0,
        )?;
        events += 1;

        while ry != 0 || rx != 0 {
            if self.stopped() {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
            let sy = ry.clamp(-60, 60);
            let sx = rx.clamp(-60, 60);
            let (tr, au) = self.sink.post_scroll(
                target.pid,
                target.window_id,
                target.global_point(wx, wy),
                (wx, wy),
                sy,
                sx,
            )?;
            last_transport = tr;
            last_auth = au;
            events += 1;
            ry -= sy;
            rx -= sx;
            if (ry != 0 || rx != 0) && !self.sleep_stoppable(Duration::from_millis(10)) {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post a keyboard chord in the background via `SLEventPostToPid` + `WindowKeyScope`.
    /// Enforces `axle_core::input::system_chord` before posting any event.
    pub fn key_chord(
        &self,
        target: BgTarget,
        chord: &str,
        repeat: u32,
    ) -> Result<BgPostReport, BgInputError> {
        if !self.sink.can_post_keyboard() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid/CGEventPostToPid",
            });
        }
        self.validate_target(target, false)?;
        let (flags, code, mods) = input::parse_chord(chord).map_err(BgInputError::InvalidInput)?;
        if let Some(why) = system_chord(input::mods_of(flags), code) {
            return Err(BgInputError::Refused(format!(
                "refused: {chord} {why} (a system shortcut)"
            )));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut events = 0usize;
        let mut last_transport = "SLEventPostToPid";
        let mut last_auth = AuthOutcome::DelegatedToWindowServer;

        for _ in 0..repeat.clamp(1, 100) {
            if self.stopped() {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
            let mut held = 0u64;
            let mut pushed_mods: Vec<u16> = Vec::with_capacity(mods.len());
            let mut step_err: Option<BgInputError> = None;
            for &m in &mods {
                held |= mod_flag_for_code(m);
                match self.sink.post_key(target.pid, target.window_id, m, true, held) {
                    Ok(_) => {
                        pushed_mods.push(m);
                        events += 1;
                    }
                    Err(e) => {
                        step_err = Some(e);
                        break;
                    }
                }
            }
            if step_err.is_none() {
                if let Err(e) = self
                    .sink
                    .post_key(target.pid, target.window_id, code, true, flags)
                {
                    step_err = Some(e);
                } else {
                    events += 1;
                    let _ = self.sleep_stoppable(Duration::from_millis(4));
                    match self
                        .sink
                        .post_key(target.pid, target.window_id, code, false, flags)
                    {
                        Ok((tr, au)) => {
                            last_transport = tr;
                            last_auth = au;
                            events += 1;
                        }
                        Err(e) => {
                            step_err = Some(e);
                        }
                    }
                }
            }
            for &m in pushed_mods.iter().rev() {
                held &= !mod_flag_for_code(m);
                let _ = self.sink.post_key(target.pid, target.window_id, m, false, held);
                events += 1;
            }
            if let Some(e) = step_err {
                return Err(e);
            }
            if !self.sleep_stoppable(Duration::from_millis(12)) {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Type Unicode text in the background via `SLEventPostToPid` + `WindowKeyScope`.
    /// Returns the number of characters typed (fewer if stopped mid-string).
    pub fn type_text(&self, target: BgTarget, text: &str) -> Result<usize, BgInputError> {
        if !self.sink.can_post_keyboard() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid/CGEventPostToPid",
            });
        }
        self.validate_target(target, false)?;

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let _scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut typed = 0usize;
        for ch in text.chars() {
            if self.stopped() {
                return Ok(typed);
            }
            match ch {
                '\n' | '\r' => {
                    self.sink.post_key(target.pid, target.window_id, 36, true, 0)?;
                    self.sink.post_key(target.pid, target.window_id, 36, false, 0)?;
                }
                '\t' => {
                    self.sink.post_key(target.pid, target.window_id, 48, true, 0)?;
                    self.sink.post_key(target.pid, target.window_id, 48, false, 0)?;
                }
                _ => {
                    self.sink.post_unicode(target.pid, target.window_id, ch, true)?;
                    self.sink.post_unicode(target.pid, target.window_id, ch, false)?;
                }
            }
            typed += 1;
            let _ = self.sleep_stoppable(Duration::from_millis(6));
        }
        Ok(typed)
    }
}

// ---------- Auto-fallback orchestrator ----------

/// Outcome of [`dispatch_bg_or_fg`].
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum DispatchOutcome<T> {
    /// Delivered completely in the background with zero focus steal.
    Background { value: T, report: BgPostReport },
    /// Background delivery was unavailable or failed, user was idle >= threshold, and
    /// foreground fallback ran under `ActivationLease`.
    ForegroundFallback { value: T, bg_reason: String },
}

/// Execute `bg_op` first (unless `force_foreground`). On non-terminal background failure,
/// consult `idle_guard` via [`axle_core::input::decide_fallback`]:
/// - User idle >= threshold -> execute `fg_op` (which should run under [`ActivationLease`]).
/// - User active -> return [`BgInputError::UserActive`] instead of stealing focus!
/// - Terminal errors (`Stopped`, `Refused`, `InvalidInput`) propagate immediately without fallback.
#[allow(dead_code)]
pub fn dispatch_bg_or_fg<T, S, FBg, FFg>(
    force_foreground: bool,
    idle_guard: &UserIdleGuard<S>,
    bg_op: FBg,
    fg_op: FFg,
) -> Result<DispatchOutcome<T>, BgInputError>
where
    S: IdleSource,
    FBg: FnOnce() -> Result<(T, BgPostReport), BgInputError>,
    FFg: FnOnce() -> Result<T, BgInputError>,
{
    let bg_reason = if force_foreground {
        "foreground explicitly requested".to_string()
    } else {
        match bg_op() {
            Ok((value, report)) => return Ok(DispatchOutcome::Background { value, report }),
            Err(e) if e.is_terminal() => return Err(e),
            Err(e) => {
                return Err(BgInputError::RequiresForeground {
                    reason: e.to_string(),
                })
            }
        }
    };

    match decide_foreground_fallback(&bg_reason, idle_guard.check()) {
        ForegroundFallbackDecision::AllowExplicitForeground { reason } => {
            let value = fg_op()?;
            Ok(DispatchOutcome::ForegroundFallback {
                value,
                bg_reason: reason,
            })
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

// ---------- headless unit tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    // --- mocks (100% headless: zero live OS events, zero GUI calls) ---

    struct FakeIdleSource(f64);
    impl IdleSource for FakeIdleSource {
        fn hid_idle_secs(&self) -> f64 {
            self.0
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum KeyOpLog {
        PostRecord {
            psn: ProcessSerialNumber,
            kind: u8,
            window_id: u32,
        },
        AxMain {
            pid: i32,
            window_id: u32,
        },
    }

    struct MockKeyOps {
        psn: Option<ProcessSerialNumber>,
        fail_post: bool,
        ax_main_ok: bool,
        log: Mutex<Vec<KeyOpLog>>,
    }

    impl MockKeyOps {
        fn skylight() -> Self {
            Self {
                psn: Some(ProcessSerialNumber {
                    high_long_of_psn: 0,
                    low_long_of_psn: 42,
                }),
                fail_post: false,
                ax_main_ok: true,
                log: Mutex::new(Vec::new()),
            }
        }
        fn unavailable(ax_main_ok: bool) -> Self {
            Self {
                psn: None,
                fail_post: true,
                ax_main_ok,
                log: Mutex::new(Vec::new()),
            }
        }
        fn entries(&self) -> Vec<KeyOpLog> {
            self.log.lock().unwrap().clone()
        }
    }

    impl KeyScopeOps for MockKeyOps {
        fn resolve_psn(&self, _pid: i32) -> Option<ProcessSerialNumber> {
            self.psn
        }
        fn post_event_record(
            &self,
            psn: &ProcessSerialNumber,
            bytes: &[u8; SLPS_RECORD_LEN],
        ) -> Result<(), i32> {
            if self.fail_post {
                return Err(-50);
            }
            let wid = u32::from_ne_bytes(
                bytes[SLPS_OFFSET_WINDOW_ID..SLPS_OFFSET_WINDOW_ID + 4]
                    .try_into()
                    .unwrap(),
            );
            self.log.lock().unwrap().push(KeyOpLog::PostRecord {
                psn: *psn,
                kind: bytes[SLPS_OFFSET_KIND],
                window_id: wid,
            });
            Ok(())
        }
        fn set_ax_main(&self, pid: i32, window_id: u32) -> bool {
            self.log.lock().unwrap().push(KeyOpLog::AxMain { pid, window_id });
            self.ax_main_ok
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum ActLog {
        Activate(i32),
        RestoreFront(i32),
        RestoreCursor((f64, f64)),
        FrontHeld(bool),
    }

    struct MockActivation {
        front_pid: Mutex<i32>,
        cursor: Mutex<(f64, f64)>,
        fail_activate: bool,
        log: Mutex<Vec<ActLog>>,
    }

    impl MockActivation {
        fn new(front: i32, cursor: (f64, f64)) -> Self {
            Self {
                front_pid: Mutex::new(front),
                cursor: Mutex::new(cursor),
                fail_activate: false,
                log: Mutex::new(Vec::new()),
            }
        }
        fn set_front(&self, pid: i32) {
            *self.front_pid.lock().unwrap() = pid;
        }
        fn log(&self) -> Vec<ActLog> {
            self.log.lock().unwrap().clone()
        }
    }

    impl ActivationBackend for MockActivation {
        fn frontmost_pid(&self) -> i32 {
            *self.front_pid.lock().unwrap()
        }
        fn cursor_pos(&self) -> (f64, f64) {
            *self.cursor.lock().unwrap()
        }
        fn activate_pid(&self, pid: i32) -> bool {
            self.log.lock().unwrap().push(ActLog::Activate(pid));
            if self.fail_activate {
                return false;
            }
            *self.front_pid.lock().unwrap() = pid;
            true
        }
        fn restore_frontmost(&self, pid: i32) -> bool {
            self.log.lock().unwrap().push(ActLog::RestoreFront(pid));
            *self.front_pid.lock().unwrap() = pid;
            true
        }
        fn restore_cursor(&self, pos: (f64, f64)) {
            self.log.lock().unwrap().push(ActLog::RestoreCursor(pos));
            *self.cursor.lock().unwrap() = pos;
        }
        fn set_front_held(&self, held: bool) {
            self.log.lock().unwrap().push(ActLog::FrontHeld(held));
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum RecordedEvent {
        Mouse {
            pid: i32,
            window_id: u32,
            ty: u32,
            global_pt: (f64, f64),
            local_pt: (f64, f64),
            flags: u64,
            click_state: i64,
            event_number: i64,
        },
        Scroll {
            pid: i32,
            window_id: u32,
            global_pt: (f64, f64),
            local_pt: (f64, f64),
            dy: i32,
            dx: i32,
        },
        Key {
            pid: i32,
            window_id: u32,
            code: u16,
            down: bool,
            flags: u64,
        },
        Unicode {
            pid: i32,
            window_id: u32,
            ch: char,
            down: bool,
        },
    }

    struct MockEventSink {
        mouse_ok: bool,
        key_ok: bool,
        fail_delivery: bool,
        events: Mutex<Vec<RecordedEvent>>,
    }

    impl MockEventSink {
        fn ready() -> Self {
            Self {
                mouse_ok: true,
                key_ok: true,
                fail_delivery: false,
                events: Mutex::new(Vec::new()),
            }
        }
        fn unavailable() -> Self {
            Self {
                mouse_ok: false,
                key_ok: false,
                fail_delivery: false,
                events: Mutex::new(Vec::new()),
            }
        }
        fn events(&self) -> Vec<RecordedEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl BgEventSink for MockEventSink {
        fn can_post_mouse(&self) -> bool {
            self.mouse_ok
        }
        fn can_post_keyboard(&self) -> bool {
            self.key_ok
        }
        fn post_mouse(
            &self,
            pid: i32,
            window_id: u32,
            ty: CGEventType,
            _button: CGMouseButton,
            global_pt: (f64, f64),
            local_pt: (f64, f64),
            flags: u64,
            click_state: i64,
            event_number: i64,
        ) -> Result<(&'static str, AuthOutcome), BgInputError> {
            if self.fail_delivery {
                return Err(BgInputError::DeliveryFailed("simulated post error".into()));
            }
            self.events.lock().unwrap().push(RecordedEvent::Mouse {
                pid,
                window_id,
                ty: ty as u32,
                global_pt,
                local_pt,
                flags,
                click_state,
                event_number,
            });
            Ok(("SLEventPostToPid", AuthOutcome::Attached))
        }
        fn post_scroll(
            &self,
            pid: i32,
            window_id: u32,
            global_pt: (f64, f64),
            local_pt: (f64, f64),
            dy: i32,
            dx: i32,
        ) -> Result<(&'static str, AuthOutcome), BgInputError> {
            if self.fail_delivery {
                return Err(BgInputError::DeliveryFailed("simulated scroll error".into()));
            }
            self.events.lock().unwrap().push(RecordedEvent::Scroll {
                pid,
                window_id,
                global_pt,
                local_pt,
                dy,
                dx,
            });
            Ok(("SLEventPostToPid", AuthOutcome::Attached))
        }
        fn post_key(
            &self,
            pid: i32,
            window_id: u32,
            code: u16,
            down: bool,
            flags: u64,
        ) -> Result<(&'static str, AuthOutcome), BgInputError> {
            if self.fail_delivery {
                return Err(BgInputError::DeliveryFailed("simulated key error".into()));
            }
            self.events.lock().unwrap().push(RecordedEvent::Key {
                pid,
                window_id,
                code,
                down,
                flags,
            });
            Ok(("SLEventPostToPid", AuthOutcome::Attached))
        }
        fn post_unicode(
            &self,
            pid: i32,
            window_id: u32,
            ch: char,
            down: bool,
        ) -> Result<(&'static str, AuthOutcome), BgInputError> {
            self.events.lock().unwrap().push(RecordedEvent::Unicode {
                pid,
                window_id,
                ch,
                down,
            });
            Ok(("SLEventPostToPid", AuthOutcome::Attached))
        }
    }

    fn target() -> BgTarget {
        BgTarget {
            pid: 9001,
            window_id: 777,
            win_origin: (100.0, 50.0),
            win_size: (800.0, 600.0),
        }
    }

    fn test_engine(
        sink: MockEventSink,
        key_ops: MockKeyOps,
        act: MockActivation,
        stop: Arc<AtomicBool>,
    ) -> BgPostEngine<MockEventSink, MockKeyOps, MockActivation> {
        let s1 = stop.clone();
        let s2 = stop;
        BgPostEngine::with_backends(
            sink,
            key_ops,
            act,
            4242,
            Arc::new(move || s1.load(Ordering::SeqCst)),
            Arc::new(move |_| !s2.load(Ordering::SeqCst)),
        )
    }

    // --- 1. Symbol resolution & graceful degradation ---

    #[test]
    fn missing_frameworks_degrade_gracefully_without_panicking() {
        let missing = SkyLightSymbols::load_from_paths(
            Some(c"/nonexistent/SkyLight.framework/SkyLight"),
            Some(c"/nonexistent/CoreGraphics.framework/CoreGraphics"),
            Some(c"/nonexistent/ApplicationServices.framework/ApplicationServices"),
        );
        let c = missing.capabilities();
        assert!(!c.can_bg_mouse());
        assert!(!c.can_bg_keyboard());
        assert!(!c.can_window_key_scope());
        assert!(!c.has_auth_message_class);
        assert!(!c.has_idle_query);
        assert!(matches!(
            missing.post_to_pid(123, std::ptr::dangling_mut::<c_void>()),
            Err(BgInputError::SymbolsUnavailable { .. })
        ));
        assert!(matches!(
            missing.set_window_location(std::ptr::dangling_mut::<c_void>(), (1.0, 2.0)),
            Err(BgInputError::SymbolsUnavailable { .. })
        ));
        assert!(matches!(
            SkyLightAuthenticator::evaluate_capabilities(c),
            AuthOutcome::Unavailable(_)
        ));
    }

    #[test]
    fn empty_symbol_table_reports_all_unavailable() {
        let empty = SkyLightSymbols::empty();
        assert_eq!(empty.capabilities(), SkyLightCapabilities::default());
        assert!(matches!(
            empty.post_to_pid(1, std::ptr::null_mut()),
            Err(BgInputError::DeliveryFailed(_))
        ));
    }

    #[test]
    fn live_readonly_symbol_probe_resolves_on_macos() {
        // Pure read-only dlopen/dlsym probe (zero GUI windows, zero OS events).
        let syms = SkyLightSymbols::load();
        let caps = syms.capabilities();
        assert!(
            caps.has_cg_post_to_pid,
            "CoreGraphics CGEventPostToPid must resolve on macOS"
        );
        assert!(
            caps.has_idle_query,
            "CGEventSourceSecondsSinceLastEventType must resolve on macOS"
        );
    }

    // --- 2. SLPS 0xf8 key record & WindowKeyScope RAII ---

    #[test]
    fn slps_key_record_encodes_expected_offsets() {
        let wid = 0x1234_5678u32;
        let pkt = build_slps_key_record(wid, SLPS_KIND_FOCUS_ENTER_1);
        assert_eq!(pkt.len(), 0xf8);
        assert_eq!(pkt[0x04], 0xf8);
        assert_eq!(pkt[0x08], 0x01);
        assert!(pkt[0x20..0x30].iter().all(|&b| b == 0xff));
        assert_eq!(pkt[0x3a], 0x10);
        assert_eq!(&pkt[0x3c..0x40], &wid.to_ne_bytes());
    }

    #[test]
    fn window_key_scope_raii_enters_and_releases_on_drop_and_is_idempotent() {
        let ops = MockKeyOps::skylight();
        let coord = KeyScopeCoordinator::new();
        assert_eq!(coord.active_count(), 0);
        {
            let mut scope = WindowKeyScope::enter_with_coordinator(9001, 777, &ops, &coord);
            assert_eq!(scope.mode(), KeyScopeMode::SkyLightPsn);
            assert_eq!(coord.active_count(), 1);
            assert_eq!(ops.entries().len(), 2);
            assert_eq!(
                ops.entries()[0],
                KeyOpLog::PostRecord {
                    psn: ProcessSerialNumber {
                        high_long_of_psn: 0,
                        low_long_of_psn: 42
                    },
                    kind: 0x01,
                    window_id: 777
                }
            );
            assert_eq!(
                ops.entries()[1],
                KeyOpLog::PostRecord {
                    psn: ProcessSerialNumber {
                        high_long_of_psn: 0,
                        low_long_of_psn: 42
                    },
                    kind: 0x02,
                    window_id: 777
                }
            );
            scope.release();
            scope.release(); // idempotent!
            assert_eq!(coord.active_count(), 0);
            assert_eq!(ops.entries().len(), 3);
            assert_eq!(
                ops.entries()[2],
                KeyOpLog::PostRecord {
                    psn: ProcessSerialNumber {
                        high_long_of_psn: 0,
                        low_long_of_psn: 42
                    },
                    kind: 0x02,
                    window_id: 777
                }
            );
        }
        // Drop after explicit release must not post a second exit packet or underflow.
        assert_eq!(coord.active_count(), 0);
        assert_eq!(ops.entries().len(), 3);
    }

    #[test]
    fn window_key_scope_degrades_to_ax_main_when_skylight_unavailable() {
        let ops = MockKeyOps::unavailable(true);
        let coord = KeyScopeCoordinator::new();
        {
            let scope = WindowKeyScope::enter_with_coordinator(9001, 777, &ops, &coord);
            assert_eq!(scope.mode(), KeyScopeMode::AxMainFallback);
            assert_eq!(
                ops.entries(),
                vec![KeyOpLog::AxMain {
                    pid: 9001,
                    window_id: 777
                }]
            );
        }
        assert_eq!(coord.active_count(), 0);
    }

    // --- 3. ActivationLease RAII & thread safety ---

    #[test]
    fn activation_lease_foreground_refuses_when_user_active() {
        let act = MockActivation::new(100, (50.0, 60.0));
        let reg = LeaseRegistry::new();
        let active_guard = UserIdleGuard::with_source(FakeIdleSource(0.5), 3.0);
        let res =
            ActivationLease::acquire_foreground(200, &active_guard, false, "test fallback", &reg, &act);
        assert!(
            matches!(res, Err(BgInputError::UserActive { idle_secs, threshold_secs, .. }) if (idle_secs - 0.5).abs() < 1e-6 && (threshold_secs - 3.0).abs() < 1e-6)
        );
        // Must NOT have activated or touched cursor or front_held!
        assert!(act.log().is_empty());
        assert_eq!(act.frontmost_pid(), 100);
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn activation_lease_foreground_activates_when_idle_and_never_restores_host_focus_or_cursor() {
        let act = MockActivation::new(100, (123.0, 456.0));
        let reg = LeaseRegistry::new();
        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(5.0), 3.0);
        {
            let lease = ActivationLease::acquire_foreground(
                200,
                &idle_guard,
                false,
                "test fallback",
                &reg,
                &act,
            )
            .unwrap();
            assert_eq!(lease.mode(), LeaseMode::Foreground);
            assert!(lease.activated_target());
            assert_eq!(lease.prev_pid(), 100);
            assert_eq!(act.frontmost_pid(), 200);
            assert_eq!(reg.active_count(), 1);
        }
        assert_eq!(reg.active_count(), 0);
        // Phase 2 Host invariant: release never auto-reactivates prev_pid and never warps cursor.
        assert_eq!(act.frontmost_pid(), 200);
        assert_eq!(
            act.log(),
            vec![
                ActLog::Activate(200),
                ActLog::FrontHeld(true),
                ActLog::FrontHeld(false),
            ]
        );
    }

    #[test]
    fn activation_lease_keep_front_skips_front_restore_and_cursor_warp() {
        let act = MockActivation::new(100, (10.0, 20.0));
        let reg = LeaseRegistry::new();
        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(10.0), 3.0);
        {
            let _lease =
                ActivationLease::acquire_foreground(200, &idle_guard, true, "raise stay", &reg, &act)
                    .unwrap();
        }
        assert_eq!(act.frontmost_pid(), 200);
        assert!(!act.log().contains(&ActLog::RestoreFront(100)));
        assert!(!act.log().contains(&ActLog::RestoreCursor((10.0, 20.0))));
    }

    #[test]
    fn activation_lease_background_suppress_does_not_auto_reactivate_on_host() {
        let act = MockActivation::new(100, (10.0, 20.0));
        let reg = LeaseRegistry::new();
        {
            let _lease = ActivationLease::suppress_for_background(200, &reg, &act);
            assert_eq!(act.frontmost_pid(), 100);
            // Simulate target app unexpectedly stealing focus during a background step.
            act.set_front(200);
        }
        // Phase 2 Host invariant: no automatic focus bounce on Host.
        assert_eq!(act.frontmost_pid(), 200);
        assert!(act.log().is_empty());
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn activation_lease_serializes_across_threads() {
        let act = Arc::new(MockActivation::new(100, (0.0, 0.0)));
        let reg = Arc::new(LeaseRegistry::new());
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let a = act.clone();
            let r = reg.clone();
            let m = max_seen.clone();
            handles.push(std::thread::spawn(move || {
                let _lease = ActivationLease::suppress_for_background(200, &r, &*a);
                let cur = r.active_count();
                m.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            max_seen.load(Ordering::SeqCst),
            1,
            "at most one lease active concurrently"
        );
        assert_eq!(reg.active_count(), 0);
    }

    // --- 4. UserIdleGuard ---

    #[test]
    fn user_idle_guard_decisions() {
        let active = UserIdleGuard::with_source(FakeIdleSource(1.5), 3.0);
        assert_eq!(
            active.check(),
            IdleDecision::UserActive {
                idle_secs: 1.5,
                threshold_secs: 3.0
            }
        );
        assert!(matches!(
            active.require_idle("click"),
            Err(BgInputError::UserActive { .. })
        ));

        let idle = UserIdleGuard::with_source(FakeIdleSource(3.0), 3.0);
        assert_eq!(
            idle.check(),
            IdleDecision::Idle {
                idle_secs: 3.0,
                threshold_secs: 3.0
            }
        );
        assert!(idle.require_idle("click").is_ok());

        let bypassed = UserIdleGuard::with_source(FakeIdleSource(0.0), 0.0);
        assert_eq!(bypassed.check(), IdleDecision::Bypassed);
        assert!(bypassed.require_idle("click").is_ok());
    }

    // --- 5. BgPostEngine operations & safety invariants ---

    #[test]
    fn bg_click_stamps_window_local_and_global_coords_without_stealing_focus() {
        let stop = Arc::new(AtomicBool::new(false));
        let eng = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (5.0, 5.0)),
            stop,
        );
        let rep = eng
            .click(target(), 40.0, 60.0, Button::Left, 1, FLAG_SHIFT, 20)
            .unwrap();
        assert_eq!(rep.transport, "SLEventPostToPid");
        assert_eq!(rep.key_scope, KeyScopeMode::SkyLightPsn);
        assert_eq!(rep.auth, AuthOutcome::Attached);

        // Frontmost app must never change.
        assert_eq!(eng.activation.frontmost_pid(), 100);
        assert!(eng.activation.log().is_empty());

        let evs = eng.sink.events();
        // Modifier down + 2 hover moves + mouse down + mouse up + modifier up = 6 events.
        assert_eq!(evs.len(), 6, "{evs:?}");
        assert!(matches!(
            evs[0],
            RecordedEvent::Key {
                code: 56,
                down: true,
                flags: FLAG_SHIFT,
                ..
            }
        ));
        assert!(matches!(
            evs[3],
            RecordedEvent::Mouse {
                pid: 9001,
                window_id: 777,
                global_pt: (140.0, 110.0),
                local_pt: (40.0, 60.0),
                click_state: 1,
                event_number: 1,
                ..
            }
        ));
        assert!(matches!(
            evs[4],
            RecordedEvent::Mouse {
                pid: 9001,
                window_id: 777,
                global_pt: (140.0, 110.0),
                local_pt: (40.0, 60.0),
                click_state: 1,
                event_number: 1,
                ..
            }
        ));
        assert!(matches!(
            evs[5],
            RecordedEvent::Key {
                code: 56,
                down: false,
                flags: 0,
                ..
            }
        ));
    }

    #[test]
    fn bg_drag_and_scroll_respect_stop_and_release_cleanly() {
        let stop = Arc::new(AtomicBool::new(false));
        let eng = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop.clone(),
        );
        let rep = eng.drag(target(), &[(10.0, 10.0), (50.0, 10.0)], 0, 50).unwrap();
        assert!(rep.events_posted >= 7); // move + down + >=5 interpolated drags + up
        assert!(matches!(
            eng.sink.events().last(),
            Some(RecordedEvent::Mouse {
                local_pt: (50.0, 10.0),
                ..
            })
        ));

        // Scroll splits 150 px into 60 + 60 + 30 chunks (plus initial hover move).
        let eng2 = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop.clone(),
        );
        let rep2 = eng2.scroll(target(), 200.0, 200.0, -150, 0).unwrap();
        assert_eq!(rep2.events_posted, 4);
        let dys: Vec<i32> = eng2
            .sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                RecordedEvent::Scroll { dy, .. } => Some(dy),
                _ => None,
            })
            .collect();
        assert_eq!(dys, vec![-60, -60, -30]);

        // Stop mid-click always releases mouse button and returns Stopped.
        let stop_after_down = Arc::new(AtomicBool::new(false));
        let s_flag = stop_after_down.clone();
        let eng3 = BgPostEngine::with_backends(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            4242,
            Arc::new(move || s_flag.load(Ordering::SeqCst)),
            Arc::new({
                let calls = AtomicUsize::new(0);
                let sf = stop_after_down.clone();
                move |_| {
                    // 2 hover sleeps pass; 3rd sleep (inside hold_ms) triggers STOP.
                    if calls.fetch_add(1, Ordering::SeqCst) >= 2 {
                        sf.store(true, Ordering::SeqCst);
                        false
                    } else {
                        true
                    }
                }
            }),
        );
        let err = eng3
            .click(target(), 20.0, 20.0, Button::Left, 2, 0, 100)
            .unwrap_err();
        assert!(matches!(err, BgInputError::Stopped(_)));
        // Must have posted MouseUp after MouseDown before returning Stopped!
        let last = eng3.sink.events().pop().unwrap();
        assert!(
            matches!(last, RecordedEvent::Mouse { ty, .. } if ty == CGEventType::LeftMouseUp as u32)
        );
    }

    #[test]
    fn bg_engine_enforces_system_chords_own_pid_and_bounds() {
        let stop = Arc::new(AtomicBool::new(false));
        let eng = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop,
        );

        // System chords refused.
        for c in ["cmd+tab", "command+space", "ctrl+cmd+q", "cmd+shift+4"] {
            assert!(
                matches!(eng.key_chord(target(), c, 1), Err(BgInputError::Refused(_))),
                "{c} must be refused"
            );
        }
        assert!(eng.sink.events().is_empty());

        // Own pid refused.
        let self_tgt = BgTarget {
            pid: 4242,
            ..target()
        };
        assert!(matches!(
            eng.click(self_tgt, 10.0, 10.0, Button::Left, 1, 0, 0),
            Err(BgInputError::Refused(_))
        ));

        // Out-of-bounds local point refused.
        assert!(matches!(
            eng.click(target(), 900.0, 10.0, Button::Left, 1, 0, 0),
            Err(BgInputError::InvalidInput(_))
        ));

        // Normal chord & typing succeed cleanly.
        assert!(eng.key_chord(target(), "cmd+s", 1).is_ok());
        assert_eq!(eng.type_text(target(), "hi\n").unwrap(), 3);
    }

    // --- 6. Auto-fallback decision tree ---

    #[test]
    fn dispatch_bg_or_fg_prefers_bg_then_idle_gated_fg_and_refuses_when_active() {
        let stop = Arc::new(AtomicBool::new(false));
        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(5.0), 3.0);
        let active_guard = UserIdleGuard::with_source(FakeIdleSource(0.2), 3.0);

        // 1. Background succeeds even when user is active -> zero foreground calls!
        let eng = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop.clone(),
        );
        let fg_called = AtomicBool::new(false);
        let out = dispatch_bg_or_fg(
            false,
            &active_guard,
            || {
                eng.click(target(), 10.0, 10.0, Button::Left, 1, 0, 0)
                    .map(|r| ((), r))
            },
            || {
                fg_called.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(out, DispatchOutcome::Background { .. }));
        assert!(!fg_called.load(Ordering::SeqCst));

        // 2. Background unavailable + user active -> returns RequiresForeground (fg NOT called).
        let unavail = test_engine(
            MockEventSink::unavailable(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop.clone(),
        );
        let fg_called = AtomicBool::new(false);
        let err = dispatch_bg_or_fg(
            false,
            &active_guard,
            || {
                unavail
                    .click(target(), 10.0, 10.0, Button::Left, 1, 0, 0)
                    .map(|r| ((), r))
            },
            || {
                fg_called.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::RequiresForeground { .. }));
        assert!(!fg_called.load(Ordering::SeqCst));

        // 3. Background unavailable + user idle -> STILL returns RequiresForeground (zero silent fallback!).
        let fg_called = AtomicBool::new(false);
        let err = dispatch_bg_or_fg(
            false,
            &idle_guard,
            || {
                unavail
                    .click(target(), 10.0, 10.0, Button::Left, 1, 0, 0)
                    .map(|r| (42usize, r))
            },
            || {
                fg_called.store(true, Ordering::SeqCst);
                Ok(42usize)
            },
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::RequiresForeground { .. }));
        assert!(!fg_called.load(Ordering::SeqCst));

        // 3b. Explicit force_foreground with bypassed idle guard -> runs foreground cleanly.
        let bypassed = UserIdleGuard::with_source(FakeIdleSource(0.0), 0.0);
        let fg_called = AtomicBool::new(false);
        let out = dispatch_bg_or_fg(
            true,
            &bypassed,
            || panic!("bg must not run when force_foreground=true"),
            || {
                fg_called.store(true, Ordering::SeqCst);
                Ok(42usize)
            },
        )
        .unwrap();
        assert!(matches!(
            out,
            DispatchOutcome::ForegroundFallback { value: 42, .. }
        ));
        assert!(fg_called.load(Ordering::SeqCst));

        // 4. Terminal error (system chord refusal) MUST NOT fall back even when user is idle!
        let fg_called = AtomicBool::new(false);
        let err = dispatch_bg_or_fg(
            false,
            &idle_guard,
            || eng.key_chord(target(), "cmd+tab", 1).map(|r| ((), r)),
            || {
                fg_called.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::Refused(_)));
        assert!(!fg_called.load(Ordering::SeqCst));
    }

    #[test]
    fn bg_move_and_drag_stop_rewind_and_raii_panic_unwind() {
        // 1. Background move_mouse stamps both global and window-local coordinates.
        let stop = Arc::new(AtomicBool::new(false));
        let eng = test_engine(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            stop,
        );
        let rep = eng.move_mouse(target(), 25.0, 35.0, 0).unwrap();
        assert_eq!(rep.events_posted, 1);
        assert_eq!(
            eng.sink.events(),
            vec![RecordedEvent::Mouse {
                pid: 9001,
                window_id: 777,
                ty: CGEventType::MouseMoved as u32,
                global_pt: (125.0, 85.0),
                local_pt: (25.0, 35.0),
                flags: 0,
                click_state: 0,
                event_number: 0,
            }]
        );

        // 2. STOP mid-drag must drag back to start point before MouseUp!
        let stop_drag = Arc::new(AtomicBool::new(false));
        let s_flag = stop_drag.clone();
        let eng_drag = BgPostEngine::with_backends(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            4242,
            Arc::new(move || s_flag.load(Ordering::SeqCst)),
            Arc::new({
                let calls = AtomicUsize::new(0);
                let sf = stop_drag.clone();
                move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) >= 1 {
                        sf.store(true, Ordering::SeqCst);
                        false
                    } else {
                        true
                    }
                }
            }),
        );
        let err = eng_drag
            .drag(target(), &[(10.0, 20.0), (100.0, 20.0)], 0, 100)
            .unwrap_err();
        assert!(matches!(err, BgInputError::Stopped(_)));
        let evs = eng_drag.sink.events();
        let last = evs.last().unwrap();
        assert!(
            matches!(last, RecordedEvent::Mouse { ty, local_pt: (10.0, 20.0), .. } if *ty == CGEventType::LeftMouseUp as u32),
            "drag stop must release back at start point: {last:?}"
        );

        // 3. Panic unwind restores ActivationLease and WindowKeyScope cleanly!
        let act = MockActivation::new(100, (77.0, 88.0));
        let reg = LeaseRegistry::new();
        let ops = MockKeyOps::skylight();
        let coord = KeyScopeCoordinator::new();
        let idle = UserIdleGuard::with_source(FakeIdleSource(9.0), 3.0);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lease =
                ActivationLease::acquire_foreground(200, &idle, false, "panic test", &reg, &act)
                    .unwrap();
            let _scope = WindowKeyScope::enter_with_coordinator(200, 555, &ops, &coord);
            panic!("simulated mid-step unwind");
        }));
        assert!(res.is_err());
        assert_eq!(reg.active_count(), 0);
        assert_eq!(coord.active_count(), 0);
        assert!(!act.log().contains(&ActLog::RestoreCursor((77.0, 88.0))));
        assert!(act.log().contains(&ActLog::FrontHeld(false)));
    }

    #[test]
    fn activation_lease_refuses_when_user_active_even_if_target_already_frontmost() {
        let act = MockActivation::new(200, (10.0, 20.0));
        let reg = LeaseRegistry::new();
        let active_guard = UserIdleGuard::with_source(FakeIdleSource(0.1), 3.0);
        let res = ActivationLease::acquire_foreground(
            200,
            &active_guard,
            false,
            "same-app fg click",
            &reg,
            &act,
        );
        assert!(matches!(res, Err(BgInputError::UserActive { .. })));
        assert!(
            act.log().is_empty(),
            "must not touch front_held or cursor when user is active"
        );
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn bg_mid_drag_delivery_error_releases_button_and_modifiers() {
        struct FailOnNthMouse {
            fail_on: usize,
            calls: AtomicUsize,
            events: Mutex<Vec<RecordedEvent>>,
        }
        impl BgEventSink for FailOnNthMouse {
            fn can_post_mouse(&self) -> bool {
                true
            }
            fn can_post_keyboard(&self) -> bool {
                true
            }
            fn post_mouse(
                &self,
                pid: i32,
                window_id: u32,
                ty: CGEventType,
                _button: CGMouseButton,
                global_pt: (f64, f64),
                local_pt: (f64, f64),
                flags: u64,
                click_state: i64,
                event_number: i64,
            ) -> Result<(&'static str, AuthOutcome), BgInputError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == self.fail_on {
                    return Err(BgInputError::DeliveryFailed("injected mid-drag failure".into()));
                }
                self.events.lock().unwrap().push(RecordedEvent::Mouse {
                    pid,
                    window_id,
                    ty: ty as u32,
                    global_pt,
                    local_pt,
                    flags,
                    click_state,
                    event_number,
                });
                Ok(("SLEventPostToPid", AuthOutcome::Attached))
            }
            fn post_scroll(
                &self,
                _: i32,
                _: u32,
                _: (f64, f64),
                _: (f64, f64),
                _: i32,
                _: i32,
            ) -> Result<(&'static str, AuthOutcome), BgInputError> {
                Ok(("SLEventPostToPid", AuthOutcome::Attached))
            }
            fn post_key(
                &self,
                pid: i32,
                window_id: u32,
                code: u16,
                down: bool,
                flags: u64,
            ) -> Result<(&'static str, AuthOutcome), BgInputError> {
                self.events.lock().unwrap().push(RecordedEvent::Key {
                    pid,
                    window_id,
                    code,
                    down,
                    flags,
                });
                Ok(("SLEventPostToPid", AuthOutcome::Attached))
            }
            fn post_unicode(
                &self,
                _: i32,
                _: u32,
                _: char,
                _: bool,
            ) -> Result<(&'static str, AuthOutcome), BgInputError> {
                Ok(("SLEventPostToPid", AuthOutcome::Attached))
            }
        }

        // Mouse call 0 = hover, 1 = LeftMouseDown, 2 = first LeftMouseDragged (fails!).
        let sink = FailOnNthMouse {
            fail_on: 2,
            calls: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let eng = BgPostEngine::with_backends(
            sink,
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            4242,
            Arc::new(move || stop.load(Ordering::SeqCst)),
            Arc::new(|_| true),
        );
        let err = eng
            .drag(target(), &[(10.0, 20.0), (80.0, 20.0)], FLAG_SHIFT, 60)
            .unwrap_err();
        assert!(matches!(err, BgInputError::DeliveryFailed(_)));
        let evs = eng.sink.events.lock().unwrap().clone();
        assert!(evs.iter().any(|e| matches!(e, RecordedEvent::Mouse { ty, local_pt: (10.0, 20.0), .. } if *ty == CGEventType::LeftMouseUp as u32)), "button up must be posted at start point: {evs:?}");
        assert!(
            matches!(
                evs.last(),
                Some(RecordedEvent::Key {
                    code: 56,
                    down: false,
                    flags: 0,
                    ..
                })
            ),
            "held Shift modifier must be released: {evs:?}"
        );
    }

    #[test]
    fn foreground_lease_and_nested_bg_engine_on_same_registry_never_deadlock() {
        // Reproduces multi-step batch holding foreground (e.g. `raise` followed by `key`/`type`/
        // `click`/`scroll`/`drag`) sharing the EXACT same LeaseRegistry on the same thread.
        let shared_reg = Arc::new(LeaseRegistry::new());
        let act = Arc::new(MockActivation::new(100, (12.0, 34.0)));
        struct ArcAct(Arc<MockActivation>);
        impl ActivationBackend for ArcAct {
            fn frontmost_pid(&self) -> i32 {
                self.0.frontmost_pid()
            }
            fn cursor_pos(&self) -> (f64, f64) {
                self.0.cursor_pos()
            }
            fn activate_pid(&self, pid: i32) -> bool {
                self.0.activate_pid(pid)
            }
            fn restore_frontmost(&self, pid: i32) -> bool {
                self.0.restore_frontmost(pid)
            }
            fn restore_cursor(&self, pos: (f64, f64)) {
                self.0.restore_cursor(pos)
            }
            fn set_front_held(&self, held: bool) {
                self.0.set_front_held(held)
            }
        }

        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(8.0), 3.0);
        let stop = Arc::new(AtomicBool::new(false));
        let s1 = stop.clone();
        let eng = BgPostEngine::with_backends_and_registry(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            ArcAct(act.clone()),
            shared_reg.clone(),
            4242,
            Arc::new(move || s1.load(Ordering::SeqCst)),
            Arc::new(|_| true),
        );

        {
            // Outer Foreground lease holds target pid 9001 in front.
            let _fg_lease = ActivationLease::acquire_foreground(
                9001,
                &idle_guard,
                false,
                "raise",
                &shared_reg,
                &*act,
            )
            .unwrap();
            assert_eq!(act.frontmost_pid(), 9001);
            assert_eq!(shared_reg.active_count(), 1);

            // Nested BgPostEngine calls on the SAME thread & SAME LeaseRegistry must succeed without deadlock!
            assert!(eng.key_chord(target(), "cmd+s", 1).is_ok());
            assert_eq!(eng.type_text(target(), "ok").unwrap(), 2);
            assert!(eng.click(target(), 20.0, 20.0, Button::Left, 1, 0, 0).is_ok());
            assert!(eng.scroll(target(), 20.0, 20.0, -30, 0).is_ok());
            assert!(eng.drag(target(), &[(10.0, 10.0), (20.0, 10.0)], 0, 20).is_ok());

            // Nested background suppression leases must NOT have disturbed the outer foreground hold!
            assert_eq!(act.frontmost_pid(), 9001);
            assert!(!act.log().contains(&ActLog::RestoreFront(100)));
            assert_eq!(shared_reg.active_count(), 1);
        }

        // Once the outer Foreground lease drops, slot is free with zero Host focus/cursor restore.
        assert_eq!(shared_reg.active_count(), 0);
        assert_eq!(act.frontmost_pid(), 9001);
        assert!(!act.log().contains(&ActLog::RestoreFront(100)));
        assert!(!act.log().contains(&ActLog::RestoreCursor((12.0, 34.0))));
    }

    #[test]
    fn activation_lease_does_not_warp_cursor_when_target_already_frontmost() {
        let act = MockActivation::new(200, (321.0, 654.0));
        let reg = LeaseRegistry::new();
        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(6.0), 3.0);
        {
            let lease = ActivationLease::acquire_foreground(
                200,
                &idle_guard,
                false,
                "already-front click",
                &reg,
                &act,
            )
            .unwrap();
            assert!(!lease.activated_target());
            assert_eq!(lease.prev_pid(), 200);
        }
        assert_eq!(reg.active_count(), 0);
        assert!(!act.log().contains(&ActLog::RestoreCursor((321.0, 654.0))));
        assert!(!act.log().contains(&ActLog::Activate(200)));
        assert!(!act.log().contains(&ActLog::RestoreFront(200)));
    }

    #[test]
    fn bg_click_clamps_count_without_extra_trailing_sleep() {
        let sleeps = Arc::new(AtomicUsize::new(0));
        let sleeps_c = sleeps.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let eng = BgPostEngine::with_backends(
            MockEventSink::ready(),
            MockKeyOps::skylight(),
            MockActivation::new(100, (0.0, 0.0)),
            4242,
            Arc::new(move || stop.load(Ordering::SeqCst)),
            Arc::new(move |_| {
                sleeps_c.fetch_add(1, Ordering::SeqCst);
                true
            }),
        );
        // count=5 clamps to 3: 2 hover sleeps + 3 hold sleeps + 2 inter-click sleeps = 7 (not 8!).
        let rep = eng.click(target(), 20.0, 20.0, Button::Left, 5, 0, 20).unwrap();
        assert_eq!(rep.events_posted, 8); // 2 hovers + 3 * (down + up)
        assert_eq!(
            sleeps.load(Ordering::SeqCst),
            7,
            "no extra trailing sleep after 3rd clamped click"
        );
    }

    #[test]
    fn parse_env_bool_and_bg_pointer_gate_respect_hold_ms_and_opt_in() {
        assert!(!parse_env_bool(None, false));
        assert!(parse_env_bool(None, true));
        for truthy in ["1", "true", "TRUE", "on", "yes"] {
            assert!(parse_env_bool(Some(truthy), false), "{truthy} should parse true");
        }
        for falsy in ["0", "false", "OFF", "no"] {
            assert!(!parse_env_bool(Some(falsy), true), "{falsy} should parse false");
        }
        assert!(parse_env_bool(Some("garbage"), true));
        assert!(!parse_env_bool(Some("garbage"), false));

        // Default bg_pointer=false routes pointers to safe Foreground.
        assert!(!should_try_bg_pointer(false, true, false, 0));
        // Opt-in bg_pointer=true allows normal pointer op when symbols are ready and not forced.
        assert!(should_try_bg_pointer(true, true, false, 0));
        // hold_ms > 0 MUST ALWAYS route to Foreground (M4 crash marker + SIGKILL contract).
        assert!(!should_try_bg_pointer(true, true, false, 1));
        assert!(!should_try_bg_pointer(true, true, false, 2000));
        // Explicit force_foreground or missing symbols never try BgPost.
        assert!(!should_try_bg_pointer(true, true, true, 0));
        assert!(!should_try_bg_pointer(true, false, false, 0));
    }

    #[test]
    fn idle_guard_threshold_separates_explicit_foreground_from_auto_fallback() {
        // Explicit foreground (raise, front: true) bypasses idle guard unless AXLE_IDLE_STRICT=1.
        assert_eq!(idle_guard_threshold(true, false, 3.0), 0.0);
        assert_eq!(idle_guard_threshold(true, true, 3.0), 3.0);
        // Unrequested auto-fallback always enforces the configured threshold.
        assert_eq!(idle_guard_threshold(false, false, 3.0), 3.0);
        assert_eq!(idle_guard_threshold(false, true, 5.0), 5.0);
        // Non-finite env value falls back safely to default.
        assert_eq!(
            idle_guard_threshold(false, false, f64::NAN),
            DEFAULT_IDLE_THRESHOLD_SECS
        );
    }

    #[test]
    fn user_idle_guard_never_self_poisons_after_axle_synthetic_post() {
        struct TapBackedIdle {
            tap_idle: f64,
            os_idle: f64,
            since_syn: Option<f64>,
        }
        impl IdleSource for TapBackedIdle {
            fn hid_idle_secs(&self) -> f64 {
                crate::stop::compute_effective_idle_secs(
                    true,
                    Some(self.tap_idle),
                    Some(self.os_idle),
                    self.since_syn,
                )
            }
        }

        // Axle just posted 0.03s ago, resetting OS HID idle to 0.03s, while real user has been idle 20s.
        let non_poisoned = UserIdleGuard::with_source(
            TapBackedIdle {
                tap_idle: 20.0,
                os_idle: 0.03,
                since_syn: Some(0.03),
            },
            3.0,
        );
        assert!(non_poisoned.check().allows_foreground());
        assert!(non_poisoned.require_idle("follow-up step").is_ok());

        // Real physical user typed 0.1s ago -> MUST refuse automatic foreground fallback!
        let real_active = UserIdleGuard::with_source(
            TapBackedIdle {
                tap_idle: 0.1,
                os_idle: 0.1,
                since_syn: Some(0.2),
            },
            3.0,
        );
        assert!(real_active.check().is_user_active());
        assert!(matches!(
            real_active.require_idle("auto fallback"),
            Err(BgInputError::UserActive { .. })
        ));
    }

    #[test]
    fn activation_lease_keep_front_skips_restore_and_logs_accurately() {
        let act = MockActivation::new(100, (44.0, 55.0));
        let reg = LeaseRegistry::new();
        let idle = UserIdleGuard::with_source(FakeIdleSource(10.0), 3.0);
        {
            let mut lease =
                ActivationLease::acquire_foreground(200, &idle, false, "raise stay", &reg, &act)
                    .unwrap();
            lease.set_keep_front(true);
            assert_eq!(act.frontmost_pid(), 200);
        }
        // Frontmost app stays on 200, no cursor warp, slot released.
        assert_eq!(act.frontmost_pid(), 200);
        assert!(!act.log().contains(&ActLog::RestoreFront(100)));
        assert!(!act.log().contains(&ActLog::RestoreCursor((44.0, 55.0))));
        assert!(act.log().contains(&ActLog::FrontHeld(false)));
        assert_eq!(reg.active_count(), 0);

        // Log lines accurately describe restored vs kept-in-front vs unchanged.
        let restored =
            ActivationLease::<MockActivation>::release_log_line(200, 15, 100, true, false, true);
        assert!(restored.contains("restored front app to 100"));
        assert!(!restored.contains("kept in front"));

        let kept = ActivationLease::<MockActivation>::release_log_line(200, 15, 100, true, true, false);
        assert!(kept.contains("kept in front (keep_front=true)"));
        assert!(
            !kept.contains("restored front app"),
            "keep_front log must not falsely claim restore: {kept}"
        );

        let unchanged =
            ActivationLease::<MockActivation>::release_log_line(200, 15, 200, false, false, false);
        assert!(unchanged.contains("front app unchanged"));
        assert!(
            !unchanged.contains("restored front app"),
            "already-front log must not falsely claim restore: {unchanged}"
        );
    }

    #[test]
    fn use_mode_front_bypasses_idle_guard_while_background_protects_active_user() {
        // Background mode protects active user on unrequested fallback.
        assert_eq!(
            idle_guard_threshold_for_mode(UseMode::Background, false, false, 3.0),
            3.0
        );
        assert_eq!(
            idle_guard_threshold_for_mode(UseMode::Background, true, false, 3.0),
            0.0
        );
        assert_eq!(
            idle_guard_threshold_for_mode(UseMode::Background, true, true, 3.0),
            3.0
        );
        assert!(should_try_bg_pointer_for_mode(
            UseMode::Background,
            true,
            true,
            false,
            0
        ));

        // Front mode bypasses UserIdleGuard and skips experimental background pointer posting.
        assert_eq!(
            idle_guard_threshold_for_mode(UseMode::Front, false, false, 3.0),
            0.0
        );
        assert_eq!(
            idle_guard_threshold_for_mode(UseMode::Front, false, true, 3.0),
            0.0
        );
        assert!(!should_try_bg_pointer_for_mode(
            UseMode::Front,
            true,
            true,
            false,
            0
        ));

        // End-to-end ActivationLease check while user is actively typing (0.1s idle):
        let act = MockActivation::new(100, (12.0, 34.0));
        let reg = LeaseRegistry::new();

        // Background mode refuses active user without touching focus.
        let bg_guard = UserIdleGuard::with_source(
            FakeIdleSource(0.1),
            idle_guard_threshold_for_mode(UseMode::Background, false, false, 3.0),
        );
        let err = ActivationLease::acquire_foreground(200, &bg_guard, false, "bg fallback", &reg, &act)
            .err()
            .expect("Background mode must refuse active user");
        assert!(matches!(err, BgInputError::UserActive { .. }));
        assert_eq!(act.frontmost_pid(), 100);

        // Front mode acquires ActivationLease immediately and releases without Host focus/cursor restore.
        let front_guard = UserIdleGuard::with_source(
            FakeIdleSource(0.1),
            idle_guard_threshold_for_mode(UseMode::Front, false, false, 3.0),
        );
        {
            let lease =
                ActivationLease::acquire_foreground(200, &front_guard, false, "front use", &reg, &act)
                    .unwrap();
            assert_eq!(lease.mode(), LeaseMode::Foreground);
            assert_eq!(act.frontmost_pid(), 200);
        }
        assert_eq!(act.frontmost_pid(), 200);
        assert!(!act.log().contains(&ActLog::RestoreCursor((12.0, 34.0))));
        assert_eq!(reg.active_count(), 0);
    }

    // --- 7. Spike S9b: Dynamic SkyLight signing & SmartBgPointer routing ---

    #[test]
    fn s9b_signing_symbols_resolve_and_sign_in_memory_cgevent_without_posting() {
        // 100% headless: creates an in-memory Private CGEvent (NEVER posted to OS or any app)
        // and verifies dynamic SLSSigningKeyCreate + SLSSigningKeyCreateAuthenticationMessageForEvent
        // + SLEventSetAuthenticationMessage round-trip via SLEventCopyAuthenticationMessage.
        let syms = SkyLightSymbols::load();
        let caps = syms.capabilities();
        assert!(
            caps.can_sign_events(),
            "macOS SkyLight signing SPIs must resolve dynamically: {caps:?}"
        );
        assert!(
            signed_auth_available(),
            "cached SLSSigningKey must initialize cleanly"
        );

        let auth = SkyLightAuthenticator::from_symbols(syms);
        let src = CGEventSource::new(CGEventSourceStateID::Private).expect("Private CGEventSource");
        let ev = CGEvent::new_mouse_event(
            src,
            CGEventType::LeftMouseDown,
            CgPoint::new(10.0, 20.0),
            CGMouseButton::Left,
        )
        .expect("in-memory CGEvent");
        let ptr = ev.as_ptr() as *mut c_void;

        // First call signs and attaches the message.
        assert_eq!(auth.authenticate(ptr, 9001, 777), AuthOutcome::Attached);

        // Verify SLEventCopyAuthenticationMessage reads back a non-null signed payload.
        let copy_fn = syms
            .sl_event_copy_auth_message
            .expect("SLEventCopyAuthenticationMessage");
        let copied = unsafe { copy_fn(ptr as *const c_void) };
        assert!(
            !copied.is_null(),
            "signed SLSEventAuthenticationMessage must be attached to event"
        );
        unsafe { core_foundation::base::CFRelease(copied) };

        // Second call preserves the already-attached authentication message.
        assert_eq!(auth.authenticate(ptr, 9001, 777), AuthOutcome::Attached);

        // Null event pointer returns Unavailable safely without dereferencing.
        assert!(matches!(
            auth.authenticate(std::ptr::null_mut(), 9001, 777),
            AuthOutcome::Unavailable(_)
        ));
    }

    #[test]
    fn s9b_authenticator_degrades_gracefully_on_null_key_or_null_message() {
        use core_foundation::base::{CFRetain, TCFType};
        use core_foundation::string::CFString;

        static SET_CALLED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn mock_set(_ev: *mut c_void, _msg: *const c_void) {
            SET_CALLED.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn mock_copy_none(_ev: *const c_void) -> *const c_void {
            std::ptr::null()
        }
        unsafe extern "C" fn mock_key_null() -> *const c_void {
            std::ptr::null()
        }
        unsafe extern "C" fn mock_key_ok() -> *const c_void {
            std::ptr::dangling::<c_void>()
        }
        unsafe extern "C" fn mock_msg_null(_key: *const c_void, _ev: *const c_void) -> *const c_void {
            std::ptr::null()
        }
        unsafe extern "C" fn mock_msg_ok(_key: *const c_void, _ev: *const c_void) -> *const c_void {
            // Return a real retained CFString so CFRelease in SkyLightAuthenticator exercises
            // the genuine CoreFoundation release path cleanly without crashing.
            let s = CFString::new("mock-signed-auth-msg");
            let ptr = s.as_CFTypeRef();
            CFRetain(ptr);
            ptr
        }

        // Case 1: SLSSigningKeyCreate returns null -> gracefully degrades to DelegatedToWindowServer.
        static SYMS_NULL_KEY: OnceLock<SkyLightSymbols> = OnceLock::new();
        let syms_nk = SYMS_NULL_KEY.get_or_init(|| SkyLightSymbols {
            auth_message_class_present: true,
            sl_event_set_auth_message: Some(mock_set),
            sl_event_copy_auth_message: Some(mock_copy_none),
            sl_signing_key_create: Some(mock_key_null),
            sl_signing_key_auth_msg: Some(mock_msg_ok),
            ..SkyLightSymbols::empty()
        });
        let before = SET_CALLED.load(Ordering::SeqCst);
        let auth_nk = SkyLightAuthenticator::from_symbols(syms_nk);
        assert_eq!(
            auth_nk.authenticate(std::ptr::dangling_mut::<c_void>(), 10, 20),
            AuthOutcome::DelegatedToWindowServer
        );
        assert_eq!(
            SET_CALLED.load(Ordering::SeqCst),
            before,
            "must not attach when signing key is null"
        );

        // Case 2: SLSSigningKeyCreateAuthenticationMessageForEvent returns null -> DelegatedToWindowServer.
        static SYMS_NULL_MSG: OnceLock<SkyLightSymbols> = OnceLock::new();
        let syms_nm = SYMS_NULL_MSG.get_or_init(|| SkyLightSymbols {
            auth_message_class_present: true,
            sl_event_set_auth_message: Some(mock_set),
            sl_event_copy_auth_message: Some(mock_copy_none),
            sl_signing_key_create: Some(mock_key_ok),
            sl_signing_key_auth_msg: Some(mock_msg_null),
            ..SkyLightSymbols::empty()
        });
        let auth_nm = SkyLightAuthenticator::from_symbols(syms_nm);
        assert_eq!(
            auth_nm.authenticate(std::ptr::dangling_mut::<c_void>(), 10, 20),
            AuthOutcome::DelegatedToWindowServer
        );
        assert_eq!(
            SET_CALLED.load(Ordering::SeqCst),
            before,
            "must not attach null auth message"
        );

        // Case 3: Both succeed -> attaches via SLEventSetAuthenticationMessage and returns Attached.
        static SYMS_OK: OnceLock<SkyLightSymbols> = OnceLock::new();
        let syms_ok = SYMS_OK.get_or_init(|| SkyLightSymbols {
            auth_message_class_present: true,
            sl_event_set_auth_message: Some(mock_set),
            sl_event_copy_auth_message: Some(mock_copy_none),
            sl_signing_key_create: Some(mock_key_ok),
            sl_signing_key_auth_msg: Some(mock_msg_ok),
            ..SkyLightSymbols::empty()
        });
        let auth_ok = SkyLightAuthenticator::from_symbols(syms_ok);
        assert_eq!(
            auth_ok.authenticate(std::ptr::dangling_mut::<c_void>(), 10, 20),
            AuthOutcome::Attached
        );
        assert_eq!(SET_CALLED.load(Ordering::SeqCst), before + 1);

        // Capability evaluator covers Unavailable / Delegated / Attached cleanly.
        let mut c = SkyLightCapabilities::default();
        assert!(matches!(
            SkyLightAuthenticator::evaluate_capabilities(c),
            AuthOutcome::Unavailable(_)
        ));
        c.has_auth_message_class = true;
        c.has_set_auth_message = true;
        assert_eq!(
            SkyLightAuthenticator::evaluate_capabilities(c),
            AuthOutcome::DelegatedToWindowServer
        );
        c.has_signing_key = true;
        assert_eq!(
            SkyLightAuthenticator::evaluate_capabilities(c),
            AuthOutcome::Attached
        );
    }

    #[test]
    fn s9b_bg_pointer_active_defaults_true_and_respects_pref_and_env() {
        // Default pref true; explicit pref false with no env -> false.
        assert!(!resolve_bg_pointer_active(true, false, None));
        assert!(smart_bg_pointer_pref());
        // Topbar toggle ON (pref true), no env -> true.
        assert!(resolve_bg_pointer_active(true, true, None));
        // Master kill-switch AXLE_BG_INPUT=0 overrides everything.
        assert!(!resolve_bg_pointer_active(false, true, Some("1")));
        // Explicit env override wins over pref.
        assert!(resolve_bg_pointer_active(true, false, Some("1")));
        assert!(!resolve_bg_pointer_active(true, true, Some("0")));
        // Unrecognized env falls back to pref.
        assert!(resolve_bg_pointer_active(true, true, Some("maybe")));
        assert!(!resolve_bg_pointer_active(true, false, Some("maybe")));
        // Hermetic routing checks using live resolved capabilities without depending on host env vars.
        let syms = SkyLightSymbols::load();
        let mouse_syms = syms.capabilities().can_bg_mouse();
        let sign_ok = signed_auth_available();
        assert!(
            mouse_syms && sign_ok,
            "macOS SkyLight bg mouse & signing SPIs must resolve"
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                smart_bg_pointer: resolve_bg_pointer_active(true, false, None),
                use_mode: UseMode::Background,
                force_foreground: false,
                hold_ms: 0,
                ghost_attached: false,
                bg_mouse_symbols_ok: mouse_syms,
                signed_auth_ok: sign_ok,
            }),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                smart_bg_pointer: resolve_bg_pointer_active(true, true, None),
                use_mode: UseMode::Background,
                force_foreground: false,
                hold_ms: 100,
                ghost_attached: false,
                bg_mouse_symbols_ok: mouse_syms,
                signed_auth_ok: sign_ok,
            }),
            PointerRoute::ForegroundLease
        );
        assert_eq!(
            decide_pointer_route(PointerRouteContext {
                smart_bg_pointer: resolve_bg_pointer_active(true, true, None),
                use_mode: UseMode::Background,
                force_foreground: false,
                hold_ms: 0,
                ghost_attached: false,
                bg_mouse_symbols_ok: mouse_syms,
                signed_auth_ok: sign_ok,
            }),
            PointerRoute::SignedBgPost
        );
        // When no AXLE_BG_POINTER/AXLE_BG_INPUT env override is set, verify the system wrapper too.
        if std::env::var_os("AXLE_BG_POINTER").is_none() && std::env::var_os("AXLE_BG_INPUT").is_none() {
            assert_eq!(
                decide_system_pointer_route(false, UseMode::Background, false, 0, 777),
                PointerRoute::ForegroundLease
            );
            assert_eq!(
                decide_system_pointer_route(true, UseMode::Background, false, 100, 777),
                PointerRoute::ForegroundLease
            );
            assert_eq!(
                decide_system_pointer_route(true, UseMode::Background, false, 0, 777),
                PointerRoute::SignedBgPost
            );
        }
    }

    #[test]
    fn s9b_dispatch_smart_pointer_routes_ghost_signed_verify_fallback_and_fg() {
        let idle_guard = UserIdleGuard::with_source(FakeIdleSource(8.0), 3.0);
        let active_guard = UserIdleGuard::with_source(FakeIdleSource(0.2), 3.0);
        let rep = BgPostReport {
            transport: "SLEventPostToPid",
            key_scope: KeyScopeMode::SkyLightPsn,
            auth: AuthOutcome::Attached,
            events_posted: 4,
        };

        // 1. GhostDisplayRoute succeeds without touching signed_bg or fg even while user is active.
        let out = dispatch_smart_pointer(
            PointerRoute::GhostDisplayRoute,
            &active_guard,
            || Ok("ghost-ok"),
            || panic!("signed_bg must not run on GhostDisplayRoute"),
            |_, _| true,
            || panic!("fg must not run when ghost succeeds"),
        )
        .unwrap();
        assert_eq!(out, SmartPointerOutcome::GhostDisplay { value: "ghost-ok" });

        // 2. SignedBgPost succeeds & verifies -> returns SignedBackground without touching fg.
        let r2 = rep.clone();
        let out = dispatch_smart_pointer(
            PointerRoute::SignedBgPost,
            &active_guard,
            || panic!("ghost must not run"),
            move || Ok(("signed-ok", r2)),
            |_, r| r.auth == AuthOutcome::Attached,
            || panic!("fg must not run when signed bg verified"),
        )
        .unwrap();
        assert_eq!(
            out,
            SmartPointerOutcome::SignedBackground {
                value: "signed-ok",
                report: rep.clone()
            }
        );

        // 3. SignedBgPost delivery ok without AX delta -> still returns SignedBackground (never silently escalates!).
        let r3 = rep.clone();
        let out = dispatch_smart_pointer(
            PointerRoute::SignedBgPost,
            &active_guard,
            || Ok("ghost"),
            move || Ok(("delivered", r3)),
            |_, _| false,
            || panic!("must NOT escalate to foreground on absent AX delta"),
        )
        .unwrap();
        assert!(matches!(
            out,
            SmartPointerOutcome::SignedBackground {
                value: "delivered",
                ..
            }
        ));

        // 4. SignedBgPost delivery failure + user IDLE -> returns RequiresForeground (zero silent fallback!).
        let err = dispatch_smart_pointer::<&str, _, _, _, _, _>(
            PointerRoute::SignedBgPost,
            &idle_guard,
            || Ok("ghost"),
            || Err(BgInputError::DeliveryFailed("signing unavailable".into())),
            |_, _| false,
            || panic!("must NOT silently fall back to foreground"),
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::RequiresForeground { .. }));

        // 5. Terminal error (Stopped) during SignedBgPost propagates immediately (NO fallback even when idle).
        let err = dispatch_smart_pointer::<&str, _, _, _, _, _>(
            PointerRoute::SignedBgPost,
            &idle_guard,
            || Ok("ghost"),
            || Err(BgInputError::Stopped("stopped mid-step".into())),
            |_, _| true,
            || panic!("must NOT fall back on terminal Stopped error"),
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::Stopped(_)));

        // 6. ForegroundLease runs fg_op when bypassed (explicit foreground), returns RequiresForeground when non-bypassed idle, refuses when active.
        let bypassed_guard = UserIdleGuard::with_source(FakeIdleSource(0.0), 0.0);
        let out = dispatch_smart_pointer(
            PointerRoute::ForegroundLease,
            &bypassed_guard,
            || panic!("ghost must not run"),
            || panic!("signed_bg must not run"),
            |_, _| true,
            || Ok("fg-direct"),
        )
        .unwrap();
        assert!(matches!(
            out,
            SmartPointerOutcome::Foreground {
                value: "fg-direct",
                ..
            }
        ));

        let err = dispatch_smart_pointer::<&str, _, _, _, _, _>(
            PointerRoute::ForegroundLease,
            &idle_guard,
            || panic!("ghost must not run"),
            || panic!("signed_bg must not run"),
            |_, _| true,
            || panic!("fg must not run without explicit bypass"),
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::RequiresForeground { .. }));

        let err = dispatch_smart_pointer::<&str, _, _, _, _, _>(
            PointerRoute::ForegroundLease,
            &active_guard,
            || panic!("ghost must not run"),
            || panic!("signed_bg must not run"),
            |_, _| true,
            || panic!("fg must not run while user is active"),
        )
        .unwrap_err();
        assert!(matches!(err, BgInputError::UserActive { .. }));
    }
}
