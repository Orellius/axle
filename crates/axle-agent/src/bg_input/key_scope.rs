//! `WindowKeyScope`, `UserIdleGuard`, and RAII `ActivationLease`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::ThreadId;
use std::time::Instant;

use axle_core::input::{evaluate_idle, IdleDecision};
use axle_core::prefs::UseMode;

use super::route::parse_env_bool;
use super::skylight::{
    ProcessSerialNumber, SkyLightSymbols, SLPS_KIND_FOCUS_ENTER_1, SLPS_KIND_FOCUS_ENTER_2,
    SLPS_KIND_FOCUS_EXIT, SLPS_OFFSET_FLAGS, SLPS_OFFSET_KIND, SLPS_OFFSET_LEN, SLPS_OFFSET_MAGIC,
    SLPS_OFFSET_WINDOW_ID, SLPS_RECORD_LEN,
};
use super::BgInputError;
use crate::{input, logf};

/// Default minimum hardware HID idle time (seconds) before foreground fallback is allowed.
pub const DEFAULT_IDLE_THRESHOLD_SECS: f64 = 3.0;

/// `kCGEventSourceStateHIDSystemState`: hardware HID input only (unaffected by Axle's own
/// `CGEventSourceStateID::Private` synthetic events).
pub const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;

/// `kCGAnyInputEventType` (`~0u32`).
pub const K_CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

// ---------- WindowKeyScope (RAII key-window eligibility without global activation) ----------

/// Construct a 248-byte (`0xf8`) SkyLight `SLPSPostEventRecordTo` focus record targeting
/// `window_id` at byte offset `0x3c` (pattern established by `yabai` and `cua-driver`).
pub fn build_slps_key_record(window_id: u32, kind: u8) -> [u8; SLPS_RECORD_LEN] {
    let mut bytes = [0u8; SLPS_RECORD_LEN];
    bytes[SLPS_OFFSET_LEN] = SLPS_RECORD_LEN as u8;
    bytes[SLPS_OFFSET_KIND] = kind;
    bytes[SLPS_OFFSET_FLAGS..SLPS_OFFSET_FLAGS + 0x10].fill(0xff);
    bytes[SLPS_OFFSET_MAGIC] = 0x10;
    bytes[SLPS_OFFSET_WINDOW_ID..SLPS_OFFSET_WINDOW_ID + 4].copy_from_slice(&window_id.to_ne_bytes());
    bytes
}

/// How [`WindowKeyScope`] scoped the target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyScopeMode {
    /// Posted `0xf8` key-window packets directly to the target PSN via `SLPSPostEventRecordTo`
    /// without calling `SLPSSetFrontProcessWithOptions` (zero global focus steal).
    SkyLightPsn,
    /// `SLPSPostEventRecordTo` / `GetProcessForPID` unavailable; hinted via non-activating `AXMain`.
    AxMainFallback,
    /// Neither mechanism applied (e.g. `window_id == 0`).
    NoOp,
}

/// Backend operations for [`WindowKeyScope`], abstracted for headless unit tests.
pub trait KeyScopeOps: Send + Sync {
    fn resolve_psn(&self, pid: i32) -> Option<ProcessSerialNumber>;
    fn post_event_record(
        &self,
        psn: &ProcessSerialNumber,
        bytes: &[u8; SLPS_RECORD_LEN],
    ) -> Result<(), i32>;
    fn set_ax_main(&self, pid: i32, window_id: u32) -> bool;
}

/// Production macOS [`KeyScopeOps`] backed by dynamically resolved [`SkyLightSymbols`].
pub struct SkyLightKeyScopeOps {
    symbols: &'static SkyLightSymbols,
}

impl SkyLightKeyScopeOps {
    pub fn system() -> Self {
        Self {
            symbols: SkyLightSymbols::load(),
        }
    }
}

impl KeyScopeOps for SkyLightKeyScopeOps {
    fn resolve_psn(&self, pid: i32) -> Option<ProcessSerialNumber> {
        let f = self.symbols.get_process_for_pid?;
        let mut psn = ProcessSerialNumber::default();
        let err = unsafe { f(pid, &mut psn) };
        if err == 0 && (psn.high_long_of_psn != 0 || psn.low_long_of_psn != 0) {
            Some(psn)
        } else {
            None
        }
    }

