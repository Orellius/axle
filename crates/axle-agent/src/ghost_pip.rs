//! Live Picture-in-Picture (`NSPanel`) preview of the Ghost Display (decision 0008b).
//!
//! Displays a live ~5 fps preview of the attached Ghost Display window directly from
//! `stream_watch`'s in-RAM BGRA frames (zero duplicate `SCStream` creation). When no window
//! is attached, renders a clean `"No window on Ghost Display"` empty state without starting
//! any capture stream.
//!
//! Safety invariants:
//! - `sharingType = NSWindowSharingNone (0)` unconditionally (never leaks into ScreenCaptureKit
//!   or Vision OCR).
//! - Non-activating floating panel (`NSWindowStyleMaskNonactivatingPanel`, `NSFloatingWindowLevel`
//!   level 3, `canBecomeKeyWindow = NO`, `canBecomeMainWindow = NO`) so peeking or clicking
//!   `Pull Back` / `Close` never steals focus from the user's active app.
//! - Clean teardown on `hide()`, `teardown_on_main()`, `teardown_sync()`, `ghost_display::destroy`,
//!   and `shutdown` without leaking background threads or AppKit panels.

// Public Topbar / `menubar_hooks` entrypoints (`show`, `toggle`, `is_open`, `status_summary`,
// `teardown_on_main`) are wired into `menubar.rs` when Wave 1 and Wave 2 integrate.
#![allow(dead_code)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use axle_core::Rect;
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use crate::ax::class;
use crate::ui::{ns, on_main, P, R, S};
use crate::{ghost_display, logf, stream_watch};

// ---------- Geometry, chrome palette & safety constants ----------

/// PiP floating panel width in points.
pub const PIP_WIDTH_PT: f64 = 360.0;
/// PiP floating panel height in points.
pub const PIP_HEIGHT_PT: f64 = 248.0;
/// Margin from bottom-right edges of `NSScreen.mainScreen.visibleFrame`.
const PIP_MARGIN_PT: f64 = 16.0;
/// Top header bar height in points.
const HEADER_H_PT: f64 = 30.0;
/// Bottom toolbar height in points.
const TOOLBAR_H_PT: f64 = 38.0;
/// Horizontal padding around the preview viewport.
const PREVIEW_PAD_X_PT: f64 = 8.0;
/// Preview viewport dimensions in points (`344 × 180` pt).
const PREVIEW_W_PT: f64 = PIP_WIDTH_PT - PREVIEW_PAD_X_PT * 2.0;
const PREVIEW_H_PT: f64 = PIP_HEIGHT_PT - HEADER_H_PT - TOOLBAR_H_PT;
/// Preview viewport backing resolution (`@2x` Retina).
const PREVIEW_PX_W: u32 = 688;
const PREVIEW_PX_H: u32 = 360;
/// Full chrome card backing resolution (`@2x` Retina of `360 × 248` pt).
const CHROME_PX_W: usize = 720;
const CHROME_PX_H: usize = 496;

/// `NSWindowSharingNone (0)`: unconditionally hides the PiP panel from ScreenCaptureKit and OCR.
pub const PIP_SHARING_TYPE: usize = 0;
/// `NSFloatingWindowLevel` (3): floats above normal app windows, below prompt (8) and overlay (25).
pub const PIP_WINDOW_LEVEL: isize = 3;
/// Borderless + `NSWindowStyleMaskNonactivatingPanel (1 << 7)`.
pub const PIP_STYLE_MASK: usize = 1usize << 7;
/// `canJoinAllSpaces (1) | fullScreenAuxiliary (1 << 8)`.
const PIP_COLLECTION_BEHAVIOR: usize = 1usize | (1 << 8);

/// Live preview refresh cadence (~5 fps).
const REFRESH_INTERVAL: Duration = Duration::from_millis(200);
/// Empty-state viewport text shown when no window is attached to a Ghost Display.
pub const EMPTY_STATE_TEXT: &str = "No window on Ghost Display";

/// Dark steel matte fill behind letterboxed frames (`#080d14`, opaque).
pub const MATTE_RGBA: [u8; 4] = [8, 13, 20, 255];

const TAG_CHROME_BG: isize = 301;
const TAG_HEADER_TITLE: isize = 302;
const TAG_HEADER_BADGE: isize = 303;
const TAG_PREVIEW_IMG: isize = 304;
const TAG_EMPTY_LABEL: isize = 305;
const TAG_FOOTER_STATUS: isize = 306;
const TAG_BTN_PULL_BACK: isize = 307;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
    fn CGColorSpaceRelease(space: *const c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *const c_void;
    fn CGContextRelease(ctx: *mut c_void);
    fn CGImageRelease(img: *const c_void);
    fn CGContextSetAllowsAntialiasing(ctx: *mut c_void, allow: bool);
    fn CGContextSetShouldAntialias(ctx: *mut c_void, should: bool);
    fn CGContextSetRGBFillColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    fn CGContextSetRGBStrokeColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    fn CGContextSetLineWidth(ctx: *mut c_void, w: f64);
    fn CGContextBeginPath(ctx: *mut c_void);
    fn CGContextMoveToPoint(ctx: *mut c_void, x: f64, y: f64);
    fn CGContextAddLineToPoint(ctx: *mut c_void, x: f64, y: f64);
    fn CGContextAddArcToPoint(ctx: *mut c_void, x1: f64, y1: f64, x2: f64, y2: f64, r: f64);
    fn CGContextClosePath(ctx: *mut c_void);
    fn CGContextAddArc(ctx: *mut c_void, x: f64, y: f64, radius: f64, start: f64, end: f64, clockwise: i32);
    fn CGContextFillPath(ctx: *mut c_void);
    fn CGContextStrokePath(ctx: *mut c_void);
}

/// `kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big` (RGBA8).
const BITMAP_INFO_RGBA: u32 = 1;

// ---------- Pure geometry, downscaling, chrome & status helpers (100% headless-tested) ----------

/// Pure descriptor of the PiP panel's security & windowing configuration (verified by unit tests).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PipPanelSpec {
    pub width_pt: f64,
    pub height_pt: f64,
    pub sharing_type: usize,
    pub window_level: isize,
    pub style_mask: usize,
    pub non_activating: bool,
    pub draggable: bool,
}

/// Return the immutable safety & geometry specification enforced when constructing the PiP panel.
pub const fn pip_panel_spec() -> PipPanelSpec {
    PipPanelSpec {
        width_pt: PIP_WIDTH_PT,
        height_pt: PIP_HEIGHT_PT,
        sharing_type: PIP_SHARING_TYPE,
        window_level: PIP_WINDOW_LEVEL,
        style_mask: PIP_STYLE_MASK,
        non_activating: (PIP_STYLE_MASK & (1usize << 7)) != 0,
        draggable: true,
    }
}

