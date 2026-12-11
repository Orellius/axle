//! The kill switch & real-user HID idle tracker: while a batch runs, a small overlay says axle
//! is acting, and Esc (or `axle stop`) stops the batch at the next check. Long operations check
//! between their slices (drag samples, wheel steps, holds, typing, waits); the foreground guard
//! then releases what it holds and restores the user's front app.
//!
//! Both Esc and physical-user idle tracking come from a single keyboard+pointer event tap on its
//! own thread, kept enabled while the agent runs. It is an active tap (Accessibility suffices; a
//! listen-only tap would need Input Monitoring) that always returns `Keep` except when swallowing
//! a user Esc while the guard holds the target app in front. Every synthetic `CGEvent` Axle posts
//! is watermarked with [`AXLE_EVENT_USER_DATA`] (`kCGEventSourceUserData`, field 42), so Axle's
//! own events never trigger Esc and never poison `UserIdleGuard` on macOS 26+.
//!
//! A held-input marker (`held` in the support dir) records modifiers and the mouse button the
//! guard is holding, so an agent that dies mid-hold releases exactly those on its next start.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{
    CGEvent, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};

use axle_core::integrity::{ExpectedEventRegistry, InputEpochsSnapshot};
use axle_proto::Button;

use crate::logf;

/// Unique 64-bit tag stamped onto `kCGEventSourceUserData` (field 42) of every `CGEvent` Axle
/// posts (both HID and per-PID) so the event tap distinguishes Axle's own synthetic input from
/// physical user input.
pub const AXLE_EVENT_USER_DATA: i64 = 0x4158_4c45_0001; // "AXLE" v1

/// Delivery-skew grace window (seconds) when checking whether the OS HID idle counter reflects
/// a synthetic post rather than a subsequent physical user event.
pub const SYNTHETIC_IDLE_GRACE_SECS: f64 = 0.25;

/// Process-local monotonic clock offset so subtracting initial OS idle seconds never underflows.
const MONO_EPOCH_BASE_MS: u64 = 100_000_000;
static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();

static STOP: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// A script (`run`) is armed until this time (ms since the epoch); 0 = none.
static SCRIPT_UNTIL: AtomicU64 = AtomicU64::new(0);
/// Esc or `axle stop` came in while a script was armed.
static SCRIPT_STOP: AtomicBool = AtomicBool::new(false);
/// Bumped by each `script begin`, so an older lease watcher exits.
static SCRIPT_GEN: AtomicU64 = AtomicU64::new(0);
/// The foreground guard holds the target app in front (Esc is then ours to swallow).
static FRONT_HELD: AtomicBool = AtomicBool::new(false);
static TAP_PORT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static TAP_STATE: Mutex<TapState> = Mutex::new(TapState::NotStarted);
/// Monotonic ms of the last physical hardware HID event observed by the tap (0 = unseeded).
static LAST_REAL_USER_INPUT_MS: AtomicU64 = AtomicU64::new(0);
/// Monotonic ms of the last synthetic event posted by Axle (or another process observed by tap).
static LAST_SYNTHETIC_POST_MS: AtomicU64 = AtomicU64::new(0);
/// True once the continuous input-monitoring tap is installed and enabled.
static IDLE_TAP_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Monotonic input-isolation epochs (Phase 3): never reset to false; batches compare snapshots
/// via sticky [`axle_core::integrity::BatchFence`].
static EPOCH_EXTERNAL_INPUT: AtomicU64 = AtomicU64::new(0);
static EPOCH_PHYSICAL_MOTION: AtomicU64 = AtomicU64::new(0);
static EPOCH_MONITOR_FAULT: AtomicU64 = AtomicU64::new(0);
static EPOCH_FOCUS_CHANGE: AtomicU64 = AtomicU64::new(0);
static EPOCH_DISPLAY_CHANGE: AtomicU64 = AtomicU64::new(0);
/// Bounded provenance registry for Axle's own synthetic CGEvents.
static EXPECTED_EVENTS: OnceLock<Mutex<ExpectedEventRegistry>> = OnceLock::new();

fn expected_events() -> &'static Mutex<ExpectedEventRegistry> {
    EXPECTED_EVENTS.get_or_init(|| {
        Mutex::new(ExpectedEventRegistry::new(
            ExpectedEventRegistry::DEFAULT_MAX_ENTRIES,
            ExpectedEventRegistry::DEFAULT_TTL_MS,
        ))
    })
}

/// Snapshot all 5 monotonic input-isolation epochs.
pub fn input_epochs() -> InputEpochsSnapshot {
    InputEpochsSnapshot {
        external_input: EPOCH_EXTERNAL_INPUT.load(Ordering::SeqCst),
        physical_motion: EPOCH_PHYSICAL_MOTION.load(Ordering::SeqCst),
        monitor_fault: EPOCH_MONITOR_FAULT.load(Ordering::SeqCst),
        focus_change: EPOCH_FOCUS_CHANGE.load(Ordering::SeqCst),
        display_change: EPOCH_DISPLAY_CHANGE.load(Ordering::SeqCst),
    }
}

