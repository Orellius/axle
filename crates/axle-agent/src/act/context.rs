//! Per-batch execution context, foreground lease, and background input helpers.

use std::time::{Duration, Instant};

use axle_core::execution::{
    check_native_effect, BackgroundBackend, ExecutionPolicy, ExecutionPolicyLock, ExecutionState,
    ExecutionStateMachine, NativeEffect,
};
use axle_core::input::{point_in_window, IdleDecision, InputPolicy, PointerRoute};
use axle_core::prefs::UseMode;
use axle_proto::{codes, AppInfo, Settle, SettleResult};
use serde_json::json;

use crate::ax::{self, Ax, Walk, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES};
use crate::bg_input::{self, BgInputError, BgTarget};
use crate::input::{self, Foreground};
use crate::observe::Observer;
use crate::stop;

use super::{bg_err_to_fail, fail, fail_data, ActResult};

pub(super) struct BatchContext {
    pub(super) info: AppInfo,
    pub(super) ae: Ax,
    pub(super) win: Ax,
    pub(super) fg: Option<Foreground>,
    pub(super) obs: Option<Observer>,
    /// What a text target matched at this step (for the step's note).
    pub(super) notes: std::cell::RefCell<Vec<String>>,
    /// Immutable execution policy locked at batch entry; cannot be upgraded mid-batch.
    pub(super) policy_lock: ExecutionPolicyLock,
    /// Explicit batch lifecycle state machine, decoupled from `ExecutionPolicy`.
    pub(super) exec_state: ExecutionStateMachine,
    /// Explicit opt-in flag for `BackgroundBackend::ExperimentalSkyLight`.
    pub(super) experimental_skylight: bool,
}

impl BatchContext {
    pub(super) fn pid(&self) -> i32 {
        self.info.pid
    }

    pub(super) fn origin(&self) -> (f64, f64) {
        ax::screen_frame(self.win.0).map_or((0.0, 0.0), |r| (r.x, r.y))
    }

    pub(super) fn global(&self, x: f64, y: f64) -> (f64, f64) {
        let o = self.origin();
        (o.0 + x, o.1 + y)
    }

    pub(super) fn fresh(&self) -> ActResult<Walk> {
        if !ax::alive(self.win.0) {
            return Err(fail(codes::WINDOW_GONE, "the window closed during the batch"));
        }
        Ok(ax::walk(
            &self.ae,
            &self.win,
            DEFAULT_MAX_NODES,
            DEFAULT_MAX_DEPTH,
        ))
    }

    pub(super) fn bg_target(&self) -> Option<BgTarget> {
        let wid = ax::window_id(&self.win);
        let f = ax::screen_frame(self.win.0)?;
        if wid == 0 || f.is_empty() {
            return None;
        }
        Some(BgTarget {
            pid: self.pid(),
            window_id: wid,
            win_origin: (f.x, f.y),
            win_size: (f.w, f.h),
        })
    }

    pub(super) fn bg_target_containing(&self, wx: f64, wy: f64) -> Option<BgTarget> {
        let tgt = self.bg_target()?;
        point_in_window(wx, wy, tgt.win_size.0, tgt.win_size.1).then_some(tgt)
    }

    pub(super) fn has_foreground(&self) -> bool {
        self.fg.as_ref().is_some_and(Foreground::is_active)
    }

    /// Release a transient foreground lease (one not explicitly pinned via `keep_front` / `raise`)
    /// so waits, settles, and post-batch snapshots never hold the user's focus or physical cursor.
    pub(super) fn release_transient_foreground(&mut self) {
        if self.fg.as_ref().is_some_and(|fg| !fg.keep_front) {
            drop(self.fg.take());
        }
    }

    pub(super) fn use_mode(&self) -> UseMode {
        crate::prefs::use_mode()
    }

    pub(super) fn policy(&self) -> ExecutionPolicy {
        self.policy_lock.policy()
    }

    pub(super) fn allows_experimental_skylight(&self) -> bool {
        BackgroundBackend::ExperimentalSkyLight.is_allowed(self.policy(), self.experimental_skylight)
    }

    pub(super) fn require_effect(&self, effect: NativeEffect) -> ActResult<()> {
        check_native_effect(self.policy(), effect, self.experimental_skylight).map_err(|denied| {
            fail_data(
                codes::POLICY,
                denied.to_string(),
                json!({
                    "reason": "native_effect_denied",
                    "policy": self.policy().as_str(),
                    "effect": effect.as_str(),
                }),
            )
        })
    }

