//! Lazy per-window `SCStream` dirty-rect watcher (decision 0006).
//!
//! Starts no streams and spawns no background threads until demanded (`ensure_watching`,
//! `poll_dirty`, `latest_frame`, `wait_for_quiet`). Automatically tears down idle streams
//! after `idle_ttl` (default 15 s) so idle CPU and RAM drop back to zero.
//!
//! Extracts `SCStreamFrameInfoDirtyRects` from each `CMSampleBuffer` attachment dictionary
//! (handling both `CFDictionary` and `NSValue` representations) and automatically falls back
//! to tile-based pixel diffing (`axle_core::ocr_cache`) for Metal/Qt windows that omit dirty
//! rects or report full-frame damage on every swapchain flip.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axle_core::ocr_cache::{self, DEFAULT_DIFF_TILE_PX};
use axle_core::Rect;
use block2::RcBlock;
use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{CFGetTypeID, CFTypeRef, TCFType};
use core_foundation::dictionary::CFDictionaryGetTypeID;
use core_foundation::number::CFNumber;
use objc2::encode::{Encode, Encoding};
use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use crate::ax::{class, nsstr, CGRect};
use crate::logf;

/// Default idle timeout before a per-window `SCStream` is automatically torn down.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(15);
/// Maximum number of concurrent per-window `SCStream` instances (LRU evicted).
pub const MAX_ACTIVE_WATCHERS: usize = 4;
/// Longest stream pixel side (caps per-window frame buffer RAM on 5K/6K displays).
const MAX_STREAM_DIM: f64 = 2560.0;
/// Maximum dirty-rect history events retained per window for `poll_dirty(since_gen)`.
const MAX_HISTORY_EVENTS: usize = 64;
/// Coverage ratio above which SCK's reported dirty rects are treated as whole-surface damage
/// (e.g. Metal swapchain flip) and refined via tile-based pixel diffing.
const FULL_DAMAGE_REFINE_THRESHOLD: f64 = 0.98;

/// `kCVPixelFormatType_32BGRA` ('BGRA').
const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// `kCVPixelBufferLock_ReadOnly`.
const CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
/// `SCStreamOutputTypeScreen`.
const SC_OUTPUT_TYPE_SCREEN: isize = 0;

// `SCFrameStatus` values from `SCStream.h`.
const SC_FRAME_STATUS_COMPLETE: i64 = 0;
const SC_FRAME_STATUS_IDLE: i64 = 1;
const SC_FRAME_STATUS_STARTED: i64 = 4;
const SC_FRAME_STATUS_STOPPED: i64 = 5;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: *const c_void,
        create_if_necessary: u8,
    ) -> CFArrayRef;
    fn CMSampleBufferGetImageBuffer(sbuf: *const c_void) -> *mut c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: *mut c_void) -> *const u8;
    fn CVPixelBufferGetWidth(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetBytesPerRow(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetPixelFormatType(pb: *mut c_void) -> u32;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(dict: CFTypeRef, rect: *mut CGRect) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDictionaryGetValue(dict: CFTypeRef, key: *const c_void) -> *const c_void;
}

extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(obj: *mut c_void);
}

/// CoreMedia `CMTime` (24 bytes, `#pragma pack(4)` matches natural alignment).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub const fn make(value: i64, timescale: i32) -> Self {
        CMTime {
            value,
            timescale,
            flags: 1, /* kCMTimeFlags_Valid */
            epoch: 0,
        }
    }
}

unsafe impl Encode for CMTime {
    const ENCODING: Encoding =
        Encoding::Struct("?", &[i64::ENCODING, i32::ENCODING, u32::ENCODING, i64::ENCODING]);
}

/// How the dirty rectangles for a frame were determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtySource {
    /// Came directly from `SCStreamFrameInfoDirtyRects`.
    StreamMetadata,
    /// Computed via tile-based pixel diffing (Metal/Qt missing or whole-frame dirty rects).
    PixelDiffFallback,
    /// First frame observed after watcher start (whole window is dirty).
    InitialFrame,
    /// History ring overflowed or window resized since `since_gen`.
    FullInvalidated,
}

/// Latest captured BGRA frame retained for a watched window.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct StreamFrame {
    pub window_id: u32,
    pub generation: u64,
    pub width_px: u32,
    pub height_px: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub px_per_pt: f64,
    /// Packed stride (`width_px * 4`).
    pub bytes_per_row: usize,
    /// Tightly packed 32-bit BGRA8 pixels (premultiplied first, little-endian).
    pub bgra: Vec<u8>,
    pub captured_at: Instant,
}

/// Result of [`poll_dirty`].
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DirtyPoll {
    pub window_id: u32,
    pub generation: u64,
    /// Accumulated dirty rectangles (window points) across all frames after `since_gen`.
    pub dirty_rects: Vec<Rect>,
    /// True if `since_gen` fell out of the ring buffer or window dimensions changed.
    pub full_invalidated: bool,
    pub source: DirtySource,
    pub frame_size_pt: (f64, f64),
    pub px_per_pt: f64,
    pub active: bool,
}

/// Aggregate diagnostics for stream watchers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatcherStats {
    pub active_watchers: usize,
    pub frames_received: u64,
    pub sck_dirty_frames: u64,
    pub fallback_diff_frames: u64,
    pub idle_frames: u64,
    pub teardowns: u64,
}

#[derive(Clone, Debug)]
struct DirtyEvent {
    generation: u64,
    rects: Vec<Rect>,
    source: DirtySource,
}

/// Pure per-window stream state machine (shared via `Arc` between ObjC delegate and callers).
/// Directly unit-testable with synthetic BGRA frames without starting a real `SCStream`.
pub struct WindowStreamState {
    window_id: u32,
    inner: Mutex<StreamInner>,
    cv: Condvar,
}

struct StreamInner {
    generation: u64,
    min_retained_gen: u64,
    last_resize_gen: u64,
    /// Window dimensions (points) configured when this stream started (used to detect
    /// SCStream letterboxing/pillarboxing after a window resize).
    configured_size_pt: (f64, f64),
    width_pt: f64,
    height_pt: f64,
    px_per_pt: f64,
    prev_dims: Option<(u32, u32)>,
    prev_tile_hashes: Vec<u64>,
    prev_tile_cols: usize,
    history: VecDeque<DirtyEvent>,
    latest: Option<Arc<StreamFrame>>,
    last_change_at: Option<Instant>,
    last_idle_at: Option<Instant>,
    stopped: bool,
    stop_error: Option<String>,
}

/// Process-wide monotonic frame generation counter so a recreated watcher after idle teardown
/// or LRU eviction never reuses generation numbers from an earlier stream epoch.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::SeqCst)
}

/// Returns true when ScreenCaptureKit's `SCStreamFrameInfoContentRect` indicates that the
/// window resized or became letterboxed/pillarboxed inside the pinned stream buffer.
pub fn needs_reconfigure_for_content_rect(configured_pt: (f64, f64), content_rect: Rect) -> bool {
    content_rect.x.abs() > 0.5
        || content_rect.y.abs() > 0.5
        || (content_rect.w - configured_pt.0).abs() > 1.0
        || (content_rect.h - configured_pt.1).abs() > 1.0
}