    fn post_event_record(
        &self,
        psn: &ProcessSerialNumber,
        bytes: &[u8; SLPS_RECORD_LEN],
    ) -> Result<(), i32> {
        let Some(f) = self.symbols.slps_post_event_record_to else {
            return Err(-1);
        };
        let err = unsafe { f(psn as *const ProcessSerialNumber, bytes.as_ptr()) };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }

    fn set_ax_main(&self, pid: i32, window_id: u32) -> bool {
        if pid <= 0 || window_id == 0 {
            return false;
        }
        let app = crate::ax::app_element(pid);
        for w in crate::ax::children_of(app.0, "AXWindows") {
            if crate::ax::window_id(&w) == window_id {
                return crate::ax::set_bool(w.0, "AXMain", true) == 0;
            }
        }
        false
    }
}

/// Process-wide serializer for [`WindowKeyScope`] so concurrent threads never interleave key
/// records to the same process.
pub struct KeyScopeCoordinator {
    lock: Mutex<()>,
    active: AtomicUsize,
}

impl KeyScopeCoordinator {
    pub const fn new() -> Self {
        Self {
            lock: Mutex::new(()),
            active: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
}

static GLOBAL_KEY_SCOPE: OnceLock<Arc<KeyScopeCoordinator>> = OnceLock::new();

pub(super) fn global_key_scope() -> &'static Arc<KeyScopeCoordinator> {
    GLOBAL_KEY_SCOPE.get_or_init(|| Arc::new(KeyScopeCoordinator::new()))
}

/// RAII guard that makes `window_id` key/input-eligible inside `pid` without globally
/// activating the process, raising the window, or switching Spaces.
///
/// Restores state deterministically on `Drop` (including early `?`, `STOP`, or panic unwind).
pub struct WindowKeyScope<'a, O: KeyScopeOps = SkyLightKeyScopeOps> {
    window_id: u32,
    psn: Option<ProcessSerialNumber>,
    mode: KeyScopeMode,
    ops: &'a O,
    coord: &'a KeyScopeCoordinator,
    _guard: Option<MutexGuard<'a, ()>>,
    released: bool,
}

impl<'a, O: KeyScopeOps> WindowKeyScope<'a, O> {
    /// Enter a key-window scope using an explicit coordinator (or the global coordinator).
    pub fn enter_with_coordinator(
        pid: i32,
        window_id: u32,
        ops: &'a O,
        coord: &'a KeyScopeCoordinator,
    ) -> Self {
        let guard = match coord.lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        coord.active.fetch_add(1, Ordering::SeqCst);

        let mut psn_out = None;
        let mode = if pid <= 0 || window_id == 0 {
            KeyScopeMode::NoOp
        } else if let Some(psn) = ops.resolve_psn(pid) {
            let pkt1 = build_slps_key_record(window_id, SLPS_KIND_FOCUS_ENTER_1);
            let pkt2 = build_slps_key_record(window_id, SLPS_KIND_FOCUS_ENTER_2);
            if ops.post_event_record(&psn, &pkt1).is_ok() && ops.post_event_record(&psn, &pkt2).is_ok() {
                psn_out = Some(psn);
                KeyScopeMode::SkyLightPsn
            } else if ops.set_ax_main(pid, window_id) {
                KeyScopeMode::AxMainFallback
            } else {
                KeyScopeMode::NoOp
            }
        } else if ops.set_ax_main(pid, window_id) {
            KeyScopeMode::AxMainFallback
        } else {
            KeyScopeMode::NoOp
        };

        WindowKeyScope {
            window_id,
            psn: psn_out,
            mode,
            ops,
            coord,
            _guard: Some(guard),
            released: false,
        }
    }

    pub fn mode(&self) -> KeyScopeMode {
        self.mode
    }

