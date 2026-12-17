//! Runtime `dlopen`/`dlsym` SkyLight symbol table and `SLSEventAuthenticationMessage` signing.

use std::ffi::{c_char, c_void, CStr};
use std::sync::OnceLock;

use axle_core::execution::BackgroundBackend;
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::number::CFNumber;
use core_graphics::geometry::CGPoint as CgPoint;
use objc2::runtime::AnyClass;

use super::route::{bg_input_enabled, bg_pointer_enabled};
use super::BgInputError;
use crate::logf;

// ---------- constants ----------

const SKYLIGHT_FRAMEWORK: &CStr = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
const COREGRAPHICS_FRAMEWORK: &CStr = c"/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics";
const APPSERVICES_FRAMEWORK: &CStr =
    c"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices";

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
/// `kCGSAllSpacesMask` (`kCGSSpaceIncludesCurrent | kCGSSpaceIncludesOthers | kCGSSpaceIncludesUser`).
const SLS_ALL_SPACES_MASK: i32 = 7;

/// Carbon / SkyLight ProcessSerialNumber.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessSerialNumber {
    pub high_long_of_psn: u32,
    pub low_long_of_psn: u32,
}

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
pub type SlCopySpacesForWindowsFn =
    unsafe extern "C" fn(cid: i32, mask: i32, window_ids: *const c_void) -> *const c_void;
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
    pub sl_copy_spaces_for_windows: Option<SlCopySpacesForWindowsFn>,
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
    pub has_copy_spaces_for_windows: bool,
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
                "bg_input: symbols resolved (sl_post={} cg_post={} win_loc={} auth_cls={} sign={} slps_key={} spaces={} idle={})",
                c.has_sl_post_to_pid,
                c.has_cg_post_to_pid,
                c.has_set_window_location,
                c.has_auth_message_class,
                c.can_sign_events(),
                c.can_window_key_scope(),
                c.has_copy_spaces_for_windows,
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
            let sl_copy_spaces_for_windows: Option<SlCopySpacesForWindowsFn> = resolve_first_ptr(
                &[sl, cg],
                &[c"SLSCopySpacesForWindows", c"CGSCopySpacesForWindows"],
            )
            .map(|p| std::mem::transmute(p));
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
                sl_copy_spaces_for_windows,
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
            sl_copy_spaces_for_windows: None,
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
            has_copy_spaces_for_windows: self.sl_copy_spaces_for_windows.is_some(),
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

    /// Return how many macOS Spaces contain `window_id` across all space kinds, or `None` when
    /// SkyLight symbols are unavailable or return null (callers must fail open).
    pub fn window_space_count(&self, window_id: u32) -> Option<usize> {
        if window_id == 0 {
            return None;
        }
        let main_conn = self.sl_main_connection_id?;
        let copy_spaces = self.sl_copy_spaces_for_windows?;
        // SAFETY: `SLSMainConnectionID` takes no arguments and returns the process's connection ID
        // (or 0 when unavailable).
        let cid = unsafe { main_conn() };
        if cid == 0 {
            return None;
        }
        let ids = CFArray::from_CFTypes(&[CFNumber::from(i64::from(window_id))]);
        // SAFETY: `ids` is a valid CFArray of CFNumber for the duration of the call; the returned
        // CFArrayRef follows the Core Foundation Create Rule and is released via
        // `wrap_under_create_rule`.
        let raw = unsafe { copy_spaces(cid, SLS_ALL_SPACES_MASK, ids.as_concrete_TypeRef().cast()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a non-null CFTypeRef owned by this caller under the Create Rule.
        // Downcast safely so an unexpected return type from a future macOS SPI still releases and
        // fails open with `None`.
        let val = unsafe { CFType::wrap_under_create_rule(raw) };
        let arr = val.downcast::<CFArray>()?;
        usize::try_from(arr.len()).ok()
    }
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
