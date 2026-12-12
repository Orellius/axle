//! Reactive zero-token watcher runner & live registry (decision 0008b).
//!
//! Runs `Step::WaitForChange` conditions directly inside `axle-agent` with zero LLM round-trips:
//! - `TextAppear` / `TextDisappear`: sleeps on `stream_watch` dirty rects and runs Vision OCR
//!   via `incremental_ocr` ONLY when pixels actually change (re-OCRing dirty crops only).
//! - `PixelsIdle`: watches `stream_watch` dirty rects until quiet for `quiet_ms` (0 OCR calls).
//! - `PixelsChanged`: accumulates `stream_watch` dirty-rect union coverage until `min_area_ratio`.
//! - `AxChanged`: pumps `AXObserver` on the current thread's run loop until the first AX event.
//!
//! Exposes a thread-safe live registry (`active_watchers`, `active_count`, `cancel_all`,
//! `cancel_watcher`) for the Topbar `Watchers (N active)` submenu and wakes immediately on
//! `stop::stopped()` (Esc / `axle stop`), `cancel_all()`, or window close.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use axle_core::watch::ActiveWatcherSummary;
use axle_core::watch::{WatchDecision, WatchKind, WatchSample, WatchState};
use axle_core::Rect;

use crate::ax::{self, Ax};
use crate::incremental_ocr::{self, IncrementalOcrOptions};
use crate::observe::Observer;
use crate::stream_watch::{self, DirtyPoll};
use crate::{logf, stop};

/// Maximum wait for a cold-started `SCStream` baseline frame before entering change detection.
const BASELINE_FRAME_WAIT: Duration = Duration::from_millis(300);
/// Sleep slice for stream-backed watchers (woken immediately by `CANCEL_NOTIFY` on cancel).
const STREAM_POLL_SLICE: Duration = Duration::from_millis(25);
/// Sleep slice for `AXObserver` run-loop pumping so `stop::stopped()` / `cancel_all()` wake fast.
const AX_PUMP_SLICE: Duration = Duration::from_millis(15);
/// Fallback OCR polling interval only when `SCStream` cannot watch the window.
const DIRECT_OCR_FALLBACK_INTERVAL: Duration = Duration::from_millis(150);

// ---------- Live active watcher registry (Topbar `Watchers (N active)`) ----------

#[allow(dead_code)]
struct ActiveEntry {
    id: u64,
    app_name: String,
    window_id: u32,
    kind: WatchKind,
    started_at: Instant,
    timeout_ms: u64,
    cancelled: Arc<AtomicBool>,
}

static NEXT_WATCHER_ID: AtomicU64 = AtomicU64::new(1);
static REGISTRY: OnceLock<Mutex<HashMap<u64, ActiveEntry>>> = OnceLock::new();
static CANCEL_NOTIFY: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<u64, ActiveEntry>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cancel_notify() -> &'static (Mutex<u64>, Condvar) {
    CANCEL_NOTIFY.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn wake_cancelled_waiters() {
    let (lock, cv) = cancel_notify();
    let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    cv.notify_all();
}

fn sleep_until_cancel(d: Duration, cancelled: &AtomicBool) {
    if d.is_zero() || cancelled.load(Ordering::SeqCst) {
        return;
    }
    let (lock, cv) = cancel_notify();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if cancelled.load(Ordering::SeqCst) {
        return;
    }
    let _ = cv.wait_timeout(guard, d);
}

/// Snapshot of all currently running reactive watchers (sorted deterministically by watcher ID).
#[allow(dead_code)]
pub fn active_watchers() -> Vec<ActiveWatcherSummary> {
    let Some(reg) = REGISTRY.get() else {
        return Vec::new();
    };
    let map = reg.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<ActiveWatcherSummary> = map
        .values()
        .map(|e| ActiveWatcherSummary {
            id: e.id,
            app_name: e.app_name.clone(),
            window_id: e.window_id,
            kind: e.kind.clone(),
            description: e.kind.short_description(),
            elapsed_ms: e.started_at.elapsed().as_millis() as u64,
            timeout_ms: e.timeout_ms,
        })
        .collect();
    out.sort_by_key(|w| w.id);
    out
}

