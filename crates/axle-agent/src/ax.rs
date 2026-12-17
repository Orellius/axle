//! Accessibility: resolve a target app, pick a window, walk it into an `axle_core::Node` tree
//! (with a parallel list of element refs in the same pre-order), and read/write attributes.

use std::collections::HashSet;
use std::ffi::{c_void, CStr};
use std::ptr::null;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axle_core::{Node, Rect};
use axle_proto::{AppInfo, Snapshot, WindowInfo, WindowSel};
use core_foundation::array::{CFArray, CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{
    CFGetTypeID, CFIndex, CFRelease, CFRetain, CFType, CFTypeID, CFTypeRef, TCFType,
};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use objc2::encode::{Encode, Encoding};
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};

pub type AXUIElementRef = *const c_void;
pub type AXError = i32;

pub const AX_ERR_CANNOT_COMPLETE: AXError = -25204;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(e: AXUIElementRef, a: CFStringRef, v: *mut CFTypeRef) -> AXError;
    fn AXUIElementGetAttributeValueCount(
        e: AXUIElementRef,
        a: CFStringRef,
        count: *mut CFIndex,
    ) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        e: AXUIElementRef,
        attrs: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(e: AXUIElementRef, a: CFStringRef, v: CFTypeRef) -> AXError;
    fn AXUIElementIsAttributeSettable(e: AXUIElementRef, a: CFStringRef, s: *mut bool) -> AXError;
    fn AXUIElementCopyActionNames(e: AXUIElementRef, names: *mut CFArrayRef) -> AXError;
    fn AXUIElementPerformAction(e: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementSetMessagingTimeout(e: AXUIElementRef, secs: f32) -> AXError;
    fn AXValueGetValue(v: CFTypeRef, ty: u32, out: *mut c_void) -> bool;
    fn AXValueGetType(v: CFTypeRef) -> u32;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueCreate(ty: u32, ptr: *const c_void) -> CFTypeRef;
    fn _AXUIElementGetWindow(e: AXUIElementRef, id: *mut u32) -> AXError;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyElementAtPosition(
        app: AXUIElementRef,
        x: f32,
        y: f32,
        e: *mut AXUIElementRef,
    ) -> AXError;
    fn AXUIElementGetPid(e: AXUIElementRef, pid: *mut i32) -> AXError;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

/// Longest value kept from an element (a whole document in a text area is not useful here).
const MAX_VALUE_CHARS: usize = 4096;
/// Of a clipped value, this many characters come from its start.
const HEAD_CHARS: usize = 1024;
/// `read` keeps at most this much of a value (its end).
const FULL_VALUE_CHARS: usize = 1 << 20;
pub const DEFAULT_MAX_NODES: usize = 20_000;
pub const DEFAULT_MAX_DEPTH: usize = 64;
const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;
const AX_VALUE_CFRANGE: u32 = 4;
const AX_VALUE_ERROR: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}
unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CFRange {
    pub location: isize,
    pub length: isize,
}

// ---------- grants ----------

pub fn grants() -> axle_proto::Grants {
    axle_proto::Grants {
        accessibility: unsafe { AXIsProcessTrusted() },
        screen_recording: unsafe { CGPreflightScreenCaptureAccess() },
    }
}

/// Shows the system prompts (only when launched through LaunchServices, so they name Axle).
pub fn request_grants() -> axle_proto::Grants {
    let opts = CFDictionary::from_CFType_pairs(&[(
        CFString::new("AXTrustedCheckOptionPrompt").as_CFType(),
        CFBoolean::true_value().as_CFType(),
    )]);
    let ax = unsafe { AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef() as *const c_void) };
    let sc = unsafe { CGRequestScreenCaptureAccess() };
    axle_proto::Grants {
        accessibility: ax,
        screen_recording: sc,
    }
}

// ---------- AppKit lookups ----------

pub fn class(name: &CStr) -> &'static AnyClass {
    AnyClass::get(name).unwrap_or_else(|| panic!("class {name:?} not found"))
}

