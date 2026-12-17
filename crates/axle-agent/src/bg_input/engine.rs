//! `BgPostEngine`: background mouse and keyboard event posting.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axle_core::input::{point_in_window, system_chord};
use axle_proto::Button;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint as CgPoint;
use foreign_types::ForeignType;

use super::key_scope::{
    global_key_scope, global_lease_registry, ActivationBackend, ActivationLease,
    AppKitActivationBackend, KeyScopeCoordinator, KeyScopeMode, KeyScopeOps, LeaseRegistry,
    SkyLightKeyScopeOps, WindowKeyScope,
};
use super::skylight::{AuthOutcome, EventAuthenticator, SkyLightAuthenticator, SkyLightSymbols};
use super::BgInputError;
use crate::input::{self, FLAG_CMD, FLAG_CTRL, FLAG_OPT, FLAG_SHIFT};

// ---------- BgPostEngine ----------

/// Target window geometry for background event delivery.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BgTarget {
    pub pid: i32,
    pub window_id: u32,
    /// Window top-left origin in global screen points (Quartz/AX coordinate space).
    pub win_origin: (f64, f64),
    /// Window dimensions in points.
    pub win_size: (f64, f64),
}

impl BgTarget {
    pub fn global_point(&self, wx: f64, wy: f64) -> (f64, f64) {
        (self.win_origin.0 + wx, self.win_origin.1 + wy)
    }
}

/// Summary returned by a successful background post.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgPostReport {
    pub transport: &'static str,
    pub key_scope: KeyScopeMode,
    pub auth: AuthOutcome,
    pub events_posted: usize,
}

/// Low-level event posting sink used by [`BgPostEngine`], mocked cleanly in unit tests so
/// `cargo test` never posts live OS events.
pub trait BgEventSink: Send + Sync {
    fn can_post_mouse(&self) -> bool;
    fn can_post_keyboard(&self) -> bool;
    /// True when low-level mouse background symbols are resolved (independent of default-false
    /// `AXLE_BG_POINTER` gate, used when `PointerRoute::SignedBgPost` was explicitly selected).
    #[allow(dead_code)]
    fn has_mouse_symbols(&self) -> bool {
        self.can_post_mouse()
    }

    #[allow(clippy::too_many_arguments)]
    fn post_mouse(
        &self,
        pid: i32,
        window_id: u32,
        ty: CGEventType,
        button: CGMouseButton,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        flags: u64,
        click_state: i64,
        event_number: i64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    #[allow(clippy::too_many_arguments)]
    fn post_scroll(
        &self,
        pid: i32,
        window_id: u32,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        dy: i32,
        dx: i32,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    fn post_key(
        &self,
        pid: i32,
        window_id: u32,
        code: u16,
        down: bool,
        flags: u64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;

    fn post_unicode(
        &self,
        pid: i32,
        window_id: u32,
        ch: char,
        down: bool,
    ) -> Result<(&'static str, AuthOutcome), BgInputError>;
}

/// Production macOS event sink backed by [`SkyLightSymbols`] + [`SkyLightAuthenticator`].
pub struct MacOsEventSink {
    symbols: &'static SkyLightSymbols,
    auth: SkyLightAuthenticator,
}

impl MacOsEventSink {
    pub fn system() -> Self {
        let symbols = SkyLightSymbols::load();
        Self {
            symbols,
            auth: SkyLightAuthenticator::from_symbols(symbols),
        }
    }

    fn event_source() -> Result<CGEventSource, BgInputError> {
        CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| BgInputError::DeliveryFailed("failed to create Private CGEventSource".into()))
    }

    fn stamp_window_fields(
        &self,
        e: &CGEvent,
        pid: i32,
        window_id: u32,
        local_pt: (f64, f64),
    ) -> Result<AuthOutcome, BgInputError> {
        let ptr = e.as_ptr() as *mut c_void;
        self.symbols.set_window_location(ptr, local_pt)?;
        e.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
            window_id as i64,
        );
        e.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            window_id as i64,
        );
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        Ok(self.auth.authenticate(ptr, pid, window_id))
    }
}

impl BgEventSink for MacOsEventSink {
    fn can_post_mouse(&self) -> bool {
        self.symbols.can_bg_mouse()
    }