impl WindowStreamState {
    pub fn new(window_id: u32, width_pt: f64, height_pt: f64, px_per_pt: f64) -> Self {
        let w = width_pt.max(1.0);
        let h = height_pt.max(1.0);
        WindowStreamState {
            window_id,
            inner: Mutex::new(StreamInner {
                generation: 0,
                min_retained_gen: 0,
                last_resize_gen: 0,
                configured_size_pt: (w, h),
                width_pt: w,
                height_pt: h,
                px_per_pt: px_per_pt.max(0.1),
                prev_dims: None,
                prev_tile_hashes: Vec::new(),
                prev_tile_cols: 0,
                history: VecDeque::with_capacity(MAX_HISTORY_EVENTS),
                latest: None,
                last_change_at: None,
                last_idle_at: None,
                stopped: false,
                stop_error: None,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn configured_size_pt(&self) -> (f64, f64) {
        self.inner.lock().unwrap().configured_size_pt
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().unwrap().stopped
    }

    pub fn mark_stopped(&self, err: Option<String>) {
        let mut g = self.inner.lock().unwrap();
        g.stopped = true;
        g.stop_error = err;
        self.cv.notify_all();
    }

    pub fn record_idle(&self) {
        let mut g = self.inner.lock().unwrap();
        g.last_idle_at = Some(Instant::now());
        self.cv.notify_all();
    }

    /// Ingest a decoded BGRA frame and optional `SCStreamFrameInfoDirtyRects` (already converted
    /// to window points). Automatically falls back to tile-based pixel diffing when SCK omits
    /// dirty rects, reports empty rects, or reports whole-frame damage on a Metal/Qt swapchain.
    /// Returns `(new_generation, dirty_source, dirty_rect_count)`.
    pub fn ingest_frame(
        &self,
        width_px: u32,
        height_px: u32,
        width_pt: f64,
        height_pt: f64,
        bgra: Vec<u8>,
        sck_dirty_pt: Option<Vec<Rect>>,
    ) -> (u64, DirtySource, usize) {
        let w_pt = width_pt.max(1.0);
        let h_pt = height_pt.max(1.0);
        let scale = (width_px as f64 / w_pt).clamp(0.1, 8.0);
        let bpr = width_px as usize * 4;
        let bounds = Rect::new(0.0, 0.0, w_pt, h_pt);
        let (curr_hashes, curr_cols) =
            ocr_cache::hash_rgba_tiles(&bgra, width_px, height_px, bpr, DEFAULT_DIFF_TILE_PX);

        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        let first_frame = g.prev_dims.is_none();
        let resized = g
            .prev_dims
            .is_some_and(|(pw, ph)| pw != width_px || ph != height_px)
            || (g.generation > 0
                && ((g.width_pt - w_pt).abs() > 0.5 || (g.height_pt - h_pt).abs() > 0.5));

        let (dirty_rects, source, visual_change) = if first_frame || resized {
            (vec![bounds], DirtySource::InitialFrame, true)
        } else {
            // Check whether SCK provided usable partial dirty rects.
            let sck_usable = sck_dirty_pt.as_ref().and_then(|rs| {
                if rs.is_empty() {
                    return None;
                }
                let cov = ocr_cache::coverage_ratio(rs, bounds);
                if cov < FULL_DAMAGE_REFINE_THRESHOLD {
                    Some(rs.clone())
                } else {
                    None
                }
            });

            if let Some(rs) = sck_usable {
                (rs, DirtySource::StreamMetadata, true)
            } else {
                // Metal/Qt fallback: diff tile hashes against the previous frame.
                let diff = ocr_cache::dirty_rects_from_tile_hashes(
                    &g.prev_tile_hashes,
                    &curr_hashes,
                    curr_cols,
                    width_px,
                    height_px,
                    scale,
                    DEFAULT_DIFF_TILE_PX,
                );
                if diff.is_empty() {
                    (vec![], DirtySource::PixelDiffFallback, false)
                } else {
                    (diff, DirtySource::PixelDiffFallback, true)
                }
            }
        };

        g.width_pt = w_pt;
        g.height_pt = h_pt;
        g.px_per_pt = scale;
        g.prev_dims = Some((width_px, height_px));
        g.prev_tile_hashes = curr_hashes;
        g.prev_tile_cols = curr_cols;

        if visual_change {
            let generation = next_generation();
            g.generation = generation;
            if first_frame || resized {
                // Any consumer holding a generation older than this initial/resized frame
                // (including from a previous watcher before idle teardown) MUST full-refresh.
                g.last_resize_gen = generation;
                g.history.clear();
                g.min_retained_gen = generation;
            } else {
                if g.history.len() >= MAX_HISTORY_EVENTS {
                    if let Some(evicted) = g.history.pop_front() {
                        g.min_retained_gen = g.min_retained_gen.max(evicted.generation);
                    }
                }
                g.history.push_back(DirtyEvent {
                    generation,
                    rects: dirty_rects.clone(),
                    source,
                });
            }
            g.last_change_at = Some(now);
            g.latest = Some(Arc::new(StreamFrame {
                window_id: self.window_id,
                generation,
                width_px,
                height_px,
                width_pt: w_pt,
                height_pt: h_pt,
                px_per_pt: scale,
                bytes_per_row: bpr,
                bgra,
                captured_at: now,
            }));
            self.cv.notify_all();
            (generation, source, dirty_rects.len())
        } else {
            g.last_idle_at = Some(now);
            // Keep latest timestamp fresh without advancing dirty generation.
            if g.latest.is_none() {
                let generation = next_generation();
                g.generation = generation;
                g.min_retained_gen = generation;
                g.last_resize_gen = generation;
                g.latest = Some(Arc::new(StreamFrame {
                    window_id: self.window_id,
                    generation,
                    width_px,
                    height_px,
                    width_pt: w_pt,
                    height_pt: h_pt,
                    px_per_pt: scale,
                    bytes_per_row: bpr,
                    bgra,
                    captured_at: now,
                }));
            }
            let generation = g.generation;
            self.cv.notify_all();
            (generation, source, 0)
        }
    }

    pub fn latest_frame(&self) -> Option<Arc<StreamFrame>> {
        self.inner.lock().unwrap().latest.clone()
    }

    fn verified_at_locked(g: &StreamInner, frame: &StreamFrame) -> Instant {
        match g.last_idle_at {
            Some(idle) if idle > frame.captured_at => idle,
            _ => frame.captured_at,
        }
    }

    /// Return the latest frame along with its freshest verification timestamp
    /// (`max(frame.captured_at, last_idle_at)`), so static windows receiving
    /// `SC_FRAME_STATUS_IDLE` heartbeats stay fresh.
    pub fn latest_frame_with_freshness(&self) -> Option<(Arc<StreamFrame>, Instant)> {
        let g = self.inner.lock().unwrap();
        let f = g.latest.as_ref().map(Arc::clone)?;
        let ts = Self::verified_at_locked(&g, &f);
        Some((f, ts))
    }

    /// Wait up to `timeout` for at least one frame and return it with its freshness timestamp.
    pub fn wait_for_first_frame_with_freshness(
        &self,
        timeout: Duration,
    ) -> Option<(Arc<StreamFrame>, Instant)> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(f) = g.latest.as_ref().map(Arc::clone) {
                let ts = Self::verified_at_locked(&g, &f);
                return Some((f, ts));
            }
            if g.stopped {
                return None;
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                let f = g.latest.as_ref().map(Arc::clone)?;
                let ts = Self::verified_at_locked(&g, &f);
                return Some((f, ts));
            }
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.inner.lock().unwrap().generation
    }

    fn poll_dirty_locked(&self, g: &StreamInner, since_gen: u64) -> DirtyPoll {
        let active = !g.stopped;
        let frame_size_pt = (g.width_pt, g.height_pt);
        let px_per_pt = g.px_per_pt;

        if g.generation == 0 || since_gen == g.generation {
            return DirtyPoll {
                window_id: self.window_id,
                generation: g.generation,
                dirty_rects: vec![],
                full_invalidated: false,
                source: DirtySource::StreamMetadata,
                frame_size_pt,
                px_per_pt,
                active,
            };
        }

        // `since_gen > g.generation` can only happen if a caller held a generation from a
        // different epoch/watcher; always treat it as full invalidation instead of a clean hit.
        if since_gen == 0
            || since_gen > g.generation
            || since_gen < g.last_resize_gen
            || since_gen < g.min_retained_gen
        {
            return DirtyPoll {
                window_id: self.window_id,
                generation: g.generation,
                dirty_rects: vec![Rect::new(0.0, 0.0, g.width_pt, g.height_pt)],
                full_invalidated: true,
                source: if since_gen == 0 {
                    DirtySource::InitialFrame
                } else {
                    DirtySource::FullInvalidated
                },
                frame_size_pt,
                px_per_pt,
                active,
            };
        }

        let mut dirty = Vec::new();
        let mut source = DirtySource::StreamMetadata;
        for ev in &g.history {
            if ev.generation > since_gen {
                dirty.extend(ev.rects.iter().copied());
                source = ev.source;
            }
        }
        DirtyPoll {
            window_id: self.window_id,
            generation: g.generation,
            dirty_rects: dirty,
            full_invalidated: false,
            source,
            frame_size_pt,
            px_per_pt,
            active,
        }
    }

    /// Return accumulated dirty rects strictly after `since_gen`.
    pub fn poll_dirty(&self, since_gen: u64) -> DirtyPoll {
        let g = self.inner.lock().unwrap();
        self.poll_dirty_locked(&g, since_gen)
    }

    /// Atomically capture `(latest_frame, poll_dirty(since_gen))` under a single mutex lock so
    /// `frame.generation == poll.generation` is strictly guaranteed (no torn read between frames).
    pub fn snapshot_and_poll(&self, since_gen: u64) -> Option<(Arc<StreamFrame>, DirtyPoll)> {
        let g = self.inner.lock().unwrap();
        let frame = g.latest.as_ref().map(Arc::clone)?;
        let poll = self.poll_dirty_locked(&g, since_gen);
        Some((frame, poll))
    }

    /// Wait up to `timeout` for at least one frame, then return `(frame, poll)` atomically under
    /// the same lock.
    pub fn wait_snapshot_and_poll(
        &self,
        since_gen: u64,
        timeout: Duration,
    ) -> Option<(Arc<StreamFrame>, DirtyPoll)> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(frame) = g.latest.as_ref().map(Arc::clone) {
                let poll = self.poll_dirty_locked(&g, since_gen);
                return Some((frame, poll));
            }
            if g.stopped {
                return None;
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                let frame = g.latest.as_ref().map(Arc::clone)?;
                let poll = self.poll_dirty_locked(&g, since_gen);
                return Some((frame, poll));
            }
        }
    }

    /// Wait until at least one frame has been captured (or timeout/stop).
    pub fn wait_for_first_frame(&self, timeout: Duration) -> Option<Arc<StreamFrame>> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(f) = &g.latest {
                return Some(Arc::clone(f));
            }
            if g.stopped {
                return None;
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                return g.latest.clone();
            }
        }
    }

    /// Wait until no dirty rects intersect `regions` (or the whole window if `regions` is empty)
    /// for `quiet` duration, capped at `cap`. Returns `(waited_ms, settled)`.
    pub fn wait_for_quiet(&self, regions: &[Rect], quiet: Duration, cap: Duration) -> (u64, bool) {
        let start = Instant::now();
        let deadline = start + cap;
        let mut last_dirty_in_region = start;
        let mut seen_gen = self.current_generation();
        loop {
            let poll = self.poll_dirty(seen_gen);
            if poll.generation > seen_gen {
                seen_gen = poll.generation;
                let hits_region = if regions.is_empty() || poll.full_invalidated {
                    !poll.dirty_rects.is_empty()
                } else {
                    poll.dirty_rects
                        .iter()
                        .any(|d| regions.iter().any(|r| ocr_cache::rects_intersect(d, r)))
                };
                if hits_region {
                    last_dirty_in_region = Instant::now();
                }
            }
            if last_dirty_in_region.elapsed() >= quiet {
                return (start.elapsed().as_millis() as u64, true);
            }
            let now = Instant::now();
            if now >= deadline {
                return (start.elapsed().as_millis() as u64, false);
            }
            let sleep_for = (quiet.saturating_sub(last_dirty_in_region.elapsed()))
                .min(deadline.saturating_duration_since(now))
                .min(Duration::from_millis(25));
            let g = self.inner.lock().unwrap();
            if g.stopped {
                return (start.elapsed().as_millis() as u64, false);
            }
            if g.generation == seen_gen {
                let _ = self.cv.wait_timeout(g, sleep_for).unwrap();
            }
        }
    }
}

