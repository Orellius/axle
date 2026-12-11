//! "Watch Me" passive interactive workflow recorder (`CGEventTapOptions::ListenOnly`).
//!
//! Captures physical user clicks, shortcuts, scroll gestures, and anonymous typing lengths
//! ONLY while recording is explicitly active (started/stopped by the human user from Axle's
//! Menu Bar). Compiles recorded sessions via `axle_core::workflow` into client-agnostic
//! `replay.js`, `SKILL.md`, and `recording.json` inside
//! `~/Library/Application Support/axle/recordings/<slug>/` (or `$AXLE_RECORDINGS`).
//!
//! Privacy & M4 safety invariants:
//! - Dedicated **listen-only** `CGEventTap` (`kCGEventTapOptionListenOnly`) — never swallows
//!   or delays user input and never conflicts with `stop.rs`'s Esc kill-switch tap.
//! - Filters strictly to physical hardware user events (`src_pid == 0 && user_data !=
//!   AXLE_EVENT_USER_DATA`), ignoring Axle's own synthetic events and other synthetic injectors.
//! - **NEVER** reads typed Unicode characters from `CGEvent` and **NEVER** reads `AXValue`:
//!   unmodified printable keystrokes drop their keycode immediately inside the tap callback and
//!   flow as anonymous `TapSample::PrintableKey` -> `RawRecordedEvent::TextBurst { char_len: 1 }`
//!   -> `{{input_1}}`, `{{input_2}}`, ... placeholders.
//! - **NEVER** records inside `HARD_DENY` apps (1Password, Passwords, Keychain Access, System
//!   Settings, Axle itself, etc.) or when the target/focused element is `AXSecureTextField`.
//! - Clean RAII teardown on `stop_and_save()`, `cancel()`, `shutdown()`, and `Drop`: disables
//!   the tap, stops the tap `CFRunLoop`, closes the sample channel, and joins all threads.

#![allow(dead_code)] // Public Topbar integration API — wired in final Wave 3 integration.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axle_core::input::system_chord;
use axle_core::workflow::{self, CompiledWorkflow, RawRecordedEvent};
use core_foundation::base::{CFRelease, CFRetain, CFTypeRef, TCFType};
use core_foundation::runloop::{kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoop};
use core_graphics::event::{
    CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType, CallbackResult,
    EventField,
};
use serde::{Deserialize, Serialize};

use crate::apps;
use crate::ax::{self, AXUIElementRef, Ax};
use crate::input::{self, FLAG_CMD, FLAG_CTRL, FLAG_OPT, FLAG_SHIFT};
use crate::logf;
use crate::stop::{self, TapEventOrigin};

/// Bounded channel capacity between the real-time event-tap callback and the AX resolver thread.
const SAMPLE_QUEUE_CAP: usize = 512;
/// Hard ceiling on buffered raw events in a single recording session (prevents unbounded growth).
const MAX_RAW_EVENTS: usize = 10_000;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyElementAtPosition(
        app: AXUIElementRef,
        x: f32,
        y: f32,
        e: *mut AXUIElementRef,
    ) -> ax::AXError;
    fn AXUIElementGetPid(e: AXUIElementRef, pid: *mut i32) -> ax::AXError;
    fn AXUIElementSetMessagingTimeout(e: AXUIElementRef, secs: f32) -> ax::AXError;
}

extern "C" {
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CFRunLoopStop(rl: *mut c_void);
}

// ---------- public return types ----------

/// Result of saving a Watch Me recording to disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWorkflow {
    pub name: String,
    pub dir: PathBuf,
    pub app: String,
    pub description: String,
    pub step_count: usize,
    pub param_count: usize,
    pub redacted_count: usize,
    pub replay_js_path: PathBuf,
    pub skill_md_path: PathBuf,
    pub recording_json_path: PathBuf,
}

/// Summary of an existing saved recording on disk (for Topbar menu listing).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWorkflowMeta {
    pub name: String,
    pub dir: PathBuf,
    pub app: String,
    pub description: String,
    pub step_count: usize,
    pub param_count: usize,
    pub has_replay_js: bool,
    pub has_skill_md: bool,
    pub source: String,
}

// ---------- pure event classification helpers ----------

/// True ONLY for physical hardware user events (`src_pid == 0 && user_data != AXLE_EVENT_USER_DATA`).
/// Rejects Axle's own synthetic events and events injected by other processes.
pub fn is_physical_user_event(src_pid: i64, user_data: i64, own_pid: i64) -> bool {
    stop::classify_tap_event(src_pid, user_data, own_pid) == TapEventOrigin::HardwareUser
}

/// Lightweight sample sent from the `ListenOnly` tap callback to the resolver worker.
///
/// Notice `PrintableKey` carries **ZERO** keycode or character data — typed characters are
/// discarded immediately at the tap boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum TapSample {
    Click {
        x: f64,
        y: f64,
        button: &'static str,
        count: u32,
        flags: u64,
    },
    /// Anonymous printable keystroke (zero raw character or keycode retained).
    PrintableKey,
    /// Command shortcut or non-text navigation/action key (`cmd+s`, `return`, `tab`, ...).
    KeyChord {
        chord: String,
    },
    Scroll {
        x: f64,
        y: f64,
        dy: i32,
    },
}

/// Pure key-event classifier used inside the listen-only tap callback.
///
/// - Command/Control/Option chords -> `Some(TapSample::KeyChord)` unless blocked by
///   `axle_core::input::system_chord` (e.g. `cmd+tab`, `cmd+space`, screenshots).
/// - Unmodified navigation/action keys (`Return`, `Tab`, `Escape`, arrows, `F1..F15`, etc.) ->
///   `Some(TapSample::KeyChord)`.
/// - All other keys (letters, digits, punctuation, space) -> `Some(TapSample::PrintableKey)`,
///   discarding the keycode so zero raw characters ever enter the queue.
pub fn classify_key_sample(keycode: u16, flags: u64) -> Option<TapSample> {
    let has_cmdish = flags & (FLAG_CMD | FLAG_CTRL | FLAG_OPT) != 0;
    if has_cmdish {
        if system_chord(input::mods_of(flags), keycode).is_some() {
            return None;
        }
        let chord = input::format_chord(flags, keycode)?;
        return Some(TapSample::KeyChord { chord });
    }
    if input::is_navigation_or_action_keycode(keycode) {
        if system_chord(input::mods_of(flags), keycode).is_some() {
            return None;
        }
        // Only preserve shift on nav keys (e.g. shift+tab, shift+left); strip spurious flags.
        let nav_flags = flags & FLAG_SHIFT;
        let chord = input::format_chord(nav_flags, keycode)?;
        return Some(TapSample::KeyChord { chord });
    }
    // Printable text key: drop the keycode immediately!
    Some(TapSample::PrintableKey)
}