    /// Explicitly release the scope (idempotent; also called automatically by [`Drop`]).
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if self.mode == KeyScopeMode::SkyLightPsn {
            if let Some(psn) = &self.psn {
                // Symmetric release packet: clears transient key-window override inside target.
                let release_pkt = build_slps_key_record(self.window_id, SLPS_KIND_FOCUS_EXIT);
                let _ = self.ops.post_event_record(psn, &release_pkt);
            }
        }
        self.coord.active.fetch_sub(1, Ordering::SeqCst);
        self._guard.take();
    }
}

impl<O: KeyScopeOps> Drop for WindowKeyScope<'_, O> {
    fn drop(&mut self) {
        self.release();
    }
}

// ---------- UserIdleGuard ----------

/// Abstraction over macOS HID idle-time reporting for deterministic unit testing.
pub trait IdleSource: Send + Sync {
    /// Seconds since the user's last physical HID event (keyboard/mouse/trackpad).
    fn hid_idle_secs(&self) -> f64;
}

/// Raw OS HID idle seconds from `CGEventSourceSecondsSinceLastEventType(HIDSystemState, ~0)`.
/// Returns `None` if the symbol is missing or returns a non-finite/negative reading.
pub fn raw_os_hid_idle_secs() -> Option<f64> {
    let f = SkyLightSymbols::load().cg_event_source_idle?;
    let secs = unsafe { f(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM, K_CG_ANY_INPUT_EVENT_TYPE) };
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

/// Real macOS [`IdleSource`] combining Axle's watermark-filtered event tap with
/// `CGEventSourceSecondsSinceLastEventType` so Axle's own synthetic events never poison idle time.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacOsIdleSource;

impl IdleSource for MacOsIdleSource {
    fn hid_idle_secs(&self) -> f64 {
        crate::stop::real_user_idle_secs(raw_os_hid_idle_secs())
    }
}

/// Strict idle-guard mode: `AXLE_IDLE_STRICT=1` enforces `UserIdleGuard` even on explicit
/// foreground requests (`raise`, `front: true`). Defaults to `false` (explicit caller-requested
/// foreground runs immediately; unrequested auto-fallback always checks real-user idle).
pub fn idle_strict_mode() -> bool {
    parse_env_bool(std::env::var("AXLE_IDLE_STRICT").ok().as_deref(), false)
}

/// Pure effective idle threshold for a foreground entry.
/// - Explicit foreground requests (`raise`, `front: true`) bypass the threshold (`0.0`) unless
///   `strict` (`AXLE_IDLE_STRICT=1`) is enabled.
/// - Automatic/unrequested foreground fallbacks always enforce `env_threshold`.
pub fn idle_guard_threshold(explicit_foreground: bool, strict: bool, env_threshold: f64) -> f64 {
    if explicit_foreground && !strict {
        0.0
    } else if env_threshold.is_finite() {
        env_threshold
    } else {
        DEFAULT_IDLE_THRESHOLD_SECS
    }
}

/// Pure effective idle threshold accounting for persistent user [`UseMode`]:
/// - [`UseMode::Front`]: the user explicitly opted into direct foreground interaction via Menu
///   Bar or `axle mode front`, so `UserIdleGuard` is bypassed (`0.0`) without refusing active
///   users (policy, secure fields, Esc kill switch, occlusion, and cursor/clipboard hygiene
///   remain enforced).
/// - [`UseMode::Background`]: default focus-preserving mode using [`idle_guard_threshold`].
pub fn idle_guard_threshold_for_mode(
    use_mode: UseMode,
    explicit_foreground: bool,
    strict: bool,
    env_threshold: f64,
) -> f64 {
    match use_mode {
        UseMode::Front => 0.0,
        UseMode::Background => idle_guard_threshold(explicit_foreground, strict, env_threshold),
    }
}

/// Guards any foreground fallback so Axle never steals focus while the user is actively
/// typing or moving the mouse.
pub struct UserIdleGuard<S: IdleSource = MacOsIdleSource> {
    source: S,
    threshold_secs: f64,
}

impl UserIdleGuard<MacOsIdleSource> {
    fn env_threshold_secs() -> f64 {
        std::env::var("AXLE_IDLE_THRESHOLD_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(DEFAULT_IDLE_THRESHOLD_SECS)
    }

    /// Construct a guard respecting persistent user [`UseMode`] (`Background` vs `Front`).
    pub fn from_env_for_mode(use_mode: UseMode, explicit_foreground: bool) -> Self {
        let threshold = idle_guard_threshold_for_mode(
            use_mode,
            explicit_foreground,
            idle_strict_mode(),
            Self::env_threshold_secs(),
        );
        Self {
            source: MacOsIdleSource,
            threshold_secs: threshold,
        }
    }

    /// Guard with threshold `0.0` (`IdleDecision::Bypassed`), used when a batch already holds
    /// foreground focus.
    pub fn bypassed() -> Self {
        Self {
            source: MacOsIdleSource,
            threshold_secs: 0.0,
        }
    }
}

impl<S: IdleSource> UserIdleGuard<S> {
    #[cfg(test)]
    pub fn with_source(source: S, threshold_secs: f64) -> Self {
        Self {
            source,
            threshold_secs,
        }
    }

    pub fn check(&self) -> IdleDecision {
        evaluate_idle(self.source.hid_idle_secs(), self.threshold_secs)
    }

    /// Require that the user has been idle for at least `threshold_secs` before entering
    /// foreground mode. Returns [`BgInputError::UserActive`] otherwise.
    pub fn require_idle(&self, context: &str) -> Result<IdleDecision, BgInputError> {
        let d = self.check();
        match d {
            IdleDecision::Idle { .. } | IdleDecision::Bypassed => Ok(d),
            IdleDecision::UserActive {
                idle_secs,
                threshold_secs,
            } => Err(BgInputError::UserActive {
                idle_secs,
                threshold_secs,
                reason: context.to_string(),
            }),
        }
    }
}

// ---------- AppKit ActivationLease (RAII) ----------

/// Operating mode of an [`ActivationLease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseMode {
    /// Foreground fallback: activated `target_pid` under `UserIdleGuard`; restores `prev_pid`
    /// and cursor on `Drop` unless `keep_front` is set.
    Foreground,
    /// Background suppression: does NOT activate `target_pid`; checks on `Drop` whether
    /// `target_pid` unexpectedly self-activated and restores `prev_pid` if so.
    BackgroundSuppress,
}

/// Backend operations for [`ActivationLease`], abstracted for headless unit testing.
pub trait ActivationBackend: Send + Sync {
    fn frontmost_pid(&self) -> i32;
    fn activate_pid(&self, pid: i32) -> bool;
    fn set_front_held(&self, held: bool);
}

/// Production AppKit [`ActivationBackend`] delegating to `ax` / `input` / `stop`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppKitActivationBackend;

impl ActivationBackend for AppKitActivationBackend {
    fn frontmost_pid(&self) -> i32 {
        crate::ax::frontmost_pid()
    }

    fn activate_pid(&self, pid: i32) -> bool {
        input::activate(pid)
    }

    fn set_front_held(&self, held: bool) {
        crate::stop::set_front_held(held);
    }
}

#[derive(Debug, Default)]
struct LeaseSlot {
    owner: Option<ThreadId>,
    depth: usize,
    foreground_depth: usize,
}

/// Thread-safe, same-thread-reentrant registry serializing [`ActivationLease`] lifetimes across
/// threads while allowing a thread holding a foreground lease to invoke nested background calls
/// (e.g., `key`/`type` after `raise` in the same batch) without self-deadlocking.
pub struct LeaseRegistry {
    slot: Mutex<LeaseSlot>,
    cv: Condvar,
    active: AtomicUsize,
}

impl LeaseRegistry {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(LeaseSlot {
                owner: None,
                depth: 0,
                foreground_depth: 0,
            }),
            cv: Condvar::new(),
            active: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Acquire the registry slot for the current thread. Cross-thread callers block until the
    /// owning thread releases all nested leases; same-thread callers re-enter cleanly.
    fn acquire_slot(
        &self,
        is_foreground: bool,
    ) -> (LeaseSlotToken<'_>, bool /* inherited_foreground */) {
        let me = std::thread::current().id();
        let mut s = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        while s.owner.is_some() && s.owner != Some(me) {
            s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        let inherited_fg = s.foreground_depth > 0;
        if s.owner.is_none() {
            s.owner = Some(me);
            s.depth = 1;
            s.foreground_depth = usize::from(is_foreground);
            self.active.fetch_add(1, Ordering::SeqCst);
        } else {
            s.depth += 1;
            if is_foreground {
                s.foreground_depth += 1;
            }
        }
        (
            LeaseSlotToken {
                registry: self,
                is_foreground,
                released: false,
            },
            inherited_fg,
        )
    }

    fn release_slot(&self, is_foreground: bool) {
        let mut s = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if is_foreground {
            s.foreground_depth = s.foreground_depth.saturating_sub(1);
        }
        if s.depth > 1 {
            s.depth -= 1;
        } else if s.depth == 1 {
            s.depth = 0;
            s.foreground_depth = 0;
            s.owner = None;
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.cv.notify_one();
        }
    }
}

/// RAII token for a [`LeaseRegistry`] slot; guarantees release on early error or unwind.
struct LeaseSlotToken<'a> {
    registry: &'a LeaseRegistry,
    is_foreground: bool,
    released: bool,
}

impl LeaseSlotToken<'_> {
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.registry.release_slot(self.is_foreground);
        }
    }
}

