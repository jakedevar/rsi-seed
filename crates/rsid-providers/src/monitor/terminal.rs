//! The terminal decision of one provider turn (#9512): what the monitor's
//! settled evidence means for the session row. Moved whole from
//! `rsid::session::types` and `rsid::session::monitor`.

use crate::claude::StreamEvent;
use rsi_common::types::SessionStatus;
use rsid_store::store_support::event_types::MonitorBreakReason;

/// Invocation-local semantic evidence carried by a normalized result event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalResult {
    None,
    Success,
    ProviderError,
}

/// Multi-turn disposition at the terminal candidate boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalTurnOutcome {
    NotMultiTurn,
    Continued,
    Terminal,
}

/// Whether the rotation coordinator has a post-finalization action to own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRotationAction {
    None,
    PostFinalize,
}

/// Exhaustive outcome of settling the tracked provider handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSettlementOutcome {
    NoHandle,
    AlreadyExited,
    ExitedNaturally,
    ExitedAfterInterrupt,
    Escalated,
    EscalatedAfterInterruptFailure,
    GenerationChanged,
    EscalationFailed,
}

impl ProcessSettlementOutcome {
    pub const fn is_settled(self) -> bool {
        matches!(
            self,
            Self::NoHandle
                | Self::AlreadyExited
                | Self::ExitedNaturally
                | Self::ExitedAfterInterrupt
                | Self::Escalated
                | Self::EscalatedAfterInterruptFailure
        )
    }
}

/// Complete monitor-owned evidence for one terminal decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalEvidence {
    pub expected_generation: u64,
    pub active_generation: Option<u64>,
    pub break_reason: MonitorBreakReason,
    pub received_any_event: bool,
    pub received_meaningful_output: bool,
    pub prior_meaningful_output: bool,
    pub current_result: TerminalResult,
    pub process_handle_present: bool,
    pub process_alive: bool,
    pub exit_code: Option<i32>,
    pub stream_drained: bool,
    pub settlement: ProcessSettlementOutcome,
    pub supports_multi_turn: bool,
    pub turn_outcome: TerminalTurnOutcome,
    pub pending_archive: bool,
    pub stall_interrupted: bool,
    pub interrupt_requested: bool,
    pub pending_question: bool,
    /// The only recorded stop source is the reconciler seeing the provider
    /// child gone (`InterruptSource::ProviderExit`): no halt, deploy drain,
    /// manager action or other writer asked for the stop (hub #3029).
    pub provider_exit_stop: bool,
    /// #8374: a task provider (Harness, Local) has no process exit status; its finished task is a clean exit.
    pub exit_status_unreported: bool,
    pub rotation_action: TerminalRotationAction,
}

/// Settled terminal truth accepted by `finalize_session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalFinalizeDecision {
    pub status: SessionStatus,
    pub c5_failure_cause: Option<crate::store::daemon_settings::AutofileCause>,
}

impl TerminalFinalizeDecision {
    pub const fn completed() -> Self {
        Self {
            status: SessionStatus::Completed,
            c5_failure_cause: None,
        }
    }

    pub const fn interrupted() -> Self {
        Self {
            status: SessionStatus::Interrupted,
            c5_failure_cause: None,
        }
    }

    pub const fn waiting_approval() -> Self {
        Self {
            status: SessionStatus::WaitingApproval,
            c5_failure_cause: None,
        }
    }

    pub const fn failed(cause: crate::store::daemon_settings::AutofileCause) -> Self {
        Self {
            status: SessionStatus::Failed,
            c5_failure_cause: Some(cause),
        }
    }

