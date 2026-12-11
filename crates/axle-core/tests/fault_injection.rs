//! Adversarial fault-injection suite (Phase 6).
//!
//! Exercises all 7 adversarial isolation scenarios deterministically without needing a live GUI:
//! 1. User input 200 ms after foreground acquisition -> TaintedByUserInput, test_valid=false
//! 2. tapDisabledByTimeout / tapDisabledByUserInput -> MonitoringLost (fail-closed)
//! 3. Physical Shift held during background action -> physical_modifier_conflict (zero global key-up)
//! 4. Clipboard race / PasteboardMutate under StrictBackground and Background -> refused
//! 5. Scroll momentum phase -> external_input epoch -> TaintedByUserInput
//! 6. Stale PID / unexpected modal focus change -> ExternalStateConflict
//! 7. Policy escalation attempt from QuickJS `run` (`StrictBackground` -> `ForegroundExplicit`) -> denied

use axle_core::execution::{
    check_native_effect, BackgroundBackend, ExecutionPolicy, ExecutionPolicyLock, ExecutionState,
    ExecutionStateMachine, NativeEffect, PolicyEscalationError, StateTransitionError,
};
use axle_core::input::{
    check_physical_modifier_conflict, decide_pointer_fallback, evaluate_idle, FallbackDecision,
    PhysicalInputState,
};
use axle_core::integrity::{
    BatchFence, BatchIntegrity, BatchOutcome, ExpectedEventRegistry, FenceTripped, InputEpochsSnapshot,
    InterruptedStep, StepEffect, StepPhase, SyntheticInputLedger,
};
use axle_core::runner::{evaluate_runner_verdict, GuestPreflight, RunnerVerdict};

#[test]
fn fault_1_user_input_200ms_after_foreground_taints_batch_and_invalidates_test() {
    let base = InputEpochsSnapshot {
        external_input: 4,
        physical_motion: 10,
        monitor_fault: 0,
        focus_change: 2,
        display_change: 1,
    };
    let mut fence = BatchFence::new(base, true, true);
    let mut sm =
        ExecutionStateMachine::new(ExecutionPolicyLock::new(ExecutionPolicy::ForegroundExplicit));
    sm.transition(ExecutionState::Preflight).unwrap();
    sm.transition(ExecutionState::ForegroundAcquiring).unwrap();
    sm.transition(ExecutionState::ForegroundExecuting).unwrap();

    // 200ms later: user nudges physical mouse by 1 pt (zero 8pt threshold!).
    let after_200ms = InputEpochsSnapshot {
        physical_motion: base.physical_motion + 1,
        ..base
    };
    assert_eq!(fence.evaluate(after_200ms), Some(FenceTripped::PhysicalMotion));
    assert_eq!(fence.integrity(), BatchIntegrity::TaintedByUserInput);
    assert!(!fence.integrity().is_clean());

    let interrupted = InterruptedStep::mid_step(0, "click", StepPhase::Dispatched, StepEffect::Unknown);
    assert!(
        !interrupted.retry_safe,
        "dispatched interrupted step must never claim retry_safe"
    );
    assert_eq!(BatchOutcome::AbortedMidStep.as_str(), "aborted_mid_step");

    // VM runner marks any tainted run INVALID (never PASS or FAIL).
    let preflight = GuestPreflight {
        tart_installed: true,
        vm_exists: true,
        ssh_reachable: true,
        accessibility_grant: true,
        screen_recording_grant: true,
        agent_socket_ready: true,
        binary_sha256_match: true,
        display_attached: true,
    };
    assert_eq!(
        evaluate_runner_verdict(&preflight, Some(0), true),
        RunnerVerdict::Invalid
    );
}

#[test]
fn fault_2_tap_disabled_triggers_fail_closed_monitoring_lost() {
    let base = InputEpochsSnapshot::default();
    let mut fence = BatchFence::new(base, false, false);
    // Even in StrictBackground (watch_motion=false, watch_focus=false), a MonitorFault is fail-closed.
    let faulted = InputEpochsSnapshot {
        monitor_fault: 1,
        ..base
    };
    assert_eq!(fence.evaluate(faulted), Some(FenceTripped::MonitorFault));
    assert_eq!(fence.integrity(), BatchIntegrity::MonitoringLost);
    assert!(!fence.integrity().is_clean());
}