impl Drop for LeaseSlotToken<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

static GLOBAL_LEASE_REGISTRY: OnceLock<Arc<LeaseRegistry>> = OnceLock::new();

pub(super) fn global_lease_registry() -> &'static Arc<LeaseRegistry> {
    GLOBAL_LEASE_REGISTRY.get_or_init(|| Arc::new(LeaseRegistry::new()))
}

/// RAII AppKit activation lease guaranteeing clean frontmost-app and cursor restoration on
/// `Drop` (including error returns, `STOP`, and panic unwinds).
pub struct ActivationLease<'a, B: ActivationBackend = AppKitActivationBackend> {
    mode: LeaseMode,
    target_pid: i32,
    prev_pid: i32,
    activated_target: bool,
    keep_front: bool,
    inherited_foreground: bool,
    started: Instant,
    backend: &'a B,
    token: Option<LeaseSlotToken<'a>>,
    released: bool,
}

static SYSTEM_ACTIVATION_BACKEND: AppKitActivationBackend = AppKitActivationBackend;

impl ActivationLease<'static, AppKitActivationBackend> {
    /// Acquire a foreground activation lease using the system AppKit backend, gated by
    /// `idle_guard`. Refuses with [`BgInputError::UserActive`] before activating if the user
    /// is active.
    pub fn acquire_foreground_system<S: IdleSource>(
        target_pid: i32,
        idle_guard: &UserIdleGuard<S>,
        keep_front: bool,
        reason: &str,
    ) -> Result<Self, BgInputError> {
        Self::acquire_foreground(
            target_pid,
            idle_guard,
            keep_front,
            reason,
            global_lease_registry(),
            &SYSTEM_ACTIVATION_BACKEND,
        )
    }
}