pub fn nsstr(o: *mut AnyObject) -> Option<String> {
    if o.is_null() {
        return None;
    }
    let p: *const std::ffi::c_char = unsafe { msg_send![o, UTF8String] };
    if p.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

pub fn connect_window_server() {
    let _: *mut AnyObject = unsafe { msg_send![class(c"NSApplication"), sharedApplication] };
}

pub fn running_app(pid: i32) -> *mut AnyObject {
    unsafe { msg_send![class(c"NSRunningApplication"), runningApplicationWithProcessIdentifier: pid] }
}

pub fn frontmost_pid() -> i32 {
    unsafe {
        let ws: *mut AnyObject = msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let app: *mut AnyObject = msg_send![ws, frontmostApplication];
        if app.is_null() {
            -1
        } else {
            msg_send![app, processIdentifier]
        }
    }
}

pub fn app_info(a: *mut AnyObject) -> AppInfo {
    unsafe {
        AppInfo {
            name: nsstr(msg_send![a, localizedName]).unwrap_or_default(),
            pid: msg_send![a, processIdentifier],
            bundle_id: nsstr(msg_send![a, bundleIdentifier]),
        }
    }
}

/// Find a running app by pid, bundle id, localized name or executable name (case-insensitive).
pub fn resolve_app(target: &str) -> Option<AppInfo> {
    let want_pid = target.parse::<i32>().ok();
    let t = target.trim().to_lowercase();
    let t = t.strip_suffix(".app").unwrap_or(&t).to_string();
    unsafe {
        let ws: *mut AnyObject = msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let apps: *mut AnyObject = msg_send![ws, runningApplications];
        let n: usize = msg_send![apps, count];
        let mut fallback = None;
        for i in 0..n {
            let a: *mut AnyObject = msg_send![apps, objectAtIndex: i];
            let info = app_info(a);
            let url: *mut AnyObject = msg_send![a, executableURL];
            let exe = if url.is_null() {
                None
            } else {
                nsstr(msg_send![url, lastPathComponent])
            };
            if want_pid == Some(info.pid)
                || info.bundle_id.as_deref().is_some_and(|b| b.to_lowercase() == t)
            {
                return Some(info);
            }
            if fallback.is_none()
                && (info.name.to_lowercase() == t || exe.is_some_and(|e| e.to_lowercase() == t))
            {
                fallback = Some(info);
            }
        }
        fallback
    }
}

// ---------- AX element wrapper ----------

/// An owned AXUIElementRef.
pub struct Ax(pub AXUIElementRef);
impl Drop for Ax {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}
impl Clone for Ax {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0) };
        Ax(self.0)
    }
}
// AXUIElementRef is a CF object; the AX API may be called from any thread.
unsafe impl Send for Ax {}

impl Ax {
    /// Retain a borrowed ref.
    pub fn retain(p: CFTypeRef) -> Ax {
        unsafe { CFRetain(p) };
        Ax(p)
    }
}

pub fn cfs(s: &str) -> CFString {
    CFString::new(s)
}

pub fn attr(e: AXUIElementRef, name: &str) -> Option<CFType> {
    let mut v: CFTypeRef = null();
    let err = unsafe { AXUIElementCopyAttributeValue(e, cfs(name).as_concrete_TypeRef(), &mut v) };
    if err != 0 || v.is_null() {
        None
    } else {
        Some(unsafe { CFType::wrap_under_create_rule(v) })
    }
}

pub fn attr_elem(e: AXUIElementRef, name: &str) -> Option<Ax> {
    let v = attr(e, name)?;
    Some(Ax::retain(v.as_CFTypeRef()))
}

fn value_to_string(v: &CFType) -> Option<String> {
    let s = if let Some(s) = v.downcast::<CFString>() {
        s.to_string()
    } else if let Some(b) = v.downcast::<CFBoolean>() {
        if bool::from(b) {
            "1".into()
        } else {
            "0".into()
        }
    } else {
        let n = v.downcast::<CFNumber>()?;
        let f = n.to_f64()?;
        if f.fract() == 0.0 && f.abs() < 1e15 {
            format!("{}", f as i64)
        } else {
            format!("{:.3}", f)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        }
    };
    if s.is_empty() {
        None
    } else {
        Some(clip_value(s))
    }
}

/// A long value keeps its start and its end (a log grows at the end: `wait_for` must see the
/// newest lines), with a marker line between; `read` fetches the whole value instead.
fn clip_value(s: String) -> String {
    let n = s.chars().count();
    if n <= MAX_VALUE_CHARS {
        return s;
    }
    let head: String = s.chars().take(HEAD_CHARS).collect();
    let tail: String = s.chars().skip(n - (MAX_VALUE_CHARS - HEAD_CHARS)).collect();
    format!("{head}\n…\n{tail}")
}