fn flags_to_modifiers(flags: u64) -> Vec<String> {
    let mut out = Vec::new();
    if flags & FLAG_CMD != 0 {
        out.push("cmd".into());
    }
    if flags & FLAG_SHIFT != 0 {
        out.push("shift".into());
    }
    if flags & FLAG_OPT != 0 {
        out.push("opt".into());
    }
    if flags & FLAG_CTRL != 0 {
        out.push("ctrl".into());
    }
    out
}

fn is_secure_ax_role(role: Option<&str>, subrole: Option<&str>) -> bool {
    workflow::is_secure_field(role, false) || workflow::is_secure_field(subrole, false)
}

fn element_or_parent_is_secure(el: AXUIElementRef, role: Option<&str>, subrole: Option<&str>) -> bool {
    if is_secure_ax_role(role, subrole) {
        return true;
    }
    if let Some(parent) = ax::attr_elem(el, "AXParent") {
        let p_role = ax::attr_str(parent.0, "AXRole");
        let p_sub = ax::attr_str(parent.0, "AXSubrole");
        if is_secure_ax_role(p_role.as_deref(), p_sub.as_deref()) {
            return true;
        }
    }
    false
}

// ---------- semantic target resolver (trait-abstracted for headless tests) ----------

/// Resolves raw [`TapSample`]s into privacy-filtered [`RawRecordedEvent`]s.
pub trait SampleResolver: Send {
    fn resolve(&self, sample: TapSample) -> Option<RawRecordedEvent>;
}

#[derive(Default)]
struct FocusedFieldMeta {
    role: Option<String>,
    label: Option<String>,
    identifier: Option<String>,
}

/// Production macOS resolver backed by `AXUIElementCopyElementAtPosition`, `AXFocusedUIElement`,
/// and `NSRunningApplication`. Never reads `AXValue`, and drops `HARD_DENY` apps and
/// `AXSecureTextField` elements immediately before recording.
pub struct MacOsSampleResolver;

impl MacOsSampleResolver {
    fn app_info_for_pid(pid: i32) -> Option<axle_proto::AppInfo> {
        if pid <= 0 {
            return None;
        }
        let ra = ax::running_app(pid);
        if ra.is_null() {
            return None;
        }
        let info = ax::app_info(ra);
        if info.name.is_empty() && info.bundle_id.is_none() {
            None
        } else {
            Some(info)
        }
    }

    fn resolve_click_ax(
        &self,
        gx: f64,
        gy: f64,
        button: &'static str,
        count: u32,
        flags: u64,
    ) -> Option<RawRecordedEvent> {
        let sys = Ax(unsafe { AXUIElementCreateSystemWide() });
        unsafe { AXUIElementSetMessagingTimeout(sys.0, 0.25) };
        let mut raw_el: AXUIElementRef = null();
        let err = unsafe { AXUIElementCopyElementAtPosition(sys.0, gx as f32, gy as f32, &mut raw_el) };
        if err == 0 && !raw_el.is_null() {
            let el = Ax(raw_el);
            unsafe { AXUIElementSetMessagingTimeout(el.0, 0.25) };
            let mut pid = 0i32;
            if unsafe { AXUIElementGetPid(el.0, &mut pid) } == 0 && pid > 0 {
                let info = Self::app_info_for_pid(pid)?;
                if workflow::is_hard_denied(&info.name, info.bundle_id.as_deref()) {
                    return None;
                }
                let role = ax::attr_str(el.0, "AXRole");
                let subrole = ax::attr_str(el.0, "AXSubrole");
                if element_or_parent_is_secure(el.0, role.as_deref(), subrole.as_deref()) {
                    return None;
                }
                // Never read AXValue: only semantic identity attributes.
                let label =
                    ax::attr_str(el.0, "AXTitle").or_else(|| ax::attr_str(el.0, "AXDescription"));
                let identifier = ax::attr_str(el.0, "AXIdentifier");
                let win = if role.as_deref() == Some("AXWindow") {
                    Some(Ax::retain(el.0 as CFTypeRef))
                } else {
                    ax::attr_elem(el.0, "AXWindow")
                };
                let (window_title, local_x, local_y) = match win {
                    Some(w) => {
                        let wt = ax::attr_str(w.0, "AXTitle");
                        let (wx, wy) = match ax::screen_frame(w.0) {
                            Some(f) => (gx - f.x, gy - f.y),
                            None => (gx, gy),
                        };
                        (wt, wx, wy)
                    }
                    None => (None, gx, gy),
                };
                return Some(RawRecordedEvent::Click {
                    app: info.name,
                    bundle_id: info.bundle_id,
                    window_title,
                    role,
                    label,
                    identifier,
                    x: local_x,
                    y: local_y,
                    button: button.into(),
                    count: count.clamp(1, 3),
                    modifiers: flags_to_modifiers(flags),
                    secure: false,
                });
            }
        }

        // Fallback for custom-drawn UI / windows where AX hit-test returned nothing:
        // locate the owning window via CGWindowList and record window-relative coordinates.
        let (pid, win_id) = apps::window_owner_at(gx, gy, &stop::overlay_window_ids())?;
        let info = Self::app_info_for_pid(pid)?;
        if workflow::is_hard_denied(&info.name, info.bundle_id.as_deref()) {
            return None;
        }
        let win_match = win_id.and_then(|wid| apps::window_list(true).into_iter().find(|w| w.id == wid));
        let (window_title, local_x, local_y) = match win_match {
            Some(w) => (
                (!w.title.is_empty()).then_some(w.title),
                gx - w.frame.x,
                gy - w.frame.y,
            ),
            None => (None, gx, gy),
        };
        Some(RawRecordedEvent::Click {
            app: info.name,
            bundle_id: info.bundle_id,
            window_title,
            role: None,
            label: None,
            identifier: None,
            x: local_x,
            y: local_y,
            button: button.into(),
            count: count.clamp(1, 3),
            modifiers: flags_to_modifiers(flags),
            secure: false,
        })
    }