// ---------- Global metrics & Objective-C delegate bridge ----------

static FRAMES_RECEIVED: AtomicU64 = AtomicU64::new(0);
static SCK_DIRTY_FRAMES: AtomicU64 = AtomicU64::new(0);
static FALLBACK_DIFF_FRAMES: AtomicU64 = AtomicU64::new(0);
static IDLE_FRAMES: AtomicU64 = AtomicU64::new(0);
static TEARDOWNS: AtomicU64 = AtomicU64::new(0);

/// Map from `AxleStreamDelegate` object pointer address -> `Arc<WindowStreamState>`.
/// Using a pointer-keyed map guarantees callbacks can never dereference freed memory even if
/// ScreenCaptureKit delivers one final sample concurrently with teardown.
static DELEGATES: OnceLock<Mutex<HashMap<usize, Arc<WindowStreamState>>>> = OnceLock::new();

fn delegates() -> &'static Mutex<HashMap<usize, Arc<WindowStreamState>>> {
    DELEGATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resolve an `extern NSString * const` symbol exported by `ScreenCaptureKit.framework` safely
/// via `dlsym(RTLD_DEFAULT, ...)` (returns the bridged `CFStringRef` pointer).
fn sc_frame_info_key(sym: &CStr) -> Option<*const c_void> {
    let addr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, sym.as_ptr()) };
    if addr.is_null() {
        return None;
    }
    let cf_ptr = unsafe { *(addr as *const *const c_void) };
    if cf_ptr.is_null() {
        None
    } else {
        Some(cf_ptr)
    }
}

fn key_status() -> Option<*const c_void> {
    static K: OnceLock<Option<usize>> = OnceLock::new();
    (*K.get_or_init(|| sc_frame_info_key(c"SCStreamFrameInfoStatus").map(|p| p as usize)))
        .map(|u| u as *const c_void)
}

fn key_dirty_rects() -> Option<*const c_void> {
    static K: OnceLock<Option<usize>> = OnceLock::new();
    (*K.get_or_init(|| sc_frame_info_key(c"SCStreamFrameInfoDirtyRects").map(|p| p as usize)))
        .map(|u| u as *const c_void)
}

fn key_content_rect() -> Option<*const c_void> {
    static K: OnceLock<Option<usize>> = OnceLock::new();
    (*K.get_or_init(|| sc_frame_info_key(c"SCStreamFrameInfoContentRect").map(|p| p as usize)))
        .map(|u| u as *const c_void)
}