    /// Revalidate lifecycle intent at the final active-map removal boundary.
    /// The monitor's settled provider evidence is stable, but archive, stall,
    /// interrupt, and question writers can legitimately queue behind its
    /// earlier snapshot. Their established precedence must therefore be
    /// applied while the matching generation is still atomically removed.
    pub const fn with_current_lifecycle_intent(
        self,
        pending_archive: bool,
        stall_interrupted: bool,
        interrupt_requested: bool,
        pending_question: bool,
    ) -> Self {
        if pending_archive {
            Self::completed()
        } else if stall_interrupted {
            Self::failed(crate::store::daemon_settings::AutofileCause::StallTimeout)
        } else if interrupt_requested {
            Self::interrupted()
        } else if pending_question {
            Self::waiting_approval()
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRetentionReason {
    OwnershipUnsettled,
    StreamNotDrained,
    ProviderStillAlive,
    TurnContinues,
    /// The provider is known dead, but its event producer still owns a sender.
    /// The monitor remains the sole receiver and retries bounded recovery
    /// rather than fabricating terminal persistence.
    ProducerNotClosed,
}

/// One authoritative outcome from monitor evidence. Retry policy is
/// intentionally absent: it consumes only a durable `Failed` finalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalDecision {
    StaleGeneration,
    RetainRunning(TerminalRetentionReason),
    Finalize(TerminalFinalizeDecision),
}

pub fn result_evidence(stream_event: &StreamEvent) -> TerminalResult {
    let subtype = stream_event
        .data
        .get("subtype")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let explicit_error = stream_event
        .data
        .get("is_error")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || stream_event
            .data
            .get("success")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        || subtype.starts_with("error")
        || subtype.starts_with("failed")
        || subtype == "interrupted";
    if explicit_error {
        TerminalResult::ProviderError
    } else {
        TerminalResult::Success
    }
}

/// #5824: the provider reported a successful terminal result, then outlived
/// the drain window and settlement had to send SIGINT/SIGKILL, so a non-zero
/// exit or signal is the daemon's own doing and the turn finished. Callers
/// have already returned for halts, stalls, rotation and recorded interrupts.
/// A provider that exits non-zero on its own (`AlreadyExited`/`ExitedNaturally`)
/// or is killed with no terminal success before it stays Failed; jobs and
/// wakes are never evidence.
fn daemon_ended_provider_after_success(evidence: &TerminalEvidence) -> bool {
    matches!(evidence.current_result, TerminalResult::Success)
        && !matches!(evidence.break_reason, MonitorBreakReason::Interrupted)
        && matches!(
            evidence.settlement,
            ProcessSettlementOutcome::ExitedAfterInterrupt
                | ProcessSettlementOutcome::Escalated
                | ProcessSettlementOutcome::EscalatedAfterInterruptFailure
        )
}
/// Pure terminal truth. Process settlement and stream drain are gates; retry
/// classification is deliberately a later consumer of durable `Failed`.
pub fn terminal_decision(evidence: TerminalEvidence) -> TerminalDecision {
    use crate::store::daemon_settings::AutofileCause;

    if evidence.active_generation != Some(evidence.expected_generation)
        || matches!(
            evidence.settlement,
            ProcessSettlementOutcome::GenerationChanged
        )
    {
        return TerminalDecision::StaleGeneration;
    }
    if !evidence.settlement.is_settled() {
        return TerminalDecision::RetainRunning(TerminalRetentionReason::OwnershipUnsettled);
    }
    if !evidence.stream_drained {
        return TerminalDecision::RetainRunning(if !evidence.process_alive {
            TerminalRetentionReason::ProducerNotClosed
        } else {
            TerminalRetentionReason::StreamNotDrained
        });
    }
    if evidence.process_handle_present && evidence.process_alive {
        return TerminalDecision::RetainRunning(TerminalRetentionReason::ProviderStillAlive);
    }
    if evidence.supports_multi_turn
        && matches!(evidence.turn_outcome, TerminalTurnOutcome::Continued)
    {
        return TerminalDecision::RetainRunning(TerminalRetentionReason::TurnContinues);
    }
    if evidence.pending_archive {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
    }
    if evidence.stall_interrupted
        || matches!(evidence.break_reason, MonitorBreakReason::StallTimeout)
    {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
            AutofileCause::StallTimeout,
        ));
    }
    // Hub #3029: the reconciler stopped the monitor only because the provider
    // child had exited. A final successful result event followed by exit code 0
    // is a finished turn, not a cut-off. Anything else (no result event, a
    // non-zero exit or signal, a halt, a deploy drain or any other recorded
    // source) keeps the interrupt below.
    if evidence.provider_exit_stop
        && !evidence.interrupt_requested
        && !evidence.process_alive
        && (evidence.exit_code == Some(0)
            || (evidence.exit_code.is_none() && evidence.exit_status_unreported))
        && matches!(evidence.current_result, TerminalResult::Success)
    {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
    }
    if evidence.interrupt_requested
        || matches!(evidence.break_reason, MonitorBreakReason::Interrupted)
    {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::interrupted());
    }
    if evidence.pending_question {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::waiting_approval());
    }
    if matches!(
        evidence.rotation_action,
        TerminalRotationAction::PostFinalize
    ) || matches!(evidence.break_reason, MonitorBreakReason::Rotation)
    {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
    }
    if evidence.exit_code.is_some_and(|code| code != 0)
        && !daemon_ended_provider_after_success(&evidence)
    {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
            AutofileCause::NonZeroExit,
        ));
    }
    if matches!(evidence.current_result, TerminalResult::ProviderError) {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
            AutofileCause::OtherTerminalFailure,
        ));
    }
    if matches!(evidence.current_result, TerminalResult::Success) {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
    }
    if !evidence.received_any_event {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
            AutofileCause::NoMeaningfulOutput,
        ));
    }
    if evidence.received_meaningful_output {
        return TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
    }
    TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
        AutofileCause::OtherTerminalFailure,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::daemon_settings::AutofileCause;

    fn evidence() -> TerminalEvidence {
        TerminalEvidence {
            expected_generation: 7,
            active_generation: Some(7),
            break_reason: MonitorBreakReason::StreamClosed,
            received_any_event: true,
            received_meaningful_output: true,
            prior_meaningful_output: false,
            current_result: TerminalResult::None,
            process_handle_present: true,
            process_alive: false,
            exit_code: Some(0),
            stream_drained: true,
            settlement: ProcessSettlementOutcome::AlreadyExited,
            supports_multi_turn: false,
            turn_outcome: TerminalTurnOutcome::NotMultiTurn,
            pending_archive: false,
            stall_interrupted: false,
            interrupt_requested: false,
            pending_question: false,
            provider_exit_stop: false,
            exit_status_unreported: false,
            rotation_action: TerminalRotationAction::None,
        }
    }

    #[test]
    fn terminal_decision_matrix_is_exhaustive_and_ordered() {
        let completed = TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
        let interrupted = TerminalDecision::Finalize(TerminalFinalizeDecision::interrupted());
        let waiting = TerminalDecision::Finalize(TerminalFinalizeDecision::waiting_approval());
        let failed = |cause| TerminalDecision::Finalize(TerminalFinalizeDecision::failed(cause));

        let mut cases: Vec<(&str, TerminalEvidence, TerminalDecision)> = Vec::new();

        let mut stale = evidence();
        stale.active_generation = Some(8);
        cases.push(("stale generation", stale, TerminalDecision::StaleGeneration));

        let mut unsettled = evidence();
        unsettled.settlement = ProcessSettlementOutcome::EscalationFailed;
        cases.push((
            "ownership unsettled",
            unsettled,
            TerminalDecision::RetainRunning(TerminalRetentionReason::OwnershipUnsettled),
        ));

        let mut archive = evidence();
        archive.pending_archive = true;
        archive.stall_interrupted = true;
        archive.interrupt_requested = true;
        archive.exit_code = Some(23);
        cases.push(("pending archive wins", archive, completed));

        let mut stall = evidence();
        stall.stall_interrupted = true;
        stall.interrupt_requested = true;
        stall.pending_question = true;
        stall.exit_code = Some(23);
        cases.push(("stall wins", stall, failed(AutofileCause::StallTimeout)));

        let mut interrupt = evidence();
        interrupt.break_reason = MonitorBreakReason::Interrupted;
        interrupt.interrupt_requested = true;
        interrupt.pending_question = true;
        interrupt.exit_code = Some(23);
        cases.push(("interrupt wins", interrupt, interrupted));

        let mut question = evidence();
        question.pending_question = true;
        question.exit_code = Some(23);
        cases.push(("question wins", question, waiting));

        let mut rotation = evidence();
        rotation.break_reason = MonitorBreakReason::Rotation;
        rotation.rotation_action = TerminalRotationAction::PostFinalize;
        rotation.exit_code = Some(23);
        cases.push(("rotation owns outcome", rotation, completed));

        let mut nonzero = evidence();
        nonzero.current_result = TerminalResult::Success;
        nonzero.exit_code = Some(23);
        cases.push((
            "nonzero exit wins over output and result",
            nonzero,
            failed(AutofileCause::NonZeroExit),
        ));

        let mut provider_error = evidence();
        provider_error.exit_code = Some(0);
        provider_error.current_result = TerminalResult::ProviderError;
        cases.push((
            "explicit provider error",
            provider_error,
            failed(AutofileCause::OtherTerminalFailure),
        ));

        let mut dead_zero = evidence();
        dead_zero.received_any_event = false;
        dead_zero.received_meaningful_output = false;
        dead_zero.exit_code = None;
        cases.push((
            "dead zero event",
            dead_zero,
            failed(AutofileCause::NoMeaningfulOutput),
        ));

        let mut quiet_result = evidence();
        quiet_result.received_meaningful_output = false;
        quiet_result.current_result = TerminalResult::Success;
        quiet_result.exit_code = None;
        cases.push(("quiet successful result", quiet_result, completed));

        let mut prior_output = evidence();
        prior_output.received_any_event = false;
        prior_output.received_meaningful_output = false;
        prior_output.prior_meaningful_output = true;
        prior_output.exit_code = None;
        let (nmo, otf) = (
            AutofileCause::NoMeaningfulOutput,
            AutofileCause::OtherTerminalFailure,
        );
        cases.push(("prior-output 0 events", prior_output, failed(nmo)));
        prior_output.received_any_event = true;
        cases.push(("prior-output 0 meaningful", prior_output, failed(otf)));

        cases.push(("clean current assistant output", evidence(), completed));

        for (name, evidence, expected) in cases {
            assert_eq!(terminal_decision(evidence), expected, "{name}");
        }
    }

    /// #5824: a non-zero exit the daemon's own teardown caused after a
    /// successful terminal result is Completed; a provider's own non-zero exit
    /// and a kill with no terminal success before it stay Failed.
    #[test]
    fn daemon_teardown_after_terminal_success_is_completed_not_failed() {
        use crate::store::daemon_settings::AutofileCause;
        let completed = TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
        let failed = TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
            AutofileCause::NonZeroExit,
        ));
        let mut killed = evidence();
        killed.break_reason = MonitorBreakReason::Result;
        killed.current_result = TerminalResult::Success;
        killed.turn_outcome = TerminalTurnOutcome::Terminal;
        killed.exit_code = Some(-1);
        killed.settlement = ProcessSettlementOutcome::Escalated;
        assert_eq!(
            terminal_decision(killed),
            completed,
            "SIGKILL after success"
        );

        let mut interrupted = killed;
        interrupted.exit_code = Some(130);
        interrupted.settlement = ProcessSettlementOutcome::ExitedAfterInterrupt;
        assert_eq!(
            terminal_decision(interrupted),
            completed,
            "SIGINT after success"
        );

        let mut own_exit = killed;
        own_exit.exit_code = Some(1);
        own_exit.settlement = ProcessSettlementOutcome::ExitedNaturally;
        assert_eq!(
            terminal_decision(own_exit),
            failed,
            "provider's own non-zero exit"
        );

        let mut already = own_exit;
        already.settlement = ProcessSettlementOutcome::AlreadyExited;
        assert_eq!(
            terminal_decision(already),
            failed,
            "already exited non-zero"
        );

        let mut no_success = killed;
        no_success.current_result = TerminalResult::None;
        assert_eq!(
            terminal_decision(no_success),
            failed,
            "kill with no terminal success"
        );

        let mut provider_error = killed;
        provider_error.current_result = TerminalResult::ProviderError;
        assert_eq!(
            terminal_decision(provider_error),
            failed,
            "provider error result"
        );

        let mut stalled = killed;
        stalled.break_reason = MonitorBreakReason::StallTimeout;
        stalled.stall_interrupted = true;
        assert_ne!(terminal_decision(stalled), completed, "stall kill");

        let mut halted = killed;
        halted.interrupt_requested = true;
        assert_ne!(terminal_decision(halted), completed, "halt");
    }

    /// Hub #3029: the reconciler stops the monitor because the provider child
    /// is gone. A final successful result followed by exit 0 is a finished
    /// turn; every other evidence keeps the interrupt.
    #[test]
    fn provider_exit_after_result_is_completed_and_every_other_exit_stays_interrupted() {
        let completed = TerminalDecision::Finalize(TerminalFinalizeDecision::completed());
        let interrupted = TerminalDecision::Finalize(TerminalFinalizeDecision::interrupted());
        let mut clean = evidence();
        clean.break_reason = MonitorBreakReason::Interrupted;
        clean.provider_exit_stop = true;
        clean.current_result = TerminalResult::Success;
        clean.exit_code = Some(0);
        assert_eq!(terminal_decision(clean), completed, "result then exit 0");

        let mut no_result = clean;
        no_result.current_result = TerminalResult::None;
        assert_eq!(
            terminal_decision(no_result),
            interrupted,
            "exit 0 before any result event"
        );

        let mut task_provider = clean;
        task_provider.exit_code = None;
        task_provider.exit_status_unreported = true;
        assert_eq!(
            terminal_decision(task_provider),
            completed,
            "#8374: a Harness task that finished after its result has no exit status"
        );
        task_provider.current_result = TerminalResult::None;
        assert_eq!(
            terminal_decision(task_provider),
            interrupted,
            "a task provider cut off before any result stays interrupted"
        );

        let mut nonzero = clean;
        nonzero.exit_code = Some(1);
        assert_eq!(terminal_decision(nonzero), interrupted, "non-zero exit");

        let mut signalled = clean;
        signalled.exit_code = Some(-1);
        assert_eq!(terminal_decision(signalled), interrupted, "signal exit");

        let mut unknown_exit = clean;
        unknown_exit.exit_code = None;
        assert_eq!(terminal_decision(unknown_exit), interrupted, "exit unknown");

        let mut halted = clean;
        halted.interrupt_requested = true;
        assert_eq!(terminal_decision(halted), interrupted, "halt");

        // A deploy cut-off, a manager action or an unnamed writer is not the
        // reconciler's provider-exit source.
        let mut deploy_cut_off = clean;
        deploy_cut_off.provider_exit_stop = false;
        assert_eq!(
            terminal_decision(deploy_cut_off),
            interrupted,
            "deploy cut-off"
        );

        let mut stalled = clean;
        stalled.stall_interrupted = true;
        assert_eq!(
            terminal_decision(stalled),
            TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
                AutofileCause::StallTimeout
            )),
            "stall"
        );

        let mut provider_error = clean;
        provider_error.current_result = TerminalResult::ProviderError;
        assert_eq!(
            terminal_decision(provider_error),
            interrupted,
            "provider error result"
        );
    }

    #[test]
    fn terminal_decision_result_truth_is_not_carried_stop_reason_metadata() {
        let mut no_current_result = evidence();
        no_current_result.received_any_event = false;
        no_current_result.received_meaningful_output = false;
        no_current_result.exit_code = None;
        assert_eq!(
            terminal_decision(no_current_result),
            TerminalDecision::Finalize(TerminalFinalizeDecision::failed(
                AutofileCause::NoMeaningfulOutput,
            )),
            "historical stop_reason is intentionally not an evidence field"
        );

        let mut current_success = no_current_result;
        current_success.received_any_event = true;
        current_success.current_result = TerminalResult::Success;
        assert_eq!(
            terminal_decision(current_success),
            TerminalDecision::Finalize(TerminalFinalizeDecision::completed())
        );
    }

    #[test]
    fn terminal_decision_none_exit_and_turn_ownership_cases() {
        let mut live = evidence();
        live.exit_code = None;
        live.process_alive = true;
        assert_eq!(
            terminal_decision(live),
            TerminalDecision::RetainRunning(TerminalRetentionReason::ProviderStillAlive)
        );

        let mut dead_task = evidence();
        dead_task.exit_code = None;
        dead_task.current_result = TerminalResult::Success;
        assert_eq!(
            terminal_decision(dead_task),
            TerminalDecision::Finalize(TerminalFinalizeDecision::completed())
        );

        let mut no_handle = dead_task;
        no_handle.process_handle_present = false;
        no_handle.settlement = ProcessSettlementOutcome::NoHandle;
        assert_eq!(
            terminal_decision(no_handle),
            TerminalDecision::Finalize(TerminalFinalizeDecision::completed())
        );

        let mut not_drained = dead_task;
        not_drained.stream_drained = false;
        assert_eq!(
            terminal_decision(not_drained),
            TerminalDecision::RetainRunning(TerminalRetentionReason::ProducerNotClosed)
        );

        let mut continuing = dead_task;
        continuing.supports_multi_turn = true;
        continuing.turn_outcome = TerminalTurnOutcome::Continued;
        assert_eq!(
            terminal_decision(continuing),
            TerminalDecision::RetainRunning(TerminalRetentionReason::TurnContinues)
        );

        let mut terminal_app_server = continuing;
        terminal_app_server.turn_outcome = TerminalTurnOutcome::Terminal;
        assert_eq!(
            terminal_decision(terminal_app_server),
            TerminalDecision::Finalize(TerminalFinalizeDecision::completed())
        );
    }
}