/// Number of currently running reactive watchers (lock-free fast path when never initialized).
#[allow(dead_code)]
pub fn active_count() -> usize {
    let Some(reg) = REGISTRY.get() else {
        return 0;
    };
    reg.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Cancel every running reactive watcher immediately and wake all sleeping watcher threads.
/// Returns the number of active watchers marked cancelled.
pub fn cancel_all() -> usize {
    let Some(reg) = REGISTRY.get() else {
        return 0;
    };
    let count = {
        let map = reg.lock().unwrap_or_else(|e| e.into_inner());
        for entry in map.values() {
            entry.cancelled.store(true, Ordering::SeqCst);
        }
        map.len()
    };
    if count > 0 {
        wake_cancelled_waiters();
    }
    count
}

/// Cancel a single active watcher by ID; returns `true` if found.
#[allow(dead_code)]
pub fn cancel_watcher(id: u64) -> bool {
    let Some(reg) = REGISTRY.get() else {
        return false;
    };
    let found = {
        let map = reg.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&id) {
            entry.cancelled.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    if found {
        wake_cancelled_waiters();
    }
    found
}

/// RAII guard registering an active watcher and guaranteeing deregistration on any exit path.
struct WatcherGuard {
    id: u64,
    cancelled: Arc<AtomicBool>,
}

impl WatcherGuard {
    fn register(app_name: String, window_id: u32, kind: WatchKind, timeout_ms: u64) -> Self {
        let id = NEXT_WATCHER_ID.fetch_add(1, Ordering::SeqCst);
        let cancelled = Arc::new(AtomicBool::new(false));
        let entry = ActiveEntry {
            id,
            app_name,
            window_id,
            kind,
            started_at: Instant::now(),
            timeout_ms,
            cancelled: Arc::clone(&cancelled),
        };
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, entry);
        crate::menubar::refresh_status();
        WatcherGuard { id, cancelled }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        crate::menubar::refresh_status();
    }
}

// ---------- Outcome types & backend abstraction ----------

/// Successful watcher wake-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchSuccess {
    pub elapsed_ms: u64,
    pub reason: String,
    pub method: &'static str,
}

/// Failure / abort reasons from running a reactive watcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchError {
    Invalid(String),
    Capture(String),
    WindowGone,
    Stopped { elapsed_ms: u64 },
    Cancelled { elapsed_ms: u64 },
    TimedOut { elapsed_ms: u64, reason: String },
    Failed(String),
}

impl WatchError {
    /// Log-safe error summary containing only the error variant and elapsed milliseconds
    /// (never raw watched text or app text).
    pub fn log_safe_summary(&self) -> String {
        match self {
            WatchError::Invalid(_) => "invalid".into(),
            WatchError::Capture(_) => "capture_error".into(),
            WatchError::WindowGone => "window_gone".into(),
            WatchError::Stopped { elapsed_ms } => format!("stopped({elapsed_ms}ms)"),
            WatchError::Cancelled { elapsed_ms } => format!("cancelled({elapsed_ms}ms)"),
            WatchError::TimedOut { elapsed_ms, .. } => format!("timed_out({elapsed_ms}ms)"),
            WatchError::Failed(_) => "failed".into(),
        }
    }
}

/// Pluggable backend enabling 100% headless deterministic unit testing of every watch condition,
/// cancellation, timeout, Esc stop, and incremental-OCR dirty gating.
pub trait WatchBackend {
    fn has_screen_recording(&self) -> bool;
    fn has_ax_observer(&self) -> bool;
    fn ensure_stream(&self, window_id: u32) -> Result<(), String>;
    fn current_generation(&self, window_id: u32) -> u64;
    fn wait_for_first_frame_gen(&self, window_id: u32, timeout: Duration) -> Option<u64>;
    fn poll_dirty(&self, window_id: u32, since_gen: u64) -> Option<DirtyPoll>;
    fn read_ocr_lines(
        &self,
        window_id: u32,
        origin: (f64, f64),
        size_pt: (f64, f64),
    ) -> Result<Vec<String>, String>;
    fn ax_events(&self) -> u64;
    fn pump_ax(&self, d: Duration);
    fn is_stopped(&self) -> bool;
    fn window_alive(&self) -> bool;
    /// Current `(origin_x, origin_y, width_pt, height_pt)` of the watched window.
    fn window_bounds(&self) -> (f64, f64, f64, f64);
}

/// Live macOS watcher backend wired to `stream_watch`, `incremental_ocr`, `Observer`, and `stop`.
pub struct LiveWatchBackend<'a> {
    win: &'a Ax,
    obs: Option<&'a Observer>,
}