/// Record a fail-closed monitor fault (e.g. `TapDisabledByTimeout` / `TapDisabledByUserInput`).
pub fn bump_monitor_fault(reason: &str) {
    let n = EPOCH_MONITOR_FAULT.fetch_add(1, Ordering::SeqCst) + 1;
    logf!("monitor_fault #{n}: {reason}");
}

#[allow(dead_code)]
pub fn bump_focus_change() {
    EPOCH_FOCUS_CHANGE.fetch_add(1, Ordering::SeqCst);
}

#[allow(dead_code)]
pub fn bump_display_change() {
    EPOCH_DISPLAY_CHANGE.fetch_add(1, Ordering::SeqCst);
}

/// `kCGScrollWheelEventScrollPhase` (99) and `kCGScrollWheelEventMomentumPhase` (123).
const FIELD_SCROLL_PHASE: u32 = 99;
const FIELD_MOMENTUM_PHASE: u32 = 123;
/// One batch at a time: two foreground guards would fight over the front app and the cursor.
pub static ACT_LOCK: Mutex<()> = Mutex::new(());

/// Thread-safe Pause/Resume gate backed by a `Mutex<bool>` + `Condvar` + fast-path `AtomicBool`.
///
/// Protocol invariant: callers setting a stop flag (`STOP.store(true, SeqCst)`) MUST call
/// [`PauseController::wake_on_stop`] AFTER storing `true`, while [`PauseController::wait_while_paused`]
/// checks `is_stopped()` inside `self.mu` before calling `Condvar::wait`. This eliminates lost
/// wakeups and guarantees Esc / `axle stop` breaks pause instantaneously.
pub(crate) struct PauseController {
    flag: AtomicBool,
    mu: Mutex<bool>,
    cv: Condvar,
}

impl PauseController {
    pub const fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            mu: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn pause(&self) {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.flag.store(true, Ordering::Release);
    }

    /// Enter pause ONLY if `is_active()` is true (re-checked under `self.mu` after storing so a
    /// concurrent `Batch::drop()` setting `ACTIVE=false` before `resume()` can never leave
    /// `PAUSE=true` while idle). Returns whether the controller is now paused.
    pub fn pause_if(&self, is_active: impl Fn() -> bool) -> bool {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if !is_active() {
            *g = false;
            self.flag.store(false, Ordering::Release);
            self.cv.notify_all();
            return false;
        }
        *g = true;
        self.flag.store(true, Ordering::Release);
        if !is_active() {
            *g = false;
            self.flag.store(false, Ordering::Release);
            self.cv.notify_all();
            return false;
        }
        true
    }