/// The whole `AXValue` of `e` as text (up to 1 MB), unclipped; for `read`.
pub fn full_value(e: AXUIElementRef) -> Option<String> {
    let v = attr(e, "AXValue")?;
    let s = v.downcast::<CFString>()?.to_string();
    let n = s.chars().count();
    Some(if n > FULL_VALUE_CHARS {
        s.chars().skip(n - FULL_VALUE_CHARS).collect()
    } else {
        s
    })
}

pub fn attr_str(e: AXUIElementRef, name: &str) -> Option<String> {
    value_to_string(&attr(e, name)?)
}

/// The full string value, without the display cap (for select_text).
pub fn attr_full_string(e: AXUIElementRef, name: &str) -> Option<String> {
    attr(e, name)?.downcast::<CFString>().map(|s| s.to_string())
}

pub fn attr_bool(e: AXUIElementRef, name: &str) -> Option<bool> {
    attr(e, name)?.downcast::<CFBoolean>().map(bool::from)
}

pub fn set_bool(e: AXUIElementRef, name: &str, v: bool) -> AXError {
    let b = if v {
        CFBoolean::true_value()
    } else {
        CFBoolean::false_value()
    };
    unsafe { AXUIElementSetAttributeValue(e, cfs(name).as_concrete_TypeRef(), b.as_CFTypeRef()) }
}

pub fn set_string(e: AXUIElementRef, name: &str, v: &str) -> AXError {
    unsafe { AXUIElementSetAttributeValue(e, cfs(name).as_concrete_TypeRef(), cfs(v).as_CFTypeRef()) }
}

pub fn set_range(e: AXUIElementRef, name: &str, r: CFRange) -> AXError {
    unsafe {
        let v = AXValueCreate(AX_VALUE_CFRANGE, &r as *const _ as *const c_void);
        if v.is_null() {
            return -25200;
        }
        let err = AXUIElementSetAttributeValue(e, cfs(name).as_concrete_TypeRef(), v);
        CFRelease(v);
        err
    }
}

/// The same UI element (two refs to one element compare equal).
pub fn same(a: &Ax, b: &Ax) -> bool {
    unsafe { core_foundation::base::CFEqual(a.0, b.0) != 0 }
}

pub fn set_number(e: AXUIElementRef, name: &str, v: f64) -> AXError {
    let n = if v.fract() == 0.0 && v.abs() < 1e15 {
        CFNumber::from(v as i64)
    } else {
        CFNumber::from(v)
    };
    unsafe { AXUIElementSetAttributeValue(e, cfs(name).as_concrete_TypeRef(), n.as_CFTypeRef()) }
}

pub fn attr_f64(e: AXUIElementRef, name: &str) -> Option<f64> {
    let v = attr(e, name)?;
    if let Some(n) = v.downcast::<CFNumber>() {
        return n.to_f64();
    }
    v.downcast::<CFBoolean>()
        .map(|b| if bool::from(b) { 1.0 } else { 0.0 })
}

/// The element still answers (its window or process has not gone away).
pub fn alive(e: AXUIElementRef) -> bool {
    attr(e, "AXRole").is_some()
}

pub fn is_settable(e: AXUIElementRef, name: &str) -> bool {
    let mut s = false;
    unsafe { AXUIElementIsAttributeSettable(e, cfs(name).as_concrete_TypeRef(), &mut s) };
    s
}

/// An array-valued attribute as owned elements. A non-array value (a buggy app) gives none.
pub fn children_of(e: AXUIElementRef, a: &str) -> Vec<Ax> {
    let Some(v) = attr(e, a) else { return vec![] };
    array_elems(&v)
}

fn array_elems(v: &CFType) -> Vec<Ax> {
    if v.type_of() != CFArray::<CFType>::type_id() {
        return vec![];
    }
    let arr = v.as_CFTypeRef() as CFArrayRef;
    let n = unsafe { CFArrayGetCount(arr) };
    (0..n)
        .map(|i| Ax::retain(unsafe { CFArrayGetValueAtIndex(arr, i) }))
        .collect()
}

fn ax_point(v: CFTypeRef) -> Option<CGPoint> {
    let mut pt = CGPoint::default();
    unsafe { AXValueGetValue(v, AX_VALUE_CGPOINT, &mut pt as *mut _ as *mut c_void) }.then_some(pt)
}
fn ax_size(v: CFTypeRef) -> Option<CGSize> {
    let mut sz = CGSize::default();
    unsafe { AXValueGetValue(v, AX_VALUE_CGSIZE, &mut sz as *mut _ as *mut c_void) }.then_some(sz)
}