impl<'a> LiveWatchBackend<'a> {
    pub fn new(win: &'a Ax, obs: Option<&'a Observer>) -> Self {
        LiveWatchBackend { win, obs }
    }
}

impl WatchBackend for LiveWatchBackend<'_> {
    fn has_screen_recording(&self) -> bool {
        ax::grants().screen_recording
    }

    fn has_ax_observer(&self) -> bool {
        self.obs.is_some()
    }

    fn ensure_stream(&self, window_id: u32) -> Result<(), String> {
        stream_watch::ensure_watching(window_id).map(|_| ())
    }

    fn current_generation(&self, window_id: u32) -> u64 {
        stream_watch::poll_dirty(window_id, 0).map_or(0, |p| p.generation)
    }

    fn wait_for_first_frame_gen(&self, window_id: u32, timeout: Duration) -> Option<u64> {
        stream_watch::wait_for_first_frame(window_id, timeout).map(|f| f.generation)
    }

    fn poll_dirty(&self, window_id: u32, since_gen: u64) -> Option<DirtyPoll> {
        stream_watch::poll_dirty(window_id, since_gen)
    }

    fn read_ocr_lines(
        &self,
        window_id: u32,
        origin: (f64, f64),
        size_pt: (f64, f64),
    ) -> Result<Vec<String>, String> {
        let opts = IncrementalOcrOptions {
            fast: false,
            words: false,
            upscale: None,
            max_dim: 6000,
            allow_stream: true,
        };
        let out = incremental_ocr::ocr_window_incremental(window_id, origin, size_pt, &opts)?;
        Ok(out.reads.into_iter().map(|r| r.line.text).collect())
    }

    fn ax_events(&self) -> u64 {
        self.obs.map_or(0, Observer::events)
    }

    fn pump_ax(&self, d: Duration) {
        match self.obs {
            Some(o) => o.pump(d),
            None => std::thread::sleep(d),
        }
    }

    fn is_stopped(&self) -> bool {
        stop::stopped()
    }

    fn window_alive(&self) -> bool {
        ax::alive(self.win.0)
    }

    fn window_bounds(&self) -> (f64, f64, f64, f64) {
        ax::screen_frame(self.win.0)
            .map(|r| (r.x, r.y, r.w.max(1.0), r.h.max(1.0)))
            .unwrap_or((0.0, 0.0, 1.0, 1.0))
    }
}

fn watch_method_label(kind: &WatchKind, stream_active: bool) -> &'static str {
    match kind {
        WatchKind::TextAppear { .. } | WatchKind::TextDisappear { .. } => {
            if stream_active {
                "watch_incremental_ocr"
            } else {
                "watch_ocr_fallback"
            }
        }
        WatchKind::PixelsIdle { .. } | WatchKind::PixelsChanged { .. } => "watch_stream_dirty",
        WatchKind::AxChanged => "watch_ax_observer",
    }
}

/// Run a reactive zero-token watcher against the live macOS window & observer.
pub fn run_watch(
    app_name: &str,
    win: &Ax,
    obs: Option<&Observer>,
    kind: &WatchKind,
    timeout_ms: Option<u64>,
) -> Result<WatchSuccess, WatchError> {
    let wid = ax::window_id(win);
    let backend = LiveWatchBackend::new(win, obs);
    let res = run_watch_with_backend(&backend, app_name, wid, kind, timeout_ms);
    match &res {
        Ok(ok) => logf!(
            "watcher app={} win={} kind={} ok=true method={} {}ms",
            app_name,
            wid,
            kind.log_safe_description(),
            ok.method,
            ok.elapsed_ms
        ),
        Err(err) => logf!(
            "watcher app={} win={} kind={} ok=false err={}",
            app_name,
            wid,
            kind.log_safe_description(),
            err.log_safe_summary()
        ),
    }
    res
}