    pub fn resume(&self) {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
        self.flag.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    /// Toggle pause state: clearing/resuming is always allowed; entering pause requires
    /// `is_active()` to hold under `self.mu` so an idle agent can never get stuck paused.
    pub fn toggle_if(&self, is_active: impl Fn() -> bool) -> bool {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if *g {
            *g = false;
            self.flag.store(false, Ordering::Release);
            self.cv.notify_all();
            return false;
        }
        if !is_active() {
            self.flag.store(false, Ordering::Release);
            return false;
        }
        *g = true;
        self.flag.store(true, Ordering::Release);
        if !is_active() {
            *g = false;
            self.flag.store(false, Ordering::Release);
            self.cv.notify_all();
            return false;
        }
        true
    }

    pub fn wake_on_stop(&self) {
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
        self.flag.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    /// Block while paused; returns `true` if execution should proceed (resumed / never paused),
    /// or `false` if `is_stopped()` became true (Esc or `axle stop`).
    pub fn wait_while_paused(&self, is_stopped: impl Fn() -> bool) -> bool {
        if is_stopped() {
            return false;
        }
        if !self.flag.load(Ordering::Acquire) {
            return !is_stopped();
        }
        let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        while *g && !is_stopped() {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        !is_stopped()
    }
}

static PAUSE: PauseController = PauseController::new();

fn mono_ms_now() -> u64 {
    let origin = MONO_EPOCH.get_or_init(Instant::now);
    MONO_EPOCH_BASE_MS.saturating_add(origin.elapsed().as_millis() as u64)
}

/// Classification of an event observed in the session event tap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapEventOrigin {
    /// Synthetic event created by Axle itself (tagged with [`AXLE_EVENT_USER_DATA`] or own PID).
    Axle,
    /// Physical hardware HID event (`kCGEventSourceUnixProcessID == 0`, untagged).
    HardwareUser,
    /// Synthetic event posted by another process (e.g. a test harness sending Esc).
    OtherProcessSynthetic,
}

/// Pure origin classification for an event-tap callback.
pub fn classify_tap_event(src_pid: i64, user_data: i64, own_pid: i64) -> TapEventOrigin {
    if user_data == AXLE_EVENT_USER_DATA || (own_pid > 0 && src_pid == own_pid) {
        TapEventOrigin::Axle
    } else if src_pid == 0 {
        TapEventOrigin::HardwareUser
    } else {
        TapEventOrigin::OtherProcessSynthetic
    }
}

/// Watermark a `CGEvent` with [`AXLE_EVENT_USER_DATA`] (`kCGEventSourceUserData`, field 42) and
/// record the synthetic post timestamp so `UserIdleGuard` never self-poisons on Axle's own events.
pub fn tag_axle_event(ev: &CGEvent) {
    let tag = AXLE_EVENT_USER_DATA;
    ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, tag);
    let now = mono_ms_now();
    if let Ok(mut reg) = expected_events().try_lock() {
        reg.register(ev.get_type() as u32, tag, now);
    }
    record_axle_event_post();
}

/// Record that Axle just posted synthetic input (or warped the cursor).
pub fn record_axle_event_post() {
    LAST_SYNTHETIC_POST_MS.store(mono_ms_now(), Ordering::Relaxed);
}

/// Pure computation of physical-user idle seconds combining the event-tap tracker and the OS
/// `CGEventSourceSecondsSinceLastEventType` counter.
///
/// On macOS 26.6.2, both `CGEventPost(HID)` and `SLEventPostToPid` reset the OS HID idle timer
/// to `0.0s`. When our tap is active:
/// - Axle's own posts (and other-process synthetic posts) never poison `tap_idle_secs`.
/// - Real physical user input immediately resets `tap_idle_secs` to `0.0s`.
/// - If the OS counter reports an event strictly newer than the last synthetic post (beyond
///   [`SYNTHETIC_IDLE_GRACE_SECS`], e.g. an exotic HID gesture outside the tap mask), we take
///   the smaller (more active) duration.
/// - If the tap is inactive (headless tests or missing permission), falls back to `os_hid_idle_secs`.
pub fn compute_effective_idle_secs(
    tap_active: bool,
    tap_idle_secs: Option<f64>,
    os_hid_idle_secs: Option<f64>,
    since_synthetic_post_secs: Option<f64>,
) -> f64 {
    let clean = |v: Option<f64>| v.filter(|x| x.is_finite() && *x >= 0.0);
    let os_idle = clean(os_hid_idle_secs);
    let since_syn = clean(since_synthetic_post_secs);

    if !tap_active {
        return os_idle.unwrap_or(0.0);
    }

    let mut idle = clean(tap_idle_secs).unwrap_or(0.0);
    if let Some(os) = os_idle {
        let poisoned_by_synthetic = since_syn.is_some_and(|syn| os + SYNTHETIC_IDLE_GRACE_SECS >= syn);
        if !poisoned_by_synthetic {
            idle = idle.min(os);
        }
    }
    idle
}

/// Current real-user HID idle duration (seconds), immune to Axle's own synthetic events.
pub fn real_user_idle_secs(os_hid_idle_secs: Option<f64>) -> f64 {
    let tap_active = IDLE_TAP_ACTIVE.load(Ordering::Acquire);
    let now = mono_ms_now();
    let last_user = LAST_REAL_USER_INPUT_MS.load(Ordering::Relaxed);
    let tap_idle = (last_user > 0).then(|| now.saturating_sub(last_user) as f64 / 1000.0);
    let last_syn = LAST_SYNTHETIC_POST_MS.load(Ordering::Relaxed);
    let since_syn = (last_syn > 0).then(|| now.saturating_sub(last_syn) as f64 / 1000.0);
    compute_effective_idle_secs(tap_active, tap_idle, os_hid_idle_secs, since_syn)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TapState {
    NotStarted,
    Ready,
    Unavailable,
}

const ESC_KEYCODE: i64 = 53;

/// What an input loop returns when a stop cut it short (act.rs turns it into STOPPED).
pub const STOPPED_MSG: &str = "stopped mid-step";

pub fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Pause execution between steps ("Take Over") until [`resume`] or a kill-switch stop arrives.
/// Refuses to enter pause if no batch is active (`ACTIVE == false`) so idle UI can never stick.
#[allow(dead_code)]
pub fn pause() -> bool {
    let now_paused = PAUSE.pause_if(|| ACTIVE.load(Ordering::SeqCst));
    if now_paused {
        logf!("pause requested");
    }
    crate::overlay::set_paused(now_paused);
    crate::menubar::set_paused(now_paused);
    now_paused
}

/// Resume a paused batch immediately (always allowed even if idle).
#[allow(dead_code)]
pub fn resume() {
    PAUSE.resume();
    logf!("resume requested");
    crate::overlay::set_paused(false);
    crate::menubar::set_paused(false);
}

/// Toggle pause state (called by the Menu Bar's Pause / Resume action). Refuses to enter pause
/// when idle (`ACTIVE == false`); clearing/resuming is always allowed. Returns the new paused state.
pub fn toggle_pause() -> bool {
    let now_paused = PAUSE.toggle_if(|| ACTIVE.load(Ordering::SeqCst));
    logf!(
        "{}",
        if now_paused {
            "pause requested (toggle)"
        } else {
            "resume requested (toggle)"
        }
    );
    crate::overlay::set_paused(now_paused);
    crate::menubar::set_paused(now_paused);
    now_paused
}

/// Whether the running batch is currently paused.
pub fn is_paused() -> bool {
    PAUSE.is_paused()
}

/// Block on the pause Condvar while paused. Wakes immediately on [`resume`] (returning `true`)
/// or on [`request`] / Esc (returning `false` so the kill switch ALWAYS breaks pause instantly).
pub fn wait_if_paused() -> bool {
    PAUSE.wait_while_paused(stopped)
}

/// `axle stop`: stop the running batch and the armed script. Returns whether either ran.
pub fn request(why: &str) -> bool {
    let active = ACTIVE.load(Ordering::SeqCst);
    if active {
        STOP.store(true, Ordering::SeqCst);
        logf!("stop requested ({why})");
    }
    let script = script_armed();
    if script {
        SCRIPT_STOP.store(true, Ordering::SeqCst);
        logf!("script stop requested ({why})");
    }
    let was_paused = PAUSE.is_paused();
    PAUSE.wake_on_stop();
    if was_paused {
        crate::overlay::set_paused(false);
        crate::menubar::set_paused(false);
    }
    active || script
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn script_armed() -> bool {
    now_ms() < SCRIPT_UNTIL.load(Ordering::SeqCst)
}

/// `script begin`: arm Esc and show the unified overlay until `end` or until the lease lapses.
pub fn script_begin(app_name: &str, lease_ms: u64) {
    SCRIPT_STOP.store(false, Ordering::SeqCst);
    SCRIPT_UNTIL.store(now_ms() + lease_ms.clamp(500, 180_000), Ordering::SeqCst);
    ensure_tap();
    tap_enable(true);
    let name = axle_core::serialize::clip(app_name, 40);
    crate::menubar::set_script_armed(true);
    crate::overlay::begin_batch(&name, crate::prefs::use_mode(), esc_available(), true);
    logf!("script armed for {name}");
    // Disarm by itself when the lease lapses (the client died without `end`).
    let generation = SCRIPT_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(250));
        let until = SCRIPT_UNTIL.load(Ordering::SeqCst);
        if until == 0 || SCRIPT_GEN.load(Ordering::SeqCst) != generation {
            return;
        }
        if now_ms() >= until {
            SCRIPT_UNTIL.store(0, Ordering::SeqCst);
            crate::menubar::set_script_armed(false);
            logf!("script lease lapsed: disarmed");
            disarm_if_idle();
            return;
        }
    });
}

