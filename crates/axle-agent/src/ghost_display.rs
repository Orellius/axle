//! `CGVirtualDisplay` ("Ghost Display") isolation infrastructure (decision 0006).
//!
//! Creates a named off-screen virtual display using safe runtime Objective-C class lookup
//! (`objc_getClass` on `CGVirtualDisplay`, `CGVirtualDisplayDescriptor`,
//! `CGVirtualDisplaySettings`, `CGVirtualDisplayMode`) with `respondsToSelector:` verification
//! so it compiles against standard macOS SDKs without private headers and returns a clean
//! `GhostError::Unsupported` if unavailable on any macOS version.
//!
//! Safety guarantees:
//! - Moving an app window onto a Ghost Display requires Accessibility + policy mode >= `Click`
//!   (hard-denied apps and `observe`-only apps are refused).
//! - Original `(display_id, frame)` is recorded before the first move and preserved on re-attach.
//! - Every attached window is restored BEFORE the virtual display is torn down, triggered on:
//!   1. Explicit `detach` / `destroy` RPCs,
//!   2. `axle stop` (`restore_all_on_stop`),
//!   3. RAII `Drop` of `GhostDisplayManager` / `LiveVirtualDisplay`,
//!   4. WindowServer `terminationHandler` notification.
//! - Display origin configuration uses `kCGConfigureForSession` (never permanent).

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axle_core::ocr_cache::{self, DisplayBounds, SavedWindowPlacement};
use axle_core::Rect;
use axle_proto::{
    GhostAttachedWindow, GhostDisplayAttachResult, GhostDisplayCreateParams, GhostDisplayDestroyResult,
    GhostDisplayDetachResult, GhostDisplayInfo, GhostDisplayStatusResult, GhostRestoredWindow,
};
use block2::RcBlock;
use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::string::CFStringRef;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{msg_send, sel};

use crate::ax::{self, class, AXError, AXUIElementRef, CGPoint, CGRect, CGSize};
use crate::logf;
use crate::ui::ns;

const DEFAULT_NAME: &str = "Axle Ghost Display";
const DEFAULT_WIDTH_PT: u32 = 1920;
const DEFAULT_HEIGHT_PT: u32 = 1080;
const DEFAULT_REFRESH_HZ: f64 = 60.0;
const TOP_MARGIN_PT: f64 = 24.0;
const MAX_GHOST_DISPLAYS: usize = 4;

const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;
/// `kCGConfigureForSession` (never persists across login sessions).
const CG_CONFIGURE_FOR_SESSION: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeRelease(mode: *const c_void);
    fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
    fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
    fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXValueCreate(ty: u32, ptr: *const c_void) -> CFTypeRef;
    fn AXUIElementSetAttributeValue(e: AXUIElementRef, a: CFStringRef, v: CFTypeRef) -> AXError;
}

extern "C" {
    fn objc_getClass(name: *const c_char) -> *const AnyClass;
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(obj: *mut c_void);
}

static NEXT_SERIAL: AtomicU32 = AtomicU32::new(1);

/// Errors from Ghost Display operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GhostError {
    /// Private `CGVirtualDisplay*` classes or selectors are absent on this macOS version.
    Unsupported(String),
    /// Invalid parameters or display limit reached.
    Invalid(String),
    /// Referenced Ghost Display or window was not found.
    NotFound(String),
    /// Runtime display creation or AX window movement failed.
    Failed(String),
}

impl std::fmt::Display for GhostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GhostError::Unsupported(m) => write!(f, "ghost display unsupported: {m}"),
            GhostError::Invalid(m) => write!(f, "{m}"),
            GhostError::NotFound(m) => write!(f, "{m}"),
            GhostError::Failed(m) => write!(f, "{m}"),
        }
    }
}

/// Verified runtime pointers to CoreGraphics' private `CGVirtualDisplay*` Objective-C classes.
#[derive(Clone, Copy)]
struct RuntimeClasses {
    display: &'static AnyClass,
    descriptor: &'static AnyClass,
    settings: &'static AnyClass,
    mode: &'static AnyClass,
}