/// Compute the Cocoa bottom-left origin placing a `panel_w × panel_h` panel in the bottom-right
/// corner of `visible_frame` with `margin` points of inset (clamped safely if the screen is tiny).
pub fn bottom_right_pip_origin(visible_frame: Rect, panel_w: f64, panel_h: f64, margin: f64) -> (f64, f64) {
    let m = margin.max(0.0);
    let max_x = (visible_frame.w - panel_w).max(0.0);
    let x = visible_frame.x + (visible_frame.w - panel_w - m).clamp(0.0, max_x);
    let max_y = (visible_frame.h - panel_h).max(0.0);
    let y = visible_frame.y + m.min(max_y);
    (x, y)
}

/// Pure aspect-fit letterbox geometry: returns centered `(x, y, w, h)` inside `dst_w × dst_h`
/// preserving `src_w : src_h` aspect ratio without clipping or overflow.
/// Returns `(0, 0, 0, 0)` when any input dimension is `0`.
pub fn preview_fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, 0, 0);
    }
    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw = dst_w as u64;
    let dh = dst_h as u64;

    let (fit_w, fit_h) = if sw * dh >= dw * sh {
        // Source is wider than (or equal to) destination -> fill width, letterbox top/bottom.
        let h = ((dw * sh + sw / 2) / sw).clamp(1, dh);
        (dw, h)
    } else {
        // Source is taller than destination -> fill height, pillarbox left/right.
        let w = ((dh * sw + sh / 2) / sh).clamp(1, dw);
        (w, dh)
    };

    let x = ((dw - fit_w) / 2) as u32;
    let y = ((dh - fit_h) / 2) as u32;
    (x, y, fit_w as u32, fit_h as u32)
}

/// Pure Rust BGRA8 -> RGBA8 aspect-fit preview downscaler with dark steel letterboxing.
///
/// Reads tightly packed or stride-padded (`src_bpr >= src_w * 4`) CoreVideo BGRA8 frames and
/// produces an opaque `dst_w × dst_h × 4` RGBA8 buffer with 2×2 sub-cell box filtering inside
/// the centered [`preview_fit_rect`]. Never panics on invalid or truncated input buffers.
pub fn downscale_bgra_preview(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    src_bpr: usize,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut out = vec![0u8; dw * dh * 4];
    for px in out.chunks_exact_mut(4) {
        px.copy_from_slice(&MATTE_RGBA);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let min_row_bytes = sw.saturating_mul(4);
    if sw == 0 || sh == 0 || src_bpr < min_row_bytes {
        return out;
    }
    let needed = (sh - 1).saturating_mul(src_bpr).saturating_add(min_row_bytes);
    if src_bgra.len() < needed {
        return out;
    }

    let (ox, oy, rw, rh) = preview_fit_rect(src_w, src_h, dst_w, dst_h);
    if rw == 0 || rh == 0 {
        return out;
    }

    let ox = ox as usize;
    let oy = oy as usize;
    let rw_f = rw as f64;
    let rh_f = rh as f64;
    let sw_f = sw as f64;
    let sh_f = sh as f64;
    let max_sx = sw - 1;
    let max_sy = sh - 1;

    for dy in 0..(rh as usize) {
        let sy_a = ((((dy as f64) + 0.25) * sh_f / rh_f) as usize).min(max_sy);
        let sy_b = ((((dy as f64) + 0.75) * sh_f / rh_f) as usize).min(max_sy);
        let row_a = sy_a * src_bpr;
        let row_b = sy_b * src_bpr;
        let dst_row = (oy + dy) * dw * 4;

        for dx in 0..(rw as usize) {
            let sx_a = ((((dx as f64) + 0.25) * sw_f / rw_f) as usize).min(max_sx);
            let sx_b = ((((dx as f64) + 0.75) * sw_f / rw_f) as usize).min(max_sx);

            let i00 = row_a + sx_a * 4;
            let i10 = row_a + sx_b * 4;
            let i01 = row_b + sx_a * 4;
            let i11 = row_b + sx_b * 4;

            // BGRA -> RGBA with 4-tap average (rounding +2 before >> 2).
            let b = (src_bgra[i00] as u32 + src_bgra[i10] as u32 + src_bgra[i01] as u32 + src_bgra[i11] as u32 + 2) >> 2;
            let g = (src_bgra[i00 + 1] as u32
                + src_bgra[i10 + 1] as u32
                + src_bgra[i01 + 1] as u32
                + src_bgra[i11 + 1] as u32
                + 2)
                >> 2;
            let r = (src_bgra[i00 + 2] as u32
                + src_bgra[i10 + 2] as u32
                + src_bgra[i01 + 2] as u32
                + src_bgra[i11 + 2] as u32
                + 2)
                >> 2;

            let di = dst_row + (ox + dx) * 4;
            out[di] = r as u8;
            out[di + 1] = g as u8;
            out[di + 2] = b as u8;
            out[di + 3] = 255;
        }
    }

    out
}

/// Format a concise status summary string for `menubar_hooks` / diagnostics.
pub fn format_pip_status(open: bool, attached_app: Option<&str>, attached_count: usize) -> String {
    if !open {
        return "PiP closed".into();
    }
    match attached_app {
        Some(app) if attached_count > 1 => {
            format!("PiP open · {} (+{})", axle_core::serialize::clip(app, 22), attached_count - 1)
        }
        Some(app) => format!("PiP open · {}", axle_core::serialize::clip(app, 24)),
        None => "PiP open · empty".into(),
    }
}

/// Format the panel header title and footer subtitle.
pub fn format_pip_labels(attached_app: Option<&str>, attached_count: usize, dims_pt: Option<(f64, f64)>) -> (String, String) {
    match attached_app {
        Some(app) => {
            let short = axle_core::serialize::clip(app, 26);
            let title = format!("Ghost · {short}");
            let mut footer = if attached_count == 1 {
                "1 window".to_string()
            } else {
                format!("{attached_count} windows")
            };
            if let Some((w, h)) = dims_pt {
                footer.push_str(&format!(" · {:.0}×{:.0}", w.round(), h.round()));
            }
            (title, footer)
        }
        None => ("Ghost Display".into(), "Attach a window to preview".into()),
    }
}

// ---------- CoreGraphics @2x dark steel chrome renderer (headless-testable) ----------

unsafe fn add_rounded_rect(ctx: *mut c_void, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5);
    CGContextBeginPath(ctx);
    CGContextMoveToPoint(ctx, x + r, y);
    CGContextAddArcToPoint(ctx, x + w, y, x + w, y + h, r);
    CGContextAddArcToPoint(ctx, x + w, y + h, x, y + h, r);
    CGContextAddArcToPoint(ctx, x, y + h, x, y, r);
    CGContextAddArcToPoint(ctx, x, y, x + w, y, r);
    CGContextClosePath(ctx);
}