/// `script poll`: renew the lease; whether a stop came in.
pub fn script_poll(lease_ms: u64) -> bool {
    if SCRIPT_UNTIL.load(Ordering::SeqCst) != 0 {
        SCRIPT_UNTIL.store(now_ms() + lease_ms.clamp(500, 180_000), Ordering::SeqCst);
        tap_enable(true);
    }
    SCRIPT_STOP.load(Ordering::SeqCst)
}

/// `script end`: disarm. Whether a stop came in.
pub fn script_end() -> bool {
    SCRIPT_UNTIL.store(0, Ordering::SeqCst);
    crate::menubar::set_script_armed(false);
    disarm_if_idle();
    logf!("script ended");
    SCRIPT_STOP.load(Ordering::SeqCst)
}

fn disarm_if_idle() {
    if !ACTIVE.load(Ordering::SeqCst) {
        // Keep the event tap enabled so continuous physical-user idle tracking never goes stale
        // between batches or scripts.
        crate::overlay::end_batch(true);
    }
}

/// Sleep in short slices; false if a stop came in meanwhile.
pub fn sleep(d: Duration) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stopped() {
            return false;
        }
        std::thread::sleep((end - Instant::now()).min(Duration::from_millis(15)));
    }
    !stopped()
}

pub fn set_front_held(v: bool) {
    FRONT_HELD.store(v, Ordering::SeqCst);
}

/// All Axle click-through overlay window IDs (Activity Pill + Virtual Cursor), so hit tests look
/// straight through them while NEVER skipping Axle's Grant Prompt.
pub fn overlay_window_ids() -> [u32; 4] {
    crate::overlay::overlay_window_ids()
}

/// Whether Esc works (the event tap exists).
pub fn esc_available() -> bool {
    *TAP_STATE.lock().unwrap() == TapState::Ready
}

/// Held for the length of a batch: clears STOP, shows the unified overlay + menu bar badge,
/// enables the Esc tap.
pub struct Batch;