impl<'a, B: ActivationBackend> ActivationLease<'a, B> {
    /// Acquire a foreground activation lease gated by `idle_guard`.
    ///
    /// Strictly enforces `idle_guard` BEFORE touching focus or cursor (even if `target_pid` is
    /// already frontmost, because HID clicks/drags still hijack the physical cursor).
    pub fn acquire_foreground<S: IdleSource>(
        target_pid: i32,
        idle_guard: &UserIdleGuard<S>,
        keep_front: bool,
        reason: &str,
        registry: &'a LeaseRegistry,
        backend: &'a B,
    ) -> Result<Self, BgInputError> {
        if target_pid <= 0 {
            return Err(BgInputError::InvalidTarget(format!(
                "invalid target pid {target_pid}"
            )));
        }
        let (token, inherited_foreground) = registry.acquire_slot(true);
        let prev_pid = backend.frontmost_pid();

        // Strictly enforce UserIdleGuard BEFORE touching focus or warping the physical cursor,
        // even if `target_pid` is already frontmost (HID clicks/drags still hijack the cursor).
        idle_guard.require_idle(reason)?;

        let activated_target = if prev_pid == target_pid {
            false
        } else {
            if !backend.activate_pid(target_pid) {
                return Err(BgInputError::DeliveryFailed(format!(
                    "could not bring pid {target_pid} to the front"
                )));
            }
            true
        };

        backend.set_front_held(true);

        Ok(ActivationLease {
            mode: LeaseMode::Foreground,
            target_pid,
            prev_pid,
            activated_target,
            keep_front,
            inherited_foreground,
            started: Instant::now(),
            backend,
            token: Some(token),
            released: false,
        })
    }

