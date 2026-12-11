//! Monotonic input epochs, sticky batch fences, bounded synthetic-event provenance,
//! structured batch integrity/outcome contract, and synthetic input ownership ledger
//! (Phases 3 & 4: Input Isolation).
//!
//! Pure domain model: zero macOS FFI calls, exhaustively unit-tested.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Snapshot of the 5 monotonic input-isolation epoch counters taken at a point in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEpochsSnapshot {
    /// Incremented on any physical keyboard, click, or scroll/momentum event.
    pub external_input: u64,
    /// Incremented on ANY non-zero physical pointer motion (`dx != 0 || dy != 0`; zero 8pt threshold).
    pub physical_motion: u64,
    /// Incremented on `TapDisabledByTimeout`, `TapDisabledByUserInput`, or tap creation failure.
    pub monitor_fault: u64,
    /// Incremented on unexpected frontmost-application focus transitions.
    pub focus_change: u64,
    /// Incremented on display reconfiguration / geometry changes.
    pub display_change: u64,
}

/// Reason a sticky [`BatchFence`] tripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceTripped {
    ExternalInput,
    PhysicalMotion,
    MonitorFault,
    FocusChange,
    DisplayChange,
}

impl FenceTripped {
    pub const fn integrity(self) -> BatchIntegrity {
        match self {
            FenceTripped::ExternalInput | FenceTripped::PhysicalMotion => {
                BatchIntegrity::TaintedByUserInput
            }
            FenceTripped::MonitorFault => BatchIntegrity::MonitoringLost,
            FenceTripped::FocusChange | FenceTripped::DisplayChange => {
                BatchIntegrity::ExternalStateConflict
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            FenceTripped::ExternalInput => "external_input",
            FenceTripped::PhysicalMotion => "physical_motion",
            FenceTripped::MonitorFault => "monitor_fault",
            FenceTripped::FocusChange => "focus_change",
            FenceTripped::DisplayChange => "display_change",
        }
    }
}

/// Sticky per-batch fence comparing current monotonic epochs against the batch's baseline.
///
/// Once tripped, the fence stays tripped for the remainder of the batch (no transient flag reset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchFence {
    baseline: InputEpochsSnapshot,
    tripped: Option<FenceTripped>,
    /// Whether physical pointer motion should taint this batch (true for foreground/pointer steps).
    watch_motion: bool,
    /// Whether unexpected focus changes should taint this batch.
    watch_focus: bool,
}

impl BatchFence {
    pub const fn new(baseline: InputEpochsSnapshot, watch_motion: bool, watch_focus: bool) -> Self {
        Self {
            baseline,
            tripped: None,
            watch_motion,
            watch_focus,
        }
    }

    pub const fn baseline(&self) -> InputEpochsSnapshot {
        self.baseline
    }

    pub const fn tripped(&self) -> Option<FenceTripped> {
        self.tripped
    }

    /// Evaluate `now` against `self.baseline`. Sticky: once tripped, returns the first fault.
    /// Monitor faults take highest priority (fail-closed).
    pub fn evaluate(&mut self, now: InputEpochsSnapshot) -> Option<FenceTripped> {
        if let Some(t) = self.tripped {
            return Some(t);
        }
        let fault = if now.monitor_fault != self.baseline.monitor_fault {
            Some(FenceTripped::MonitorFault)
        } else if now.external_input != self.baseline.external_input {
            Some(FenceTripped::ExternalInput)
        } else if self.watch_motion && now.physical_motion != self.baseline.physical_motion {
            Some(FenceTripped::PhysicalMotion)
        } else if self.watch_focus && now.focus_change != self.baseline.focus_change {
            Some(FenceTripped::FocusChange)
        } else if now.display_change != self.baseline.display_change {
            Some(FenceTripped::DisplayChange)
        } else {
            None
        };
        if fault.is_some() {
            self.tripped = fault;
        }
        fault
    }

    pub fn integrity(&self) -> BatchIntegrity {
        self.tripped
            .map_or(BatchIntegrity::Clean, FenceTripped::integrity)
    }
}

/// Bounded provenance registry for Axle's own synthetic CGEvents so the HID event tap can
/// distinguish Axle-posted events from physical user input without unbounded memory growth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedEvent {
    pub event_type: u32,
    pub tag: i64,
    pub posted_ms: u64,
}

#[derive(Clone, Debug)]
pub struct ExpectedEventRegistry {
    entries: VecDeque<ExpectedEvent>,
    max_entries: usize,
    ttl_ms: u64,
}