/// Extract `SCStreamFrameInfoDirtyRects` from the first sample attachment dictionary, converting
/// pixel rectangles into window points via `1.0 / scale`. Handles both `CFDictionary` (via
/// `CGRectMakeWithDictionaryRepresentation`) and `NSValue` (`rectValue`).
unsafe fn extract_dirty_rects(att_dict: CFTypeRef, px_per_pt: f64) -> Option<Vec<Rect>> {
    let key = key_dirty_rects()?;
    let arr_ptr = CFDictionaryGetValue(att_dict, key) as CFArrayRef;
    if arr_ptr.is_null() {
        return None;
    }
    let count = CFArrayGetCount(arr_ptr);
    if count <= 0 {
        return Some(vec![]);
    }
    let inv = 1.0 / px_per_pt.max(0.1);
    let dict_tid = CFDictionaryGetTypeID();
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let elem = CFArrayGetValueAtIndex(arr_ptr, i);
        if elem.is_null() {
            continue;
        }
        let mut r = CGRect::default();
        let parsed = if CFGetTypeID(elem) == dict_tid {
            CGRectMakeWithDictionaryRepresentation(elem, &mut r)
        } else {
            let obj = elem as *mut AnyObject;
            let responds: bool = msg_send![obj, respondsToSelector: sel!(rectValue)];
            if responds {
                r = msg_send![obj, rectValue];
                true
            } else {
                false
            }
        };
        if parsed && r.size.width > 0.0 && r.size.height > 0.0 {
            out.push(Rect::new(
                r.origin.x * inv,
                r.origin.y * inv,
                r.size.width * inv,
                r.size.height * inv,
            ));
        }
    }
    Some(out)
}

unsafe fn extract_content_rect(att_dict: CFTypeRef) -> Option<Rect> {
    let key = key_content_rect()?;
    let val = CFDictionaryGetValue(att_dict, key);
    if val.is_null() {
        return None;
    }
    let mut r = CGRect::default();
    if CGRectMakeWithDictionaryRepresentation(val, &mut r) && r.size.width > 0.0 && r.size.height > 0.0 {
        Some(Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height))
    } else {
        None
    }
}

unsafe extern "C-unwind" fn on_sample_buffer(
    this: *mut AnyObject,
    _sel: Sel,
    _stream: *mut AnyObject,
    sample_buffer: *const c_void,
    output_type: isize,
) {
    if output_type != SC_OUTPUT_TYPE_SCREEN || sample_buffer.is_null() {
        return;
    }
    objc2::rc::autoreleasepool(|_| on_sample_buffer_inner(this, sample_buffer));
}

unsafe fn on_sample_buffer_inner(this: *mut AnyObject, sample_buffer: *const c_void) {
    let state = {
        let map = delegates().lock().unwrap();
        map.get(&(this as usize)).cloned()
    };
    let Some(state) = state else { return };

    // Inspect attachments dictionary for SCFrameStatus + SCStreamFrameInfoDirtyRects.
    let mut status: Option<i64> = None;
    let mut att_dict: CFTypeRef = null();
    let atts = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
    if !atts.is_null() && CFArrayGetCount(atts) > 0 {
        att_dict = CFArrayGetValueAtIndex(atts, 0);
        if !att_dict.is_null() {
            if let Some(sk) = key_status() {
                let sv = CFDictionaryGetValue(att_dict, sk);
                if !sv.is_null() {
                    let n = CFNumber::wrap_under_get_rule(sv as *const _);
                    status = n.to_i64();
                }
            }
        }
    }

    match status {
        Some(SC_FRAME_STATUS_IDLE) => {
            IDLE_FRAMES.fetch_add(1, Ordering::Relaxed);
            state.record_idle();
            return;
        }
        Some(SC_FRAME_STATUS_STOPPED) => {
            state.mark_stopped(None);
            return;
        }
        Some(SC_FRAME_STATUS_COMPLETE) | Some(SC_FRAME_STATUS_STARTED) | None => {}
        Some(_) => return, // Blank / Suspended
    }

    let pb = CMSampleBufferGetImageBuffer(sample_buffer);
    if pb.is_null() {
        return;
    }
    let fmt = CVPixelBufferGetPixelFormatType(pb);
    if fmt != PIXEL_FORMAT_BGRA {
        return;
    }
    if CVPixelBufferLockBaseAddress(pb, CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
        return;
    }
    let w = CVPixelBufferGetWidth(pb);
    let h = CVPixelBufferGetHeight(pb);
    let bpr = CVPixelBufferGetBytesPerRow(pb);
    let base = CVPixelBufferGetBaseAddress(pb);

    let packed = if !base.is_null() && w > 0 && h > 0 && bpr >= w * 4 {
        let row_bytes = w * 4;
        let mut buf = vec![0u8; h * row_bytes];
        for y in 0..h {
            let src = std::slice::from_raw_parts(base.add(y * bpr), row_bytes);
            buf[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
        }
        Some(buf)
    } else {
        None
    };
    CVPixelBufferUnlockBaseAddress(pb, CV_PIXEL_BUFFER_LOCK_READ_ONLY);

    let Some(bgra) = packed else { return };

    let configured = state.configured_size_pt();
    let (w_pt, h_pt) = if !att_dict.is_null() {
        if let Some(cr) = extract_content_rect(att_dict) {
            if needs_reconfigure_for_content_rect(configured, cr) {
                // Window resized after stream start: SCStream pins the output buffer size and
                // letterboxes/pillarboxes the content. Stop this watcher immediately without
                // ingesting shifted coordinates so the next `ensure_watching` recreates a fresh
                // stream matching the new window bounds.
                state.mark_stopped(Some("window resized (stream needs reconfigure)".into()));
                return;
            }
            (cr.w, cr.h)
        } else {
            configured
        }
    } else {
        configured
    };
    let px_per_pt = (w as f64 / w_pt.max(1.0)).clamp(0.1, 8.0);
    let sck_dirty = if !att_dict.is_null() {
        extract_dirty_rects(att_dict, px_per_pt)
    } else {
        None
    };

    FRAMES_RECEIVED.fetch_add(1, Ordering::Relaxed);
    let (_gen, source, count) = state.ingest_frame(w as u32, h as u32, w_pt, h_pt, bgra, sck_dirty);
    match source {
        DirtySource::StreamMetadata => {
            SCK_DIRTY_FRAMES.fetch_add(1, Ordering::Relaxed);
        }
        DirtySource::PixelDiffFallback => {
            FALLBACK_DIFF_FRAMES.fetch_add(1, Ordering::Relaxed);
            if count == 0 {
                IDLE_FRAMES.fetch_add(1, Ordering::Relaxed);
            }
        }
        _ => {}
    }
}

unsafe extern "C-unwind" fn on_stream_stopped(
    this: *mut AnyObject,
    _sel: Sel,
    _stream: *mut AnyObject,
    error: *mut AnyObject,
) {
    objc2::rc::autoreleasepool(|_| {
        let state = {
            let map = delegates().lock().unwrap();
            map.get(&(this as usize)).cloned()
        };
        if let Some(state) = state {
            let msg = if error.is_null() {
                None
            } else {
                nsstr(msg_send![error, localizedDescription])
            };
            state.mark_stopped(msg);
        }
    });
}

fn delegate_class() -> &'static AnyClass {
    static CLS: OnceLock<&'static AnyClass> = OnceLock::new();
    CLS.get_or_init(
        || match ClassBuilder::new(c"AxleStreamDelegate", class(c"NSObject")) {
            Some(mut b) => {
                unsafe {
                    b.add_method(
                        sel!(stream:didOutputSampleBuffer:ofType:),
                        on_sample_buffer
                            as unsafe extern "C-unwind" fn(
                                *mut AnyObject,
                                Sel,
                                *mut AnyObject,
                                *const c_void,
                                isize,
                            ),
                    );
                    b.add_method(
                        sel!(stream:didStopWithError:),
                        on_stream_stopped
                            as unsafe extern "C-unwind" fn(
                                *mut AnyObject,
                                Sel,
                                *mut AnyObject,
                                *mut AnyObject,
                            ),
                    );
                }
                b.register()
            }
            None => class(c"AxleStreamDelegate"),
        },
    )
}