/// Render Axle's dark steel chrome backdrop (`@2x` 720×496 px RGBA) for the Ghost PiP panel.
pub(crate) fn render_pip_chrome_rgba(live: bool) -> Vec<u8> {
    let mut buf = vec![0u8; CHROME_PX_W * CHROME_PX_H * 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            CHROME_PX_W,
            CHROME_PX_H,
            8,
            CHROME_PX_W * 4,
            space,
            BITMAP_INFO_RGBA,
        );
        if !ctx.is_null() {
            CGContextSetAllowsAntialiasing(ctx, true);
            CGContextSetShouldAntialias(ctx, true);
            let w = CHROME_PX_W as f64;
            let h = CHROME_PX_H as f64;
            let pad = 2.0;
            let radius = 22.0;

            // 1. Deep steel-charcoal panel body (#0f1724 @ 0.96).
            CGContextSetRGBFillColor(ctx, 0.059, 0.090, 0.141, 0.96);
            add_rounded_rect(ctx, pad, pad, w - pad * 2.0, h - pad * 2.0, radius);
            CGContextFillPath(ctx);

            // 2. Recessed dark matte viewport well (#080d14).
            let vx = PREVIEW_PAD_X_PT * 2.0;
            let vy = TOOLBAR_H_PT * 2.0;
            let vw = PREVIEW_W_PT * 2.0;
            let vh = PREVIEW_H_PT * 2.0;
            CGContextSetRGBFillColor(ctx, 0.031, 0.051, 0.078, 1.0);
            add_rounded_rect(ctx, vx, vy, vw, vh, 10.0);
            CGContextFillPath(ctx);

            // Subtle viewport hairline.
            CGContextSetRGBStrokeColor(ctx, 0.310, 0.702, 1.000, if live { 0.28 } else { 0.14 });
            CGContextSetLineWidth(ctx, 1.5);
            add_rounded_rect(ctx, vx + 0.75, vy + 0.75, vw - 1.5, vh - 1.5, 10.0);
            CGContextStrokePath(ctx);

            // 3. Outer steel-ice rim matching Axle's Activity Pill (#4fb3ff).
            CGContextSetRGBStrokeColor(ctx, 0.310, 0.702, 1.000, if live { 0.58 } else { 0.28 });
            CGContextSetLineWidth(ctx, 2.0);
            add_rounded_rect(ctx, pad + 1.0, pad + 1.0, w - (pad + 1.0) * 2.0, h - (pad + 1.0) * 2.0, radius - 1.0);
            CGContextStrokePath(ctx);

            // 4. Header status dot (top-left, Cocoa bottom-up y = h - 30px).
            let (dx, dy) = (26.0, h - HEADER_H_PT);
            if live {
                CGContextSetRGBFillColor(ctx, 0.310, 0.702, 1.000, 0.28);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 10.0, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);

                CGContextSetRGBFillColor(ctx, 0.310, 0.702, 1.000, 1.0);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 5.5, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);
            } else {
                CGContextSetRGBFillColor(ctx, 0.392, 0.455, 0.545, 0.90);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 5.0, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);
            }

            CGContextRelease(ctx);
        }
        if !space.is_null() {
            CGColorSpaceRelease(space);
        }
    }
    buf
}

unsafe fn rgba_to_nsimage(mut rgba: Vec<u8>, px_w: usize, px_h: usize, pt_w: f64, pt_h: f64) -> *mut AnyObject {
    let space = CGColorSpaceCreateDeviceRGB();
    let ctx = CGBitmapContextCreate(
        rgba.as_mut_ptr() as *mut c_void,
        px_w,
        px_h,
        8,
        px_w * 4,
        space,
        BITMAP_INFO_RGBA,
    );
    let cg_img = if ctx.is_null() { std::ptr::null() } else { CGBitmapContextCreateImage(ctx) };
    if !ctx.is_null() {
        CGContextRelease(ctx);
    }
    if !space.is_null() {
        CGColorSpaceRelease(space);
    }
    if cg_img.is_null() {
        return std::ptr::null_mut();
    }
    let img: *mut AnyObject = msg_send![class(c"NSImage"), alloc];
    let img: *mut AnyObject = msg_send![img, initWithCGImage: cg_img, size: S { w: pt_w, h: pt_h }];
    CGImageRelease(cg_img);
    img
}

// ---------- Thread-safe lifecycle & refresh worker ----------

struct PipState {
    open: bool,
    epoch: u64,
    worker_alive: bool,
    worker_id: u64,
    active_app: Option<String>,
    attached_count: usize,
}

impl PipState {
    /// Claim responsibility for spawning a new refresh worker if none is currently alive.
    /// Returns `Some(new_worker_id)` when the caller must spawn a thread, or `None` if an
    /// existing worker is already running and will pick up the latest state.
    fn claim_spawn(&mut self) -> Option<u64> {
        if self.worker_alive {
            return None;
        }
        self.worker_alive = true;
        self.worker_id = match self.worker_id.wrapping_add(1) {
            0 => 1,
            v => v,
        };
        Some(self.worker_id)
    }

    /// Mark worker `id` finished. Ignores stale teardown from an older worker so a dying
    /// thread's `WorkerAliveGuard::drop` can NEVER clobber a newly spawned worker's state.
    fn finish_worker(&mut self, id: u64) {
        if self.worker_id == id {
            self.worker_alive = false;
        }
    }
}

static STATE: OnceLock<(Mutex<PipState>, Condvar)> = OnceLock::new();
static WORKER: OnceLock<Mutex<Option<JoinHandle<()>>>> = OnceLock::new();
/// Active epoch authorized to mutate the main-thread panel (`0` when closed / tearing down).
static LIVE_EPOCH: AtomicU64 = AtomicU64::new(0);

static PIP_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CHROME_IMG_LIVE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CHROME_IMG_EMPTY: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static PIP_WINDOW_ID: AtomicU32 = AtomicU32::new(0);

fn state() -> &'static (Mutex<PipState>, Condvar) {
    STATE.get_or_init(|| {
        (
            Mutex::new(PipState {
                open: false,
                epoch: 0,
                worker_alive: false,
                worker_id: 0,
                active_app: None,
                attached_count: 0,
            }),
            Condvar::new(),
        )
    })
}

/// RAII guard ensuring `PipState::worker_alive` resets to `false` on panic or normal exit
/// ONLY when this worker is still the current `worker_id`.
struct WorkerAliveGuard {
    id: u64,
}
impl Drop for WorkerAliveGuard {
    fn drop(&mut self) {
        let (lock, cv) = state();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.finish_worker(self.id);
        cv.notify_all();
    }
}

fn worker_slot() -> &'static Mutex<Option<JoinHandle<()>>> {
    WORKER.get_or_init(|| Mutex::new(None))
}

fn should_apply_epoch(epoch: u64) -> bool {
    epoch != 0 && LIVE_EPOCH.load(Ordering::SeqCst) == epoch
}