/// Screen frame in points (top-left origin).
pub fn screen_frame(e: AXUIElementRef) -> Option<Rect> {
    let p = ax_point(attr(e, "AXPosition")?.as_CFTypeRef())?;
    let s = ax_size(attr(e, "AXSize")?.as_CFTypeRef())?;
    Some(Rect::new(p.x, p.y, s.width, s.height))
}

pub fn actions(e: AXUIElementRef) -> Vec<String> {
    let mut arr: CFArrayRef = null();
    if unsafe { AXUIElementCopyActionNames(e, &mut arr) } != 0 || arr.is_null() {
        return vec![];
    }
    let n = unsafe { CFArrayGetCount(arr) };
    let out = (0..n)
        .map(|i| {
            unsafe { CFString::wrap_under_get_rule(CFArrayGetValueAtIndex(arr, i) as CFStringRef) }
                .to_string()
        })
        .collect();
    unsafe { CFRelease(arr as CFTypeRef) };
    out
}

pub fn app_element(pid: i32) -> Ax {
    let e = Ax(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(e.0, 2.0) };
    e
}

/// The pid owning the UI element at a global point, and the window holding it (None for
/// elements outside any window, such as an open menu), by AX hit-testing. Respects window
/// shapes, unlike the window list, where the Dock keeps a transparent full-screen window on top.
pub fn hit_at(x: f64, y: f64) -> Option<(i32, Option<u32>)> {
    let sys = Ax(unsafe { AXUIElementCreateSystemWide() });
    unsafe { AXUIElementSetMessagingTimeout(sys.0, 1.0) };
    let mut e: AXUIElementRef = null();
    if unsafe { AXUIElementCopyElementAtPosition(sys.0, x as f32, y as f32, &mut e) } != 0 || e.is_null()
    {
        return None;
    }
    let e = Ax(e);
    let mut pid = 0;
    if unsafe { AXUIElementGetPid(e.0, &mut pid) } != 0 || pid <= 0 {
        return None;
    }
    let win = if attr_str(e.0, "AXRole").as_deref() == Some("AXWindow") {
        Some(Ax::retain(e.0 as CFTypeRef))
    } else {
        attr_elem(e.0, "AXWindow")
    };
    let id = win
        .filter(|w| attr_str(w.0, "AXRole").as_deref() == Some("AXWindow"))
        .map(|w| window_id(&w))
        .filter(|&id| id > 0);
    Some((pid, id))
}

pub fn window_id(win: &Ax) -> u32 {
    let mut cg = 0u32;
    unsafe { _AXUIElementGetWindow(win.0, &mut cg) };
    cg
}

/// Perform an AX action. `timeout` bounds how long we wait for the app's reply: actions that
/// open a menu run the app's menu loop and only reply once the menu closes, so a short timeout
/// plus `AX_ERR_CANNOT_COMPLETE` means "sent, still running", not failure.
pub fn perform(e: &Ax, action: &str, timeout: Option<f32>) -> AXError {
    if let Some(t) = timeout {
        unsafe { AXUIElementSetMessagingTimeout(e.0, t) };
    }
    let err = unsafe { AXUIElementPerformAction(e.0, cfs(action).as_concrete_TypeRef()) };
    if timeout.is_some() {
        unsafe { AXUIElementSetMessagingTimeout(e.0, 0.0) };
    }
    err
}

// ---------- windows ----------

/// Metadata for choosing an app's default window when no explicit window selector was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowCandidate {
    pub id: u32,
    pub is_standard: bool,
    pub minimized: bool,
    pub non_empty: bool,
}

/// Pure default-window selection order:
/// 1. `focused_id` (if non-zero and present)
/// 2. `main_id` (if non-zero and present)
/// 3. First visible (non-minimized, non-empty) `AXStandardWindow`
/// 4. First visible (non-minimized, non-empty) window of any subrole
/// 5. First candidate in `AXWindows` order
pub(crate) fn select_default_window_index(
    focused_id: Option<u32>,
    main_id: Option<u32>,
    candidates: &[WindowCandidate],
) -> Option<usize> {
    if let Some(fid) = focused_id.filter(|&id| id != 0) {
        if let Some(i) = candidates.iter().position(|c| c.id == fid) {
            return Some(i);
        }
    }
    if let Some(mid) = main_id.filter(|&id| id != 0) {
        if let Some(i) = candidates.iter().position(|c| c.id == mid) {
            return Some(i);
        }
    }
    candidates
        .iter()
        .position(|c| c.is_standard && !c.minimized && c.non_empty)
        .or_else(|| candidates.iter().position(|c| !c.minimized && c.non_empty))
        .or_else(|| (!candidates.is_empty()).then_some(0))
}