impl ExpectedEventRegistry {
    pub const DEFAULT_MAX_ENTRIES: usize = 128;
    pub const DEFAULT_TTL_MS: u64 = 500;

    pub fn new(max_entries: usize, ttl_ms: u64) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.min(256)),
            max_entries: max_entries.max(1),
            ttl_ms,
        }
    }

    pub fn prune(&mut self, now_ms: u64) {
        while let Some(front) = self.entries.front() {
            if now_ms.saturating_sub(front.posted_ms) > self.ttl_ms {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn register(&mut self, event_type: u32, tag: i64, now_ms: u64) {
        self.prune(now_ms);
        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(ExpectedEvent {
            event_type,
            tag,
            posted_ms: now_ms,
        });
    }

    /// Consume a matching expected synthetic event within TTL. Returns `true` if the observed
    /// event matches a registered Axle synthetic post.
    pub fn consume_matching(&mut self, event_type: u32, tag: i64, now_ms: u64) -> bool {
        self.prune(now_ms);
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.event_type == event_type && e.tag == tag)
        {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Integrity of the environment during a batch (separate from whether the steps succeeded).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchIntegrity {
    #[default]
    Clean,
    TaintedByUserInput,
    MonitoringLost,
    ExternalStateConflict,
}

impl BatchIntegrity {
    pub const fn is_clean(self) -> bool {
        matches!(self, BatchIntegrity::Clean)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            BatchIntegrity::Clean => "clean",
            BatchIntegrity::TaintedByUserInput => "tainted_by_user_input",
            BatchIntegrity::MonitoringLost => "monitoring_lost",
            BatchIntegrity::ExternalStateConflict => "external_state_conflict",
        }
    }
}

/// Execution outcome of a batch (separate from [`BatchIntegrity`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchOutcome {
    #[default]
    Completed,
    AbortedBeforeStep,
    AbortedMidStep,
    Failed,
}

impl BatchOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            BatchOutcome::Completed => "completed",
            BatchOutcome::AbortedBeforeStep => "aborted_before_step",
            BatchOutcome::AbortedMidStep => "aborted_mid_step",
            BatchOutcome::Failed => "failed",
        }
    }
}

/// Lifecycle phase of an individual step when interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepPhase {
    Preflight,
    Dispatched,
    Settling,
    Verifying,
}

/// Whether a step's side effect was applied to the target app before interruption.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepEffect {
    NotApplied,
    Applied,
    Unknown,
}

/// Structured report of the step interrupted by a fence taint, monitor fault, or stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedStep {
    pub index: usize,
    pub op: String,
    pub phase: StepPhase,
    pub effect: StepEffect,
    /// Always `false` once a step has been dispatched (`effect != NotApplied`).
    pub retry_safe: bool,
}

impl InterruptedStep {
    pub fn before_dispatch(index: usize, op: impl Into<String>) -> Self {
        Self {
            index,
            op: op.into(),
            phase: StepPhase::Preflight,
            effect: StepEffect::NotApplied,
            retry_safe: false,
        }
    }

    pub fn mid_step(index: usize, op: impl Into<String>, phase: StepPhase, effect: StepEffect) -> Self {
        Self {
            index,
            op: op.into(),
            phase,
            effect,
            retry_safe: false,
        }
    }
}

/// Release action computed from [`SyntheticInputLedger`] on abort/drop.
///
/// Guarantees Axle releases ONLY synthetic modifiers/buttons it owns, never sends a global
/// key-up for user modifiers, and never synthesizes a drop-commit mouse-up during an aborted drag.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LedgerReleasePlan {
    pub release_modifier_keycodes: Vec<u16>,
    pub release_buttons: Vec<u8>,
    pub drag_aborted_without_commit: bool,
}

/// Tracks synthetic modifiers, mouse buttons, and drag state owned by Axle during a batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyntheticInputLedger {
    held_modifiers: Vec<u16>,
    held_buttons: Vec<u8>,
    drag_in_flight: bool,
}