fn next_epoch(cur: u64) -> u64 {
    match cur.wrapping_add(1) {
        0 => 1,
        v => v,
    }
}

/// Show the Ghost Display Live PiP preview panel and start its ~5 fps RAM-frame refresh loop.
pub fn show() {
    let (epoch, spawn_id) = {
        let (lock, cv) = state();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.open {
            let ep = st.epoch;
            let spawn = st.claim_spawn();
            cv.notify_all();
            (ep, spawn)
        } else {
            st.open = true;
            st.epoch = next_epoch(st.epoch);
            let ep = st.epoch;
            LIVE_EPOCH.store(ep, Ordering::SeqCst);
            let spawn = st.claim_spawn();
            cv.notify_all();
            (ep, spawn)
        }
    };

    on_main(Box::new(move || unsafe { show_panel_on_main(epoch) }));

    if let Some(worker_id) = spawn_id {
        let mut slot = worker_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = slot.take() {
            let _ = old.join();
        }
        match std::thread::Builder::new()
            .name("axle-ghost-pip".into())
            .spawn(move || pip_refresh_loop(worker_id))
        {
            Ok(h) => *slot = Some(h),
            Err(_) => {
                let (lock, cv) = state();
                lock.lock().unwrap_or_else(|e| e.into_inner()).finish_worker(worker_id);
                cv.notify_all();
            }
        }
    }
    crate::menubar::refresh_status();
}

/// Hide the Ghost Display Live PiP preview panel and stop its refresh thread cleanly.
pub fn hide() {
    let was_open = {
        let (lock, cv) = state();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let prev = st.open;
        st.open = false;
        st.epoch = next_epoch(st.epoch);
        st.active_app = None;
        st.attached_count = 0;
        LIVE_EPOCH.store(0, Ordering::SeqCst);
        cv.notify_all();
        prev
    };
    if was_open || !PIP_PANEL.load(Ordering::SeqCst).is_null() {
        on_main(Box::new(|| unsafe { hide_panel_on_main() }));
    }
    crate::menubar::refresh_status();
}

/// Toggle the Ghost Display Live PiP preview panel; returns the new open state (`true` = open).
pub fn toggle() -> bool {
    if is_open() {
        hide();
        false
    } else {
        show();
        true
    }
}

/// True while the Ghost Display Live PiP preview panel is open.
pub fn is_open() -> bool {
    STATE.get().is_some_and(|(lock, _)| lock.lock().unwrap_or_else(|e| e.into_inner()).open)
}

/// Human-readable status string for Topbar menus and diagnostics.
pub fn status_summary() -> String {
    let Some((lock, _)) = STATE.get() else {
        return format_pip_status(false, None, 0);
    };
    let st = lock.lock().unwrap_or_else(|e| e.into_inner());
    format_pip_status(st.open, st.active_app.as_deref(), st.attached_count)
}

/// Window ID of the PiP panel if currently allocated (0 otherwise).
#[allow(dead_code)]
pub fn pip_window_id() -> u32 {
    PIP_WINDOW_ID.load(Ordering::SeqCst)
}