impl Batch {
    pub fn begin(app_name: &str) -> Batch {
        STOP.store(false, Ordering::SeqCst);
        PAUSE.resume();
        ACTIVE.store(true, Ordering::SeqCst);
        ensure_tap();
        tap_enable(true);
        let esc = esc_available();
        let name = axle_core::serialize::clip(app_name, 40);
        crate::menubar::set_paused(false);
        crate::menubar::set_acting(Some(&name));
        crate::overlay::begin_batch(&name, crate::prefs::use_mode(), esc, false);
        Batch
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::SeqCst);
        FRONT_HELD.store(false, Ordering::SeqCst);
        PAUSE.resume();
        crate::menubar::set_paused(false);
        crate::menubar::set_acting(None);
        // Leave the event tap enabled for continuous physical-user idle tracking (and for armed
        // scripts between batches).
        if !script_armed() {
            crate::overlay::end_batch(stopped());
        }
    }
}

// ---------- the Esc + real-user HID idle tap ----------

extern "C" {
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
}

fn tap_enable(on: bool) {
    let p = TAP_PORT.load(Ordering::SeqCst);
    if !p.is_null() {
        unsafe { CGEventTapEnable(p, on) };
    }
}

/// Compute the initial `LAST_REAL_USER_INPUT_MS` seed at tap startup.
///
/// If a previous agent crashed mid-hold (`had_held_marker == true`), the OS HID idle counter was
/// just reset by that dead agent's synthetic hold/release rather than a physical user; seed as
/// idle so crash recovery never self-poisons the next batch (the live tap still catches any real
/// user input immediately).
pub(crate) fn seed_last_user_ms(
    seed_now: u64,
    os_hid_idle_secs: Option<f64>,
    had_held_marker: bool,
) -> u64 {
    let init_idle_ms = if had_held_marker {
        60_000u64.min(seed_now.saturating_sub(1))
    } else {
        os_hid_idle_secs
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map(|s| (s * 1000.0).min(seed_now.saturating_sub(1) as f64) as u64)
            .unwrap_or(0)
    };
    seed_now.saturating_sub(init_idle_ms).max(1)
}