// ---------- Active watcher & lazy manager ----------

struct ActiveWatcher {
    window_id: u32,
    state: Arc<WindowStreamState>,
    last_accessed: Instant,
    registered: bool,
    stream: *mut AnyObject,
    delegate: *mut AnyObject,
    queue: *mut c_void,
}

unsafe impl Send for ActiveWatcher {}

impl ActiveWatcher {
    fn start(window_id: u32) -> Result<Self, String> {
        if !crate::ax::grants().screen_recording {
            return Err("Axle.app has no Screen Recording grant".into());
        }
        if AnyClass::get(c"SCStream").is_none() {
            return Err("SCStream is unavailable on this macOS version".into());
        }
        let (sc_win, _content, _frame) = crate::capture::find_sc_window(window_id)?;
        unsafe {
            let filter: *mut AnyObject = msg_send![class(c"SCContentFilter"), alloc];
            let filter: *mut AnyObject =
                msg_send![filter, initWithDesktopIndependentWindow: sc_win.as_ptr()];
            if filter.is_null() {
                return Err(format!("SCContentFilter failed for window {window_id}"));
            }
            let pps: f32 = msg_send![filter, pointPixelScale];
            let content_rect: CGRect = msg_send![filter, contentRect];
            let w_pt = content_rect.size.width.max(1.0);
            let h_pt = content_rect.size.height.max(1.0);
            let mut scale = (pps as f64).clamp(1.0, 2.0);
            let longest = w_pt.max(h_pt) * scale;
            if longest > MAX_STREAM_DIM {
                scale *= MAX_STREAM_DIM / longest;
            }
            let pw = (w_pt * scale).round().max(1.0) as usize;
            let ph = (h_pt * scale).round().max(1.0) as usize;

            let cfg: *mut AnyObject = msg_send![class(c"SCStreamConfiguration"), alloc];
            let cfg: *mut AnyObject = msg_send![cfg, init];
            let _: () = msg_send![cfg, setWidth: pw];
            let _: () = msg_send![cfg, setHeight: ph];
            let _: () = msg_send![cfg, setPixelFormat: PIXEL_FORMAT_BGRA];
            let _: () = msg_send![cfg, setShowsCursor: false];
            let _: () = msg_send![cfg, setScalesToFit: true];
            let _: () = msg_send![cfg, setPreservesAspectRatio: true];
            let _: () = msg_send![cfg, setQueueDepth: 2isize];
            let _: () = msg_send![cfg, setMinimumFrameInterval: CMTime::make(1, 10)];

            let delegate: *mut AnyObject = msg_send![delegate_class(), new];
            let state = Arc::new(WindowStreamState::new(window_id, w_pt, h_pt, scale));
            delegates()
                .lock()
                .unwrap()
                .insert(delegate as usize, Arc::clone(&state));

            let stream: *mut AnyObject = msg_send![class(c"SCStream"), alloc];
            let stream: *mut AnyObject =
                msg_send![stream, initWithFilter: filter, configuration: cfg, delegate: delegate];
            let _: () = msg_send![filter, release];
            let _: () = msg_send![cfg, release];
            if stream.is_null() {
                delegates().lock().unwrap().remove(&(delegate as usize));
                let _: () = msg_send![delegate, release];
                return Err(format!("SCStream init failed for window {window_id}"));
            }

            let label = CString::new(format!("com.orellius.axle.stream.{window_id}")).unwrap();
            let queue = dispatch_queue_create(label.as_ptr(), null());

            let mut add_err: *mut AnyObject = null_mut();
            let added: bool = msg_send![stream, addStreamOutput: delegate, type: SC_OUTPUT_TYPE_SCREEN, sampleHandlerQueue: queue, error: &mut add_err];
            if !added {
                let msg = if add_err.is_null() {
                    String::new()
                } else {
                    nsstr(msg_send![add_err, localizedDescription]).unwrap_or_default()
                };
                delegates().lock().unwrap().remove(&(delegate as usize));
                let _: () = msg_send![stream, release];
                let _: () = msg_send![delegate, release];
                if !queue.is_null() {
                    dispatch_release(queue);
                }
                return Err(format!("SCStream addStreamOutput failed: {msg}"));
            }

            let (tx, rx) = mpsc::channel::<Option<String>>();
            let tx = Mutex::new(tx);
            let block = RcBlock::new(move |err: *mut AnyObject| {
                let msg = if err.is_null() {
                    None
                } else {
                    nsstr(msg_send![err, localizedDescription])
                };
                let _ = tx.lock().unwrap().send(msg);
            });
            let _: () = msg_send![stream, startCaptureWithCompletionHandler: &*block];
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(None) => {
                    logf!("stream_watch: started SCStream for window {window_id} ({pw}x{ph} px, scale {:.2})", scale);
                    Ok(ActiveWatcher {
                        window_id,
                        state,
                        last_accessed: Instant::now(),
                        registered: false,
                        stream,
                        delegate,
                        queue,
                    })
                }
                Ok(Some(msg)) => {
                    delegates().lock().unwrap().remove(&(delegate as usize));
                    let _: () = msg_send![stream, release];
                    let _: () = msg_send![delegate, release];
                    if !queue.is_null() {
                        dispatch_release(queue);
                    }
                    Err(format!("SCStream startCapture failed: {msg}"))
                }
                Err(_) => {
                    delegates().lock().unwrap().remove(&(delegate as usize));
                    let _: () = msg_send![stream, release];
                    let _: () = msg_send![delegate, release];
                    if !queue.is_null() {
                        dispatch_release(queue);
                    }
                    Err(format!("SCStream startCapture timed out for window {window_id}"))
                }
            }
        }
    }
}

impl Drop for ActiveWatcher {
    fn drop(&mut self) {
        self.state.mark_stopped(None);
        // Invalidate cached OCR entries for this window only when a registered watcher tears down
        // so a future watcher recreation can never serve stale OCR lines across an unobserved gap.
        if self.registered {
            crate::incremental_ocr::invalidate(self.window_id);
        }
        delegates().lock().unwrap().remove(&(self.delegate as usize));
        unsafe {
            if !self.stream.is_null() {
                if !self.delegate.is_null() {
                    let mut err: *mut AnyObject = null_mut();
                    let _: bool = msg_send![self.stream, removeStreamOutput: self.delegate, type: SC_OUTPUT_TYPE_SCREEN, error: &mut err];
                }
                let (tx, rx) = mpsc::channel::<()>();
                let tx = Mutex::new(tx);
                let block = RcBlock::new(move |_err: *mut AnyObject| {
                    let _ = tx.lock().unwrap().send(());
                });
                let _: () = msg_send![self.stream, stopCaptureWithCompletionHandler: &*block];
                let _ = rx.recv_timeout(Duration::from_secs(2));
                let _: () = msg_send![self.stream, release];
                self.stream = null_mut();
            }
            if !self.delegate.is_null() {
                let _: () = msg_send![self.delegate, release];
                self.delegate = null_mut();
            }
            if !self.queue.is_null() {
                dispatch_release(self.queue);
                self.queue = null_mut();
            }
        }
        TEARDOWNS.fetch_add(1, Ordering::Relaxed);
        logf!("stream_watch: torn down SCStream for window {}", self.window_id);
    }
}