fn usable_window(w: &Ax) -> bool {
    window_id(w) != 0 || screen_frame(w.0).is_some_and(|r| !r.is_empty())
}

/// Lazily read the `AXMinimized` flag for all `AXWindows` of `pid` in a single short-timeout
/// (0.2s per element, 1.0s total deadline) AX pass, so a hung app cannot stall listing or repeat
/// `AXWindows` IPCs per window.
pub(crate) fn minimized_windows(pid: i32) -> std::collections::HashMap<u32, bool> {
    let mut out = std::collections::HashMap::new();
    if pid <= 0 {
        return out;
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    let ae = app_element(pid);
    // SAFETY: `ae.0` is a valid AXUIElementRef owned by `ae` for this call.
    unsafe { AXUIElementSetMessagingTimeout(ae.0, 0.2) };
    for win in children_of(ae.0, "AXWindows") {
        if Instant::now() >= deadline {
            break;
        }
        // SAFETY: `win.0` is a valid AXUIElementRef owned by `win`; AX timeouts are per-handle.
        unsafe { AXUIElementSetMessagingTimeout(win.0, 0.2) };
        let wid = window_id(&win);
        if wid != 0 {
            if let Some(m) = attr_bool(win.0, "AXMinimized") {
                out.insert(wid, m);
            }
        }
    }
    out
}

fn attr_count(e: AXUIElementRef, name: &str) -> Option<usize> {
    let mut count: CFIndex = 0;
    let key = CFString::new(name);
    // SAFETY: `e` is a valid `AXUIElementRef` (caller contract across `ax.rs`), `key` stays alive
    // for the call, and `count` is a valid writable out-pointer.
    let err = unsafe { AXUIElementGetAttributeValueCount(e, key.as_concrete_TypeRef(), &mut count) };
    (err == 0).then(|| usize::try_from(count).ok()).flatten()
}

pub(crate) fn visible_rows_omitted(visible_count: usize, total_rows: Option<usize>) -> bool {
    total_rows.is_some_and(|total| total > visible_count)
}

/// Pure predicate: container roles whose `AXVisibleRows` avoids traversing thousands of off-screen
/// rows during an AX tree walk.
pub(crate) fn uses_visible_rows(role: &str) -> bool {
    matches!(role, "AXTable" | "AXOutline")
}

/// The focused window, else the main window, else the best visible window from `AXWindows`.
pub fn main_window(app: &Ax) -> Option<Ax> {
    if let Some(w) = attr_elem(app.0, "AXFocusedWindow").filter(usable_window) {
        return Some(w);
    }
    if let Some(w) = attr_elem(app.0, "AXMainWindow").filter(usable_window) {
        return Some(w);
    }
    let wins = children_of(app.0, "AXWindows");
    if wins.is_empty() {
        return None;
    }
    let candidates: Vec<WindowCandidate> = wins
        .iter()
        .map(|w| WindowCandidate {
            id: window_id(w),
            is_standard: attr_str(w.0, "AXSubrole").as_deref() == Some("AXStandardWindow"),
            minimized: attr_bool(w.0, "AXMinimized").unwrap_or(false),
            non_empty: screen_frame(w.0).is_some_and(|r| !r.is_empty()),
        })
        .collect();
    select_default_window_index(None, None, &candidates).map(|i| wins[i].clone())
}

pub enum AxFail {
    AppNotFound,
    NoWindow,
    /// The window the caller saw is gone, or the target now names another process.
    WindowGone,
}

/// Resolve `target` and pick the window `sel` names.
pub fn pick(target: &str, sel: &WindowSel) -> Result<(AppInfo, Ax, Ax), AxFail> {
    let app = resolve_app(target).ok_or(AxFail::AppNotFound)?;
    if sel.pid.is_some_and(|p| p != app.pid) {
        return Err(AxFail::WindowGone);
    }
    let ae = app_element(app.pid);
    let win = if let Some(id) = sel.id {
        children_of(ae.0, "AXWindows")
            .into_iter()
            .find(|w| window_id(w) == id)
            .ok_or(AxFail::WindowGone)?
    } else if let Some(t) = &sel.title {
        // An exact title wins ("Axle Fixture" must not pick "Axle Fixture 2"), then a prefix,
        // then a substring.
        let t = t.to_lowercase();
        let wins: Vec<(Ax, String)> = children_of(ae.0, "AXWindows")
            .into_iter()
            .map(|w| {
                let x = attr_str(w.0, "AXTitle").unwrap_or_default().to_lowercase();
                (w, x)
            })
            .collect();
        wins.iter()
            .find(|(_, x)| *x == t)
            .or_else(|| wins.iter().find(|(_, x)| x.starts_with(&t)))
            .or_else(|| wins.iter().find(|(_, x)| x.contains(&t)))
            .map(|(w, _)| w.clone())
            .ok_or(AxFail::NoWindow)?
    } else {
        main_window(&ae).ok_or(AxFail::NoWindow)?
    };
    Ok((app, ae, win))
}

// ---------- walk ----------

pub struct Walk {
    pub root: Node,
    /// Element refs in pre-order: `elements[i]` is the node `flatten(&root)[i]`.
    pub elements: Vec<Ax>,
    pub truncated: bool,
}

/// One IPC for these; indices matter.
const ATTRS: &[&str] = &[
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXIdentifier",
    "AXPosition",
    "AXSize",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXChildren",
];

/// Roles whose `AXValue` might be settable; others skip the settability IPC.
const MAYBE_SETTABLE: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXComboBox",
    "AXSlider",
    "AXIncrementor",
    "AXScrollBar",
    "AXValueIndicator",
    "AXSearchField",
    "AXCheckBox",
    "AXRadioButton",
    "AXDateField",
    "AXTimeField",
    "AXColorWell",
    "AXPopUpButton",
    "AXStepper",
    "AXLevelIndicator",
    "AXDisclosureTriangle",
];