    fn focused_field_metadata(pid: i32) -> Result<FocusedFieldMeta, ()> {
        let app = ax::app_element(pid);
        unsafe { AXUIElementSetMessagingTimeout(app.0, 0.2) };
        let Some(focused) = ax::attr_elem(app.0, "AXFocusedUIElement") else {
            return Ok(FocusedFieldMeta::default());
        };
        unsafe { AXUIElementSetMessagingTimeout(focused.0, 0.2) };
        let role = ax::attr_str(focused.0, "AXRole");
        let subrole = ax::attr_str(focused.0, "AXSubrole");
        if element_or_parent_is_secure(focused.0, role.as_deref(), subrole.as_deref()) {
            return Err(());
        }
        // Never read AXValue!
        let label =
            ax::attr_str(focused.0, "AXTitle").or_else(|| ax::attr_str(focused.0, "AXDescription"));
        let identifier = ax::attr_str(focused.0, "AXIdentifier");
        Ok(FocusedFieldMeta {
            role,
            label,
            identifier,
        })
    }

    fn resolve_printable(&self) -> Option<RawRecordedEvent> {
        let pid = ax::frontmost_pid();
        let info = Self::app_info_for_pid(pid)?;
        if workflow::is_hard_denied(&info.name, info.bundle_id.as_deref()) {
            return None;
        }
        let Ok(meta) = Self::focused_field_metadata(pid) else {
            // Focused element is AXSecureTextField -> drop immediately!
            return None;
        };
        Some(RawRecordedEvent::TextBurst {
            app: info.name,
            bundle_id: info.bundle_id,
            role: meta.role,
            label: meta.label,
            identifier: meta.identifier,
            char_len: 1,
            secure: false,
        })
    }

    fn resolve_chord(&self, chord: String) -> Option<RawRecordedEvent> {
        let pid = ax::frontmost_pid();
        let info = Self::app_info_for_pid(pid)?;
        if workflow::is_hard_denied(&info.name, info.bundle_id.as_deref()) {
            return None;
        }
        if Self::focused_field_metadata(pid).is_err() {
            // Never record chords (e.g. cmd+v / return) while focus is in AXSecureTextField.
            return None;
        }
        Some(RawRecordedEvent::KeyChord {
            app: info.name,
            bundle_id: info.bundle_id,
            chord,
        })
    }

    fn resolve_scroll(&self, gx: f64, gy: f64, dy: i32) -> Option<RawRecordedEvent> {
        if dy == 0 {
            return None;
        }
        let (pid, win_id) = apps::window_owner_at(gx, gy, &stop::overlay_window_ids())?;
        let info = Self::app_info_for_pid(pid)?;
        if workflow::is_hard_denied(&info.name, info.bundle_id.as_deref()) {
            return None;
        }
        let (lx, ly) =
            match win_id.and_then(|wid| apps::window_list(true).into_iter().find(|w| w.id == wid)) {
                Some(w) => (gx - w.frame.x, gy - w.frame.y),
                None => (gx, gy),
            };
        Some(RawRecordedEvent::Scroll {
            app: info.name,
            bundle_id: info.bundle_id,
            x: lx,
            y: ly,
            dy,
        })
    }
}

impl SampleResolver for MacOsSampleResolver {
    fn resolve(&self, sample: TapSample) -> Option<RawRecordedEvent> {
        match sample {
            TapSample::Click {
                x,
                y,
                button,
                count,
                flags,
            } => self.resolve_click_ax(x, y, button, count, flags),
            TapSample::PrintableKey => self.resolve_printable(),
            TapSample::KeyChord { chord } => self.resolve_chord(chord),
            TapSample::Scroll { x, y, dy } => self.resolve_scroll(x, y, dy),
        }
    }
}

// ---------- CFRunLoop RAII handle ----------

struct RunLoopStopper(*mut c_void);

unsafe impl Send for RunLoopStopper {}

impl RunLoopStopper {
    fn retain_current() -> Self {
        let rl = CFRunLoop::get_current().as_concrete_TypeRef() as *mut c_void;
        if !rl.is_null() {
            unsafe { CFRetain(rl as CFTypeRef) };
        }
        Self(rl)
    }

    fn stop(&self) {
        if !self.0.is_null() {
            unsafe { CFRunLoopStop(self.0) };
        }
    }
}

impl Drop for RunLoopStopper {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0 as CFTypeRef) };
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Bounded run-loop pump used by the Watch Me tap thread.
///
/// Running `CFRunLoop::run_in_mode` with a 100 ms slice (instead of unbounded
/// `CFRunLoop::run_current`) eliminates the startup race where `CFRunLoopStop` arrives before
/// the run loop enters its mode: once running, `CFRunLoopStop` still wakes immediately, and
/// if stopped prior to entering the mode, the loop exits cleanly in ≤ 100 ms.
fn run_loop_until_inactive(active: &AtomicBool) {
    while active.load(Ordering::Acquire) {
        let _ = CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(100),
            false,
        );
    }
}

// ---------- recording session with RAII teardown ----------

struct RecordingSession {
    active: Arc<AtomicBool>,
    events: Arc<Mutex<Vec<RawRecordedEvent>>>,
    count: Arc<AtomicUsize>,
    run_loop: Option<RunLoopStopper>,
    tap_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
}