    /// Acquire a background activation-suppression lease: never activates `target_pid`, and on
    /// `Drop` restores `prev_pid` if `target_pid` unexpectedly self-activated during the step.
    ///
    /// Re-entrant-safe: if the current thread already holds a `Foreground` lease on `registry`,
    /// this becomes a non-blocking nested no-op so multi-step batches never self-deadlock and
    /// never disturb the held foreground app.
    pub fn suppress_for_background(
        target_pid: i32,
        registry: &'a LeaseRegistry,
        backend: &'a B,
    ) -> Self {
        let (token, inherited_foreground) = registry.acquire_slot(false);
        let prev_pid = backend.frontmost_pid();

        ActivationLease {
            mode: LeaseMode::BackgroundSuppress,
            target_pid,
            prev_pid,
            activated_target: false,
            keep_front: false,
            inherited_foreground,
            started: Instant::now(),
            backend,
            token: Some(token),
            released: false,
        }
    }

    #[cfg(test)]
    pub fn mode(&self) -> LeaseMode {
        self.mode
    }

    #[cfg(test)]
    pub fn prev_pid(&self) -> i32 {
        self.prev_pid
    }

    #[cfg(test)]
    pub fn activated_target(&self) -> bool {
        self.activated_target
    }

    pub fn set_keep_front(&mut self, keep: bool) {
        self.keep_front = keep;
    }

    pub fn away_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Format an accurate log line describing how a foreground lease ended.
    pub fn release_log_line(
        target_pid: i32,
        away_ms: u64,
        prev_pid: i32,
        activated_target: bool,
        keep_front: bool,
        restored_front: bool,
    ) -> String {
        let action = if restored_front {
            format!("restored front app to {prev_pid}")
        } else if keep_front {
            "kept in front (keep_front=true)".to_string()
        } else {
            "front app unchanged".to_string()
        };
        format!(
            "activation_lease: pid {target_pid} held for {away_ms} ms, {action} (activated={activated_target}, keep_front={keep_front})"
        )
    }

    /// Explicitly release the lease (idempotent; also invoked on [`Drop`]).
    ///
    /// Phase 2 Host invariant: releasing a lease NEVER warps the physical cursor and NEVER
    /// automatically reactivates a previously frontmost app on the Host (prevents focus-bounce
    /// races if the user switched apps meanwhile).
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        match self.mode {
            LeaseMode::Foreground => {
                if !self.inherited_foreground {
                    self.backend.set_front_held(false);
                    logf!(
                        "{}",
                        Self::release_log_line(
                            self.target_pid,
                            self.away_ms(),
                            self.prev_pid,
                            self.activated_target,
                            self.keep_front,
                            false
                        )
                    );
                }
            }
            LeaseMode::BackgroundSuppress => {
                if !self.inherited_foreground {
                    let now = self.backend.frontmost_pid();
                    if now == self.target_pid && self.prev_pid > 0 && self.prev_pid != self.target_pid {
                        logf!(
                            "activation_lease: target pid {} self-activated during background step (not auto-reactivating prev pid {} on Host)",
                            self.target_pid,
                            self.prev_pid
                        );
                    }
                }
            }
        }
        if let Some(mut tok) = self.token.take() {
            tok.release();
        }
    }
}

impl<B: ActivationBackend> Drop for ActivationLease<'_, B> {
    fn drop(&mut self) {
        self.release();
    }
}