#[test]
fn fault_3_physical_shift_held_returns_modifier_conflict_without_global_keyup() {
    let state = PhysicalInputState {
        shift: true,
        ..Default::default()
    };
    let conflict = check_physical_modifier_conflict(state).expect_err("held Shift must conflict");
    assert_eq!(conflict.modifiers, vec!["shift".to_string()]);
    assert!(conflict.buttons.is_empty());

    // Ownership ledger only tracks Axle-owned modifiers (empty here), so abort release emits zero key-ups.
    let mut ledger = SyntheticInputLedger::new();
    let plan = ledger.drain_abort_release_plan();
    assert!(plan.release_modifier_keycodes.is_empty());
    assert!(plan.release_buttons.is_empty());
}

#[test]
fn fault_4_clipboard_race_is_blocked_under_strict_background_and_background() {
    assert!(check_native_effect(
        ExecutionPolicy::StrictBackground,
        NativeEffect::PasteboardMutate,
        false
    )
    .is_err());
    assert!(check_native_effect(
        ExecutionPolicy::StrictBackground,
        NativeEffect::PasteboardMutate,
        true
    )
    .is_err());
    assert!(
        check_native_effect(ExecutionPolicy::Background, NativeEffect::PasteboardMutate, true).is_err()
    );
    assert!(check_native_effect(
        ExecutionPolicy::ForegroundExplicit,
        NativeEffect::PasteboardMutate,
        false
    )
    .is_ok());
}

#[test]
fn fault_5_scroll_momentum_phase_taints_batch_and_never_matches_synthetic_registry() {
    let mut reg = ExpectedEventRegistry::new(16, 500);
    // Axle posted a synthetic key event, NOT a scroll wheel event.
    reg.register(10, 0x4158_4c45_0001, 1000);
    // Physical trackpad momentum scroll arrives (type=22, user_data=0).
    assert!(!reg.consume_matching(22, 0, 1050));

    let base = InputEpochsSnapshot::default();
    let mut fence = BatchFence::new(base, true, true);
    let scrolled = InputEpochsSnapshot {
        external_input: 1,
        ..base
    };
    assert_eq!(fence.evaluate(scrolled), Some(FenceTripped::ExternalInput));
    assert_eq!(fence.integrity(), BatchIntegrity::TaintedByUserInput);
}

#[test]
fn fault_6_stale_pid_or_modal_focus_change_triggers_external_state_conflict() {
    let base = InputEpochsSnapshot {
        focus_change: 3,
        ..Default::default()
    };
    let mut fence = BatchFence::new(base, true, true);
    let modal_popped = InputEpochsSnapshot {
        focus_change: 4,
        ..base
    };
    assert_eq!(fence.evaluate(modal_popped), Some(FenceTripped::FocusChange));
    assert_eq!(fence.integrity(), BatchIntegrity::ExternalStateConflict);

    // Also verify missing AX delta during background click never silently escalates to foreground.
    assert_eq!(
        decide_pointer_fallback(None, true, evaluate_idle(10.0, 3.0)),
        FallbackDecision::BackgroundSucceeded
    );
}

#[test]
fn fault_7_quickjs_script_escalation_from_strict_background_is_denied() {
    let session_lock = ExecutionPolicyLock::new(ExecutionPolicy::StrictBackground);

    // Attempting to upgrade inside QuickJS `app.act()` to Background or ForegroundExplicit fails.
    assert_eq!(
        session_lock.derive_child(Some(ExecutionPolicy::Background)),
        Err(PolicyEscalationError {
            locked: ExecutionPolicy::StrictBackground,
            requested: ExecutionPolicy::Background,
        })
    );
    assert_eq!(
        session_lock.derive_child(Some(ExecutionPolicy::ForegroundExplicit)),
        Err(PolicyEscalationError {
            locked: ExecutionPolicy::StrictBackground,
            requested: ExecutionPolicy::ForegroundExplicit,
        })
    );

    // State machine also forbids entering ForegroundAcquiring under StrictBackground.
    let mut sm = ExecutionStateMachine::new(session_lock);
    sm.transition(ExecutionState::Preflight).unwrap();
    assert_eq!(
        sm.transition(ExecutionState::ForegroundAcquiring),
        Err(StateTransitionError::PolicyForbidsForeground {
            policy: ExecutionPolicy::StrictBackground,
            target: ExecutionState::ForegroundAcquiring,
        })
    );

    // ExperimentalSkyLight is also strictly blocked under StrictBackground even if env opt-in is true.
    assert!(!BackgroundBackend::ExperimentalSkyLight.is_allowed(ExecutionPolicy::StrictBackground, true));
}