struct Registry {
    watchers: HashMap<u32, ActiveWatcher>,
    idle_ttl: Duration,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
/// Serializes cold-start `SCStream` creation so parallel callers (e.g. `drawn::read_regions`)
/// never race to open two competing `SCStream` instances on the same window.
static START_LOCK: Mutex<()> = Mutex::new(());
static REAPER_RUNNING: AtomicBool = AtomicBool::new(false);

fn configured_idle_ttl() -> Duration {
    std::env::var("AXLE_STREAM_TTL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(1000, 300_000)))
        .unwrap_or(DEFAULT_IDLE_TTL)
}

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            watchers: HashMap::new(),
            idle_ttl: configured_idle_ttl(),
        })
    })
}

/// Start the idle reaper thread if not already running (caller must hold `registry()` lock or
/// check under lock so a newly inserted watcher can never race with reaper exit).
fn spawn_reaper_locked() {
    if REAPER_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_millis(500));
        let expired: Vec<ActiveWatcher> = {
            let mut reg = registry().lock().unwrap();
            let ttl = reg.idle_ttl;
            let drop_ids: Vec<u32> = reg
                .watchers
                .iter()
                .filter(|(_, w)| w.last_accessed.elapsed() >= ttl || w.state.is_stopped())
                .map(|(&id, _)| id)
                .collect();
            let mut out = Vec::with_capacity(drop_ids.len());
            for id in drop_ids {
                if let Some(w) = reg.watchers.remove(&id) {
                    out.push(w);
                }
            }
            if reg.watchers.is_empty() {
                REAPER_RUNNING.store(false, Ordering::SeqCst);
                drop(reg);
                drop(out);
                return;
            }
            out
        };
        // Drop SCStream handles outside the global lock.
        drop(expired);
    });
}

/// Lazily ensure an `SCStream` watcher is running for `window_id` and touch its idle timer.
/// Returns the current frame generation (0 if first frame hasn't arrived yet).
pub fn ensure_watching(window_id: u32) -> Result<u64, String> {
    if window_id == 0 {
        return Err("window_id 0 cannot be watched".into());
    }
    // Fast path: already watching (no start lock required).
    {
        let mut reg = registry().lock().unwrap();
        if let Some(w) = reg.watchers.get_mut(&window_id) {
            if !w.state.is_stopped() {
                w.last_accessed = Instant::now();
                return Ok(w.state.current_generation());
            }
        }
    }

    // Slow path: serialize cold starts so parallel region reads never spawn duplicate streams
    // for the same window.
    let _start_guard = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stale: Option<ActiveWatcher> = {
        let mut reg = registry().lock().unwrap();
        if let Some(w) = reg.watchers.get_mut(&window_id) {
            if !w.state.is_stopped() {
                w.last_accessed = Instant::now();
                return Ok(w.state.current_generation());
            }
        }
        reg.watchers.remove(&window_id)
    };
    drop(stale);

    // Start the stream outside the global registry mutex, retrying transient start collisions.
    let mut watcher = crate::capture::retry_transient_capture(
        |_| ActiveWatcher::start(window_id),
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    )?;
    let generation = watcher.state.current_generation();
    let evicted: Option<ActiveWatcher> = {
        let mut reg = registry().lock().unwrap();
        if let Some(existing) = reg.watchers.get_mut(&window_id) {
            if !existing.state.is_stopped() {
                existing.last_accessed = Instant::now();
                let g = existing.state.current_generation();
                drop(reg);
                drop(watcher);
                return Ok(g);
            }
        }
        let ev = if reg.watchers.len() >= MAX_ACTIVE_WATCHERS {
            reg.watchers
                .iter()
                .min_by_key(|(_, w)| w.last_accessed)
                .map(|(&id, _)| id)
                .and_then(|id| reg.watchers.remove(&id))
        } else {
            None
        };
        watcher.registered = true;
        reg.watchers.insert(window_id, watcher);
        spawn_reaper_locked();
        ev
    };
    drop(evicted);
    Ok(generation)
}

fn state_for(window_id: u32) -> Option<Arc<WindowStreamState>> {
    let mut reg = registry().lock().unwrap();
    let w = reg.watchers.get_mut(&window_id)?;
    if w.state.is_stopped() {
        return None;
    }
    w.last_accessed = Instant::now();
    Some(Arc::clone(&w.state))
}

/// Look up an active watcher's state WITHOUT bumping its idle TTL (`last_accessed`).
fn peek_state_for(window_id: u32) -> Option<Arc<WindowStreamState>> {
    let reg = registry().lock().unwrap();
    let w = reg.watchers.get(&window_id)?;
    if w.state.is_stopped() {
        return None;
    }
    Some(Arc::clone(&w.state))
}

/// Extend an active watcher's idle TTL after its frame was successfully reused.
pub fn touch_watcher(window_id: u32) {
    let Some(reg) = REGISTRY.get() else { return };
    if let Some(w) = reg.lock().unwrap().watchers.get_mut(&window_id) {
        if !w.state.is_stopped() {
            w.last_accessed = Instant::now();
        }
    }
}

/// Whether an active (non-stopped) stream watcher is currently running for `window_id`.
/// Never starts a watcher.
pub fn is_watching(window_id: u32) -> bool {
    if window_id == 0 {
        return false;
    }
    let Some(reg) = REGISTRY.get() else { return false };
    reg.lock()
        .unwrap()
        .watchers
        .get(&window_id)
        .is_some_and(|w| !w.state.is_stopped())
}

/// Outcome of querying an already-active stream watcher for a capture frame without bumping TTL.
pub enum ActiveFrameLookup {
    /// No active watcher exists for `window_id`.
    NoWatcher,
    /// Active watcher has a frame plus its latest verification time (`max(captured_at, last_idle_at)`).
    Frame {
        frame: Arc<StreamFrame>,
        verified_at: Instant,
    },
    /// Watcher is active but produced no frame within `wait_timeout`.
    TimedOut,
}

/// Query an already-active stream watcher's latest BGRA frame and freshness timestamp WITHOUT
/// lazily starting a stream and WITHOUT bumping `last_accessed` (call [`touch_watcher`] only
/// after the frame passes eligibility).
pub fn active_frame_with_freshness(window_id: u32, wait_timeout: Duration) -> ActiveFrameLookup {
    if window_id == 0 || REGISTRY.get().is_none() {
        return ActiveFrameLookup::NoWatcher;
    }
    let Some(st) = peek_state_for(window_id) else {
        return ActiveFrameLookup::NoWatcher;
    };
    if let Some((frame, verified_at)) = st.latest_frame_with_freshness() {
        return ActiveFrameLookup::Frame { frame, verified_at };
    }
    match st.wait_for_first_frame_with_freshness(wait_timeout) {
        Some((frame, verified_at)) => ActiveFrameLookup::Frame { frame, verified_at },
        None if st.is_stopped() => ActiveFrameLookup::NoWatcher,
        None => ActiveFrameLookup::TimedOut,
    }
}

/// Poll dirty rectangles for `window_id` strictly after `since_gen`.
/// Returns `None` if no active watcher exists for `window_id`.
#[allow(dead_code)]
pub fn poll_dirty(window_id: u32, since_gen: u64) -> Option<DirtyPoll> {
    let st = state_for(window_id)?;
    Some(st.poll_dirty(since_gen))
}

/// Return the latest captured frame for `window_id` without copying pixels.
#[allow(dead_code)]
pub fn latest_frame(window_id: u32) -> Option<Arc<StreamFrame>> {
    let st = state_for(window_id)?;
    st.latest_frame()
}