impl RecordingSession {
    fn spawn_worker<R: SampleResolver + 'static>(
        rx: mpsc::Receiver<TapSample>,
        resolver: R,
        events: Arc<Mutex<Vec<RawRecordedEvent>>>,
        count: Arc<AtomicUsize>,
        global_sync: Option<(u64, &'static AtomicU64, &'static AtomicUsize)>,
    ) -> JoinHandle<()> {
        std::thread::Builder::new()
            .name("axle-watch-me-resolver".into())
            .spawn(move || {
                for sample in rx {
                    // Drain ObjC autoreleased objects (NSRunningApplication / NSString) per event
                    // since this background std::thread has no outer AppKit autorelease pool.
                    let resolved = objc2::rc::autoreleasepool(|_| resolver.resolve(sample));
                    if let Some(ev) = resolved {
                        let mut updated_global = false;
                        {
                            let mut g = events.lock().unwrap_or_else(|e| e.into_inner());
                            if g.len() < MAX_RAW_EVENTS {
                                g.push(ev);
                                let n = g.len();
                                count.store(n, Ordering::Relaxed);
                                if let Some((my_id, active_id, gc)) = global_sync {
                                    if active_id.load(Ordering::Acquire) == my_id {
                                        gc.store(n, Ordering::Relaxed);
                                        updated_global = true;
                                    }
                                }
                            }
                        }
                        if updated_global {
                            crate::menubar::refresh_status();
                        }
                    }
                }
            })
            .expect("spawn watch_me resolver thread")
    }

    fn start_live(session_id: u64) -> Result<Self, String> {
        let active = Arc::new(AtomicBool::new(true));
        let events = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let (sample_tx, sample_rx) = mpsc::sync_channel::<TapSample>(SAMPLE_QUEUE_CAP);
        let worker_thread = Self::spawn_worker(
            sample_rx,
            MacOsSampleResolver,
            Arc::clone(&events),
            Arc::clone(&count),
            Some((session_id, &ACTIVE_SESSION_ID, &RECORDED_COUNT)),
        );

        let (ready_tx, ready_rx) = mpsc::channel::<Result<RunLoopStopper, String>>();
        let tap_active = Arc::clone(&active);
        let own_pid = std::process::id() as i64;

        let tap_thread = std::thread::Builder::new()
            .name("axle-watch-me-tap".into())
            .spawn(move || {
                let mask = vec![
                    CGEventType::LeftMouseDown,
                    CGEventType::RightMouseDown,
                    CGEventType::OtherMouseDown,
                    CGEventType::KeyDown,
                    CGEventType::ScrollWheel,
                ];
                let port_cell = Arc::new(std::sync::atomic::AtomicPtr::<c_void>::new(std::ptr::null_mut()));
                let port_cb = Arc::clone(&port_cell);
                let active_cb = Arc::clone(&tap_active);
                let tx_cb = sample_tx.clone();

                let tap = CGEventTap::new(
                    CGEventTapLocation::Session,
                    CGEventTapPlacement::TailAppendEventTap,
                    CGEventTapOptions::ListenOnly,
                    mask,
                    move |_proxy, ty, ev| {
                        match ty {
                            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                                if active_cb.load(Ordering::Acquire) {
                                    let p = port_cb.load(Ordering::Acquire);
                                    if !p.is_null() {
                                        unsafe { CGEventTapEnable(p, true) };
                                    }
                                }
                                return CallbackResult::Keep;
                            }
                            _ => {}
                        }
                        if !active_cb.load(Ordering::Acquire) {
                            return CallbackResult::Keep;
                        }
                        let src_pid = ev.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID);
                        let user_data = ev.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
                        if !is_physical_user_event(src_pid, user_data, own_pid) {
                            return CallbackResult::Keep;
                        }
                        let sample = match ty {
                            CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => {
                                let loc = ev.location();
                                let button = match ty {
                                    CGEventType::RightMouseDown => "right",
                                    CGEventType::OtherMouseDown => "middle",
                                    _ => "left",
                                };
                                let count = ev.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE).clamp(1, 3) as u32;
                                let flags = ev.get_flags().bits();
                                Some(TapSample::Click { x: loc.x, y: loc.y, button, count, flags })
                            }
                            CGEventType::KeyDown => {
                                let code = ev.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                                let flags = ev.get_flags().bits();
                                classify_key_sample(code, flags)
                            }
                            CGEventType::ScrollWheel => {
                                let loc = ev.location();
                                let pt_dy = ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) as i32;
                                let dy = if pt_dy != 0 {
                                    pt_dy
                                } else {
                                    (ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as i32).saturating_mul(12)
                                };
                                (dy != 0).then_some(TapSample::Scroll { x: loc.x, y: loc.y, dy })
                            }
                            _ => None,
                        };
                        if let Some(s) = sample {
                            let _ = tx_cb.try_send(s);
                        }
                        CallbackResult::Keep
                    },
                );

                match tap {
                    Ok(tap) => {
                        let port = tap.mach_port().as_concrete_TypeRef() as *mut c_void;
                        port_cell.store(port, Ordering::Release);
                        let Some(src) = tap.mach_port().create_runloop_source(0).ok() else {
                            let _ = ready_tx.send(Err("failed to create CFRunLoopSource for Watch Me tap".into()));
                            return;
                        };
                        let rl = CFRunLoop::get_current();
                        rl.add_source(&src, unsafe { kCFRunLoopCommonModes });
                        unsafe { CGEventTapEnable(port, true) };
                        let stopper = RunLoopStopper::retain_current();
                        if ready_tx.send(Ok(stopper)).is_ok() {
                            run_loop_until_inactive(&tap_active);
                        }
                        // Teardown on the tap thread: disable tap, detach run-loop source, and
                        // drop tap + channel sender cleanly.
                        unsafe { CGEventTapEnable(port, false) };
                        rl.remove_source(&src, unsafe { kCFRunLoopCommonModes });
                        port_cell.store(std::ptr::null_mut(), Ordering::Release);
                        drop(tap);
                        drop(sample_tx);
                    }
                    Err(()) => {
                        drop(sample_tx);
                        let _ = ready_tx.send(Err(
                            "Watch Me could not create a listen-only event tap (grant Accessibility / Input Monitoring in System Settings)".into(),
                        ));
                    }
                }
            })
            .map_err(|e| format!("failed to spawn Watch Me tap thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(run_loop)) => Ok(RecordingSession {
                active,
                events,
                count,
                run_loop: Some(run_loop),
                tap_thread: Some(tap_thread),
                worker_thread: Some(worker_thread),
            }),
            Ok(Err(e)) => {
                active.store(false, Ordering::SeqCst);
                let _ = tap_thread.join();
                let _ = worker_thread.join();
                Err(e)
            }
            Err(_) => {
                active.store(false, Ordering::SeqCst);
                Err("timed out starting Watch Me event tap".into())
            }
        }
    }

    fn stop_threads(&mut self) {
        self.active.store(false, Ordering::SeqCst);
        if let Some(rl) = self.run_loop.as_ref() {
            rl.stop();
        }
        // Join tap thread FIRST so it disables & drops CGEventTap and closes the sample channel.
        if let Some(h) = self.tap_thread.take() {
            let _ = h.join();
        }
        // Channel is now closed; worker drains any remaining queued samples and exits cleanly.
        if let Some(h) = self.worker_thread.take() {
            let _ = h.join();
        }
        // Release retained CFRunLoopRef only after tap thread has exited.
        self.run_loop.take();
    }

    fn finish_and_take_events(mut self) -> Vec<RawRecordedEvent> {
        self.stop_threads();
        let mut g = self.events.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

// ---------- global agent state & public Topbar API ----------

static RECORDING: AtomicBool = AtomicBool::new(false);
static RECORDED_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_SESSION_ID: AtomicU64 = AtomicU64::new(0);
static SESSION: Mutex<Option<RecordingSession>> = Mutex::new(None);

/// Base directory where recordings are stored (`~/Library/Application Support/axle/recordings`
/// or `$AXLE_RECORDINGS`), matching `axle-mcp/src/record.rs`.
pub fn recordings_dir() -> PathBuf {
    axle_proto::paths::recordings_dir()
}

/// True while Watch Me is actively capturing user events.
pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Acquire)
}

