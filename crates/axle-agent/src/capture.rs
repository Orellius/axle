//! Window capture with ScreenCaptureKit (spike S4): one window, desktop-independent (works when
//! covered or on another Space), cropped by `sourceRect` and scaled by the output size in the
//! same call, so no resampling pass. Encoded with ImageIO. Vision OCR on top (spike S5).

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use axle_core::Rect;
use axle_proto::{ImageFormat, OcrLine};
use block2::RcBlock;
use core_foundation::base::{CFRelease, CFRetain, CFType, CFTypeRef, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use objc2::msg_send;
use objc2::runtime::AnyObject;

use crate::ax::{class, nsstr, CGPoint, CGRect, CGSize};

pub use crate::ffi_cg::CGImageRef;
use crate::ffi_cg::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpaceCreateDeviceRGB, CGColorSpaceRelease,
    CGContextDrawImage, CGContextFillRect, CGContextRelease, CGContextSetInterpolationQuality,
    CGContextSetRGBFillColor, CGContextSetRGBStrokeColor, CGContextStrokeRectWithWidth,
    CGDataProviderCopyData, CGDataProviderCreateWithCFData, CGDataProviderRelease, CGImageCreate,
    CGImageCreateWithImageInRect, CGImageGetBitsPerPixel, CGImageGetBytesPerRow, CGImageGetDataProvider,
    CGImageGetHeight, CGImageGetWidth, CGImageRelease,
};

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageDestinationCreateWithData(
        data: CFTypeRef,
        ty: CFStringRef,
        n: usize,
        opts: CFTypeRef,
    ) -> CFTypeRef;
    fn CGImageDestinationAddImage(d: CFTypeRef, i: CGImageRef, props: CFTypeRef);
    fn CGImageDestinationFinalize(d: CFTypeRef) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataCreate(alloc: *const c_void, bytes: *const u8, len: isize) -> CFTypeRef;
    fn CFDataCreateMutable(alloc: *const c_void, cap: isize) -> CFTypeRef;
    fn CFDataGetLength(d: CFTypeRef) -> isize;
    fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
}

#[link(name = "ScreenCaptureKit", kind = "framework")]
extern "C" {}
#[link(name = "Vision", kind = "framework")]
extern "C" {}

/// An owned CGImage.
pub struct Image(pub CGImageRef);
impl Drop for Image {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGImageRelease(self.0) };
        }
    }
}
impl Image {
    pub fn width(&self) -> u32 {
        unsafe { CGImageGetWidth(self.0) as u32 }
    }
    pub fn height(&self) -> u32 {
        unsafe { CGImageGetHeight(self.0) as u32 }
    }
}

pub(crate) struct Retained(pub(crate) *mut AnyObject);
impl Retained {
    pub(crate) fn as_ptr(&self) -> *mut AnyObject {
        self.0
    }
}
impl Drop for Retained {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _: () = unsafe { msg_send![self.0, release] };
        }
    }
}
unsafe impl Send for Retained {}

/// The SCWindow with this CGWindowID (retained), with its frame in global points.
pub(crate) fn find_sc_window(id: u32) -> Result<(Retained, Retained, CGRect), String> {
    sc_window(id)
}

/// The SCWindow with this CGWindowID (retained), with its frame in global points.
fn sc_window(id: u32) -> Result<(Retained, Retained, CGRect), String> {
    let (tx, rx) = mpsc::channel::<(usize, usize)>();
    let tx = Mutex::new(tx);
    let block = RcBlock::new(move |content: *mut AnyObject, err: *mut AnyObject| {
        if !content.is_null() {
            let _: *mut AnyObject = unsafe { msg_send![content, retain] };
        }
        if !err.is_null() {
            let _: *mut AnyObject = unsafe { msg_send![err, retain] };
        }
        let _ = tx.lock().unwrap().send((content as usize, err as usize));
    });
    unsafe {
        let _: () = msg_send![class(c"SCShareableContent"), getShareableContentExcludingDesktopWindows: true, onScreenWindowsOnly: false, completionHandler: &*block];
    }
    let (content, err) = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "ScreenCaptureKit did not answer within 10 s".to_string())?;
    let content = Retained(content as *mut AnyObject);
    let err = Retained(err as *mut AnyObject);
    if content.0.is_null() {
        let msg = if err.0.is_null() {
            String::new()
        } else {
            nsstr(unsafe { msg_send![err.0, localizedDescription] }).unwrap_or_default()
        };
        return Err(format!(
            "no shareable content (Screen Recording grant missing?): {msg}"
        ));
    }
    unsafe {
        let wins: *mut AnyObject = msg_send![content.0, windows];
        let n: usize = msg_send![wins, count];
        for i in 0..n {
            let w: *mut AnyObject = msg_send![wins, objectAtIndex: i];
            let wid: u32 = msg_send![w, windowID];
            if wid == id {
                let frame: CGRect = msg_send![w, frame];
                let _: *mut AnyObject = msg_send![w, retain];
                return Ok((Retained(w), content, frame));
            }
        }
    }
    Err(format!(
        "window {id} is not capturable (closed, or not a normal window)"
    ))
}

pub struct Shot {
    pub image: Image,
    /// Global-point rect the image covers.
    pub covered: Rect,
    /// Image pixels per point.
    pub px_per_pt: f64,
    pub ms: u64,
}

/// Maximum age of an active `SCStream` watcher's latest frame to serve `capture` directly.
pub const STREAM_CAPTURE_MAX_AGE: Duration = Duration::from_secs(30);
/// Maximum wait for the first BGRA frame if an active `SCStream` watcher just started.
const STREAM_CAPTURE_FIRST_FRAME_WAIT: Duration = Duration::from_millis(250);
/// Backoff delays (ms) before retrying transient ScreenCaptureKit stream-start collisions.
pub(crate) const CAPTURE_RETRY_BACKOFFS_MS: [u64; 2] = [120, 250];
/// Maximum difference (points) between AX window size and stream content rect to accept reuse.
const STREAM_SIZE_TOLERANCE_PT: f64 = 4.0;

/// Serializes one-shot `SCScreenshotManager` calls so concurrent or rapid back-to-back captures
/// never collide inside macOS 26 ScreenCaptureKit's internal stream lifecycle.
static ONE_SHOT_CAPTURE_LOCK: Mutex<()> = Mutex::new(());

/// Pure classifier for transient ScreenCaptureKit stream-start failures (such as macOS 26's
/// `Failed to start stream due to audio/video capture failure` on back-to-back captures).
pub(crate) fn is_transient_stream_start_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("failed to start stream")
        || lower.contains("audio/video capture failure")
        || lower.contains("stream start failed")
}