struct AttrNames(CFArray<CFString>);
impl AttrNames {
    fn new() -> Self {
        AttrNames(CFArray::from_CFTypes(
            &ATTRS.iter().map(|a| cfs(a)).collect::<Vec<_>>(),
        ))
    }
}

fn is_ax_error(v: CFTypeRef) -> bool {
    unsafe { CFGetTypeID(v) == AXValueGetTypeID() && AXValueGetType(v) == AX_VALUE_ERROR }
}

/// Read one node in up to six IPCs (attributes, optional `AXVisibleRows`/`AXHeader`/`AXRows` count,
/// settability, actions), plus its children refs and whether off-screen children were omitted.
fn read_node(e: AXUIElementRef, origin: (f64, f64), names: &AttrNames) -> (Node, Vec<Ax>, bool) {
    let mut vals: CFArrayRef = null();
    let err = unsafe {
        AXUIElementCopyMultipleAttributeValues(e, names.0.as_concrete_TypeRef(), 0, &mut vals)
    };
    let mut n = Node::new("AXUnknown");
    let mut kids = Vec::new();
    let mut omitted = false;
    if err == 0 && !vals.is_null() {
        let arr = unsafe { CFArray::<CFType>::wrap_under_create_rule(vals) };
        let get = |i: usize| -> Option<CFType> {
            let v = arr.get(i as isize)?;
            let r = v.as_CFTypeRef();
            if r.is_null() || is_ax_error(r) {
                None
            } else {
                Some(v.clone())
            }
        };
        let s = |i: usize| get(i).and_then(|v| value_to_string(&v));
        n.role = s(0).unwrap_or_else(|| "AXUnknown".into());
        n.subrole = s(1);
        n.title = s(2);
        n.description = s(3);
        n.value = s(4);
        n.identifier = s(5);
        let pos = get(6).and_then(|v| ax_point(v.as_CFTypeRef()));
        let size = get(7).and_then(|v| ax_size(v.as_CFTypeRef()));
        if let (Some(p), Some(z)) = (pos, size) {
            n.frame = Some(Rect::new(p.x - origin.0, p.y - origin.1, z.width, z.height));
        }
        n.enabled = get(8)
            .and_then(|v| v.downcast::<CFBoolean>().map(bool::from))
            .unwrap_or(true);
        n.focused = get(9)
            .and_then(|v| v.downcast::<CFBoolean>().map(bool::from))
            .unwrap_or(false);
        n.selected = get(10)
            .and_then(|v| v.downcast::<CFBoolean>().map(bool::from))
            .unwrap_or(false);
        let raw_children = get(11);
        if uses_visible_rows(&n.role) {
            let visible = children_of(e, "AXVisibleRows");
            if !visible.is_empty() {
                let visible_count = visible.len();
                if let Some(header) = attr_elem(e, "AXHeader") {
                    kids.push(header);
                }
                kids.extend(visible);
                let total_rows = attr_count(e, "AXRows");
                omitted = visible_rows_omitted(visible_count, total_rows);
            } else if let Some(c) = raw_children {
                kids = array_elems(&c);
            }
        } else if let Some(c) = raw_children {
            kids = array_elems(&c);
        }
    }
    if n.value.is_some() || MAYBE_SETTABLE.contains(&n.role.as_str()) {
        n.settable = is_settable(e, "AXValue");
    }
    n.actions = actions(e);
    (n, kids, omitted)
}