/// Tear down the PiP panel and cached AppKit images on the main thread (safe even if never opened).
pub fn teardown_on_main() {
    if let Some((lock, cv)) = STATE.get() {
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.open = false;
        st.epoch = next_epoch(st.epoch);
        st.active_app = None;
        st.attached_count = 0;
        LIVE_EPOCH.store(0, Ordering::SeqCst);
        cv.notify_all();
    }
    unsafe {
        let panel = PIP_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
        PIP_WINDOW_ID.store(0, Ordering::SeqCst);
        if !panel.is_null() {
            let _: () = msg_send![panel, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![panel, close];
            let _: () = msg_send![panel, release];
        }
        for slot in [&CHROME_IMG_LIVE, &CHROME_IMG_EMPTY] {
            let img = slot.swap(std::ptr::null_mut(), Ordering::SeqCst);
            if !img.is_null() {
                let _: () = msg_send![img, release];
            }
        }
    }
}

/// Thread-safe synchronous teardown called during `shutdown` or emergency stop.
/// Instant no-op when PiP was never opened (zero AppKit / dispatch calls in headless tests).
pub fn teardown_sync() {
    if let Some((lock, cv)) = STATE.get() {
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.open = false;
        st.epoch = next_epoch(st.epoch);
        st.active_app = None;
        st.attached_count = 0;
        LIVE_EPOCH.store(0, Ordering::SeqCst);
        cv.notify_all();
    }
    if let Some(slot) = WORKER.get() {
        if let Some(handle) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
    if PIP_PANEL.load(Ordering::SeqCst).is_null()
        && CHROME_IMG_LIVE.load(Ordering::SeqCst).is_null()
        && CHROME_IMG_EMPTY.load(Ordering::SeqCst).is_null()
    {
        return;
    }
    let is_main: bool = unsafe { msg_send![class(c"NSThread"), isMainThread] };
    if is_main {
        teardown_on_main();
    } else {
        let (tx, rx) = mpsc::channel();
        on_main(Box::new(move || {
            teardown_on_main();
            let _ = tx.send(());
        }));
        let _ = rx.recv_timeout(Duration::from_millis(300));
    }
}

fn pip_refresh_loop(my_worker_id: u64) {
    let _alive_guard = WorkerAliveGuard { id: my_worker_id };
    let mut last_epoch = 0u64;
    let mut last_rendered: Option<(u32, u64)> = None;
    let mut last_empty = false;

    loop {
        let epoch = {
            let (lock, _) = state();
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.open {
                st.finish_worker(my_worker_id);
                return;
            }
            st.epoch
        };

        if epoch != last_epoch {
            last_epoch = epoch;
            last_rendered = None;
            last_empty = false;
        }

        let (_, attached_count) = ghost_display::active_summary();
        let attached = ghost_display::first_attached_window();

        {
            let (lock, _) = state();
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.open {
                st.finish_worker(my_worker_id);
                return;
            }
            if st.epoch != epoch {
                // Re-opened under a new epoch while querying: immediately loop for the new epoch.
                continue;
            }
            st.active_app = attached.as_ref().map(|w| w.app_name.clone());
            st.attached_count = attached_count;
        }

        match attached {
            None => {
                if !last_empty || last_rendered.is_some() {
                    last_rendered = None;
                    last_empty = true;
                    on_main(Box::new(move || unsafe { show_empty_on_main(epoch) }));
                }
            }
            Some(att) => {
                last_empty = false;
                // Reuse existing SCStream (never duplicates an active stream!).
                let wid = att.window_id;
                let frame = if stream_watch::is_watching(wid) {
                    stream_watch::latest_frame(wid)
                } else {
                    match stream_watch::ensure_watching(wid) {
                        Ok(_) => stream_watch::latest_frame(wid),
                        Err(_) => None,
                    }
                };
                if let Some(frame) = frame {
                    let key = (wid, frame.generation);
                    if last_rendered != Some(key) {
                        last_rendered = Some(key);
                        let rgba = downscale_bgra_preview(
                            &frame.bgra,
                            frame.width_px,
                            frame.height_px,
                            frame.bytes_per_row,
                            PREVIEW_PX_W,
                            PREVIEW_PX_H,
                        );
                        let (title, footer) = format_pip_labels(
                            Some(&att.app_name),
                            attached_count.max(1),
                            Some((frame.width_pt, frame.height_pt)),
                        );
                        on_main(Box::new(move || unsafe {
                            update_frame_on_main(epoch, rgba, title, footer)
                        }));
                    }
                } else if last_rendered.is_none() {
                    // Window attached, awaiting first frame from stream_watch.
                    let (title, footer) = format_pip_labels(
                        Some(&att.app_name),
                        attached_count.max(1),
                        Some((att.attached_frame.w, att.attached_frame.h)),
                    );
                    on_main(Box::new(move || unsafe { show_connecting_on_main(epoch, title, footer) }));
                }
            }
        }

        // Wait up to REFRESH_INTERVAL (~5 fps), waking instantaneously on hide()/show()/teardown().
        let (lock, cv) = state();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !st.open {
            st.finish_worker(my_worker_id);
            return;
        }
        if st.epoch == epoch {
            let (st2, _) = cv.wait_timeout(st, REFRESH_INTERVAL).unwrap_or_else(|e| e.into_inner());
            st = st2;
            if !st.open {
                st.finish_worker(my_worker_id);
                return;
            }
        }
    }
}

// ---------- AppKit panel, controls & main-thread rendering ----------

unsafe extern "C-unwind" fn pip_can_become_key(_this: *mut AnyObject, _sel: Sel) -> Bool {
    Bool::NO
}

unsafe extern "C-unwind" fn pip_can_become_main(_this: *mut AnyObject, _sel: Sel) -> Bool {
    Bool::NO
}

fn pip_panel_class() -> &'static AnyClass {
    static CLS: OnceLock<&'static AnyClass> = OnceLock::new();
    CLS.get_or_init(|| match ClassBuilder::new(c"AxleGhostPipPanel", class(c"NSPanel")) {
        Some(mut b) => {
            unsafe {
                b.add_method(
                    sel!(canBecomeKeyWindow),
                    pip_can_become_key as unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Bool,
                );
                b.add_method(
                    sel!(canBecomeMainWindow),
                    pip_can_become_main as unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Bool,
                );
            }
            b.register()
        }
        None => class(c"AxleGhostPipPanel"),
    })
}

unsafe extern "C-unwind" fn on_pull_back(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    hide();
    // Run AX window restoration off the main AppKit thread so the UI stays instant.
    std::thread::spawn(|| {
        let res = ghost_display::pull_all_to_main();
        logf!("ghost_pip: Pull Back restored {} window(s)", res.restored.len());
        crate::menubar::refresh_status();
    });
}

unsafe extern "C-unwind" fn on_close_pip(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    hide();
}

fn pip_controller() -> *mut AnyObject {
    static CTRL: OnceLock<usize> = OnceLock::new();
    *CTRL.get_or_init(|| {
        let cls: &'static AnyClass = match ClassBuilder::new(c"AxleGhostPipController", class(c"NSObject")) {
            Some(mut b) => {
                unsafe {
                    b.add_method(
                        sel!(pullBack:),
                        on_pull_back as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
                    );
                    b.add_method(
                        sel!(closePip:),
                        on_close_pip as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
                    );
                }
                b.register()
            }
            None => class(c"AxleGhostPipController"),
        };
        let obj: *mut AnyObject = unsafe { msg_send![cls, new] };
        obj as usize
    }) as *mut AnyObject
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> R {
    R { o: P { x, y }, s: S { w, h } }
}

unsafe fn cached_chrome_on_main(live: bool) -> *mut AnyObject {
    let slot = if live { &CHROME_IMG_LIVE } else { &CHROME_IMG_EMPTY };
    let existing = slot.load(Ordering::Relaxed);
    if !existing.is_null() {
        return existing;
    }
    let img = rgba_to_nsimage(render_pip_chrome_rgba(live), CHROME_PX_W, CHROME_PX_H, PIP_WIDTH_PT, PIP_HEIGHT_PT);
    if !img.is_null() {
        slot.store(img, Ordering::Relaxed);
    }
    img
}

unsafe fn ensure_panel_on_main() -> *mut AnyObject {
    let existing = PIP_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let spec = pip_panel_spec();
    let panel: *mut AnyObject = msg_send![pip_panel_class(), alloc];
    let panel: *mut AnyObject = msg_send![
        panel,
        initWithContentRect: rect(0.0, 0.0, spec.width_pt, spec.height_pt),
        styleMask: spec.style_mask,
        backing: 2usize,
        defer: false
    ];
    let _: () = msg_send![panel, setFloatingPanel: true];
    let _: () = msg_send![panel, setLevel: spec.window_level];
    // CRITICAL M4 INVARIANT: never visible to ScreenCaptureKit or Vision OCR.
    let _: () = msg_send![panel, setSharingType: spec.sharing_type];
    let _: () = msg_send![panel, setOpaque: false];
    let clear: *mut AnyObject = msg_send![class(c"NSColor"), clearColor];
    let _: () = msg_send![panel, setBackgroundColor: clear];
    let _: () = msg_send![panel, setHasShadow: true];
    let _: () = msg_send![panel, setMovableByWindowBackground: spec.draggable];
    let _: () = msg_send![panel, setHidesOnDeactivate: false];
    let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: true];
    let _: () = msg_send![panel, setReleasedWhenClosed: false];
    let _: () = msg_send![panel, setAnimationBehavior: 2isize];
    let _: () = msg_send![panel, setCollectionBehavior: PIP_COLLECTION_BEHAVIOR];

    let content: *mut AnyObject = msg_send![panel, contentView];

    // 1. Dark steel chrome background.
    let bg: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let bg: *mut AnyObject = msg_send![bg, initWithFrame: rect(0.0, 0.0, PIP_WIDTH_PT, PIP_HEIGHT_PT)];
    let _: () = msg_send![bg, setTag: TAG_CHROME_BG];
    let img = cached_chrome_on_main(false);
    if !img.is_null() {
        let _: () = msg_send![bg, setImage: img];
    }
    let _: () = msg_send![content, addSubview: bg];
    let _: () = msg_send![bg, release];

    // 2. Header title & live badge.
    let white: *mut AnyObject = msg_send![class(c"NSColor"), whiteColor];
    let slate: *mut AnyObject = msg_send![class(c"NSColor"), colorWithRed: 0.58f64, green: 0.64f64, blue: 0.72f64, alpha: 1.0f64];
    let ice: *mut AnyObject = msg_send![class(c"NSColor"), colorWithRed: 0.31f64, green: 0.70f64, blue: 1.00f64, alpha: 1.0f64];

    let title: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns("Ghost Display")];
    let title_font: *mut AnyObject = msg_send![class(c"NSFont"), systemFontOfSize: 12.0f64, weight: 0.23f64];
    let _: () = msg_send![title, setFont: title_font];
    let _: () = msg_send![title, setTextColor: white];
    let _: () = msg_send![title, setLineBreakMode: 4isize];
    let _: () = msg_send![title, setFrame: rect(24.0, PIP_HEIGHT_PT - 23.0, PIP_WIDTH_PT - 86.0, 16.0)];
    let _: () = msg_send![title, setTag: TAG_HEADER_TITLE];
    let _: () = msg_send![content, addSubview: title];

    let badge: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns("EMPTY")];
    let badge_font: *mut AnyObject = msg_send![class(c"NSFont"), boldSystemFontOfSize: 9.5f64];
    let _: () = msg_send![badge, setFont: badge_font];
    let _: () = msg_send![badge, setTextColor: ice];
    let _: () = msg_send![badge, setAlignment: 2isize]; // right
    let _: () = msg_send![badge, setFrame: rect(PIP_WIDTH_PT - 60.0, PIP_HEIGHT_PT - 22.0, 48.0, 14.0)];
    let _: () = msg_send![badge, setTag: TAG_HEADER_BADGE];
    let _: () = msg_send![content, addSubview: badge];

    // 3. Preview viewport image view.
    let preview: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let preview: *mut AnyObject = msg_send![preview, initWithFrame: rect(PREVIEW_PAD_X_PT, TOOLBAR_H_PT, PREVIEW_W_PT, PREVIEW_H_PT)];
    let _: () = msg_send![preview, setTag: TAG_PREVIEW_IMG];
    let _: () = msg_send![content, addSubview: preview];
    let _: () = msg_send![preview, release];

    // 4. Centered empty-state label.
    let empty: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns(EMPTY_STATE_TEXT)];
    let empty_font: *mut AnyObject = msg_send![class(c"NSFont"), systemFontOfSize: 12.0f64];
    let _: () = msg_send![empty, setFont: empty_font];
    let _: () = msg_send![empty, setTextColor: slate];
    let _: () = msg_send![empty, setAlignment: 1isize]; // center
    let _: () = msg_send![empty, setFrame: rect(PREVIEW_PAD_X_PT + 12.0, TOOLBAR_H_PT + PREVIEW_H_PT * 0.5 - 10.0, PREVIEW_W_PT - 24.0, 20.0)];
    let _: () = msg_send![empty, setTag: TAG_EMPTY_LABEL];
    let _: () = msg_send![content, addSubview: empty];

    // 5. Bottom toolbar: status subtitle + native `Pull Back` and `Close` buttons.
    let footer: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns("Attach a window to preview")];
    let footer_font: *mut AnyObject = msg_send![class(c"NSFont"), systemFontOfSize: 10.5f64];
    let _: () = msg_send![footer, setFont: footer_font];
    let _: () = msg_send![footer, setTextColor: slate];
    let _: () = msg_send![footer, setLineBreakMode: 4isize];
    let _: () = msg_send![footer, setFrame: rect(12.0, 11.0, 174.0, 16.0)];
    let _: () = msg_send![footer, setTag: TAG_FOOTER_STATUS];
    let _: () = msg_send![content, addSubview: footer];

    let ctrl = pip_controller();
    let pull_btn: *mut AnyObject = msg_send![
        class(c"NSButton"),
        buttonWithTitle: ns("Pull Back"),
        target: ctrl,
        action: sel!(pullBack:)
    ];
    let _: () = msg_send![pull_btn, setKeyEquivalent: ns("")];
    let _: () = msg_send![pull_btn, setControlSize: 1usize]; // small
    let _: () = msg_send![pull_btn, setFrame: rect(PIP_WIDTH_PT - 160.0, 7.0, 86.0, 24.0)];
    let _: () = msg_send![pull_btn, setTag: TAG_BTN_PULL_BACK];
    let _: () = msg_send![content, addSubview: pull_btn];

    let close_btn: *mut AnyObject = msg_send![
        class(c"NSButton"),
        buttonWithTitle: ns("Close"),
        target: ctrl,
        action: sel!(closePip:)
    ];
    let _: () = msg_send![close_btn, setKeyEquivalent: ns("")];
    let _: () = msg_send![close_btn, setControlSize: 1usize];
    let _: () = msg_send![close_btn, setFrame: rect(PIP_WIDTH_PT - 70.0, 7.0, 60.0, 24.0)];
    let _: () = msg_send![content, addSubview: close_btn];

    // Position in bottom-right corner of main screen visibleFrame.
    let screen: *mut AnyObject = msg_send![class(c"NSScreen"), mainScreen];
    if !screen.is_null() {
        let vf: R = msg_send![screen, visibleFrame];
        let (x, y) = bottom_right_pip_origin(
            Rect::new(vf.o.x, vf.o.y, vf.s.w, vf.s.h),
            PIP_WIDTH_PT,
            PIP_HEIGHT_PT,
            PIP_MARGIN_PT,
        );
        let _: () = msg_send![panel, setFrameOrigin: P { x, y }];
    }

    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        PIP_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
    PIP_PANEL.store(panel, Ordering::SeqCst);
    panel
}