    fn can_post_keyboard(&self) -> bool {
        self.symbols.can_bg_keyboard()
    }

    fn has_mouse_symbols(&self) -> bool {
        self.symbols.has_mouse_symbols()
    }

    fn post_mouse(
        &self,
        pid: i32,
        window_id: u32,
        ty: CGEventType,
        button: CGMouseButton,
        global_pt: (f64, f64),
        local_pt: (f64, f64),
        flags: u64,
        click_state: i64,
        event_number: i64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_mouse_event(src, ty, CgPoint::new(global_pt.0, global_pt.1), button)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_mouse_event failed".into()))?;
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        if click_state > 0 {
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
        }
        if event_number > 0 {
            e.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, event_number);
        }
        let auth = self.stamp_window_fields(&e, pid, window_id, local_pt)?;
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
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
        let src = Self::event_source()?;
        let e = CGEvent::new_scroll_event(src, ScrollEventUnit::PIXEL, 2, dy, dx, 0)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_scroll_event failed".into()))?;
        e.set_location(CgPoint::new(global_pt.0, global_pt.1));
        let auth = self.stamp_window_fields(&e, pid, window_id, local_pt)?;
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }

    fn post_key(
        &self,
        pid: i32,
        window_id: u32,
        code: u16,
        down: bool,
        flags: u64,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_keyboard_event(src, code, down)
            .map_err(|_| BgInputError::DeliveryFailed("CGEvent::new_keyboard_event failed".into()))?;
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        let auth = self.auth.authenticate(e.as_ptr() as *mut c_void, pid, window_id);
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }

    fn post_unicode(
        &self,
        pid: i32,
        window_id: u32,
        ch: char,
        down: bool,
    ) -> Result<(&'static str, AuthOutcome), BgInputError> {
        let src = Self::event_source()?;
        let e = CGEvent::new_keyboard_event(src, 0, down).map_err(|_| {
            BgInputError::DeliveryFailed("CGEvent::new_keyboard_event(unicode) failed".into())
        })?;
        let mut buf = [0u16; 2];
        e.set_string_from_utf16_unchecked(ch.encode_utf16(&mut buf));
        e.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, pid as i64);
        let auth = self.auth.authenticate(e.as_ptr() as *mut c_void, pid, window_id);
        crate::stop::tag_axle_event(&e);
        let transport = self.symbols.post_to_pid(pid, e.as_ptr() as *mut c_void)?;
        Ok((transport, auth))
    }
}

fn button_types(b: Button, down: bool) -> (CGEventType, CGMouseButton) {
    match (b, down) {
        (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
    }
}

fn mod_flag_for_code(code: u16) -> u64 {
    match code {
        55 => FLAG_CMD,
        56 => FLAG_SHIFT,
        58 => FLAG_OPT,
        59 => FLAG_CTRL,
        _ => 0,
    }
}

/// High-level macOS background input engine (`SLEventPostToPid` + `CGEventSetWindowLocation`
/// + `SLSEventAuthenticationMessage` + `WindowKeyScope` + `ActivationLease::suppress_for_background`).
pub struct BgPostEngine<S = MacOsEventSink, K = SkyLightKeyScopeOps, A = AppKitActivationBackend>
where
    S: BgEventSink,
    K: KeyScopeOps,
    A: ActivationBackend,
{
    pub(super) sink: S,
    pub(super) key_ops: K,
    pub(super) activation: A,
    key_coord: Arc<KeyScopeCoordinator>,
    lease_registry: Arc<LeaseRegistry>,
    own_pid: i32,
    next_event_num: AtomicI64,
    stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
}

static SYSTEM_ENGINE: OnceLock<
    BgPostEngine<MacOsEventSink, SkyLightKeyScopeOps, AppKitActivationBackend>,
> = OnceLock::new();

impl BgPostEngine<MacOsEventSink, SkyLightKeyScopeOps, AppKitActivationBackend> {
    /// Process-wide macOS background post engine sharing the global key-scope and activation
    /// lease coordinators so foreground and background operations serialize cleanly.
    pub fn system() -> &'static Self {
        SYSTEM_ENGINE.get_or_init(|| Self {
            sink: MacOsEventSink::system(),
            key_ops: SkyLightKeyScopeOps::system(),
            activation: AppKitActivationBackend,
            key_coord: global_key_scope().clone(),
            lease_registry: global_lease_registry().clone(),
            own_pid: std::process::id() as i32,
            next_event_num: AtomicI64::new(1),
            stopped_fn: Arc::new(crate::stop::stopped),
            sleep_fn: Arc::new(crate::stop::sleep),
        })
    }
}