/// Create the tap once, on its own thread with its own run loop, and keep it enabled while the
/// agent runs so both Esc abort and physical-user idle tracking are always live. Called at agent
/// start and again per batch (a no-op once started).
pub fn ensure_tap() {
    {
        let st = TAP_STATE.lock().unwrap();
        if *st != TapState::NotStarted {
            return;
        }
    }
    // Seed the real-user idle timestamp from the OS HID counter before enabling the tap so
    // an already-idle Mac does not appear active on the very first batch after launch.
    let seed_now = mono_ms_now();
    let had_held_marker = marker().exists();
    let seed = seed_last_user_ms(seed_now, crate::bg_input::raw_os_hid_idle_secs(), had_held_marker);
    let _ = LAST_REAL_USER_INPUT_MS.compare_exchange(0, seed, Ordering::AcqRel, Ordering::Relaxed);
    if had_held_marker {
        record_axle_event_post();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let me = std::process::id() as i64;
        let events = vec![
            CGEventType::KeyDown,
            CGEventType::FlagsChanged,
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDragged,
            CGEventType::RightMouseDragged,
            CGEventType::OtherMouseDragged,
            CGEventType::ScrollWheel,
        ];
        let make_cb = move || {
            move |_proxy: core_graphics::event::CGEventTapProxy,
                  ty: CGEventType,
                  ev: &CGEvent|
                  -> CallbackResult {
                match ty {
                    CGEventType::TapDisabledByTimeout => {
                        bump_monitor_fault("CGEventTap disabled by timeout");
                        tap_enable(true);
                        CallbackResult::Keep
                    }
                    CGEventType::TapDisabledByUserInput => {
                        bump_monitor_fault("CGEventTap disabled by user input");
                        tap_enable(true);
                        CallbackResult::Keep
                    }
                    _ => {
                        let now = mono_ms_now();
                        let src_pid =
                            ev.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID);
                        let user_data = ev.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
                        let matched_expected = expected_events()
                            .try_lock()
                            .ok()
                            .is_some_and(|mut reg| reg.consume_matching(ty as u32, user_data, now));
                        let origin = if matched_expected {
                            TapEventOrigin::Axle
                        } else {
                            classify_tap_event(src_pid, user_data, me)
                        };
                        match origin {
                            TapEventOrigin::HardwareUser => {
                                LAST_REAL_USER_INPUT_MS.store(now, Ordering::Relaxed);
                                match ty {
                                    CGEventType::MouseMoved
                                    | CGEventType::LeftMouseDragged
                                    | CGEventType::RightMouseDragged
                                    | CGEventType::OtherMouseDragged => {
                                        let dx =
                                            ev.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X);
                                        let dy =
                                            ev.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y);
                                        // Phase 3: zero 8pt threshold — any non-zero physical motion increments epoch.
                                        if dx != 0 || dy != 0 {
                                            EPOCH_PHYSICAL_MOTION.fetch_add(1, Ordering::SeqCst);
                                        }
                                    }
                                    CGEventType::ScrollWheel => {
                                        let scroll_phase =
                                            ev.get_integer_value_field(FIELD_SCROLL_PHASE);
                                        let momentum_phase =
                                            ev.get_integer_value_field(FIELD_MOMENTUM_PHASE);
                                        let d1 = ev.get_integer_value_field(
                                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                                        );
                                        let d2 = ev.get_integer_value_field(
                                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                                        );
                                        if scroll_phase != 0 || momentum_phase != 0 || d1 != 0 || d2 != 0
                                        {
                                            EPOCH_EXTERNAL_INPUT.fetch_add(1, Ordering::SeqCst);
                                        }
                                    }
                                    _ => {
                                        EPOCH_EXTERNAL_INPUT.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            }
                            TapEventOrigin::Axle | TapEventOrigin::OtherProcessSynthetic => {
                                LAST_SYNTHETIC_POST_MS.store(now, Ordering::Relaxed);
                            }
                        }
                        if matches!(ty, CGEventType::KeyDown) && origin != TapEventOrigin::Axle {
                            let active = ACTIVE.load(Ordering::SeqCst);
                            let script = script_armed();
                            if (active || script)
                                && ev.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
                                    == ESC_KEYCODE
                            {
                                if active {
                                    STOP.store(true, Ordering::SeqCst);
                                }
                                if script {
                                    SCRIPT_STOP.store(true, Ordering::SeqCst);
                                }
                                // Always break any paused batch immediately on Esc.
                                PAUSE.wake_on_stop();
                                logf!("stop: Esc pressed{}", if script { " (script)" } else { "" });
                                // Swallowed only while a batch holds the target app in front.
                                if active && FRONT_HELD.load(Ordering::SeqCst) {
                                    return CallbackResult::Drop;
                                }
                            }
                        }
                        CallbackResult::Keep
                    }
                }
            }
        };
        // Phase 3: prefer nonblocking ListenOnly tap at kCGHIDEventTap + HeadInsertEventTap.
        // Fall back to Session + Default tap if Input Monitoring grant is not held yet.
        let tap = CGEventTap::new(
            CGEventTapLocation::HID,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            events.clone(),
            make_cb(),
        )
        .or_else(|_| {
            CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                events,
                make_cb(),
            )
        });
        match tap {
            Ok(tap) => {
                let port = tap.mach_port().as_concrete_TypeRef() as *mut c_void;
                TAP_PORT.store(port, Ordering::SeqCst);
                let src = tap
                    .mach_port()
                    .create_runloop_source(0)
                    .expect("run loop source for the Esc tap");
                CFRunLoop::get_current().add_source(&src, unsafe { kCFRunLoopCommonModes });
                unsafe { CGEventTapEnable(port, true) };
                IDLE_TAP_ACTIVE.store(true, Ordering::Release);
                let _ = tx.send(true);
                CFRunLoop::run_current();
                drop(tap);
            }
            Err(()) => {
                let _ = tx.send(false);
            }
        }
    });
    let ok = rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false);
    *TAP_STATE.lock().unwrap() = if ok {
        TapState::Ready
    } else {
        TapState::Unavailable
    };
    if ok {
        logf!("Esc kill switch and real-user idle tracker ready (session event tap)");
    } else {
        logf!("Esc kill switch unavailable: the session event tap could not be created (it may need Input Monitoring); `axle stop` still works");
    }
}

// ---------- held-input marker ----------

fn marker() -> std::path::PathBuf {
    axle_proto::paths::support_dir().join("held")
}

/// Record what the guard holds now (modifier flags, a button and where it went down). Nothing
/// held clears it.
pub fn mark_held(flags: u64, button: Option<(Button, f64, f64)>) {
    let p = marker();
    match button {
        None if flags == 0 => {
            let _ = std::fs::remove_file(&p);
        }
        None => {
            let _ = std::fs::write(&p, format!("flags={flags:#x}\n"));
        }
        Some((b, x, y)) => {
            let name = match b {
                Button::Left => "left",
                Button::Right => "right",
                Button::Middle => "middle",
            };
            let _ = std::fs::write(&p, format!("flags={flags:#x} button={name} at={x:.0},{y:.0}\n"));
        }
    }
}

/// Parse the marker: `flags=0x100000 button=left at=300,1068`.
fn parse_marker(s: &str) -> (u64, Option<(Button, f64, f64)>) {
    let mut flags = 0u64;
    let mut button = None;
    let mut at = None;
    for part in s.split_whitespace() {
        if let Some(v) = part.strip_prefix("flags=") {
            flags = u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0);
        } else if let Some(v) = part.strip_prefix("button=") {
            button = match v {
                "left" => Some(Button::Left),
                "right" => Some(Button::Right),
                "middle" => Some(Button::Middle),
                _ => None,
            };
        } else if let Some(v) = part.strip_prefix("at=") {
            at = v
                .split_once(',')
                .and_then(|(x, y)| Some((x.parse::<f64>().ok()?, y.parse::<f64>().ok()?)));
        }
    }
    let held = match (button, at) {
        (Some(b), Some((x, y))) => Some((b, x, y)),
        _ => None,
    };
    (flags, held)
}