unsafe fn show_panel_on_main(epoch: u64) {
    if !should_apply_epoch(epoch) {
        return;
    }
    let panel = ensure_panel_on_main();
    // Re-assert NSWindowSharingNone before ordering front.
    let _: () = msg_send![panel, setSharingType: PIP_SHARING_TYPE];
    let _: () = msg_send![panel, orderFrontRegardless];
}

unsafe fn hide_panel_on_main() {
    // Ignore stale hide closures if the user immediately re-opened PiP.
    if LIVE_EPOCH.load(Ordering::SeqCst) != 0 {
        return;
    }
    let panel = PIP_PANEL.load(Ordering::SeqCst);
    if panel.is_null() {
        return;
    }
    let content: *mut AnyObject = msg_send![panel, contentView];
    if !content.is_null() {
        let preview: *mut AnyObject = msg_send![content, viewWithTag: TAG_PREVIEW_IMG];
        if !preview.is_null() {
            let _: () = msg_send![preview, setImage: std::ptr::null_mut::<AnyObject>()];
        }
    }
    let _: () = msg_send![panel, orderOut: std::ptr::null_mut::<AnyObject>()];
}

unsafe fn show_empty_on_main(epoch: u64) {
    if !should_apply_epoch(epoch) {
        return;
    }
    let panel = ensure_panel_on_main();
    let content: *mut AnyObject = msg_send![panel, contentView];
    if content.is_null() {
        return;
    }
    let bg: *mut AnyObject = msg_send![content, viewWithTag: TAG_CHROME_BG];
    if !bg.is_null() {
        let img = cached_chrome_on_main(false);
        if !img.is_null() {
            let _: () = msg_send![bg, setImage: img];
        }
    }
    let preview: *mut AnyObject = msg_send![content, viewWithTag: TAG_PREVIEW_IMG];
    if !preview.is_null() {
        let _: () = msg_send![preview, setImage: std::ptr::null_mut::<AnyObject>()];
    }
    let empty: *mut AnyObject = msg_send![content, viewWithTag: TAG_EMPTY_LABEL];
    if !empty.is_null() {
        let _: () = msg_send![empty, setStringValue: ns(EMPTY_STATE_TEXT)];
        let _: () = msg_send![empty, setHidden: false];
    }
    let (title_s, footer_s) = format_pip_labels(None, 0, None);
    let title: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_TITLE];
    if !title.is_null() {
        let _: () = msg_send![title, setStringValue: ns(&title_s)];
    }
    let badge: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_BADGE];
    if !badge.is_null() {
        let _: () = msg_send![badge, setStringValue: ns("EMPTY")];
    }
    let footer: *mut AnyObject = msg_send![content, viewWithTag: TAG_FOOTER_STATUS];
    if !footer.is_null() {
        let _: () = msg_send![footer, setStringValue: ns(&footer_s)];
    }
    let pull_btn: *mut AnyObject = msg_send![content, viewWithTag: TAG_BTN_PULL_BACK];
    if !pull_btn.is_null() {
        let _: () = msg_send![pull_btn, setEnabled: false];
    }
}