    /// Check hardware HID modifier keys and mouse buttons before modifier-sensitive background
    /// actions. Returns `physical_modifier_conflict` without ever posting a global key-up.
    pub(super) fn check_physical_modifiers(&self) -> ActResult<()> {
        axle_core::input::check_physical_modifier_conflict(input::physical_input_state())
            .map_err(|c| bg_err_to_fail(BgInputError::PhysicalModifierConflict(c)))
    }

    pub(super) fn idle_guard_for(&self, explicit_foreground: bool) -> bg_input::UserIdleGuard {
        if self.has_foreground() {
            bg_input::UserIdleGuard::bypassed()
        } else {
            bg_input::UserIdleGuard::from_env_for_mode(self.use_mode(), explicit_foreground)
        }
    }

    pub(super) fn input_policy(
        &self,
        force_foreground: bool,
        explicit_foreground: bool,
        bg_mouse_eligible: bool,
    ) -> InputPolicy {
        let mode = self.use_mode();
        let idle = self.idle_guard_for(explicit_foreground).check();
        let smart_pref = self.allows_experimental_skylight() && crate::prefs::smart_bg_pointer();
        let bg_ok = bg_mouse_eligible
            && smart_pref
            && bg_input::bg_pointer_active(smart_pref)
            && self.bg_target().is_some_and(|tgt| {
                bg_input::decide_system_pointer_route(
                    smart_pref,
                    mode,
                    force_foreground || self.has_foreground(),
                    0,
                    tgt.window_id,
                ) != PointerRoute::ForegroundLease
            });
        effective_input_policy(mode, force_foreground, self.has_foreground(), bg_ok, idle)
    }

    pub(super) fn foreground_with(&mut self, explicit: bool) -> ActResult<&mut Foreground> {
        self.require_effect(NativeEffect::ForegroundLease)?;
        self.require_effect(NativeEffect::AppActivate)?;
        self.exec_state
            .transition(ExecutionState::ForegroundAcquiring)
            .map_err(|e| fail(codes::POLICY, e.to_string()))?;
        let idle_guard = self.idle_guard_for(explicit);
        let win = self.win.clone();
        if !self.has_foreground() {
            let mut fg = Foreground::new(self.pid());
            fg.enter_guarded(&win, &idle_guard).map_err(bg_err_to_fail)?;
            self.fg = Some(fg);
        } else {
            self.fg
                .as_mut()
                .unwrap()
                .enter_guarded(&win, &idle_guard)
                .map_err(bg_err_to_fail)?;
        }
        let _ = self.exec_state.transition(ExecutionState::ForegroundExecuting);
        Ok(self.fg.as_mut().unwrap())
    }

    pub(super) fn foreground(&mut self) -> ActResult<&mut Foreground> {
        self.foreground_with(false)
    }

    pub(super) fn foreground_explicit(&mut self) -> ActResult<&mut Foreground> {
        self.foreground_with(true)
    }

    /// Run the observer's run loop for `d` whatever happens: for waits that guard correctness
    /// (the clipboard paste must not restore before the app has pasted).
    pub(super) fn pump_always(&self, d: Duration) {
        match &self.obs {
            Some(o) => o.pump(d),
            None => std::thread::sleep(d),
        }
    }

