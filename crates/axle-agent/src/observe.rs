//! Settle detection (spike S7): an `AXObserver` on the target app, attached to the *current*
//! thread's run loop, so each request thread observes on its own. Register it before acting,
//! then pump until no notification arrived for `quiet_ms` (at least `min_ms`, at most `cap_ms`).

use std::ffi::c_void;
use std::ptr::null;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axle_proto::{Settle, SettleResult};
use core_foundation::base::{CFRelease, TCFType};
use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource, CFRunLoopSourceRef};
use core_foundation::string::{CFString, CFStringRef};

use crate::ax::{app_element, AXError, AXUIElementRef};

type AXObserverRef = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXObserverCreate(
        pid: i32,
        cb: extern "C" fn(AXObserverRef, AXUIElementRef, CFStringRef, *mut c_void),
        out: *mut AXObserverRef,
    ) -> AXError;
    fn AXObserverAddNotification(
        o: AXObserverRef,
        e: AXUIElementRef,
        n: CFStringRef,
        refcon: *mut c_void,
    ) -> AXError;
    fn AXObserverGetRunLoopSource(o: AXObserverRef) -> CFRunLoopSourceRef;
}

const NOTIFS: &[&str] = &[
    "AXValueChanged",
    "AXFocusedUIElementChanged",
    "AXLayoutChanged",
    "AXWindowCreated",
    "AXUIElementDestroyed",
    "AXSelectedChildrenChanged",
    "AXSelectedTextChanged",
    "AXTitleChanged",
    "AXCreated",
    "AXMenuOpened",
    "AXMenuClosed",
    "AXMenuItemSelected",
    "AXFocusedWindowChanged",
    "AXMainWindowChanged",
    "AXRowCountChanged",
    "AXResized",
    "AXMoved",
    "AXSheetCreated",
    "AXSelectedRowsChanged",
    "AXExpandedChanged",
];

/// Shared with the C callback through `refcon`.
pub struct State {
    start: Instant,
    /// Nanoseconds after `start` of the latest notification (0 = none yet).
    last_ns: AtomicU64,
    count: AtomicU64,
    menu_opened: AtomicU64,
    /// AXValueChanged and AXSelectedTextChanged: evidence that text was edited.
    edits: AtomicU64,
}

extern "C" fn on_note(_o: AXObserverRef, _e: AXUIElementRef, n: CFStringRef, refcon: *mut c_void) {
    if refcon.is_null() {
        return;
    }
    let st = unsafe { &*(refcon as *const State) };
    let ns = st.start.elapsed().as_nanos().max(1) as u64;
    st.last_ns.store(ns, Ordering::SeqCst);
    st.count.fetch_add(1, Ordering::SeqCst);
    let name = unsafe { CFString::wrap_under_get_rule(n) }.to_string();
    if name == "AXMenuOpened" {
        st.menu_opened.fetch_add(1, Ordering::SeqCst);
    }
    if name == "AXValueChanged" || name == "AXSelectedTextChanged" {
        st.edits.fetch_add(1, Ordering::SeqCst);
    }
}

pub struct Observer {
    obs: AXObserverRef,
    source: Option<CFRunLoopSource>,
    state: Box<State>,
}

impl Observer {
    /// Observe `pid` on this thread's run loop. `None` if the app refuses observers.
    pub fn new(pid: i32) -> Option<Observer> {
        let state = Box::new(State {
            start: Instant::now(),
            last_ns: AtomicU64::new(0),
            count: AtomicU64::new(0),
            menu_opened: AtomicU64::new(0),
            edits: AtomicU64::new(0),
        });
        let mut obs: AXObserverRef = null();
        if unsafe { AXObserverCreate(pid, on_note, &mut obs) } != 0 || obs.is_null() {
            return None;
        }
        let app = app_element(pid);
        let refcon = &*state as *const State as *mut c_void;
        let mut ok = 0;
        for n in NOTIFS {
            if unsafe {
                AXObserverAddNotification(obs, app.0, CFString::new(n).as_concrete_TypeRef(), refcon)
            } == 0
            {
                ok += 1;
            }
        }
        if ok == 0 {
            unsafe { CFRelease(obs) };
            return None;
        }
        let src = unsafe { CFRunLoopSource::wrap_under_get_rule(AXObserverGetRunLoopSource(obs)) };
        CFRunLoop::get_current().add_source(&src, unsafe { kCFRunLoopDefaultMode });
        Some(Observer {
            obs,
            source: Some(src),
            state,
        })
    }

    pub fn events(&self) -> u64 {
        self.state.count.load(Ordering::SeqCst)
    }

    pub fn edits(&self) -> u64 {
        self.state.edits.load(Ordering::SeqCst)
    }

    /// Pump the run loop for up to `d`.
    pub fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            CFRunLoop::run_in_mode(
                unsafe { kCFRunLoopDefaultMode },
                Duration::from_millis(5).min(end - Instant::now()),
                false,
            );
        }
    }

    /// Wait until quiet. Measured from `since` (usually just before the action).
    pub fn settle(&self, since: Instant, s: Settle) -> SettleResult {
        let quiet = Duration::from_millis(s.quiet_ms);
        let min = Duration::from_millis(s.min_ms);
        let cap = Duration::from_millis(s.cap_ms.max(s.min_ms));
        let base = self.events();
        loop {
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, Duration::from_millis(5), false);
            let el = since.elapsed();
            let last_ns = self.state.last_ns.load(Ordering::SeqCst);
            let last_at = if last_ns == 0 {
                None
            } else {
                Some(self.state.start + Duration::from_nanos(last_ns))
            };
            let quiet_for = match last_at {
                Some(t) if t > since => t.elapsed(),
                _ => el,
            };
            if el >= min && quiet_for >= quiet {
                return SettleResult {
                    waited_ms: el.as_millis() as u64,
                    events: self.events() - base,
                    capped: false,
                };
            }
            if el >= cap {
                return SettleResult {
                    waited_ms: el.as_millis() as u64,
                    events: self.events() - base,
                    capped: true,
                };
            }
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(src) = self.source.take() {
            CFRunLoop::get_current().remove_source(&src, unsafe { kCFRunLoopDefaultMode });
        }
        if !self.obs.is_null() {
            unsafe { CFRelease(self.obs) };
        }
    }
}

/// Settle without an action (state reads): observe, then wait for quiet.
pub fn settle_now(pid: i32, s: Settle) -> SettleResult {
    match Observer::new(pid) {
        Some(o) => o.settle(Instant::now(), s),
        None => {
            std::thread::sleep(Duration::from_millis(s.min_ms));
            SettleResult {
                waited_ms: s.min_ms,
                events: 0,
                capped: false,
            }
        }
    }
}