unsafe fn show_connecting_on_main(epoch: u64, title_s: String, footer_s: String) {
    if !should_apply_epoch(epoch) {
        return;
    }
    let panel = ensure_panel_on_main();
    let content: *mut AnyObject = msg_send![panel, contentView];
    if content.is_null() {
        return;
    }
    let title: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_TITLE];
    if !title.is_null() {
        let _: () = msg_send![title, setStringValue: ns(&title_s)];
    }
    let badge: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_BADGE];
    if !badge.is_null() {
        let _: () = msg_send![badge, setStringValue: ns("SYNC")];
    }
    let empty: *mut AnyObject = msg_send![content, viewWithTag: TAG_EMPTY_LABEL];
    if !empty.is_null() {
        let _: () = msg_send![empty, setStringValue: ns("Waiting for Ghost frame…")];
        let _: () = msg_send![empty, setHidden: false];
    }
    let footer: *mut AnyObject = msg_send![content, viewWithTag: TAG_FOOTER_STATUS];
    if !footer.is_null() {
        let _: () = msg_send![footer, setStringValue: ns(&footer_s)];
    }
    let pull_btn: *mut AnyObject = msg_send![content, viewWithTag: TAG_BTN_PULL_BACK];
    if !pull_btn.is_null() {
        let _: () = msg_send![pull_btn, setEnabled: true];
    }
}