/// Core reactive watch loop parameterized by [`WatchBackend`] (100% unit-testable headlessly).
pub fn run_watch_with_backend<B: WatchBackend>(
    backend: &B,
    app_name: &str,
    window_id: u32,
    kind: &WatchKind,
    timeout_ms: Option<u64>,
) -> Result<WatchSuccess, WatchError> {
    let mut state = WatchState::new(kind.clone(), timeout_ms).map_err(WatchError::Invalid)?;
    let timeout_cap_ms = state.timeout_ms();

    // Register in live Topbar registry; guaranteed removal on drop.
    let guard = WatcherGuard::register(app_name.to_string(), window_id, kind.clone(), timeout_cap_ms);
    let start = Instant::now();

    let elapsed_now = || start.elapsed().as_millis() as u64;

    if backend.is_stopped() {
        return Err(WatchError::Stopped {
            elapsed_ms: elapsed_now(),
        });
    }
    if guard.is_cancelled() {
        return Err(WatchError::Cancelled {
            elapsed_ms: elapsed_now(),
        });
    }
    if !backend.window_alive() {
        return Err(WatchError::WindowGone);
    }

    // Validate capabilities upfront so callers get immediate actionable errors.
    let mut stream_active = false;
    let mut seen_gen = 0u64;
    let mut base_ax_events = 0u64;

    match kind {
        WatchKind::AxChanged => {
            if !backend.has_ax_observer() {
                return Err(WatchError::Failed(
                    "app refused AXObserver; use pixels_changed or text_appear instead".into(),
                ));
            }
            base_ax_events = backend.ax_events();
        }
        WatchKind::PixelsIdle { .. } | WatchKind::PixelsChanged { .. } => {
            if !backend.has_screen_recording() {
                return Err(WatchError::Capture(
                    "Axle.app has no Screen Recording grant; run `axle doctor`".into(),
                ));
            }
            if window_id == 0 {
                return Err(WatchError::Capture(
                    "window has no CGWindowID for stream watch".into(),
                ));
            }
            backend.ensure_stream(window_id).map_err(WatchError::Capture)?;
            stream_active = true;
            // Establish the baseline frame generation in short slices so Esc / cancel_all()
            // aborts immediately even during cold-start stream startup.
            let cur = backend.current_generation(window_id);
            if cur > 0 {
                seen_gen = cur;
            } else {
                let wait_end =
                    Instant::now() + BASELINE_FRAME_WAIT.min(Duration::from_millis(timeout_cap_ms));
                while Instant::now() < wait_end {
                    if backend.is_stopped() {
                        return Err(WatchError::Stopped {
                            elapsed_ms: elapsed_now(),
                        });
                    }
                    if guard.is_cancelled() {
                        return Err(WatchError::Cancelled {
                            elapsed_ms: elapsed_now(),
                        });
                    }
                    if !backend.window_alive() {
                        return Err(WatchError::WindowGone);
                    }
                    let slice = wait_end
                        .saturating_duration_since(Instant::now())
                        .min(STREAM_POLL_SLICE);
                    if let Some(g) = backend.wait_for_first_frame_gen(window_id, slice) {
                        seen_gen = g;
                        break;
                    }
                }
            }
        }
        WatchKind::TextAppear { .. } | WatchKind::TextDisappear { .. } => {
            if !backend.has_screen_recording() {
                return Err(WatchError::Capture(
                    "Axle.app has no Screen Recording grant; run `axle doctor`".into(),
                ));
            }
            if window_id != 0 && backend.ensure_stream(window_id).is_ok() {
                stream_active = true;
                seen_gen = backend.current_generation(window_id);
            }
        }
    }

    let mut need_ocr = kind.uses_ocr();
    let mut last_direct_ocr = Instant::now();
    let method = watch_method_label(kind, stream_active);

    loop {
        if backend.is_stopped() {
            return Err(WatchError::Stopped {
                elapsed_ms: elapsed_now(),
            });
        }
        if guard.is_cancelled() {
            return Err(WatchError::Cancelled {
                elapsed_ms: elapsed_now(),
            });
        }
        if !backend.window_alive() {
            return Err(WatchError::WindowGone);
        }

        let (ox, oy, w_pt, h_pt) = backend.window_bounds();
        let mut window_bounds = Rect::new(0.0, 0.0, w_pt.max(1.0), h_pt.max(1.0));
        let mut dirty_rects: Vec<Rect> = Vec::new();
        let mut full_invalidated = false;

        if kind.uses_stream() && stream_active {
            if let Some(poll) = backend.poll_dirty(window_id, seen_gen) {
                if poll.frame_size_pt.0 > 0.0 && poll.frame_size_pt.1 > 0.0 {
                    window_bounds = Rect::new(0.0, 0.0, poll.frame_size_pt.0, poll.frame_size_pt.1);
                }
                if poll.generation != seen_gen {
                    seen_gen = poll.generation;
                    full_invalidated = poll.full_invalidated;
                    dirty_rects = poll.dirty_rects;
                    if kind.uses_ocr() && (full_invalidated || !dirty_rects.is_empty()) {
                        need_ocr = true;
                    }
                }
                if !poll.active {
                    // Window likely resized and SCStream requested reconfigure; reattach transparently.
                    match backend.ensure_stream(window_id) {
                        Ok(()) => {
                            if kind.uses_ocr() {
                                need_ocr = true;
                            }
                        }
                        Err(e) if !kind.uses_ocr() => {
                            return Err(WatchError::Capture(format!(
                                "stream stopped during pixel watch: {e}"
                            )));
                        }
                        Err(_) => {
                            stream_active = false;
                        }
                    }
                }
            } else {
                match backend.ensure_stream(window_id) {
                    Ok(()) => {}
                    Err(e) if !kind.uses_ocr() => {
                        return Err(WatchError::Capture(format!(
                            "stream lost during pixel watch: {e}"
                        )));
                    }
                    Err(_) => {
                        stream_active = false;
                    }
                }
            }
        } else if kind.uses_ocr()
            && !stream_active
            && last_direct_ocr.elapsed() >= DIRECT_OCR_FALLBACK_INTERVAL
        {
            need_ocr = true;
        }

        let mut ocr_lines_buf: Option<Vec<String>> = None;
        if kind.uses_ocr() && need_ocr {
            // Snapshot generation BEFORE Vision OCR runs so any dirty frame arriving mid-OCR
            // is strictly > `seen_gen` on the next iteration and never swallowed.
            let gen_before_ocr = if stream_active {
                backend.current_generation(window_id)
            } else {
                0
            };
            match backend.read_ocr_lines(window_id, (ox, oy), (window_bounds.w, window_bounds.h)) {
                Ok(lines) => {
                    ocr_lines_buf = Some(lines);
                    need_ocr = false;
                    last_direct_ocr = Instant::now();
                    if stream_active && gen_before_ocr > seen_gen {
                        seen_gen = gen_before_ocr;
                    }
                }
                Err(e) => {
                    if backend.is_stopped() {
                        return Err(WatchError::Stopped {
                            elapsed_ms: elapsed_now(),
                        });
                    }
                    if guard.is_cancelled() {
                        return Err(WatchError::Cancelled {
                            elapsed_ms: elapsed_now(),
                        });
                    }
                    return Err(WatchError::Capture(e));
                }
            }
        }

        let now_ms = elapsed_now();
        let ax_events_delta = if matches!(kind, WatchKind::AxChanged) {
            backend.ax_events().saturating_sub(base_ax_events)
        } else {
            0
        };

        let sample = WatchSample {
            now_ms,
            dirty_rects: &dirty_rects,
            window_bounds,
            full_invalidated,
            ocr_lines: ocr_lines_buf.as_deref(),
            ax_events_delta,
        };

        match state.evaluate(&sample) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                return Ok(WatchSuccess {
                    elapsed_ms,
                    reason,
                    method,
                });
            }
            WatchDecision::TimedOut { elapsed_ms, reason } => {
                return Err(WatchError::TimedOut { elapsed_ms, reason });
            }
            WatchDecision::Pending => {}
        }

        let rem_ms = state.remaining_ms(elapsed_now()).max(1);
        match kind {
            WatchKind::AxChanged => {
                let slice = Duration::from_millis(rem_ms).min(AX_PUMP_SLICE);
                backend.pump_ax(slice);
            }
            WatchKind::PixelsIdle { .. } => {
                let want = state.next_quiet_wake_ms(elapsed_now()).unwrap_or(25).max(1);
                let slice = Duration::from_millis(want.min(rem_ms)).min(STREAM_POLL_SLICE);
                sleep_until_cancel(slice, &guard.cancelled);
            }
            WatchKind::PixelsChanged { .. } => {
                let slice = Duration::from_millis(rem_ms).min(STREAM_POLL_SLICE);
                sleep_until_cancel(slice, &guard.cancelled);
            }
            WatchKind::TextAppear { .. } | WatchKind::TextDisappear { .. } => {
                let slice = Duration::from_millis(rem_ms).min(STREAM_POLL_SLICE);
                sleep_until_cancel(slice, &guard.cancelled);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_watch::DirtySource;
    use std::sync::atomic::AtomicUsize;

    /// Serialize registry-sensitive tests so concurrent `cargo test` threads don't observe each
    /// other's active watchers in the global registry.
    static REG_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct MockWatchBackend {
        screen_recording: bool,
        has_ax: bool,
        alive: AtomicBool,
        stopped: AtomicBool,
        ax_events: AtomicU64,
        ocr_calls: AtomicUsize,
        gen: AtomicU64,
        dirty: Mutex<Vec<Rect>>,
        full_inv: AtomicBool,
        lines: Mutex<Vec<String>>,
        /// Optional dirty frame injected *inside* the first `read_ocr_lines` call (to test
        /// that frames arriving mid-OCR are never swallowed by `seen_gen` advancement).
        inject_mid_first_ocr: Mutex<Option<(Vec<Rect>, Vec<String>)>>,
        size_pt: (f64, f64),
    }

    impl MockWatchBackend {
        fn new(initial_lines: Vec<&str>) -> Arc<Self> {
            Arc::new(MockWatchBackend {
                screen_recording: true,
                has_ax: true,
                alive: AtomicBool::new(true),
                stopped: AtomicBool::new(false),
                ax_events: AtomicU64::new(0),
                ocr_calls: AtomicUsize::new(0),
                gen: AtomicU64::new(1),
                dirty: Mutex::new(Vec::new()),
                full_inv: AtomicBool::new(false),
                lines: Mutex::new(initial_lines.into_iter().map(String::from).collect()),
                inject_mid_first_ocr: Mutex::new(None),
                size_pt: (1000.0, 800.0),
            })
        }

        fn push_dirty(&self, rects: Vec<Rect>, new_lines: Option<Vec<&str>>) {
            if let Some(ls) = new_lines {
                *self.lines.lock().unwrap() = ls.into_iter().map(String::from).collect();
            }
            *self.dirty.lock().unwrap() = rects;
            self.gen.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl WatchBackend for Arc<MockWatchBackend> {
        fn has_screen_recording(&self) -> bool {
            self.screen_recording
        }
        fn has_ax_observer(&self) -> bool {
            self.has_ax
        }
        fn ensure_stream(&self, _window_id: u32) -> Result<(), String> {
            Ok(())
        }
        fn current_generation(&self, _window_id: u32) -> u64 {
            self.gen.load(Ordering::SeqCst)
        }
        fn wait_for_first_frame_gen(&self, _window_id: u32, _timeout: Duration) -> Option<u64> {
            Some(self.gen.load(Ordering::SeqCst))
        }
        fn poll_dirty(&self, window_id: u32, since_gen: u64) -> Option<DirtyPoll> {
            let g = self.gen.load(Ordering::SeqCst);
            let dirty_rects = if g > since_gen {
                self.dirty.lock().unwrap().clone()
            } else {
                Vec::new()
            };
            Some(DirtyPoll {
                window_id,
                generation: g,
                dirty_rects,
                full_invalidated: g > since_gen && self.full_inv.load(Ordering::SeqCst),
                source: DirtySource::StreamMetadata,
                frame_size_pt: self.size_pt,
                px_per_pt: 2.0,
                active: true,
            })
        }
        fn read_ocr_lines(
            &self,
            _window_id: u32,
            _origin: (f64, f64),
            _size_pt: (f64, f64),
        ) -> Result<Vec<String>, String> {
            let call_idx = self.ocr_calls.fetch_add(1, Ordering::SeqCst);
            let snapshot = self.lines.lock().unwrap().clone();
            if call_idx == 0 {
                if let Some((rects, next_lines)) = self.inject_mid_first_ocr.lock().unwrap().take() {
                    // Simulate a new dirty frame arriving while Vision OCR is still scanning `snapshot`.
                    *self.lines.lock().unwrap() = next_lines;
                    *self.dirty.lock().unwrap() = rects;
                    self.gen.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(snapshot)
        }
        fn ax_events(&self) -> u64 {
            self.ax_events.load(Ordering::SeqCst)
        }
        fn pump_ax(&self, d: Duration) {
            std::thread::sleep(d);
        }
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }
        fn window_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
        fn window_bounds(&self) -> (f64, f64, f64, f64) {
            (0.0, 0.0, self.size_pt.0, self.size_pt.1)
        }
    }

    #[test]
    fn text_appear_only_reruns_ocr_when_dirty_rects_arrive() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mock = MockWatchBackend::new(vec!["Compiling..."]);
        let mock2 = Arc::clone(&mock);
        let feeder = std::thread::spawn(move || {
            // Stay clean for 90ms (should trigger 0 extra OCR calls after initial t=0 scan!).
            std::thread::sleep(Duration::from_millis(90));
            assert_eq!(
                mock2.ocr_calls.load(Ordering::SeqCst),
                1,
                "clean frames must not re-run OCR"
            );
            // Dirty rect arrives with target text!
            mock2.push_dirty(
                vec![Rect::new(20.0, 20.0, 140.0, 24.0)],
                Some(vec!["Build Succeeded"]),
            );
        });

        let ok = run_watch_with_backend(
            &mock,
            "Xcode",
            42,
            &WatchKind::TextAppear {
                text: "build succeeded".into(),
            },
            Some(2000),
        )
        .unwrap();
        feeder.join().unwrap();

        assert_eq!(ok.method, "watch_incremental_ocr");
        assert!(ok.reason.contains("appeared"), "{}", ok.reason);
        assert_eq!(
            mock.ocr_calls.load(Ordering::SeqCst),
            2,
            "only initial + 1 dirty OCR call expected"
        );
        assert_eq!(active_count(), 0, "guard must deregister watcher on exit");
    }

    #[test]
    fn text_disappear_wakes_when_status_banner_vanishes() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mock = MockWatchBackend::new(vec!["Exporting... 50%"]);
        let mock2 = Arc::clone(&mock);
        let feeder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            mock2.push_dirty(
                vec![Rect::new(10.0, 10.0, 200.0, 30.0)],
                Some(vec!["Export Ready"]),
            );
        });
        let ok = run_watch_with_backend(
            &mock,
            "FinalCut",
            43,
            &WatchKind::TextDisappear {
                text: "Exporting...".into(),
            },
            Some(2000),
        )
        .unwrap();
        feeder.join().unwrap();
        assert!(ok.reason.contains("disappeared"), "{}", ok.reason);
    }

    #[test]
    fn pixels_idle_and_pixels_changed_run_with_zero_ocr_calls() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // PixelsIdle: one dirty rect at 30ms, then quiet for 80ms -> wakes around 110ms.
        let mock_idle = MockWatchBackend::new(vec![]);
        let m2 = Arc::clone(&mock_idle);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            m2.push_dirty(vec![Rect::new(0.0, 0.0, 50.0, 50.0)], None);
        });
        let res = run_watch_with_backend(
            &mock_idle,
            "Blender",
            44,
            &WatchKind::PixelsIdle { quiet_ms: 80 },
            Some(2000),
        )
        .unwrap();
        t.join().unwrap();
        assert_eq!(res.method, "watch_stream_dirty");
        assert!(res.elapsed_ms >= 80, "elapsed_ms={}", res.elapsed_ms);
        assert_eq!(mock_idle.ocr_calls.load(Ordering::SeqCst), 0);

        // PixelsChanged: 10% threshold (80_000 pt^2 on 1000x800).
        let mock_chg = MockWatchBackend::new(vec![]);
        let m3 = Arc::clone(&mock_chg);
        let t2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(35));
            // Small 1% rect first -> shouldn't trigger 10%.
            m3.push_dirty(vec![Rect::new(0.0, 0.0, 100.0, 80.0)], None);
            std::thread::sleep(Duration::from_millis(35));
            // Large 15% rect -> triggers!
            m3.push_dirty(vec![Rect::new(100.0, 100.0, 400.0, 300.0)], None);
        });
        let res2 = run_watch_with_backend(
            &mock_chg,
            "Studio",
            45,
            &WatchKind::PixelsChanged { min_area_ratio: 0.10 },
            Some(2000),
        )
        .unwrap();
        t2.join().unwrap();
        assert!(res2.reason.contains("pixels changed"), "{}", res2.reason);
        assert_eq!(mock_chg.ocr_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ax_changed_wakes_immediately_on_first_notification() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mock = MockWatchBackend::new(vec![]);
        let m2 = Arc::clone(&mock);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(45));
            m2.ax_events.fetch_add(1, Ordering::SeqCst);
        });
        let res =
            run_watch_with_backend(&mock, "TextEdit", 46, &WatchKind::AxChanged, Some(2000)).unwrap();
        t.join().unwrap();
        assert_eq!(res.method, "watch_ax_observer");
        assert!(res.reason.contains("AX changed"), "{}", res.reason);
    }

    #[test]
    fn registry_exposes_active_watcher_and_cancel_all_wakes_immediately() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mock = MockWatchBackend::new(vec!["Still building"]);
        let mock_bg = Arc::clone(&mock);

        let runner = std::thread::spawn(move || {
            run_watch_with_backend(
                &mock_bg,
                "Xcode",
                99,
                &WatchKind::TextAppear {
                    text: "NeverAppears".into(),
                },
                Some(30_000),
            )
        });

        // Wait until watcher appears in live registry.
        let deadline = Instant::now() + Duration::from_secs(1);
        let list = loop {
            let l = active_watchers();
            if !l.is_empty() {
                break l;
            }
            assert!(Instant::now() < deadline, "watcher never registered");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(active_count(), 1);
        assert_eq!(list[0].app_name, "Xcode");
        assert_eq!(list[0].window_id, 99);
        assert!(
            list[0].format_menu_line().contains("Xcode"),
            "{}",
            list[0].format_menu_line()
        );

        // Cancel via Topbar hook -> must wake well under 500ms (nowhere near 30s timeout!).
        let t_cancel = Instant::now();
        assert_eq!(cancel_all(), 1);
        let err = runner.join().unwrap().unwrap_err();
        assert!(
            matches!(err, WatchError::Cancelled { .. }),
            "expected Cancelled, got {err:?}"
        );
        assert!(
            t_cancel.elapsed() < Duration::from_millis(400),
            "cancel_all wake took {:?}",
            t_cancel.elapsed()
        );
        assert_eq!(active_count(), 0, "registry must be empty after cancellation");
    }

    #[test]
    fn esc_stop_and_window_close_abort_watcher_cleanly() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Esc / stop::stopped() aborts quickly.
        let mock = MockWatchBackend::new(vec![]);
        let m2 = Arc::clone(&mock);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            m2.stopped.store(true, Ordering::SeqCst);
        });
        let err = run_watch_with_backend(
            &mock,
            "App",
            50,
            &WatchKind::PixelsIdle { quiet_ms: 10_000 },
            Some(30_000),
        )
        .unwrap_err();
        t.join().unwrap();
        assert!(matches!(err, WatchError::Stopped { .. }), "got {err:?}");

        // 2. Window closed aborts with WindowGone.
        let mock2 = MockWatchBackend::new(vec![]);
        let m3 = Arc::clone(&mock2);
        let t2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            m3.alive.store(false, Ordering::SeqCst);
        });
        let err2 = run_watch_with_backend(
            &mock2,
            "App",
            51,
            &WatchKind::PixelsIdle { quiet_ms: 10_000 },
            Some(30_000),
        )
        .unwrap_err();
        t2.join().unwrap();
        assert_eq!(err2, WatchError::WindowGone);
    }

    #[test]
    fn dirty_frame_arriving_mid_ocr_is_not_swallowed_and_errors_stay_log_safe() {
        let _lock = REG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mock = MockWatchBackend::new(vec!["Compiling..."]);
        *mock.inject_mid_first_ocr.lock().unwrap() = Some((
            vec![Rect::new(16.0, 16.0, 180.0, 22.0)],
            vec!["Build Succeeded".into()],
        ));

        // Frame 2 arrives mid-OCR during call #1 and the UI is then completely static:
        // watcher MUST detect generation > gen_before_ocr and run call #2 instead of stalling!
        let ok = run_watch_with_backend(
            &mock,
            "Xcode",
            52,
            &WatchKind::TextAppear {
                text: "Build Succeeded".into(),
            },
            Some(1500),
        )
        .unwrap();
        assert_eq!(ok.method, "watch_incremental_ocr");
        assert_eq!(mock.ocr_calls.load(Ordering::SeqCst), 2);

        // Verify WatchError::log_safe_summary never leaks secret watched text.
        let canary = "CANARY-SECRET-WATCH-7741";
        let err = WatchError::TimedOut {
            elapsed_ms: 1234,
            reason: format!("contains {canary}"),
        };
        let summary = err.log_safe_summary();
        assert_eq!(summary, "timed_out(1234ms)");
        assert!(!summary.contains(canary));
    }
}