    /// Run the observer's run loop for `d`, in slices, so a stop ends it early.
    pub(super) fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while !stop::stopped() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let slice = left.min(Duration::from_millis(30));
            match &self.obs {
                Some(o) => o.pump(slice),
                None => std::thread::sleep(slice),
            }
        }
    }

    pub(super) fn settle(&self, since: Instant, s: Settle) -> SettleResult {
        match &self.obs {
            Some(o) => o.settle(since, s),
            None => {
                let left = Duration::from_millis(s.min_ms).saturating_sub(since.elapsed());
                std::thread::sleep(left);
                SettleResult {
                    waited_ms: since.elapsed().as_millis() as u64,
                    events: 0,
                    capped: false,
                }
            }
        }
    }

    /// Keys posted to the pid go to the app's key window: make ours main first. Setting
    /// AXMain does not activate the app. True when it reads back as main.
    pub(super) fn make_main(&self) -> bool {
        if ax::attr_bool(self.win.0, "AXMain") != Some(true) {
            ax::set_bool(self.win.0, "AXMain", true);
            std::thread::sleep(Duration::from_millis(30));
        }
        ax::attr_bool(self.win.0, "AXMain") == Some(true)
    }

    pub(super) fn front(&self) -> bool {
        ax::frontmost_pid() == self.pid()
    }

    /// Enter the foreground and check that the app's focused window is ours (at most 400 ms):
    /// a key, a menu item or a press that acts on the key window must not hit another document.
    pub(super) fn foreground_on_window(&mut self) -> ActResult<()> {
        self.foreground_on_window_with(false)
    }

    pub(super) fn foreground_on_window_with(&mut self, explicit: bool) -> ActResult<()> {
        self.require_effect(NativeEffect::AxRaise)?;
        self.foreground_with(explicit)?;
        let id = ax::window_id(&self.win);
        let t = Instant::now();
        loop {
            let fw = ax::attr_elem(self.ae.0, "AXFocusedWindow").map(|w| ax::window_id(&w));
            let wins: Vec<u32> = ax::children_of(self.ae.0, "AXWindows")
                .iter()
                .map(ax::window_id)
                .collect();
            if focused_window_ready(id, fw, &wins, t.elapsed().as_millis() as u64) {
                return Ok(());
            }
            if t.elapsed() > Duration::from_millis(400) {
                return Err(fail(codes::ACTION_FAILED, format!("brought the app to the front, but its focused window is {}, not this one ({id}); nothing was sent", fw.unwrap_or(0))));
            }
            ax::set_bool(self.win.0, "AXMain", true);
            ax::perform(&self.win, "AXRaise", None);
            self.pump_always(Duration::from_millis(30));
        }
    }

    /// Another standard window of the app is main and ours could not be made main: a menu item
    /// that acts on the main window (Save, Close, Bold) would act on that one.
    pub(super) fn other_main(&self) -> Option<(u32, String)> {
        if self.make_main()
            || ax::attr_str(self.win.0, "AXSubrole").as_deref() != Some("AXStandardWindow")
        {
            return None;
        }
        let m = ax::attr_elem(self.ae.0, "AXMainWindow")?;
        let id = ax::window_id(&m);
        (id != 0
            && id != ax::window_id(&self.win)
            && ax::attr_str(m.0, "AXSubrole").as_deref() == Some("AXStandardWindow"))
        .then(|| (id, ax::attr_str(m.0, "AXTitle").unwrap_or_default()))
    }
}

/// Pure mode-aware `InputPolicy` selection used by `BatchContext::input_policy`:
/// - `UseMode::Front`: brings target windows forward directly (`force_foreground = true`,
///   skipping experimental `BgPost`, with `IdleDecision::Bypassed`).
/// - `UseMode::Background`: preserves the S9 background-first policy (`AX -> BgPost -> idle-gated FG`).
pub(crate) fn effective_input_policy(
    use_mode: UseMode,
    force_foreground: bool,
    has_foreground: bool,
    bg_mouse_ok: bool,
    idle: IdleDecision,
) -> InputPolicy {
    if use_mode == UseMode::Front {
        InputPolicy::foreground_forced(IdleDecision::Bypassed)
    } else if force_foreground || has_foreground {
        InputPolicy::foreground_forced(idle)
    } else {
        InputPolicy::background_first(bg_mouse_ok, idle)
    }
}

/// Pure readiness check for `BatchContext::foreground_on_window_with`:
/// - `Some(target_id)` -> target window is key.
/// - `Some(other)` not in `app_window_ids` (e.g. an attached sheet) -> keys stay on our window.
/// - `None` or `Some(0)` -> right after activation on macOS 26, AppKit can transiently report no
///   focused window before the key window settles; keep raising for up to 200 ms, then allow (for
///   apps that never expose `AXFocusedWindow`).
/// - `Some(other)` in `app_window_ids` -> another window of the app is still focused; not ready.
pub(crate) fn focused_window_ready(
    target_id: u32,
    focused_win: Option<u32>,
    app_window_ids: &[u32],
    elapsed_ms: u64,
) -> bool {
    match focused_win {
        Some(fw) if fw == target_id => true,
        None | Some(0) => target_id == 0 || elapsed_ms >= 200,
        Some(fw) => !app_window_ids.contains(&fw),
    }
}