unsafe fn update_frame_on_main(epoch: u64, rgba: Vec<u8>, title_s: String, footer_s: String) {
    if !should_apply_epoch(epoch) {
        return;
    }
    let panel = ensure_panel_on_main();
    let content: *mut AnyObject = msg_send![panel, contentView];
    if content.is_null() {
        return;
    }
    let bg: *mut AnyObject = msg_send![content, viewWithTag: TAG_CHROME_BG];
    if !bg.is_null() {
        let img = cached_chrome_on_main(true);
        if !img.is_null() {
            let _: () = msg_send![bg, setImage: img];
        }
    }
    let preview: *mut AnyObject = msg_send![content, viewWithTag: TAG_PREVIEW_IMG];
    if !preview.is_null() {
        let img = rgba_to_nsimage(rgba, PREVIEW_PX_W as usize, PREVIEW_PX_H as usize, PREVIEW_W_PT, PREVIEW_H_PT);
        if !img.is_null() {
            let _: () = msg_send![preview, setImage: img];
            let _: () = msg_send![img, release];
        }
    }
    let empty: *mut AnyObject = msg_send![content, viewWithTag: TAG_EMPTY_LABEL];
    if !empty.is_null() {
        let _: () = msg_send![empty, setHidden: true];
    }
    let title: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_TITLE];
    if !title.is_null() {
        let _: () = msg_send![title, setStringValue: ns(&title_s)];
    }
    let badge: *mut AnyObject = msg_send![content, viewWithTag: TAG_HEADER_BADGE];
    if !badge.is_null() {
        let _: () = msg_send![badge, setStringValue: ns("LIVE")];
    }
    let footer: *mut AnyObject = msg_send![content, viewWithTag: TAG_FOOTER_STATUS];
    if !footer.is_null() {
        let _: () = msg_send![footer, setStringValue: ns(&footer_s)];
    }
    let pull_btn: *mut AnyObject = msg_send![content, viewWithTag: TAG_BTN_PULL_BACK];
    if !pull_btn.is_null() {
        let _: () = msg_send![pull_btn, setEnabled: true];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_panel_spec_enforces_m4_sharing_none_and_non_activating_floating_chrome() {
        let spec = pip_panel_spec();
        assert_eq!(spec.width_pt, 360.0);
        assert_eq!(spec.height_pt, 248.0);
        assert_eq!(spec.sharing_type, 0, "PiP panel MUST enforce NSWindowSharingNone (0)");
        assert_eq!(spec.window_level, 3, "PiP panel must sit at NSFloatingWindowLevel (3)");
        assert!(spec.non_activating, "PiP panel must be non-activating");
        assert!(spec.draggable, "PiP panel must be draggable");
    }

    #[test]
    fn bottom_right_pip_origin_places_in_visible_corner_and_clamps_small_screens() {
        // Standard 1728x1050 visible frame (Dock at y=60).
        let vf = Rect::new(0.0, 60.0, 1728.0, 1050.0);
        let (x, y) = bottom_right_pip_origin(vf, 360.0, 248.0, 16.0);
        assert_eq!((x, y), (1728.0 - 360.0 - 16.0, 60.0 + 16.0));

        // External display with negative origin.
        let ext = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let (x2, y2) = bottom_right_pip_origin(ext, 360.0, 248.0, 16.0);
        assert_eq!((x2, y2), (-1920.0 + 1920.0 - 360.0 - 16.0, 16.0));

        // Tiny screen smaller than panel clamps cleanly to visible origin without negative offset.
        let tiny = Rect::new(10.0, 20.0, 200.0, 150.0);
        let (x3, y3) = bottom_right_pip_origin(tiny, 360.0, 248.0, 16.0);
        assert_eq!((x3, y3), (10.0, 20.0));
    }

    #[test]
    fn preview_fit_rect_preserves_aspect_ratio_and_centers_cleanly() {
        // Zero dimensions return empty rect safely.
        assert_eq!(preview_fit_rect(0, 100, 344, 180), (0, 0, 0, 0));
        assert_eq!(preview_fit_rect(100, 0, 344, 180), (0, 0, 0, 0));
        assert_eq!(preview_fit_rect(100, 100, 0, 180), (0, 0, 0, 0));

        // Exact aspect match (16:9 inside 320x180).
        assert_eq!(preview_fit_rect(1920, 1080, 320, 180), (0, 0, 320, 180));

        // Ultra-wide 21:9 inside 344x180 -> fills width, letterboxed top/bottom.
        let (x, y, w, h) = preview_fit_rect(2560, 1080, 344, 180);
        assert_eq!((x, w), (0, 344));
        assert!(h < 180 && h > 130, "h={h}");
        assert_eq!(y, (180 - h) / 2);
        assert!(y + h <= 180);

        // Portrait 9:16 inside 344x180 -> fills height, pillarboxed left/right.
        let (x, y, w, h) = preview_fit_rect(900, 1600, 344, 180);
        assert_eq!((y, h), (0, 180));
        assert!(w < 344 && w > 95 && w < 108, "w={w}");
        assert_eq!(x, (344 - w) / 2);
        assert!(x + w <= 344);

        // 16:9 (1920x1080) inside 344x180 (slightly wider than 16:9 -> pillarboxed to 320x180).
        assert_eq!(preview_fit_rect(1920, 1080, 344, 180), (12, 0, 320, 180));
    }

    #[test]
    fn downscale_bgra_preview_swaps_channels_letterboxes_and_handles_stride_padding() {
        // Source: 8x4 BGRA with extra 16-byte stride padding (bpr = 48 instead of 32).
        // Color: B=10, G=120, R=230, A=128 -> output RGBA inside fitted rect MUST be [230, 120, 10, 255].
        let src_w = 8u32;
        let src_h = 4u32;
        let bpr = 48usize;
        let mut src = vec![0xAAu8; src_h as usize * bpr];
        for y in 0..src_h as usize {
            for x in 0..src_w as usize {
                let off = y * bpr + x * 4;
                src[off] = 10;
                src[off + 1] = 120;
                src[off + 2] = 230;
                src[off + 3] = 128;
            }
        }
        // Destination 4x4: 2:1 source fits centered at (x=0, y=1, w=4, h=2).
        let out = downscale_bgra_preview(&src, src_w, src_h, bpr, 4, 4);
        assert_eq!(out.len(), 4 * 4 * 4);

        // Top and bottom letterbox rows (y=0, y=3) must be MATTE_RGBA.
        for y in [0usize, 3] {
            for x in 0..4usize {
                let off = (y * 4 + x) * 4;
                assert_eq!(&out[off..off + 4], &MATTE_RGBA, "row {y} col {x} must be matte");
            }
        }
        // Fitted rows (y=1, y=2) must have swapped BGRA -> RGBA with opaque alpha 255.
        for y in [1usize, 2] {
            for x in 0..4usize {
                let off = (y * 4 + x) * 4;
                assert_eq!(&out[off..off + 4], &[230, 120, 10, 255], "row {y} col {x}");
            }
        }
    }

    #[test]
    fn downscale_bgra_preview_never_panics_on_truncated_or_degenerate_input() {
        // Truncated buffer falls back cleanly to matte without panicking.
        let out = downscale_bgra_preview(&[0u8; 4], 100, 100, 400, 16, 12);
        assert_eq!(out.len(), 16 * 12 * 4);
        assert_eq!(&out[0..4], &MATTE_RGBA);
        // Zero destination returns empty Vec.
        assert!(downscale_bgra_preview(&[0u8; 16], 2, 2, 8, 0, 10).is_empty());
        // Invalid stride (< src_w * 4) falls back cleanly to matte.
        let out2 = downscale_bgra_preview(&[255u8; 64], 4, 4, 8, 4, 4);
        assert_eq!(&out2[0..4], &MATTE_RGBA);
    }

    #[test]
    fn chrome_renderer_and_status_formatters_work_headlessly() {
        let live_rgba = render_pip_chrome_rgba(true);
        let empty_rgba = render_pip_chrome_rgba(false);
        assert_eq!(live_rgba.len(), CHROME_PX_W * CHROME_PX_H * 4);
        assert_eq!(empty_rgba.len(), CHROME_PX_W * CHROME_PX_H * 4);
        assert_ne!(live_rgba, empty_rgba, "live vs empty chrome should differ visually");
        assert!(live_rgba.iter().any(|&b| b > 0));

        assert_eq!(format_pip_status(false, None, 0), "PiP closed");
        assert_eq!(format_pip_status(true, None, 0), "PiP open · empty");
        assert_eq!(format_pip_status(true, Some("RobloxStudio"), 1), "PiP open · RobloxStudio");
        assert_eq!(format_pip_status(true, Some("RobloxStudio"), 3), "PiP open · RobloxStudio (+2)");

        let (t, f) = format_pip_labels(Some("Safari"), 2, Some((1440.0, 900.0)));
        assert_eq!(t, "Ghost · Safari");
        assert_eq!(f, "2 windows · 1440×900");
        let (t0, f0) = format_pip_labels(None, 0, None);
        assert_eq!(t0, "Ghost Display");
        assert_eq!(f0, "Attach a window to preview");

        // Fresh process state starts closed and teardown_sync is an instant no-op.
        assert!(!is_open());
        assert_eq!(status_summary(), "PiP closed");
        teardown_sync();
    }

    #[test]
    fn stale_worker_guard_cannot_clobber_newer_worker_alive() {
        let mut st = PipState {
            open: true,
            epoch: 1,
            worker_alive: false,
            worker_id: 0,
            active_app: None,
            attached_count: 0,
        };
        // Worker 1 spawns.
        let id1 = st.claim_spawn().expect("first spawn must succeed");
        assert_eq!(id1, 1);
        assert!(st.worker_alive);
        assert_eq!(st.claim_spawn(), None, "duplicate spawn while alive must be rejected");

        // Worker 1 hits loop exit under lock and calls finish_worker(1), then show() races in
        // and spawns worker 2 BEFORE Worker 1's WorkerAliveGuard::drop runs!
        st.finish_worker(id1);
        assert!(!st.worker_alive);
        let id2 = st.claim_spawn().expect("second spawn must succeed after worker 1 exit");
        assert_eq!(id2, 2);
        assert!(st.worker_alive);

        // Stale WorkerAliveGuard::drop for worker 1 runs -> MUST NOT clobber worker 2!
        st.finish_worker(id1);
        assert!(st.worker_alive, "stale worker 1 drop must never clear worker 2's worker_alive");
        assert_eq!(st.worker_id, id2);
        assert_eq!(st.claim_spawn(), None, "subsequent show() must see worker 2 still alive");

        // Only worker 2 finishing clears worker_alive.
        st.finish_worker(id2);
        assert!(!st.worker_alive);
    }
}