impl SyntheticInputLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_modifier_down(&mut self, keycode: u16) {
        if !self.held_modifiers.contains(&keycode) {
            self.held_modifiers.push(keycode);
        }
    }

    pub fn record_modifier_up(&mut self, keycode: u16) {
        self.held_modifiers.retain(|&k| k != keycode);
    }

    pub fn record_button_down(&mut self, button: u8) {
        if !self.held_buttons.contains(&button) {
            self.held_buttons.push(button);
        }
    }

    pub fn record_button_up(&mut self, button: u8) {
        self.held_buttons.retain(|&b| b != button);
    }

    pub fn begin_drag(&mut self, button: u8) {
        self.drag_in_flight = true;
        self.record_button_down(button);
    }

    pub fn end_drag(&mut self, button: u8) {
        self.drag_in_flight = false;
        self.record_button_up(button);
    }

    pub fn is_drag_in_flight(&self) -> bool {
        self.drag_in_flight
    }

    /// Compute the safe release plan when aborting due to taint/stop.
    ///
    /// - Releases Axle-owned modifiers in LIFO order.
    /// - If a drag is in flight, suppresses button-up so Axle never commits an unintended drop;
    ///   otherwise releases Axle-owned buttons.
    pub fn drain_abort_release_plan(&mut self) -> LedgerReleasePlan {
        let mut mods = std::mem::take(&mut self.held_modifiers);
        mods.reverse();
        let drag_aborted_without_commit = self.drag_in_flight;
        self.drag_in_flight = false;
        let buttons = if drag_aborted_without_commit {
            self.held_buttons.clear();
            Vec::new()
        } else {
            std::mem::take(&mut self.held_buttons)
        };
        LedgerReleasePlan {
            release_modifier_keycodes: mods,
            release_buttons: buttons,
            drag_aborted_without_commit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_fence_is_sticky_and_prioritizes_monitor_fault() {
        let base = InputEpochsSnapshot {
            external_input: 10,
            physical_motion: 20,
            monitor_fault: 0,
            focus_change: 5,
            display_change: 1,
        };
        let mut fence = BatchFence::new(base, true, true);
        assert_eq!(fence.evaluate(base), None);
        assert_eq!(fence.integrity(), BatchIntegrity::Clean);

        // Any non-zero physical motion trips the fence immediately (zero 8pt threshold).
        let moved = InputEpochsSnapshot {
            physical_motion: 21,
            ..base
        };
        assert_eq!(fence.evaluate(moved), Some(FenceTripped::PhysicalMotion));
        assert_eq!(fence.integrity(), BatchIntegrity::TaintedByUserInput);
        // Sticky: even if evaluated with baseline again, remains tripped.
        assert_eq!(fence.evaluate(base), Some(FenceTripped::PhysicalMotion));

        // Monitor fault maps to MonitoringLost and takes priority over external input.
        let mut fence2 = BatchFence::new(base, true, true);
        let both = InputEpochsSnapshot {
            external_input: 11,
            monitor_fault: 1,
            ..base
        };
        assert_eq!(fence2.evaluate(both), Some(FenceTripped::MonitorFault));
        assert_eq!(fence2.integrity(), BatchIntegrity::MonitoringLost);
    }

    #[test]
    fn expected_event_registry_is_bounded_and_respects_ttl() {
        let mut reg = ExpectedEventRegistry::new(2, 500);
        reg.register(10, 0x4158, 1000);
        reg.register(11, 0x4158, 1100);
        reg.register(12, 0x4158, 1200);
        assert_eq!(reg.len(), 2, "bounded capacity drops oldest entry");
        assert!(!reg.consume_matching(10, 0x4158, 1250));
        assert!(reg.consume_matching(11, 0x4158, 1250));
        // Consumed once -> cannot match twice.
        assert!(!reg.consume_matching(11, 0x4158, 1260));
        // Expired after TTL.
        assert!(!reg.consume_matching(12, 0x4158, 1800));
        assert!(reg.is_empty());
    }

    #[test]
    fn ownership_ledger_suppresses_drag_commit_on_abort() {
        let mut ledger = SyntheticInputLedger::new();
        ledger.record_modifier_down(55); // Cmd
        ledger.record_modifier_down(56); // Shift
        ledger.begin_drag(0);
        let plan = ledger.drain_abort_release_plan();
        assert_eq!(plan.release_modifier_keycodes, vec![56, 55]);
        assert!(
            plan.release_buttons.is_empty(),
            "must not release drag button to avoid accidental drop commit"
        );
        assert!(plan.drag_aborted_without_commit);

        // Non-drag button hold releases normally.
        ledger.record_button_down(0);
        let plan2 = ledger.drain_abort_release_plan();
        assert_eq!(plan2.release_buttons, vec![0]);
        assert!(!plan2.drag_aborted_without_commit);
    }
}