/// Number of raw non-denied user events captured so far in the active recording session.
pub fn recorded_count() -> usize {
    if is_recording() {
        RECORDED_COUNT.load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Start a passive listen-only Watch Me recording session.
pub fn start() -> Result<(), String> {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return Err("Watch Me recording is already active".into());
    }
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    ACTIVE_SESSION_ID.store(session_id, Ordering::Release);
    RECORDED_COUNT.store(0, Ordering::Relaxed);
    let sess = match RecordingSession::start_live(session_id) {
        Ok(s) => s,
        Err(e) => {
            ACTIVE_SESSION_ID.store(0, Ordering::Release);
            return Err(e);
        }
    };
    *guard = Some(sess);
    RECORDING.store(true, Ordering::Release);
    logf!("watch_me: started passive listen-only workflow recording");
    Ok(())
}

/// Stop the active Watch Me recording, compile it via `axle_core::workflow`, and write
/// `replay.js`, `SKILL.md`, and `recording.json` into [`recordings_dir()`].
pub fn stop_and_save(name: Option<&str>) -> Result<SavedWorkflow, String> {
    // Stop and join the tap & resolver threads while holding SESSION (neither thread ever locks
    // SESSION) so a rapid stop->start cannot overlap two live CGEventTaps or clobber counters.
    let events = {
        let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        let sess = guard
            .take()
            .ok_or_else(|| "no Watch Me recording is active".to_string())?;
        ACTIVE_SESSION_ID.store(0, Ordering::Release);
        RECORDING.store(false, Ordering::Release);
        RECORDED_COUNT.store(0, Ordering::Relaxed);
        sess.finish_and_take_events()
    };

    let dir = recordings_dir();
    save_workflow_to_dir(&dir, name, None, &events)
}

/// Cancel the active Watch Me recording without writing anything to disk.
pub fn cancel() {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    ACTIVE_SESSION_ID.store(0, Ordering::Release);
    RECORDING.store(false, Ordering::Release);
    RECORDED_COUNT.store(0, Ordering::Relaxed);
    if let Some(mut s) = guard.take() {
        s.stop_threads();
        logf!("watch_me: recording cancelled");
    }
}

/// Clean shutdown hook (idempotent): stops any active recording tap and joins worker threads.
pub fn shutdown() {
    cancel();
}

/// List saved workflows in [`recordings_dir()`] (both Watch Me and `run {save}` recordings).
pub fn list_saved_recordings() -> Vec<SavedWorkflowMeta> {
    list_recordings_in_dir(&recordings_dir())
}

// ---------- disk persistence (headless testable) ----------

fn default_auto_slug(events: &[RawRecordedEvent]) -> String {
    let first_app = events
        .iter()
        .find_map(|e| match e {
            RawRecordedEvent::Click {
                app,
                bundle_id,
                role,
                secure,
                ..
            } if !workflow::is_hard_denied(app, bundle_id.as_deref())
                && !workflow::is_secure_field(role.as_deref(), *secure) =>
            {
                Some(app.as_str())
            }
            RawRecordedEvent::TextBurst {
                app,
                bundle_id,
                role,
                secure,
                ..
            } if !workflow::is_hard_denied(app, bundle_id.as_deref())
                && !workflow::is_secure_field(role.as_deref(), *secure) =>
            {
                Some(app.as_str())
            }
            RawRecordedEvent::KeyChord { app, bundle_id, .. }
            | RawRecordedEvent::Scroll { app, bundle_id, .. }
                if !workflow::is_hard_denied(app, bundle_id.as_deref()) =>
            {
                Some(app.as_str())
            }
            _ => None,
        })
        .unwrap_or("workflow");
    let app_part = workflow::slugify(first_app);
    let app_short: String = app_part.chars().take(18).collect();
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    workflow::slugify(&format!("watch-{app_short}-{secs}"))
}

fn unique_auto_slug(base_dir: &Path, slug: &str) -> String {
    if !base_dir.join(slug).exists() {
        return slug.to_string();
    }
    for n in 2..=999 {
        let suffix = format!("-{n}");
        let stem_max = 40usize.saturating_sub(suffix.len());
        let stem = slug.chars().take(stem_max).collect::<String>();
        let cand = workflow::slugify(&format!("{stem}{suffix}"));
        if !base_dir.join(&cand).exists() {
            return cand;
        }
    }
    slug.to_string()
}

/// Compile `events` and save `replay.js`, `SKILL.md`, and `recording.json` under `base_dir/<slug>/`.
pub fn save_workflow_to_dir(
    base_dir: &Path,
    name: Option<&str>,
    description: Option<&str>,
    events: &[RawRecordedEvent],
) -> Result<SavedWorkflow, String> {
    let explicit = name.map(str::trim).filter(|s| !s.is_empty());
    let candidate = match explicit {
        Some(n) => workflow::slugify(n),
        None => unique_auto_slug(base_dir, &default_auto_slug(events)),
    };
    let rendered = workflow::compile(&candidate, description, events)?;
    let slug = &rendered.workflow.name;
    if !workflow::valid_slug(slug) {
        return Err(format!("invalid recording slug {slug:?}"));
    }

    let dir = base_dir.join(slug);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    let replay_js_path = dir.join("replay.js");
    let skill_md_path = dir.join("SKILL.md");
    let recording_json_path = dir.join("recording.json");

    std::fs::write(&replay_js_path, rendered.replay_js.as_bytes())
        .map_err(|e| format!("{}: {e}", replay_js_path.display()))?;
    std::fs::write(&skill_md_path, rendered.skill_md.as_bytes())
        .map_err(|e| format!("{}: {e}", skill_md_path.display()))?;
    std::fs::write(&recording_json_path, rendered.recording_json.as_bytes())
        .map_err(|e| format!("{}: {e}", recording_json_path.display()))?;

    logf!(
        "watch_me: saved {:?} ({} steps, {} params, {} redacted)",
        slug,
        rendered.workflow.step_count,
        rendered.workflow.params.len(),
        rendered.workflow.redacted_count
    );

    Ok(SavedWorkflow {
        name: rendered.workflow.name,
        dir,
        app: rendered.workflow.app,
        description: rendered.workflow.description,
        step_count: rendered.workflow.step_count,
        param_count: rendered.workflow.params.len(),
        redacted_count: rendered.workflow.redacted_count,
        replay_js_path,
        skill_md_path,
        recording_json_path,
    })
}

/// Inspect saved recording directories under `base_dir`.
/// Handles both Watch Me [`CompiledWorkflow`] `recording.json` objects and `axle-mcp`
/// `Vec<Batch>` `recording.json` arrays cleanly.
pub fn list_recordings_in_dir(base_dir: &Path) -> Vec<SavedWorkflowMeta> {
    let Ok(rd) = std::fs::read_dir(base_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !workflow::valid_slug(&name) {
            continue;
        }
        let has_replay_js = path.join("replay.js").is_file();
        let has_skill_md = path.join("SKILL.md").is_file();
        let rec_path = path.join("recording.json");
        if !has_replay_js && !rec_path.is_file() {
            continue;
        }
        let (app, description, step_count, param_count, source) =
            match std::fs::read_to_string(&rec_path) {
                Ok(raw) => parse_recording_meta(&raw),
                Err(_) => (String::new(), String::new(), 0, 0, "unknown".into()),
            };
        out.push(SavedWorkflowMeta {
            name,
            dir: path,
            app,
            description,
            step_count,
            param_count,
            has_replay_js,
            has_skill_md,
            source,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn parse_recording_meta(raw: &str) -> (String, String, usize, usize, String) {
    if let Ok(wf) = serde_json::from_str::<CompiledWorkflow>(raw) {
        return (wf.app, wf.description, wf.step_count, wf.params.len(), wf.source);
    }
    // Legacy `axle-mcp` recording.json format: JSON array of Batch objects.
    if let Ok(serde_json::Value::Array(batches)) = serde_json::from_str::<serde_json::Value>(raw) {
        let app = batches
            .first()
            .and_then(|b| b.get("app_name").or_else(|| b.get("app")))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let step_count: usize = batches
            .iter()
            .filter_map(|b| b.get("steps").and_then(serde_json::Value::as_array))
            .map(Vec::len)
            .sum();
        let param_count: usize = batches
            .iter()
            .filter_map(|b| b.get("params").and_then(serde_json::Value::as_array))
            .map(Vec::len)
            .sum();
        return (app, String::new(), step_count, param_count, "mcp_record".into());
    }
    (String::new(), String::new(), 0, 0, "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stop::AXLE_EVENT_USER_DATA;

    fn temp_recordings_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::temp_dir().join(format!(
            "axle-watch-me-test-{}-{}-{nanos}",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn physical_user_event_filter_blocks_axle_and_foreign_synthetic_events() {
        let own_pid = 4242;
        // Physical hardware HID event -> allowed.
        assert!(is_physical_user_event(0, 0, own_pid));
        assert!(is_physical_user_event(0, 999, own_pid));
        // Axle's own watermarked synthetic events -> rejected even if src_pid == 0.
        assert!(!is_physical_user_event(0, AXLE_EVENT_USER_DATA, own_pid));
        assert!(!is_physical_user_event(own_pid, 0, own_pid));
        // Another process's synthetic events -> rejected.
        assert!(!is_physical_user_event(7777, 0, own_pid));
    }

    #[test]
    fn key_classifier_strips_raw_text_keycodes_and_blocks_system_chords() {
        // Printable keys drop their keycode completely into anonymous PrintableKey!
        for code in [0u16, 1, 12, 18, 29, 49] {
            assert_eq!(
                classify_key_sample(code, 0),
                Some(TapSample::PrintableKey),
                "code {code}"
            );
            assert_eq!(
                classify_key_sample(code, FLAG_SHIFT),
                Some(TapSample::PrintableKey),
                "shift+code {code}"
            );
        }
        // Genuine command shortcuts & navigation keys become KeyChords.
        assert_eq!(
            classify_key_sample(1, FLAG_CMD),
            Some(TapSample::KeyChord {
                chord: "cmd+s".into()
            })
        );
        assert_eq!(
            classify_key_sample(36, 0),
            Some(TapSample::KeyChord {
                chord: "return".into()
            })
        );
        assert_eq!(
            classify_key_sample(48, FLAG_SHIFT),
            Some(TapSample::KeyChord {
                chord: "shift+tab".into()
            })
        );
        assert_eq!(
            classify_key_sample(125, 0),
            Some(TapSample::KeyChord { chord: "down".into() })
        );
        // System chords (cmd+tab, cmd+space, cmd+shift+4, ctrl+cmd+q) are dropped!
        assert_eq!(classify_key_sample(48, FLAG_CMD), None);
        assert_eq!(classify_key_sample(49, FLAG_CMD), None);
        assert_eq!(classify_key_sample(21, FLAG_CMD | FLAG_SHIFT), None);
        assert_eq!(classify_key_sample(12, FLAG_CMD | FLAG_CTRL), None);
    }

    #[test]
    fn resolver_pipeline_and_disk_save_never_leak_passwords_or_hard_deny_apps() {
        struct MockResolver;
        impl SampleResolver for MockResolver {
            fn resolve(&self, sample: TapSample) -> Option<RawRecordedEvent> {
                match sample {
                    TapSample::Click {
                        x,
                        y,
                        button,
                        count,
                        flags,
                    } if x < 0.0 => {
                        // Simulate click inside 1Password (HARD_DENY)
                        Some(RawRecordedEvent::Click {
                            app: "1Password".into(),
                            bundle_id: Some("com.1password.1password".into()),
                            window_title: Some("Master Vault".into()),
                            role: Some("AXButton".into()),
                            label: Some("RevealSecret".into()),
                            identifier: None,
                            x,
                            y,
                            button: button.into(),
                            count,
                            modifiers: flags_to_modifiers(flags),
                            secure: false,
                        })
                    }
                    TapSample::Click {
                        x,
                        y,
                        button,
                        count,
                        flags,
                    } if x > 900.0 => {
                        // Simulate click on AXSecureTextField
                        Some(RawRecordedEvent::Click {
                            app: "Safari".into(),
                            bundle_id: Some("com.apple.Safari".into()),
                            window_title: Some("Login".into()),
                            role: Some("AXSecureTextField".into()),
                            label: Some("PasswordBox".into()),
                            identifier: None,
                            x,
                            y,
                            button: button.into(),
                            count,
                            modifiers: flags_to_modifiers(flags),
                            secure: true,
                        })
                    }
                    TapSample::Click {
                        x,
                        y,
                        button,
                        count,
                        flags,
                    } => Some(RawRecordedEvent::Click {
                        app: "Notes".into(),
                        bundle_id: Some("com.apple.Notes".into()),
                        window_title: Some("Scratchpad".into()),
                        role: Some("AXTextField".into()),
                        label: Some("Title".into()),
                        identifier: Some("note-title".into()),
                        x,
                        y,
                        button: button.into(),
                        count,
                        modifiers: flags_to_modifiers(flags),
                        secure: false,
                    }),
                    TapSample::PrintableKey => Some(RawRecordedEvent::TextBurst {
                        app: "Notes".into(),
                        bundle_id: Some("com.apple.Notes".into()),
                        role: Some("AXTextField".into()),
                        label: Some("Title".into()),
                        identifier: Some("note-title".into()),
                        char_len: 1,
                        secure: false,
                    }),
                    TapSample::KeyChord { chord } => Some(RawRecordedEvent::KeyChord {
                        app: "Notes".into(),
                        bundle_id: Some("com.apple.Notes".into()),
                        chord,
                    }),
                    TapSample::Scroll { x, y, dy } => Some(RawRecordedEvent::Scroll {
                        app: "Notes".into(),
                        bundle_id: Some("com.apple.Notes".into()),
                        x,
                        y,
                        dy,
                    }),
                }
            }
        }

        // Run through the real RecordingSession worker thread + channel teardown!
        let (tx, rx) = mpsc::sync_channel(64);
        let events = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let worker = RecordingSession::spawn_worker(
            rx,
            MockResolver,
            Arc::clone(&events),
            Arc::clone(&count),
            None,
        );

        // Feed HARD_DENY click, AXSecureTextField click, legit click, 5 anonymous typed keys, cmd+s, scroll.
        tx.send(TapSample::Click {
            x: -10.0,
            y: 10.0,
            button: "left",
            count: 1,
            flags: 0,
        })
        .unwrap();
        tx.send(TapSample::Click {
            x: 950.0,
            y: 10.0,
            button: "left",
            count: 1,
            flags: 0,
        })
        .unwrap();
        tx.send(TapSample::Click {
            x: 120.0,
            y: 40.0,
            button: "left",
            count: 1,
            flags: 0,
        })
        .unwrap();
        for _ in 0..5 {
            // Even though the user typed "s3cr3", PrintableKey never carries the characters!
            tx.send(TapSample::PrintableKey).unwrap();
        }
        tx.send(TapSample::KeyChord {
            chord: "cmd+s".into(),
        })
        .unwrap();
        tx.send(TapSample::Scroll {
            x: 200.0,
            y: 200.0,
            dy: -180,
        })
        .unwrap();
        drop(tx);
        worker.join().unwrap();

        let captured = events.lock().unwrap().clone();
        assert_eq!(captured.len(), 10);

        let dir = temp_recordings_dir("privacy");
        let saved =
            save_workflow_to_dir(&dir, Some("My Note Flow"), Some("Title and save"), &captured).unwrap();
        assert_eq!(saved.name, "my-note-flow");
        assert_eq!(saved.app, "Notes");
        assert_eq!(saved.param_count, 1);
        assert_eq!(saved.redacted_count, 2);
        assert_eq!(saved.step_count, 3); // folded type {{input_1}}, key cmd+s, scroll down
        assert!(saved.replay_js_path.is_file());
        assert!(saved.skill_md_path.is_file());
        assert!(saved.recording_json_path.is_file());

        let replay = std::fs::read_to_string(&saved.replay_js_path).unwrap();
        let skill = std::fs::read_to_string(&saved.skill_md_path).unwrap();
        let rec = std::fs::read_to_string(&saved.recording_json_path).unwrap();

        for body in [&replay, &skill, &rec] {
            for forbidden in [
                "1Password",
                "Master Vault",
                "RevealSecret",
                "AXSecureTextField",
                "PasswordBox",
                "s3cr3",
                "Antigravity",
            ] {
                assert!(!body.contains(forbidden), "leaked {forbidden:?} in:\n{body}");
            }
        }
        assert!(replay.contains("{{input_1}}"));
        assert!(skill.contains("`input_1` (`{{input_1}}`)"));

        // Verify list_recordings_in_dir discovers BOTH Watch Me and legacy axle-mcp recordings!
        let legacy_dir = dir.join("legacy-flow");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("replay.js"), "// legacy\n").unwrap();
        std::fs::write(
            legacy_dir.join("recording.json"),
            r#"[{"n":1,"app":"TextEdit","app_name":"TextEdit","window":"Doc","steps":[{"op":"key","chord":"cmd+s"}],"params":[],"fragile":[]}]"#,
        )
        .unwrap();

        let listed = list_recordings_in_dir(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "legacy-flow");
        assert_eq!(listed[0].app, "TextEdit");
        assert_eq!(listed[0].step_count, 1);
        assert_eq!(listed[0].source, "mcp_record");
        assert_eq!(listed[1].name, "my-note-flow");
        assert_eq!(listed[1].app, "Notes");
        assert_eq!(listed[1].step_count, 3);
        assert_eq!(listed[1].param_count, 1);
        assert_eq!(listed[1].source, "watch_me");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_naming_generates_unique_valid_slugs() {
        let dir = temp_recordings_dir("autoname");
        let evs = vec![RawRecordedEvent::KeyChord {
            app: "TextEdit".into(),
            bundle_id: Some("com.apple.TextEdit".into()),
            chord: "cmd+s".into(),
        }];
        let first = save_workflow_to_dir(&dir, None, None, &evs).unwrap();
        let second = save_workflow_to_dir(&dir, None, None, &evs).unwrap();
        assert!(workflow::valid_slug(&first.name));
        assert!(workflow::valid_slug(&second.name));
        assert_ne!(
            first.name, second.name,
            "back-to-back auto saves must not collide"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_and_shutdown_are_idempotent_when_idle() {
        assert!(!is_recording());
        assert_eq!(recorded_count(), 0);
        cancel();
        shutdown();
        assert!(!is_recording());
        assert!(stop_and_save(None).is_err());
    }

    #[test]
    fn stale_worker_session_id_cannot_clobber_newer_session_counter() {
        static TEST_ACTIVE_ID: AtomicU64 = AtomicU64::new(2);
        static TEST_COUNT: AtomicUsize = AtomicUsize::new(99);

        struct Passthrough;
        impl SampleResolver for Passthrough {
            fn resolve(&self, _sample: TapSample) -> Option<RawRecordedEvent> {
                Some(RawRecordedEvent::KeyChord {
                    app: "Notes".into(),
                    bundle_id: Some("com.apple.Notes".into()),
                    chord: "cmd+s".into(),
                })
            }
        }

        let (tx, rx) = mpsc::sync_channel(4);
        let events = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        // Spawn stale worker with session_id=1 while TEST_ACTIVE_ID is already 2.
        let worker = RecordingSession::spawn_worker(
            rx,
            Passthrough,
            Arc::clone(&events),
            Arc::clone(&count),
            Some((1, &TEST_ACTIVE_ID, &TEST_COUNT)),
        );
        tx.send(TapSample::KeyChord {
            chord: "cmd+s".into(),
        })
        .unwrap();
        drop(tx);
        worker.join().unwrap();

        assert_eq!(count.load(Ordering::Relaxed), 1, "local session count updates");
        assert_eq!(
            TEST_COUNT.load(Ordering::Relaxed),
            99,
            "stale worker must not overwrite newer session counter"
        );
    }

    #[test]
    fn run_loop_teardown_never_deadlocks_if_stop_races_before_run_mode_entry() {
        use core_foundation::runloop::{CFRunLoopTimer, CFRunLoopTimerContext, CFRunLoopTimerRef};

        extern "C" fn noop_timer(_timer: CFRunLoopTimerRef, _info: *mut c_void) {}

        // Reproduces the exact startup race with a live attached run-loop timer (so
        // CFRunLoop::run_current() would block forever for 60s): stopper.stop() fires BEFORE
        // the thread enters run_loop_until_inactive (where CFRunLoopStop is a no-op), and
        // active flips false shortly after the thread enters run_in_mode.
        let active = Arc::new(AtomicBool::new(true));
        let active_bg = Arc::clone(&active);
        let (rl_tx, rl_rx) = mpsc::channel::<RunLoopStopper>();
        let (go_tx, go_rx) = mpsc::channel::<()>();

        let handle = std::thread::spawn(move || {
            let rl = CFRunLoop::get_current();
            let mut ctx = CFRunLoopTimerContext {
                version: 0,
                info: std::ptr::null_mut(),
                retain: None,
                release: None,
                copyDescription: None,
            };
            let timer = CFRunLoopTimer::new(1e12, 0.0, 0, 0, noop_timer, &mut ctx);
            rl.add_timer(&timer, unsafe { kCFRunLoopCommonModes });
            let stopper = RunLoopStopper::retain_current();
            rl_tx.send(stopper).unwrap();
            // Wait until the caller already invoked stopper.stop() BEFORE we enter run_in_mode!
            go_rx.recv().unwrap();
            run_loop_until_inactive(&active_bg);
            rl.remove_timer(&timer, unsafe { kCFRunLoopCommonModes });
        });

        let stopper = rl_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Fire stop BEFORE the thread enters run_in_mode (CFRunLoopStop is a no-op here!).
        stopper.stop();
        go_tx.send(()).unwrap();
        // Flip active=false 15 ms later while the thread is inside run_in_mode(100ms).
        std::thread::sleep(Duration::from_millis(15));
        active.store(false, Ordering::SeqCst);

        let t0 = std::time::Instant::now();
        handle.join().unwrap();
        drop(stopper);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "bounded run_in_mode loop must exit promptly without deadlock"
        );
    }
}