/// Atomically return `(latest_frame, poll_dirty(since_gen))` under one lock so
/// `frame.generation == poll.generation` is guaranteed.
#[allow(dead_code)]
pub fn snapshot_and_poll(window_id: u32, since_gen: u64) -> Option<(Arc<StreamFrame>, DirtyPoll)> {
    let st = state_for(window_id)?;
    st.snapshot_and_poll(since_gen)
}

/// Wait up to `timeout` for the first frame and atomically return `(frame, poll)` under one lock.
pub fn wait_snapshot_and_poll(
    window_id: u32,
    since_gen: u64,
    timeout: Duration,
) -> Option<(Arc<StreamFrame>, DirtyPoll)> {
    let st = state_for(window_id)?;
    st.wait_snapshot_and_poll(since_gen, timeout)
}

/// Wait up to `timeout` for the first frame of an active watcher.
#[allow(dead_code)]
pub fn wait_for_first_frame(window_id: u32, timeout: Duration) -> Option<Arc<StreamFrame>> {
    let st = state_for(window_id)?;
    st.wait_for_first_frame(timeout)
}

/// Fast `SCStream`-backed pixel settle for `window_id`. Returns `Some((waited_ms, settled))`
/// when a watcher is active, or `None` if no stream watcher is running (caller falls back to
/// legacy capture-poll settle).
pub fn wait_for_quiet(
    window_id: u32,
    regions: &[Rect],
    quiet: Duration,
    cap: Duration,
) -> Option<(u64, bool)> {
    let st = state_for(window_id)?;
    Some(st.wait_for_quiet(regions, quiet, cap))
}

/// Explicitly stop watching `window_id` and release its `SCStream`.
pub fn stop_watching(window_id: u32) {
    let removed = {
        let mut reg = registry().lock().unwrap();
        reg.watchers.remove(&window_id)
    };
    drop(removed);
}

/// Stop all active stream watchers (called on `axle stop` / emergency cleanup).
pub fn stop_all() {
    let drained: Vec<ActiveWatcher> = {
        let mut reg = registry().lock().unwrap();
        reg.watchers.drain().map(|(_, w)| w).collect()
    };
    drop(drained);
}

/// Configure idle teardown TTL (primarily for diagnostics or tuning).
#[allow(dead_code)]
pub fn set_idle_ttl(ttl: Duration) {
    registry().lock().unwrap().idle_ttl = ttl;
}