impl<S: BgEventSink, K: KeyScopeOps, A: ActivationBackend> BgPostEngine<S, K, A> {
    #[cfg(test)]
    pub fn with_backends(
        sink: S,
        key_ops: K,
        activation: A,
        own_pid: i32,
        stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
        sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
    ) -> Self {
        Self::with_backends_and_registry(
            sink,
            key_ops,
            activation,
            Arc::new(LeaseRegistry::new()),
            own_pid,
            stopped_fn,
            sleep_fn,
        )
    }

    #[cfg(test)]
    pub fn with_backends_and_registry(
        sink: S,
        key_ops: K,
        activation: A,
        lease_registry: Arc<LeaseRegistry>,
        own_pid: i32,
        stopped_fn: Arc<dyn Fn() -> bool + Send + Sync>,
        sleep_fn: Arc<dyn Fn(Duration) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            sink,
            key_ops,
            activation,
            key_coord: Arc::new(KeyScopeCoordinator::new()),
            lease_registry,
            own_pid,
            next_event_num: AtomicI64::new(1),
            stopped_fn,
            sleep_fn,
        }
    }

    #[allow(dead_code)]
    pub fn is_bg_mouse_available(&self) -> bool {
        self.sink.can_post_mouse()
    }

    pub fn is_bg_keyboard_available(&self) -> bool {
        self.sink.can_post_keyboard()
    }

    fn stopped(&self) -> bool {
        (self.stopped_fn)()
    }

    fn sleep_stoppable(&self, d: Duration) -> bool {
        if d.is_zero() {
            return !self.stopped();
        }
        (self.sleep_fn)(d)
    }

    fn next_event_number(&self) -> i64 {
        self.next_event_num.fetch_add(1, Ordering::Relaxed)
    }

    fn validate_target(&self, target: BgTarget, need_window: bool) -> Result<(), BgInputError> {
        if target.pid <= 0 {
            return Err(BgInputError::InvalidTarget(format!(
                "invalid target pid {}",
                target.pid
            )));
        }
        if target.pid == self.own_pid {
            return Err(BgInputError::Refused(
                "refused: axle never injects input into its own process".into(),
            ));
        }
        if need_window && target.window_id == 0 {
            return Err(BgInputError::InvalidTarget(
                "background pointer input requires a valid CGWindowID".into(),
            ));
        }
        Ok(())
    }

    fn validate_local_point(target: BgTarget, wx: f64, wy: f64) -> Result<(), BgInputError> {
        if !point_in_window(wx, wy, target.win_size.0, target.win_size.1) {
            return Err(BgInputError::InvalidInput(format!(
                "point {wx:.1},{wy:.1} is outside window {} ({:.0}x{:.0})",
                target.window_id, target.win_size.0, target.win_size.1
            )));
        }
        Ok(())
    }

    fn post_modifiers(&self, target: BgTarget, flags: u64, down: bool) -> Result<usize, BgInputError> {
        let order: &[(u64, u16)] = if down {
            &[(FLAG_CMD, 55), (FLAG_SHIFT, 56), (FLAG_OPT, 58), (FLAG_CTRL, 59)]
        } else {
            &[(FLAG_CTRL, 59), (FLAG_OPT, 58), (FLAG_SHIFT, 56), (FLAG_CMD, 55)]
        };
        let mut held = if down { 0u64 } else { flags };
        let mut count = 0;
        for &(bit, code) in order {
            if flags & bit != 0 {
                if down {
                    held |= bit;
                } else {
                    held &= !bit;
                }
                self.sink
                    .post_key(target.pid, target.window_id, code, down, held)?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// Post a background mouse-move at window-local `(wx, wy)`.
    #[allow(dead_code)]
    pub fn move_mouse(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        flags: u64,
    ) -> Result<BgPostReport, BgInputError> {
        if !self.sink.can_post_mouse() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }
        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );
        let (transport, auth) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(wx, wy),
            (wx, wy),
            flags,
            0,
            0,
        )?;
        Ok(BgPostReport {
            transport,
            key_scope: scope.mode(),
            auth,
            events_posted: 1,
        })
    }

    /// Post a single non-activating `MouseMoved` at window-local `(1.0, 1.0)` without entering a
    /// key-window scope or activation lease. Used to nudge an occluded Chromium/Electron
    /// compositor awake before capture without clicking or stealing focus.
    pub fn wake_compositor(&self, target: BgTarget) -> Result<BgPostReport, BgInputError> {
        if !self.sink.can_post_mouse() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        let local = (1.0, 1.0);
        Self::validate_local_point(target, local.0, local.1)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }
        let (transport, auth) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(local.0, local.1),
            local,
            0,
            0,
            0,
        )?;
        Ok(BgPostReport {
            transport,
            key_scope: KeyScopeMode::NoOp,
            auth,
            events_posted: 1,
        })
    }

    /// Post a background click (hover -> down -> hold -> up, repeated `count` times) at
    /// window-local `(wx, wy)`.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn click(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.click_inner(target, wx, wy, button, count, flags, hold_ms, true)
    }

    /// Post a Spike S9b signed background click when `PointerRoute::SignedBgPost` was explicitly
    /// selected by [`decide_system_pointer_route`] (checks mouse symbols without requiring the
    /// legacy `AXLE_BG_POINTER` env var).
    #[allow(clippy::too_many_arguments)]
    pub fn click_signed(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.click_inner(target, wx, wy, button, count, flags, hold_ms, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn click_inner(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut events = 0usize;
        let mut last_transport = "SLEventPostToPid";
        let mut last_auth = AuthOutcome::DelegatedToWindowServer;
        let mut mods_held = false;
        let mut first_err: Option<BgInputError> = None;

        if flags != 0 {
            match self.post_modifiers(target, flags, true) {
                Ok(n) => {
                    events += n;
                    mods_held = true;
                }
                Err(e) => {
                    let _ = self.post_modifiers(target, flags, false);
                    return Err(e);
                }
            }
        }

        // Two hover moves before pressing (3D viewports & custom widgets track mouse-move).
        for dx in [-2.0f64, 0.0] {
            let hx = (wx + dx).clamp(0.0, (target.win_size.0 - 1.0).max(0.0));
            match self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::MouseMoved,
                CGMouseButton::Left,
                target.global_point(hx, wy),
                (hx, wy),
                flags,
                0,
                0,
            ) {
                Ok((tr, au)) => {
                    last_transport = tr;
                    last_auth = au;
                    events += 1;
                }
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
            }
            if !self.sleep_stoppable(Duration::from_millis(12)) {
                first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
        }

        let (down_ty, cg_btn) = button_types(button, true);
        let (up_ty, _) = button_types(button, false);
        let clicks = count.clamp(1, 3);

        if first_err.is_none() {
            for k in 1..=clicks {
                if self.stopped() {
                    first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                    break;
                }
                let ev_num = self.next_event_number();
                if let Err(e) = self.sink.post_mouse(
                    target.pid,
                    target.window_id,
                    down_ty,
                    cg_btn,
                    target.global_point(wx, wy),
                    (wx, wy),
                    flags,
                    k as i64,
                    ev_num,
                ) {
                    first_err = Some(e);
                    break;
                }
                events += 1;

                // Button MUST always come back up even if STOP fires during hold_ms.
                let stopped_during_hold =
                    !self.sleep_stoppable(Duration::from_millis(hold_ms.clamp(15, 5000)));

                match self.sink.post_mouse(
                    target.pid,
                    target.window_id,
                    up_ty,
                    cg_btn,
                    target.global_point(wx, wy),
                    (wx, wy),
                    flags,
                    k as i64,
                    ev_num,
                ) {
                    Ok((tr, au)) => {
                        last_transport = tr;
                        last_auth = au;
                        events += 1;
                    }
                    Err(e) => {
                        first_err = Some(e);
                        break;
                    }
                }

                if stopped_during_hold {
                    first_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                    break;
                }
                if k < clicks {
                    let _ = self.sleep_stoppable(Duration::from_millis(20));
                }
            }
        }

        if mods_held {
            let _ = self.post_modifiers(target, flags, false);
            events += flags.count_ones() as usize;
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post a background drag along `local_pts` (all points inside `target`). On `STOP`,
    /// drags back to the starting point before releasing so nothing drops unexpectedly.
    #[allow(dead_code)]
    pub fn drag(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.drag_inner(target, local_pts, flags, duration_ms, true)
    }

    /// Spike S9b signed background drag when `PointerRoute::SignedBgPost` was explicitly selected.
    pub fn drag_signed(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
    ) -> Result<BgPostReport, BgInputError> {
        self.drag_inner(target, local_pts, flags, duration_ms, false)
    }

    fn drag_inner(
        &self,
        target: BgTarget,
        local_pts: &[(f64, f64)],
        flags: u64,
        duration_ms: u64,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        if local_pts.len() < 2 {
            return Err(BgInputError::InvalidInput(
                "a drag path needs at least two points".into(),
            ));
        }
        self.validate_target(target, true)?;
        for &(wx, wy) in local_pts {
            Self::validate_local_point(target, wx, wy)?;
        }
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let first = local_pts[0];
        let last = *local_pts.last().unwrap();
        let ev_num = self.next_event_number();
        let mut events = 0usize;
        let mut mods_held = false;

        if flags != 0 {
            match self.post_modifiers(target, flags, true) {
                Ok(n) => {
                    events += n;
                    mods_held = true;
                }
                Err(e) => {
                    let _ = self.post_modifiers(target, flags, false);
                    return Err(e);
                }
            }
        }

        // Hover at start, then press left button.
        if let Err(e) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(first.0, first.1),
            first,
            flags,
            0,
            0,
        ) {
            if mods_held {
                let _ = self.post_modifiers(target, flags, false);
            }
            return Err(e);
        }
        events += 1;

        let (mut last_transport, mut last_auth) = match self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::LeftMouseDown,
            CGMouseButton::Left,
            target.global_point(first.0, first.1),
            first,
            flags,
            1,
            ev_num,
        ) {
            Ok(pair) => pair,
            Err(e) => {
                if mods_held {
                    let _ = self.post_modifiers(target, flags, false);
                }
                return Err(e);
            }
        };
        events += 1;

        // Interpolate ~8 pt steps across the path.
        let mut samples = Vec::new();
        for w in local_pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let n = (((b.0 - a.0).hypot(b.1 - a.1)) / 8.0).ceil().max(1.0) as usize;
            for i in 1..=n {
                let t = i as f64 / n as f64;
                samples.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
            }
        }
        let per = Duration::from_millis((duration_ms / samples.len().max(1) as u64).clamp(4, 40));
        let mut abort_err: Option<BgInputError> = None;

        for &pt in &samples {
            if self.stopped() {
                abort_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
            match self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::LeftMouseDragged,
                CGMouseButton::Left,
                target.global_point(pt.0, pt.1),
                pt,
                flags,
                1,
                ev_num,
            ) {
                Ok((tr, au)) => {
                    last_transport = tr;
                    last_auth = au;
                    events += 1;
                }
                Err(e) => {
                    abort_err = Some(e);
                    break;
                }
            }
            if !self.sleep_stoppable(per) {
                abort_err = Some(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
                break;
            }
        }

        // On STOP or mid-drag error, drag back to start and always release the mouse button.
        let end = if abort_err.is_some() {
            let _ = self.sink.post_mouse(
                target.pid,
                target.window_id,
                CGEventType::LeftMouseDragged,
                CGMouseButton::Left,
                target.global_point(first.0, first.1),
                first,
                flags,
                1,
                ev_num,
            );
            events += 1;
            first
        } else {
            last
        };

        let _ = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
            target.global_point(end.0, end.1),
            end,
            flags,
            1,
            ev_num,
        );
        events += 1;

        if mods_held {
            let _ = self.post_modifiers(target, flags, false);
            events += flags.count_ones() as usize;
        }
        if let Some(e) = abort_err {
            return Err(e);
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post background scroll-wheel events in ≤60 px chunks at window-local `(wx, wy)`.
    #[allow(dead_code)]
    pub fn scroll(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
    ) -> Result<BgPostReport, BgInputError> {
        self.scroll_inner(target, wx, wy, dy, dx, true)
    }

    /// Spike S9b signed background scroll when `PointerRoute::SignedBgPost` was explicitly selected.
    pub fn scroll_signed(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
    ) -> Result<BgPostReport, BgInputError> {
        self.scroll_inner(target, wx, wy, dy, dx, false)
    }

    fn scroll_inner(
        &self,
        target: BgTarget,
        wx: f64,
        wy: f64,
        dy: i32,
        dx: i32,
        require_opt_in: bool,
    ) -> Result<BgPostReport, BgInputError> {
        let ok = if require_opt_in {
            self.sink.can_post_mouse()
        } else {
            self.sink.has_mouse_symbols()
        };
        if !ok {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid+CGEventSetWindowLocation",
            });
        }
        self.validate_target(target, true)?;
        Self::validate_local_point(target, wx, wy)?;
        if self.stopped() {
            return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let (mut ry, mut rx) = (dy, dx);
        let mut events = 0usize;

        // Hover at the scroll point first so scroll views identify the target pane.
        let (mut last_transport, mut last_auth) = self.sink.post_mouse(
            target.pid,
            target.window_id,
            CGEventType::MouseMoved,
            CGMouseButton::Left,
            target.global_point(wx, wy),
            (wx, wy),
            0,
            0,
            0,
        )?;
        events += 1;

        while ry != 0 || rx != 0 {
            if self.stopped() {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
            let sy = ry.clamp(-60, 60);
            let sx = rx.clamp(-60, 60);
            let (tr, au) = self.sink.post_scroll(
                target.pid,
                target.window_id,
                target.global_point(wx, wy),
                (wx, wy),
                sy,
                sx,
            )?;
            last_transport = tr;
            last_auth = au;
            events += 1;
            ry -= sy;
            rx -= sx;
            if (ry != 0 || rx != 0) && !self.sleep_stoppable(Duration::from_millis(10)) {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Post a keyboard chord in the background via `SLEventPostToPid` + `WindowKeyScope`.
    /// Enforces `axle_core::input::system_chord` before posting any event.
    pub fn key_chord(
        &self,
        target: BgTarget,
        chord: &str,
        repeat: u32,
    ) -> Result<BgPostReport, BgInputError> {
        if !self.sink.can_post_keyboard() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid/CGEventPostToPid",
            });
        }
        self.validate_target(target, false)?;
        let (flags, code, mods) = input::parse_chord(chord).map_err(BgInputError::InvalidInput)?;
        if let Some(why) = system_chord(input::mods_of(flags), code) {
            return Err(BgInputError::Refused(format!(
                "refused: {chord} {why} (a system shortcut)"
            )));
        }

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut events = 0usize;
        let mut last_transport = "SLEventPostToPid";
        let mut last_auth = AuthOutcome::DelegatedToWindowServer;

        for _ in 0..repeat.clamp(1, 100) {
            if self.stopped() {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
            let mut held = 0u64;
            let mut pushed_mods: Vec<u16> = Vec::with_capacity(mods.len());
            let mut step_err: Option<BgInputError> = None;
            for &m in &mods {
                held |= mod_flag_for_code(m);
                match self.sink.post_key(target.pid, target.window_id, m, true, held) {
                    Ok(_) => {
                        pushed_mods.push(m);
                        events += 1;
                    }
                    Err(e) => {
                        step_err = Some(e);
                        break;
                    }
                }
            }
            if step_err.is_none() {
                if let Err(e) = self
                    .sink
                    .post_key(target.pid, target.window_id, code, true, flags)
                {
                    step_err = Some(e);
                } else {
                    events += 1;
                    let _ = self.sleep_stoppable(Duration::from_millis(4));
                    match self
                        .sink
                        .post_key(target.pid, target.window_id, code, false, flags)
                    {
                        Ok((tr, au)) => {
                            last_transport = tr;
                            last_auth = au;
                            events += 1;
                        }
                        Err(e) => {
                            step_err = Some(e);
                        }
                    }
                }
            }
            for &m in pushed_mods.iter().rev() {
                held &= !mod_flag_for_code(m);
                let _ = self.sink.post_key(target.pid, target.window_id, m, false, held);
                events += 1;
            }
            if let Some(e) = step_err {
                return Err(e);
            }
            if !self.sleep_stoppable(Duration::from_millis(12)) {
                return Err(BgInputError::Stopped(crate::stop::STOPPED_MSG.into()));
            }
        }
        Ok(BgPostReport {
            transport: last_transport,
            key_scope: scope.mode(),
            auth: last_auth,
            events_posted: events,
        })
    }

    /// Type Unicode text in the background via `SLEventPostToPid` + `WindowKeyScope`.
    /// Returns the number of characters typed (fewer if stopped mid-string).
    pub fn type_text(&self, target: BgTarget, text: &str) -> Result<usize, BgInputError> {
        if !self.sink.can_post_keyboard() {
            return Err(BgInputError::SymbolsUnavailable {
                missing: "SLEventPostToPid/CGEventPostToPid",
            });
        }
        self.validate_target(target, false)?;

        let _lease =
            ActivationLease::suppress_for_background(target.pid, &self.lease_registry, &self.activation);
        let _scope = WindowKeyScope::enter_with_coordinator(
            target.pid,
            target.window_id,
            &self.key_ops,
            &self.key_coord,
        );

        let mut typed = 0usize;
        for ch in text.chars() {
            if self.stopped() {
                return Ok(typed);
            }
            match ch {
                '\n' | '\r' => {
                    self.sink.post_key(target.pid, target.window_id, 36, true, 0)?;
                    self.sink.post_key(target.pid, target.window_id, 36, false, 0)?;
                }
                '\t' => {
                    self.sink.post_key(target.pid, target.window_id, 48, true, 0)?;
                    self.sink.post_key(target.pid, target.window_id, 48, false, 0)?;
                }
                _ => {
                    self.sink.post_unicode(target.pid, target.window_id, ch, true)?;
                    self.sink.post_unicode(target.pid, target.window_id, ch, false)?;
                }
            }
            typed += 1;
            let _ = self.sleep_stoppable(Duration::from_millis(6));
        }
        Ok(typed)
    }
}