fn walk_into(
    e: Ax,
    depth: usize,
    origin: (f64, f64),
    lim: (usize, usize),
    names: &AttrNames,
    els: &mut Vec<Ax>,
    trunc: &mut bool,
) -> Node {
    let (mut n, kids, omitted) = read_node(e.0, origin, names);
    *trunc |= omitted;
    els.push(e);
    if depth >= lim.1 {
        *trunc |= !kids.is_empty();
        return n;
    }
    for k in kids {
        if els.len() >= lim.0 {
            *trunc = true;
            break;
        }
        n.children
            .push(walk_into(k, depth + 1, origin, lim, names, els, trunc));
    }
    n
}

/// Walk `win` in pre-order; frames relative to the window origin. Open context/pop-up menus of
/// the app (children of the application element) are appended as the root's last children.
pub fn walk(app: &Ax, win: &Ax, max_nodes: usize, max_depth: usize) -> Walk {
    let names = AttrNames::new();
    let origin = screen_frame(win.0).map_or((0.0, 0.0), |r| (r.x, r.y));
    let mut elements = Vec::new();
    let mut truncated = false;
    let lim = (max_nodes.max(1), max_depth);
    let mut root = walk_into(win.clone(), 0, origin, lim, &names, &mut elements, &mut truncated);
    for m in children_of(app.0, "AXChildren") {
        if attr_str(m.0, "AXRole").as_deref() == Some("AXMenu") && elements.len() < lim.0 {
            root.children.push(walk_into(
                m,
                1,
                origin,
                lim,
                &names,
                &mut elements,
                &mut truncated,
            ));
        }
    }
    Walk {
        root,
        elements,
        truncated,
    }
}

/// Windows walked at least once by this agent: macOS builds some nodes lazily on the first AX
/// query of a window (M1 lesson 1), so the first walk is followed by a second one.
static WARMED: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

/// Walk a window once more after its first-ever walk in this agent (M1 lesson 1).
pub fn warm(ae: &Ax, win: &Ax, max_nodes: usize, max_depth: usize) {
    let cg = window_id(win);
    let first = {
        let mut g = WARMED.lock().unwrap();
        g.get_or_insert_with(HashSet::new).insert(cg)
    };
    if first && cg != 0 {
        let _ = walk(ae, win, max_nodes, max_depth);
        std::thread::sleep(Duration::from_millis(400));
    }
}

pub fn snapshot_of(
    app: AppInfo,
    ae: &Ax,
    win: &Ax,
    max_nodes: usize,
    max_depth: usize,
    mode: &str,
) -> (Snapshot, Walk) {
    let cg = window_id(win);
    warm(ae, win, max_nodes, max_depth);
    let t = Instant::now();
    let w = walk(ae, win, max_nodes, max_depth);
    let walk_ms = t.elapsed().as_millis() as u64;
    let window = WindowInfo {
        title: attr_str(win.0, "AXTitle").unwrap_or_default(),
        frame: screen_frame(win.0).unwrap_or_default(),
        cg_window_id: cg,
    };
    let origin = (window.frame.x, window.frame.y);
    let popups = popup_infos(ae, app.pid, origin);
    let custom = axle_core::custom::custom_regions(&w.root);
    let snap = Snapshot {
        app,
        window,
        root: w.root.clone(),
        walk_ms,
        truncated: w.truncated,
        mode: mode.to_string(),
        custom,
        popups,
    };
    (snap, w)
}