/// At agent start: release exactly what a previous agent recorded holding (it died mid-hold).
pub fn release_recorded() {
    let p = marker();
    let Ok(s) = std::fs::read_to_string(&p) else {
        return;
    };
    let (flags, button) = parse_marker(&s);
    crate::input::release_held(flags, button);
    let _ = std::fs::remove_file(&p);
    logf!("released input a previous agent was holding: {}", s.trim());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_round_trips() {
        assert_eq!(
            parse_marker("flags=0x100000 button=left at=300,1068\n"),
            (0x100000, Some((Button::Left, 300.0, 1068.0)))
        );
        assert_eq!(
            parse_marker("flags=0x20000 button=right at=5,6"),
            (0x20000, Some((Button::Right, 5.0, 6.0)))
        );
        assert_eq!(parse_marker("flags=0x80000\n"), (0x80000, None));
        assert_eq!(parse_marker("garbage"), (0, None));
    }

    #[test]
    fn classify_tap_event_distinguishes_axle_hardware_and_other_synthetic() {
        // Explicit AXLE_EVENT_USER_DATA tag wins even if src_pid is 0 or foreign.
        assert_eq!(
            classify_tap_event(0, AXLE_EVENT_USER_DATA, 1234),
            TapEventOrigin::Axle
        );
        assert_eq!(
            classify_tap_event(9999, AXLE_EVENT_USER_DATA, 1234),
            TapEventOrigin::Axle
        );
        // Own PID is Axle even if user_data was stripped or 0.
        assert_eq!(classify_tap_event(1234, 0, 1234), TapEventOrigin::Axle);
        // Hardware HID events have src_pid == 0 and no Axle watermark.
        assert_eq!(classify_tap_event(0, 0, 1234), TapEventOrigin::HardwareUser);
        // Synthetic events from another process (e.g. gate-helper esc) are neither Axle nor hardware.
        assert_eq!(
            classify_tap_event(5555, 0, 1234),
            TapEventOrigin::OtherProcessSynthetic
        );
    }

    #[test]
    fn effective_idle_ignores_axle_self_poisoning_but_catches_real_user() {
        // User has been idle for 30s; Axle posted 0.05s ago which reset the OS counter to 0.05s.
        let idle = compute_effective_idle_secs(true, Some(30.0), Some(0.05), Some(0.05));
        assert!(
            (idle - 30.0).abs() < 1e-6,
            "Axle's own post must not poison idle: got {idle}"
        );

        // Delivery jitter: OS counter shows 0.0s, synthetic post was recorded 0.1s ago (within grace).
        let jitter = compute_effective_idle_secs(true, Some(15.0), Some(0.0), Some(0.10));
        assert!(
            (jitter - 15.0).abs() < 1e-6,
            "grace window should absorb post jitter: got {jitter}"
        );

        // Real physical user typed 0.02s ago: tap immediately drops tap_idle to 0.02s even right after a synthetic post.
        let real_user = compute_effective_idle_secs(true, Some(0.02), Some(0.02), Some(0.05));
        assert!(
            (real_user - 0.02).abs() < 1e-6,
            "real user input must trigger immediately: got {real_user}"
        );

        // Exotic physical HID event outside tap mask occurred 0.1s ago while last synthetic post was 5s ago.
        let exotic = compute_effective_idle_secs(true, Some(40.0), Some(0.1), Some(5.0));
        assert!(
            (exotic - 0.1).abs() < 1e-6,
            "fresh non-synthetic OS event must still lower idle: got {exotic}"
        );

        // When no synthetic post happened at all, take min(tap_idle, os_idle).
        let no_syn = compute_effective_idle_secs(true, Some(40.0), Some(1.2), None);
        assert!((no_syn - 1.2).abs() < 1e-6);

        // When tap is inactive (headless / no tap), fall back to OS idle safely.
        assert!(
            (compute_effective_idle_secs(false, Some(50.0), Some(0.4), Some(0.4)) - 0.4).abs() < 1e-6
        );
        assert_eq!(
            compute_effective_idle_secs(false, None, Some(f64::NAN), None),
            0.0
        );
        assert_eq!(compute_effective_idle_secs(true, Some(-1.0), None, None), 0.0);
    }

    #[test]
    fn axle_event_tag_constant_matches_spec() {
        assert_eq!(EventField::EVENT_SOURCE_UNIX_PROCESS_ID, 41);
        assert_eq!(EventField::EVENT_SOURCE_USER_DATA, 42);
        assert_ne!(AXLE_EVENT_USER_DATA, 0);
    }

    #[test]
    fn seed_last_user_ms_handles_idle_active_and_crash_recovery() {
        let now = MONO_EPOCH_BASE_MS + 5_000;
        // Normal startup with user idle 12s -> seeded 12s in the past.
        assert_eq!(now - seed_last_user_ms(now, Some(12.0), false), 12_000);
        // Normal startup with user active 0.2s ago -> seeded 0.2s in the past.
        assert_eq!(now - seed_last_user_ms(now, Some(0.2), false), 200);
        // Crash recovery after SIGKILL mid-hold (held marker present) -> ignores dead agent's 0.05s OS reset.
        assert_eq!(now - seed_last_user_ms(now, Some(0.05), true), 60_000);
        // Missing/invalid OS idle reading -> conservatively active (0ms ago), never returns 0.
        assert_eq!(seed_last_user_ms(now, None, false), now);
        assert_eq!(seed_last_user_ms(now, Some(f64::NAN), false), now);
    }

    #[test]
    fn pause_controller_blocks_until_resume_and_wakes_immediately_on_stop() {
        use std::sync::{mpsc, Arc};

        // 1. Unpaused fast path returns true immediately.
        let gate = Arc::new(PauseController::new());
        let stopped_flag = Arc::new(AtomicBool::new(false));
        assert!(!gate.is_paused());
        assert!(gate.wait_while_paused(|| stopped_flag.load(Ordering::SeqCst)));

        // 2. Toggle pause -> blocks worker thread -> resume wakes it returning true.
        let active_flag = Arc::new(AtomicBool::new(true));
        assert!(gate.toggle_if(|| active_flag.load(Ordering::SeqCst)));
        assert!(gate.is_paused());
        let g1 = Arc::clone(&gate);
        let s1 = Arc::clone(&stopped_flag);
        let (tx, rx) = mpsc::channel();
        let h = std::thread::spawn(move || {
            let res = g1.wait_while_paused(|| s1.load(Ordering::SeqCst));
            let _ = tx.send(res);
        });
        // Confirm worker is actually blocked while paused.
        assert!(
            rx.recv_timeout(Duration::from_millis(40)).is_err(),
            "worker must remain blocked while paused"
        );
        assert!(!gate.toggle_if(|| active_flag.load(Ordering::SeqCst)));
        assert!(!gate.is_paused());
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
        h.join().unwrap();

        // 3. Kill switch (Esc / stop::request) MUST wake a paused worker immediately returning false!
        assert!(gate.pause_if(|| active_flag.load(Ordering::SeqCst)));
        assert!(gate.is_paused());
        let g2 = Arc::clone(&gate);
        let s2 = Arc::clone(&stopped_flag);
        let (tx2, rx2) = mpsc::channel();
        let h2 = std::thread::spawn(move || {
            let res = g2.wait_while_paused(|| s2.load(Ordering::SeqCst));
            let _ = tx2.send(res);
        });
        assert!(
            rx2.recv_timeout(Duration::from_millis(40)).is_err(),
            "worker must block while paused"
        );
        let t0 = Instant::now();
        stopped_flag.store(true, Ordering::SeqCst);
        gate.wake_on_stop();
        assert!(!rx2.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "Esc/stop wakeup must be immediate"
        );
        assert!(!gate.is_paused(), "stop must clear paused state");
        h2.join().unwrap();

        // 4. Already stopped before entering wait_while_paused -> returns false immediately even if paused.
        gate.pause();
        assert!(!gate.wait_while_paused(|| stopped_flag.load(Ordering::SeqCst)));
    }

    #[test]
    fn pause_refuses_idle_state_and_never_sticks_across_concurrent_batch_drop() {
        use std::sync::Arc;

        let gate = Arc::new(PauseController::new());
        let active = Arc::new(AtomicBool::new(false));

        // Entering pause while idle MUST be refused (no stuck PAUSED state).
        assert!(!gate.pause_if(|| active.load(Ordering::SeqCst)));
        assert!(!gate.is_paused());
        assert!(!gate.toggle_if(|| active.load(Ordering::SeqCst)));
        assert!(!gate.is_paused());

        // Clearing an existing pause while idle MUST always succeed.
        gate.pause();
        assert!(gate.is_paused());
        assert!(!gate.toggle_if(|| active.load(Ordering::SeqCst)));
        assert!(!gate.is_paused());

        // Stress race: rapid Batch::begin/drop vs concurrent Pause clicks never leaves PAUSE=true when idle.
        for _ in 0..200 {
            active.store(true, Ordering::SeqCst);
            let g_drop = Arc::clone(&gate);
            let a_drop = Arc::clone(&active);
            let g_click = Arc::clone(&gate);
            let a_click = Arc::clone(&active);
            let t_drop = std::thread::spawn(move || {
                a_drop.store(false, Ordering::SeqCst);
                g_drop.resume();
            });
            let t_click = std::thread::spawn(move || {
                let _ = g_click.toggle_if(|| a_click.load(Ordering::SeqCst));
            });
            t_drop.join().unwrap();
            t_click.join().unwrap();
            assert!(!active.load(Ordering::SeqCst));
            assert!(
                !gate.is_paused(),
                "concurrent Batch::drop + Pause click must NEVER leave PAUSE=true while idle"
            );
        }
    }
}