/// Run `attempt` with bounded retries and backoff (`[120 ms, 250 ms]`) exclusively on transient
/// stream-start errors. Non-transient errors (e.g. missing grant, closed window, out-of-bounds
/// rect, timeout) fail immediately on the first attempt with zero sleep.
pub(crate) fn retry_transient_capture<T, F, S>(mut attempt: F, mut sleep_ms: S) -> Result<T, String>
where
    F: FnMut(usize) -> Result<T, String>,
    S: FnMut(u64),
{
    let mut last_err = String::new();
    for idx in 0..=CAPTURE_RETRY_BACKOFFS_MS.len() {
        match attempt(idx) {
            Ok(v) => return Ok(v),
            Err(e) => {
                if let Some(&backoff) = CAPTURE_RETRY_BACKOFFS_MS
                    .get(idx)
                    .filter(|_| is_transient_stream_start_error(&e))
                {
                    sleep_ms(backoff);
                    last_err = e;
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(last_err)
}

/// Outcome of classifying an active `SCStream` watcher's latest BGRA frame for `capture` reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamReuseDecision {
    /// Serve directly from the stream's BGRA frame and extend watcher TTL.
    Reuse,
    /// Stop the watcher before falling back to `capture_one_shot` (stale age, corrupted buffer,
    /// resized window, or high-zoom on a sub-1x downsampled stream) so `SCScreenshotManager`
    /// never collides with a running `SCStream` on the same window.
    StopWatcherAndFallback,
    /// Keep the healthy watcher alive without bumping TTL and fall back to `capture_one_shot`
    /// (only when caller's `rect` is provably outside the verified window bounds, where
    /// `capture_one_shot_once` returns an error before invoking `SCScreenshotManager`).
    FallbackKeepWatcher,
}

/// Pure eligibility classifier for reusing an active `SCStream` watcher's latest BGRA frame.
pub(crate) fn classify_stream_frame(
    frame: &crate::stream_watch::StreamFrame,
    age: Duration,
    max_age: Duration,
    expected_size_pt: Option<(f64, f64)>,
    rect: Option<Rect>,
    requested_scale: Option<f64>,
) -> StreamReuseDecision {
    if age > max_age {
        return StreamReuseDecision::StopWatcherAndFallback;
    }
    if frame.width_px == 0
        || frame.height_px == 0
        || !frame.width_pt.is_finite()
        || !frame.height_pt.is_finite()
        || frame.width_pt < 1.0
        || frame.height_pt < 1.0
        || !frame.px_per_pt.is_finite()
        || frame.px_per_pt <= 0.05
    {
        return StreamReuseDecision::StopWatcherAndFallback;
    }
    let row_min = frame.width_px as usize * 4;
    if frame.bytes_per_row < row_min {
        return StreamReuseDecision::StopWatcherAndFallback;
    }
    let needed = (frame.height_px as usize - 1) * frame.bytes_per_row + row_min;
    if frame.bgra.len() < needed {
        return StreamReuseDecision::StopWatcherAndFallback;
    }
    let mut size_verified = false;
    if let Some((ew, eh)) = expected_size_pt {
        if ew.is_finite() && eh.is_finite() && ew >= 1.0 && eh >= 1.0 {
            if (frame.width_pt - ew).abs() > STREAM_SIZE_TOLERANCE_PT
                || (frame.height_pt - eh).abs() > STREAM_SIZE_TOLERANCE_PT
            {
                return StreamReuseDecision::StopWatcherAndFallback;
            }
            size_verified = true;
        }
    }
    if let Some(r) = rect {
        if !r.x.is_finite() || !r.y.is_finite() || !r.w.is_finite() || !r.h.is_finite() {
            return if size_verified {
                StreamReuseDecision::FallbackKeepWatcher
            } else {
                StreamReuseDecision::StopWatcherAndFallback
            };
        }
        let x0 = r.x.max(0.0);
        let y0 = r.y.max(0.0);
        let x1 = (r.x + r.w).min(frame.width_pt);
        let y1 = (r.y + r.h).min(frame.height_pt);
        if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
            // If AX size already matched the stream, `rect` is genuinely outside the window so
            // `capture_one_shot_once` rejects before calling `SCScreenshotManager`. Otherwise
            // the window may have grown, so stop the stale watcher before falling back.
            return if size_verified {
                StreamReuseDecision::FallbackKeepWatcher
            } else {
                StreamReuseDecision::StopWatcherAndFallback
            };
        }
    }
    if let Some(s) = requested_scale {
        if !s.is_finite() || s <= 0.0 {
            return StreamReuseDecision::StopWatcherAndFallback;
        }
        // Only fall back for scale if the stream itself was downsampled below 1× (very wide
        // window capped by MAX_STREAM_DIM) AND the caller asked for significantly higher detail.
        if frame.px_per_pt < 0.95 && s > frame.px_per_pt * 1.5 {
            return StreamReuseDecision::StopWatcherAndFallback;
        }
    }
    StreamReuseDecision::Reuse
}

/// Capture window `id`. `rect` is in window points (relative to `win_origin`, the AX window's
/// top-left); the output is `rect × scale` pixels, shrunk to fit `max_dim`.
///
/// When `stream_watch` already has an active watcher for `id`, serves directly from the stream's
/// latest in-RAM BGRA frame (waiting briefly for frame #1 if just started), avoiding competing
/// `SCStream` creation on macOS 26. Otherwise runs a serialized one-shot `SCScreenshotManager`
/// capture with bounded backoff retry on transient stream-start failures.
pub fn capture(
    id: u32,
    win_origin: (f64, f64),
    rect: Option<Rect>,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<Shot, String> {
    capture_with_size(id, win_origin, None, rect, scale, max_dim)
}

/// Like [`capture`], additionally checking `expected_size_pt` (from AX window bounds) before
/// reusing an active `stream_watch` frame so a mid-flight resize falls back cleanly.
pub fn capture_with_size(
    id: u32,
    win_origin: (f64, f64),
    expected_size_pt: Option<(f64, f64)>,
    rect: Option<Rect>,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<Shot, String> {
    capture_tracking_source(id, win_origin, expected_size_pt, rect, scale, max_dim).map(|(shot, _)| shot)
}

/// Like [`capture_with_size`], also returning `true` if served directly from `stream_watch`'s
/// in-RAM BGRA frame (vs `false` for one-shot `SCScreenshotManager`).
pub(crate) fn capture_tracking_source(
    id: u32,
    win_origin: (f64, f64),
    expected_size_pt: Option<(f64, f64)>,
    rect: Option<Rect>,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<(Shot, bool), String> {
    match crate::stream_watch::active_frame_with_freshness(id, STREAM_CAPTURE_FIRST_FRAME_WAIT) {
        crate::stream_watch::ActiveFrameLookup::NoWatcher => {}
        crate::stream_watch::ActiveFrameLookup::TimedOut => {
            crate::stream_watch::stop_watching(id);
        }
        crate::stream_watch::ActiveFrameLookup::Frame { frame, verified_at } => {
            let age = verified_at.elapsed();
            match classify_stream_frame(
                &frame,
                age,
                STREAM_CAPTURE_MAX_AGE,
                expected_size_pt,
                rect,
                scale,
            ) {
                StreamReuseDecision::Reuse => {
                    let crop_pt =
                        rect.unwrap_or_else(|| Rect::new(0.0, 0.0, frame.width_pt, frame.height_pt));
                    let upscale = scale.unwrap_or(frame.px_per_pt);
                    if let Ok(shot) = shot_from_bgra_crop(
                        &frame.bgra,
                        frame.width_px,
                        frame.height_px,
                        frame.bytes_per_row,
                        win_origin,
                        (frame.width_pt, frame.height_pt),
                        crop_pt,
                        upscale,
                        max_dim.unwrap_or(0),
                    ) {
                        crate::stream_watch::touch_watcher(id);
                        return Ok((shot, true));
                    }
                    crate::stream_watch::stop_watching(id);
                }
                StreamReuseDecision::StopWatcherAndFallback => {
                    crate::stream_watch::stop_watching(id);
                }
                StreamReuseDecision::FallbackKeepWatcher => {}
            }
        }
    }
    capture_one_shot(id, win_origin, rect, scale, max_dim).map(|shot| (shot, false))
}

/// One-shot `SCScreenshotManager` window capture, serialized and retried on transient macOS 26
/// stream-start collisions.
pub fn capture_one_shot(
    id: u32,
    win_origin: (f64, f64),
    rect: Option<Rect>,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<Shot, String> {
    let _guard = ONE_SHOT_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    retry_transient_capture(
        |attempt| {
            if attempt > 0 {
                crate::logf!(
                    "capture: retrying window {id} (attempt {}) after transient stream-start error",
                    attempt + 1
                );
            }
            capture_one_shot_once(id, win_origin, rect, scale, max_dim, attempt == 0)
        },
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    )
}

const CHROMIUM_BUNDLE_IDS: &[&str] = &[
    "com.google.Chrome",
    "com.google.Chrome.canary",
    "com.google.Chrome.beta",
    "com.brave.Browser",
    "com.brave.Browser.beta",
    "com.brave.Browser.nightly",
    "com.microsoft.edgemac",
    "org.chromium.Chromium",
    "company.thebrowser.Browser",
    "com.vivaldi.Vivaldi",
    "com.operasoftware.Opera",
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.hnc.Discord",
    "com.tinyspeck.slackmacgap",
    "md.obsidian",
    "com.linear",
    "notion.id",
    "com.figma.Desktop",
    "com.github.GitHubClient",
    "com.spotify.client",
    "com.exafunction.windsurf",
];

const WAKE_COOLDOWN: Duration = Duration::from_secs(2);
const WAKE_SETTLE_DELAY: Duration = Duration::from_millis(20);
static LAST_WAKE_BY_WINDOW: std::sync::OnceLock<Mutex<std::collections::HashMap<u32, Instant>>> =
    std::sync::OnceLock::new();
/// Narrowed `ExecutionPolicy` of the currently executing `act` batch (serialized by
/// `stop::ACT_LOCK`), encoded as `0 = None`, `1 = StrictBackground`, `2 = Background`,
/// `3 = ForegroundExplicit`. Shared across threads so `std::thread::scope` OCR helpers honor it.
static ACTIVE_BATCH_POLICY: AtomicU8 = AtomicU8::new(0);

fn encode_batch_policy(policy: Option<axle_core::execution::ExecutionPolicy>) -> u8 {
    use axle_core::execution::ExecutionPolicy;
    match policy {
        None => 0,
        Some(ExecutionPolicy::StrictBackground) => 1,
        Some(ExecutionPolicy::Background) => 2,
        Some(ExecutionPolicy::ForegroundExplicit) => 3,
    }
}

fn decode_batch_policy(raw: u8) -> Option<axle_core::execution::ExecutionPolicy> {
    use axle_core::execution::ExecutionPolicy;
    match raw {
        0 => None,
        1 => Some(ExecutionPolicy::StrictBackground),
        2 => Some(ExecutionPolicy::Background),
        3 => Some(ExecutionPolicy::ForegroundExplicit),
        // Fail closed on any unexpected tag.
        _ => Some(ExecutionPolicy::StrictBackground),
    }
}

/// RAII guard installed for the lifetime of an `act` batch so `maybe_wake_compositor` cannot
/// exceed a batch-narrowed `ExecutionPolicyLock` (e.g. `StrictBackground`).
pub(crate) struct BatchPolicyGuard {
    prev: u8,
}

impl BatchPolicyGuard {
    pub(crate) fn enter(policy: axle_core::execution::ExecutionPolicy) -> Self {
        let prev = ACTIVE_BATCH_POLICY.swap(encode_batch_policy(Some(policy)), Ordering::SeqCst);
        Self { prev }
    }
}

impl Drop for BatchPolicyGuard {
    fn drop(&mut self) {
        ACTIVE_BATCH_POLICY.store(self.prev, Ordering::SeqCst);
    }
}

pub(crate) fn effective_execution_policy(
    host: axle_core::execution::ExecutionPolicy,
    active_batch: Option<axle_core::execution::ExecutionPolicy>,
) -> axle_core::execution::ExecutionPolicy {
    match active_batch {
        Some(batch) => host.min(batch),
        None => host,
    }
}

pub(crate) fn wake_cooldown_allows(
    last_wakes: &mut std::collections::HashMap<u32, Instant>,
    id: u32,
    now: Instant,
    cooldown: Duration,
) -> bool {
    if last_wakes
        .get(&id)
        .is_some_and(|prev| now.saturating_duration_since(*prev) < cooldown)
    {
        return false;
    }
    if last_wakes.len() > 128 {
        last_wakes.retain(|_, prev| now.saturating_duration_since(*prev) < cooldown);
    }
    last_wakes.insert(id, now);
    true
}

pub(crate) fn is_chromium_or_electron_bundle(bundle_id: &str) -> bool {
    CHROMIUM_BUNDLE_IDS.contains(&bundle_id)
        || bundle_id.starts_with("com.electron.")
        || bundle_id.starts_with("com.todesktop.")
}

fn rect_contains_point(r: Rect, x: f64, y: f64) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

/// True when `id` appears in `on_screen_wins` (front-to-back) and all five probe points (inset
/// corners and center) are covered by opaque layer-0 windows strictly in front of it.
pub(crate) fn is_window_occluded(id: u32, on_screen_wins: &[crate::apps::CgWin]) -> bool {
    let Some(idx) = on_screen_wins.iter().position(|w| w.id == id) else {
        return false;
    };
    let f = on_screen_wins[idx].frame;
    if f.is_empty() {
        return false;
    }
    let inset_x = (f.w * 0.25).min(4.0);
    let inset_y = (f.h * 0.25).min(4.0);
    let probes = [
        (f.x + inset_x, f.y + inset_y),
        (f.x + f.w - inset_x, f.y + inset_y),
        (f.x + inset_x, f.y + f.h - inset_y),
        (f.x + f.w - inset_x, f.y + f.h - inset_y),
        (f.x + f.w * 0.5, f.y + f.h * 0.5),
    ];
    let above = &on_screen_wins[..idx];
    probes.iter().all(|&(px, py)| {
        above.iter().any(|w| {
            w.id != id
                && w.on_screen
                && w.layer == 0
                && w.alpha > 0.95
                && !w.frame.is_empty()
                && rect_contains_point(w.frame, px, py)
        })
    })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WakeCheck<'a> {
    pub bundle_id: Option<&'a str>,
    pub pid: i32,
    pub own_pid: i32,
    pub frontmost_pid: Option<i32>,
    pub on_screen: bool,
    pub occluded: bool,
    pub mode: axle_core::policy::Mode,
    pub policy_allows_bg_wake: bool,
}

pub(crate) fn should_wake_compositor(c: &WakeCheck<'_>) -> bool {
    c.policy_allows_bg_wake
        && c.pid > 0
        && c.pid != c.own_pid
        && c.frontmost_pid != Some(c.pid)
        && c.on_screen
        && c.occluded
        && c.mode >= axle_core::policy::Mode::Click
        && c.bundle_id.is_some_and(is_chromium_or_electron_bundle)
}

fn maybe_wake_compositor(id: u32, sc_win: *mut AnyObject) {
    if id == 0 || sc_win.is_null() {
        return;
    }
    let exec_policy = effective_execution_policy(
        crate::prefs::execution_policy(),
        decode_batch_policy(ACTIVE_BATCH_POLICY.load(Ordering::SeqCst)),
    );
    let exp_skylight = crate::prefs::experimental_skylight_enabled();
    // `stop::stopped()` stays sticky until the next `Batch::begin` (matching `BgPostEngine::system`
    // and `watcher.rs`), so standalone wakes also stay fail-closed after an aborted batch.
    // `script_stopped()` only suppresses wakes while a script lease is actively armed.
    let policy_allows_bg_wake = axle_core::execution::BackgroundBackend::ExperimentalSkyLight
        .is_allowed(exec_policy, exp_skylight)
        && crate::prefs::smart_bg_pointer()
        && !crate::stop::stopped()
        && !crate::stop::is_paused()
        && !(crate::stop::script_armed() && crate::stop::script_stopped());
    if !policy_allows_bg_wake {
        return;
    }
    // SAFETY: `sc_win` is a retained `SCWindow` returned by `sc_window`.
    let owning_app: *mut AnyObject = unsafe { msg_send![sc_win, owningApplication] };
    if owning_app.is_null() {
        return;
    }
    // SAFETY: `owning_app` is a non-null `SCRunningApplication`.
    let pid: i32 = unsafe { msg_send![owning_app, processID] };
    let own_pid = std::process::id() as i32;
    if pid <= 0 || pid == own_pid {
        return;
    }
    // SAFETY: `owning_app` is a non-null `SCRunningApplication`; `bundleIdentifier` returns a
    // nullable, non-owning `NSString*`.
    let sc_bundle = unsafe { nsstr(msg_send![owning_app, bundleIdentifier]) };
    if !sc_bundle.as_deref().is_some_and(is_chromium_or_electron_bundle) {
        return;
    }
    // Re-resolve via NSRunningApplication so AppInfo matches policy.json / HARD_DENY_NAMES and
    // confirms `pid` still belongs to a live application.
    let running = crate::ax::running_app(pid);
    if running.is_null() {
        return;
    }
    let info = crate::ax::app_info(running);
    if info.pid != pid
        || !info
            .bundle_id
            .as_deref()
            .is_some_and(is_chromium_or_electron_bundle)
    {
        return;
    }
    let mode = crate::policy::mode_for(&info);
    if mode < axle_core::policy::Mode::Click {
        return;
    }
    let on_screen_wins = crate::apps::window_list(true);
    let Some(target_win) = on_screen_wins.iter().find(|w| w.id == id && w.pid == pid) else {
        return;
    };
    let tf = target_win.frame;
    if !tf.x.is_finite()
        || !tf.y.is_finite()
        || !tf.w.is_finite()
        || !tf.h.is_finite()
        || tf.w < 2.0
        || tf.h < 2.0
    {
        return;
    }
    let occluded = is_window_occluded(id, &on_screen_wins);
    let raw_frontmost = crate::ax::frontmost_pid();
    let frontmost_pid = (raw_frontmost > 0).then_some(raw_frontmost);
    let check = WakeCheck {
        bundle_id: info.bundle_id.as_deref(),
        pid,
        own_pid,
        frontmost_pid,
        on_screen: target_win.on_screen,
        occluded,
        mode,
        policy_allows_bg_wake,
    };
    if !should_wake_compositor(&check) {
        return;
    }
    let wakes = LAST_WAKE_BY_WINDOW.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    {
        let mut guard = wakes.lock().unwrap_or_else(|e| e.into_inner());
        if !wake_cooldown_allows(&mut guard, id, Instant::now(), WAKE_COOLDOWN) {
            return;
        }
    }
    let target = crate::bg_input::BgTarget {
        pid,
        window_id: id,
        win_origin: (tf.x, tf.y),
        win_size: (tf.w, tf.h),
    };
    match crate::bg_input::BgPostEngine::system().wake_compositor(target) {
        Ok(rep) => {
            crate::logf!(
                "capture: woke occluded Chromium/Electron compositor pid={pid} wid={id} via {}",
                rep.transport
            );
            let _ = crate::stop::sleep(WAKE_SETTLE_DELAY);
        }
        Err(crate::bg_input::BgInputError::SymbolsUnavailable { .. })
        | Err(crate::bg_input::BgInputError::Stopped(_)) => {}
        Err(err) => {
            crate::logf!("capture: wake_compositor failed pid={pid} wid={id}: {err}");
        }
    }
}

fn capture_one_shot_once(
    id: u32,
    win_origin: (f64, f64),
    rect: Option<Rect>,
    scale: Option<f64>,
    max_dim: Option<u32>,
    allow_wake: bool,
) -> Result<Shot, String> {
    let t = Instant::now();
    let (w, _content, frame) = sc_window(id)?;
    unsafe {
        let f: *mut AnyObject = msg_send![class(c"SCContentFilter"), alloc];
        let f = Retained(msg_send![f, initWithDesktopIndependentWindow: w.0]);
        let pps: f32 = msg_send![f.0, pointPixelScale];
        let content_rect: CGRect = msg_send![f.0, contentRect];
        // Window points → SC content points. SC's frame is the window frame in global points.
        let (ox, oy) = (frame.origin.x - win_origin.0, frame.origin.y - win_origin.1);
        let full = Rect::new(0.0, 0.0, content_rect.size.width, content_rect.size.height);
        let want = rect
            .map(|r| Rect::new(r.x - ox, r.y - oy, r.w, r.h))
            .unwrap_or(full);
        // Clip to the window.
        let x0 = want.x.max(0.0);
        let y0 = want.y.max(0.0);
        let x1 = (want.x + want.w).min(full.w);
        let y1 = (want.y + want.h).min(full.h);
        if !(x1 - x0 >= 1.0 && y1 - y0 >= 1.0) {
            return Err(format!(
                "the rect {:?} is outside the window ({}×{} pt)",
                rect, full.w, full.h
            ));
        }
        if allow_wake {
            maybe_wake_compositor(id, w.0);
        }
        let src = Rect::new(x0, y0, x1 - x0, y1 - y0);
        let mut s = scale.unwrap_or(pps as f64).clamp(0.05, 8.0);
        if let Some(m) = max_dim {
            let longest = src.w.max(src.h) * s;
            if longest > m as f64 && m > 0 {
                s *= m as f64 / longest;
            }
        }
        let (pw, ph) = (
            (src.w * s).round().max(1.0) as usize,
            (src.h * s).round().max(1.0) as usize,
        );
        let cfg: *mut AnyObject = msg_send![class(c"SCStreamConfiguration"), alloc];
        let cfg = Retained(msg_send![cfg, init]);
        let _: () = msg_send![cfg.0, setWidth: pw];
        let _: () = msg_send![cfg.0, setHeight: ph];
        let _: () = msg_send![cfg.0, setShowsCursor: false];
        // Without this SCK renders at the native pixel ratio and leaves the rest of a larger
        // output frame empty (zoom and OCR upscale past it).
        let _: () = msg_send![cfg.0, setScalesToFit: true];
        let _: () = msg_send![cfg.0, setPreservesAspectRatio: true];
        if src != full {
            let r = CGRect {
                origin: CGPoint { x: src.x, y: src.y },
                size: CGSize {
                    width: src.w,
                    height: src.h,
                },
            };
            let _: () = msg_send![cfg.0, setSourceRect: r];
        }
        let (tx, rx) = mpsc::channel::<(usize, usize)>();
        let tx = Mutex::new(tx);
        let block = RcBlock::new(move |img: CGImageRef, err: *mut AnyObject| {
            if !img.is_null() {
                CFRetain(img);
            }
            if !err.is_null() {
                let _: *mut AnyObject = msg_send![err, retain];
            }
            let _ = tx.lock().unwrap().send((img as usize, err as usize));
        });
        let _: () = msg_send![class(c"SCScreenshotManager"), captureImageWithFilter: f.0, configuration: cfg.0, completionHandler: &*block];
        let (img, err) = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "capture timed out after 10 s".to_string())?;
        let err = Retained(err as *mut AnyObject);
        if img == 0 {
            let msg = if err.0.is_null() {
                String::new()
            } else {
                nsstr(msg_send![err.0, localizedDescription]).unwrap_or_default()
            };
            return Err(format!("capture failed: {msg}"));
        }
        let image = Image(img as CGImageRef);
        // The image may differ by a pixel from the request; report what we got.
        let px_per_pt = image.width() as f64 / src.w;
        Ok(Shot {
            image,
            covered: Rect::new(src.x + frame.origin.x, src.y + frame.origin.y, src.w, src.h),
            px_per_pt,
            ms: t.elapsed().as_millis() as u64,
        })
    }
}

/// Crop `crop_pt` (window points) from an in-RAM BGRA8 buffer (as captured by `SCStream`) and
/// upscale it into an owned [`Shot`] ready for Vision OCR, avoiding a WindowServer IPC roundtrip.
#[allow(clippy::too_many_arguments)]
pub fn shot_from_bgra_crop(
    bgra: &[u8],
    width_px: u32,
    height_px: u32,
    bytes_per_row: usize,
    win_origin: (f64, f64),
    win_size_pt: (f64, f64),
    crop_pt: Rect,
    upscale: f64,
    max_dim: u32,
) -> Result<Shot, String> {
    let t = Instant::now();
    if width_px == 0 || height_px == 0 || bytes_per_row < width_px as usize * 4 {
        return Err("empty BGRA frame".into());
    }
    let needed = (height_px as usize - 1) * bytes_per_row + width_px as usize * 4;
    if bgra.len() < needed {
        return Err("BGRA buffer shorter than declared dimensions".into());
    }
    let (ww, wh) = (win_size_pt.0.max(1.0), win_size_pt.1.max(1.0));
    let x0 = crop_pt.x.max(0.0);
    let y0 = crop_pt.y.max(0.0);
    let x1 = (crop_pt.x + crop_pt.w).min(ww);
    let y1 = (crop_pt.y + crop_pt.h).min(wh);
    if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
        return Err(format!("crop {crop_pt:?} falls outside window ({ww}x{wh} pt)"));
    }
    let clipped = Rect::new(x0, y0, x1 - x0, y1 - y0);
    let src_scale_x = width_px as f64 / ww;
    let src_scale_y = height_px as f64 / wh;
    let px0 = (clipped.x * src_scale_x)
        .floor()
        .clamp(0.0, (width_px - 1) as f64);
    let py0 = (clipped.y * src_scale_y)
        .floor()
        .clamp(0.0, (height_px - 1) as f64);
    let px1 = ((clipped.x + clipped.w) * src_scale_x)
        .ceil()
        .clamp(px0 + 1.0, width_px as f64);
    let py1 = ((clipped.y + clipped.h) * src_scale_y)
        .ceil()
        .clamp(py0 + 1.0, height_px as f64);

    let mut out_scale = upscale.clamp(0.05, 8.0);
    if max_dim > 0 {
        let longest = clipped.w.max(clipped.h) * out_scale;
        if longest > max_dim as f64 {
            out_scale *= max_dim as f64 / longest;
        }
    }
    let out_w = (clipped.w * out_scale).round().max(1.0) as usize;
    let out_h = (clipped.h * out_scale).round().max(1.0) as usize;

    unsafe {
        let cf_data = CFDataCreate(null(), bgra.as_ptr(), bgra.len() as isize);
        if cf_data.is_null() {
            return Err("CFDataCreate failed".into());
        }
        let provider = CGDataProviderCreateWithCFData(cf_data);
        CFRelease(cf_data);
        if provider.is_null() {
            return Err("CGDataProviderCreateWithCFData failed".into());
        }
        let cs = CGColorSpaceCreateDeviceRGB();
        // Premultiplied first, 32-bit little endian (BGRA).
        let src_img = CGImageCreate(
            width_px as usize,
            height_px as usize,
            8,
            32,
            bytes_per_row,
            cs,
            2 | (2 << 12),
            provider,
            null(),
            true,
            0,
        );
        CGDataProviderRelease(provider);
        if src_img.is_null() {
            CGColorSpaceRelease(cs);
            return Err("CGImageCreate failed".into());
        }
        let crop_px = cgrect(px0, py0, px1 - px0, py1 - py0);
        let cropped = CGImageCreateWithImageInRect(src_img, crop_px);
        CGImageRelease(src_img);
        if cropped.is_null() {
            CGColorSpaceRelease(cs);
            return Err("CGImageCreateWithImageInRect failed".into());
        }
        let ctx = CGBitmapContextCreate(null_mut(), out_w, out_h, 8, 0, cs, 2 | (2 << 12));
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            CGImageRelease(cropped);
            return Err("CGBitmapContextCreate failed".into());
        }
        // kCGInterpolationHigh = 3
        CGContextSetInterpolationQuality(ctx, 3);
        CGContextDrawImage(ctx, cgrect(0.0, 0.0, out_w as f64, out_h as f64), cropped);
        CGImageRelease(cropped);
        let final_img = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        if final_img.is_null() {
            return Err("CGBitmapContextCreateImage failed".into());
        }
        let image = Image(final_img);
        let px_per_pt = image.width() as f64 / clipped.w;
        Ok(Shot {
            image,
            covered: Rect::new(
                win_origin.0 + clipped.x,
                win_origin.1 + clipped.y,
                clipped.w,
                clipped.h,
            ),
            px_per_pt,
            ms: t.elapsed().as_millis() as u64,
        })
    }
}

/// Capture an entire display (such as an isolated Ghost Display) by `CGDirectDisplayID` via
/// ScreenCaptureKit.
#[allow(dead_code)]
pub fn capture_display(
    display_id: u32,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<Shot, String> {
    let _guard = ONE_SHOT_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    retry_transient_capture(
        |_| capture_display_once(display_id, scale, max_dim),
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    )
}

#[allow(dead_code)]
fn capture_display_once(
    display_id: u32,
    scale: Option<f64>,
    max_dim: Option<u32>,
) -> Result<Shot, String> {
    let t = Instant::now();
    let (tx, rx) = mpsc::channel::<(usize, usize)>();
    let tx = Mutex::new(tx);
    let block = RcBlock::new(move |content: *mut AnyObject, err: *mut AnyObject| {
        if !content.is_null() {
            let _: *mut AnyObject = unsafe { msg_send![content, retain] };
        }
        if !err.is_null() {
            let _: *mut AnyObject = unsafe { msg_send![err, retain] };
        }
        let _ = tx.lock().unwrap().send((content as usize, err as usize));
    });
    unsafe {
        let _: () = msg_send![class(c"SCShareableContent"), getShareableContentExcludingDesktopWindows: false, onScreenWindowsOnly: false, completionHandler: &*block];
    }
    let (content, err) = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "ScreenCaptureKit did not answer within 10 s".to_string())?;
    let content = Retained(content as *mut AnyObject);
    let err = Retained(err as *mut AnyObject);
    if content.0.is_null() {
        let msg = if err.0.is_null() {
            String::new()
        } else {
            nsstr(unsafe { msg_send![err.0, localizedDescription] }).unwrap_or_default()
        };
        return Err(format!(
            "no shareable content (Screen Recording grant missing?): {msg}"
        ));
    }
    unsafe {
        let displays: *mut AnyObject = msg_send![content.0, displays];
        let n: usize = msg_send![displays, count];
        let mut found: Option<(*mut AnyObject, CGRect)> = None;
        for i in 0..n {
            let d: *mut AnyObject = msg_send![displays, objectAtIndex: i];
            let did: u32 = msg_send![d, displayID];
            if did == display_id {
                let frame: CGRect = msg_send![d, frame];
                found = Some((d, frame));
                break;
            }
        }
        let Some((disp, frame)) = found else {
            return Err(format!(
                "display {display_id} is not present in SCShareableContent"
            ));
        };
        let empty_arr: *mut AnyObject = msg_send![class(c"NSArray"), array];
        let f: *mut AnyObject = msg_send![class(c"SCContentFilter"), alloc];
        let f = Retained(msg_send![f, initWithDisplay: disp, excludingWindows: empty_arr]);
        let pps: f32 = msg_send![f.0, pointPixelScale];
        let mut s = scale.unwrap_or(pps as f64).clamp(0.1, 4.0);
        let w_pt = frame.size.width.max(1.0);
        let h_pt = frame.size.height.max(1.0);
        if let Some(m) = max_dim {
            let longest = w_pt.max(h_pt) * s;
            if longest > m as f64 && m > 0 {
                s *= m as f64 / longest;
            }
        }
        let pw = (w_pt * s).round().max(1.0) as usize;
        let ph = (h_pt * s).round().max(1.0) as usize;
        let cfg: *mut AnyObject = msg_send![class(c"SCStreamConfiguration"), alloc];
        let cfg = Retained(msg_send![cfg, init]);
        let _: () = msg_send![cfg.0, setWidth: pw];
        let _: () = msg_send![cfg.0, setHeight: ph];
        let _: () = msg_send![cfg.0, setShowsCursor: false];
        let _: () = msg_send![cfg.0, setScalesToFit: true];
        let _: () = msg_send![cfg.0, setPreservesAspectRatio: true];
        let (tx, rx) = mpsc::channel::<(usize, usize)>();
        let tx = Mutex::new(tx);
        let block = RcBlock::new(move |img: CGImageRef, err: *mut AnyObject| {
            if !img.is_null() {
                CFRetain(img);
            }
            if !err.is_null() {
                let _: *mut AnyObject = msg_send![err, retain];
            }
            let _ = tx.lock().unwrap().send((img as usize, err as usize));
        });
        let _: () = msg_send![class(c"SCScreenshotManager"), captureImageWithFilter: f.0, configuration: cfg.0, completionHandler: &*block];
        let (img, err) = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "display capture timed out after 10 s".to_string())?;
        let err = Retained(err as *mut AnyObject);
        if img == 0 {
            let msg = if err.0.is_null() {
                String::new()
            } else {
                nsstr(msg_send![err.0, localizedDescription]).unwrap_or_default()
            };
            return Err(format!("display capture failed: {msg}"));
        }
        let image = Image(img as CGImageRef);
        let px_per_pt = image.width() as f64 / w_pt;
        Ok(Shot {
            image,
            covered: Rect::new(frame.origin.x, frame.origin.y, w_pt, h_pt),
            px_per_pt,
            ms: t.elapsed().as_millis() as u64,
        })
    }
}

fn cgrect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect {
        origin: CGPoint { x, y },
        size: CGSize { width: w, height: h },
    }
}

/// Draw numbered boxes on a shot (set-of-marks, decision 0003 §6): AX elements in blue, OCR
/// lines in orange, each number on a filled tag at the box's top-left. `marks` are in window
/// points of the window at `win_origin`.
pub fn draw_marks(
    shot: &Shot,
    win_origin: (f64, f64),
    marks: &[axle_proto::MarkBox],
) -> Result<Image, String> {
    let (w, h) = (shot.image.width() as usize, shot.image.height() as usize);
    let (wf, hf) = (w as f64, h as f64);
    let s = shot.px_per_pt;
    let c = shot.covered;
    unsafe {
        let cs = CGColorSpaceCreateDeviceRGB();
        // Premultiplied first, 32-bit little endian (BGRA): CG's native layout.
        let ctx = CGBitmapContextCreate(null_mut(), w, h, 8, 0, cs, 2 | (2 << 12));
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            return Err("could not make a drawing context for the marks".into());
        }
        CGContextDrawImage(ctx, cgrect(0.0, 0.0, wf, hf), shot.image.0);
        let gc: *mut AnyObject =
            msg_send![class(c"NSGraphicsContext"), graphicsContextWithCGContext: ctx, flipped: false];
        let _: () = msg_send![class(c"NSGraphicsContext"), saveGraphicsState];
        let _: () = msg_send![class(c"NSGraphicsContext"), setCurrentContext: gc];
        let font: *mut AnyObject = msg_send![class(c"NSFont"), boldSystemFontOfSize: 12.0f64];
        let white: *mut AnyObject = msg_send![class(c"NSColor"), whiteColor];
        let keys = [crate::ui::ns("NSFont"), crate::ui::ns("NSColor")];
        let vals = [font, white];
        let ka: *mut AnyObject =
            msg_send![class(c"NSArray"), arrayWithObjects: keys.as_ptr(), count: 2usize];
        let va: *mut AnyObject =
            msg_send![class(c"NSArray"), arrayWithObjects: vals.as_ptr(), count: 2usize];
        let attrs: *mut AnyObject =
            msg_send![class(c"NSDictionary"), dictionaryWithObjects: va, forKeys: ka];
        let stroke = (s * 1.5).clamp(1.5, 3.0);
        for m in marks {
            let (r, g, b) = if m.ocr { (1.0, 0.45, 0.0) } else { (0.1, 0.45, 1.0) };
            // Window points → image pixels (top-left origin), then CG's bottom-left origin.
            let x = (win_origin.0 + m.rect.x - c.x) * s;
            let yt = (win_origin.1 + m.rect.y - c.y) * s;
            let (bw, bh) = (m.rect.w * s, m.rect.h * s);
            if x + bw < 0.0 || yt + bh < 0.0 || x > wf || yt > hf {
                continue;
            }
            CGContextSetRGBStrokeColor(ctx, r, g, b, 0.95);
            CGContextStrokeRectWithWidth(ctx, cgrect(x, hf - yt - bh, bw, bh), stroke);
            let label = crate::ui::ns(&m.n.to_string());
            let size: CGSize = msg_send![label, sizeWithAttributes: attrs];
            let (tw, th) = (size.width + 6.0, 15.0);
            // The tag sits inside the box's top-left corner, or above a box too short for it.
            let ly = if bh < th + 2.0 && yt >= th { yt - th } else { yt };
            let lx = x.clamp(0.0, (wf - tw).max(0.0));
            CGContextSetRGBFillColor(ctx, r * 0.8, g * 0.8, b * 0.8, 0.95);
            CGContextFillRect(ctx, cgrect(lx, hf - ly - th, tw, th));
            let _: () = msg_send![label, drawAtPoint: CGPoint { x: lx + 3.0, y: hf - ly - th + (th - size.height) / 2.0 }, withAttributes: attrs];
        }
        let _: () = msg_send![class(c"NSGraphicsContext"), restoreGraphicsState];
        let img = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        if img.is_null() {
            return Err("could not draw the marks".into());
        }
        Ok(Image(img))
    }
}

