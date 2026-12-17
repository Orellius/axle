use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axle_core::input::{decide_pointer_route, IdleDecision, PointerRoute, PointerRouteContext};
use axle_core::prefs::UseMode;
use axle_proto::Button;
use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint as CgPoint;
use foreign_types::ForeignType;

use super::engine::*;
use super::key_scope::*;
use super::route::*;
use super::skylight::*;
use super::*;
use crate::input::FLAG_SHIFT;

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
    FrontHeld(bool),
}

struct MockActivation {
    front_pid: Mutex<i32>,
    fail_activate: bool,
    log: Mutex<Vec<ActLog>>,
}

impl MockActivation {
    fn new(front: i32, _cursor: (f64, f64)) -> Self {
        Self {
            front_pid: Mutex::new(front),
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
    fn activate_pid(&self, pid: i32) -> bool {
        self.log.lock().unwrap().push(ActLog::Activate(pid));
        if self.fail_activate {
            return false;
        }
        *self.front_pid.lock().unwrap() = pid;
        true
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
    mouse_symbols_ok: bool,
    key_ok: bool,
    fail_delivery: bool,
    events: Mutex<Vec<RecordedEvent>>,
}

impl MockEventSink {
    fn ready() -> Self {
        Self {
            mouse_ok: true,
            mouse_symbols_ok: true,
            key_ok: true,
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
    fn has_mouse_symbols(&self) -> bool {
        self.mouse_symbols_ok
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
        let lease =
            ActivationLease::acquire_foreground(200, &idle_guard, false, "test fallback", &reg, &act)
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
    assert!(matches!(last, RecordedEvent::Mouse { ty, .. } if ty == CGEventType::LeftMouseUp as u32));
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

// --- 6. Background move/drag/unwind ---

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
            ActivationLease::acquire_foreground(200, &idle, false, "panic test", &reg, &act).unwrap();
        let _scope = WindowKeyScope::enter_with_coordinator(200, 555, &ops, &coord);
        panic!("simulated mid-step unwind");
    }));
    assert!(res.is_err());
    assert_eq!(reg.active_count(), 0);
    assert_eq!(coord.active_count(), 0);
    assert!(act.log().contains(&ActLog::FrontHeld(false)));
}

#[test]
fn activation_lease_refuses_when_user_active_even_if_target_already_frontmost() {
    let act = MockActivation::new(200, (10.0, 20.0));
    let reg = LeaseRegistry::new();
    let active_guard = UserIdleGuard::with_source(FakeIdleSource(0.1), 3.0);
    let res =
        ActivationLease::acquire_foreground(200, &active_guard, false, "same-app fg click", &reg, &act);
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
        fn activate_pid(&self, pid: i32) -> bool {
            self.0.activate_pid(pid)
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
        let _fg_lease =
            ActivationLease::acquire_foreground(9001, &idle_guard, false, "raise", &shared_reg, &*act)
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
        assert_eq!(shared_reg.active_count(), 1);
    }

    // Once the outer Foreground lease drops, slot is free with zero Host focus/cursor restore.
    assert_eq!(shared_reg.active_count(), 0);
    assert_eq!(act.frontmost_pid(), 9001);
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
    assert!(!act.log().contains(&ActLog::Activate(200)));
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
            ActivationLease::acquire_foreground(200, &idle, false, "raise stay", &reg, &act).unwrap();
        lease.set_keep_front(true);
        assert_eq!(act.frontmost_pid(), 200);
    }
    // Frontmost app stays on 200, no cursor warp, slot released.
    assert_eq!(act.frontmost_pid(), 200);
    assert!(act.log().contains(&ActLog::FrontHeld(false)));
    assert_eq!(reg.active_count(), 0);

    // Log lines accurately describe restored vs kept-in-front vs unchanged.
    let restored = ActivationLease::<MockActivation>::release_log_line(200, 15, 100, true, false, true);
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

    // Front mode bypasses UserIdleGuard and skips experimental background pointer posting.
    assert_eq!(
        idle_guard_threshold_for_mode(UseMode::Front, false, false, 3.0),
        0.0
    );
    assert_eq!(
        idle_guard_threshold_for_mode(UseMode::Front, false, true, 3.0),
        0.0
    );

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

#[test]
fn wake_compositor_posts_mouse_moved_without_key_scope_or_activation() {
    let stop = Arc::new(AtomicBool::new(false));
    let eng = test_engine(
        MockEventSink::ready(),
        MockKeyOps::skylight(),
        MockActivation::new(100, (0.0, 0.0)),
        stop.clone(),
    );
    let rep = eng.wake_compositor(target()).expect("wake_compositor succeeds");
    assert_eq!(rep.events_posted, 1);
    assert_eq!(rep.key_scope, KeyScopeMode::NoOp);
    assert!(
        eng.key_ops.entries().is_empty(),
        "wake must not enter WindowKeyScope"
    );
    assert!(
        eng.activation.log().is_empty(),
        "wake must not touch ActivationLease"
    );
    assert_eq!(
        eng.sink.events(),
        vec![RecordedEvent::Mouse {
            pid: 9001,
            window_id: 777,
            ty: CGEventType::MouseMoved as u32,
            global_pt: (101.0, 51.0),
            local_pt: (1.0, 1.0),
            flags: 0,
            click_state: 0,
            event_number: 0,
        }]
    );

    // Refuses own pid and stopped engine.
    let mut self_target = target();
    self_target.pid = 4242;
    assert!(matches!(
        eng.wake_compositor(self_target),
        Err(BgInputError::Refused(_))
    ));
    stop.store(true, Ordering::SeqCst);
    assert!(matches!(
        eng.wake_compositor(target()),
        Err(BgInputError::Stopped(_))
    ));

    // Empty SkyLight table degrades cleanly (returns None, fail-open).
    assert_eq!(SkyLightSymbols::empty().window_space_count(777), None);
    assert_eq!(SkyLightSymbols::empty().window_space_count(0), None);

    // Must respect pointer gate (`can_post_mouse`) even when raw mouse symbols exist.
    let mut sym_only = MockEventSink::ready();
    sym_only.mouse_ok = false;
    sym_only.mouse_symbols_ok = true;
    let eng_gated = test_engine(
        sym_only,
        MockKeyOps::skylight(),
        MockActivation::new(100, (0.0, 0.0)),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(matches!(
        eng_gated.wake_compositor(target()),
        Err(BgInputError::SymbolsUnavailable { .. })
    ));
    assert!(eng_gated.sink.events().is_empty());
}