/// The app's pop-ups in window points of the window at `origin`, with how much AX each has:
/// a matching AX window is counted; else an open menu of the app (already in the walk) counts.
pub fn popup_infos(ae: &Ax, pid: i32, origin: (f64, f64)) -> Vec<axle_proto::Popup> {
    let pops = crate::apps::popups(pid);
    if pops.is_empty() {
        return vec![];
    }
    let wins = children_of(ae.0, "AXWindows");
    let menus: usize = children_of(ae.0, "AXChildren")
        .iter()
        .filter(|m| attr_str(m.0, "AXRole").as_deref() == Some("AXMenu"))
        .map(|m| count_nodes(m, 300))
        .sum();
    pops.iter()
        .map(|p| {
            let ax_nodes = match wins.iter().find(|w| window_id(w) == p.id) {
                Some(w) => count_nodes(w, 300).saturating_sub(1),
                None => menus,
            };
            axle_proto::Popup {
                id: p.id,
                frame: Rect::new(p.frame.x - origin.0, p.frame.y - origin.1, p.frame.w, p.frame.h),
                layer: p.layer as i32,
                ax_nodes,
            }
        })
        .collect()
}

/// Elements under `e`, itself included, up to `cap`.
fn count_nodes(e: &Ax, cap: usize) -> usize {
    let mut n = 0;
    let mut stack = vec![e.clone()];
    while let Some(x) = stack.pop() {
        n += 1;
        if n >= cap {
            break;
        }
        stack.extend(children_of(x.0, "AXChildren"));
    }
    n
}

#[cfg(test)]
mod value_tests {
    use super::*;

    #[test]
    fn a_long_value_keeps_its_start_and_its_newest_end() {
        let log: String = (0..2000).map(|k| format!("line {k}\n")).collect();
        let v = clip_value(log.clone());
        assert!(v.chars().count() <= MAX_VALUE_CHARS + 3);
        assert!(v.starts_with("line 0\n"));
        assert!(
            v.ends_with("line 1999\n"),
            "the newest lines stay, so wait_for sees them"
        );
        assert!(v.contains("\n…\n"));
        assert_eq!(clip_value("short".into()), "short");
    }

    #[test]
    fn default_window_selection_prefers_focused_then_main_then_visible_standard_window() {
        let mk = |id: u32, is_standard: bool, minimized: bool, non_empty: bool| WindowCandidate {
            id,
            is_standard,
            minimized,
            non_empty,
        };
        let wins = [
            mk(10, false, false, true), // utility/helper panel
            mk(11, true, true, true),   // minimized standard window
            mk(12, true, false, false), // empty/hidden standard window
            mk(13, true, false, true),  // visible standard window
            mk(14, true, false, true),  // second visible standard window
        ];

        // Focused window wins when present.
        assert_eq!(select_default_window_index(Some(14), Some(13), &wins), Some(4));
        // Main window wins when focused is absent or zero.
        assert_eq!(select_default_window_index(None, Some(13), &wins), Some(3));
        assert_eq!(select_default_window_index(Some(0), Some(13), &wins), Some(3));
        // Without focused/main, skips panel/minimized/empty and selects first visible standard window.
        assert_eq!(select_default_window_index(None, None, &wins), Some(3));
        // Falls back to first non-minimized non-empty non-standard window if no visible standard exists.
        assert_eq!(select_default_window_index(None, None, &wins[..3]), Some(0));
        // Falls back to index 0 if all windows are minimized/empty.
        assert_eq!(select_default_window_index(None, None, &wins[1..3]), Some(0));
        // Empty list returns None.
        assert_eq!(select_default_window_index(Some(10), Some(11), &[]), None);
    }

    #[test]
    fn visible_rows_optimization_applies_only_to_tables_and_outlines() {
        assert!(uses_visible_rows("AXTable"));
        assert!(uses_visible_rows("AXOutline"));
        assert!(!uses_visible_rows("AXList"));
        assert!(!uses_visible_rows("AXScrollArea"));
        assert!(!uses_visible_rows("AXWindow"));
        assert!(!visible_rows_omitted(5, Some(5)));
        assert!(!visible_rows_omitted(5, Some(3)));
        assert!(visible_rows_omitted(5, Some(6)));
        assert!(!visible_rows_omitted(5, None));
    }
}