/// Encode as JPEG (quality 0–1) or PNG.
pub fn encode(img: &Image, format: ImageFormat, quality: f64) -> Result<Vec<u8>, String> {
    unsafe {
        let data = CFDataCreateMutable(null(), 0);
        let ty = CFString::new(match format {
            ImageFormat::Jpeg => "public.jpeg",
            ImageFormat::Png => "public.png",
        });
        let d = CGImageDestinationCreateWithData(data, ty.as_concrete_TypeRef(), 1, null());
        if d.is_null() {
            CFRelease(data);
            return Err("ImageIO refused the destination".into());
        }
        let opts = CFDictionary::from_CFType_pairs(&[(
            CFString::new("kCGImageDestinationLossyCompressionQuality").as_CFType(),
            CFNumber::from(quality.clamp(0.0, 1.0)).as_CFType(),
        )]);
        CGImageDestinationAddImage(
            d,
            img.0,
            if format == ImageFormat::Jpeg {
                opts.as_CFTypeRef()
            } else {
                null()
            },
        );
        let ok = CGImageDestinationFinalize(d);
        CFRelease(d);
        let out = if ok {
            std::slice::from_raw_parts(CFDataGetBytePtr(data), CFDataGetLength(data) as usize).to_vec()
        } else {
            Vec::new()
        };
        CFRelease(data);
        if out.is_empty() {
            Err("image encoding failed".into())
        } else {
            Ok(out)
        }
    }
}