fn lookup_class(name: &std::ffi::CStr) -> Option<&'static AnyClass> {
    let ptr = unsafe { objc_getClass(name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

/// Probe runtime availability of `CGVirtualDisplay` without instantiating any display.
fn probe_runtime_classes() -> Result<RuntimeClasses, GhostError> {
    let display = lookup_class(c"CGVirtualDisplay").ok_or_else(|| {
        GhostError::Unsupported("CGVirtualDisplay class not found in CoreGraphics".into())
    })?;
    let descriptor = lookup_class(c"CGVirtualDisplayDescriptor").ok_or_else(|| {
        GhostError::Unsupported("CGVirtualDisplayDescriptor class not found in CoreGraphics".into())
    })?;
    let settings = lookup_class(c"CGVirtualDisplaySettings").ok_or_else(|| {
        GhostError::Unsupported("CGVirtualDisplaySettings class not found in CoreGraphics".into())
    })?;
    let mode = lookup_class(c"CGVirtualDisplayMode").ok_or_else(|| {
        GhostError::Unsupported("CGVirtualDisplayMode class not found in CoreGraphics".into())
    })?;
    Ok(RuntimeClasses {
        display,
        descriptor,
        settings,
        mode,
    })
}

/// Check whether `CGVirtualDisplay` classes exist on this host macOS runtime (does not create
/// any display or touch the WindowServer).
pub fn is_runtime_supported() -> Result<(), String> {
    probe_runtime_classes().map(|_| ()).map_err(|e| e.to_string())
}

unsafe fn check_sel(obj: *mut AnyObject, s: Sel, label: &str) -> Result<(), GhostError> {
    let ok: bool = msg_send![obj, respondsToSelector: s];
    if ok {
        Ok(())
    } else {
        Err(GhostError::Unsupported(format!(
            "missing selector {label} on runtime object"
        )))
    }
}

/// Inspect the Objective-C encoding of argument `arg_idx` (2 = first explicit method arg)
/// so private CoreGraphics setters/initializers that vary between `unsigned int` (`I`) and
/// `NSUInteger` (`Q`) across macOS versions dispatch with the exact runtime ABI.
fn method_arg_is_u32(cls: &AnyClass, s: Sel, arg_idx: usize) -> bool {
    let Some(m) = cls.instance_method(s) else {
        return false;
    };
    m.argument_type(arg_idx)
        .is_some_and(|t| t.to_bytes().first() == Some(&b'I'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HiDpiArgKind {
    U32,
    Bool,
    SignedChar,
    I32,
    Usize,
    Unknown,
}

fn classify_hidpi_encoding(enc: &[u8]) -> HiDpiArgKind {
    match enc.first().copied() {
        Some(b'I') => HiDpiArgKind::U32,
        Some(b'B') => HiDpiArgKind::Bool,
        Some(b'c') => HiDpiArgKind::SignedChar,
        Some(b'i') => HiDpiArgKind::I32,
        Some(b'Q') | Some(b'q') => HiDpiArgKind::Usize,
        _ => HiDpiArgKind::Unknown,
    }
}

fn hidpi_arg_kind(cls: &AnyClass, s: Sel) -> HiDpiArgKind {
    let Some(m) = cls.instance_method(s) else {
        return HiDpiArgKind::Unknown;
    };
    m.argument_type(2)
        .map_or(HiDpiArgKind::Unknown, |t| classify_hidpi_encoding(t.to_bytes()))
}

// ---------- Backend abstraction (enables 100% headless unit testing) ----------

#[derive(Clone, Debug)]
pub struct CreateSpec {
    pub name: String,
    pub width_pt: u32,
    pub height_pt: u32,
    pub hi_dpi: bool,
    pub refresh_hz: f64,
}

impl CreateSpec {
    pub fn from_params(p: &GhostDisplayCreateParams) -> Self {
        let name = p
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_NAME)
            .chars()
            .take(64)
            .collect();
        CreateSpec {
            name,
            width_pt: p.width.unwrap_or(DEFAULT_WIDTH_PT).clamp(640, 3840),
            height_pt: p.height.unwrap_or(DEFAULT_HEIGHT_PT).clamp(480, 2160),
            hi_dpi: p.hi_dpi.unwrap_or(true),
            refresh_hz: p.refresh_hz.unwrap_or(DEFAULT_REFRESH_HZ).clamp(30.0, 120.0),
        }
    }

    pub fn scale(&self) -> f64 {
        if self.hi_dpi {
            2.0
        } else {
            1.0
        }
    }
}

/// Owned handle to a created virtual display (tears down on release/destroy).
pub trait DisplayHandle: Send {
    fn display_id(&self) -> u32;
    fn bounds(&self) -> Rect;
}

/// Platform backend for display creation, active-display queries, and AX window moves.
pub trait GhostBackend: Send {
    type Handle: DisplayHandle;

    fn is_supported(&self) -> Result<(), String>;
    fn active_displays(&self) -> Vec<DisplayBounds>;
    fn create_display(&self, spec: &CreateSpec, origin: (i32, i32)) -> Result<Self::Handle, GhostError>;
    fn destroy_display(&self, handle: Self::Handle);
    /// Move and optionally resize `(pid, window_id)` to `frame`. Returns `Ok(true)` if moved,
    /// `Ok(false)` if the window no longer exists.
    fn set_window_frame(
        &self,
        pid: i32,
        window_id: u32,
        frame: Rect,
        resize: bool,
    ) -> Result<bool, GhostError>;
    /// Notify downstream caches (e.g. incremental OCR) that `window_id` moved or changed displays.
    fn on_window_moved(&self, window_id: u32);
    /// Brief settle pause between restoring windows and tearing down a virtual display.
    fn pre_destroy_pause(&self);
}

// ---------- Real macOS CoreGraphics + AX backend ----------

struct LiveVirtualDisplay {
    display_id: u32,
    bounds: Rect,
    objc_display: *mut AnyObject,
    queue: *mut c_void,
}

unsafe impl Send for LiveVirtualDisplay {}

impl DisplayHandle for LiveVirtualDisplay {
    fn display_id(&self) -> u32 {
        self.display_id
    }
    fn bounds(&self) -> Rect {
        self.bounds
    }
}

impl Drop for LiveVirtualDisplay {
    fn drop(&mut self) {
        unsafe {
            if !self.objc_display.is_null() {
                let _: () = msg_send![self.objc_display, release];
                self.objc_display = null_mut();
            }
            if !self.queue.is_null() {
                dispatch_release(self.queue);
                self.queue = null_mut();
            }
        }
    }
}

struct RealGhostBackend;

impl RealGhostBackend {
    fn create_display_inner(
        &self,
        spec: &CreateSpec,
        origin: (i32, i32),
    ) -> Result<LiveVirtualDisplay, GhostError> {
        let classes = probe_runtime_classes()?;
        let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        let scale_u32 = if spec.hi_dpi { 2u32 } else { 1u32 };
        let max_px_w = spec.width_pt.saturating_mul(scale_u32);
        let max_px_h = spec.height_pt.saturating_mul(scale_u32);
        let size_mm = CGSize {
            width: spec.width_pt as f64 * 0.264583,
            height: spec.height_pt as f64 * 0.264583,
        };
        let q_label = CString::new(format!("com.orellius.axle.ghost.{serial}")).unwrap();

        unsafe {
            let queue = dispatch_queue_create(q_label.as_ptr(), null());
            if queue.is_null() {
                return Err(GhostError::Failed("dispatch_queue_create returned null".into()));
            }

            let desc: *mut AnyObject = msg_send![classes.descriptor, alloc];
            let desc: *mut AnyObject = msg_send![desc, init];
            if desc.is_null() {
                dispatch_release(queue);
                return Err(GhostError::Failed(
                    "CGVirtualDisplayDescriptor init returned null".into(),
                ));
            }

            let verify = check_sel(desc, sel!(setName:), "setName:")
                .and_then(|_| check_sel(desc, sel!(setMaxPixelsWide:), "setMaxPixelsWide:"))
                .and_then(|_| check_sel(desc, sel!(setMaxPixelsHigh:), "setMaxPixelsHigh:"))
                .and_then(|_| check_sel(desc, sel!(setSizeInMillimeters:), "setSizeInMillimeters:"))
                .and_then(|_| check_sel(desc, sel!(setQueue:), "setQueue:"));
            if let Err(e) = verify {
                let _: () = msg_send![desc, release];
                dispatch_release(queue);
                return Err(e);
            }

            let _: () = msg_send![desc, setName: ns(&spec.name)];
            if method_arg_is_u32(classes.descriptor, sel!(setMaxPixelsWide:), 2) {
                let _: () = msg_send![desc, setMaxPixelsWide: max_px_w];
                let _: () = msg_send![desc, setMaxPixelsHigh: max_px_h];
            } else {
                let _: () = msg_send![desc, setMaxPixelsWide: max_px_w as usize];
                let _: () = msg_send![desc, setMaxPixelsHigh: max_px_h as usize];
            }
            let _: () = msg_send![desc, setSizeInMillimeters: size_mm];
            let _: () = msg_send![desc, setQueue: queue as *mut AnyObject];
            if msg_send![desc, respondsToSelector: sel!(setVendorID:)] {
                let _: () = msg_send![desc, setVendorID: 0x4158u32];
            }
            if msg_send![desc, respondsToSelector: sel!(setProductID:)] {
                let _: () = msg_send![desc, setProductID: 0x4748u32];
            }
            if msg_send![desc, respondsToSelector: sel!(setSerialNum:)] {
                let _: () = msg_send![desc, setSerialNum: serial];
            }
            if msg_send![desc, respondsToSelector: sel!(setTerminationHandler:)] {
                let term = RcBlock::new(move |_disp: *mut AnyObject, _err: *mut AnyObject| {
                    // Run restoration off the termination callback thread so we never deadlock.
                    std::thread::spawn(|| {
                        let n = restore_all_on_stop("virtual display terminated");
                        if n > 0 {
                            logf!("ghost_display: termination handler restored {n} window(s)");
                        }
                    });
                });
                let _: () = msg_send![desc, setTerminationHandler: &*term];
            }

            let disp: *mut AnyObject = msg_send![classes.display, alloc];
            if !msg_send![disp, respondsToSelector: sel!(initWithDescriptor:)] {
                let _: () = msg_send![disp, release];
                let _: () = msg_send![desc, release];
                dispatch_release(queue);
                return Err(GhostError::Unsupported(
                    "CGVirtualDisplay lacks initWithDescriptor:".into(),
                ));
            }
            let disp: *mut AnyObject = msg_send![disp, initWithDescriptor: desc];
            let _: () = msg_send![desc, release];
            if disp.is_null() {
                dispatch_release(queue);
                return Err(GhostError::Failed(
                    "CGVirtualDisplay initWithDescriptor: returned nil".into(),
                ));
            }

            let check_disp = check_sel(disp, sel!(displayID), "displayID")
                .and_then(|_| check_sel(disp, sel!(applySettings:), "applySettings:"));
            if let Err(e) = check_disp {
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(e);
            }

            let mode: *mut AnyObject = msg_send![classes.mode, alloc];
            if mode.is_null() {
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(GhostError::Failed(
                    "CGVirtualDisplayMode alloc returned nil".into(),
                ));
            }
            if let Err(e) = check_sel(
                mode,
                sel!(initWithWidth:height:refreshRate:),
                "initWithWidth:height:refreshRate:",
            ) {
                let _: () = msg_send![mode, release];
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(e);
            }
            let mode: *mut AnyObject = if method_arg_is_u32(
                classes.mode,
                sel!(initWithWidth:height:refreshRate:),
                2,
            ) {
                msg_send![mode, initWithWidth: spec.width_pt, height: spec.height_pt, refreshRate: spec.refresh_hz]
            } else {
                msg_send![mode, initWithWidth: spec.width_pt as usize, height: spec.height_pt as usize, refreshRate: spec.refresh_hz]
            };
            let settings: *mut AnyObject = msg_send![classes.settings, alloc];
            let settings: *mut AnyObject = if settings.is_null() {
                null_mut()
            } else {
                msg_send![settings, init]
            };
            if mode.is_null() || settings.is_null() {
                if !mode.is_null() {
                    let _: () = msg_send![mode, release];
                }
                if !settings.is_null() {
                    let _: () = msg_send![settings, release];
                }
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(GhostError::Failed(
                    "CGVirtualDisplayMode/Settings init returned nil".into(),
                ));
            }

            if let Err(e) = check_sel(settings, sel!(setModes:), "setModes:") {
                let _: () = msg_send![mode, release];
                let _: () = msg_send![settings, release];
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(e);
            }

            let modes_arr: *mut AnyObject = msg_send![class(c"NSArray"), arrayWithObject: mode];
            let _: () = msg_send![settings, setModes: modes_arr];
            if msg_send![settings, respondsToSelector: sel!(setHiDPI:)] {
                match hidpi_arg_kind(classes.settings, sel!(setHiDPI:)) {
                    HiDpiArgKind::U32 => {
                        let _: () = msg_send![settings, setHiDPI: if spec.hi_dpi { 1u32 } else { 0u32 }];
                    }
                    HiDpiArgKind::Bool => {
                        let _: () = msg_send![settings, setHiDPI: spec.hi_dpi];
                    }
                    HiDpiArgKind::SignedChar => {
                        let _: () = msg_send![settings, setHiDPI: if spec.hi_dpi { 1i8 } else { 0i8 }];
                    }
                    HiDpiArgKind::I32 => {
                        let _: () = msg_send![settings, setHiDPI: if spec.hi_dpi { 1i32 } else { 0i32 }];
                    }
                    HiDpiArgKind::Usize => {
                        let _: () =
                            msg_send![settings, setHiDPI: if spec.hi_dpi { 1usize } else { 0usize }];
                    }
                    HiDpiArgKind::Unknown => {}
                }
            }
            let applied: bool = msg_send![disp, applySettings: settings];
            let _: () = msg_send![mode, release];
            let _: () = msg_send![settings, release];
            if !applied {
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(GhostError::Failed(
                    "CGVirtualDisplay applySettings: returned NO".into(),
                ));
            }

            let display_id: u32 = msg_send![disp, displayID];
            if display_id == 0 {
                let _: () = msg_send![disp, release];
                dispatch_release(queue);
                return Err(GhostError::Failed("CGVirtualDisplay returned displayID 0".into()));
            }

            // Position the display cleanly outside all physical monitors (session-scoped).
            if let Err(msg) = configure_display_origin(display_id, origin.0, origin.1) {
                logf!("ghost_display: origin placement warning for display {display_id}: {msg}");
            }

            // Read back the actual bounds assigned by WindowServer.
            let b = CGDisplayBounds(display_id);
            let bounds = if b.size.width > 0.0 && b.size.height > 0.0 {
                Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height)
            } else {
                Rect::new(
                    origin.0 as f64,
                    origin.1 as f64,
                    spec.width_pt as f64,
                    spec.height_pt as f64,
                )
            };

            logf!(
                "ghost_display: created {:?} display_id={} bounds=({:.0},{:.0} {:.0}x{:.0}) hi_dpi={}",
                spec.name,
                display_id,
                bounds.x,
                bounds.y,
                bounds.w,
                bounds.h,
                spec.hi_dpi
            );
            Ok(LiveVirtualDisplay {
                display_id,
                bounds,
                objc_display: disp,
                queue,
            })
        }
    }
}

fn query_cg_displays() -> Vec<DisplayBounds> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 || count == 0 {
        return vec![];
    }
    let main_id = unsafe { CGMainDisplayID() };
    let mut out = Vec::with_capacity(count as usize);
    for &id in &ids[..(count as usize).min(ids.len())] {
        let b = unsafe { CGDisplayBounds(id) };
        let scale = unsafe {
            let mode = CGDisplayCopyDisplayMode(id);
            if mode.is_null() {
                1.0
            } else {
                let pw = CGDisplayModeGetPixelWidth(mode) as f64;
                let w = CGDisplayModeGetWidth(mode).max(1) as f64;
                CGDisplayModeRelease(mode);
                (pw / w).clamp(1.0, 4.0)
            }
        };
        out.push(DisplayBounds {
            display_id: id,
            frame: Rect::new(b.origin.x, b.origin.y, b.size.width, b.size.height),
            scale,
            is_main: id == main_id,
        });
    }
    out
}

fn configure_display_origin(display_id: u32, x: i32, y: i32) -> Result<(), String> {
    unsafe {
        let mut cfg: *mut c_void = null_mut();
        let err = CGBeginDisplayConfiguration(&mut cfg);
        if err != 0 || cfg.is_null() {
            return Err(format!("CGBeginDisplayConfiguration failed ({err})"));
        }
        let err = CGConfigureDisplayOrigin(cfg, display_id, x, y);
        if err != 0 {
            CGCancelDisplayConfiguration(cfg);
            return Err(format!("CGConfigureDisplayOrigin failed ({err})"));
        }
        let err = CGCompleteDisplayConfiguration(cfg, CG_CONFIGURE_FOR_SESSION);
        if err != 0 {
            CGCancelDisplayConfiguration(cfg);
            return Err(format!("CGCompleteDisplayConfiguration failed ({err})"));
        }
        Ok(())
    }
}

fn set_ax_point(win: AXUIElementRef, x: f64, y: f64) -> AXError {
    let pt = CGPoint { x, y };
    unsafe {
        let v = AXValueCreate(AX_VALUE_CGPOINT, &pt as *const _ as *const c_void);
        if v.is_null() {
            return -25200;
        }
        let err = AXUIElementSetAttributeValue(win, ax::cfs("AXPosition").as_concrete_TypeRef(), v);
        CFRelease(v);
        err
    }
}

fn set_ax_size(win: AXUIElementRef, w: f64, h: f64) -> AXError {
    let sz = CGSize { width: w, height: h };
    unsafe {
        let v = AXValueCreate(AX_VALUE_CGSIZE, &sz as *const _ as *const c_void);
        if v.is_null() {
            return -25200;
        }
        let err = AXUIElementSetAttributeValue(win, ax::cfs("AXSize").as_concrete_TypeRef(), v);
        CFRelease(v);
        err
    }
}

impl GhostBackend for RealGhostBackend {
    type Handle = LiveVirtualDisplay;

    fn is_supported(&self) -> Result<(), String> {
        is_runtime_supported()
    }

    fn active_displays(&self) -> Vec<DisplayBounds> {
        query_cg_displays()
    }

    fn create_display(
        &self,
        spec: &CreateSpec,
        origin: (i32, i32),
    ) -> Result<LiveVirtualDisplay, GhostError> {
        objc2::rc::autoreleasepool(|_| self.create_display_inner(spec, origin))
    }

    fn destroy_display(&self, handle: LiveVirtualDisplay) {
        let did = handle.display_id;
        drop(handle);
        logf!("ghost_display: destroyed display_id={did}");
    }

    fn set_window_frame(
        &self,
        pid: i32,
        window_id: u32,
        frame: Rect,
        resize: bool,
    ) -> Result<bool, GhostError> {
        let app = ax::app_element(pid);
        let Some(win) = ax::children_of(app.0, "AXWindows")
            .into_iter()
            .find(|w| ax::window_id(w) == window_id)
        else {
            return Ok(false);
        };
        if !ax::alive(win.0) {
            return Ok(false);
        }
        // Standard macOS AX cross-display move: set position, set size (if needed), then re-set
        // position so backing-scale transitions cannot clamp the window back onto the old monitor.
        let err_pos = set_ax_point(win.0, frame.x, frame.y);
        if resize {
            let _ = set_ax_size(win.0, frame.w, frame.h);
            let _ = set_ax_point(win.0, frame.x, frame.y);
        }
        if err_pos != 0 {
            return Err(GhostError::Failed(format!(
                "AXPosition set failed for window {window_id} (AXError {err_pos})"
            )));
        }
        Ok(true)
    }

    fn on_window_moved(&self, window_id: u32) {
        crate::incremental_ocr::invalidate(window_id);
        crate::stream_watch::stop_watching(window_id);
    }

    fn pre_destroy_pause(&self) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------- Generic Manager (with guaranteed RAII Drop restoration) ----------

struct DisplayRecord<H: DisplayHandle> {
    spec: CreateSpec,
    handle: H,
}

#[derive(Clone, Debug)]
struct AttachedRecord {
    app_name: String,
    saved: SavedWindowPlacement,
}

impl AttachedRecord {
    fn to_proto(&self) -> GhostAttachedWindow {
        GhostAttachedWindow {
            window_id: self.saved.window_id,
            pid: self.saved.pid,
            app_name: self.app_name.clone(),
            original_display_id: self.saved.original_display_id,
            original_frame: self.saved.original_frame,
            ghost_display_id: self.saved.ghost_display_id,
            attached_frame: self.saved.ghost_frame,
        }
    }
}

/// Manages active Ghost Displays and attached windows with deterministic restoration on
/// `detach`, `destroy`, `restore_all_and_destroy_all`, and `Drop`.
pub struct GhostDisplayManager<B: GhostBackend> {
    backend: B,
    displays: HashMap<u32, DisplayRecord<B::Handle>>,
    attached: HashMap<u32, AttachedRecord>,
}

impl<B: GhostBackend> GhostDisplayManager<B> {
    pub fn new(backend: B) -> Self {
        GhostDisplayManager {
            backend,
            displays: HashMap::new(),
            attached: HashMap::new(),
        }
    }

    fn physical_displays(&self) -> Vec<DisplayBounds> {
        self.backend
            .active_displays()
            .into_iter()
            .filter(|d| !self.displays.contains_key(&d.display_id))
            .collect()
    }

    fn display_info(&self, did: u32) -> Option<GhostDisplayInfo> {
        let rec = self.displays.get(&did)?;
        let attached_windows = self
            .attached
            .values()
            .filter(|a| a.saved.ghost_display_id == did)
            .map(AttachedRecord::to_proto)
            .collect();
        Some(GhostDisplayInfo {
            display_id: rec.handle.display_id(),
            name: rec.spec.name.clone(),
            bounds: rec.handle.bounds(),
            scale: rec.spec.scale(),
            hi_dpi: rec.spec.hi_dpi,
            refresh_hz: rec.spec.refresh_hz,
            attached_windows,
        })
    }

    pub fn create(&mut self, params: &GhostDisplayCreateParams) -> Result<GhostDisplayInfo, GhostError> {
        if self.displays.len() >= MAX_GHOST_DISPLAYS {
            return Err(GhostError::Invalid(format!(
                "maximum of {MAX_GHOST_DISPLAYS} active ghost displays reached; destroy one first"
            )));
        }
        let spec = CreateSpec::from_params(params);
        let all_displays = self.backend.active_displays();
        let origin = ocr_cache::compute_ghost_display_origin(
            &all_displays,
            spec.width_pt as f64,
            spec.height_pt as f64,
        );
        let handle = self.backend.create_display(&spec, origin)?;
        let did = handle.display_id();
        self.displays.insert(did, DisplayRecord { spec, handle });
        Ok(self.display_info(did).unwrap())
    }

    /// Attach `(pid, window_id, app_name, current_frame)` onto `display_id` (or the sole/first
    /// active ghost display if `display_id` is `None`).
    pub fn attach_window(
        &mut self,
        pid: i32,
        window_id: u32,
        app_name: String,
        current_frame: Rect,
        display_id: Option<u32>,
    ) -> Result<GhostDisplayAttachResult, GhostError> {
        if window_id == 0 {
            return Err(GhostError::Invalid("window has no CGWindowID".into()));
        }
        let target_did = match display_id {
            Some(id) => {
                if !self.displays.contains_key(&id) {
                    return Err(GhostError::NotFound(format!("ghost display {id} does not exist")));
                }
                id
            }
            None => match self.displays.len() {
                0 => {
                    return Err(GhostError::NotFound(
                        "no active ghost display; call ghost_display.create first".into(),
                    ))
                }
                1 => *self.displays.keys().next().unwrap(),
                n => {
                    return Err(GhostError::Invalid(format!(
                        "{n} ghost displays active; specify display_id"
                    )))
                }
            },
        };

        let ghost_bounds = self.displays[&target_did].handle.bounds();
        // Preserve the true original (display_id, frame) if this window is already attached.
        let (orig_display_id, orig_frame) = match self.attached.get(&window_id) {
            Some(existing) => (existing.saved.original_display_id, existing.saved.original_frame),
            None => {
                let physical = self.physical_displays();
                let od = ocr_cache::find_display_for_rect(&physical, current_frame).unwrap_or(0);
                (od, current_frame)
            }
        };

        let target_frame =
            ocr_cache::compute_attached_window_frame(orig_frame, ghost_bounds, TOP_MARGIN_PT);
        let needs_resize = (target_frame.w - current_frame.w).abs() > 1.0
            || (target_frame.h - current_frame.h).abs() > 1.0;
        let moved = self
            .backend
            .set_window_frame(pid, window_id, target_frame, needs_resize)?;
        if !moved {
            return Err(GhostError::NotFound(format!(
                "window {window_id} disappeared before attach"
            )));
        }
        self.backend.on_window_moved(window_id);

        let rec = AttachedRecord {
            app_name,
            saved: SavedWindowPlacement {
                window_id,
                pid,
                original_display_id: orig_display_id,
                original_frame: orig_frame,
                ghost_display_id: target_did,
                ghost_frame: target_frame,
            },
        };
        let attached = rec.to_proto();
        self.attached.insert(window_id, rec);
        let display = self.display_info(target_did).unwrap();
        Ok(GhostDisplayAttachResult { attached, display })
    }

    /// Restore a single attached window back to its original display/frame (safely clamped if
    /// the original monitor was unplugged).
    pub fn detach_window(&mut self, window_id: u32) -> Result<GhostRestoredWindow, GhostError> {
        let rec = self.attached.remove(&window_id).ok_or_else(|| {
            GhostError::NotFound(format!("window {window_id} is not attached to any ghost display"))
        })?;
        let physical = self.physical_displays();
        let restored_frame = ocr_cache::compute_restored_window_frame(&rec.saved, &physical);
        let needs_resize = (restored_frame.w - rec.saved.ghost_frame.w).abs() > 1.0
            || (restored_frame.h - rec.saved.ghost_frame.h).abs() > 1.0;
        let moved = self
            .backend
            .set_window_frame(rec.saved.pid, rec.saved.window_id, restored_frame, needs_resize)
            .unwrap_or(false);
        self.backend.on_window_moved(window_id);
        Ok(GhostRestoredWindow {
            window_id,
            pid: rec.saved.pid,
            restored_frame,
            moved,
        })
    }

    /// Restore all currently attached windows.
    pub fn detach_all(&mut self) -> Vec<GhostRestoredWindow> {
        let mut ids: Vec<u32> = self.attached.keys().copied().collect();
        ids.sort_unstable();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Ok(r) = self.detach_window(id) {
                out.push(r);
            }
        }
        out
    }

    /// Deterministically return the first attached window (lowest `CGWindowID`), if any.
    #[allow(dead_code)]
    pub fn first_attached_window(&self) -> Option<GhostAttachedWindow> {
        self.attached
            .keys()
            .min()
            .and_then(|id| self.attached.get(id))
            .map(AttachedRecord::to_proto)
    }

    /// Deterministically return the `CGWindowID` of the first attached window, if any.
    #[allow(dead_code)]
    pub fn first_attached_window_id(&self) -> Option<u32> {
        self.attached.keys().min().copied()
    }

    /// Attach `(pid, window_id, app_name, current_frame)` onto the first active Ghost Display,
    /// lazily creating a default Ghost Display if none exists yet.
    #[allow(dead_code)]
    pub fn attach_or_create_window(
        &mut self,
        pid: i32,
        window_id: u32,
        app_name: String,
        current_frame: Rect,
    ) -> Result<GhostDisplayAttachResult, GhostError> {
        let target_did = match self.displays.keys().min().copied() {
            Some(id) => id,
            None => self.create(&GhostDisplayCreateParams::default())?.display_id,
        };
        self.attach_window(pid, window_id, app_name, current_frame, Some(target_did))
    }

    /// Destroy one Ghost Display (or all if `display_id` is `None` and `all == true`), ALWAYS
    /// restoring every attached window BEFORE tearing down the virtual display.
    pub fn destroy(
        &mut self,
        display_id: Option<u32>,
        all: bool,
    ) -> Result<GhostDisplayDestroyResult, GhostError> {
        let target_ids: Vec<u32> = if all {
            let mut ids: Vec<u32> = self.displays.keys().copied().collect();
            ids.sort_unstable();
            ids
        } else {
            match display_id {
                Some(id) => {
                    if !self.displays.contains_key(&id) {
                        return Err(GhostError::NotFound(format!("ghost display {id} does not exist")));
                    }
                    vec![id]
                }
                None => match self.displays.len() {
                    0 => vec![],
                    1 => vec![*self.displays.keys().next().unwrap()],
                    n => {
                        return Err(GhostError::Invalid(format!(
                            "{n} ghost displays active; pass display_id or all=true"
                        )))
                    }
                },
            }
        };

        // CRITICAL ORDER: restore every attached window on the target display(s) BEFORE releasing
        // the CGVirtualDisplay object!
        let mut restored_windows = Vec::new();
        for &did in &target_ids {
            let mut win_ids: Vec<u32> = self
                .attached
                .values()
                .filter(|a| a.saved.ghost_display_id == did)
                .map(|a| a.saved.window_id)
                .collect();
            win_ids.sort_unstable();
            for wid in win_ids {
                if let Ok(r) = self.detach_window(wid) {
                    restored_windows.push(r);
                }
            }
        }

        if !restored_windows.is_empty() {
            self.backend.pre_destroy_pause();
        }

        let mut destroyed_displays = Vec::with_capacity(target_ids.len());
        for did in target_ids {
            if let Some(rec) = self.displays.remove(&did) {
                self.backend.destroy_display(rec.handle);
                destroyed_displays.push(did);
            }
        }
        Ok(GhostDisplayDestroyResult {
            destroyed_displays,
            restored_windows,
        })
    }

    /// Restore all attached windows and destroy every active Ghost Display.
    pub fn restore_all_and_destroy_all(&mut self) -> GhostDisplayDestroyResult {
        self.destroy(None, true).unwrap_or_default()
    }

    pub fn status(&self) -> GhostDisplayStatusResult {
        let (supported, unsupported_reason) = match self.backend.is_supported() {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        let mut dids: Vec<u32> = self.displays.keys().copied().collect();
        dids.sort_unstable();
        let displays = dids.into_iter().filter_map(|id| self.display_info(id)).collect();
        let mut wids: Vec<u32> = self.attached.keys().copied().collect();
        wids.sort_unstable();
        let attached = wids
            .into_iter()
            .filter_map(|id| self.attached.get(&id).map(AttachedRecord::to_proto))
            .collect();
        let ocr_st = crate::incremental_ocr::stats();
        let stream_st = crate::stream_watch::stats();
        GhostDisplayStatusResult {
            supported,
            unsupported_reason,
            displays,
            attached,
            active_stream_watchers: stream_st.active_watchers,
            ocr_cache_hit_ratio: ocr_st.hit_ratio(),
            ocr_area_savings_ratio: ocr_st.area_savings_ratio(),
        }
    }
}

impl<B: GhostBackend> Drop for GhostDisplayManager<B> {
    fn drop(&mut self) {
        if !self.attached.is_empty() || !self.displays.is_empty() {
            let _ = self.restore_all_and_destroy_all();
        }
    }
}

// ---------- Global agent singleton ----------

static MANAGER: OnceLock<Mutex<GhostDisplayManager<RealGhostBackend>>> = OnceLock::new();

fn manager() -> &'static Mutex<GhostDisplayManager<RealGhostBackend>> {
    MANAGER.get_or_init(|| Mutex::new(GhostDisplayManager::new(RealGhostBackend)))
}

pub fn create(params: &GhostDisplayCreateParams) -> Result<GhostDisplayInfo, GhostError> {
    manager().lock().unwrap().create(params)
}

pub fn attach_window(
    pid: i32,
    window_id: u32,
    app_name: String,
    current_frame: Rect,
    display_id: Option<u32>,
) -> Result<GhostDisplayAttachResult, GhostError> {
    manager()
        .lock()
        .unwrap()
        .attach_window(pid, window_id, app_name, current_frame, display_id)
}

pub fn detach_window(window_id: u32) -> Result<GhostDisplayDetachResult, GhostError> {
    let r = manager().lock().unwrap().detach_window(window_id)?;
    Ok(GhostDisplayDetachResult { restored: vec![r] })
}

pub fn detach_all() -> GhostDisplayDetachResult {
    let restored = manager().lock().unwrap().detach_all();
    GhostDisplayDetachResult { restored }
}

/// Restore every Ghost-attached window back onto its original physical display (used by the
/// Topbar `Pull All Windows to Main` action and the PiP `Pull Back` button).
#[allow(dead_code)]
pub fn pull_all_to_main() -> GhostDisplayDetachResult {
    let res = detach_all();
    if !res.restored.is_empty() {
        logf!(
            "ghost_display: pulled {} window(s) back to main displays",
            res.restored.len()
        );
    }
    res
}

/// Attach `pid`'s front/main window to an active Ghost Display (creating a default Ghost Display
/// if none exists yet). Enforces Accessibility, Screen Recording, and policy >= `Click`
/// (refusing `HARD_DENY` and `Observe`-only apps).
#[allow(dead_code)]
pub fn attach_app_front_window(pid: i32) -> Result<GhostDisplayAttachResult, GhostError> {
    if pid <= 0 {
        return Err(GhostError::Invalid(format!("invalid pid {pid}")));
    }
    if pid == std::process::id() as i32 {
        return Err(GhostError::Invalid(
            "refused: cannot move Axle's own window onto a Ghost Display".into(),
        ));
    }
    let grants = ax::grants();
    if !grants.accessibility {
        return Err(GhostError::Failed("Axle.app has no Accessibility grant".into()));
    }
    if !grants.screen_recording {
        return Err(GhostError::Failed(
            "Axle.app has no Screen Recording grant".into(),
        ));
    }
    let target = pid.to_string();
    let (info, _ae, win) = ax::pick(&target, &axle_proto::WindowSel::default())
        .map_err(|_| GhostError::NotFound(format!("pid {pid} has no accessible window")))?;
    let (mode, why) = crate::policy::decide(&info);
    if mode < crate::policy::Mode::Click {
        return Err(GhostError::Invalid(format!(
            "policy: {} is in {} mode ({why}); moving a window to a ghost display needs click or full",
            info.name,
            mode.as_str()
        )));
    }
    let wid = ax::window_id(&win);
    let frame = ax::screen_frame(win.0).unwrap_or_default();
    if wid == 0 || frame.is_empty() {
        return Err(GhostError::NotFound(format!(
            "{} has no movable window frame",
            info.name
        )));
    }
    manager()
        .lock()
        .unwrap()
        .attach_or_create_window(info.pid, wid, info.name, frame)
}

/// Deterministically return the first attached Ghost Display window (without initializing
/// `MANAGER` if no Ghost Display has been created). Used by the Live PiP preview.
#[allow(dead_code)]
pub fn first_attached_window() -> Option<GhostAttachedWindow> {
    let mgr = MANAGER.get()?;
    let g = mgr.try_lock().ok()?;
    g.first_attached_window()
}

/// Deterministically return the `CGWindowID` of the first attached Ghost Display window
/// (without initializing `MANAGER`).
#[allow(dead_code)]
pub fn first_attached_window_id() -> Option<u32> {
    let mgr = MANAGER.get()?;
    let g = mgr.try_lock().ok()?;
    g.first_attached_window_id()
}

pub fn destroy(display_id: Option<u32>, all: bool) -> Result<GhostDisplayDestroyResult, GhostError> {
    let res = manager().lock().unwrap().destroy(display_id, all)?;
    // Tear down the PiP preview outside `MANAGER`'s lock once no Ghost Displays remain.
    if active_summary().0 == 0 {
        crate::ghost_pip::hide();
    }
    Ok(res)
}

pub fn status() -> GhostDisplayStatusResult {
    manager().lock().unwrap().status()
}

/// Lightweight `(active_displays, attached_windows)` summary without initializing `MANAGER` if
/// no Ghost Display has been created yet. Used by the Menu Bar status item.
pub fn active_summary() -> (usize, usize) {
    let Some(mgr) = MANAGER.get() else { return (0, 0) };
    let Ok(g) = mgr.try_lock() else { return (0, 0) };
    (g.displays.len(), g.attached.len())
}

/// Emergency cleanup called on `axle stop`, `shutdown`, or virtual-display termination: cancels
/// active reactive watchers, tears down the Ghost PiP panel, restores all attached windows, and
/// destroys active Ghost Displays. Returns count of restored windows.
pub fn restore_all_on_stop(why: &str) -> usize {
    let cancelled = crate::watcher::cancel_all();
    if cancelled > 0 {
        logf!("ghost_display: cleanup ({why}) cancelled {cancelled} active watcher(s)");
    }
    crate::ghost_pip::teardown_sync();
    let Some(mgr) = MANAGER.get() else { return 0 };
    let res = mgr.lock().unwrap().restore_all_and_destroy_all();
    let n = res.restored_windows.len();
    if n > 0 || !res.destroyed_displays.is_empty() {
        logf!(
            "ghost_display: cleanup ({why}) restored {} window(s) and destroyed {} display(s)",
            n,
            res.destroyed_displays.len()
        );
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone, Debug, PartialEq)]
    enum Op {
        CreateDisplay(u32, (i32, i32)),
        MoveWindow(i32, u32, Rect),
        DestroyDisplay(u32),
    }

    struct MockHandle {
        id: u32,
        bounds: Rect,
    }
    impl DisplayHandle for MockHandle {
        fn display_id(&self) -> u32 {
            self.id
        }
        fn bounds(&self) -> Rect {
            self.bounds
        }
    }

    #[derive(Clone)]
    struct MockBackend {
        supported: bool,
        next_did: Arc<AtomicU32>,
        physical: Arc<Mutex<Vec<DisplayBounds>>>,
        virtuals: Arc<Mutex<HashMap<u32, DisplayBounds>>>,
        ops: Arc<Mutex<Vec<Op>>>,
        live_windows: Arc<Mutex<HashMap<u32, Rect>>>,
    }

    impl MockBackend {
        fn new(supported: bool) -> Self {
            let physical = vec![
                DisplayBounds {
                    display_id: 1,
                    frame: Rect::new(0.0, 0.0, 1728.0, 1117.0),
                    scale: 2.0,
                    is_main: true,
                },
                DisplayBounds {
                    display_id: 2,
                    frame: Rect::new(1728.0, 0.0, 2560.0, 1440.0),
                    scale: 2.0,
                    is_main: false,
                },
            ];
            MockBackend {
                supported,
                next_did: Arc::new(AtomicU32::new(100)),
                physical: Arc::new(Mutex::new(physical)),
                virtuals: Arc::new(Mutex::new(HashMap::new())),
                ops: Arc::new(Mutex::new(Vec::new())),
                live_windows: Arc::new(Mutex::new(HashMap::new())),
            }
        }
    }

    impl GhostBackend for MockBackend {
        type Handle = MockHandle;

        fn is_supported(&self) -> Result<(), String> {
            if self.supported {
                Ok(())
            } else {
                Err("CGVirtualDisplay unavailable in mock".into())
            }
        }

        fn active_displays(&self) -> Vec<DisplayBounds> {
            let mut out = self.physical.lock().unwrap().clone();
            out.extend(self.virtuals.lock().unwrap().values().copied());
            out
        }

        fn create_display(
            &self,
            spec: &CreateSpec,
            origin: (i32, i32),
        ) -> Result<MockHandle, GhostError> {
            if !self.supported {
                return Err(GhostError::Unsupported("CGVirtualDisplay unavailable".into()));
            }
            let id = self.next_did.fetch_add(1, Ordering::SeqCst);
            let bounds = Rect::new(
                origin.0 as f64,
                origin.1 as f64,
                spec.width_pt as f64,
                spec.height_pt as f64,
            );
            self.virtuals.lock().unwrap().insert(
                id,
                DisplayBounds {
                    display_id: id,
                    frame: bounds,
                    scale: spec.scale(),
                    is_main: false,
                },
            );
            self.ops.lock().unwrap().push(Op::CreateDisplay(id, origin));
            Ok(MockHandle { id, bounds })
        }

        fn destroy_display(&self, handle: MockHandle) {
            self.virtuals.lock().unwrap().remove(&handle.id);
            self.ops.lock().unwrap().push(Op::DestroyDisplay(handle.id));
        }

        fn set_window_frame(
            &self,
            pid: i32,
            window_id: u32,
            frame: Rect,
            _resize: bool,
        ) -> Result<bool, GhostError> {
            let mut lw = self.live_windows.lock().unwrap();
            if !lw.contains_key(&window_id) {
                return Ok(false);
            }
            lw.insert(window_id, frame);
            self.ops
                .lock()
                .unwrap()
                .push(Op::MoveWindow(pid, window_id, frame));
            Ok(true)
        }

        fn on_window_moved(&self, _window_id: u32) {}
        fn pre_destroy_pause(&self) {}
    }

    #[test]
    fn unsupported_os_returns_clean_error_without_panic() {
        let mut mgr = GhostDisplayManager::new(MockBackend::new(false));
        let st = mgr.status();
        assert!(!st.supported);
        assert!(st.unsupported_reason.is_some());
        let err = mgr.create(&GhostDisplayCreateParams::default()).unwrap_err();
        assert!(matches!(err, GhostError::Unsupported(_)));
    }

    #[test]
    fn create_attach_reattach_and_destroy_restores_window_before_teardown() {
        let backend = MockBackend::new(true);
        let orig_frame = Rect::new(2000.0, 120.0, 1400.0, 900.0);
        backend.live_windows.lock().unwrap().insert(501, orig_frame);

        let mut mgr = GhostDisplayManager::new(backend.clone());
        let disp = mgr.create(&GhostDisplayCreateParams::default()).unwrap();
        assert_eq!(disp.display_id, 100);
        assert_eq!(disp.bounds, Rect::new(4288.0, 0.0, 1920.0, 1080.0));
        assert!(disp.hi_dpi);

        // Attach Studio window onto ghost display.
        let att = mgr
            .attach_window(777, 501, "RobloxStudio".into(), orig_frame, None)
            .unwrap();
        assert_eq!(att.attached.original_display_id, 2);
        assert_eq!(att.attached.original_frame, orig_frame);
        assert!(att.attached.attached_frame.x >= 4288.0);

        // Re-attaching the same window MUST preserve the original pre-ghost placement!
        let att2 = mgr
            .attach_window(
                777,
                501,
                "RobloxStudio".into(),
                att.attached.attached_frame,
                Some(100),
            )
            .unwrap();
        assert_eq!(att2.attached.original_display_id, 2);
        assert_eq!(att2.attached.original_frame, orig_frame);

        // Destroy must restore window 501 to `orig_frame` BEFORE calling DestroyDisplay(100)!
        let destroyed = mgr.destroy(Some(100), false).unwrap();
        assert_eq!(destroyed.destroyed_displays, vec![100]);
        assert_eq!(destroyed.restored_windows.len(), 1);
        assert_eq!(destroyed.restored_windows[0].restored_frame, orig_frame);
        assert!(destroyed.restored_windows[0].moved);

        let ops = backend.ops.lock().unwrap();
        let n = ops.len();
        assert_eq!(
            ops[n - 2],
            Op::MoveWindow(777, 501, orig_frame),
            "window must be restored first"
        );
        assert_eq!(
            ops[n - 1],
            Op::DestroyDisplay(100),
            "display must be destroyed after restore"
        );
    }

    #[test]
    fn drop_guarantees_window_restoration_and_display_teardown() {
        let backend = MockBackend::new(true);
        let orig = Rect::new(100.0, 80.0, 1000.0, 700.0);
        backend.live_windows.lock().unwrap().insert(888, orig);
        {
            let mut mgr = GhostDisplayManager::new(backend.clone());
            let _ = mgr.create(&GhostDisplayCreateParams::default()).unwrap();
            let _ = mgr.attach_window(42, 888, "Fixture".into(), orig, None).unwrap();
            assert_ne!(backend.live_windows.lock().unwrap()[&888], orig);
            // mgr drops here without explicit destroy!
        }
        assert_eq!(
            backend.live_windows.lock().unwrap()[&888],
            orig,
            "Drop must restore original frame"
        );
        assert!(
            backend.virtuals.lock().unwrap().is_empty(),
            "Drop must destroy all virtual displays"
        );
    }

    #[test]
    fn unplugging_original_monitor_restores_safely_onto_main_display() {
        let backend = MockBackend::new(true);
        let orig = Rect::new(2000.0, 100.0, 1200.0, 800.0); // on display #2
        backend.live_windows.lock().unwrap().insert(900, orig);
        let mut mgr = GhostDisplayManager::new(backend.clone());
        let _ = mgr.create(&GhostDisplayCreateParams::default()).unwrap();
        let _ = mgr.attach_window(99, 900, "Studio".into(), orig, None).unwrap();

        // Simulate external display #2 being unplugged before detach.
        backend.physical.lock().unwrap().retain(|d| d.display_id == 1);
        let restored = mgr.detach_window(900).unwrap();
        assert!(restored.moved);
        // Clamped safely inside main display #1 (0..1728, 0..1117).
        let rf = restored.restored_frame;
        assert!(rf.x >= 0.0 && rf.x + rf.w <= 1728.0, "rf={rf:?}");
        assert!(rf.y >= 28.0 && rf.y + rf.h <= 1117.0, "rf={rf:?}");
    }

    #[test]
    fn closed_window_does_not_block_detach_or_display_teardown() {
        let backend = MockBackend::new(true);
        let orig = Rect::new(50.0, 50.0, 800.0, 600.0);
        backend.live_windows.lock().unwrap().insert(600, orig);
        let mut mgr = GhostDisplayManager::new(backend.clone());
        let _ = mgr.create(&GhostDisplayCreateParams::default()).unwrap();
        let _ = mgr.attach_window(55, 600, "App".into(), orig, None).unwrap();

        // Window closes while on ghost display.
        backend.live_windows.lock().unwrap().remove(&600);
        let res = mgr.destroy(None, true).unwrap();
        assert_eq!(res.destroyed_displays, vec![100]);
        assert_eq!(res.restored_windows.len(), 1);
        assert!(!res.restored_windows[0].moved);
    }

    #[test]
    fn hidpi_encoding_classifier_covers_all_objc_bool_and_int_variants() {
        assert_eq!(classify_hidpi_encoding(b"I"), HiDpiArgKind::U32);
        assert_eq!(classify_hidpi_encoding(b"B"), HiDpiArgKind::Bool);
        assert_eq!(classify_hidpi_encoding(b"c"), HiDpiArgKind::SignedChar);
        assert_eq!(classify_hidpi_encoding(b"i"), HiDpiArgKind::I32);
        assert_eq!(classify_hidpi_encoding(b"Q"), HiDpiArgKind::Usize);
        assert_eq!(classify_hidpi_encoding(b"q"), HiDpiArgKind::Usize);
        assert_eq!(classify_hidpi_encoding(b"@"), HiDpiArgKind::Unknown);
        assert_eq!(classify_hidpi_encoding(b""), HiDpiArgKind::Unknown);
    }

    #[test]
    fn attach_or_create_first_attached_window_id_and_pull_all_work_cleanly() {
        let backend = MockBackend::new(true);
        let f1 = Rect::new(100.0, 100.0, 900.0, 600.0);
        let f2 = Rect::new(200.0, 150.0, 800.0, 500.0);
        backend.live_windows.lock().unwrap().insert(700, f1);
        backend.live_windows.lock().unwrap().insert(650, f2);

        let mut mgr = GhostDisplayManager::new(backend.clone());
        assert_eq!(mgr.first_attached_window_id(), None);
        assert!(mgr.first_attached_window().is_none());

        // Lazily creates a Ghost Display when none exists yet and attaches window 700.
        let r1 = mgr.attach_or_create_window(11, 700, "Safari".into(), f1).unwrap();
        assert_eq!(r1.display.display_id, 100);
        assert_eq!(mgr.first_attached_window_id(), Some(700));
        assert_eq!(mgr.first_attached_window().unwrap().app_name, "Safari");

        // Second attach reuses display 100; lowest CGWindowID (650) becomes deterministic first.
        let r2 = mgr.attach_or_create_window(12, 650, "Notes".into(), f2).unwrap();
        assert_eq!(r2.display.display_id, 100);
        assert_eq!(mgr.first_attached_window_id(), Some(650));

        // Pull all restores both windows to original frames and clears first_attached_window_id.
        let restored = mgr.detach_all();
        assert_eq!(restored.len(), 2);
        assert_eq!(mgr.first_attached_window_id(), None);
        assert_eq!(backend.live_windows.lock().unwrap()[&700], f1);
        assert_eq!(backend.live_windows.lock().unwrap()[&650], f2);
    }

    #[test]
    fn attach_app_front_window_rejects_invalid_and_self_pid() {
        assert!(matches!(attach_app_front_window(0), Err(GhostError::Invalid(_))));
        assert!(matches!(attach_app_front_window(-5), Err(GhostError::Invalid(_))));
        let self_pid = std::process::id() as i32;
        assert!(matches!(
            attach_app_front_window(self_pid),
            Err(GhostError::Invalid(_))
        ));
    }
}