/// Current diagnostic metrics across all watchers.
pub fn stats() -> WatcherStats {
    let active_watchers = REGISTRY.get().map_or(0, |r| r.lock().unwrap().watchers.len());
    WatcherStats {
        active_watchers,
        frames_received: FRAMES_RECEIVED.load(Ordering::Relaxed),
        sck_dirty_frames: SCK_DIRTY_FRAMES.load(Ordering::Relaxed),
        fallback_diff_frames: FALLBACK_DIFF_FRAMES.load(Ordering::Relaxed),
        idle_frames: IDLE_FRAMES.load(Ordering::Relaxed),
        teardowns: TEARDOWNS.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_bgra(w: u32, h: u32, val: u8) -> Vec<u8> {
        vec![val; w as usize * h as usize * 4]
    }

    #[test]
    fn sck_metadata_and_metal_pixel_diff_fallback_state_machine() {
        let st = WindowStreamState::new(101, 64.0, 64.0, 2.0);
        // Frame 1: initial frame (128x128 px @ 2x -> 64x64 pt).
        let f1 = blank_bgra(128, 128, 10);
        let (g1, s1, n1) = st.ingest_frame(128, 128, 64.0, 64.0, f1.clone(), None);
        assert_eq!((s1, n1), (DirtySource::InitialFrame, 1));
        assert!(g1 > 0);
        assert!(st.latest_frame().is_some());

        // Frame 2: SCK provides a clean partial dirty rect.
        let (g2, s2, n2) = st.ingest_frame(
            128,
            128,
            64.0,
            64.0,
            f1.clone(),
            Some(vec![Rect::new(10.0, 12.0, 20.0, 8.0)]),
        );
        assert_eq!((s2, n2), (DirtySource::StreamMetadata, 1));
        assert!(g2 > g1);

        // Frame 3: Metal swapchain reports full-frame dirty rect, but pixels did NOT change -> 0 dirty!
        let (g3, s3, n3) = st.ingest_frame(
            128,
            128,
            64.0,
            64.0,
            f1.clone(),
            Some(vec![Rect::new(0.0, 0.0, 64.0, 64.0)]),
        );
        assert_eq!((g3, s3, n3), (g2, DirtySource::PixelDiffFallback, 0));

        // Frame 4: Metal window omits dirty rects (`None`), but one localized tile changes!
        let mut f4 = f1.clone();
        // Mutate pixel (70, 35) -> tile (4, 2) -> window pt (32..40, 16..24).
        f4[(35 * 128 + 70) * 4] = 250;
        let (g4, s4, n4) = st.ingest_frame(128, 128, 64.0, 64.0, f4, None);
        assert_eq!((s4, n4), (DirtySource::PixelDiffFallback, 1));
        assert!(g4 > g2);

        // Polling since g1 accumulates BOTH frame 2 (SCK) and frame 4 (fallback diff)!
        let (snap_frame, poll) = st.snapshot_and_poll(g1).unwrap();
        assert_eq!(snap_frame.generation, poll.generation);
        assert_eq!(poll.generation, g4);
        assert!(!poll.full_invalidated);
        assert_eq!(poll.dirty_rects.len(), 2);
        assert_eq!(poll.dirty_rects[0], Rect::new(10.0, 12.0, 20.0, 8.0));
        assert_eq!(poll.dirty_rects[1], Rect::new(32.0, 16.0, 8.0, 8.0));

        // Polling at current gen returns empty dirty rects.
        let clean = st.poll_dirty(g4);
        assert!(clean.dirty_rects.is_empty());
        assert!(!clean.full_invalidated);
    }

    #[test]
    fn teardown_and_restart_never_serves_stale_cache_across_watcher_epochs() {
        let f = blank_bgra(100, 100, 5);
        // Watcher epoch 1 emits 3 frames.
        let st1 = WindowStreamState::new(404, 100.0, 100.0, 1.0);
        let (g1, _, _) = st1.ingest_frame(100, 100, 100.0, 100.0, f.clone(), None);
        let (g2, _, _) = st1.ingest_frame(
            100,
            100,
            100.0,
            100.0,
            f.clone(),
            Some(vec![Rect::new(5.0, 5.0, 10.0, 10.0)]),
        );
        let (g3, _, _) = st1.ingest_frame(
            100,
            100,
            100.0,
            100.0,
            f.clone(),
            Some(vec![Rect::new(20.0, 5.0, 10.0, 10.0)]),
        );
        assert!(g1 < g2 && g2 < g3);
        drop(st1); // simulated idle teardown / eviction

        // Watcher epoch 2 starts fresh for the same window; its initial frame gets a strictly
        // higher monotonic generation g4 > g3, and polling with the old cached gen g3 MUST force
        // full invalidation (never a clean empty hit!).
        let st2 = WindowStreamState::new(404, 100.0, 100.0, 1.0);
        let (g4, _, _) = st2.ingest_frame(100, 100, 100.0, 100.0, f.clone(), None);
        assert!(g4 > g3, "monotonic generation must exceed prior watcher epoch");
        let after_restart = st2.poll_dirty(g3);
        assert!(
            after_restart.full_invalidated,
            "stale gen from pre-teardown watcher must full-invalidate"
        );
        assert_eq!(after_restart.source, DirtySource::FullInvalidated);

        // Even if a caller somehow passed a future/higher gen than current, it must NOT be a clean hit.
        let future_gen = st2.poll_dirty(g4 + 999);
        assert!(future_gen.full_invalidated);

        // Once synced to g4, incremental dirty rects work normally while pre-teardown g3 still invalidates.
        let (g5, _, _) = st2.ingest_frame(
            100,
            100,
            100.0,
            100.0,
            f,
            Some(vec![Rect::new(10.0, 10.0, 12.0, 12.0)]),
        );
        let inc = st2.poll_dirty(g4);
        assert!(!inc.full_invalidated);
        assert_eq!(inc.generation, g5);
        assert_eq!(inc.dirty_rects, vec![Rect::new(10.0, 10.0, 12.0, 12.0)]);
        assert!(st2.poll_dirty(g3).full_invalidated);
    }

    #[test]
    fn content_rect_reconfigure_detects_letterboxing_and_resize() {
        let cfg = (1200.0, 800.0);
        assert!(!needs_reconfigure_for_content_rect(
            cfg,
            Rect::new(0.0, 0.0, 1200.0, 800.0)
        ));
        assert!(!needs_reconfigure_for_content_rect(
            cfg,
            Rect::new(0.25, 0.25, 1200.4, 799.6)
        ));
        // Letterbox / pillarbox offset from aspect-preserved SCStream scaling -> reconfigure!
        assert!(needs_reconfigure_for_content_rect(
            cfg,
            Rect::new(40.0, 0.0, 1120.0, 800.0)
        ));
        assert!(needs_reconfigure_for_content_rect(
            cfg,
            Rect::new(0.0, 24.0, 1200.0, 752.0)
        ));
        // Same origin, changed window size -> reconfigure!
        assert!(needs_reconfigure_for_content_rect(
            cfg,
            Rect::new(0.0, 0.0, 1400.0, 800.0)
        ));
    }

    #[test]
    fn snapshot_and_poll_stays_atomic_under_concurrent_frames() {
        let st = Arc::new(WindowStreamState::new(505, 100.0, 100.0, 1.0));
        let f = blank_bgra(100, 100, 0);
        let (mut since, _, _) = st.ingest_frame(100, 100, 100.0, 100.0, f.clone(), None);
        let st_writer = Arc::clone(&st);
        let writer = std::thread::spawn(move || {
            for k in 0..80 {
                st_writer.ingest_frame(
                    100,
                    100,
                    100.0,
                    100.0,
                    f.clone(),
                    Some(vec![Rect::new((k % 20) as f64, 0.0, 10.0, 10.0)]),
                );
            }
        });
        for _ in 0..80 {
            if let Some((frame, poll)) = st.snapshot_and_poll(since) {
                assert_eq!(
                    frame.generation, poll.generation,
                    "atomic snapshot_and_poll must never tear frame vs poll generation"
                );
                since = poll.generation;
            }
        }
        writer.join().unwrap();
    }

    #[test]
    fn resize_and_history_overflow_trigger_full_invalidation() {
        let st = WindowStreamState::new(202, 100.0, 100.0, 1.0);
        let f = blank_bgra(100, 100, 0);
        let (g_init, _, _) = st.ingest_frame(100, 100, 100.0, 100.0, f.clone(), None);
        // Push > MAX_HISTORY_EVENTS dirty frames.
        for k in 0..(MAX_HISTORY_EVENTS + 5) {
            st.ingest_frame(
                100,
                100,
                100.0,
                100.0,
                f.clone(),
                Some(vec![Rect::new((k % 10) as f64, 0.0, 10.0, 10.0)]),
            );
        }
        let stale = st.poll_dirty(g_init);
        assert!(stale.full_invalidated);
        assert_eq!(stale.source, DirtySource::FullInvalidated);

        // Resize triggers full invalidation even from the immediately preceding generation.
        let latest_gen = st.current_generation();
        let f_big = blank_bgra(200, 150, 0);
        st.ingest_frame(200, 150, 200.0, 150.0, f_big, None);
        let resized = st.poll_dirty(latest_gen);
        assert!(resized.full_invalidated);
        assert_eq!(resized.frame_size_pt, (200.0, 150.0));
    }

    #[test]
    fn wait_for_quiet_ignores_dirty_rects_outside_target_regions() {
        let st = Arc::new(WindowStreamState::new(303, 200.0, 200.0, 1.0));
        let f = blank_bgra(200, 200, 0);
        st.ingest_frame(200, 200, 200.0, 200.0, f.clone(), None);

        // Push a dirty rect outside our watched region (e.g. a spinner in the bottom-right).
        let st2 = Arc::clone(&st);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            st2.ingest_frame(
                200,
                200,
                200.0,
                200.0,
                f,
                Some(vec![Rect::new(160.0, 160.0, 20.0, 20.0)]),
            );
        });
        let region = vec![Rect::new(0.0, 0.0, 80.0, 80.0)];
        let (ms, settled) =
            st.wait_for_quiet(&region, Duration::from_millis(40), Duration::from_millis(300));
        t.join().unwrap();
        assert!(
            settled,
            "should settle quickly when dirty rects are outside region"
        );
        assert!(ms < 250, "waited too long: {ms}ms");
    }

    #[test]
    fn sc_frame_info_symbols_resolve_and_cmtime_layout_is_24_bytes() {
        assert_eq!(std::mem::size_of::<CMTime>(), 24);
        assert_eq!(CMTime::make(1, 10).flags, 1);
        // On macOS 12.3+, ScreenCaptureKit exports these frame info keys.
        assert!(key_status().is_some(), "SCStreamFrameInfoStatus should resolve");
        assert!(
            key_dirty_rects().is_some(),
            "SCStreamFrameInfoDirtyRects should resolve"
        );
        // Verify SCStreamConfiguration accepts our CMTime encoding & struct ABI headlessly.
        if let Some(cls) = AnyClass::get(c"SCStreamConfiguration") {
            objc2::rc::autoreleasepool(|_| unsafe {
                let cfg: *mut AnyObject = msg_send![cls, alloc];
                let cfg: *mut AnyObject = msg_send![cfg, init];
                assert!(!cfg.is_null());
                let want = CMTime::make(1, 10);
                let _: () = msg_send![cfg, setMinimumFrameInterval: want];
                let got: CMTime = msg_send![cfg, minimumFrameInterval];
                let _: () = msg_send![cfg, release];
                assert_eq!(got.value, want.value);
                assert_eq!(got.timescale, want.timescale);
            });
        }
        // Idle stats before starting any watcher show 0 active watchers.
        assert_eq!(stats().active_watchers, 0);
    }

    #[test]
    fn idle_heartbeat_advances_frame_freshness_without_replacing_frame() {
        let st = WindowStreamState::new(606, 64.0, 64.0, 1.0);
        let f = blank_bgra(64, 64, 7);
        st.ingest_frame(64, 64, 64.0, 64.0, f, None);
        let (frame0, ts0) = st.latest_frame_with_freshness().unwrap();
        assert_eq!(ts0, frame0.captured_at);

        std::thread::sleep(Duration::from_millis(10));
        st.record_idle();
        let (frame1, ts1) = st.latest_frame_with_freshness().unwrap();
        assert_eq!(frame1.generation, frame0.generation);
        assert!(
            ts1 > ts0,
            "SC_FRAME_STATUS_IDLE must advance freshness timestamp beyond captured_at"
        );
    }
}