/// FNV-1a hash of each `tile`-pixel tile, rows top to bottom. Returns (hashes, columns).
pub fn tile_hashes(img: &Image, tile: usize) -> (Vec<u64>, u32) {
    unsafe {
        let (w, h, bpr) = (
            CGImageGetWidth(img.0),
            CGImageGetHeight(img.0),
            CGImageGetBytesPerRow(img.0),
        );
        let bpp = (CGImageGetBitsPerPixel(img.0) / 8).max(1);
        let data = CGDataProviderCopyData(CGImageGetDataProvider(img.0));
        if data.is_null() {
            return (vec![], 0);
        }
        let len = CFDataGetLength(data) as usize;
        let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(data), len);
        let cols = w.div_ceil(tile);
        let mut out = Vec::with_capacity(cols * h.div_ceil(tile));
        for ty in (0..h).step_by(tile) {
            for tx in (0..w).step_by(tile) {
                let mut hsh: u64 = 0xcbf2_9ce4_8422_2325;
                for y in ty..(ty + tile).min(h) {
                    let a = y * bpr + tx * bpp;
                    let b = (y * bpr + (tx + tile).min(w) * bpp).min(len);
                    if a >= b {
                        continue;
                    }
                    for v in &bytes[a..b] {
                        hsh ^= *v as u64;
                        hsh = hsh.wrapping_mul(0x0100_0000_01b3);
                    }
                }
                out.push(hsh);
            }
        }
        CFRelease(data);
        (out, cols as u32)
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n =
            (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NsRange {
    location: usize,
    length: usize,
}
unsafe impl objc2::Encode for NsRange {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("_NSRange", &[usize::ENCODING, usize::ENCODING]);
}

/// One recognized line with the box of each whitespace-separated word.
#[derive(Clone)]
pub struct Read {
    pub line: OcrLine,
    pub words: Vec<Rect>,
}

/// Vision text recognition. Boxes come back in window points: `shot` maps pixels back.
pub fn ocr(shot: &Shot, win_origin: (f64, f64), fast: bool) -> Result<Vec<OcrLine>, String> {
    Ok(ocr_words(shot, win_origin, fast, false)?
        .into_iter()
        .map(|r| r.line)
        .collect())
}

/// Like `ocr`, and with `words` also each word's own box (Vision `boundingBoxForRange`), so a
/// word inside a merged line ("Explorer Properties Toolbox") can be clicked on its own.
pub fn ocr_words(
    shot: &Shot,
    win_origin: (f64, f64),
    fast: bool,
    words: bool,
) -> Result<Vec<Read>, String> {
    unsafe {
        let empty = CFDictionary::<CFString, CFType>::from_CFType_pairs(&[]);
        let h: *mut AnyObject = msg_send![class(c"VNImageRequestHandler"), alloc];
        let h = Retained(
            msg_send![h, initWithCGImage: shot.image.0, options: empty.as_concrete_TypeRef() as *mut AnyObject],
        );
        let r: *mut AnyObject = msg_send![class(c"VNRecognizeTextRequest"), alloc];
        let r = Retained(msg_send![r, init]);
        let _: () = msg_send![r.0, setRecognitionLevel: if fast { 1isize } else { 0isize }];
        let _: () = msg_send![r.0, setUsesLanguageCorrection: false];
        let reqs: *mut AnyObject = msg_send![class(c"NSArray"), arrayWithObject: r.0];
        let mut err: *mut AnyObject = null_mut();
        let ok: bool = msg_send![h.0, performRequests: reqs, error: &mut err];
        if !ok {
            let msg = if err.is_null() {
                String::new()
            } else {
                nsstr(msg_send![err, localizedDescription]).unwrap_or_default()
            };
            return Err(format!("Vision failed: {msg}"));
        }
        let res: *mut AnyObject = msg_send![r.0, results];
        let n: usize = if res.is_null() { 0 } else { msg_send![res, count] };
        let c = shot.covered;
        // Normalized, origin bottom-left → window points.
        let to_win = |bb: CGRect| {
            let x = c.x + bb.origin.x * c.w - win_origin.0;
            let y = c.y + (1.0 - bb.origin.y - bb.size.height) * c.h - win_origin.1;
            Rect::new(
                x.round(),
                y.round(),
                (bb.size.width * c.w).round(),
                (bb.size.height * c.h).round(),
            )
        };
        let mut out = Vec::new();
        for i in 0..n {
            let obs: *mut AnyObject = msg_send![res, objectAtIndex: i];
            let cands: *mut AnyObject = msg_send![obs, topCandidates: 1usize];
            let cn: usize = if cands.is_null() {
                0
            } else {
                msg_send![cands, count]
            };
            if cn == 0 {
                continue;
            }
            let cand: *mut AnyObject = msg_send![cands, objectAtIndex: 0usize];
            let s: *mut AnyObject = msg_send![cand, string];
            let conf: f32 = msg_send![cand, confidence];
            let bb: CGRect = msg_send![obs, boundingBox];
            let text = nsstr(s).unwrap_or_default();
            let mut boxes = Vec::new();
            if words && text.split_whitespace().count() > 1 {
                // Word ranges in UTF-16 units (NSRange).
                let mut pos = 0usize;
                let mut in_word: Option<usize> = None;
                let mut ranges = Vec::new();
                for ch in text.chars() {
                    let u = ch.len_utf16();
                    if ch.is_whitespace() {
                        if let Some(st) = in_word.take() {
                            ranges.push(NsRange {
                                location: st,
                                length: pos - st,
                            });
                        }
                    } else if in_word.is_none() {
                        in_word = Some(pos);
                    }
                    pos += u;
                }
                if let Some(st) = in_word {
                    ranges.push(NsRange {
                        location: st,
                        length: pos - st,
                    });
                }
                for rg in ranges {
                    let mut e: *mut AnyObject = null_mut();
                    let o: *mut AnyObject = msg_send![cand, boundingBoxForRange: rg, error: &mut e];
                    if o.is_null() {
                        boxes.clear();
                        break;
                    }
                    let wb: CGRect = msg_send![o, boundingBox];
                    boxes.push(to_win(wb));
                }
            }
            out.push(Read {
                line: OcrLine {
                    text,
                    confidence: conf,
                    frame: to_win(bb),
                    popup: None,
                },
                words: boxes,
            });
        }
        // Reading order: rows top to bottom, then left to right.
        out.sort_by_key(|a| ((a.line.frame.y / 6.0).round() as i64, a.line.frame.x as i64));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn shot_from_bgra_crop_scales_and_maps_coordinates_headlessly() {
        // Synthetic 200x100 px BGRA frame representing a 100x50 pt window at 2x scale.
        let bgra = vec![128u8; 200 * 100 * 4];
        let shot = shot_from_bgra_crop(
            &bgra,
            200,
            100,
            200 * 4,
            (50.0, 20.0),
            (100.0, 50.0),
            Rect::new(10.0, 5.0, 40.0, 20.0),
            3.0,
            4000,
        )
        .unwrap();
        assert_eq!(shot.image.width(), 120);
        assert_eq!(shot.image.height(), 60);
        assert_eq!(shot.covered, Rect::new(60.0, 25.0, 40.0, 20.0));
        assert!((shot.px_per_pt - 3.0).abs() < 1e-6);

        // Out-of-bounds crop fails cleanly without panicking.
        assert!(shot_from_bgra_crop(
            &bgra,
            200,
            100,
            200 * 4,
            (0.0, 0.0),
            (100.0, 50.0),
            Rect::new(150.0, 10.0, 20.0, 20.0),
            2.0,
            4000
        )
        .is_err());
    }

    #[test]
    fn stream_frame_eligibility_checks_freshness_dimensions_rect_and_scale() {
        let mk_frame = |w_px: u32, h_px: u32, w_pt: f64, h_pt: f64, px_per_pt: f64| {
            crate::stream_watch::StreamFrame {
                window_id: 53935,
                generation: 1,
                width_px: w_px,
                height_px: h_px,
                width_pt: w_pt,
                height_pt: h_pt,
                px_per_pt,
                bytes_per_row: w_px as usize * 4,
                bgra: vec![0u8; w_px as usize * h_px as usize * 4],
                captured_at: Instant::now(),
            }
        };

        let f = mk_frame(640, 512, 640.0, 512.0, 1.0);
        // Fresh 1x frame serves full capture, sub-rect region, 2x zoom, and 0.5x pixel-hash downscale.
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(116),
                STREAM_CAPTURE_MAX_AGE,
                Some((640.0, 512.0)),
                None,
                None
            ),
            StreamReuseDecision::Reuse
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(116),
                STREAM_CAPTURE_MAX_AGE,
                Some((640.0, 512.0)),
                Some(Rect::new(10.0, 40.0, 300.0, 90.0)),
                Some(2.0)
            ),
            StreamReuseDecision::Reuse
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(102),
                STREAM_CAPTURE_MAX_AGE,
                Some((640.0, 512.0)),
                Some(Rect::new(10.0, 40.0, 300.0, 90.0)),
                None
            ),
            StreamReuseDecision::Reuse
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(50),
                STREAM_CAPTURE_MAX_AGE,
                None,
                None,
                Some(0.5)
            ),
            StreamReuseDecision::Reuse
        );

        // Small rounding tolerance (<= 4 pt) is allowed; real resize stops watcher before fallback!
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                Some((642.0, 510.0)),
                None,
                None
            ),
            StreamReuseDecision::Reuse
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                Some((800.0, 512.0)),
                None,
                None
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );

        // Stale frame exceeding max_age stops watcher before fallback (never self-perpetuates collision).
        assert_eq!(
            classify_stream_frame(
                &f,
                STREAM_CAPTURE_MAX_AGE + Duration::from_secs(1),
                STREAM_CAPTURE_MAX_AGE,
                Some((640.0, 512.0)),
                None,
                None
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );

        // Out-of-bounds rect with verified window size keeps the healthy watcher alive (one-shot
        // fails before calling SCScreenshotManager); without verified size, stops watcher first.
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                Some((640.0, 512.0)),
                Some(Rect::new(900.0, 900.0, 50.0, 50.0)),
                None
            ),
            StreamReuseDecision::FallbackKeepWatcher
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                None,
                Some(Rect::new(900.0, 900.0, 50.0, 50.0)),
                None
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );

        // Truncated / empty BGRA buffer stops broken watcher before fallback.
        let mut bad = mk_frame(640, 512, 640.0, 512.0, 1.0);
        bad.bgra.truncate(100);
        assert_eq!(
            classify_stream_frame(
                &bad,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                None,
                None,
                None
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );

        // Sub-1x downsampled stream rejects high-detail zoom requests (> 1.5x stream density)
        // by stopping the watcher first so one-shot never collides, while accepting <= 1.5x.
        let downsampled = mk_frame(2560, 1440, 3200.0, 1800.0, 0.8);
        assert_eq!(
            classify_stream_frame(
                &downsampled,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                None,
                None,
                Some(1.0)
            ),
            StreamReuseDecision::Reuse
        );
        assert_eq!(
            classify_stream_frame(
                &downsampled,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                None,
                None,
                Some(2.0)
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );
        assert_eq!(
            classify_stream_frame(
                &f,
                Duration::from_millis(10),
                STREAM_CAPTURE_MAX_AGE,
                None,
                None,
                Some(f64::NAN)
            ),
            StreamReuseDecision::StopWatcherAndFallback
        );
    }

    #[test]
    fn transient_stream_start_error_classification_and_retry_schedule() {
        // Exact macOS 26.6.2 error observed in smoke steps 10 & 22.
        assert!(is_transient_stream_start_error(
            "capture failed: Failed to start stream due to audio/video capture failure"
        ));
        assert!(is_transient_stream_start_error(
            "SCStream startCapture failed: Failed to start stream due to audio/video capture failure"
        ));
        assert!(is_transient_stream_start_error(
            "display capture failed: audio/video capture failure"
        ));

        // Non-transient errors must NOT be retried.
        assert!(!is_transient_stream_start_error(
            "window 53935 is not capturable (closed, or not a normal window)"
        ));
        assert!(!is_transient_stream_start_error(
            "no shareable content (Screen Recording grant missing?): denied"
        ));
        assert!(!is_transient_stream_start_error(
            "the rect Some(Rect) is outside the window (640×512 pt)"
        ));
        assert!(!is_transient_stream_start_error("capture timed out after 10 s"));

        // Transient error recovers on 2nd attempt after 120 ms backoff.
        let mut sleeps = Vec::new();
        let res = retry_transient_capture(
            |attempt| {
                if attempt == 0 {
                    Err(
                        "capture failed: Failed to start stream due to audio/video capture failure"
                            .into(),
                    )
                } else {
                    Ok(42u32)
                }
            },
            |ms| sleeps.push(ms),
        );
        assert_eq!(res.unwrap(), 42);
        assert_eq!(sleeps, vec![120]);

        // Exhausting all retries sleeps [120, 250] and returns the error.
        let mut sleeps2 = Vec::new();
        let mut attempts = 0usize;
        let res2: Result<(), String> = retry_transient_capture(
            |_| {
                attempts += 1;
                Err("capture failed: Failed to start stream due to audio/video capture failure".into())
            },
            |ms| sleeps2.push(ms),
        );
        assert!(res2.is_err());
        assert_eq!(attempts, 3);
        assert_eq!(sleeps2, vec![120, 250]);

        // Non-transient error fails immediately on attempt 0 with zero sleeps.
        let mut sleeps3 = Vec::new();
        let mut attempts3 = 0usize;
        let res3: Result<(), String> = retry_transient_capture(
            |_| {
                attempts3 += 1;
                Err("window 99 is not capturable".into())
            },
            |ms| sleeps3.push(ms),
        );
        assert!(res3.is_err());
        assert_eq!(attempts3, 1);
        assert!(sleeps3.is_empty());
    }

    #[test]
    fn compositor_wake_gates_chromium_occlusion_and_policy_mode() {
        use axle_core::policy::Mode;
        let win = |id, layer, alpha, frame| crate::apps::CgWin {
            id,
            pid: id as i32,
            layer,
            alpha,
            on_screen: true,
            frame,
            title: String::new(),
        };
        let target = win(2, 0, 1.0, Rect::new(100.0, 100.0, 400.0, 300.0));
        let cover = win(1, 0, 1.0, Rect::new(50.0, 50.0, 600.0, 500.0));
        let side = win(3, 0, 1.0, Rect::new(520.0, 100.0, 400.0, 300.0));
        let clear = win(4, 0, 0.2, Rect::new(50.0, 50.0, 600.0, 500.0));
        let overlay = win(5, 8, 1.0, Rect::new(50.0, 50.0, 600.0, 500.0));

        assert!(is_window_occluded(2, &[cover.clone(), target.clone()]));
        assert!(!is_window_occluded(2, &[target.clone(), cover.clone()]));
        assert!(!is_window_occluded(2, &[side, target.clone()]));
        assert!(!is_window_occluded(2, &[clear, overlay, target.clone()]));

        // Two overlapping windows jointly occlude target.
        let left = win(6, 0, 1.0, Rect::new(0.0, 0.0, 320.0, 600.0));
        let right = win(7, 0, 1.0, Rect::new(280.0, 0.0, 400.0, 600.0));
        assert!(is_window_occluded(2, &[left, right, target]));

        assert!(is_chromium_or_electron_bundle("com.google.Chrome"));
        assert!(is_chromium_or_electron_bundle("com.electron.demo"));
        assert!(!is_chromium_or_electron_bundle("com.apple.Safari"));

        assert!(!is_chromium_or_electron_bundle("com.google.antigravity"));
        let base = WakeCheck {
            bundle_id: Some("com.brave.Browser"),
            pid: 200,
            own_pid: 100,
            frontmost_pid: Some(300),
            on_screen: true,
            occluded: true,
            mode: Mode::Click,
            policy_allows_bg_wake: true,
        };
        assert!(should_wake_compositor(&base));
        assert!(should_wake_compositor(&WakeCheck {
            mode: Mode::Full,
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck {
            policy_allows_bg_wake: false,
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck {
            mode: Mode::Observe,
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck {
            mode: Mode::Deny,
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck {
            frontmost_pid: Some(200),
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck { pid: 100, ..base }));
        assert!(!should_wake_compositor(&WakeCheck {
            occluded: false,
            ..base
        }));
        assert!(!should_wake_compositor(&WakeCheck {
            bundle_id: Some("com.apple.TextEdit"),
            ..base
        }));

        // Cooldown suppresses repeated wakes inside the window and allows after expiry.
        let mut wakes = std::collections::HashMap::new();
        let t0 = Instant::now();
        assert!(wake_cooldown_allows(&mut wakes, 42, t0, Duration::from_secs(2)));
        assert!(!wake_cooldown_allows(
            &mut wakes,
            42,
            t0 + Duration::from_millis(500),
            Duration::from_secs(2)
        ));
        assert!(wake_cooldown_allows(
            &mut wakes,
            42,
            t0 + Duration::from_secs(2),
            Duration::from_secs(2)
        ));

        // Active batch policy narrows host policy (never escalates) and restores on Drop.
        use axle_core::execution::{BackgroundBackend, ExecutionPolicy};
        assert_eq!(
            effective_execution_policy(ExecutionPolicy::ForegroundExplicit, None),
            ExecutionPolicy::ForegroundExplicit
        );
        assert_eq!(
            effective_execution_policy(
                ExecutionPolicy::ForegroundExplicit,
                Some(ExecutionPolicy::StrictBackground)
            ),
            ExecutionPolicy::StrictBackground
        );
        assert_eq!(
            effective_execution_policy(
                ExecutionPolicy::StrictBackground,
                Some(ExecutionPolicy::ForegroundExplicit)
            ),
            ExecutionPolicy::StrictBackground
        );
        assert!(!BackgroundBackend::ExperimentalSkyLight.is_allowed(
            effective_execution_policy(
                ExecutionPolicy::Background,
                Some(ExecutionPolicy::StrictBackground)
            ),
            true
        ));
        assert_eq!(decode_batch_policy(99), Some(ExecutionPolicy::StrictBackground));
        {
            let _guard = BatchPolicyGuard::enter(ExecutionPolicy::StrictBackground);
            assert_eq!(
                decode_batch_policy(ACTIVE_BATCH_POLICY.load(Ordering::SeqCst)),
                Some(ExecutionPolicy::StrictBackground)
            );
        }
        assert_eq!(
            decode_batch_policy(ACTIVE_BATCH_POLICY.load(Ordering::SeqCst)),
            None
        );
    }
}
