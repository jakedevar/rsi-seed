//! Coalesced semantic notices and attributed retrieval of operator answers.
mod provider_window;
use super::Store;
use super::harness_manager_v2::{fingerprint, now, refused};
use super::manager_action_failure_escalation::ActionFailureFacts;
use super::manager_actions::{ManagerActionOperationV2, action_epic};
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::{
    harness_manager::{AgentManagerInboxRequestV1, HarnessManagerConfigV1, HarnessManagerNoticeV1},
    harness_manager_v2::*,
    rpc::WorkerSliceMemoryPressure,
    types::{PendingQuestion, Session, SessionKind, SessionStatus},
};
use rsid_core::manager_notice::{
    blocked_refusal_parts, intent_block_is_debounced, intent_overdue_ids,
    is_versioned_ledger_notice, ledger_notice_is_bookkeeping, stale_lead_is_repeat,
};
use rusqlite::{
    OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_RENDERED_NOTICES: i64 = 16;
const MAX_NOTICE_RECONCILIATION_BATCH: i64 = 256;
const MAX_NOTICE_RETRIEVAL_SCAN: i64 = 256;
const MAX_OBSOLETE_NOTICES_PER_JOB: i64 = 16;
const MAX_SCOPE_RETIREMENTS_PER_PASS: i64 = 8;
/// #1310: how long an unsettled notice for a seat with no live lineage waits
/// before background reconciliation retires it.
const ORPHANED_NOTICE_RETIREMENT_DAYS: i64 = 7;
const MAX_ORPHANED_NOTICES_PER_PASS: i64 = 64;
const MAX_NOTICE_QUESTION_BYTES: usize = 8192;
const MAX_NOTICE_RECORDS_PER_EPIC_PASS: i64 = 16;
const WORKER_PRESSURE_FULL_AVG60_THRESHOLD_PCT: f64 = 10.0;
const WORKER_PRESSURE_NOTICE_INTERVAL_MINUTES: i64 = 15;
const WORKER_PRESSURE_NOTICE_SUBJECT: &str = "worker_slice_pressure";

// #9145: literal `GLOB 'semantic:*'` lets SQLite range-seek `harness_manager_notices_subject_lookup`.
pub(crate) const PREVIOUS_SESSION_NOTICE_SQL: &str =
    "SELECT json_extract(state_json,'$.status') FROM harness_manager_notices
     WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
       AND kind='session_state' AND subject_id=?4
       AND subject_version GLOB 'semantic:*'
     ORDER BY sequence DESC LIMIT 1";

// #9145: literal `GLOB 'semantic:*'` lets SQLite range-seek `harness_manager_notices_subject_lookup`.
pub(crate) const SESSION_NOTICE_LATEST_SQL: &str =
    "SELECT sequence,subject_version,settled_at IS NOT NULL FROM harness_manager_notices
     WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
       AND kind='session_state' AND subject_id=?4
       AND subject_version GLOB 'semantic:*'
     ORDER BY sequence DESC LIMIT 1";

// #9145: literal `kind IN (...)` lets SQLite seek `harness_manager_v2_events_record_version`.
pub(crate) const STALE_LEAD_PRIOR_SQL: &str =
    "SELECT payload_json FROM harness_manager_v2_events prior
     WHERE prior.project_id=?1 AND prior.manager_session_id=?5 AND prior.scope_version=?6
       AND prior.kind IN ('intent','work','request','coordinator_error')
       AND prior.kind=?2 AND prior.record_key=?3 AND prior.row_version<?4
       AND json_extract(prior.payload_json,'$.state') IS NOT 'worker'
     ORDER BY prior.row_version DESC,prior.sequence DESC LIMIT 1";

// #9145: literal `kind IN (...)` lets SQLite seek `harness_manager_v2_events_record_version`.
pub(crate) const PARKED_INTENT_PRIOR_SQL: &str =
    "SELECT payload_json FROM harness_manager_v2_events prior
     WHERE prior.project_id=?1 AND prior.manager_session_id=?5 AND prior.scope_version=?6
       AND prior.kind IN ('intent','work','request','coordinator_error')
       AND prior.kind=?2 AND prior.record_key=?3 AND prior.row_version<?4
     ORDER BY prior.row_version DESC,prior.sequence DESC LIMIT 1";

// #9145: literal `kind IN (...)` lets both outer and `prior` seek `harness_manager_v2_events_record_version`.
pub(crate) const LEDGER_EVENT_AND_PRIOR_SQL: &str = "SELECT actor_session_id,
        CASE WHEN ?7 THEN (SELECT payload_json FROM harness_manager_v2_events prior
         WHERE prior.project_id=event.project_id
           AND prior.manager_session_id=event.manager_session_id
           AND prior.scope_version=event.scope_version
           AND prior.kind IN ('intent','work','request','coordinator_error')
           AND prior.kind=event.kind AND prior.record_key=event.record_key
           AND prior.row_version<event.row_version
         ORDER BY prior.row_version DESC,prior.sequence DESC LIMIT 1) END
     FROM harness_manager_v2_events event
     WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
       AND kind IN ('intent','work','request','coordinator_error')
       AND kind=?4 AND record_key=?5 AND row_version=?6
     ORDER BY sequence DESC LIMIT 1";

// #9145: seeks `harness_manager_v2_work_facts_notice_page` in key order without a temp sort.
pub(crate) const WORK_FACT_NOTICE_PAGE_SQL: &str =
    "SELECT record_key FROM harness_manager_v2_work_facts
     WHERE project_id=?1 AND epic_id=?2 AND kind='work'
       AND archived=0 AND record_key>?3
     ORDER BY record_key LIMIT ?4";
/// Subject prefix of the project-wide provider auth-failure notice (#1610).
const PROVIDER_AUTH_INVALID_SUBJECT_PREFIX: &str = "provider_auth_invalid:";
const PROVIDER_LOGIN_REQUIRED_SUBJECT_PREFIX: &str = "provider_login_required:";
/// Subject prefix of the project-wide provider CLI contract notice (#2755).
const PROVIDER_CONTRACT_DEGRADED_SUBJECT_PREFIX: &str = "provider_contract_degraded:";
/// Subject prefix of the project-wide OpenRouter spend notice (#3154):
/// `openrouter_spend:<warn|reached>`, versioned by the arming time.
const OPENROUTER_SPEND_SUBJECT_PREFIX: &str = "openrouter_spend:";
const MODEL_UNAVAILABLE_SUBJECT_PREFIX: &str = "model_unavailable:";
pub const ISSUE_WORKER_RESULT_PREFIX: &str = "issue_worker_result:";
const RUNAWAY_PROCESS_SUBJECT_PREFIX: &str = "runaway_process:";
const RUNAWAY_DISK_SUBJECT_PREFIX: &str = "runaway_disk:";
const PROVIDER_WINDOW_SUBJECT_PREFIX: &str = "provider_window:";
/// #2756: subject prefix of a worker's provider-session health notice
/// (`agent_mcp_unavailable`, `plugin_load_failed`); the subject is
/// `provider_session_health:<kind>:<session>`.
const PROVIDER_SESSION_HEALTH_SUBJECT_PREFIX: &str = "provider_session_health:";
/// The notice kinds [`Store::record_provider_session_health_notice`] accepts.
pub const PROVIDER_SESSION_HEALTH_KINDS: [&str; 3] = [
    "agent_mcp_unavailable",
    "plugin_load_failed",
    "provider_model_mismatch",
];
/// #2743: one project-wide notice per `qa` Issue the daemon files.
const QA_ISSUE_SUBJECT_PREFIX: &str = "qa_issue:";

impl Store {
    /// The one `to_manager` `ledger_change` row insert the project-wide notice
    /// producers share: the manager seat of `config` is the recipient, so the
    /// notice outlives a session rotation. The caller has already armed the
    /// watch (`ensure_manager_action_watch`) and refreshes the job afterwards.
    pub fn insert_ledger_notice(
        &self,
        config: &HarnessManagerConfigV1,
        job_id: Uuid,
        subject: impl AsRef<str>,
        version: impl AsRef<str>,
        state: &Value,
        recorded_at: &str,
    ) -> Result<()> {
        let (subject, version) = (subject.as_ref(), version.as_ref());
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?9,?9)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                subject,
                version,
                serde_json::to_string(state)?,
                recorded_at,
            ],
        )?;
        Ok(())
    }
}

/// Project-wide subjects shared by inbox ownership and seat carry-over. Satellite
/// reports have separate replay rules and are admitted separately by the inbox.
fn carried_project_ledger_subject(subject: &str) -> bool {
    subject == WORKER_PRESSURE_NOTICE_SUBJECT
        || subject == super::satellite_dispatch::SATELLITE_MESSAGE_FAILURE_NOTICE_SUBJECT
        || [
            PROVIDER_AUTH_INVALID_SUBJECT_PREFIX,
            PROVIDER_LOGIN_REQUIRED_SUBJECT_PREFIX,
            PROVIDER_CONTRACT_DEGRADED_SUBJECT_PREFIX,
            OPENROUTER_SPEND_SUBJECT_PREFIX,
            MODEL_UNAVAILABLE_SUBJECT_PREFIX,
            PROVIDER_WINDOW_SUBJECT_PREFIX,
            PROVIDER_SESSION_HEALTH_SUBJECT_PREFIX,
            "error_disposition:",
            QA_ISSUE_SUBJECT_PREFIX,
            super::intake_notice::OPERATOR_INTAKE_SUBJECT_PREFIX,
            super::operator_todo_notice::OPERATOR_TODO_CLOSED_SUBJECT_PREFIX,
            rsi_common::satellite_intake::INTAKE_NOTICE_SUBJECT_PREFIX,
            super::issue_result_landed::ISSUE_RESULT_LANDED_SUBJECT_PREFIX,
            ISSUE_WORKER_RESULT_PREFIX,
            super::issue_worker_launch_notice::ISSUE_WORKER_LAUNCH_ENDED_PREFIX,
            super::stranded_issue_worker::ISSUE_WORKER_STRANDED_PREFIX,
            super::worker_baton::WORKER_CONTEXT_CAP_SUBJECT_PREFIX,
            super::codegraph_failure_notice::CODEGRAPH_FAILURE_SUBJECT_PREFIX,
            rsi_common::disk_hold_report::DISK_HOLD_SUBJECT_PREFIX,
            // Daemon-written project notices (#6216): the owning seat must be
            // able to read and settle what the daemon routed to it.
            RUNAWAY_PROCESS_SUBJECT_PREFIX,
            RUNAWAY_DISK_SUBJECT_PREFIX,
            super::target_reclaim_sweep::SANDBOX_TARGET_RECLAIM_SUBJECT_PREFIX,
            super::manager_actions::issue_worker_capacity::CAPACITY_OVERRIDE_NOTICE_SUBJECT_PREFIX,
        ]
        .iter()
        .any(|prefix| subject.starts_with(prefix))
}

// Keep the executed statement shared with its physical-work regression. The
// route equalities precede sequence in V118, so LIMIT bounds the scanned page
// as well as the mutation count even with unrelated retained pending notices.
const RETIRE_OBSOLETE_MANAGER_NOTICE_ROUTE_SQL: &str =
    "UPDATE harness_manager_notices SET retired_at=?2
     WHERE id IN (
         SELECT id FROM harness_manager_notices
              INDEXED BY harness_manager_notices_pending_job_route_sequence
         WHERE job_id=?1 AND project_id=?3 AND manager_session_id=?4
           AND scope_version=?5 AND direction='to_manager'
           AND retired_at IS NULL AND settled_at IS NULL
         ORDER BY sequence LIMIT ?6
     )";

/// What [`Store::abandon_unconsumed_watch`] newly recorded.
#[derive(Debug, Default)]
pub struct DeliveryAbandonedRecord {
    /// The persisted health-fact event, when this call recorded it.
    pub health_event: Option<rsi_common::types::ConversationEvent>,
    /// Manager-notice transport to publish after commit, when queued.
    pub notice_job: Option<Uuid>,
}

struct BoundedQuestionWriter {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl BoundedQuestionWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(MAX_NOTICE_QUESTION_BYTES),
            overflowed: false,
        }
    }
}

impl std::io::Write for BoundedQuestionWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = MAX_NOTICE_QUESTION_BYTES.saturating_sub(self.bytes.len());
        if buf.len() > remaining {
            self.overflowed = true;
            return Err(std::io::Error::other(
                "manager notice question exceeds projection limit",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn manager_notice_question_projection(question: &Option<PendingQuestion>) -> Result<Value> {
    let mut writer = BoundedQuestionWriter::new();
    match serde_json::to_writer(&mut writer, question) {
        Ok(()) => return Ok(serde_json::from_slice(&writer.bytes)?),
        Err(error) if !writer.overflowed => return Err(error.into()),
        Err(_) => {}
    }
    Ok(json!({
        "state": "requires_session_view",
        "safe_error_class": "manager_question_requires_session_view",
        "question_count": question.as_ref().map_or(0, |pending| pending.questions.len()),
        "serialized_bytes_at_least": MAX_NOTICE_QUESTION_BYTES + 1,
        "projection_limit_bytes": MAX_NOTICE_QUESTION_BYTES,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ManagerActionNoticeFault {
    AfterWatch,
    AfterNotice,
    /// #2455: after the escalation's watch, before its notice.
    AfterEscalationWatch,
    /// #2455: after the escalation's notice, before the transport refresh.
    AfterEscalationNotice,
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static MANAGER_ACTION_NOTICE_FAIL_NEXT: std::cell::Cell<Option<ManagerActionNoticeFault>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn manager_action_notice_fail_next(point: ManagerActionNoticeFault) {
    MANAGER_ACTION_NOTICE_FAIL_NEXT.with(|slot| slot.set(Some(point)));
}

pub(super) fn manager_action_notice_fault(point: ManagerActionNoticeFault) -> Result<()> {
    #[cfg(any(test, feature = "test-seam"))]
    if MANAGER_ACTION_NOTICE_FAIL_NEXT
        .with(|slot| slot.get() == Some(point) && slot.take().is_some())
    {
        return Err(DaemonError::Store(format!(
            "injected manager action notice fault: {point:?}"
        )));
    }
    let _ = point;
    Ok(())
}

/// Test-only failure points inside the issue #648 atomic abandonment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryAbandonedFault {
    AfterRetirement,
    AfterHealthFact,
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static DELIVERY_ABANDONED_FAIL_NEXT: std::cell::Cell<Option<DeliveryAbandonedFault>> = const { std::cell::Cell::new(None) };
}

/// Notices the seat must act on and so must never hide behind a backlog (#2871):
/// a satellite RESULT or DEPLOY-READY report, a QA Issue and a worker
/// context cap. They wake an idle recipient on arrival even while older
/// delivered notices still await retrieval, and `AgentManagerInbox` returns them
/// ahead of routine notices so a one-page read cannot miss them. Fixed SQL
/// fragment over `harness_manager_notices` columns; the subjects match
/// `QA_ISSUE_SUBJECT_PREFIX`, `SATELLITE_REPORT_NOTICE_SUBJECT` and
/// `WORKER_CONTEXT_CAP_SUBJECT_PREFIX` (a test compares them); an operator
/// intake P1 (`operator_intake:`, #3787) is actionable too. Callers exclude
/// `ROUTINE_NOTICE_PREDICATE` too. Informational ENQUEUE reports never bypass a
/// delivered backlog, even after their digest expires (#3976): otherwise the
/// delivery tranche limit could turn one large digest into several wakes.
const ACTIONABLE_NOTICE_PREDICATE: &str = "(kind='ledger_change' AND (
        (subject_id='satellite_report' AND NOT (CASE WHEN json_valid(state_json)
            THEN COALESCE((json_extract(state_json,'$.informational_only')=1
                AND json_extract(state_json,'$.report_kind')='ENQUEUE'),0)
            ELSE 0 END))
        OR subject_id LIKE 'qa_issue:%'
        OR subject_id LIKE 'operator_intake:%'
        OR subject_id LIKE 'operator_todo_closed:%'
        OR subject_id LIKE 'worker_context_cap:%'
        OR subject_id LIKE 'issue_worker_launch_ended:%'
        OR subject_id LIKE 'issue_worker_stranded:%'))";

/// Routine notices that are visible on demand and do not currently justify a wake of
/// their own (#1675): a successful action receipt, a completed or pending
/// sandbox target reclaim, a successful operating-intent resume, and an Epic
/// intent-ledger bump whose projected state needs no manager action (#2322:
/// `worker`, `recovery_action`, `dependency_wait`, `monitoring`,
/// `status_only`), and a work or intent version bump that changes no state
/// (`coalesced`, #2506), an intent bump whose only delta is the volatile
/// `active_session_ids` / work row versions, and the state of a topology node
/// session (#2533: the execution's own settled/blocked notice covers it), and
/// a `review:*` notice of a review a topology node owns (#2606: the settled
/// wake's outcome digest carries the verdict; a standalone review still wakes),
/// a satellite ENQUEUE report the hub daemon takes in itself and the digest
/// notice of such an intake that needs no decision (#3345: `auto_intake`,
/// `needs_attention` false; a pre-merge review, a refusal or a stall still wakes),
/// informational satellite ENQUEUE reports and landed-result echoes
/// (#3976, #7215). These never wake the seat: they wait in the inbox digest
/// and ride the next wake or the seat's next read, however old they are (the
/// 30-minute digest deadline of #3976 is gone). RESULT reports can carry
/// time-critical READY notices, so they are not informational (#6012). DEPLOY-READY,
/// satellite report failures and intake records needing attention still wake.
/// An Epic intent `blocked` notice is routine until it has stayed the latest
/// state of that intent for `INTENT_BLOCKED_DEBOUNCE_SECS` (#2577); a
/// `worker`/other later notice supersedes it for good. A `stale_lead` intent
/// that returns after only `worker` versions with the same lead, reason and
/// overdue requests is `coalesced` too (#267): the manager was told once.
/// Failures, uncertain or unclassified actions, blocked,
/// paused, stale-lead, complete or resolved intents, other ledger kinds
/// (work, request, decision, coordinator errors), operator answers, mail and
/// worker caps still wake. A `capacity_override` launch notice (#689) is informational
/// and routine. A notice whose producer stamped `actionable: false`
/// ([`NOTICE_ACTIONABLE_FIELD`], #4528) is routine too: the one shared rule
/// for a notice the recipient can do nothing about. Fixed SQL fragment over
/// `harness_manager_notices` columns; malformed JSON and unrecognized valid
/// JSON count as wake-worthy.
pub(crate) const ROUTINE_NOTICE_PREDICATE: &str =
    "(CASE WHEN json_valid(state_json) THEN COALESCE((
        json_extract(state_json,'$.actionable')=0
        OR (kind='message' AND EXISTS(SELECT 1 FROM harness_manager_messages m
            WHERE m.id=subject_id AND m.request_fingerprint GLOB 'manager-info:v1:*'))
        OR (kind='action_result' AND json_extract(state_json,'$.state')='succeeded')
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind')
            IN ('sandbox_target_reclaim','intent_resumed','seat_replay_digest',
             'capacity_override'))
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind')='intent'
            AND json_extract(state_json,'$.payload.state')
            IN ('worker','recovery_action','dependency_wait','monitoring','status_only'))
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind') IN ('work','intent')
            AND json_extract(state_json,'$.coalesced')=1)
        OR (kind='session_state' AND json_extract(state_json,'$.coalesced')=1)
        OR (kind='ledger_change' AND subject_id LIKE 'review:%'
            AND json_extract(state_json,'$.topology_owned')=1)
        OR (kind='ledger_change'
            AND ((subject_id='satellite_report'
                  AND json_extract(state_json,'$.informational_only')=1
                  AND json_extract(state_json,'$.report_kind')='ENQUEUE')
                 OR (json_extract(state_json,'$.record_kind')='issue_result_landed'
                     AND COALESCE(json_extract(state_json,'$.needs_attention'),0)=0)))
        OR (kind='ledger_change' AND subject_id LIKE 'satellite_intake:%'
            AND json_extract(state_json,'$.needs_attention')=0)
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind')='intent'
            AND json_extract(state_json,'$.payload.state')='blocked'
            AND json_extract(state_json,'$.debounce_until_unix') IS NOT NULL
            AND (json_extract(state_json,'$.debounce_until_unix')
                    > CAST(strftime('%s','now') AS INTEGER)
                 OR EXISTS(SELECT 1 FROM harness_manager_notices later
                           WHERE later.job_id=harness_manager_notices.job_id
                             AND later.kind=harness_manager_notices.kind
                             AND later.subject_id=harness_manager_notices.subject_id
                             AND later.sequence>harness_manager_notices.sequence
                             AND later.retired_at IS NULL
                             AND COALESCE(json_extract(later.state_json,'$.coalesced'),0)=0)))
    ), 0) ELSE 0 END)";

/// Notices a manager's per-hour turn budget may coalesce into a later turn
/// (#4021): the state of a lead that is not failed, waiting on approval, asking
/// a question or lost, `work` ledger rows, and an Epic intent whose state is
/// not `blocked` or `stale_lead`. Everything else (mail, operator answers,
/// failed or uncertain actions, requests, decisions, satellite and queue
/// outcomes, reviews, intake, worker caps) is urgent and delivers past a spent
/// budget. An `ACTIONABLE_NOTICE_PREDICATE` notice is never deferrable. Same
/// columns as `ROUTINE_NOTICE_PREDICATE`; malformed or unrecognized JSON is
/// urgent.
const BUDGET_DEFERRABLE_NOTICE_PREDICATE: &str = "(CASE WHEN json_valid(state_json) THEN COALESCE((
        (kind='session_state'
            AND COALESCE(json_extract(state_json,'$.lead_lost'),0)=0
            AND json_extract(state_json,'$.recovery_code') IS NULL
            AND json_extract(state_json,'$.question') IS NULL
            AND COALESCE(json_extract(state_json,'$.status'),'')
                NOT IN ('Failed','WaitingApproval'))
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind')='work')
        OR (kind='ledger_change' AND json_extract(state_json,'$.record_kind')='intent'
            AND COALESCE(json_extract(state_json,'$.payload.state'),'')
                IN ('paused','complete','resolved','worker','recovery_action',
                    'dependency_wait','monitoring','status_only'))
    ), 0) ELSE 0 END)";

/// An Epic intent `blocked` notice still inside its debounce window and not
/// yet superseded by a later notice for the same intent (#2577).
/// It cannot wake now, but keeps the transport armed until the window ends.
/// Same columns as `ROUTINE_NOTICE_PREDICATE`.
pub(crate) const DEBOUNCING_NOTICE_PREDICATE: &str =
    "(CASE WHEN json_valid(state_json) THEN COALESCE((
        (kind='ledger_change' AND json_extract(state_json,'$.record_kind')='intent'
        AND json_extract(state_json,'$.payload.state')='blocked'
        AND json_extract(state_json,'$.debounce_until_unix')
            > CAST(strftime('%s','now') AS INTEGER)
        AND NOT EXISTS(SELECT 1 FROM harness_manager_notices later
                       WHERE later.job_id=harness_manager_notices.job_id
                         AND later.kind=harness_manager_notices.kind
                         AND later.subject_id=harness_manager_notices.subject_id
                         AND later.sequence>harness_manager_notices.sequence
                         AND later.retired_at IS NULL
                         AND COALESCE(json_extract(later.state_json,'$.coalesced'),0)=0))
    ), 0) ELSE 0 END)";

/// #4528: the one actionability rule every notice producer shares. A notice
/// state that carries `"actionable": false` names something its recipient
/// cannot act on (a disk hold the running builds explain, re-delivered mail the
/// recipient already read): it is recorded, readable in `AgentManagerInbox`
/// and rides the next real wake, but never wakes on its own
/// (`ROUTINE_NOTICE_PREDICATE`). A producer states why under
/// [`NOTICE_ROUTINE_REASON_FIELD`]. A missing field keeps the kind's own rule.
pub const NOTICE_ACTIONABLE_FIELD: &str = "actionable";
/// Why a producer marked its notice not actionable (free text, bounded).
pub const NOTICE_ROUTINE_REASON_FIELD: &str = "routine_reason";

/// #4553: how long a delivered notice that its recipient has not yet retrieved
/// keeps later notices on the same transport from waking it again. Within the
/// window the recipient is still in, or just finished, the turn the delivery
/// opened and reads every later subject on the same inbox pass. A turn that
/// ended without reading the inbox must not silence the transport forever:
/// past the window, a new wake-worthy notice owes its own wake (the latch is
/// bounded, never permanent). Fixed policy, like the digest window.
pub(crate) const MANAGER_NOTICE_REWAKE_SECS: i64 = 10 * 60;

const ROUTINE_DIGEST_MAX_KINDS: usize = 8;

// #8501: the wake digest calls exactly these rows settled, so delivery settles exactly these.
fn digested_notice_filter() -> String {
    format!(
        "job_id=?1 AND retired_at IS NULL AND settled_at IS NULL AND delivered_at IS NULL
         AND {ROUTINE_NOTICE_PREDICATE} AND NOT {DEBOUNCING_NOTICE_PREDICATE}"
    )
}

/// Superseded `work` / `intent` ledger notices retired per inbox read (#309).
const SUPERSEDED_LEDGER_NOTICE_BATCH: i64 = 512;

/// Seconds an Epic intent must stay `blocked` before it wakes the manager
/// (#2577). Topology node turnover flips the intent `worker` <-> `blocked`
/// between nodes with nothing for the manager to do; a block that outlives
/// this window with no successor is real.
const INTENT_BLOCKED_DEBOUNCE_SECS: i64 = 120;

/// Digest window stamped as `digest_until_unix` on informational satellite ENQUEUE
/// reports and landed-result echoes (#3976). Since #7215 no classifier reads the
/// stamp: such a notice never wakes the seat, whatever its age. Kept so stored
/// rows and the stamp readers stay unchanged.
pub const MANAGER_NOTICE_DIGEST_SECS: i64 = 30 * 60;

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static INTENT_DEBOUNCE_OVERRIDE: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// The debounce a new blocked-intent notice gets (a test may override it).
fn intent_blocked_debounce_secs() -> i64 {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(secs) = INTENT_DEBOUNCE_OVERRIDE.with(std::cell::Cell::get) {
        return secs;
    }
    INTENT_BLOCKED_DEBOUNCE_SECS
}

const MAX_BLOCKED_REFUSAL_SCAN: i64 = 256;

const BLOCKED_REFUSAL_PRIOR_EVENTS_SQL: &str =
    "SELECT row_version,payload_json FROM harness_manager_v2_events prior
      INDEXED BY harness_manager_v2_events_intent_record_version
     WHERE prior.project_id=?1 AND prior.manager_session_id=?2 AND prior.scope_version=?3
       AND prior.kind='intent' AND prior.record_key=?4 AND prior.row_version<?5
     ORDER BY prior.row_version DESC,prior.sequence DESC LIMIT ?6";

const BLOCKED_REFUSAL_NOTICE_STATUS_SQL: &str = "SELECT
       (n.retrieved_at IS NOT NULL
        AND n.delivered_at IS NOT n.retrieved_at
        AND EXISTS(SELECT 1 FROM harness_manager_notice_payload_reads r
                   WHERE r.notice_id=n.id)),
       (n.settled_at IS NULL AND n.delivered_at IS NULL
        AND COALESCE(json_extract(n.state_json,'$.coalesced'),0)=0),
       (COALESCE(json_extract(n.state_json,'$.coalesced'),0)=0)
     FROM harness_manager_notices n
      INDEXED BY harness_manager_notices_subject_lookup
     WHERE n.kind='ledger_change' AND n.subject_id=?1 AND n.subject_version=?2
       AND n.project_id=?3 AND n.manager_session_id=?4 AND n.scope_version=?5
       AND n.epic_id=?6 AND n.direction='to_manager' AND n.source_session_id=?7
       AND n.retired_at IS NULL
       AND json_extract(n.state_json,'$.carried_over') IS NULL
     LIMIT 1";

/// What the manager is told about a `qa` Issue the daemon filed (#2743).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaIssueNotice {
    pub issue_number: i64,
    pub title: String,
    /// #8624: `test_red`, `coverage_incomplete` or `load_suspected`.
    pub outcome: &'static str,
    /// The rolling SHA the run (or the gate's base run) tested.
    pub rolling_sha: String,
    pub failing_tests: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerNoticeSeatState {
    Running {
        last_event_at: Option<DateTime<Utc>>,
    },
    Completed {
        turn_ended_at: DateTime<Utc>,
    },
    Unavailable,
}

/// Intent states whose notice needs no manager decision when a new seat or
/// lead only inherits them (#3780). `blocked`, `stale_lead` and any other
/// state still reaches the seat as its own notice.
const OPERATOR_QUESTION_RENOTICE_SECONDS: i64 = 2 * 60 * 60;

const REPLAY_ROUTINE_INTENT_STATES: [&str; 8] = [
    "worker",
    "recovery_action",
    "dependency_wait",
    "monitoring",
    "status_only",
    "paused",
    "complete",
    "parked",
];

/// Most actionable record names a replay digest lists.
const REPLAY_DIGEST_MAX_NAMED: usize = 16;

/// Subject and record kind of the one routine digest of inherited records.
pub(crate) const SEAT_REPLAY_DIGEST_SUBJECT: &str = "seat_replay_digest";

/// Whether a stored RFC3339 stamp is strictly earlier than `baseline`. An
/// unparseable stamp is never "earlier", so it keeps its ordinary notice.
fn stamp_predates(stamp: &str, baseline: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(stamp).is_ok_and(|at| at.with_timezone(&Utc) < baseline)
}

/// Whether a ledger record that predates the current seat or lead still needs
/// the manager (#3780). Only a replay of a routine intent state, or a `work`
/// row with no acceptance waiting on the manager, is digest-only; requests,
/// coordinator errors and every other state keep their own notice.
fn inherited_record_needs_action(record: &super::harness_manager_v2::ManagerRecordV2) -> bool {
    match record.kind.as_str() {
        "intent" => {
            !record.payload["state"]
                .as_str()
                .is_some_and(|state| REPLAY_ROUTINE_INTENT_STATES.contains(&state))
                || !intent_overdue_ids(&record.payload).is_empty()
        }
        "work" => !record.payload["pending_acceptance"].is_null(),
        _ => true,
    }
}

/// What one reconciliation pass folded into the seat-replay digest (#3780).
#[derive(Default)]
struct ReplayDigest {
    epics: std::collections::BTreeMap<Uuid, ReplayDigestEpic>,
    skipped: u64,
    pending_decision_count: usize,
    named_decisions: Vec<super::PendingDecisionSummary>,
}

struct ReplayDigestEpic {
    lead_session_id: Uuid,
    lead_status: SessionStatus,
    baseline: DateTime<Utc>,
    /// Inherited records that kept their own (actionable) notice.
    actionable: Vec<String>,
    actionable_count: usize,
}

impl ReplayDigest {
    fn epic(
        &mut self,
        epic: Uuid,
        lead: &Session,
        baseline: DateTime<Utc>,
    ) -> &mut ReplayDigestEpic {
        self.epics.entry(epic).or_insert_with(|| ReplayDigestEpic {
            lead_session_id: lead.id,
            lead_status: lead.status,
            baseline,
            actionable: Vec::new(),
            actionable_count: 0,
        })
    }
}

#[cfg(any(test, feature = "test-seam"))]
impl Store {
    /// Fail this thread's next issue #648 abandonment after the watch row is
    /// retired, before the health fact (the whole transaction rolls back).
    pub fn fail_next_delivery_abandonment_after_retirement() {
        DELIVERY_ABANDONED_FAIL_NEXT
            .with(|slot| slot.set(Some(DeliveryAbandonedFault::AfterRetirement)));
    }

    /// Fail this thread's next issue #648 abandonment after the health fact,
    /// before the manager notice (the whole transaction rolls back).
    pub fn fail_next_delivery_abandonment_after_health_fact() {
        DELIVERY_ABANDONED_FAIL_NEXT
            .with(|slot| slot.set(Some(DeliveryAbandonedFault::AfterHealthFact)));
    }
}

// `Result` and non-const are needed by the test-only failure branch.
#[allow(clippy::unnecessary_wraps, clippy::missing_const_for_fn)]
fn delivery_abandoned_fault(point: DeliveryAbandonedFault) -> Result<()> {
    #[cfg(any(test, feature = "test-seam"))]
    if DELIVERY_ABANDONED_FAIL_NEXT.with(|slot| slot.get() == Some(point) && slot.take().is_some())
    {
        return Err(DaemonError::Store(format!(
            "injected delivery abandonment fault: {point:?}"
        )));
    }
    let _ = point;
    Ok(())
}

#[derive(Debug)]
struct StoredNotice {
    public: HarnessManagerNoticeV1,
    job_id: Uuid,
}

fn is_work_or_intent_ledger_notice(notice: &HarnessManagerNoticeV1) -> bool {
    notice.kind == "ledger_change"
        && notice.direction == "to_manager"
        && matches!(
            notice.state.get("record_kind").and_then(Value::as_str),
            Some("work" | "intent")
        )
}

const NOTICE_COLUMNS: &str = "id,sequence,epic_id,direction,kind,subject_id,subject_version,
     source_session_id,recipient_session_id,state_json,recorded_at,queued_at,
     delivered_at,retrieved_at,settled_at,job_id";

fn read_notice(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredNotice> {
    fn id(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
        let text: String = row.get(column)?;
        Uuid::parse_str(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    }
    fn at(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<DateTime<Utc>> {
        let text: String = row.get(column)?;
        super::parse_timestamp(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error)),
            )
        })
    }
    fn maybe_at(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<DateTime<Utc>>> {
        row.get::<_, Option<String>>(column)?
            .map(|text| {
                super::parse_timestamp(&text).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        column,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::other(error)),
                    )
                })
            })
            .transpose()
    }
    let source: Option<String> = row.get(7)?;
    let state: String = row.get(9)?;
    let mut state: Value = serde_json::from_str(&state).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(error))
    })?;
    if state["continue_with"]["verb"] == "AgentManagerLaunchIssueWorker" {
        let retired = super::stranded_issue_worker::STRANDED_RETIRED_ACTION;
        state["continue_with"] = json!({ "action": retired });
        if let Some(detail) = state["detail"]
            .as_str()
            .and_then(|detail| detail.split_once("AgentManagerLaunchIssueWorker"))
            .map(|(head, _)| format!("{head}{retired}"))
        {
            state["detail"] = Value::String(detail);
        }
    }
    Ok(StoredNotice {
        public: HarnessManagerNoticeV1 {
            notice_id: id(row, 0)?,
            sequence: row.get(1)?,
            epic_id: row
                .get::<_, Option<String>>(2)?
                .map(|value| Uuid::parse_str(&value))
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
            direction: row.get(3)?,
            kind: row.get(4)?,
            subject_id: row.get(5)?,
            subject_version: row.get(6)?,
            source_session_id: source
                .map(|value| Uuid::parse_str(&value))
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        7,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
            recipient_session_id: id(row, 8)?,
            state,
            state_summary: None,
            recorded_at: at(row, 10)?,
            queued_at: at(row, 11)?,
            delivered_at: maybe_at(row, 12)?,
            retrieved_at: maybe_at(row, 13)?.unwrap_or_else(Utc::now),
            settled_at: maybe_at(row, 14)?.unwrap_or_else(Utc::now),
        },
        job_id: id(row, 15)?,
    })
}

impl Store {
    pub fn manager_notice_job_for_subject(
        &self,
        kind: &str,
        subject_id: &str,
        subject_version: &str,
    ) -> Result<Option<Uuid>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT job_id FROM harness_manager_notices
             WHERE kind=?1 AND subject_id=?2 AND subject_version=?3
               AND retired_at IS NULL AND settled_at IS NULL AND delivered_at IS NULL
             ORDER BY sequence DESC LIMIT 1",
                params![kind, subject_id, subject_version],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|value| {
            Uuid::parse_str(&value).map_err(|_| refused("manager_invalid_stored_identity"))
        })
        .transpose()
    }

    fn insert_manager_notice(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
        to_manager: bool,
        kind: &str,
        subject_id: &str,
        subject_version: &str,
        source_session_id: Option<Uuid>,
        state: &Value,
        event_wake: bool,
    ) -> Result<Option<Uuid>> {
        // An event wake routes to the seat, not through an Epic lead (#3240: a
        // topology review Epic may have none), so only the lead-routed notice
        // requires one.
        let lead = if event_wake {
            self.manager_lead(config.project_id, epic).ok()
        } else {
            Some(self.manager_lead(config.project_id, epic)?)
        };
        let (job_id, route_source, recipient) = if let Some(lead) =
            lead.as_ref().filter(|_| !event_wake)
        {
            let (job, source, target, _) = self.manager_watch_identity(config, lead, to_manager)?;
            (job, source, target)
        } else {
            self.manager_action_watch_identity(config)
        };
        if route_source == recipient && !event_wake {
            return Ok(None);
        }
        let existing_unsettled: Option<bool> = self
            .conn
            .query_row(
                "SELECT retired_at IS NULL AND settled_at IS NULL FROM harness_manager_notices
             WHERE job_id=?1 AND kind=?2 AND subject_id=?3 AND subject_version=?4",
                params![job_id.to_string(), kind, subject_id, subject_version],
                |row| row.get(0),
            )
            .optional()?;
        if existing_unsettled.is_some() {
            // Reconciliation is also restart recovery. Restore a disabled
            // transport from retained notice state without manufacturing a
            // new notice. Another subject on this coalesced job may still be
            // pending even when this exact subject was already retrieved. Do
            // not refresh an already-enabled row: the scheduler captures its
            // due instant before reconciliation, and moving that instant
            // forward on every pass would starve delivery forever.
            if self.manager_watch_delivery_state(job_id)?.is_some()
                && self
                    .get_scheduled_job(&job_id)?
                    .is_none_or(|job| !job.enabled)
            {
                if event_wake {
                    self.ensure_manager_action_watch(config, subject_version)?;
                } else if let Some(lead) = lead.as_ref() {
                    self.ensure_manager_watch(config, lead, to_manager, subject_version, false)?;
                }
                self.refresh_manager_notice_job(job_id)?;
            }
            return Ok(None);
        }
        // Automatic manager-facing notices remain durable even when all 64
        // transport slots are occupied. The deterministic job identity can be
        // recorded before its scheduled row exists; reconciliation creates the
        // transport when a slot becomes available. Lead-facing mail retains
        // ensure_manager_watch's explicit capacity refusal and transaction
        // rollback.
        if event_wake {
            self.ensure_manager_action_watch(
                config,
                &format!("{kind}:{subject_id}:{subject_version}"),
            )?;
        } else if let Some(lead) = lead.as_ref() {
            self.ensure_manager_watch(config, lead, to_manager, subject_version, false)?;
        }
        let direction = if to_manager { "to_manager" } else { "to_lead" };
        let recorded_at = now();
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                epic.to_string(),
                direction,
                source_session_id.map(|id| id.to_string()),
                recipient.to_string(),
                kind,
                subject_id,
                subject_version,
                serde_json::to_string(state)?,
                recorded_at
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(Some(job_id))
    }

    /// Whether the newest `session_state` notice of this lead in the current
    /// scope reports it `Completed` (#4010): a later notice with the same
    /// status differs only in its semantic hash.
    fn previous_session_notice_was_completed(
        &self,
        config: &HarnessManagerConfigV1,
        lead: Uuid,
    ) -> Result<bool> {
        let status: Option<Option<String>> = self
            .conn
            .query_row(
                PREVIOUS_SESSION_NOTICE_SQL,
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    lead.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(status.flatten().as_deref() == Some("Completed"))
    }

    pub(crate) fn record_manager_session_notice(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
    ) -> Result<Option<Uuid>> {
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        let event_sequence: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM conversation_events WHERE session_id=?1",
            [lead.id.to_string()],
            |row| row.get(0),
        )?;
        let model_invocation_id: Option<String> = self.conn.query_row(
            "SELECT model_invocation_id FROM sessions WHERE id=?1",
            [lead.id.to_string()],
            |row| row.get(0),
        )?;
        let question = manager_notice_question_projection(&lead.pending_question)?;
        let mut state = json!({
            "session_id":lead.id,
            "epic_id":epic,
            "status":lead.status,
            "stop_reason":lead.stop_reason,
            "question":question.clone(),
            "model_invocation_id":model_invocation_id,
            "event_sequence":event_sequence,
            "session_updated_at":lead.updated_at,
        });
        if lead.status == SessionStatus::Failed {
            state["lead_lost"] = json!(true);
            state["lead_session_id"] = json!(lead.id);
            state["cause"] = json!("failed");
        }
        // #2533: a topology node session's state change is covered by its
        // execution's settled / blocked notice. Keep it readable in the inbox
        // but never wake the manager for it (a pending question still wakes).
        if lead.topology_node_id.is_some() && lead.pending_question.is_none() {
            state["coalesced"] = json!(true);
        }
        // #3780/#4010: a Completed lead with no question asks nothing of the
        // manager. It is only news the first time the seat sees it finish. A
        // Completed lead the seat inherited (last touched before this scope)
        // and one whose previous notice was already Completed (only the
        // failure-class hash moved) stay readable but never wake the seat.
        if lead.status == SessionStatus::Completed
            && lead.pending_question.is_none()
            && (lead.updated_at < config.updated_at
                || self.previous_session_notice_was_completed(config, lead.id)?)
        {
            state["coalesced"] = json!(true);
        }
        // Transcript traffic, invocation IDs and timestamps are not manager
        // actions. A refusal is identified by its stable class, so retries of
        // the same failed state wake the manager only once.
        let failure_class = lead.stop_reason.as_deref().map(|reason| {
            let mut parts = reason.split(':');
            let first = parts.next().unwrap_or_default();
            match parts.next() {
                Some(second) => format!("{first}:{second}"),
                None => first.to_string(),
            }
        });
        let semantic = fingerprint(&json!({
            "status": lead.status,
            "failure_class": failure_class,
            "question": question,
        }))?;
        let prefix = format!("semantic:{semantic}:");
        // SAVEPOINT also composes with terminal archival's outer transaction.
        // Retiring the obsolete pending wake and inserting its replacement is
        // atomic; delivered notices remain immutable history.
        self.conn
            .execute_batch("SAVEPOINT manager_session_notice")?;
        let result = (|| {
            let latest: Option<(i64, String, bool)> = self
                .conn
                .query_row(
                    SESSION_NOTICE_LATEST_SQL,
                    params![
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        lead.id.to_string()
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((_, version, settled)) = latest.as_ref()
                && version.starts_with(&prefix)
            {
                if *settled {
                    // Retrieval acknowledged this exact semantic state. A
                    // later reconciliation must not create another wake, even
                    // if the deterministic route has changed since delivery.
                    return Ok(None);
                }
                // Re-enter the existing notice path so restart recovery can
                // restore a disabled transport for an unsettled row.
                return self.insert_manager_notice(
                    config,
                    epic,
                    true,
                    "session_state",
                    &lead.id.to_string(),
                    version,
                    Some(lead.id),
                    &state,
                    false,
                );
            }
            self.conn.execute(
                "UPDATE harness_manager_notices SET retired_at=?5
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND kind='session_state' AND subject_id=?4
                   AND subject_version GLOB 'semantic:*'
                   AND retired_at IS NULL AND settled_at IS NULL AND delivered_at IS NULL",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    lead.id.to_string(),
                    now()
                ],
            )?;
            let version = format!("{prefix}{}", latest.map_or(0, |(sequence, _, _)| sequence));
            self.insert_manager_notice(
                config,
                epic,
                true,
                "session_state",
                &lead.id.to_string(),
                &version,
                Some(lead.id),
                &state,
                false,
            )
        })();
        match result {
            Ok(job) => {
                self.conn.execute_batch("RELEASE manager_session_notice")?;
                Ok(job)
            }
            Err(error) => {
                self.conn.execute_batch(
                    "ROLLBACK TO manager_session_notice; RELEASE manager_session_notice",
                )?;
                Err(error)
            }
        }
    }

    /// One durable recovery notice per refused provider thread. The manager
    /// uses its normal guarded `retry_lead` action, so policy budgets and pauses
    /// remain authoritative even when the scheduled resume is retired.
    pub fn record_manager_transcript_refusal_notice(
        &self,
        session_id: Uuid,
        error_class: &str,
    ) -> Result<Option<Uuid>> {
        let Some(lead) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let Some((config, epic)) = self.delivery_abandoned_notice_route(&lead)? else {
            return Ok(None);
        };
        let thread = lead.claude_session_id.as_deref().unwrap_or("unknown");
        self.insert_manager_notice(
            &config,
            epic,
            true,
            "session_state",
            &session_id.to_string(),
            &format!("transcript_unresumable:{thread}"),
            Some(session_id),
            &json!({
                "lead_session_id": session_id,
                "epic_id": epic,
                "recovery_code": "codex_transcript_unresumable",
                "error_class": error_class,
                "next_action": "retry_lead",
            }),
            false,
        )?;
        Ok(config.current_session_id)
    }

    /// #652: one durable notice per terminal sandbox-custody refusal of a
    /// scheduled resume or watch delivery to a manager-covered lead (for
    /// example `cleanup_failed` after a restart kept only a path-only sandbox
    /// candidate). The refusal cannot clear by retrying and no provider
    /// process starts, so without this the Epic strands behind a log line.
    /// Keyed by `(lead, custody_refused:<code>)`, so repeated firings never
    /// duplicate it. Returns whether a notice is pending for the lead; `false`
    /// means the error is not a terminal custody refusal or the session is
    /// not a manager-covered lead. Never touches the sandbox.
    pub fn record_manager_custody_refusal_notice(
        &self,
        session_id: Uuid,
        error: &DaemonError,
    ) -> Result<bool> {
        let Some((code, recovery)) = terminal_custody_refusal(error) else {
            return Ok(false);
        };
        let Some(lead) = self.get_session(session_id)? else {
            return Ok(false);
        };
        let Some((config, epic)) = self.delivery_abandoned_notice_route(&lead)? else {
            return Ok(false);
        };
        self.insert_manager_notice(
            &config,
            epic,
            true,
            "session_state",
            &session_id.to_string(),
            &format!("custody_refused:{code}"),
            Some(session_id),
            &json!({
                "lead_session_id": session_id,
                "epic_id": epic,
                "recovery_code": format!("sandbox_custody:{code}"),
                "custody_recovery": recovery,
                "next_action": "inspect_lead",
            }),
            false,
        )?;
        Ok(true)
    }

    /// One durable notice per scheduled (or exhausted) transient heal of a
    /// lead (#1015). Keyed by `(session, transient_heal_*:<attempt>)`, so a
    /// repeated reconcile pass never duplicates it. Returns whether the
    /// session is a manager-covered lead; `false` means the caller owns the
    /// child-path notice.
    pub fn record_manager_heal_notice(
        &self,
        session_id: Uuid,
        version: &str,
        state: &Value,
    ) -> Result<bool> {
        let Some(lead) = self.get_session(session_id)? else {
            return Ok(false);
        };
        let Some((config, epic)) = self.delivery_abandoned_notice_route(&lead)? else {
            return Ok(false);
        };
        let mut state = state.clone();
        if let Some(object) = state.as_object_mut() {
            object.insert("lead_session_id".into(), json!(session_id));
            object.insert("epic_id".into(), json!(epic));
        }
        self.insert_manager_notice(
            &config,
            epic,
            true,
            "session_state",
            &session_id.to_string(),
            version,
            Some(session_id),
            &state,
            false,
        )?;
        Ok(true)
    }

    /// Route one durable DRAIN state notice to each appointed manager with a
    /// live lead. Reuse the released `session_state` kind; its state retains the
    /// full per-session drain snapshot for inbox retrieval after restart.
    pub fn record_daemon_drain_notices(&self, boot_id: Uuid, snapshot: &Value) -> Result<usize> {
        self.record_daemon_state_notices(&format!("drain:{boot_id}"), "daemon_drain", snapshot)
    }

    /// #2561: route one durable notice per appointed manager that the
    /// supervisor force-ended a wedged daemon shutdown. `incident_key` makes a
    /// replay of the same incident idempotent.
    pub fn record_daemon_forced_shutdown_notices(
        &self,
        incident_key: &str,
        incident: &Value,
    ) -> Result<usize> {
        self.record_daemon_state_notices(
            &format!("forced_shutdown:{incident_key}"),
            "daemon_forced_shutdown",
            incident,
        )
    }

    fn record_daemon_state_notices(
        &self,
        dedupe_key: &str,
        field: &str,
        payload: &Value,
    ) -> Result<usize> {
        let mut statement = self
            .conn
            .prepare("SELECT project_id FROM harness_manager_scopes ORDER BY project_id")?;
        let projects = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut recorded = 0;
        for project in projects {
            let project = Uuid::parse_str(&project)
                .map_err(|error| DaemonError::Store(format!("invalid manager project: {error}")))?;
            let Some(config) = self.get_harness_manager(project)? else {
                continue;
            };
            for epic in &config.epic_ids {
                let Ok(lead) = self.manager_lead(project, *epic) else {
                    continue;
                };
                let mut state = json!({
                    "session_id":lead.id,
                    "status":lead.status,
                });
                state[field] = payload.clone();
                if self
                    .insert_manager_notice(
                        &config,
                        *epic,
                        true,
                        "session_state",
                        &lead.id.to_string(),
                        dedupe_key,
                        Some(lead.id),
                        &state,
                        false,
                    )?
                    .is_some()
                {
                    recorded += 1;
                }
                break;
            }
        }
        Ok(recorded)
    }

    /// One actionable notice per rotation settlement, independent of the
    /// predecessor's in-memory completed-session snapshot. Repeated settlement
    /// and restart recovery reuse the same notice and transport.
    #[allow(clippy::too_many_arguments)]
    pub fn record_manager_rotation_failure_notice(
        &self,
        session_id: Uuid,
        rotation_id: &str,
        code: &str,
        successor: Option<Uuid>,
        disposition: &str,
        recovery: &str,
    ) -> Result<Option<Uuid>> {
        let Some(lead) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let Some((config, epic)) = self.delivery_abandoned_notice_route(&lead)? else {
            return Ok(None);
        };
        self.insert_manager_notice(
            &config,
            epic,
            true,
            "session_state",
            &session_id.to_string(),
            &format!("rotation:{rotation_id}:{disposition}"),
            Some(session_id),
            &json!({
                "lead_session_id": session_id,
                "epic_id": epic,
                "rotation_id": rotation_id,
                "refusal_code": code,
                "successor_id": successor,
                "disposition": disposition,
                "recovery": recovery,
                "next_action": "inspect_lead",
            }),
            false,
        )
    }

    /// Capture the final exact session state while the Epic still names this
    /// lead. Auto-archive may remove that live pointer immediately afterwards;
    /// the retained notice and its deterministic route remain the retry owner.
    pub fn record_manager_terminal_notice_before_archive(
        &self,
        lead: &Session,
    ) -> Result<Option<Uuid>> {
        if !matches!(
            lead.status,
            SessionStatus::Completed
                | SessionStatus::Failed
                | SessionStatus::Interrupted
                | SessionStatus::WaitingApproval
        ) {
            return Ok(None);
        }
        let (Some(project), Some(epic)) = (lead.project_id, lead.parent_id) else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none() || !self.manager_config_covers_epic(&config, epic)? {
            return Ok(None);
        }
        let Ok(current_lead) = self.manager_lead(project, epic) else {
            return Ok(None);
        };
        if current_lead.id != lead.id {
            return Ok(None);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let job = self.record_manager_session_notice(&config, lead)?;
        transaction.commit()?;
        Ok(job)
    }

    /// #4178: the current seat continued (or fresh-relaunched) its Epic lead.
    /// The lead is live under this seat from now on, so its next terminal
    /// state is news even when the seat inherited it Completed (#3780) or
    /// already read an identical Completed notice: a session notice keyed by
    /// semantic state would otherwise dedupe the continued run's completion
    /// into the old one and the seat would never wake. Recording the
    /// restarted state breaks that chain and arms the dedicated `to_manager`
    /// terminal watch, which fires only when the lead next stops. Returns
    /// whether that watch is armed and enabled.
    pub fn record_manager_lead_continued_notice(
        &self,
        manager_session_id: Uuid,
        lead_id: Uuid,
    ) -> Result<bool> {
        let Some(lead) = self.get_session(lead_id)? else {
            return Ok(false);
        };
        let (Some(project), Some(epic)) = (lead.project_id, lead.parent_id) else {
            return Ok(false);
        };
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(false);
        };
        if config.current_session_id != Some(manager_session_id)
            || !self.manager_config_covers_epic(&config, epic)?
        {
            return Ok(false);
        }
        let Ok(current_lead) = self.manager_lead(project, epic) else {
            return Ok(false);
        };
        if current_lead.id != lead.id {
            return Ok(false);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.record_manager_session_notice(&config, &lead)?;
        let (job_id, _, _, _) = self.manager_watch_identity(&config, &lead, true)?;
        transaction.commit()?;
        Ok(self
            .get_scheduled_job(&job_id)?
            .is_some_and(|job| job.enabled))
    }

    pub(crate) fn record_manager_message_notice(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        receipt: &rsi_common::harness_manager::HarnessManagerMessageReceiptV1,
        to_manager: bool,
        informational: bool,
    ) -> Result<Option<Uuid>> {
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        let mut state = json!({"message_id":receipt.message_id,"message_sequence":receipt.sequence,
                    "request_id":receipt.request_id});
        if informational {
            state[NOTICE_ACTIONABLE_FIELD] = json!(false);
            state[NOTICE_ROUTINE_REASON_FIELD] = json!(
                "informational manager mail needs no action; read at the lead's next inbox read"
            );
        }
        self.insert_manager_notice(
            config,
            epic,
            to_manager,
            "message",
            &receipt.message_id.to_string(),
            &receipt.sequence.to_string(),
            Some(if to_manager {
                lead.id
            } else {
                config.manager_session_id
            }),
            &state,
            to_manager && receipt.request_id.is_some(),
        )
    }

    /// #3268: a seat change re-addressed an open request whose lead had
    /// already retrieved the original. The copy stays in the lead's inbox (a
    /// reply may still be owed under its new id), but its notice is a routine
    /// re-delivery that never wakes the lead on its own.
    pub(crate) fn record_manager_redelivery_notice(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        receipt: &rsi_common::harness_manager::HarnessManagerMessageReceiptV1,
        original: Uuid,
    ) -> Result<Option<Uuid>> {
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        self.insert_manager_notice(
            config,
            epic,
            false,
            "message",
            &receipt.message_id.to_string(),
            &receipt.sequence.to_string(),
            Some(config.manager_session_id),
            &json!({"message_id":receipt.message_id,"message_sequence":receipt.sequence,
                    "request_id":receipt.request_id,"redelivery_of":original,
                    NOTICE_ACTIONABLE_FIELD:false,
                    NOTICE_ROUTINE_REASON_FIELD:format!(
                        "re-delivery of {original}, which this lead already read; \
                         reply to the new id only if a reply is still owed")}),
            false,
        )
    }

    fn manager_action_notice_epic(
        &self,
        operation: &ManagerActionOperationV2,
    ) -> Result<Option<Uuid>> {
        use ManagerActionV2::*;
        if let Some(epic) = action_epic(&operation.context.request.operation) {
            return Ok(Some(epic));
        }
        match &operation.context.request.operation {
            CreateContainer { kind, .. } if *kind == SessionKind::Epic => {
                Ok(operation.context.target_session_id)
            }
            CreateSession { parent_id, .. } => Ok(Some(*parent_id)),
            UpdateContainer { .. }
            | ArchiveContainer { .. }
            | DeleteContainer { .. }
            | RestoreContainer { .. } => {
                let Some(target) = operation.context.target_session_id else {
                    return Ok(None);
                };
                Ok(self
                    .get_session(target)?
                    .filter(|session| session.session_kind == SessionKind::Epic)
                    .map(|session| session.id))
            }
            ArchiveSession { session_id, .. }
            | RestoreSession { session_id, .. }
            | UpdateSession { session_id, .. } => self.manager_action_session_epic(*session_id),
            OperatorCall { call, .. } => call
                .typed()
                .ok()
                .and_then(|c| c.session_id())
                .map_or(Ok(None), |session_id| {
                    self.manager_action_session_epic(session_id)
                }),
            SucceedManager { .. }
            | CreateContainer { .. }
            | Integrate { .. }
            | SettleUncertainAction { .. }
            | WithdrawQueuedCreate { .. } => Ok(None),
            ResumeLead { .. }
            | PauseLead { .. }
            | RetryLead { .. }
            | ReplaceLead { .. }
            | AssignLead { .. }
            | RetireLeadContinuations { .. } => unreachable!("lead actions returned above"),
        }
    }

    fn mark_manager_action_notice_reconciled(
        &self,
        receipt: &ManagerActionReceiptV2,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE harness_manager_action_notice_queue SET reconciled_at=?3
             WHERE operation_id=?1 AND operation_row_version=?2
               AND reconciled_at IS NULL AND retired_at IS NULL",
            params![receipt.operation_id.to_string(), receipt.row_version, now()],
        )?;
        Ok(())
    }

    fn retire_unmaterializable_manager_action_notice(
        &self,
        operation_id: Uuid,
        operation_row_version: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE harness_manager_action_notice_queue SET retired_at=?3
             WHERE operation_id=?1 AND operation_row_version=?2
               AND reconciled_at IS NULL AND retired_at IS NULL",
            params![operation_id.to_string(), operation_row_version, now()],
        )?;
        Ok(())
    }

    fn record_intent_resumed_notice_in_transaction(
        &self,
        config: &HarnessManagerConfigV1,
        operation: &ManagerActionOperationV2,
    ) -> Result<Option<Uuid>> {
        if operation.receipt.state != ManagerActionStateV2::Succeeded
            || !matches!(
                &operation.context.origin,
                super::manager_actions::ManagerActionOriginV2::OperatingIntent { .. }
            )
            || !matches!(
                &operation.context.request.operation,
                ManagerActionV2::ResumeLead { .. }
                    | ManagerActionV2::RetryLead { .. }
                    | ManagerActionV2::ReplaceLead { .. }
            )
        {
            return Ok(None);
        }
        let receipt = &operation.receipt;
        let version = receipt.row_version.to_string();
        let (job_id, _, _) = self.manager_action_watch_identity(config);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![
                job_id.to_string(),
                receipt.operation_id.to_string(),
                version
            ],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(config, &version)?;
        let recorded_at = now();
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'ledger_change',?8,?9,?10,?11,?11)",
            params![
                Uuid::new_v4().to_string(), job_id.to_string(), config.project_id.to_string(),
                config.manager_session_id.to_string(), config.row_version,
                self.manager_action_notice_epic(operation)?.map(|id| id.to_string()),
                operation.context.target_session_id.map(|id| id.to_string()),
                receipt.operation_id.to_string(), version,
                serde_json::to_string(&json!({"record_kind":"intent_resumed",
                    "operation_id":receipt.operation_id,
                    "action_kind":&receipt.action_kind,"target_session_id":receipt.target_session_id,
                    "outcome":&receipt.outcome}))?, recorded_at
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(Some(job_id))
    }

    fn record_manager_action_notice_in_transaction(
        &self,
        config: &HarnessManagerConfigV1,
        operation: &ManagerActionOperationV2,
    ) -> Result<Option<Uuid>> {
        let receipt = &operation.receipt;
        let version = receipt.row_version.to_string();
        let (job_id, _, _) = self.manager_action_watch_identity(config);
        let existing: Option<(bool, bool)> = self
            .conn
            .query_row(
                "SELECT retired_at IS NULL,settled_at IS NULL
                 FROM harness_manager_notices
                 WHERE job_id=?1 AND kind='action_result'
                   AND subject_id=?2 AND subject_version=?3",
                params![
                    job_id.to_string(),
                    receipt.operation_id.to_string(),
                    version
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((live, unsettled)) = existing {
            if live && unsettled {
                self.ensure_manager_action_watch(config, &version)?;
                manager_action_notice_fault(ManagerActionNoticeFault::AfterWatch)?;
                self.refresh_manager_notice_job(job_id)?;
            }
            let intent_notice =
                self.record_intent_resumed_notice_in_transaction(config, operation)?;
            self.mark_manager_action_notice_reconciled(receipt)?;
            return Ok(intent_notice);
        }
        self.ensure_manager_action_watch(config, &version)?;
        manager_action_notice_fault(ManagerActionNoticeFault::AfterWatch)?;
        let recorded_at = now();
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'action_result',?8,?9,?10,?11,?11)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                self.manager_action_notice_epic(operation)?
                    .map(|epic| epic.to_string()),
                operation.context.target_session_id.map(|id| id.to_string()),
                receipt.operation_id.to_string(),
                version,
                serde_json::to_string(receipt)?,
                recorded_at
            ],
        )?;
        manager_action_notice_fault(ManagerActionNoticeFault::AfterNotice)?;
        self.record_intent_resumed_notice_in_transaction(config, operation)?;
        self.refresh_manager_notice_job(job_id)?;
        self.mark_manager_action_notice_reconciled(receipt)?;
        Ok(Some(job_id))
    }

    pub(crate) fn record_manager_action_notice(
        &self,
        config: &HarnessManagerConfigV1,
        operation: &ManagerActionOperationV2,
    ) -> Result<Option<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let inserted = self.record_manager_action_notice_in_transaction(config, operation)?;
        tx.commit()?;
        Ok(inserted)
    }

    /// One project-wide notice per manager scope and 15-minute pressure interval.
    /// The retained notice timestamp is the dedupe fence, including after
    /// retrieval or daemon restart. The caller supplies a completed cgroup
    /// snapshot; no filesystem I/O occurs inside the SQLite transaction.
    pub fn record_worker_slice_pressure_notice(
        &self,
        project_id: Uuid,
        pressure: &WorkerSliceMemoryPressure,
        observed_at: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        if !pressure.full_avg60.is_finite()
            || pressure.full_avg60 <= WORKER_PRESSURE_FULL_AVG60_THRESHOLD_PCT
            || pressure.full_avg60 > 100.0
            || pressure
                .high_events_per_minute
                .is_some_and(|rate| !rate.is_finite() || rate < 0.0)
        {
            return Ok(None);
        }
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let previous: Option<String> = self
            .conn
            .query_row(
                "SELECT subject_version FROM harness_manager_notices
                 WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2
                 ORDER BY subject_version DESC LIMIT 1",
                params![job_id.to_string(), WORKER_PRESSURE_NOTICE_SUBJECT],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(previous) = previous {
            let previous = super::parse_timestamp(&previous).map_err(DaemonError::Store)?;
            if observed_at.signed_duration_since(previous)
                < chrono::Duration::minutes(WORKER_PRESSURE_NOTICE_INTERVAL_MINUTES)
            {
                return Ok(None);
            }
        }
        let version = observed_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.ensure_manager_action_watch(&config, &version)?;
        self.insert_ledger_notice(
            &config,
            job_id,
            WORKER_PRESSURE_NOTICE_SUBJECT,
            &version,
            &json!({
                "record_kind": WORKER_PRESSURE_NOTICE_SUBJECT,
                "full_avg60": pressure.full_avg60,
                "threshold_pct": WORKER_PRESSURE_FULL_AVG60_THRESHOLD_PCT,
                "high_events": pressure.high_events,
                "high_events_per_minute": pressure.high_events_per_minute,
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per provider auth-failure episode (#1610). The
    /// subject version is the episode's first failure, so repeated failures of
    /// the same episode never wake the manager again; a later success followed
    /// by a new rejection starts a new episode and a new notice. The notice
    /// names the credentials gate: the credential stays operator-owned.
    pub fn record_provider_auth_invalid_notice(
        &self,
        project_id: Uuid,
        provider: &str,
        episode_started_at: DateTime<Utc>,
        last_failure_at: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{PROVIDER_AUTH_INVALID_SUBJECT_PREFIX}{provider}");
        let version = episode_started_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            &version,
            &json!({
                "record_kind": "provider_auth_invalid",
                "provider": provider,
                "last_auth_failure_at": last_failure_at,
                "gate": "credentials",
                "detail": format!(
                    "New {provider} sessions are failing with an authentication rejection (401). \
                     Launch admission for {provider} is refused until the operator refreshes the \
                     credential and a later {provider} session gets past startup. Do not relaunch \
                     workers on {provider}; the credential is operator-owned."
                ),
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per provider login loss (#2753): the provider
    /// CLI went from `logged_in` to `logged_out` on this host. The subject
    /// version is the transition time, so re-running the pass never wakes the
    /// manager again; a login followed by a new logout is a new notice. The
    /// notice names the host-side fix: the login is operator-owned.
    pub fn record_provider_login_required_notice(
        &self,
        project_id: Uuid,
        provider: &str,
        transitioned_at: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{PROVIDER_LOGIN_REQUIRED_SUBJECT_PREFIX}{provider}");
        let version = transitioned_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            &version,
            &json!({
                "record_kind": "provider_login_required",
                "code": rsi_common::provider_login::PROVIDER_LOGIN_REQUIRED_CODE,
                "provider": provider,
                "logged_out_at": transitioned_at,
                "gate": "credentials",
                "detail": format!(
                    "The {provider} CLI went from logged in to logged out on the daemon host. \
                     New {provider} launches are refused with provider_login_required until \
                     the operator logs it in: {}. Do not relaunch workers on {provider}; the \
                     login is operator-owned.",
                    rsi_common::provider_login::login_remedy(provider)
                ),
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per provider CLI contract degradation (#2755):
    /// the canary found the installed CLI no longer honours something RSI relies
    /// on. The subject is the provider and the version is the time the provider
    /// entered that reason, so re-running the pass never wakes the manager
    /// again; a recovery followed by a new degradation, or a change of reason,
    /// is a new notice. The notice names the reason, what it affects and, when
    /// the canary produced one, its bounded one-line `contract_detail` (the
    /// failing element and the CLI version, hub #2981).
    pub fn record_provider_contract_degraded_notice(
        &self,
        project_id: Uuid,
        provider: &str,
        reason: &str,
        contract_detail: Option<&str>,
        degraded_since: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{PROVIDER_CONTRACT_DEGRADED_SUBJECT_PREFIX}{provider}");
        let version = degraded_since.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        let custody = rsi_common::provider_contract::is_custody_reason(reason);
        let contract_detail = contract_detail
            .map(rsi_common::provider_contract::bound_contract_detail)
            .filter(|detail| !detail.trim().is_empty());
        let failing_element = contract_detail
            .as_deref()
            .map(|detail| format!(" Failing element: {detail}."))
            .unwrap_or_default();
        self.insert_ledger_notice(&config, job_id, subject, &version, &json!({
                    "record_kind": "provider_contract_degraded",
                    "provider": provider,
                    "reason": reason,
                    "contract_detail": contract_detail,
                    "degraded_since": degraded_since,
                    "gate": "technical",
                    "detail": if custody {
                        format!(
                            "The installed {provider} CLI no longer trusts the sandbox custody hook RSI installs ({reason}). \
                             While codex_refuse_untrusted_custody_hook is on, new Codex launches are refused with that code; \
                             otherwise they run without branch custody. File or pick up an Issue to update RSI's hook trust \
                             for this CLI version; do not relaunch workers on Codex meanwhile.{failing_element}"
                        )
                    } else {
                        format!(
                            "The installed {provider} CLI no longer honours part of the contract RSI relies on ({reason}). \
                             Launches are not refused, but the affected behaviour may be silently wrong. File or pick up an \
                             Issue to adapt RSI to this CLI version; GetProviderContractState shows the version and check time.{failing_element}"
                        )
                    },
                }), &version)?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per OpenRouter spend line crossed (#3154):
    /// `kind` is `warn` (the warn line) or `reached` (the stop line). The
    /// subject is the kind and the version is the arming time, so a line is
    /// announced once per arming however often the pass runs, across restarts;
    /// re-arming the cap is a new announcement. `detail` is the bounded
    /// one-line state (`rsi_common::openrouter_spend::summary_line`).
    pub fn record_openrouter_spend_notice(
        &self,
        project_id: Uuid,
        kind: &str,
        armed_at: DateTime<Utc>,
        detail: &str,
    ) -> Result<Option<Uuid>> {
        if !matches!(kind, "warn" | "reached") {
            return Ok(None);
        }
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{OPENROUTER_SPEND_SUBJECT_PREFIX}{kind}");
        let version = armed_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        let advice = if kind == "reached" {
            "The stop line is reached: new OpenRouter-billed launches are refused \
             (openrouter_spend_cap_reached) and running Harness sessions stop at their next \
             model call. Stop paid runs and report to the operator."
        } else {
            "The warn line is crossed. Finish or stop the current paid run, launch no further \
             paid run without checking spend_cap in AgentGetProviderStatus, and report to the \
             operator."
        };
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            &version,
            &json!({
                "record_kind": "openrouter_spend",
                "line": kind,
                "armed_at": armed_at,
                "gate": "technical",
                "detail": format!("OpenRouter spend cap: {detail}. {advice}"),
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per unavailable-model episode (#2735). The
    /// subject is the provider and model and the version is the episode's first
    /// refusal, so repeated refusals never wake the manager again; a model that
    /// recovers and is refused again starts a new episode and a new notice.
    pub fn record_model_unavailable_notice(
        &self,
        project_id: Uuid,
        episode: &super::provider_status::ModelUnavailable,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!(
            "{MODEL_UNAVAILABLE_SUBJECT_PREFIX}{}:{}",
            episode.provider, episode.model
        );
        let version = episode
            .first_seen
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            &version,
            &json!({
                "record_kind": "model_unavailable",
                "code": crate::store_support::provider_defaults::MODEL_UNAVAILABLE_CODE,
                "provider": episode.provider,
                "model": episode.model,
                "first_seen": episode.first_seen,
                "evidence_session_id": episode.evidence_session_id,
                "evidence_stop_reason": episode.evidence_stop_reason,
                "detail": format!(
                    "{} refused model {} as unsupported or unavailable. New launches of it \
                     (sessions, review assignments, topology nodes, retries) are refused \
                     with model_unavailable, and review assignments fall back to another \
                     allowed reviewer model. Pick a different model for new work; the model \
                     is admitted again as a probe after a few hours, or at once when a \
                     later launch of it gets past startup.",
                    episode.provider, episode.model
                ),
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// Called in the disposition transaction; subject dedupes across passes and seats.
    pub(crate) fn record_error_disposition_notice(
        &self,
        session: &Session,
        diagnosis: &Value,
        observed_at: DateTime<Utc>,
    ) -> Result<bool> {
        if self.error_disposition_report_up(session.id, diagnosis)? {
            return Ok(true);
        }
        let Some(project) = session.project_id else {
            return Ok(false);
        };
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(false);
        };
        if config.current_session_id.is_none()
            || config.current_session_id == Some(session.id)
            || config.is_revoked()
        {
            return Ok(false);
        }
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("error_disposition:{}", session.id);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices WHERE subject_id=?1)",
            [&subject],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(true);
        }
        let at = observed_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.ensure_manager_action_watch(&config, &at)?;
        let detail = diagnosis["credit_exhausted"]["suggestion"]
            .as_str()
            .map(|suggestion| format!("Credit exhausted: {suggestion}"))
            .unwrap_or_else(|| {
                "Daemon could not resolve this errored session; extend the disposition rules."
                    .to_string()
            });
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?7,?7)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                project.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                subject,
                at,
                serde_json::to_string(
                    &json!({"record_kind":"error_disposition", "diagnosis":diagnosis,
                    "detail":detail})
                )?
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(true)
    }

    /// One project-wide notice per worker session and health kind (#2756): the
    /// Claude `system/init` of a worker showed its `rsi-agent` MCP server absent
    /// or not connected (`agent_mcp_unavailable`: the worker has no
    /// `rsi_control_*` tools and cannot hand off) or a failed plugin
    /// (`plugin_load_failed`). The subject names the kind and the session, so a
    /// re-announced init (a resume) never notifies twice; `names` carries only
    /// server or plugin names, never configuration or error text. Returns
    /// `Ok(None)` for an unknown kind, a project with no live manager seat or a
    /// repeat.
    pub fn record_provider_session_health_notice(
        &self,
        project_id: Uuid,
        session_id: Uuid,
        kind: &str,
        names: &[String],
        detail: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        if !PROVIDER_SESSION_HEALTH_KINDS.contains(&kind) {
            return Ok(None);
        }
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{PROVIDER_SESSION_HEALTH_SUBJECT_PREFIX}{kind}:{session_id}");
        let version = observed_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2)",
            params![job_id.to_string(), subject],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            &version,
            &json!({
                "record_kind": kind,
                "code": kind,
                "session_id": session_id,
                "names": names,
                "observed_at": observed_at,
                "detail": detail,
            }),
            &version,
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(Some(job_id))
    }

    /// One project-wide notice per `qa` Issue the daemon files (#2743): a
    /// full-library QA red, incomplete coverage, or a red a gate saw on the
    /// base. Rolling red is the highest-priority signal a manager has, so the
    /// current seat gets the Issue number, the failing tests and the rolling
    /// SHA at once. The subject is the Issue and the version is fixed, so a
    /// replay (a restart re-settling the same run) never notifies twice; the
    /// notice carries over a seat succession like every project-wide notice.
    ///
    /// This standalone form opens its own transaction; a writer that files the
    /// Issue uses [`Self::record_qa_issue_notice_in_tx`] so the Issue and its
    /// notice commit or roll back together (#2771).
    #[cfg(test)]
    pub(crate) fn record_qa_issue_notice(
        &self,
        project_id: Uuid,
        notice: &QaIssueNotice,
    ) -> Result<Option<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let recorded = self.record_qa_issue_notice_in_tx(project_id, notice)?;
        tx.commit()?;
        Ok(recorded)
    }

    /// [`Self::record_qa_issue_notice`] inside the caller's open transaction on
    /// this connection (#2771): a failure is returned, so the caller's commit
    /// never leaves a filed Issue whose manager notice was lost.
    pub fn record_qa_issue_notice_in_tx(
        &self,
        project_id: Uuid,
        notice: &QaIssueNotice,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{QA_ISSUE_SUBJECT_PREFIX}{}", notice.issue_number);
        let version = "1";
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, version)?;
        let recorded_at = now();
        let shown = notice
            .failing_tests
            .iter()
            .take(rsi_common::rolling_queue::QA_NOTICE_MAX_FAILING_TESTS)
            .cloned()
            .collect::<Vec<_>>();
        self.conn.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,
              state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?9,?9)",
            params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                subject,
                version,
                serde_json::to_string(&json!({
                    "record_kind": "qa_issue",
                    "issue_number": notice.issue_number,
                    "title": notice.title,
                    "outcome": notice.outcome,
                    "rolling_sha": notice.rolling_sha,
                    "failing_tests": shown,
                    "failing_tests_total": notice.failing_tests.len(),
                    "detail": format!(
                        "rolling is not known good: qa Issue #{} ({}) at rolling {}. A red or \
                         unproven rolling is the first thing to act on: assign a worker to #{} \
                         before choosing other work, and do not deploy a SHA that \
                         AgentListRollingQueue qa_green does not cover without saying so.",
                        notice.issue_number, notice.outcome, notice.rolling_sha, notice.issue_number
                    ),
                }))?,
                recorded_at,
            ],
        )?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(Some(job_id))
    }

    fn blocked_refusal_repeat(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
        lead: Uuid,
        record: &super::harness_manager_v2::ManagerRecordV2,
    ) -> Result<bool> {
        if !intent_block_is_debounced(&record.kind, &record.payload) {
            return Ok(false);
        }
        let Some((current_context, current_key)) = blocked_refusal_parts(&record.payload) else {
            return Ok(false);
        };
        let project_id = config.project_id.to_string();
        let manager_id = config.manager_session_id.to_string();
        let epic_id = epic.to_string();
        let lead_id = lead.to_string();
        let subject = format!("{}:{}", record.kind, record.key);
        let mut prior_statement = self.conn.prepare_cached(BLOCKED_REFUSAL_PRIOR_EVENTS_SQL)?;
        let mut notice_statement = self
            .conn
            .prepare_cached(BLOCKED_REFUSAL_NOTICE_STATUS_SQL)?;
        let mut rows = prior_statement.query(params![
            project_id,
            manager_id,
            config.row_version,
            record.key,
            record.row_version,
            MAX_BLOCKED_REFUSAL_SCAN,
        ])?;
        let mut last_version = None;
        let mut adjacent_same_key = true;
        while let Some(row) = rows.next()? {
            let version: i64 = row.get(0)?;
            if last_version == Some(version) {
                continue;
            }
            last_version = Some(version);
            let payload_json: String = row.get(1)?;
            let payload: Value = serde_json::from_str(&payload_json)?;
            let Some((prior_context, prior_key)) = blocked_refusal_parts(&payload) else {
                break;
            };
            if prior_context != current_context {
                break;
            }
            if prior_key != current_key {
                adjacent_same_key = false;
                continue;
            }
            let status: Option<(bool, bool, bool)> = notice_statement
                .query_row(
                    params![
                        subject,
                        version.to_string(),
                        project_id,
                        manager_id,
                        config.row_version,
                        epic_id,
                        lead_id,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            match status {
                Some((payload_read, pending_wake, non_coalesced)) => {
                    if payload_read || (adjacent_same_key && pending_wake) {
                        return Ok(true);
                    }
                    if non_coalesced {
                        adjacent_same_key = false;
                    }
                }
                None => {
                    adjacent_same_key = false;
                }
            }
        }
        Ok(false)
    }

    /// #267: the intent was `stale_lead`, then only `worker` versions, and is
    /// the same `stale_lead` again (see `stale_lead_is_repeat`). Only this
    /// manager's own scope counts (#335): every manager seat keeps its own
    /// parallel versions of the same record key, and another seat's older
    /// `stale_lead` (a different `seat_appointed_at`) is not what this one was told.
    fn stale_lead_repeat_after_workers(
        &self,
        config: &HarnessManagerConfigV1,
        record: &super::harness_manager_v2::ManagerRecordV2,
    ) -> Result<bool> {
        if record.kind != "intent" || record.payload["state"] != "stale_lead" {
            return Ok(false);
        }
        let reported: Option<String> = self
            .conn
            .query_row(
                STALE_LEAD_PRIOR_SQL,
                params![
                    config.project_id.to_string(),
                    record.kind,
                    record.key,
                    record.row_version,
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(reported) = reported else {
            return Ok(false);
        };
        Ok(stale_lead_is_repeat(
            &record.kind,
            &record.payload,
            &serde_json::from_str::<Value>(&reported)?,
        ))
    }

    /// #3209: the parked `intent` record carries overdue requests its previous
    /// version (this manager's scope) did not.
    fn parked_intent_overdue_changed(
        &self,
        config: &HarnessManagerConfigV1,
        record: &super::harness_manager_v2::ManagerRecordV2,
    ) -> Result<bool> {
        let current = intent_overdue_ids(&record.payload);
        if current.is_empty() {
            return Ok(false);
        }
        let prior: Option<String> = self
            .conn
            .query_row(
                PARKED_INTENT_PRIOR_SQL,
                params![
                    config.project_id.to_string(),
                    record.kind,
                    record.key,
                    record.row_version,
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .optional()?;
        let previous = match prior {
            Some(json) => intent_overdue_ids(&serde_json::from_str::<Value>(&json)?),
            None => Vec::new(),
        };
        Ok(current != previous)
    }

    fn record_manager_ledger_notice(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        record: &super::harness_manager_v2::ManagerRecordV2,
    ) -> Result<Option<Uuid>> {
        // A parked lead already owns its next turn. Keep this observation in
        // the intent ledger without creating a manager notice on each turn.
        // #3209: a manager request that went overdue on a parked lead is told
        // once per new overdue set (nothing else reports `overdue_requests`):
        // such a version falls through to an ordinary notice. A repeat of the
        // set adds none and keeps that notice; an empty set retires it.
        let parked = record.kind == "intent" && record.payload["state"] == "parked";
        if parked && !self.parked_intent_overdue_changed(config, record)? {
            let overdue = !intent_overdue_ids(&record.payload).is_empty();
            let (job_id, _, _, _) = self.manager_watch_identity(config, lead, true)?;
            let retired = self.conn.execute(
                "UPDATE harness_manager_notices SET retired_at=?4
                 WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2
                   AND CAST(subject_version AS INTEGER)<?3
                   AND retired_at IS NULL AND settled_at IS NULL
                   AND (?5=0 OR NOT (json_extract(state_json,'$.payload.state')='parked'
                        AND COALESCE(json_array_length(json_extract(state_json,'$.payload.overdue_requests')),0)>0))",
                params![
                    job_id.to_string(),
                    format!("intent:{}", record.key),
                    record.row_version,
                    now(),
                    overdue
                ],
            )?;
            if retired > 0 {
                self.refresh_manager_notice_job(job_id)?;
            }
            return Ok(None);
        }
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        let actor_and_prior: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                LEDGER_EVENT_AND_PRIOR_SQL,
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    record.kind,
                    record.key,
                    record.row_version,
                    matches!(record.kind.as_str(), "work" | "intent")
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let actor = actor_and_prior
            .as_ref()
            .and_then(|(actor, _)| actor.as_deref())
            .and_then(|id| Uuid::parse_str(id).ok());
        if record.kind == "work"
            && !record.payload["integration"].is_null()
            && actor.is_some_and(|id| {
                self.manager_lineage_root(id).ok() == Some(config.manager_session_id)
            })
        {
            // A manager-authored integration needs no self-wake. Preserve
            // ordinary work notices, including keys added below the cursor.
            return Ok(None);
        }
        let previous = actor_and_prior
            .and_then(|(_, prior)| prior)
            .map(|json| serde_json::from_str::<Value>(&json))
            .transpose()?;
        let debounced_block = intent_block_is_debounced(&record.kind, &record.payload);
        let coalesced = (!debounced_block
            && ledger_notice_is_bookkeeping(
                &record.kind,
                &record.key,
                &record.payload,
                record.archived,
                previous.as_ref(),
                actor.is_none(),
            ))
            || self.stale_lead_repeat_after_workers(config, record)?
            || self.blocked_refusal_repeat(config, epic, lead.id, record)?;
        let integration_advanced =
            if record.kind == "work" && !record.payload["integration"].is_null() {
                actor.is_some_and(|id| self.manager_lineage_tip(id).ok() == Some(lead.id))
                    && previous
                        .as_ref()
                        .is_none_or(|value| value["integration"] != record.payload["integration"])
            } else {
                false
            };
        self.insert_manager_notice(
            config,
            epic,
            true,
            "ledger_change",
            &format!("{}:{}", record.kind, record.key),
            &record.row_version.to_string(),
            Some(lead.id),
            &if coalesced {
                json!({"record_kind":record.kind,"record_key":record.key,
                    "row_version":record.row_version,"payload":record.payload,
                    "coalesced":true})
            } else {
                let mut state = json!({"record_kind":record.kind,"record_key":record.key,
                    "row_version":record.row_version,"payload":record.payload});
                if debounced_block {
                    let secs = intent_blocked_debounce_secs();
                    state["debounce_secs"] = json!(secs);
                    state["debounce_until_unix"] = json!(Utc::now().timestamp() + secs);
                }
                state
            },
            integration_advanced && !coalesced,
        )
    }

    /// Post-commit hook for an exact lead-authored integration update. The
    /// caller publishes the returned job after releasing the Store lock.
    /// The coordinator's keyset pass remains the restart backstop.
    pub fn manager_integration_notice_for_committed_update(
        &self,
        project: Uuid,
        work_key: &str,
        row_version: i64,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(None);
        };
        let Some(record) = self.manager_v2_record(&config, "work", work_key)? else {
            return Ok(None);
        };
        if record.row_version != row_version || record.payload["integration"].is_null() {
            return Ok(None);
        }
        let Some(epic) = record.epic_id else {
            return Ok(None);
        };
        if !self.manager_config_covers_epic(&config, epic)? {
            return Ok(None);
        }
        let Ok(lead) = self.manager_lead(project, epic) else {
            return Ok(None);
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let job = self.record_manager_ledger_notice(&config, &lead, &record)?;
        tx.commit()?;
        let (event_job, _, _) = self.manager_action_watch_identity(&config);
        Ok(job.filter(|id| *id == event_job))
    }

    fn reconcile_manager_action_notices(&self, config: &HarnessManagerConfigV1) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT operation_id,operation_row_version,receipt_json
             FROM harness_manager_action_notice_queue
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND reconciled_at IS NULL AND retired_at IS NULL
             ORDER BY queued_at,operation_id,operation_row_version LIMIT ?4",
        )?;
        let obligations = statement
            .query_map(
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for (id, queued_version, receipt_json) in obligations {
            let id =
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let Some(mut operation) = self.manager_action_operation(id)? else {
                self.retire_unmaterializable_manager_action_notice(id, queued_version)?;
                continue;
            };
            let receipt: ManagerActionReceiptV2 = serde_json::from_str(&receipt_json)?;
            if receipt.operation_id != id
                || receipt.row_version != queued_version
                || matches!(
                    receipt.state,
                    ManagerActionStateV2::Queued | ManagerActionStateV2::Running
                )
            {
                return Err(refused("manager_v2_action_notice_queue_invalid"));
            }
            operation.receipt = receipt;
            self.record_manager_action_notice_in_transaction(config, &operation)?;
        }
        Ok(())
    }

    pub fn reconcile_manager_action_notice(&self, operation_id: Uuid) -> Result<Option<Uuid>> {
        let Some(operation) = self.manager_action_operation(operation_id)? else {
            return Ok(None);
        };
        if matches!(
            operation.receipt.state,
            ManagerActionStateV2::Queued | ManagerActionStateV2::Running
        ) {
            return Ok(None);
        }
        let Some(config) = self.get_harness_manager(operation.project_id)? else {
            return Ok(None);
        };
        if config.manager_session_id != operation.manager_session_id
            || config.row_version != operation.scope_version
        {
            // #2455: the scope the action ran under is gone, so its authority
            // and routine notice stay retired; an unfinished failure is still
            // owed to whoever is responsible now.
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            self.escalate_manager_action_failure_if_retired(
                operation.project_id,
                operation.manager_session_id,
                operation.scope_version,
                &operation.receipt,
            )?;
            tx.commit()?;
            return Ok(None);
        }
        let inserted = self.record_manager_action_notice(&config, &operation)?;
        if inserted.is_some() {
            return Ok(inserted);
        }
        self.manager_notice_job_for_subject(
            "action_result",
            &operation_id.to_string(),
            &operation.receipt.row_version.to_string(),
        )
    }

    pub(crate) fn record_manager_operator_answer_notice(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        decision_key: &str,
        row_version: i64,
        target_digest: &str,
    ) -> Result<Option<Uuid>> {
        // Topology answers are consumed by the executor, which continues the
        // exact asking attempt with the full answer. The Epic's current lead
        // can belong to an earlier execution; waking it would misroute a
        // duplicate notice that carries no answer text (#1793).
        if decision_key.starts_with(super::manager_decisions::TOPOLOGY_DECISION_PREFIX) {
            return Ok(None);
        }
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        self.insert_manager_notice(
            config,
            epic,
            false,
            "operator_answer",
            decision_key,
            &format!("{row_version}:{target_digest}"),
            Some(config.manager_session_id),
            &json!({"decision_key":decision_key,"row_version":row_version,
                    "target_digest":target_digest,"state":"answered"}),
            false,
        )
    }

    /// #3240: one actionable notice per pending decision a manager may rule
    /// on. It is an event-wake `ledger_change` on the seat's action watch, so
    /// it wakes the current seat and re-homes to a successor like the review
    /// notices; `insert_manager_notice` dedupes on (key, digest), so a repeat
    /// pass adds none. A decision only the operator can answer has its own
    /// operator path and records nothing here.
    pub(crate) fn record_manager_decision_notice(
        &self,
        config: &HarnessManagerConfigV1,
        decision: &super::PendingDecisionSummary,
    ) -> Result<Option<Uuid>> {
        let Some(epic) = decision
            .epic_id
            .filter(|_| decision.answerable_by == "manager")
        else {
            return Ok(None);
        };
        let Some(live) = self.get_harness_manager_notice_config(config.project_id)? else {
            return Ok(None);
        };
        if live.manager_session_id != config.manager_session_id
            || live.row_version != config.row_version
            || !self.manager_root_directly_covers_epic(&live, epic)?
        {
            return Ok(None);
        }
        self.insert_manager_notice(
            config,
            epic,
            true,
            "ledger_change",
            &format!("decision:{}", decision.key),
            decision.target_digest.as_deref().unwrap_or("asked"),
            None,
            &json!({"record_kind":"decision","state":"pending",
                    "reason":"pending_manager_decision",
                    "answerable_by":"manager",
                    "decision_key":decision.key,
                    "summary":decision.question,
                    "execution_id":decision.execution_id,
                    "next_action":"Rule with AgentManagerUpdate decision_ruling (see AgentManagerInspect section rulings); the asking run stays parked until you do."}),
            true,
        )
    }

    /// #9231: one notice per operator-only question, again only after the renotice bound.
    pub(crate) fn record_manager_operator_question_notice(
        &self,
        config: &HarnessManagerConfigV1,
        decision: &super::PendingDecisionSummary,
    ) -> Result<Option<Uuid>> {
        let Some(epic) = decision
            .epic_id
            .filter(|_| decision.answerable_by == "operator")
        else {
            return Ok(None);
        };
        let Some(live) = self.get_harness_manager_notice_config(config.project_id)? else {
            return Ok(None);
        };
        if live.manager_session_id != config.manager_session_id
            || live.row_version != config.row_version
            || !self.manager_root_directly_covers_epic(&live, epic)?
        {
            return Ok(None);
        }
        let bucket = decision.age_seconds.max(0) / OPERATOR_QUESTION_RENOTICE_SECONDS;
        self.insert_manager_notice(
            config,
            epic,
            true,
            "ledger_change",
            &format!("operator_question:{}", decision.key),
            &format!(
                "{}:{bucket}",
                decision.target_digest.as_deref().unwrap_or("asked")
            ),
            None,
            &json!({"record_kind":"decision","state":"pending",
                    "reason":"pending_operator_decision",
                    "answerable_by":"operator",
                    "decision_key":decision.key,
                    "epic_id":epic,
                    "execution_id":decision.execution_id,
                    "summary":decision.question,
                    "next_action":"The run waits for an answer only the operator may give: bring the question to the operator. If it is ordinary work, not a gate, stop the run and restart it."}),
            true,
        )
    }

    pub fn refresh_manager_notice_job(&self, job_id: Uuid) -> Result<()> {
        let unsettled: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL)",
            [job_id.to_string()],
            |row| row.get(0),
        )?;
        let mut statement = self.conn.prepare(
            "SELECT kind,subject_id,subject_version
             FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL
             ORDER BY sequence LIMIT ?2",
        )?;
        let rows = statement
            .query_map(
                params![job_id.to_string(), MAX_RENDERED_NOTICES + 1],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        if rows.is_empty() {
            if !unsettled {
                self.conn.execute(
                    "UPDATE scheduled_jobs SET enabled=0,updated_at=?2 WHERE id=?1",
                    params![job_id.to_string(), now()],
                )?;
            }
            return Ok(());
        }
        // #1675: routine notices ride the next real wake and never arm one of their own.
        let wake_count = self.manager_notice_undelivered_wake_count(job_id)?;
        let wake_worthy = wake_count > 0;
        // #2533: the wake names the notices that justify it; routine and
        // coalesced ones are one count line (they stay readable in the inbox).
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let wake_query = format!(
            "SELECT kind,subject_id,subject_version,direction,id
             FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL
               AND (NOT {ROUTINE_NOTICE_PREDICATE} OR {DEBOUNCING_NOTICE_PREDICATE})
             ORDER BY sequence LIMIT ?2"
        );
        let mut statement = self.conn.prepare(&wake_query)?;
        let wake_rows = statement
            .query_map(
                params![job_id.to_string(), MAX_RENDERED_NOTICES + 1],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        // List debouncing intents and digest reports now, so the persisted
        // message is ready when the deadline passes without another write.
        // They keep the transport armed but cannot justify early delivery.
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let debouncing_query = format!(
            "SELECT count(*) FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL
               AND {DEBOUNCING_NOTICE_PREDICATE}"
        );
        let debouncing: i64 =
            self.conn
                .query_row(&debouncing_query, [job_id.to_string()], |row| row.get(0))?;
        let kinds = self.routine_notice_kind_counts(job_id)?;
        let routine: i64 = kinds.iter().map(|(_, count)| count).sum();
        let more = wake_rows.len() > MAX_RENDERED_NOTICES as usize;
        let mut lines = vec![
            "Harness manager notice: retrieve AgentManagerInbox to settle these exact durable changes. Retrieval does not answer decisions, clear questions, reply to mail, or grant approval.".to_string(),
            "If a cited notice was already settled, re-read it with AgentManagerInbox {\"read_notice_ids\":[\"<notice_id>\"],\"fields\":\"full\"}.".to_string(),
        ];
        for (kind, subject, version, direction, notice_id) in
            wake_rows.iter().take(MAX_RENDERED_NOTICES as usize)
        {
            // #3186: a lead woken for a request that needs a reply is told so,
            // with the request id to answer, before it acknowledges another way.
            let hint = if kind == "message" && direction == "to_lead" {
                self.manager_message_reply_hint(subject)?
            } else {
                String::new()
            };
            lines.push(format!(
                "- {kind} subject={subject} version={version} notice_id={notice_id}{hint}"
            ));
        }
        if more {
            lines.push("- additional notices remain; retrieve AgentManagerInbox again".into());
        }
        if routine > 0 {
            let by_kind = kinds
                .iter()
                .take(ROUTINE_DIGEST_MAX_KINDS)
                .map(|(kind, count)| format!("{kind}={count}"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "- {routine} routine notices settled (no action needed; by kind: {by_kind})"
            ));
        }
        let signature = fingerprint(&json!(rows))?;
        self.conn.execute(
            "UPDATE harness_manager_watches SET attention_signature=?2 WHERE job_id=?1",
            params![job_id.to_string(), signature],
        )?;
        let job = self.get_scheduled_job(&job_id)?;
        let can_enable = if !wake_worthy && debouncing == 0 {
            false
        } else if let Some(job) = &job {
            if job.enabled {
                true
            } else {
                let enabled: i64 = self.conn.query_row(
                    "SELECT count(*) FROM scheduled_jobs
                     WHERE enabled=1 AND wake_session_id=?1
                       AND wake_mode LIKE 'on_terminal:%'",
                    [job.wake_session_id.map(|id| id.to_string())],
                    |row| row.get(0),
                )?;
                enabled < crate::store_support::watch_limits::MAX_TERMINAL_WATCHES_PER_MASTER as i64
            }
        } else {
            false
        };
        let rendered = lines.join("\n");
        if can_enable {
            self.rearm_manager_watch_row(job_id, Some(&rendered))?;
        } else if job.is_some() {
            // Keep exact pending subjects rendered on their bound transport,
            // but do not violate the per-recipient enabled-watch cap (a later
            // reconciliation retries this disabled row after capacity frees),
            // and never arm a wake for routine-only notices (#1675).
            self.conn.execute(
                "UPDATE scheduled_jobs SET message=?2,enabled=0,updated_at=?3 WHERE id=?1",
                params![job_id.to_string(), rendered, now()],
            )?;
        }
        Ok(())
    }

    fn routine_notice_kind_counts(&self, job_id: Uuid) -> Result<Vec<(String, i64)>> {
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let query = format!(
            "SELECT COALESCE(json_extract(state_json,'$.record_kind'),kind) AS label,count(*) AS n
             FROM harness_manager_notices WHERE {} GROUP BY label ORDER BY n DESC,label",
            digested_notice_filter()
        );
        let mut statement = self.conn.prepare(&query)?;
        let rows = statement
            .query_map([job_id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub(super) fn settle_digested_notices(&self, job_id: Uuid, at: &str) -> Result<usize> {
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let query = format!(
            "UPDATE harness_manager_notices SET delivered_at=?2,retrieved_at=?2,settled_at=?2
             WHERE {}",
            digested_notice_filter()
        );
        Ok(self.conn.execute(&query, params![job_id.to_string(), at])?)
    }

    /// #3186: the wake-line suffix for a lead's `message` notice whose request
    /// still owes a reply (the inbox's `reply_instruction` predicate); empty
    /// for informational mail, replies, lead notices and answered requests.
    fn manager_message_reply_hint(&self, message_id: &str) -> Result<String> {
        // sql-dynamic-ok: the predicate is a fixed function of constants; ids are bound.
        let owed: bool = self.conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM harness_manager_messages m WHERE m.id=?1 AND {})",
                super::harness_manager::manager_request_unanswered_sql()
            ),
            [message_id],
            |row| row.get(0),
        )?;
        Ok(if owed {
            format!(" (reply owed: AgentManagerReply request_id={message_id})")
        } else {
            String::new()
        })
    }

    /// Whether the wake this manager watch would deliver may be coalesced by
    /// the seat's turn budget (#4021). `None`: no pending notice would wake the
    /// seat. `Some(true)`: every wake-worthy undelivered notice is deferrable.
    /// `Some(false)`: at least one is urgent (mail, an operator answer, a
    /// failure, a gate, a queue or satellite outcome, a safety record), so the
    /// delivery bypasses a spent budget.
    pub fn manager_watch_wake_deferrable(&self, job_id: Uuid) -> Result<Option<bool>> {
        // sql-dynamic-ok: the predicates are fixed constants; ids are bound.
        let query = format!(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN direction='to_manager'
                                       AND {BUDGET_DEFERRABLE_NOTICE_PREDICATE}
                                       AND NOT {ACTIONABLE_NOTICE_PREDICATE}
                                      THEN 0 ELSE 1 END),0)
             FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL
               AND delivered_at IS NULL AND NOT {ROUTINE_NOTICE_PREDICATE}"
        );
        let (wake, urgent): (i64, i64) =
            self.conn.query_row(&query, [job_id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok((wake > 0).then_some(urgent == 0))
    }

    /// Wake-driven turns `session_id` started since `since` (RFC3339 UTC with
    /// nanoseconds): admitted resume or fresh-launch invocations (#4021).
    pub fn manager_seat_turns_since(&self, session_id: Uuid, since: &str) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM model_invocations
             WHERE session_id=?1 AND admission_status='admitted'
               AND purpose IN ('session.continue.resume','session.launch.fresh')
               AND created_at>=?2",
            params![session_id.to_string(), since],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// When the seat's turn budget next admits a wake-driven turn (#4052): the
    /// instant the `used - cap + 1`-th oldest turn since `since` leaves the
    /// rolling hour. `None` when the seat is under `cap` or the read finds no
    /// such turn, so the caller falls back to a short recheck.
    pub fn manager_seat_budget_slot_opens_at(
        &self,
        session_id: Uuid,
        since: &str,
        used: u32,
        cap: u32,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        if used < cap {
            return Ok(None);
        }
        let oldest: Option<String> = self
            .conn
            .query_row(
                "SELECT created_at FROM model_invocations
                 WHERE session_id=?1 AND admission_status='admitted'
                   AND purpose IN ('session.continue.resume','session.launch.fresh')
                   AND created_at>=?2
                 ORDER BY created_at ASC LIMIT 1 OFFSET ?3",
                params![session_id.to_string(), since, i64::from(used - cap)],
                |row| row.get(0),
            )
            .optional()?;
        Ok(oldest
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.with_timezone(&chrono::Utc) + chrono::Duration::hours(1)))
    }

    /// The operator's per-seat turn cap (`manager_max_turns_per_hour`; 0 or an
    /// unreadable value is off, so a bad row can only fall back to no cap).
    pub fn manager_turn_cap_per_hour(&self) -> u32 {
        self.get_daemon_setting(rsi_common::coordinator_budget::MANAGER_TURNS_PER_HOUR_SETTING)
            .ok()
            .flatten()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .filter(|cap| *cap <= rsi_common::coordinator_budget::MANAGER_TURNS_PER_HOUR_MAX)
            .unwrap_or(rsi_common::coordinator_budget::MANAGER_TURNS_PER_HOUR_DEFAULT)
    }

    pub fn manager_watch_delivery_state(&self, job_id: Uuid) -> Result<Option<bool>> {
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let query = format!(
            "SELECT
               EXISTS(SELECT 1 FROM harness_manager_notices
                       WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL),
               EXISTS(SELECT 1 FROM harness_manager_notices
                       WHERE job_id=?1 AND retired_at IS NULL
                         AND settled_at IS NULL AND delivered_at IS NULL
                         AND NOT {ROUTINE_NOTICE_PREDICATE})"
        );
        let (pending, undelivered): (bool, bool) =
            self.conn.query_row(&query, [job_id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        if pending {
            return Ok(Some(undelivered));
        }
        // #1310: a transport whose every notice was retrieved or retired is
        // quiet, not notice-free. `None` is reserved for a pre-V117 watch that
        // never had a durable subject; reporting it for a settled backlog
        // would send a late wake naming notices retrieval already settled.
        let retained: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices WHERE job_id=?1)",
            [job_id.to_string()],
            |row| row.get(0),
        )?;
        Ok(retained.then_some(false))
    }

    /// Undelivered subject count when this durable manager transport owes its
    /// recipient a FIRST wake: at least one live subject was never delivered
    /// and no delivered subject still awaits `AgentManagerInbox` retrieval.
    /// A recipient already woken for this route reads every later subject on
    /// the same inbox pass, so a new subject coalesces instead of re-waking it.
    pub fn manager_notice_first_wake_pending(&self, job_id: Uuid) -> Result<Option<i64>> {
        self.manager_notice_first_wake_pending_at(job_id, Utc::now())
    }

    /// [`Self::manager_notice_first_wake_pending`] with the re-wake window
    /// measured back from `now` (notice lifecycle columns are forward-only, so
    /// a test moves the clock instead of aging `delivered_at`).
    pub(crate) fn manager_notice_first_wake_pending_at(
        &self,
        job_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        // #4553: only a recent delivery coalesces. A recipient whose woken
        // turn ended without reading the inbox would otherwise never be woken
        // again on this route: every later notice, a blocked launch included,
        // stayed undelivered for hours. Past MANAGER_NOTICE_REWAKE_SECS the
        // delivered-but-unread latch releases and a new subject wakes again.
        let awaiting_retrieval = self.manager_notice_unread_latch_active(job_id, now)?;
        // #2871: an actionable notice that was never delivered owes its own
        // wake even while older delivered notices still await retrieval (a
        // one-page inbox read leaves the rest unsettled). It is woken for once:
        // delivery marks it delivered, so a later subject coalesces again.
        if awaiting_retrieval && !self.manager_notice_undelivered_actionable(job_id)? {
            return Ok(None);
        }
        let undelivered = self.manager_notice_undelivered_wake_count(job_id)?;
        if undelivered == 0 {
            return Ok(None);
        }
        // The wake names every pending subject, routine ones included.
        Ok(Some(self.manager_notice_undelivered_count(job_id)?))
    }

    fn manager_notice_unread_latch_active(&self, job_id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        let rewake_cutoff = (at - chrono::Duration::seconds(MANAGER_NOTICE_REWAKE_SECS))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
                     WHERE job_id=?1 AND retired_at IS NULL
                       AND settled_at IS NULL AND delivered_at IS NOT NULL
                       AND delivered_at>?2)",
            params![job_id.to_string(), rewake_cutoff],
            |row| row.get(0),
        )?)
    }

    /// Whether a live, never-delivered actionable notice (#2871) is pending.
    fn manager_notice_undelivered_actionable(&self, job_id: Uuid) -> Result<bool> {
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let query = format!(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL
               AND {ACTIONABLE_NOTICE_PREDICATE} AND NOT {ROUTINE_NOTICE_PREDICATE})"
        );
        Ok(self
            .conn
            .query_row(&query, [job_id.to_string()], |row| row.get(0))?)
    }

    /// Live, never-delivered subjects that justify waking the manager. Routine
    /// settled notices (`ROUTINE_NOTICE_PREDICATE`) are excluded: they wait in
    /// the inbox and ride the next real wake (#1675).
    pub fn manager_notice_undelivered_wake_count(&self, job_id: Uuid) -> Result<i64> {
        // sql-dynamic-ok: the predicate is a fixed constant; ids are bound.
        let query = format!(
            "SELECT count(*) FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL
               AND NOT {ROUTINE_NOTICE_PREDICATE}"
        );
        Ok(self
            .conn
            .query_row(&query, [job_id.to_string()], |row| row.get(0))?)
    }

    /// Wake-worthy undelivered notices older than the health cutoff on this
    /// exact current transport. Reuse the delivery classifier for the alarm.
    /// Digest-only kinds (a landed-result echo that needs no attention and a
    /// sandbox target reclaim record) wait in the inbox digest and are by
    /// design never pushed, so they never count as a stalled delivery (#1318).
    /// A landed result that `needs_attention` is pushed and still counts;
    /// malformed JSON is not digest-only.
    pub fn stalled_notice_count(&self, job: Uuid, cutoff: DateTime<Utc>) -> Result<i64> {
        let latch_active = self.manager_notice_unread_latch_active(job, cutoff)?;
        let cutoff = cutoff.to_rfc3339_opts(SecondsFormat::Nanos, true);
        // sql-dynamic-ok: shared fixed classifier, job and cutoff are bound.
        let query = format!(
            "SELECT count(*) FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL
               AND delivered_at IS NULL AND queued_at<=?2 AND NOT {ROUTINE_NOTICE_PREDICATE}
               AND (NOT ?3 OR {ACTIONABLE_NOTICE_PREDICATE})
               AND NOT (CASE WHEN json_valid(state_json) THEN COALESCE((
                    kind='ledger_change'
                    AND (json_extract(state_json,'$.record_kind')='sandbox_target_reclaim'
                         OR (json_extract(state_json,'$.record_kind')='issue_result_landed'
                             AND COALESCE(json_extract(state_json,'$.needs_attention'),0)=0))
               ), 0) ELSE 0 END)"
        );
        Ok(self
            .conn
            .query_row(&query, (job.to_string(), cutoff, latch_active), |row| {
                row.get(0)
            })?)
    }

    pub fn manager_notice_seat_state(&self, seat: Uuid) -> Result<ManagerNoticeSeatState> {
        let Some((status, updated_at, completed_at)) = self
            .conn
            .query_row(
                "SELECT s.status, s.updated_at, m.completed_at
                 FROM sessions s
                 LEFT JOIN model_invocations m ON m.id = s.model_invocation_id
                 WHERE s.id = ?1",
                [seat.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(ManagerNoticeSeatState::Unavailable);
        };
        match status.as_str() {
            "Starting" | "Running" => {
                let raw: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT e.created_at
                         FROM conversation_events e
                         JOIN sessions s ON s.id = e.session_id
                         WHERE e.session_id = ?1
                           AND s.status IN ('Starting','Running')
                           AND e.event_type <> 'System'
                         ORDER BY e.sequence DESC, e.id DESC
                         LIMIT 1",
                        [seat.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                let last_event_at = raw
                    .as_deref()
                    .map(|stamp| {
                        super::parse_timestamp(stamp).map_err(|error| {
                            DaemonError::Store(format!(
                                "unparseable conversation_events.created_at {stamp:?}: {error}"
                            ))
                        })
                    })
                    .transpose()?;
                Ok(ManagerNoticeSeatState::Running { last_event_at })
            }
            "Completed" => {
                let turn_ended_at = match completed_at.as_deref().filter(|stamp| !stamp.is_empty())
                {
                    Some(stamp) => super::parse_timestamp(stamp).map_err(|error| {
                        DaemonError::Store(format!(
                            "unparseable model_invocations.completed_at {stamp:?}: {error}"
                        ))
                    })?,
                    None => super::parse_timestamp(&updated_at).map_err(|error| {
                        DaemonError::Store(format!(
                            "unparseable sessions.updated_at {updated_at:?}: {error}"
                        ))
                    })?,
                };
                Ok(ManagerNoticeSeatState::Completed { turn_ended_at })
            }
            _ => Ok(ManagerNoticeSeatState::Unavailable),
        }
    }

    /// Live, never-delivered subjects on one durable manager transport.
    pub fn manager_notice_undelivered_count(&self, job_id: Uuid) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices
             WHERE job_id=?1 AND retired_at IS NULL
               AND settled_at IS NULL AND delivered_at IS NULL",
            [job_id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Durable manager-facing notice for a review assignment that just became
    /// terminal (`submitted` or `failed`). Runs inside the caller's transition
    /// transaction. Review terminal states ride the existing `ledger_change`
    /// kind with subject `review:<assignment_id>`; the subject version is the
    /// terminal state, so each assignment yields at most one notice per state.
    ///
    /// The notice is best-effort relative to the review transition: when the
    /// project has no live manager, the Epic is out of scope, or the Epic has
    /// no current lead to anchor the route, no notice is recorded and the
    /// transition still commits.
    pub(crate) fn record_manager_review_notice(
        &self,
        project_id: Uuid,
        epic_id: Uuid,
        assignment_id: Uuid,
        terminal_state: &str,
        state: &Value,
    ) -> Result<Option<Uuid>> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none()
            || !self.manager_config_covers_epic(&config, epic_id)?
        {
            return Ok(None);
        }
        let Ok(lead) = self.manager_lead(project_id, epic_id) else {
            return Ok(None);
        };
        self.insert_manager_notice(
            &config,
            epic_id,
            true,
            "ledger_change",
            &format!("review:{assignment_id}"),
            terminal_state,
            Some(lead.id),
            state,
            true,
        )
    }

    /// Issue #648: atomically abandon a terminal watch whose delivery the wake
    /// tip never consumed.
    ///
    /// ONE IMMEDIATE transaction retires the watch row, records the tip's
    /// health fact and, when applicable, queues the manager notice. A crash or
    /// `SQLite` failure anywhere before commit leaves the watch armed and
    /// unchanged, so the next scheduler pass re-plans the same give-up and
    /// retries the whole settlement. Nothing is ever retired without its fact.
    ///
    /// 1. Retirement: a child watch is retired only from the planned row
    ///    version (`retire_unchanged_child_watch_in`); a manager watch only
    ///    from the captured notice generation (`update_watch_fire_row`). A
    ///    stale snapshot of either returns `Ok(None)` and records nothing.
    /// 2. Health fact: ONE `System` conversation event on the tip whose
    ///    metadata carries `health_fact = "delivery_abandoned"` and the job
    ///    id. It is the tip's durable, transcript-visible "cannot be resumed"
    ///    marker; `SessionStatus` is deliberately unchanged. An existing fact
    ///    for (tip, job) is not duplicated.
    /// 3. Manager notice: only when the tip is the current lead of an Epic in
    ///    a live harness-manager scope, one `to_manager` `session_state`
    ///    notice with subject version `delivery_abandoned:<job_id>`.
    ///    `insert_manager_notice` dedupes on the exact subject version, so a
    ///    (lead, job) pair notifies at most once.
    ///
    /// `sequence_floor` keeps the event ahead of the caller's in-memory
    /// transcript cache. The caller publishes only after this returns.
    pub fn abandon_unconsumed_watch(
        &self,
        job: &rsi_common::types::ScheduledJob,
        capture: &super::manager_watch_settlement::WatchFireCapture,
        delivery: &crate::store_support::watch_limits::UnconsumedDelivery,
        abandoned_at: DateTime<Utc>,
        sequence_floor: i32,
    ) -> Result<Option<DeliveryAbandonedRecord>> {
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if capture.is_manager_watch(job.id) {
            // Generation-fenced disable. A rearm, disable or any other write
            // after capture advances notice_generation, so 0 rows means this
            // capture is stale: return before writing anything. Dropping the
            // uncommitted transaction leaves the concurrent writer's row, its
            // generation, and every fact/notice exactly as they were.
            if self.update_watch_fire_row(
                capture.manager_generation(job.id),
                job.id,
                Some(&abandoned_at),
                None,
                false,
                // Terminal disable: reset the K2 retry state in the same
                // UPDATE, matching the child-watch branch below.
                true,
            )? != 1
            {
                return Ok(None);
            }
        } else if !Self::retire_unchanged_child_watch_in(&transaction, job, "abandoned")? {
            return Ok(None);
        }
        delivery_abandoned_fault(DeliveryAbandonedFault::AfterRetirement)?;

        let mut record = DeliveryAbandonedRecord::default();
        let Some(tip) = self.get_session(delivery.tip)? else {
            transaction.commit()?;
            return Ok(Some(record));
        };
        let job_id = job.id;
        let abandoned_at_text = abandoned_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let recorded: bool = transaction.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_events
                WHERE session_id=?1 AND event_type='System'
                  AND json_extract(metadata,'$.health_fact')='delivery_abandoned'
                  AND json_extract(metadata,'$.job_id')=?2
             )",
            params![tip.id.to_string(), job_id.to_string()],
            |row| row.get(0),
        )?;
        if !recorded {
            let next_sequence: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(sequence)+1,0) FROM conversation_events
                 WHERE session_id=?1",
                [tip.id.to_string()],
                |row| row.get(0),
            )?;
            let sequence = i32::try_from(next_sequence)
                .map_err(|_| DaemonError::Store("conversation sequence overflow".into()))?
                .max(sequence_floor);
            let mut event = rsi_common::types::ConversationEvent {
                id: 0,
                session_id: tip.id,
                sequence,
                event_type: rsi_common::types::EventType::System,
                role: None,
                content: format!(
                    "[rsid-health] delivery_abandoned: terminal-watch job {job_id} was never \
                     consumed by this session (no provider output {} min after watched \
                     session {} ended). The watch is retired; this session needs a manual \
                     resume or replacement.",
                    delivery.minutes, delivery.watched
                ),
                tool_name: None,
                tool_input: None,
                created_at: abandoned_at,
                offload_id: None,
                tool_use_id: None,
                metadata: Some(Box::new(json!({
                    "health_fact": "delivery_abandoned",
                    "job_id": job_id,
                    "watched_session_id": delivery.watched,
                    "minutes_unconsumed": delivery.minutes,
                    "abandoned_at": abandoned_at_text,
                }))),
            };
            event.id = Self::insert_event_in_transaction(&transaction, &event, None)?;
            record.health_event = Some(event);
        }
        delivery_abandoned_fault(DeliveryAbandonedFault::AfterHealthFact)?;

        if let Some((config, epic)) = self.delivery_abandoned_notice_route(&tip)? {
            record.notice_job = self.insert_manager_notice(
                &config,
                epic,
                true,
                "session_state",
                &tip.id.to_string(),
                &format!("delivery_abandoned:{job_id}"),
                Some(tip.id),
                &json!({
                    "lead_session_id": tip.id,
                    "epic_id": epic,
                    "watched_session_id": delivery.watched,
                    "job_id": job_id,
                    "minutes_unconsumed": delivery.minutes,
                    "abandoned_at": abandoned_at_text,
                }),
                false,
            )?;
        }
        transaction.commit()?;
        Ok(Some(record))
    }

    /// The live manager scope and Epic when `tip` is that Epic's current lead.
    fn delivery_abandoned_notice_route(
        &self,
        tip: &Session,
    ) -> Result<Option<(HarnessManagerConfigV1, Uuid)>> {
        let (Some(project), Some(epic)) = (tip.project_id, tip.parent_id) else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none() || !self.manager_config_covers_epic(&config, epic)? {
            return Ok(None);
        }
        let Ok(lead) = self.manager_lead(project, epic) else {
            return Ok(None);
        };
        Ok((lead.id == tip.id).then_some((config, epic)))
    }

    /// Admit manager-facing transports that were deferred by the per-recipient
    /// enabled-watch cap. Durable notice rows are the retry owner: scheduler
    /// reconciliation and inbox settlement can recover an exact job even when
    /// the lead is still running and no new session-state event is produced.
    pub(crate) fn reconcile_deferred_manager_notice_transports(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<()> {
        let after = self.manager_notice_cursor_after(config, "deferred_transports", None)?;
        let (after_sequence, after_job) = if after.is_empty() {
            (0, String::new())
        } else {
            let (sequence, job) = after
                .split_once(':')
                .ok_or_else(|| refused("manager_invalid_stored_notice_cursor"))?;
            let sequence = sequence
                .parse::<i64>()
                .map_err(|_| refused("manager_invalid_stored_notice_cursor"))?;
            (sequence, job.to_string())
        };
        let mut statement = self.conn.prepare(
            "SELECT candidate.job_id,candidate.epic_id,
                (SELECT notice.source_session_id
                 FROM harness_manager_notices notice
                      INDEXED BY harness_manager_notices_unsettled_job
                 WHERE notice.job_id=candidate.job_id AND notice.retired_at IS NULL
                   AND notice.direction='to_manager' AND notice.settled_at IS NULL
                   AND notice.delivered_at IS NULL
                 ORDER BY notice.sequence DESC LIMIT 1)
             FROM harness_manager_notice_transport_candidates candidate
                  INDEXED BY harness_manager_notice_transport_candidate_page
             WHERE candidate.project_id=?1 AND candidate.manager_session_id=?2
               AND candidate.scope_version=?3
               AND (candidate.first_sequence>?4
                    OR (candidate.first_sequence=?4 AND candidate.job_id>?5))
             ORDER BY candidate.first_sequence,candidate.job_id LIMIT ?6",
        )?;
        let rows = statement
            .query_map(
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    after_sequence,
                    after_job,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let next_cursor = if rows.len() == MAX_NOTICE_RECONCILIATION_BATCH as usize {
            let (job, _, _) = rows
                .last()
                .expect("full deferred transport page has a tail");
            let sequence: i64 = self.conn.query_row(
                "SELECT first_sequence FROM harness_manager_notice_transport_candidates
                 WHERE job_id=?1",
                [job],
                |row| row.get(0),
            )?;
            Some(format!("{sequence:020}:{job}"))
        } else {
            None
        };
        let (action_job, _, _) = self.manager_action_watch_identity(config);
        for (job, epic, notice_source) in rows {
            let job =
                Uuid::parse_str(&job).map_err(|_| refused("manager_invalid_stored_identity"))?;
            if self
                .get_scheduled_job(&job)?
                .is_some_and(|scheduled| scheduled.enabled)
            {
                continue;
            }
            if job == action_job {
                self.ensure_manager_action_watch(config, &job.to_string())?;
                self.refresh_manager_notice_job(job)?;
                continue;
            }
            let Some(epic) = epic else {
                self.retire_obsolete_manager_notice_route(config, job)?;
                continue;
            };
            let epic =
                Uuid::parse_str(&epic).map_err(|_| refused("manager_invalid_stored_identity"))?;
            if !self.manager_config_covers_epic(config, epic)? {
                self.retire_obsolete_manager_notice_route(config, job)?;
                continue;
            }
            let lead = match self.manager_lead(config.project_id, epic) {
                Ok(lead) => lead,
                Err(_) => {
                    let Some(source) = notice_source else {
                        self.retire_obsolete_manager_notice_route(config, job)?;
                        continue;
                    };
                    let source = Uuid::parse_str(&source)
                        .map_err(|_| refused("manager_invalid_stored_identity"))?;
                    let Some(source) = self.get_session(source)? else {
                        self.retire_obsolete_manager_notice_route(config, job)?;
                        continue;
                    };
                    if source.parent_id != Some(epic)
                        || !matches!(
                            source.status,
                            SessionStatus::Completed
                                | SessionStatus::Failed
                                | SessionStatus::Interrupted
                                | SessionStatus::WaitingApproval
                                | SessionStatus::Archived
                        )
                    {
                        self.retire_obsolete_manager_notice_route(config, job)?;
                        continue;
                    }
                    source
                }
            };
            let (expected, source, target, _) = self.manager_watch_identity(config, &lead, true)?;
            if expected != job || source == target {
                self.retire_obsolete_manager_notice_route(config, job)?;
                continue;
            }
            self.ensure_manager_watch(config, &lead, true, &job.to_string(), false)?;
            self.refresh_manager_notice_job(job)?;
        }
        self.advance_manager_notice_cursor(
            config,
            "deferred_transports",
            None,
            next_cursor.as_deref(),
        )?;
        Ok(())
    }

    pub(crate) fn enqueue_manager_notice_scope_retirement(
        &self,
        config: &HarnessManagerConfigV1,
        retired_at: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO harness_manager_notice_scope_retirements(
                project_id,manager_session_id,scope_version,retired_at)
             VALUES(?1,?2,?3,?4)",
            params![
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                retired_at
            ],
        )?;
        Ok(())
    }

    /// Retire obsolete scope generations in bounded, restart-safe pages.
    /// Scope edits own one durable queue row; scheduler reconciliation drains
    /// it without manufacturing inbox retrieval or settlement evidence.
    pub fn reconcile_manager_notice_scope_retirements(&self) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT project_id,manager_session_id,scope_version,retired_at
             FROM harness_manager_notice_scope_retirements
                  INDEXED BY harness_manager_notice_scope_retirements_pending
             WHERE completed_at IS NULL
             ORDER BY retired_at,project_id,manager_session_id,scope_version LIMIT ?1",
        )?;
        let retirements = statement
            .query_map([MAX_SCOPE_RETIREMENTS_PER_PASS], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for (project, manager, scope, retired_at) in retirements {
            self.reconcile_manager_notice_scope_retirement_owner(
                Uuid::parse_str(&project)
                    .map_err(|_| refused("manager_invalid_stored_identity"))?,
                Uuid::parse_str(&manager)
                    .map_err(|_| refused("manager_invalid_stored_identity"))?,
                scope,
                &retired_at,
            )?;
        }
        Ok(())
    }

    /// Drain one exact old-scope owner with one bounded page per retained
    /// source: at most 256 action receipt obligations and at most 256 notice
    /// rows. The retained owner is completed only after both sources are empty.
    pub(crate) fn reconcile_manager_notice_scope_retirement_owner(
        &self,
        project: Uuid,
        manager: Uuid,
        scope: i64,
        retired_at: &str,
    ) -> Result<()> {
        // #2455: the escalations and the retirement of one page commit together.
        let own_transaction = if self.conn.is_autocommit() {
            Some(Transaction::new_unchecked(
                &self.conn,
                TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        self.escalate_manager_scope_retirement_page(project, manager, scope)?;
        self.adopt_manager_scope_retirement_page(project, manager, scope)?;
        self.conn.execute(
            "UPDATE harness_manager_action_notice_queue SET retired_at=?4
             WHERE rowid IN (
                SELECT rowid FROM harness_manager_action_notice_queue
                     INDEXED BY harness_manager_action_notice_pending
                WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                  AND reconciled_at IS NULL AND retired_at IS NULL
                ORDER BY queued_at,operation_id,operation_row_version LIMIT ?5
             )",
            params![
                project.to_string(),
                manager.to_string(),
                scope,
                retired_at,
                MAX_NOTICE_RECONCILIATION_BATCH
            ],
        )?;
        self.conn.execute(
            "UPDATE harness_manager_notices SET retired_at=?4
             WHERE id IN (
                SELECT id FROM harness_manager_notices
                     INDEXED BY harness_manager_notices_pending_scope_sequence
                WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                  AND retired_at IS NULL AND settled_at IS NULL
                ORDER BY sequence LIMIT ?5
             )",
            params![
                project.to_string(),
                manager.to_string(),
                scope,
                retired_at,
                MAX_NOTICE_RECONCILIATION_BATCH
            ],
        )?;
        let remaining: bool = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM harness_manager_action_notice_queue
                     INDEXED BY harness_manager_action_notice_pending
                WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                  AND reconciled_at IS NULL AND retired_at IS NULL
                UNION ALL
                SELECT 1 FROM harness_manager_notices
                     INDEXED BY harness_manager_notices_pending_scope_sequence
                WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                  AND retired_at IS NULL AND settled_at IS NULL
                LIMIT 1
             )",
            params![project.to_string(), manager.to_string(), scope],
            |row| row.get(0),
        )?;
        if !remaining {
            self.conn.execute(
                "UPDATE harness_manager_notice_scope_retirements
                 SET completed_at=?4
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND completed_at IS NULL",
                params![project.to_string(), manager.to_string(), scope, now()],
            )?;
        }
        if let Some(transaction) = own_transaction {
            transaction.commit()?;
        }
        Ok(())
    }

    /// #2455: before the retirement of one old-scope page, hand every
    /// unfinished failure on it to the current responsible owner. Selects the
    /// same pages, in the same order, as the retirement statements, so the
    /// failures escalated are exactly the obligations retired.
    fn escalate_manager_scope_retirement_page(
        &self,
        project: Uuid,
        manager: Uuid,
        scope: i64,
    ) -> Result<()> {
        let mut facts = Vec::new();
        let mut statement = self.conn.prepare(
            "SELECT receipt_json FROM harness_manager_action_notice_queue
                  INDEXED BY harness_manager_action_notice_pending
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND reconciled_at IS NULL AND retired_at IS NULL
             ORDER BY queued_at,operation_id,operation_row_version LIMIT ?4",
        )?;
        let receipts = statement
            .query_map(
                params![
                    project.to_string(),
                    manager.to_string(),
                    scope,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for receipt_json in receipts {
            let receipt: ManagerActionReceiptV2 = serde_json::from_str(&receipt_json)?;
            if matches!(
                receipt.state,
                ManagerActionStateV2::Queued | ManagerActionStateV2::Running
            ) {
                continue;
            }
            facts.push(ActionFailureFacts::from_receipt(&receipt, manager, scope));
        }
        let mut statement = self.conn.prepare(
            "SELECT kind,state_json FROM harness_manager_notices
                  INDEXED BY harness_manager_notices_pending_scope_sequence
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND retired_at IS NULL AND settled_at IS NULL
             ORDER BY sequence LIMIT ?4",
        )?;
        let notices = statement
            .query_map(
                params![
                    project.to_string(),
                    manager.to_string(),
                    scope,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        facts.extend(notices.iter().filter_map(|(kind, state_json)| {
            ActionFailureFacts::from_pending_notice(kind, state_json, manager, scope)
        }));
        for failure in facts {
            self.escalate_manager_action_failure(project, &failure)?;
        }
        Ok(())
    }

    /// #2469: before the retirement of one old-scope page, carry every
    /// pending, actionable, non-satellite notice to the live seat of the same
    /// project. Selects the same page, in the same order, as the retirement
    /// statement, so the notices carried are exactly the rows retired; the old
    /// row is retired unretrieved and keeps its evidence, and the successor
    /// reads (and settles) its own copy once.
    ///
    /// Carried: lead-to-manager mail notices (their message is re-issued under
    /// the live tuple) and `ledger_change` notices the manager may retrieve.
    /// Not carried: action results and their escalations (#2455 owns them),
    /// satellite reports (#2242 owns them), `session_state` (re-derived from
    /// the live lead state by the replacement itself), lead-facing mail (the
    /// open requests are re-issued by the replacement) and operator answers
    /// (an answer is addressed to the seat that asked; the successor inherits
    /// no authority to act on an operator gate). A notice whose Epic left the
    /// live scope is not carried, so a narrowed scope exposes no foreign mail.
    fn adopt_manager_scope_retirement_page(
        &self,
        project: Uuid,
        manager: Uuid,
        scope: i64,
    ) -> Result<()> {
        type Pending = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            i64,
        );
        let mut statement = self.conn.prepare(
            "SELECT kind,direction,subject_id,subject_version,epic_id,source_session_id,state_json,
                    sequence
             FROM harness_manager_notices
                  INDEXED BY harness_manager_notices_pending_scope_sequence
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND retired_at IS NULL AND settled_at IS NULL
             ORDER BY sequence LIMIT ?4",
        )?;
        let page = statement
            .query_map(
                params![
                    project.to_string(),
                    manager.to_string(),
                    scope,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| {
                    Ok::<Pending, rusqlite::Error>((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let carried = |notice: &Pending| match notice.0.as_str() {
            "message" => notice.1 == "to_manager",
            "ledger_change" => {
                notice.2 != super::satellite_reports::SATELLITE_REPORT_NOTICE_SUBJECT
                    && notice.2 != SEAT_REPLAY_DIGEST_SUBJECT
            }
            _ => false,
        };
        if !page.iter().any(carried) {
            return Ok(());
        }
        let Some(current) = self.get_harness_manager(project)? else {
            return Ok(());
        };
        if current.current_session_id.is_none()
            || current.is_revoked()
            || (current.manager_session_id == manager && current.row_version == scope)
        {
            return Ok(());
        }
        // #309: a backlog of versions of one work / intent subject is carried
        // as its latest version only. The latest is chosen over the whole old
        // scope, never the page: versions of one subject may straddle a page
        // boundary, and each page would otherwise adopt its own local latest.
        let mut latest_versioned: std::collections::HashMap<(String, Option<String>), i64> =
            std::collections::HashMap::new();
        if page
            .iter()
            .any(|n| carried(n) && is_versioned_ledger_notice(&n.0, &n.6))
        {
            let mut statement = self.conn.prepare(
                "SELECT subject_id,epic_id,max(sequence)
                 FROM harness_manager_notices
                      INDEXED BY harness_manager_notices_pending_scope_sequence
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND retired_at IS NULL AND settled_at IS NULL
                   AND kind='ledger_change'
                   AND CASE WHEN json_valid(state_json)
                            THEN json_extract(state_json,'$.record_kind') END
                       IN ('work','intent')
                 GROUP BY subject_id,epic_id",
            )?;
            let latest = statement
                .query_map(
                    params![project.to_string(), manager.to_string(), scope],
                    |row| {
                        Ok((
                            (row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?),
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            latest_versioned.extend(latest);
        }
        for notice in page.iter().filter(|n| carried(n)) {
            if is_versioned_ledger_notice(&notice.0, &notice.6)
                && latest_versioned.get(&(notice.2.clone(), notice.4.clone())) != Some(&notice.7)
            {
                continue;
            }
            let (kind, _, subject_id, subject_version, epic, source, state_json, _) = notice;
            let epic = epic
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| refused("manager_invalid_stored_identity"))?;
            if epic.is_some_and(|epic| !current.epic_ids.contains(&epic)) {
                continue;
            }
            if kind == "message" {
                let message = Uuid::parse_str(subject_id)
                    .map_err(|_| refused("manager_invalid_stored_identity"))?;
                self.guarded_adoption(|| {
                    self.adopt_pending_manager_message(&current, manager, scope, message)
                })?;
                continue;
            }
            let source = source
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| refused("manager_invalid_stored_identity"))?;
            self.guarded_adoption(|| {
                self.adopt_manager_ledger_notice(
                    &current,
                    manager,
                    scope,
                    epic,
                    source,
                    subject_id,
                    subject_version,
                    state_json,
                )
            })?;
        }
        Ok(())
    }

    /// One `ledger_change` notice carried to the live seat with its original
    /// state and a `carried_over` provenance marker (never overwritten, so a
    /// second replacement keeps the first origin).
    #[allow(clippy::too_many_arguments)]
    fn adopt_manager_ledger_notice(
        &self,
        current: &HarnessManagerConfigV1,
        from_manager: Uuid,
        from_scope: i64,
        epic: Option<Uuid>,
        source: Option<Uuid>,
        subject_id: &str,
        subject_version: &str,
        state_json: &str,
    ) -> Result<()> {
        let mut state: Value = serde_json::from_str(state_json)?;
        if ActionFailureFacts::from_pending_notice(
            "ledger_change",
            state_json,
            from_manager,
            from_scope,
        )
        .is_some()
            || state["record_kind"]
                == super::manager_action_failure_escalation::ACTION_FAILURE_ESCALATION
        {
            return Ok(());
        }
        if let Some(object) = state.as_object_mut() {
            object.entry("carried_over").or_insert_with(|| {
                json!({
                    "from_manager_session_id": from_manager,
                    "from_scope_version": from_scope,
                })
            });
        }
        let Some(epic) = epic else {
            // Project-wide: only the subjects the manager may retrieve.
            if !carried_project_ledger_subject(subject_id) {
                return Ok(());
            }
            let (job_id, _, _) = self.manager_action_watch_identity(current);
            self.ensure_manager_action_watch(current, subject_version)?;
            let recorded_at = now();
            self.conn.execute(
                "INSERT OR IGNORE INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',NULL,?4,'ledger_change',?6,?7,?8,?9,?9)",
                params![
                    Uuid::new_v4().to_string(),
                    job_id.to_string(),
                    current.project_id.to_string(),
                    current.manager_session_id.to_string(),
                    current.row_version,
                    subject_id,
                    subject_version,
                    serde_json::to_string(&state)?,
                    recorded_at,
                ],
            )?;
            self.refresh_manager_notice_job(job_id)?;
            return Ok(());
        };
        if self.manager_lead(current.project_id, epic).is_err() {
            return Ok(());
        }
        self.insert_manager_notice(
            current,
            epic,
            true,
            "ledger_change",
            subject_id,
            subject_version,
            source,
            &state,
            false,
        )?;
        Ok(())
    }

    /// #1310: retire, never delete, unsettled notices that no live seat can
    /// retrieve: their scope was replaced, or their manager lineage has no live
    /// seat, and they are older than the bound. One bounded page per pass; a
    /// retired notice keeps its row and records no retrieval.
    pub(crate) fn retire_orphaned_manager_notices(&self) -> Result<usize> {
        let cutoff = (Utc::now() - chrono::Duration::days(ORPHANED_NOTICE_RETIREMENT_DAYS))
            .to_rfc3339_opts(SecondsFormat::Nanos, true);
        // This lane is global, not owned by an appointment. Reserve the nil
        // owner in the existing cursor table so progress survives restarts and
        // shares the reconciler's retirement transaction. No new schema needed.
        let global_owner = Uuid::nil().to_string();
        let after: String = self
            .conn
            .query_row(
                "SELECT after_key FROM harness_manager_notice_reconcile_cursors
             WHERE project_id=?1 AND manager_session_id=?1 AND scope_version=1
               AND lane='orphaned_notices' AND owner_id=''",
                [&global_owner],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        let after: (String, String, i64, i64) = if after.is_empty() {
            Default::default()
        } else {
            serde_json::from_str(&after)?
        };
        // #8536: a notice under the nil seat has no manager to orphan it; it waits for the first appointment.
        // A live anchor with no children is provably its own lineage tip.
        // Exclude it before LIMIT. Anchors with children still require the
        // authoritative Rust lineage checks (committed edges, forks, scope).
        let mut statement = self.conn.prepare(
            "SELECT n.id,n.job_id,n.project_id,n.manager_session_id,n.scope_version,n.sequence
             FROM harness_manager_notices n
                  INDEXED BY harness_manager_notices_pending_scope_sequence
             WHERE n.retired_at IS NULL AND n.settled_at IS NULL AND n.recorded_at<?1
               AND n.manager_session_id<>?7
               AND (n.project_id,n.manager_session_id,n.scope_version,n.sequence)>(?3,?4,?5,?6)
               AND NOT EXISTS (
                   SELECT 1 FROM harness_manager_scopes scope
                   JOIN sessions anchor ON anchor.id=scope.manager_session_id
                   WHERE scope.project_id=n.project_id
                     AND scope.manager_session_id=n.manager_session_id
                     AND scope.row_version=n.scope_version
                     AND anchor.project_id=n.project_id
                     AND anchor.session_kind IN
                         ('Standard','TaskRabbit','Bug','Story','Task','Feature','Refactor','Research')
                     AND anchor.status NOT IN ('Archived','Deleted')
                     AND NOT EXISTS (SELECT 1 FROM sessions child
                                     WHERE child.continued_from=anchor.id)
               )
             ORDER BY n.project_id,n.manager_session_id,n.scope_version,n.sequence
             LIMIT ?2",
        )?;
        let rows = statement
            .query_map(
                params![
                    cutoff,
                    MAX_ORPHANED_NOTICES_PER_PASS,
                    after.0,
                    after.1,
                    after.2,
                    after.3,
                    global_owner
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        // Advance past inspected live rows too. A short/empty page wraps on
        // the next pass, revisiting owners that have since become orphaned.
        let next_cursor = if let Some((_, _, project, manager, scope, sequence)) = rows
            .last()
            .filter(|_| rows.len() == MAX_ORPHANED_NOTICES_PER_PASS as usize)
        {
            serde_json::to_string(&(project, manager, scope, sequence))?
        } else {
            String::new()
        };
        let retired = now();
        let mut jobs = std::collections::BTreeSet::new();
        let mut owners = std::collections::HashMap::new();
        let mut count = 0;
        for (id, job, project, manager, scope, _) in rows {
            let owner = (project.clone(), manager.clone(), scope);
            let orphaned = if let Some(known) = owners.get(&owner) {
                *known
            } else {
                let current_scope: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM harness_manager_scopes
                     WHERE project_id=?1 AND manager_session_id=?2 AND row_version=?3)",
                    params![project, manager, scope],
                    |row| row.get(0),
                )?;
                let orphaned = !current_scope
                    || match (Uuid::parse_str(&project), Uuid::parse_str(&manager)) {
                        (Ok(project), Ok(manager)) => {
                            super::harness_manager::current_manager_session_on(
                                &self.conn, project, manager,
                            )
                            .is_none()
                        }
                        _ => true,
                    };
                owners.insert(owner, orphaned);
                orphaned
            };
            if !orphaned {
                continue;
            }
            count += self.conn.execute(
                "UPDATE harness_manager_notices SET retired_at=?2
                 WHERE id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                params![id, retired],
            )?;
            jobs.insert(job);
        }
        for job in jobs {
            self.refresh_manager_notice_job(
                Uuid::parse_str(&job).map_err(|_| refused("manager_invalid_stored_identity"))?,
            )?;
        }
        self.conn.execute(
            "INSERT INTO harness_manager_notice_reconcile_cursors(
                 project_id,manager_session_id,scope_version,lane,owner_id,after_key,cycle,updated_at)
             VALUES(?1,?1,1,'orphaned_notices','',?2,CASE WHEN ?2='' THEN 1 ELSE 0 END,?3)
             ON CONFLICT(project_id,manager_session_id,scope_version,lane,owner_id)
             DO UPDATE SET after_key=excluded.after_key,
                 cycle=cycle+CASE WHEN excluded.after_key='' THEN 1 ELSE 0 END,
                 updated_at=excluded.updated_at",
            params![global_owner, next_cursor, retired],
        )?;
        Ok(count)
    }

    /// Retire a transport whose persisted source/target route is no longer
    /// reachable under the current scope. Retirement is distinct from inbox
    /// retrieval: background reconciliation must never claim a reader or
    /// populate retrieval/settlement evidence.
    fn retire_obsolete_manager_notice_route(
        &self,
        config: &HarnessManagerConfigV1,
        job_id: Uuid,
    ) -> Result<()> {
        let retired = now();
        self.conn.execute(
            RETIRE_OBSOLETE_MANAGER_NOTICE_ROUTE_SQL,
            params![
                job_id.to_string(),
                retired,
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                MAX_OBSOLETE_NOTICES_PER_JOB
            ],
        )?;
        self.refresh_manager_notice_job(job_id)
    }

    fn pending_manager_notice_candidates(
        &self,
        config: &HarnessManagerConfigV1,
        direction: &str,
        epic: Option<Uuid>,
        request: &AgentManagerInboxRequestV1,
        actionable_only: bool,
    ) -> Result<Vec<StoredNotice>> {
        // #2871: the actionable pass has nothing to add to a request-scoped
        // read (one exchange, fully returned).
        if actionable_only && request.request_id.is_some() {
            return Ok(Vec::new());
        }
        let mut arguments = vec![
            SqlValue::Text(config.project_id.to_string()),
            SqlValue::Text(config.manager_session_id.to_string()),
            SqlValue::Integer(config.row_version),
            SqlValue::Text(direction.to_owned()),
        ];
        let sql = if let Some(request_id) = request.request_id {
            arguments.push(SqlValue::Text(request_id.to_string()));
            let epic_filter = if let Some(epic) = epic {
                arguments.push(SqlValue::Text(epic.to_string()));
                " AND epic_id=?6"
            } else {
                ""
            };
            let after = arguments.len() + 1;
            arguments.push(SqlValue::Integer(request.after_notice_sequence));
            let kind = arguments.len() + 1;
            arguments.push(
                request
                    .notice_kind
                    .clone()
                    .map_or(SqlValue::Null, SqlValue::Text),
            );
            let page_filter =
                format!(" AND sequence>?{after} AND (?{kind} IS NULL OR kind=?{kind})");
            let limit = arguments.len() + 1;
            arguments.push(SqlValue::Integer(MAX_NOTICE_RETRIEVAL_SCAN));
            format!(
                "SELECT * FROM (
                    SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                         INDEXED BY harness_manager_notices_pending_subject_sequence
                    WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                      AND direction=?4 AND kind='message' AND subject_id=?5
                      AND retired_at IS NULL AND settled_at IS NULL{epic_filter}{page_filter}
                    UNION ALL
                    SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                         INDEXED BY harness_manager_notices_pending_request_sequence
                    WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                      AND direction=?4 AND kind='message'
                      AND json_extract(state_json,'$.request_id')=?5 AND subject_id<>?5
                      AND retired_at IS NULL AND settled_at IS NULL{epic_filter}{page_filter}
                 ) ORDER BY sequence LIMIT ?{limit}"
            )
        } else {
            let index = if let Some(epic) = epic {
                arguments.push(SqlValue::Text(epic.to_string()));
                "harness_manager_notices_pending_epic_sequence"
            } else {
                "harness_manager_notices_pending_direction_sequence"
            };
            let epic_filter = if epic.is_some() {
                " AND epic_id=?5"
            } else {
                ""
            };
            let after = arguments.len() + 1;
            arguments.push(SqlValue::Integer(request.after_notice_sequence));
            let kind = arguments.len() + 1;
            arguments.push(
                request
                    .notice_kind
                    .clone()
                    .map_or(SqlValue::Null, SqlValue::Text),
            );
            let page_filter =
                format!(" AND sequence>?{after} AND (?{kind} IS NULL OR kind=?{kind})");
            let limit = arguments.len() + 1;
            arguments.push(SqlValue::Integer(MAX_NOTICE_RETRIEVAL_SCAN));
            let actionable_filter = if actionable_only {
                format!(" AND {ACTIONABLE_NOTICE_PREDICATE} AND NOT {ROUTINE_NOTICE_PREDICATE}")
            } else {
                String::new()
            };
            format!(
                "SELECT {NOTICE_COLUMNS} FROM harness_manager_notices INDEXED BY {index}
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND direction=?4 AND retired_at IS NULL AND settled_at IS NULL
                   {epic_filter}{page_filter}{actionable_filter}
                 ORDER BY sequence LIMIT ?{limit}"
            )
        };
        let mut statement = self.conn.prepare(&sql)?;
        Ok(statement
            .query_map(params_from_iter(arguments.iter()), read_notice)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn pending_manager_notice_candidates_remain(
        &self,
        config: &HarnessManagerConfigV1,
        direction: &str,
        epic: Option<Uuid>,
        request: &AgentManagerInboxRequestV1,
        after: Option<i64>,
    ) -> Result<bool> {
        let Some(after) = after else {
            return Ok(false);
        };
        // One request has one original message and at most 32 replies. The
        // exact subject/request indexes return the whole bounded exchange.
        if request.request_id.is_some() {
            return Ok(false);
        }
        if let Some(epic) = epic {
            return Ok(self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM harness_manager_notices
                         INDEXED BY harness_manager_notices_pending_epic_sequence
                    WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                      AND direction=?4 AND epic_id=?5 AND retired_at IS NULL
                      AND settled_at IS NULL AND sequence>?6 AND (?7 IS NULL OR kind=?7)
                 )",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    direction,
                    epic.to_string(),
                    after,
                    request.notice_kind
                ],
                |row| row.get(0),
            )?);
        }
        Ok(self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM harness_manager_notices
                     INDEXED BY harness_manager_notices_pending_direction_sequence
                WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                  AND direction=?4 AND retired_at IS NULL
                  AND settled_at IS NULL AND sequence>?5 AND (?6 IS NULL OR kind=?6)
             )",
            params![
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                direction,
                after,
                request.notice_kind
            ],
            |row| row.get(0),
        )?)
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn retrieve_manager_notices(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        is_manager: bool,
        limit: u16,
        request_id: Option<Uuid>,
    ) -> Result<(Vec<HarnessManagerNoticeV1>, bool)> {
        let request = AgentManagerInboxRequestV1 {
            limit,
            request_id,
            ..Default::default()
        };
        let (notices, more, _) =
            self.retrieve_manager_notices_page(config, caller, is_manager, &request)?;
        Ok((notices, more))
    }

    fn manager_notice_owned_by_caller(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        is_manager: bool,
        row: &StoredNotice,
    ) -> Result<bool> {
        let scoped = (is_manager
            && (row.public.kind == "action_result"
                || (row.public.kind == "ledger_change"
                    && (carried_project_ledger_subject(&row.public.subject_id)
                        || row.public.subject_id
                            == super::satellite_reports::SATELLITE_REPORT_NOTICE_SUBJECT
                        || row.public.subject_id
                            == super::satellite_reports::SATELLITE_REPORT_FAILURE_NOTICE_SUBJECT)
                    && row.public.epic_id.is_none())))
            || row
                .public
                .epic_id
                .is_some_and(|epic| config.epic_ids.contains(&epic));
        Ok(scoped
            && row.public.direction == if is_manager { "to_manager" } else { "to_lead" }
            && self
                .manager_lineage_tip(row.public.recipient_session_id)
                .ok()
                == Some(caller)
            && self
                .harness_manager_watch_route(row.job_id)?
                .is_some_and(|(_, target)| target == caller))
    }

    /// Called inside the inbox transaction. Unknown and foreign IDs have the
    /// same refusal, and any invalid ID rolls back the entire batch.
    pub(crate) fn settle_manager_notice_ids(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        is_manager: bool,
        ids: &[Uuid],
    ) -> Result<()> {
        let settled = now();
        let mut jobs = std::collections::HashSet::new();
        for id in ids {
            let query = format!(
                // sql-dynamic-ok: fixed columns only; request values are bound.
                "SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                WHERE id=?1 AND project_id=?2 AND manager_session_id=?3 AND scope_version=?4
                AND retired_at IS NULL"
            );
            let row = self
                .conn
                .query_row(
                    &query,
                    params![
                        id.to_string(),
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version
                    ],
                    read_notice,
                )
                .optional()?;
            let Some(row) = row else {
                return Err(refused("manager_notice_not_authorized"));
            };
            if !self.manager_notice_owned_by_caller(config, caller, is_manager, &row)? {
                return Err(refused("manager_notice_not_authorized"));
            }
            self.conn.execute(
                "UPDATE harness_manager_notices
                SET retrieved_at=COALESCE(retrieved_at,?2),settled_at=COALESCE(settled_at,?2)
                WHERE id=?1",
                params![id.to_string(), settled],
            )?;
            jobs.insert(row.job_id);
        }
        for job in jobs {
            self.refresh_manager_notice_job(job)?;
        }
        Ok(())
    }

    /// #3068: the retained rows behind `read_notice_ids`, in the order asked.
    /// Settlement keeps the full payload, so a summary drain is never final.
    /// Read-only: no settle, no retire, no cursor. An unknown, retired or
    /// foreign ID has the one `manager_notice_not_authorized` refusal, and an
    /// invalid ID refuses the whole call.
    pub(crate) fn read_manager_notice_ids(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        is_manager: bool,
        ids: &[Uuid],
    ) -> Result<Vec<HarnessManagerNoticeV1>> {
        let query = format!(
            // sql-dynamic-ok: fixed columns only; request values are bound.
            "SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
            WHERE id=?1 AND project_id=?2 AND manager_session_id=?3 AND scope_version=?4
            AND retired_at IS NULL"
        );
        let read_at = now();
        let mut notices = Vec::with_capacity(ids.len());
        for id in ids {
            let row = self
                .conn
                .query_row(
                    &query,
                    params![
                        id.to_string(),
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version
                    ],
                    read_notice,
                )
                .optional()?;
            let Some(mut row) = row else {
                return Err(refused("manager_notice_not_authorized"));
            };
            if !self.manager_notice_owned_by_caller(config, caller, is_manager, &row)? {
                return Err(refused("manager_notice_not_authorized"));
            }
            self.conn.execute(
                "INSERT OR IGNORE INTO harness_manager_notice_payload_reads(notice_id,read_at)
                 VALUES(?1,?2)",
                params![id.to_string(), read_at],
            )?;
            // Same seat-lineage presentation as a first retrieval (#1310).
            if row.public.recipient_session_id != caller
                && self
                    .manager_lineage_tip(row.public.recipient_session_id)
                    .ok()
                    == Some(caller)
            {
                row.public.recipient_session_id = caller;
            }
            self.project_provider_window_notice(config.project_id, &mut row.public)?;
            notices.push(row.public);
        }
        Ok(notices)
    }

    // #309: a manager reads one work/intent notice per subject; #9265: older versions retire only once the latest is returned.
    fn ledger_notice_successor_state(
        &self,
        config: &HarnessManagerConfigV1,
        row: &StoredNotice,
    ) -> Result<i64> {
        let public = &row.public;
        if !is_work_or_intent_ledger_notice(public) {
            return Ok(0);
        }
        // #9265: a settled later version was already shown, so it supersedes this row as much as a pending one.
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(CASE WHEN later.settled_at IS NULL THEN 2 ELSE 1 END),0)
                 FROM harness_manager_notices later
                 WHERE later.project_id=?1 AND later.manager_session_id=?2
                   AND later.scope_version=?3 AND later.direction='to_manager'
                   AND later.kind='ledger_change' AND later.subject_id=?4
                   AND later.epic_id IS ?5 AND later.sequence>?6
                   AND later.retired_at IS NULL
                   AND json_extract(later.state_json,'$.record_kind') IN ('work','intent')",
            params![
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                public.subject_id,
                public.epic_id.map(|epic| epic.to_string()),
                public.sequence
            ],
            |found| found.get(0),
        )?)
    }

    fn retire_ledger_notices_superseded_by(
        &self,
        config: &HarnessManagerConfigV1,
        returned: &[StoredNotice],
    ) -> Result<()> {
        let retired = now();
        let mut jobs = std::collections::HashSet::new();
        for row in returned {
            let public = &row.public;
            if !is_work_or_intent_ledger_notice(public) {
                continue;
            }
            let mut statement = self.conn.prepare(
                "SELECT n.id,n.job_id FROM harness_manager_notices n
                 WHERE n.project_id=?1 AND n.manager_session_id=?2 AND n.scope_version=?3
                   AND n.direction='to_manager' AND n.kind='ledger_change'
                   AND n.subject_id=?4 AND n.epic_id IS ?5 AND n.sequence<?6
                   AND n.retired_at IS NULL AND n.settled_at IS NULL
                   AND json_extract(n.state_json,'$.record_kind') IN ('work','intent')
                 ORDER BY n.sequence LIMIT ?7",
            )?;
            let superseded = statement
                .query_map(
                    params![
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        public.subject_id,
                        public.epic_id.map(|epic| epic.to_string()),
                        public.sequence,
                        SUPERSEDED_LEDGER_NOTICE_BATCH
                    ],
                    |found| Ok((found.get::<_, String>(0)?, found.get::<_, String>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            for (id, job_id) in superseded {
                self.conn.execute(
                    "UPDATE harness_manager_notices SET retired_at=?2
                     WHERE id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                    params![id, retired],
                )?;
                jobs.insert(
                    Uuid::parse_str(&job_id)
                        .map_err(|_| refused("manager_invalid_stored_identity"))?,
                );
            }
        }
        for job in jobs {
            self.refresh_manager_notice_job(job)?;
        }
        Ok(())
    }

    pub fn retrieve_manager_notices_page(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        is_manager: bool,
        request: &AgentManagerInboxRequestV1,
    ) -> Result<(Vec<HarnessManagerNoticeV1>, bool, Option<i64>)> {
        let direction = if is_manager { "to_manager" } else { "to_lead" };
        let epic = if is_manager {
            None
        } else {
            self.manager_session(caller)?.parent_id
        };
        let retrieved = now();
        let mut live = Vec::new();
        let mut jobs = std::collections::HashSet::new();
        let mut retired_stale = false;
        let mut skipped_in_order = false;
        // #2871: actionable notices (satellite reports, QA Issues, worker
        // context caps) are read ahead of routine ones, so a one-page read
        // never leaves them behind a backlog. They sit outside the sequence
        // cursor: only rows of the in-order scan advance `last_sequence`, so
        // routine notices an actionable-first page skipped are still reached.
        let scan =
            self.pending_manager_notice_candidates(config, direction, epic, request, false)?;
        let last_candidate_sequence = scan.last().map(|row| row.public.sequence);
        // A kind-filtered request is already a bounded ordered scan over only
        // matching rows. Keep it in sequence order so its cursor cannot jump
        // over matching, non-actionable notices when actionable rows are
        // normally prioritized ahead of the backlog.
        let mut ahead = if request.notice_kind.is_some() {
            Vec::new()
        } else {
            self.pending_manager_notice_candidates(config, direction, epic, request, true)?
        };
        ahead.truncate(usize::from(request.limit) + 1);
        let ahead_ids: std::collections::HashSet<Uuid> =
            ahead.iter().map(|row| row.public.notice_id).collect();
        let rows: Vec<(StoredNotice, bool)> = ahead
            .into_iter()
            .map(|row| (row, true))
            .chain(
                scan.into_iter()
                    .filter(|row| !ahead_ids.contains(&row.public.notice_id))
                    .map(|row| (row, false)),
            )
            .collect();
        let mut last_sequence = request.after_notice_sequence;
        for (row, ahead) in rows {
            let sequence = row.public.sequence;
            let authorized =
                self.manager_notice_owned_by_caller(config, caller, is_manager, &row)?;
            // #9265: a superseded work/intent notice is withheld until its latest version is on the returned page, then retired.
            let successor = if is_manager && authorized {
                self.ledger_notice_successor_state(config, &row)?
            } else {
                0
            };
            if !authorized || successor == 1 {
                // Each call retires a bounded stale prefix without fabricating
                // retrieval evidence. Repeated retrieval therefore makes
                // forward progress without changing durable mail/gates.
                let changed = self.conn.execute(
                    "UPDATE harness_manager_notices SET retired_at=?2
                     WHERE id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                    params![row.public.notice_id.to_string(), retrieved],
                )?;
                if changed != 1 {
                    return Err(refused("manager_notice_changed"));
                }
                if !ahead {
                    last_sequence = sequence;
                }
                retired_stale = true;
                jobs.insert(row.job_id);
                continue;
            }
            if successor == 2 {
                if !ahead {
                    last_sequence = sequence;
                    skipped_in_order = true;
                }
                continue;
            }
            live.push(row);
            if live.len() > usize::from(request.limit) {
                break;
            }
            if !ahead {
                last_sequence = sequence;
            }
        }
        let unscanned = self.pending_manager_notice_candidates_remain(
            config,
            direction,
            epic,
            request,
            last_candidate_sequence,
        )?;
        // #1310: `more` must let the caller continue. A page that settled or
        // retired nothing cannot make the next call any different, so it never
        // claims a continuation.
        let progressed = !live.is_empty() || retired_stale || skipped_in_order;
        let more = live.len() > usize::from(request.limit) || (unscanned && progressed);
        live.truncate(usize::from(request.limit));
        if is_manager {
            self.retire_ledger_notices_superseded_by(config, &live)?;
        }
        for row in &mut live {
            self.project_provider_window_notice(config.project_id, &mut row.public)?;
            let changed = self.conn.execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                params![row.public.notice_id.to_string(), retrieved],
            )?;
            if changed != 1 {
                return Err(refused("manager_notice_changed"));
            }
            self.conn.execute(
                "INSERT OR IGNORE INTO harness_manager_notice_payload_reads(notice_id,read_at)
                 VALUES(?1,?2)",
                params![row.public.notice_id.to_string(), retrieved],
            )?;
            row.public.retrieved_at =
                super::parse_timestamp(&retrieved).map_err(DaemonError::Store)?;
            row.public.settled_at = row.public.retrieved_at;
            // #1310: a notice addressed to a predecessor seat of this lineage
            // is read, and reported, as addressed to the seat that retrieves it.
            if row.public.recipient_session_id != caller
                && self
                    .manager_lineage_tip(row.public.recipient_session_id)
                    .ok()
                    == Some(caller)
            {
                row.public.recipient_session_id = caller;
            }
            jobs.insert(row.job_id);
        }
        for job in jobs {
            self.refresh_manager_notice_job(job)?;
        }
        self.reconcile_deferred_manager_notice_transports(config)?;
        Ok((
            live.into_iter().map(|row| row.public).collect(),
            more,
            more.then_some(last_sequence),
        ))
    }

    pub(crate) fn manager_v2_project_decision_retrieval(
        &self,
        config: &HarnessManagerConfigV1,
        row: &mut Value,
    ) -> Result<()> {
        let mut seen = serde_json::Map::new();
        for role in ["manager", "lead"] {
            let key = format!("{role}:{}", row["key"].as_str().unwrap_or_default());
            if let Some(record) = self.manager_v2_record(config, "decision_retrieval", &key)? {
                if record.payload["target_digest"] == row["target_digest"] {
                    seen.insert(role.into(), record.payload);
                }
            }
        }
        row["answer_retrieval"] = Value::Object(seen);
        Ok(())
    }

    /// Called only after the authenticated page has survived its observation
    /// fence. An operator viewing the board does not manufacture agent retrieval.
    pub fn manager_v2_retrieve_decision_answers(
        &self,
        caller: Uuid,
        result: &mut ManagerInspectionV2,
    ) -> Result<()> {
        if result.section != ManagerInspectSectionV2::Decisions {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (config, is_manager) = match self.manager_config_for_caller(caller) {
            Ok(current) => current,
            // #1235: the global seat reads the decision board without
            // recording a manager or lead retrieval in the project's ledger.
            Err(_) if self.is_global_seat(caller)? => return Ok(()),
            Err(denial) => return Err(denial),
        };
        if result.scope_version != config.row_version {
            return Err(refused("manager_v2_scope_changed"));
        }
        let role = if is_manager { "manager" } else { "lead" };
        for row in &mut result.rows {
            if row["type"] != "decision" || row["answer"].is_null() {
                continue;
            }
            let key = row["key"]
                .as_str()
                .ok_or_else(|| refused("manager_v2_decision_changed"))?;
            let live = self
                .manager_v2_record(&config, "decision", &key)?
                .ok_or_else(|| refused("manager_v2_decision_changed"))?;
            if live.payload["target_digest"] != row["target_digest"]
                || Some(live.row_version) != row["row_version"].as_i64()
            {
                return Err(refused("manager_v2_decision_changed"));
            }
            let epic = live
                .epic_id
                .ok_or_else(|| refused("manager_v2_decision_target_required"))?;
            if !config.epic_ids.contains(&epic)
                || (!is_manager && self.manager_lead(config.project_id, epic)?.id != caller)
            {
                return Err(refused("manager_v2_scope_denied"));
            }
            let retrieval_key = format!("{role}:{key}");
            let old = self.manager_v2_record(&config, "decision_retrieval", &retrieval_key)?;
            if !old.as_ref().is_some_and(|r| {
                r.payload["target_digest"] == row["target_digest"]
                    && r.payload["actor_session_id"] == caller.to_string()
            }) {
                self.manager_v2_record_changed(&config,"decision_retrieval",&retrieval_key,Some(epic),
                    &json!({"decision_key":key,"target_digest":row["target_digest"],"actor_session_id":caller,"role":role,"retrieved_at":now()}))?;
            }
            self.manager_v2_project_decision_retrieval(&config, row)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Both v1 terminal reconciliation and v2 semantic reconciliation use this
    /// same signature, so two producers cannot alternately re-arm one notice.
    pub(crate) fn manager_v2_notice_signature(
        &self,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        to_manager: bool,
    ) -> Result<Option<String>> {
        let Some(policy) = self
            .get_harness_manager_policy(config.project_id)?
            .filter(|p| !p.revoked)
        else {
            return Ok(None);
        };
        let epic = lead
            .parent_id
            .ok_or_else(|| refused("manager_legal_epic_required"))?;
        // The immutable event sequence is a constant-time monotonic witness for
        // all ledger changes in this scope. Exact records are materialized by
        // their own keyset cursors below; signatures never expand the ledger.
        let ledger_sequence: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM harness_manager_v2_events
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3",
            params![
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version
            ],
            |row| row.get(0),
        )?;
        let question = manager_notice_question_projection(&lead.pending_question)?;
        let sequence: i64 = self.conn.query_row("SELECT COALESCE(MAX(sequence),0) FROM harness_manager_messages WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3 AND epic_id=?4",params![config.project_id.to_string(),config.manager_session_id.to_string(),config.row_version,epic.to_string()],|r|r.get(0))?;
        Ok(Some(fingerprint(
            &json!({"policy_version":policy.row_version,"lead":lead.id,
            "status":lead.status,"stop_reason":lead.stop_reason,"question":question,
            "ledger_sequence":ledger_sequence,
            "decision_generation":self.manager_v2_decision_generation(config,Some(epic))?,
            "global_decision_generation":if to_manager {Some(self.manager_v2_decision_generation(config,None)?)} else {None},
            "mail_sequence":sequence,"to_manager":to_manager}),
        )?))
    }

    fn manager_v2_notice_record_page(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
        kind: &str,
    ) -> Result<Vec<super::harness_manager_v2::ManagerRecordV2>> {
        let lane = format!("v2_{kind}");
        let after = self.manager_notice_cursor_after(config, &lane, Some(epic))?;
        let epic_key = if kind == "coordinator_error" {
            None
        } else {
            Some(epic.to_string())
        };
        if kind == "work" {
            // Integrated work is no longer a live work fact. It still needs
            // its exact ledger_change notice when a post-commit hint is lost.
            let mut statement = self.conn.prepare(WORK_FACT_NOTICE_PAGE_SQL)?;
            let keys = statement
                .query_map(
                    params![
                        config.project_id.to_string(),
                        epic.to_string(),
                        after,
                        MAX_NOTICE_RECORDS_PER_EPIC_PASS
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            return self.manager_v2_notice_record_keys(config, epic, kind, &lane, &after, keys);
        }
        if super::manager_ledger::is_work_fact(kind) {
            // D19: work facts survive seat moves, so they page by Epic, not seat.
            let keys = self.manager_v2_fact_keys_after(
                config.project_id,
                epic,
                kind,
                &after,
                MAX_NOTICE_RECORDS_PER_EPIC_PASS,
            )?;
            return self.manager_v2_notice_record_keys(config, epic, kind, &lane, &after, keys);
        }
        let mut statement = self.conn.prepare(
            "SELECT record_key FROM harness_manager_v2_records
                 INDEXED BY harness_manager_notice_record_page
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND epic_id IS ?4 AND kind=?5 AND archived=0 AND record_key>?6
             ORDER BY record_key LIMIT ?7",
        )?;
        let keys = statement
            .query_map(
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    epic_key,
                    kind,
                    after,
                    MAX_NOTICE_RECORDS_PER_EPIC_PASS
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        self.manager_v2_notice_record_keys(config, epic, kind, &lane, &after, keys)
    }

    fn manager_v2_notice_record_keys(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
        kind: &str,
        lane: &str,
        after: &str,
        keys: Vec<String>,
    ) -> Result<Vec<super::harness_manager_v2::ManagerRecordV2>> {
        if keys.is_empty() && !after.is_empty() {
            self.advance_manager_notice_cursor(config, lane, Some(epic), None)?;
            return self.manager_v2_notice_record_page(config, epic, kind);
        }
        self.advance_manager_notice_cursor(
            config,
            lane,
            Some(epic),
            keys.last().map(String::as_str),
        )?;
        keys.into_iter()
            .map(|key| {
                self.manager_v2_record(config, kind, &key)?
                    .ok_or_else(|| refused("manager_v2_record_missing"))
            })
            .collect()
    }

    /// Retain the last observed lead independently of the live pointer. Cleanup
    /// may clear that pointer before the next notice pass (#3908). The record
    /// changes only on availability transitions; its version dedupes each loss
    /// and the seat-routed transport works even after the lead disappears.
    fn reconcile_manager_lead_presence(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
    ) -> Result<()> {
        let key = epic.to_string();
        let previous = self.manager_v2_record(config, "lead_presence", &key)?;
        let pointer = self.get_session(epic)?.and_then(|row| row.lead_session_id);
        let lead_id = pointer.or_else(|| {
            previous.as_ref()?.payload["lead_session_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
        });
        let Some(lead_id) = lead_id else {
            return Ok(());
        };
        let lead = self.get_session(lead_id)?;
        let cause = match lead.as_ref().map(|row| row.status) {
            None => Some("missing"),
            Some(SessionStatus::Archived) => Some("archived"),
            Some(SessionStatus::Deleted) => Some("deleted"),
            Some(SessionStatus::Failed) => Some("failed"),
            _ if pointer.is_none() => Some("unassigned"),
            _ => None,
        };
        // A loss remains one episode if a later cleanup changes Failed to
        // Archived, or removes the pointer. Preserve the first known cause.
        let state = if let Some(previous) = previous.as_ref().filter(|record| {
            record.payload["lead_session_id"] == json!(lead_id)
                && record.payload["lost"] == true
                && cause.is_some()
        }) {
            previous.payload.clone()
        } else {
            json!({"lead_session_id":lead_id,"lost":cause.is_some(),"cause":cause})
        };
        // Presence is reconciliation's internal projection, not a new ledger
        // event: emitting one would invalidate the notice signature while the
        // notice pass itself runs and re-arm otherwise unchanged watches.
        let record = match previous {
            Some(record) if record.payload == state => record,
            previous => self.manager_v2_put_record(
                config,
                "lead_presence",
                &key,
                Some(epic),
                previous.map_or(0, |record| record.row_version),
                &state,
            )?,
        };
        // Failed leads already have a semantic session-state notice. Retain
        // that transport and subject, and do not announce its later cleanup
        // as a second loss.
        if state["lost"] != true || state["cause"] == "failed" {
            return Ok(());
        }
        self.insert_manager_notice(
            config,
            epic,
            true,
            "session_state",
            &format!("lead-loss:{epic}"),
            &record.row_version.to_string(),
            Some(lead_id),
            &json!({"epic_id":epic,"lead_session_id":lead_id,"lead_lost":true,
                "cause":state["cause"],"stop_reason":lead.as_ref().and_then(|row| row.stop_reason.as_ref()),
                "next_action":"inspect_lead"}),
            true,
        )?;
        Ok(())
    }

    pub fn manager_v2_reconcile_notices(&self, config: &HarnessManagerConfigV1) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(current) = self.get_harness_manager_notice_config(config.project_id)? else {
            return Ok(());
        };
        if (current.manager_session_id, current.row_version)
            != (config.manager_session_id, config.row_version)
        {
            return Ok(());
        }
        let config = &current;
        if self
            .get_harness_manager_policy(config.project_id)?
            .is_none_or(|p| p.revoked)
        {
            return Ok(());
        }
        let mut replay = ReplayDigest::default();
        let epics = self.manager_notice_epic_page(config, "v2_epics")?;
        self.visit_pm_rulable_decisions(config, Some(&epics), usize::MAX, |decision| {
            self.record_manager_decision_notice(config, &decision)?;
            replay.pending_decision_count += 1;
            if replay.named_decisions.len() < REPLAY_DIGEST_MAX_NAMED {
                replay.named_decisions.push(decision);
            }
            Ok(())
        })?;
        self.visit_covered_decisions(
            config,
            Some(&epics),
            usize::MAX,
            super::manager_decision_rulings::DecisionOwner::Operator,
            |decision| {
                self.record_manager_operator_question_notice(config, &decision)?;
                Ok(())
            },
        )?;
        for epic in epics {
            self.reconcile_manager_lead_presence(config, epic)?;
            let Ok(lead) = self.manager_lead(config.project_id, epic) else {
                continue;
            };
            if matches!(
                lead.status,
                SessionStatus::Completed
                    | SessionStatus::Failed
                    | SessionStatus::Interrupted
                    | SessionStatus::WaitingApproval
            ) || lead.pending_question.is_some()
            {
                self.record_manager_session_notice(config, &lead)?;
            }
            // #3780: a record last written before this seat's scope or this
            // lead existed is inherited, not news. A seat appointment or a
            // lead takeover re-routes every live record to a new transport;
            // an inherited record that needs no action reaches the seat in
            // one digest, and an actionable one keeps its own notice.
            let baseline = config.updated_at.max(lead.created_at);
            for kind in ["intent", "work", "request", "coordinator_error"] {
                for record in self.manager_v2_notice_record_page(config, epic, kind)? {
                    if stamp_predates(&record.updated_at, baseline) {
                        if inherited_record_needs_action(&record) {
                            let entry = replay.epic(epic, &lead, baseline);
                            entry.actionable_count += 1;
                            if entry.actionable.len() < REPLAY_DIGEST_MAX_NAMED {
                                entry
                                    .actionable
                                    .push(format!("{}:{}", record.kind, record.key));
                            }
                        } else {
                            replay.epic(epic, &lead, baseline);
                            replay.skipped += 1;
                            continue;
                        }
                    }
                    self.record_manager_ledger_notice(config, &lead, &record)?;
                }
            }
            let pending_answer = self.manager_v2_unread_operator_answer(config, epic, lead.id)?;
            if pending_answer {
                for decision in self.manager_v2_notice_record_page(config, epic, "decision")? {
                    if decision.payload["delivery"]["state"] != "available_in_scoped_inbox" {
                        continue;
                    }
                    let Some(target_digest) = decision.payload["target_digest"].as_str() else {
                        continue;
                    };
                    self.record_manager_operator_answer_notice(
                        config,
                        &lead,
                        &decision.key,
                        decision.row_version,
                        target_digest,
                    )?;
                }
            }
        }
        self.record_seat_replay_digest(config, &replay)?;
        self.reconcile_manager_action_notices(config)?;
        tx.commit()?;
        Ok(())
    }

    /// #3780: one routine notice for everything a seat or lead inherited and
    /// this pass kept out of the inbox as separate notices. Counts come from
    /// the ledger itself, not from the paged records, so the digest is the
    /// same whichever page saw a record first. It is recorded once per seat
    /// and Epic page (the first Epic names it); it is routine, so it never
    /// wakes the seat on its own.
    fn record_seat_replay_digest(
        &self,
        config: &HarnessManagerConfigV1,
        replay: &ReplayDigest,
    ) -> Result<()> {
        let Some(anchor) = replay
            .epics
            .keys()
            .copied()
            .chain(replay.named_decisions.iter().filter_map(|d| d.epic_id))
            .min()
        else {
            return Ok(());
        };
        if replay.skipped == 0 && replay.pending_decision_count == 0 {
            return Ok(());
        }
        let seat = config
            .current_session_id
            .unwrap_or(config.manager_session_id);
        let version = format!("{}:{seat}:{anchor}", config.row_version);
        let (job_id, _, _) = self.manager_action_watch_identity(config);
        let recorded: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), SEAT_REPLAY_DIGEST_SUBJECT, version],
            |row| row.get(0),
        )?;
        if recorded {
            return Ok(());
        }
        let mut epics = Vec::new();
        let mut lines = Vec::new();
        let mut total = 0_i64;
        let mut actionable_total = replay.pending_decision_count;
        for (epic, entry) in &replay.epics {
            let before = entry.baseline.to_rfc3339_opts(SecondsFormat::Nanos, true);
            let work: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM harness_manager_v2_work_facts
                 WHERE project_id=?1 AND epic_id=?2 AND kind='work' AND archived=0
                   AND updated_at<?3 AND json_type(payload_json,'$.integration') IS NOT 'object'
                   AND json_extract(payload_json,'$.pending_acceptance') IS NULL",
                params![config.project_id.to_string(), epic.to_string(), before],
                |row| row.get(0),
            )?;
            let mut intents = serde_json::Map::new();
            let mut statement = self.conn.prepare(
                "SELECT COALESCE(json_extract(payload_json,'$.state'),'unknown'),COUNT(*)
                 FROM harness_manager_v2_records
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND kind='intent' AND epic_id=?4 AND archived=0 AND updated_at<?5
                 GROUP BY 1 ORDER BY 1",
            )?;
            let rows = statement
                .query_map(
                    params![
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        epic.to_string(),
                        before
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let mut state_counts = Vec::new();
            for (state, count) in rows {
                if REPLAY_ROUTINE_INTENT_STATES.contains(&state.as_str()) {
                    total += count;
                    state_counts.push(format!("{state}={count}"));
                    intents.insert(state, json!(count));
                }
            }
            total += work;
            actionable_total += entry.actionable_count;
            lines.push(format!(
                "lead {} ({:?}): work={work}{}{}",
                &entry.lead_session_id.to_string()[..8],
                entry.lead_status,
                if state_counts.is_empty() {
                    String::new()
                } else {
                    format!(" intent {}", state_counts.join(","))
                },
                if entry.actionable.is_empty() {
                    String::new()
                } else {
                    format!(" actionable kept: {}", entry.actionable.join(","))
                }
            ));
            epics.push(json!({
                "epic_id":epic,"lead_session_id":entry.lead_session_id,
                "lead_status":entry.lead_status,"work":work,"intents":intents,
                "actionable_kept":entry.actionable,
            }));
        }
        let mut decisions = Vec::new();
        for decision in &replay.named_decisions {
            let execution = decision
                .execution_id
                .map_or_else(|| "-".into(), |id| id.to_string());
            lines.push(format!(
                "{} (execution={execution}, answerable_by={})",
                decision.key, decision.answerable_by
            ));
            decisions.push(
                json!({"key":decision.key,"execution_id":decision.execution_id,
                "epic_id":decision.epic_id,"answerable_by":decision.answerable_by}),
            );
        }
        if replay.pending_decision_count > decisions.len() {
            lines.push(format!(
                "{} more pending decisions in AgentManagerInspect {{\"section\":\"rulings\"}}",
                replay.pending_decision_count - decisions.len()
            ));
        }
        let summary = format!(
            "{total} routine inherited records, {actionable_total} actionable items including {} pending manager decisions. {}",
            replay.pending_decision_count,
            lines.join("; ")
        );
        self.insert_manager_notice(
            config,
            anchor,
            true,
            "ledger_change",
            SEAT_REPLAY_DIGEST_SUBJECT,
            &version,
            None,
            &json!({"record_kind":SEAT_REPLAY_DIGEST_SUBJECT,"summary":summary,
                "inherited_records":total,"epics":epics,"coalesced":true,
                "actionable_total":actionable_total,"pending_decision_count":replay.pending_decision_count,
                "pending_decisions":decisions}),
            true,
        )?;
        Ok(())
    }

    pub fn manager_v2_coordinator_error(&self, project: Uuid, error: Option<&str>) -> Result<bool> {
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(false);
        };
        let old = self.manager_v2_record(&config, "coordinator_error", "current")?;
        if old.is_none() && error.is_none() {
            return Ok(false);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let changed = self.manager_v2_record_changed(&config,"coordinator_error","current",None,
            &json!({"state":if error.is_some(){"blocked"}else{"resolved"},"reason":error,"next_action":if error.is_some(){Some("Repair or subdivide the scoped cohort; durable intent remains in force.")}else{None}}))?;
        tx.commit()?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::manager_coordinator::tests::{fixture, raise_question};
    use crate::store::manager_ledger::LedgerObservation;
    use rsi_common::types::{PendingQuestion, QuestionItem};

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_stranded_notice_naming_the_deleted_launch_reads_as_its_replacement_8525() {
        let store = Store::open_in_memory().unwrap();
        let head = "[rsi daemon, #6973 issue_worker_stranded] Issue #7 has no live worker. \
                    Nothing runs for the Issue until you continue it: ";
        let old = json!({
            "record_kind": "issue_worker_stranded",
            "issue": 7,
            "continue_with": {"verb": "AgentManagerLaunchIssueWorker", "request": {"issue": 7}},
            "detail": format!("{head}AgentManagerLaunchIssueWorker {{\"issue\":7}}"),
        });
        let notice = store
            .conn
            .query_row(
                "SELECT ?1,1,NULL,'to_manager','ledger_change','issue_worker_stranded:w','v',
                        NULL,?1,?2,'2026-12-05T00:00:00.000000000Z','2026-12-05T00:00:00.000000000Z',
                        NULL,NULL,NULL,?1",
                params![Uuid::new_v4().to_string(), old.to_string()],
                read_notice,
            )
            .unwrap();
        let call = &notice.public.state["continue_with"];
        assert_eq!(call["verb"], Value::Null, "{call}");
        assert!(
            call["action"]
                .as_str()
                .is_some_and(|action| action.contains("AgentTopologyExecute")),
            "{call}"
        );
        assert_eq!(notice.public.state["issue"], 7);
        assert_eq!(
            notice.public.state["detail"],
            format!(
                "{head}{}",
                crate::store::stranded_issue_worker::STRANDED_RETIRED_ACTION
            )
        );
    }

    fn update(
        store: &Store,
        actor: Uuid,
        key: &str,
        change: ManagerUpdateV2,
    ) -> Result<ManagerMutationReceiptV2> {
        store.manager_v2_commit_update(
            actor,
            &AgentManagerUpdateRequestV2 {
                project_id: None,
                fence: ManagerFenceV2 {
                    scope_version: 1,
                    policy_version: 1,
                },
                idempotency_key: key.into(),
                change,
            },
            &LedgerObservation::default(),
        )
    }
    fn decision(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        key: &str,
        work: Option<String>,
    ) {
        update(
            store,
            config.manager_session_id,
            &format!("declare-{key}"),
            ManagerUpdateV2::Decision {
                key: key.into(),
                expected_row_version: 0,
                epic_id: lead.parent_id.unwrap(),
                question: format!("Choose {key}"),
                request_id: None,
                work_key: work,
                gate: None,
                options: vec![],
            },
        )
        .unwrap();
    }
    fn answer(
        store: &Store,
        config: &HarnessManagerConfigV1,
        key: &str,
    ) -> Result<ManagerMutationReceiptV2> {
        let d = store.manager_v2_record(config, "decision", key)?.unwrap();
        store.manager_v2_prepare_decision_answer(
            &AnswerHarnessManagerDecisionRequestV2 {
                project_id: config.project_id,
                fence: ManagerFenceV2 {
                    scope_version: 1,
                    policy_version: 1,
                },
                decision_key: key.into(),
                expected_row_version: d.row_version,
                target_digest: d.payload["target_digest"].as_str().unwrap().into(),
                answer: "Use the shared implementation".into(),
                idempotency_key: format!("answer-{key}"),
            },
            |_, _, _, _| unreachable!(),
        )
    }
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn epic_lead_loss_notifies_once_after_pointer_clear_or_failure() {
        for status in [
            SessionStatus::Archived,
            SessionStatus::Deleted,
            SessionStatus::Failed,
        ] {
            let store = Store::open_in_memory().unwrap();
            let (config, lead) = fixture(&store, policy());
            let epic = lead.parent_id.unwrap();
            store.manager_v2_reconcile_notices(&config).unwrap();
            store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap();
            store.update_session_status(lead.id, status).unwrap();
            if status != SessionStatus::Failed {
                store.clear_lead_session_if_matches(lead.id).unwrap();
            }
            for _ in 0..3 {
                store.manager_v2_reconcile_notices(&config).unwrap();
            }
            let subject = if status == SessionStatus::Failed {
                lead.id.to_string()
            } else {
                format!("lead-loss:{epic}")
            };
            let (count, job, payload): (i64, String, String) = store.conn.query_row(
                "SELECT COUNT(*),job_id,state_json FROM harness_manager_notices WHERE subject_id=?1 AND json_extract(state_json,'$.lead_lost')=1",
                [&subject], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            ).unwrap();
            assert_eq!(count, 1);
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["epic_id"], json!(epic));
            assert_eq!(payload["lead_session_id"], json!(lead.id));
            assert_eq!(payload["cause"], format!("{status:?}").to_lowercase());
            let job = Uuid::parse_str(&job).unwrap();
            assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));
            store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap();
            store.manager_v2_reconcile_notices(&config).unwrap();
            assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
            // Failure then archival is still the same loss, even after retrieval.
            store
                .update_session_status(lead.id, SessionStatus::Archived)
                .unwrap();
            store.clear_lead_session_if_matches(lead.id).unwrap();
            store.manager_v2_reconcile_notices(&config).unwrap();
            let count: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM harness_manager_notices WHERE subject_id=?1
                       AND json_extract(state_json,'$.lead_lost')=1",
                    [&subject],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    fn policy() -> ManagerPolicyV2 {
        ManagerPolicyV2 {
            capabilities: vec![ManagerCapabilityV2::WorkPlan],
            ..Default::default()
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn drain_queues_one_durable_manager_notice_with_session_state() {
        let store = Store::open_in_memory().expect("store");
        let (config, lead) = fixture(&store, policy());
        let boot_id = Uuid::new_v4();
        let snapshot = json!({"draining":true,"active_sessions":[{
            "session_id":lead.id,"state":"finishing_current_turn"
        }]});
        assert_eq!(
            store
                .record_daemon_drain_notices(boot_id, &snapshot)
                .expect("notice"),
            1
        );
        assert_eq!(
            store
                .record_daemon_drain_notices(boot_id, &snapshot)
                .expect("retry"),
            0
        );
        let (project, subject, state): (String, String, String) = store.conn.query_row(
            "SELECT project_id,subject_id,json_extract(state_json,'$.daemon_drain.active_sessions[0].state')
             FROM harness_manager_notices WHERE subject_version=?1",
            [format!("drain:{boot_id}")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).expect("retained notice");
        assert_eq!(project, config.project_id.to_string());
        assert_eq!(subject, lead.id.to_string());
        assert_eq!(state, "finishing_current_turn");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn lead_integration_advance_uses_one_manager_idle_transport() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let (event_job, _, _) = store.manager_action_watch_identity(&config);
        let epic = lead.parent_id.unwrap();
        let first = json!({"integration":{"target_commit":"a"}});
        let mut record = store
            .manager_v2_put_record(&config, "work", "integrated", Some(epic), 0, &first)
            .unwrap();
        store
            .manager_v2_event(
                &config,
                Some(config.manager_session_id),
                "work",
                &record.key,
                1,
                &record.payload,
            )
            .unwrap();
        let manager_authored = store
            .record_manager_ledger_notice(&config, &lead, &record)
            .unwrap();
        assert!(
            manager_authored.is_none(),
            "manager's own ledger write has no self-wake"
        );

        let second = json!({"integration":{"target_commit":"b"}});
        record = store
            .manager_v2_put_record(&config, "work", "integrated", Some(epic), 1, &second)
            .unwrap();
        store
            .manager_v2_event(
                &config,
                Some(lead.id),
                "work",
                &record.key,
                2,
                &record.payload,
            )
            .unwrap();
        let lead_authored = store
            .manager_integration_notice_for_committed_update(config.project_id, &record.key, 2)
            .unwrap()
            .unwrap();
        assert_eq!(lead_authored, event_job);
        let job = store.get_scheduled_job(&event_job).unwrap().unwrap();
        assert_eq!(
            job.wake_mode,
            rsi_common::types::WakeMode::OnTerminal(config.manager_session_id)
        );
        assert_eq!(job.wake_session_id, Some(config.manager_session_id));
        assert!(
            job.message
                .contains("ledger_change subject=work:integrated version=2")
        );

        record = store
            .manager_v2_put_record(&config, "work", "integrated", Some(epic), 2, &second)
            .unwrap();
        store
            .manager_v2_event(
                &config,
                Some(lead.id),
                "work",
                &record.key,
                3,
                &record.payload,
            )
            .unwrap();
        let unchanged = store
            .record_manager_ledger_notice(&config, &lead, &record)
            .unwrap()
            .unwrap();
        assert_ne!(
            unchanged, event_job,
            "a later work edit retaining integration must not re-wake"
        );
        assert_eq!(
            store.manager_notice_undelivered_count(event_job).unwrap(),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn routine_intent_bumps_never_wake_but_blocked_intent_wakes_once() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id;
        // Settle the fixture's own notices so only this test's subjects count.
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let mut job = None;
        // #2322: N routine intent bumps are retained, not waking.
        for (index, state) in [
            "worker",
            "recovery_action",
            "dependency_wait",
            "monitoring",
            "status_only",
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("routine-{index}");
            store
                .manager_v2_record_changed(&config, "intent", &key, epic, &json!({"state":state}))
                .unwrap();
            let record = store
                .manager_v2_record(&config, "intent", &key)
                .unwrap()
                .unwrap();
            let recorded = store
                .record_manager_ledger_notice(&config, &lead, &record)
                .unwrap()
                .unwrap();
            assert_eq!(*job.get_or_insert(recorded), recorded);
        }
        let job = job.unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 5);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );

        // A blocked intent (and any state not classified routine) wakes once.
        store
            .manager_v2_record_changed(
                &config,
                "intent",
                "blocked-one",
                epic,
                &json!({"state":"blocked","reason":"work_plan_required"}),
            )
            .unwrap();
        let record = store
            .manager_v2_record(&config, "intent", "blocked-one")
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .record_manager_ledger_notice(&config, &lead, &record)
                .unwrap(),
            Some(job)
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));
        // The one wake names every retained routine subject too.
        assert_eq!(
            store.manager_notice_first_wake_pending(job).unwrap(),
            Some(6)
        );
    }

    const LONG_AGO: &str = "2000-01-01T00:00:00.000000000Z";

    fn notices_of(store: &Store, record_kind: &str) -> Vec<(String, Value)> {
        let mut statement = store
            .conn
            .prepare(
                "SELECT subject_id,state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND json_extract(state_json,'$.record_kind')=?1
                 ORDER BY sequence",
            )
            .unwrap();
        statement
            .query_map([record_kind], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .map(|row| {
                let (subject, state) = row.unwrap();
                (subject, serde_json::from_str(&state).unwrap())
            })
            .collect()
    }

    /// #3780: a seat or lead that inherits live ledger records is told once,
    /// in a routine digest. Only an inherited record that needs action keeps
    /// its own (waking) notice, and a record changed after the seat began
    /// still notifies as before.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn inherited_ledger_records_replay_as_one_routine_digest() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        for index in 0..5 {
            store
                .manager_v2_put_record(
                    &config,
                    "work",
                    &format!("inherited-{index}"),
                    Some(epic),
                    0,
                    &json!({"title":"w","state":format!("s{index}")}),
                )
                .unwrap();
        }
        store
            .manager_v2_put_record(
                &config,
                "work",
                "needs-acceptance",
                Some(epic),
                0,
                &json!({"title":"w","pending_acceptance":"decision-1"}),
            )
            .unwrap();
        for (key, payload) in [
            ("paused-intent", json!({"state":"paused"})),
            ("worker-intent", json!({"state":"worker"})),
            (
                "blocked-intent",
                json!({"state":"blocked","reason":"pending_manager_decision"}),
            ),
        ] {
            store
                .manager_v2_record_changed(&config, "intent", key, Some(epic), &payload)
                .unwrap();
        }
        // Everything above was last written before this seat's scope began.
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_work_facts SET updated_at=?1",
                [LONG_AGO],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_records SET updated_at=?1 WHERE kind='intent'",
                [LONG_AGO],
            )
            .unwrap();
        // A record written after the seat began is news, not inheritance.
        store
            .manager_v2_put_record(
                &config,
                "work",
                "fresh",
                Some(epic),
                0,
                &json!({"title":"w","state":"new"}),
            )
            .unwrap();

        for _ in 0..3 {
            store.manager_v2_reconcile_notices(&config).unwrap();
        }

        let work: Vec<String> = notices_of(&store, "work")
            .into_iter()
            .map(|(subject, _)| subject)
            .collect();
        assert_eq!(
            work,
            vec![
                "work:fresh".to_string(),
                "work:needs-acceptance".to_string()
            ]
        );
        let intents: Vec<String> = notices_of(&store, "intent")
            .into_iter()
            .map(|(subject, _)| subject)
            .collect();
        assert_eq!(intents, vec!["intent:blocked-intent".to_string()]);

        let digests = notices_of(&store, SEAT_REPLAY_DIGEST_SUBJECT);
        assert_eq!(digests.len(), 1, "one digest however many passes ran");
        let digest = &digests[0].1;
        assert_eq!(digest["coalesced"], true);
        assert_eq!(digest["inherited_records"], 7);
        assert_eq!(digest["epics"][0]["epic_id"], json!(epic));
        assert_eq!(digest["epics"][0]["work"], 5);
        assert_eq!(
            digest["epics"][0]["intents"],
            json!({"paused":1,"worker":1})
        );
        let mut kept: Vec<String> = digest["epics"][0]["actionable_kept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap().to_string())
            .collect();
        kept.sort();
        assert_eq!(kept, ["intent:blocked-intent", "work:needs-acceptance"]);

        // The digest rides the seat transport and never wakes it alone; the
        // actionable inherited records and the fresh one still do.
        let (event_job, _, _) = store.manager_action_watch_identity(&config);
        assert_eq!(
            store.manager_notice_undelivered_count(event_job).unwrap(),
            1
        );
        assert_eq!(
            store
                .manager_notice_undelivered_wake_count(event_job)
                .unwrap(),
            0
        );
        let (lead_job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        assert_eq!(
            store
                .manager_notice_undelivered_wake_count(lead_job)
                .unwrap(),
            3
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn successor_replays_a_pending_question_after_the_notice_was_settled_8945() {
        for routine_work in [false, true] {
            let store = Store::open_in_memory().unwrap();
            let (config, lead) = fixture(&store, policy());
            let epic = lead.parent_id.unwrap();
            let execution = Uuid::new_v4();
            let key = format!("topology:{execution}:research:0:1");
            store
                .manager_v2_put_topology_decision(
                    &config,
                    &super::super::manager_decisions::TopologyDecisionRequest {
                        key: key.clone(),
                        epic,
                        question: "Which test should run?".into(),
                        context: None,
                        gate: None,
                        source_digest: "d1".into(),
                        actor: json!({"kind":"topology_executor","execution_id":execution}),
                    },
                )
                .unwrap();
            let inbox = store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap();
            let direct = inbox
                .notices
                .iter()
                .find(|notice| notice.subject_id == format!("decision:{key}"))
                .unwrap();
            assert_eq!(direct.settled_at, direct.retrieved_at);
            if routine_work {
                store
                    .manager_v2_put_record(
                        &config,
                        "work",
                        "inherited",
                        Some(epic),
                        0,
                        &json!({"title":"w"}),
                    )
                    .unwrap();
                store
                    .conn
                    .execute(
                        "UPDATE harness_manager_v2_work_facts SET updated_at=?1",
                        [LONG_AGO],
                    )
                    .unwrap();
            } else {
                store.clear_lead_session_if_matches(lead.id).unwrap();
            }
            let mut successor = store
                .get_session(config.manager_session_id)
                .unwrap()
                .unwrap();
            successor.id = Uuid::new_v4();
            successor.continued_from = Some(config.manager_session_id);
            successor.rotation_depth += 1;
            store.insert_session(&successor).unwrap();
            store
                .update_session_status(config.manager_session_id, SessionStatus::Archived)
                .unwrap();
            assert!(
                store
                    .record_harness_manager_rotation(config.manager_session_id, successor.id)
                    .unwrap()
            );
            let live = store
                .get_harness_manager_notice_config(config.project_id)
                .unwrap()
                .unwrap();
            store.manager_v2_reconcile_notices(&live).unwrap();
            store.manager_v2_reconcile_notices(&live).unwrap();
            let inbox = store
                .manager_inbox(
                    successor.id,
                    &AgentManagerInboxRequestV1 {
                        fields: rsi_common::harness_manager::AgentManagerInboxFieldsV1::Full,
                        ..Default::default()
                    },
                )
                .unwrap();
            let digest = &inbox
                .notices
                .iter()
                .find(|n| n.subject_id == SEAT_REPLAY_DIGEST_SUBJECT)
                .unwrap()
                .state;
            assert_eq!(digest["inherited_records"], i64::from(routine_work));
            assert_eq!(digest["actionable_total"], 1);
            assert_eq!(
                digest["pending_decisions"],
                json!([{"key":key,"execution_id":execution,
                "epic_id":epic,"answerable_by":"manager"}])
            );
            assert_eq!(notices_of(&store, SEAT_REPLAY_DIGEST_SUBJECT).len(), 1);
            assert_eq!(notices_of(&store, "decision").len(), 1);
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn decision_replay_counts_beyond_the_name_limit_and_only_within_scope_8945() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let (_, other_lead) = fixture(&store, policy());
        let pending = json!({"status":"pending","question":"Which test should run?"});
        store
            .manager_v2_put_record(
                &config,
                "decision",
                "operator-wait",
                lead.parent_id,
                0,
                &json!({"status":"pending","gate":"credentials","question":"Which account?"}),
            )
            .unwrap();
        for i in 0..REPLAY_DIGEST_MAX_NAMED + 2 {
            store
                .manager_v2_put_record(
                    &config,
                    "decision",
                    &format!("choice-{i:02}"),
                    lead.parent_id,
                    0,
                    &pending,
                )
                .unwrap();
        }
        store
            .manager_v2_put_record(
                &config,
                "decision",
                "other",
                other_lead.parent_id,
                0,
                &pending,
            )
            .unwrap();
        let health = store
            .manager_v2_pending_rulable_decisions(&config, 50)
            .unwrap();
        assert_eq!(health.len(), REPLAY_DIGEST_MAX_NAMED + 2);
        assert!(
            health
                .iter()
                .all(|decision| decision.epic_id == lead.parent_id)
        );
        store.manager_v2_reconcile_notices(&config).unwrap();
        let digests = notices_of(&store, SEAT_REPLAY_DIGEST_SUBJECT);
        let digest = &digests[0].1;
        assert_eq!(digest["actionable_total"], REPLAY_DIGEST_MAX_NAMED + 2);
        let names = digest["pending_decisions"].as_array().unwrap();
        assert_eq!(names.len(), REPLAY_DIGEST_MAX_NAMED);
        assert!(
            names
                .iter()
                .all(|row| row["epic_id"] == json!(lead.parent_id))
        );
        assert!(
            digest["summary"]
                .as_str()
                .unwrap()
                .contains("2 more pending decisions in AgentManagerInspect")
        );
    }

    /// #3780: an inherited Epic with nothing actionable adds no wake at all.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_of_only_routine_inherited_records_wakes_nobody() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        for index in 0..30 {
            store
                .manager_v2_put_record(
                    &config,
                    "work",
                    &format!("h-{index}"),
                    Some(epic),
                    0,
                    &json!({"title":"w"}),
                )
                .unwrap();
        }
        store
            .manager_v2_record_changed(
                &config,
                "intent",
                "paused",
                Some(epic),
                &json!({"state":"paused"}),
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_work_facts SET updated_at=?1",
                [LONG_AGO],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_records SET updated_at=?1 WHERE kind='intent'",
                [LONG_AGO],
            )
            .unwrap();
        for _ in 0..4 {
            store.manager_v2_reconcile_notices(&config).unwrap();
        }
        assert!(notices_of(&store, "work").is_empty());
        assert!(notices_of(&store, "intent").is_empty());
        let (event_job, _, _) = store.manager_action_watch_identity(&config);
        let (lead_job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        for job in [event_job, lead_job] {
            assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        }
        assert_eq!(notices_of(&store, SEAT_REPLAY_DIGEST_SUBJECT).len(), 1);
    }

    /// #3780/#4010: a Completed lead the seat inherits, and a Completed lead
    /// whose notice only changed its semantic hash, stay readable but never
    /// wake the seat; a first completion and any failure still do.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn completed_lead_replays_and_hash_only_changes_do_not_wake() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        // The fixture lead had already completed when the seat was
        // configured: it is inherited, so its notice is readable, not waking.
        let (first, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        store
            .record_manager_session_notice(&config, &store.get_session(lead.id).unwrap().unwrap())
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(first).unwrap(), 1);
        assert_eq!(
            store.manager_notice_undelivered_wake_count(first).unwrap(),
            0
        );
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(first).unwrap(), 0);

        // Only the failure-class hash moves (A -> B -> A), status stays Completed.
        for reason in ["paused:one", "paused:two", "paused:one"] {
            store
                .conn
                .execute(
                    "UPDATE sessions SET stop_reason=?2 WHERE id=?1",
                    params![lead.id.to_string(), reason],
                )
                .unwrap();
            let current = store.get_session(lead.id).unwrap().unwrap();
            store
                .record_manager_session_notice(&config, &current)
                .unwrap();
        }
        // Each new hash retires the obsolete pending one, so one stays pending.
        assert_eq!(store.manager_notice_undelivered_count(first).unwrap(), 1);
        assert_eq!(
            store.manager_notice_undelivered_wake_count(first).unwrap(),
            0
        );

        // A real change of state wakes again.
        store
            .update_session_status(lead.id, SessionStatus::Interrupted)
            .unwrap();
        let current = store.get_session(lead.id).unwrap().unwrap();
        store
            .record_manager_session_notice(&config, &current)
            .unwrap();
        assert_eq!(
            store.manager_notice_undelivered_wake_count(first).unwrap(),
            1
        );

        // A lead that completes under the seat, with no earlier notice, is
        // news and wakes it once.
        // The retention trigger forbids rewriting notice rows, so the fresh
        // lead is a new Session under the same Epic, finished after the seat's
        // scope began, with no earlier notice.
        let mut fresh = store.get_session(lead.id).unwrap().unwrap();
        fresh.id = Uuid::new_v4();
        fresh.status = SessionStatus::Completed;
        fresh.stop_reason = None;
        fresh.pending_question = None;
        fresh.updated_at = Utc::now();
        store.insert_session(&fresh).unwrap();
        let fresh = store.get_session(fresh.id).unwrap().unwrap();
        assert!(fresh.updated_at >= config.updated_at);
        // A session-state notice routes through the Epic's lead, so it lands
        // on the same transport as the lead's own.
        let job = first;
        let before = store.manager_notice_undelivered_wake_count(job).unwrap();
        store
            .record_manager_session_notice(&config, &fresh)
            .unwrap();
        assert_eq!(
            store.manager_notice_undelivered_wake_count(job).unwrap(),
            before + 1
        );
    }

    /// #4178: a seat that continues an inherited Completed lead it already
    /// read is woken when the continued run stops again in the same state.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn continued_inherited_lead_rearms_the_seat_watch_for_its_next_completion() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let seat = config.current_session_id.expect("live seat");
        let (job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        store
            .record_manager_session_notice(&config, &store.get_session(lead.id).unwrap().unwrap())
            .unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 0);

        // The seat continues the lead: its dedicated watch is armed for the
        // continued run's next terminal state.
        store
            .update_session_status(lead.id, SessionStatus::Running)
            .unwrap();
        assert!(
            store
                .record_manager_lead_continued_notice(seat, lead.id)
                .unwrap()
        );
        assert!(store.get_scheduled_job(&job).unwrap().unwrap().enabled);

        // The continued run completes in the very state the seat already read.
        store
            .update_session_status(lead.id, SessionStatus::Completed)
            .unwrap();
        store
            .record_manager_session_notice(&config, &store.get_session(lead.id).unwrap().unwrap())
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert!(store.get_scheduled_job(&job).unwrap().unwrap().enabled);

        // Only the current seat re-arms it.
        assert!(
            !store
                .record_manager_lead_continued_notice(Uuid::new_v4(), lead.id)
                .unwrap()
        );
    }

    /// #2506: settling one of N topology executions on an Epic re-versions the
    /// Epic's topology review Work rows; only a real transition may wake.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn topology_settle_version_bumps_wake_the_manager_at_most_once() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let write = |key: &str, expected: i64, payload: Value| {
            let record = store
                .manager_v2_put_record(&config, "work", key, Some(epic), expected, &payload)
                .unwrap();
            store
                .manager_v2_event(
                    &config,
                    Some(lead.id),
                    "work",
                    key,
                    record.row_version,
                    &payload,
                )
                .unwrap();
            record
        };
        let job = std::cell::Cell::new(None);
        let record_all = |records: &[crate::store::harness_manager_v2::ManagerRecordV2]| {
            for record in records {
                let recorded = store
                    .record_manager_ledger_notice(&config, &lead, record)
                    .unwrap()
                    .unwrap();
                assert_eq!(job.get().unwrap_or(recorded), recorded);
                job.set(Some(recorded));
            }
        };
        let open = json!({"title":"review","stages":[{"stage":"review","state":"unknown"}]});
        let keys: Vec<String> = (0..6)
            .map(|n| format!("topology:{}:post_review", Uuid::new_v4()) + &n.to_string())
            .collect();
        let created: Vec<_> = keys.iter().map(|key| write(key, 0, open.clone())).collect();
        record_all(&created);
        // One execution settles: every topology row is re-versioned with the
        // state unchanged.
        let bumped: Vec<_> = keys.iter().map(|key| write(key, 1, open.clone())).collect();
        record_all(&bumped);
        let job = job.get().unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 12);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );

        // The settling execution's own row reaches a real transition: it
        // carries an acceptance, so it is the one wake-eligible notice.
        let mut accepted = open.clone();
        accepted["acceptance"] = json!({"commit":"a"});
        record_all(&[write(&keys[0], 2, accepted)]);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);

        // An ordinary (non-topology) work row only wakes on a state change.
        let plain = write("plain", 0, json!({"title":"w","state":"a"}));
        record_all(&[plain]);
        let same = write("plain", 1, json!({"title":"w","state":"a"}));
        record_all(&[same]);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 2);
        let changed = write("plain", 2, json!({"title":"w","state":"b"}));
        record_all(&[changed]);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 3);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn integrated_work_notice_survives_lost_post_commit_hint() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let record = store
            .manager_v2_put_record(
                &config,
                "work",
                "finished",
                lead.parent_id,
                0,
                &json!({"integration":{"target_commit":"a"}}),
            )
            .unwrap();
        store
            .manager_v2_event(
                &config,
                Some(lead.id),
                "work",
                &record.key,
                1,
                &record.payload,
            )
            .unwrap();
        store.manager_v2_reconcile_notices(&config).unwrap();
        let (event_job, _, _) = store.manager_action_watch_identity(&config);
        let recorded: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices WHERE job_id=?1
             AND kind='ledger_change' AND subject_id='work:finished' AND subject_version='1'",
                [event_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recorded, 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn provider_auth_invalid_notice_is_one_per_episode_and_names_the_credentials_gate() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let started = Utc::now() - chrono::Duration::minutes(10);
        let job = store
            .record_provider_auth_invalid_notice(
                config.project_id,
                "Codex",
                started,
                started + chrono::Duration::minutes(1),
            )
            .unwrap()
            .expect("the first auth failure of an episode notifies the manager");
        // Later failures of the same episode never notify again.
        assert_eq!(
            store
                .record_provider_auth_invalid_notice(
                    config.project_id,
                    "Codex",
                    started,
                    started + chrono::Duration::minutes(5),
                )
                .unwrap(),
            None
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let auth: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == "provider_auth_invalid:Codex")
            .collect();
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0].state["record_kind"], "provider_auth_invalid");
        assert_eq!(auth[0].state["gate"], "credentials");
        // A new episode (a success intervened) notifies once more.
        assert_eq!(
            store
                .record_provider_auth_invalid_notice(
                    config.project_id,
                    "Codex",
                    started + chrono::Duration::hours(1),
                    started + chrono::Duration::hours(1),
                )
                .unwrap(),
            Some(job)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn provider_login_required_notice_is_one_per_login_loss_and_names_the_fix() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let lost = Utc::now() - chrono::Duration::minutes(10);
        let job = store
            .record_provider_login_required_notice(config.project_id, "codex", lost)
            .unwrap()
            .expect("the transition from logged in to logged out notifies the manager");
        // Re-running the pass for the same transition never notifies again.
        assert_eq!(
            store
                .record_provider_login_required_notice(config.project_id, "codex", lost)
                .unwrap(),
            None
        );
        // Another provider is its own notice.
        assert!(
            store
                .record_provider_login_required_notice(config.project_id, "claude", lost)
                .unwrap()
                .is_some()
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let codex: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == "provider_login_required:codex")
            .collect();
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].state["record_kind"], "provider_login_required");
        assert_eq!(codex[0].state["code"], "provider_login_required");
        assert_eq!(codex[0].state["gate"], "credentials");
        assert!(
            codex[0].state["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("`codex login`")),
            "{}",
            codex[0].state
        );
        // Logging in and out again is a new transition and a new notice.
        assert_eq!(
            store
                .record_provider_login_required_notice(
                    config.project_id,
                    "codex",
                    lost + chrono::Duration::hours(1)
                )
                .unwrap(),
            Some(job)
        );
    }

    /// #3154: crossing the OpenRouter warn line sends ONE manager notice per
    /// arming, however often the pass runs; the stop line is its own notice;
    /// re-arming the cap is a new announcement.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn openrouter_spend_warn_notice_is_sent_once_per_arming() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let armed = Utc::now() - chrono::Duration::hours(2);
        let detail = "warn: spent $82.50 of $100.00 since arming, $17.50 left (warn 80%)";
        assert!(
            store
                .record_openrouter_spend_notice(config.project_id, "warn", armed, detail)
                .unwrap()
                .is_some(),
            "the first crossing notifies the manager"
        );
        for _ in 0..3 {
            assert_eq!(
                store
                    .record_openrouter_spend_notice(config.project_id, "warn", armed, detail)
                    .unwrap(),
                None,
                "the pass runs again: no second notice"
            );
        }
        // The stop line is a separate, stronger notice.
        assert!(
            store
                .record_openrouter_spend_notice(
                    config.project_id,
                    "reached",
                    armed,
                    "reached: spent $100.10 of $100.00 since arming"
                )
                .unwrap()
                .is_some()
        );
        // An unknown line is refused without a notice.
        assert_eq!(
            store
                .record_openrouter_spend_notice(config.project_id, "bogus", armed, detail)
                .unwrap(),
            None
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let warn: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == "openrouter_spend:warn")
            .collect();
        assert_eq!(warn.len(), 1, "{notices:?}");
        assert_eq!(warn[0].state["record_kind"], "openrouter_spend");
        assert!(
            warn[0].state["detail"]
                .as_str()
                .is_some_and(|text| text.contains("$82.50") && text.contains("warn line")),
            "{}",
            warn[0].state
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.subject_id == "openrouter_spend:reached")
        );
        // Re-arming (a new baseline time) is a new announcement.
        assert!(
            store
                .record_openrouter_spend_notice(
                    config.project_id,
                    "warn",
                    armed + chrono::Duration::hours(1),
                    detail
                )
                .unwrap()
                .is_some()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn provider_contract_degraded_notice_is_one_per_episode_and_names_the_reason() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let since = Utc::now() - chrono::Duration::minutes(10);
        let job = store
            .record_provider_contract_degraded_notice(
                config.project_id,
                "codex",
                "codex_hook_untrusted",
                None,
                since,
            )
            .unwrap()
            .expect("a degraded canary notifies the manager");
        // Re-running the pass for the same episode never notifies again.
        assert_eq!(
            store
                .record_provider_contract_degraded_notice(
                    config.project_id,
                    "codex",
                    "codex_hook_untrusted",
                    None,
                    since,
                )
                .unwrap(),
            None
        );
        // Another provider is its own notice.
        assert!(
            store
                .record_provider_contract_degraded_notice(
                    config.project_id,
                    "claude",
                    "claude_flag_unknown:--max-turns",
                    Some(
                        "probe=initialize element=capabilities expected=array observed=object \
                         cli_version=2.1.292",
                    ),
                    since,
                )
                .unwrap()
                .is_some()
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let codex: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == "provider_contract_degraded:codex")
            .collect();
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].state["record_kind"], "provider_contract_degraded");
        assert_eq!(codex[0].state["reason"], "codex_hook_untrusted");
        assert!(
            codex[0].state["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("custody hook")),
            "{}",
            codex[0].state
        );
        let claude = notices
            .iter()
            .find(|notice| notice.subject_id == "provider_contract_degraded:claude")
            .expect("claude notice");
        assert!(
            claude.state["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("claude_flag_unknown:--max-turns")),
            "{}",
            claude.state
        );
        // The canary's one-line detail rides in the state and the text.
        assert_eq!(
            claude.state["contract_detail"],
            "probe=initialize element=capabilities expected=array observed=object cli_version=2.1.292"
        );
        assert!(
            claude.state["detail"]
                .as_str()
                .is_some_and(|detail| detail
                    .contains("Failing element: probe=initialize element=capabilities")),
            "{}",
            claude.state
        );
        assert!(codex[0].state["contract_detail"].is_null());
        // A recovery and a new degradation is a new episode and a new notice.
        assert_eq!(
            store
                .record_provider_contract_degraded_notice(
                    config.project_id,
                    "codex",
                    "codex_hook_hash_mismatch",
                    None,
                    since + chrono::Duration::hours(1),
                )
                .unwrap(),
            Some(job)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn model_unavailable_notice_is_one_per_model_episode() {
        use crate::store::provider_status::ModelUnavailable;
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let first_seen = Utc::now() - chrono::Duration::minutes(10);
        let episode = |model: &str, first_seen, last_seen| ModelUnavailable {
            provider: "Codex".into(),
            model: model.into(),
            first_seen,
            last_seen,
            evidence_session_id: "00000000-0000-4000-8000-000000000001".into(),
            evidence_stop_reason: format!("provider_error:model_unavailable:{model}"),
        };
        let sol = episode("gpt-6.1-sol", first_seen, first_seen);
        let job = store
            .record_model_unavailable_notice(config.project_id, &sol)
            .unwrap()
            .expect("the first refusal of a model notifies the manager");
        // Later refusals of the same episode never notify again.
        let later = episode(
            "gpt-6.1-sol",
            first_seen,
            first_seen + chrono::Duration::minutes(5),
        );
        assert_eq!(
            store
                .record_model_unavailable_notice(config.project_id, &later)
                .unwrap(),
            None
        );
        // Another model is its own episode.
        assert!(
            store
                .record_model_unavailable_notice(
                    config.project_id,
                    &episode("gpt-6-astra", first_seen, first_seen),
                )
                .unwrap()
                .is_some()
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let sol_notices: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == "model_unavailable:Codex:gpt-6.1-sol")
            .collect();
        assert_eq!(sol_notices.len(), 1);
        assert_eq!(sol_notices[0].state["record_kind"], "model_unavailable");
        assert_eq!(sol_notices[0].state["code"], "model_unavailable");
        assert_eq!(sol_notices[0].state["model"], "gpt-6.1-sol");
        // A new episode (the model recovered and was refused again) notifies once more.
        let again = episode(
            "gpt-6.1-sol",
            first_seen + chrono::Duration::hours(7),
            first_seen + chrono::Duration::hours(7),
        );
        assert_eq!(
            store
                .record_model_unavailable_notice(config.project_id, &again)
                .unwrap(),
            Some(job)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn provider_session_health_notice_is_one_per_session_and_kind_and_names_only_servers() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let session = Uuid::new_v4();
        let observed = Utc::now();
        let names = vec!["rsi-agent".to_string()];
        store
            .record_provider_session_health_notice(
                config.project_id,
                session,
                "agent_mcp_unavailable",
                &names,
                "the rsi-agent MCP server did not connect",
                observed,
            )
            .unwrap()
            .expect("an absent rsi-agent server notifies the manager");
        // A re-announced init (a resume) never notifies twice.
        assert_eq!(
            store
                .record_provider_session_health_notice(
                    config.project_id,
                    session,
                    "agent_mcp_unavailable",
                    &names,
                    "again",
                    observed + chrono::Duration::minutes(5),
                )
                .unwrap(),
            None
        );
        // A different kind, and a different session, are their own notices.
        assert!(
            store
                .record_provider_session_health_notice(
                    config.project_id,
                    session,
                    "plugin_load_failed",
                    &["my-plugin".to_string()],
                    "plugin failed",
                    observed,
                )
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .record_provider_session_health_notice(
                    config.project_id,
                    Uuid::new_v4(),
                    "agent_mcp_unavailable",
                    &names,
                    "other session",
                    observed,
                )
                .unwrap()
                .is_some()
        );
        // An unknown kind records nothing.
        assert_eq!(
            store
                .record_provider_session_health_notice(
                    config.project_id,
                    session,
                    "something_else",
                    &names,
                    "x",
                    observed,
                )
                .unwrap(),
            None
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let subject = format!("provider_session_health:agent_mcp_unavailable:{session}");
        let mine: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == subject)
            .collect();
        assert_eq!(mine.len(), 1, "{notices:?}");
        assert_eq!(mine[0].state["record_kind"], "agent_mcp_unavailable");
        assert_eq!(mine[0].state["code"], "agent_mcp_unavailable");
        assert_eq!(mine[0].state["names"], serde_json::json!(["rsi-agent"]));
        assert_eq!(mine[0].state["session_id"], session.to_string());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn provider_model_mismatch_notifies_the_manager_once_per_session_9414() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let session = Uuid::new_v4();
        let names = vec![
            "claude-opus-5-6".to_string(),
            "claude-haiku-5-5".to_string(),
        ];
        let observed = Utc::now();
        store
            .record_provider_session_health_notice(
                config.project_id,
                session,
                "provider_model_mismatch",
                &names,
                "requested claude-opus-5-6 but the provider reported claude-haiku-5-5",
                observed,
            )
            .unwrap()
            .expect("a model mismatch notifies the manager");
        assert_eq!(
            store
                .record_provider_session_health_notice(
                    config.project_id,
                    session,
                    "provider_model_mismatch",
                    &names,
                    "again",
                    observed,
                )
                .unwrap(),
            None
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let subject = format!("provider_session_health:provider_model_mismatch:{session}");
        let mine: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == subject)
            .collect();
        assert_eq!(mine.len(), 1, "{notices:?}");
        assert_eq!(mine[0].state["code"], "provider_model_mismatch");
        assert_eq!(mine[0].state["names"], serde_json::json!(names));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn worker_pressure_notice_is_durable_thresholded_and_rate_limited() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let observed_at = Utc::now();
        let mut pressure = WorkerSliceMemoryPressure {
            high_events: 42,
            high_events_per_minute: Some(6.0),
            full_avg60: 10.0,
        };
        assert_eq!(
            store
                .record_worker_slice_pressure_notice(config.project_id, &pressure, observed_at)
                .unwrap(),
            None
        );

        pressure.full_avg60 = 10.1;
        let job = store
            .record_worker_slice_pressure_notice(config.project_id, &pressure, observed_at)
            .unwrap()
            .expect("pressure above 10% creates a durable notice");
        let manager = config.current_session_id.unwrap();
        let (notices, more) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        assert!(!more);
        let pressure_notices: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == WORKER_PRESSURE_NOTICE_SUBJECT)
            .collect();
        assert_eq!(pressure_notices.len(), 1);
        let notice = pressure_notices[0];
        assert_eq!(notice.kind, "ledger_change");
        assert_eq!(notice.epic_id, None);
        assert_eq!(notice.state["record_kind"], WORKER_PRESSURE_NOTICE_SUBJECT);
        assert_eq!(notice.state["full_avg60"], 10.1);
        assert_eq!(notice.state["high_events"], 42);
        assert_eq!(notice.state["high_events_per_minute"], 6.0);

        // Settling the inbox notice must not clear the retained dedupe fence.
        assert_eq!(
            store
                .record_worker_slice_pressure_notice(
                    config.project_id,
                    &pressure,
                    observed_at + chrono::Duration::minutes(14),
                )
                .unwrap(),
            None
        );
        pressure.high_events = 60;
        assert_eq!(
            store
                .record_worker_slice_pressure_notice(
                    config.project_id,
                    &pressure,
                    observed_at + chrono::Duration::minutes(15),
                )
                .unwrap(),
            Some(job)
        );
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let pressure_notices: Vec<_> = notices
            .iter()
            .filter(|notice| notice.subject_id == WORKER_PRESSURE_NOTICE_SUBJECT)
            .collect();
        assert_eq!(pressure_notices.len(), 1);
        assert_eq!(pressure_notices[0].state["high_events"], 60);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn informational_batch(store: &Store, config: &HarnessManagerConfigV1, lead: &Session) -> Uuid {
        let (job, _, _) = store.manager_action_watch_identity(config);
        for (subject, state) in [
            (
                "satellite_report",
                json!({"record_kind":"satellite_report",
                "report_kind":"ENQUEUE","informational_only":true,
                "digest_until_unix":Utc::now().timestamp() + 1800}),
            ),
            (
                "satellite_report",
                json!({"record_kind":"satellite_report",
                "report_kind":"ENQUEUE","informational_only":true}),
            ),
            (
                "satellite_report",
                json!({"record_kind":"satellite_report",
                "report_kind":"ENQUEUE","informational_only":true,"auto_intake":true}),
            ),
            (
                "satellite_intake:peer:report",
                json!({"record_kind":"satellite_intake",
                "state":"enqueued","informational_only":true,"needs_attention":false}),
            ),
            (
                "issue_result_landed:1",
                json!({"record_kind":"issue_result_landed"}),
            ),
        ] {
            store
                .insert_manager_notice(
                    config,
                    lead.parent_id.unwrap(),
                    true,
                    "ledger_change",
                    subject,
                    &Uuid::new_v4().to_string(),
                    None,
                    &state,
                    true,
                )
                .unwrap();
        }
        job
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn informational_only_batch_arms_no_wake_3973() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let job = informational_batch(&store, &config, &lead);
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 5);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );
        // #7215: nothing arms a timer for informational notices.
        assert!(!store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        store.refresh_manager_notice_job(job).unwrap();
        assert!(!store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        let (notices, _) = store
            .retrieve_manager_notices(&config, config.current_session_id.unwrap(), true, 32, None)
            .unwrap();
        assert_eq!(notices.len(), 5);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn set_notice_clock(store: &Store, at: chrono::DateTime<Utc>) {
        // Override only this test connection's two-argument strftime. Delegate
        // formatting/parsing to real SQLite; immutable notice rows stay intact.
        let sqlite = std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
        let at = at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .create_scalar_function(
                "strftime",
                2,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                move |context| {
                    let format = context.get::<String>(0)?;
                    let value = context.get::<String>(1)?;
                    sqlite.lock().unwrap().query_row(
                        "SELECT strftime(?1,?2)",
                        params![format, if value == "now" { &at } else { &value }],
                        |row| row.get::<_, Option<String>>(0),
                    )
                },
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn informational_notices_never_wake_even_past_the_old_digest_window_7215() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let job = informational_batch(&store, &config, &lead);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        // Past the former 30-minute digest deadline (stamped and legacy rows
        // alike) nothing changes: no wake, no timer, no stalled delivery.
        let after_window = Utc::now() + chrono::Duration::seconds(MANAGER_NOTICE_DIGEST_SECS + 5);
        set_notice_clock(&store, after_window);
        for index in 0..20 {
            store
                .insert_manager_notice(
                    &config,
                    lead.parent_id.unwrap(),
                    true,
                    "ledger_change",
                    "satellite_report",
                    &format!("burst-{index}"),
                    None,
                    &json!({"record_kind":"satellite_report",
                    "report_kind":"ENQUEUE","informational_only":true,
                    "digest_until_unix":after_window.timestamp() - 1}),
                    true,
                )
                .unwrap();
        }
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 25);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );
        store.refresh_manager_notice_job(job).unwrap();
        assert!(!store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        // The digest line names the count per kind.
        let message = store.get_scheduled_job(&job).unwrap().unwrap().message;
        assert!(
            message.contains("- 25 routine notices settled")
                && message.contains("by kind: satellite_report=23")
                && message.contains("issue_result_landed=1")
                && message.contains("satellite_intake=1"),
            "{message}"
        );
        // A notice that needs a ruling still wakes, and the wake carries the
        // accumulated digest in the same turn.
        store
            .insert_manager_notice(
                &config,
                lead.parent_id.unwrap(),
                true,
                "ledger_change",
                "decision:1",
                "1",
                None,
                &json!({"record_kind":"decision","state":"pending"}),
                true,
            )
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert_eq!(
            store.manager_notice_first_wake_pending(job).unwrap(),
            Some(26)
        );
        let (notices, _) = store
            .retrieve_manager_notices(&config, config.current_session_id.unwrap(), true, 64, None)
            .unwrap();
        assert_eq!(notices.len(), 26);
    }

    /// #7215: every notice kind's class in one table. `Wakes` kinds are
    /// pushed; `Digest` kinds never wake the seat on their own (they ride the
    /// next wake or the seat's next read). A kind added to either side must be
    /// classified here.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn notice_kind_classes_are_one_table_7215() {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum Class {
            Wakes,
            Digest,
        }
        use Class::{Digest, Wakes};
        let old = Utc::now().timestamp() - 3 * 24 * 3600;
        let table: Vec<(&str, &str, Value, Class)> = vec![
            // Informational: the digest, never a wake, whatever the age.
            (
                "ledger_change",
                "satellite_report",
                json!({"record_kind":"satellite_report","report_kind":"ENQUEUE",
                    "informational_only":true,"digest_until_unix":old}),
                Digest,
            ),
            (
                "ledger_change",
                "issue_result_landed:1",
                json!({"record_kind":"issue_result_landed","digest_until_unix":old}),
                Digest,
            ),
            (
                "ledger_change",
                "sandbox_target_reclaim:1",
                json!({"record_kind":"sandbox_target_reclaim"}),
                Digest,
            ),
            (
                "ledger_change",
                "seat_replay_digest",
                json!({"record_kind":"seat_replay_digest"}),
                Digest,
            ),
            (
                "ledger_change",
                "satellite_intake:p:r",
                json!({"record_kind":"satellite_intake","state":"enqueued",
                    "informational_only":true,"needs_attention":false}),
                Digest,
            ),
            (
                "action_result",
                "action:1",
                json!({"state":"succeeded"}),
                Digest,
            ),
            // Rulings and risks stay pushed.
            (
                "ledger_change",
                "satellite_report",
                json!({"record_kind":"satellite_report","report_kind":"RESULT"}),
                Wakes,
            ),
            (
                "ledger_change",
                "issue_result_landed:2",
                json!({"record_kind":"issue_result_landed","needs_attention":true}),
                Wakes,
            ),
            (
                "ledger_change",
                "satellite_intake:p:attention",
                json!({"record_kind":"satellite_intake","state":"needs_review",
                    "needs_attention":true}),
                Wakes,
            ),
            (
                "ledger_change",
                "decision:1",
                json!({"record_kind":"decision","state":"pending"}),
                Wakes,
            ),
            (
                "ledger_change",
                "worker_context_cap:1",
                json!({"record_kind":"worker_context_cap"}),
                Wakes,
            ),
            (
                "ledger_change",
                "runaway_process:1",
                json!({"record_kind":"runaway_process"}),
                Wakes,
            ),
            (
                "ledger_change",
                "issue_worker_result_ready:1",
                json!({"record_kind":"issue_worker_result_ready"}),
                Wakes,
            ),
            (
                "action_result",
                "action:2",
                json!({"state":"failed"}),
                Wakes,
            ),
            (
                "action_result",
                "action:3",
                json!({"state":"uncertain"}),
                Wakes,
            ),
            ("message", "mail", json!({"informational_only":true}), Wakes),
            // Classified before #7215 and listed here so the table is complete.
            // A `capacity_override` launch notice (#689) reports a launch that
            // already happened (no ruling to make), so it stays routine.
            (
                "ledger_change",
                "capacity_override:1",
                json!({"record_kind":"capacity_override"}),
                Digest,
            ),
            (
                "ledger_change",
                "intent_resumed:1",
                json!({"record_kind":"intent_resumed"}),
                Digest,
            ),
            (
                "ledger_change",
                "intent:worker",
                json!({"record_kind":"intent","payload":{"state":"worker"}}),
                Digest,
            ),
            (
                "ledger_change",
                "intent:paused",
                json!({"record_kind":"intent","payload":{"state":"manager_paused"}}),
                Wakes,
            ),
            (
                "ledger_change",
                "satellite_report",
                json!({"record_kind":"satellite_report","informational_only":true,
                    "report_kind":"DEPLOY-READY"}),
                Wakes,
            ),
            (
                "session_state",
                "s1",
                json!({"status":"Failed","lead_lost":true}),
                Wakes,
            ),
        ];
        for (kind, subject, state, class) in table {
            let store = Store::open_in_memory().unwrap();
            let (config, lead) = fixture(&store, policy());
            store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap();
            let (job, _, _) = store.manager_action_watch_identity(&config);
            store
                .insert_manager_notice(
                    &config,
                    lead.parent_id.unwrap(),
                    true,
                    kind,
                    subject,
                    "1",
                    None,
                    &state,
                    true,
                )
                .unwrap();
            let wakes = store.manager_notice_undelivered_wake_count(job).unwrap() > 0;
            assert_eq!(
                wakes,
                class == Wakes,
                "{kind} {subject} {state} must be {class:?}"
            );
            assert_eq!(
                store
                    .manager_notice_first_wake_pending(job)
                    .unwrap()
                    .is_some(),
                class == Wakes,
                "{kind} {subject} first wake"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn mixed_notice_batch_arms_wake_for_one_actionable_notice_3973() {
        for (kind, subject, state) in [
            (
                "ledger_change",
                "decision:1",
                json!({"record_kind":"decision","state":"pending"}),
            ),
            (
                "session_state",
                "question",
                json!({"question":{"questions":[{"question":"Choose"}]}}),
            ),
            ("session_state", "failure", json!({"status":"failed"})),
            ("action_result", "refused", json!({"state":"refused"})),
            ("message", "mail", json!({"informational_only":true})),
            (
                "ledger_change",
                "satellite_report_failure",
                json!({"record_kind":"satellite_report_failure",
                "informational_only":true,"failure":"refused"}),
            ),
            (
                "ledger_change",
                "satellite_intake:peer:attention",
                json!({"record_kind":"satellite_intake",
                "informational_only":true,"needs_attention":true,"state":"needs_review"}),
            ),
            (
                "ledger_change",
                "satellite_report",
                json!({"record_kind":"satellite_report",
                "informational_only":true,"report_kind":"DEPLOY-READY"}),
            ),
        ] {
            let store = Store::open_in_memory().unwrap();
            let (config, lead) = fixture(&store, policy());
            store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap();
            let job = informational_batch(&store, &config, &lead);
            store
                .insert_manager_notice(
                    &config,
                    lead.parent_id.unwrap(),
                    true,
                    kind,
                    subject,
                    "actionable",
                    None,
                    &state,
                    true,
                )
                .unwrap();
            assert_eq!(
                store.manager_notice_undelivered_wake_count(job).unwrap(),
                1,
                "{subject}"
            );
            assert_eq!(
                store.manager_notice_first_wake_pending(job).unwrap(),
                Some(6),
                "{subject}"
            );
            assert_eq!(
                store.manager_watch_delivery_state(job).unwrap(),
                Some(true),
                "{subject}"
            );
            let scheduled = store.get_scheduled_job(&job).unwrap().unwrap();
            assert!(scheduled.enabled, "{subject}");
            assert!(
                scheduled
                    .message
                    .contains(&format!("{kind} subject={subject} version=actionable")),
                "{subject}"
            );
        }
    }

    /// The SQL predicate matches the Rust subject constants it mirrors.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn actionable_notice_predicate_names_the_actionable_subjects_2871() {
        for needle in [
            super::super::satellite_reports::SATELLITE_REPORT_NOTICE_SUBJECT,
            QA_ISSUE_SUBJECT_PREFIX,
            super::super::intake_notice::OPERATOR_INTAKE_SUBJECT_PREFIX,
            super::super::worker_baton::WORKER_CONTEXT_CAP_SUBJECT_PREFIX,
            super::super::stranded_issue_worker::ISSUE_WORKER_STRANDED_PREFIX,
        ] {
            assert!(
                ACTIONABLE_NOTICE_PREDICATE.contains(needle),
                "{needle} missing from the predicate"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn closing_an_operator_todo_notifies_the_project_manager_once_5687() {
        use rsi_common::operator_todos::{OperatorTodoStatusV1, OperatorTodoV1};
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let now = chrono::Utc::now();
        let todo = OperatorTodoV1 {
            id: Uuid::new_v4(),
            scope: "operator".into(),
            project_id: Some(config.project_id),
            todo_key: "main-push".into(),
            title: "authorize the main push".into(),
            how: "seed-rpc AuthorizeMainPush".into(),
            commands: Vec::new(),
            link: None,
            priority: 2,
            added_by: "operator".into(),
            status: OperatorTodoStatusV1::Done,
            evidence: None,
            evidence_observed: false,
            closed_by: Some("operator".into()),
            created_at: now,
            updated_at: now,
            closed_at: Some(now),
        };
        assert!(
            store
                .record_operator_todo_closed_notice(&todo, &[])
                .unwrap()
                .is_some(),
            "the project's seat is notified"
        );
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&todo, &[])
                .unwrap(),
            None,
            "a replayed close never notifies twice"
        );
        // An open item, an unbound item and a project without a seat notify no one.
        let open = OperatorTodoV1 {
            id: Uuid::new_v4(),
            status: OperatorTodoStatusV1::Open,
            closed_at: None,
            closed_by: None,
            ..todo.clone()
        };
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&open, &[])
                .unwrap(),
            None
        );
        let unbound = OperatorTodoV1 {
            id: Uuid::new_v4(),
            project_id: None,
            ..todo.clone()
        };
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&unbound, &[])
                .unwrap(),
            None
        );
        let elsewhere = OperatorTodoV1 {
            id: Uuid::new_v4(),
            project_id: Some(Uuid::new_v4()),
            ..todo.clone()
        };
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&elsewhere, &[])
                .unwrap(),
            None
        );
        // A project-scoped item (filed by that PM) notifies the same seat.
        let scoped = OperatorTodoV1 {
            id: Uuid::new_v4(),
            scope: format!("project:{}", config.project_id),
            project_id: None,
            ..todo.clone()
        };
        assert!(
            store
                .record_operator_todo_closed_notice(&scoped, &[])
                .unwrap()
                .is_some()
        );
        // The seat that closed it needs no notice.
        let manager = config.current_session_id.unwrap();
        let by_seat = OperatorTodoV1 {
            id: Uuid::new_v4(),
            closed_by: Some(format!("session:{manager}")),
            ..todo.clone()
        };
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&by_seat, &[])
                .unwrap(),
            None
        );
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let ids: Vec<_> = notices
            .iter()
            .filter(|n| n.subject_id.starts_with("operator_todo_closed:"))
            .map(|n| n.subject_id.clone())
            .collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert!(ids.contains(&format!("operator_todo_closed:{}", todo.id)));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn add_todo_5985(
        store: &Store,
        title: &str,
        link: Option<&str>,
        project_id: Option<Uuid>,
    ) -> Uuid {
        use rsi_common::operator_todos::OperatorTodoAddRequestV1;
        store
            .operator_todo_add(&OperatorTodoAddRequestV1 {
                title: title.into(),
                how: "seed-rpc OperatorTodoClose".into(),
                commands: Vec::new(),
                link: link.map(str::to_string),
                priority: None,
                project_id,
                idempotency_key: Uuid::new_v4().to_string(),
            })
            .unwrap()
            .todo
            .id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn close_request_5985(
        todo_id: Uuid,
        note: Option<&str>,
    ) -> rsi_common::operator_todos::OperatorTodoCloseRequestV1 {
        rsi_common::operator_todos::OperatorTodoCloseRequestV1 {
            todo_id,
            status: rsi_common::operator_todos::OperatorTodoStatusV1::Done,
            note: note.map(str::to_string),
            observed: false,
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_issue_linked_operator_todo_close_notifies_the_issue_project_pm_once_5985() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let issue = store
            .create_issue(&rsi_common::types::NewIssue {
                project_id: config.project_id,
                title: "wait for the operator".into(),
                body: String::new(),
                priority: Some(3),
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
        let link = format!("issue:#{}", issue.display_number);
        // Linked only by the Issue: no project, project-scope or project_id.
        let id = add_todo_5985(&store, "approve the thing", Some(&link), None);
        let todo = store
            .operator_todo_operator_close(&close_request_5985(id, Some("done")), None)
            .unwrap();
        let linked_id = todo.id;
        assert!(todo.project_id.is_none());
        assert!(
            store
                .record_operator_todo_closed_notice(&todo, &[])
                .unwrap()
                .is_some(),
            "the Issue's project PM is notified"
        );
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&todo, &[])
                .unwrap(),
            None
        );
        // A link to an Issue that does not exist routes nowhere.
        let id = add_todo_5985(&store, "orphan", Some("issue:#999999"), None);
        let todo = store
            .operator_todo_operator_close(&close_request_5985(id, None), None)
            .unwrap();
        assert_eq!(
            store
                .record_operator_todo_closed_notice(&todo, &[])
                .unwrap(),
            None
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let subjects: Vec<_> = notices
            .iter()
            .filter(|n| n.subject_id.starts_with("operator_todo_closed:"))
            .map(|n| n.subject_id.clone())
            .collect();
        assert_eq!(subjects, vec![format!("operator_todo_closed:{linked_id}")]);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_closed_main_push_todo_notice_names_the_grant_sha_5985() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let sha = "0123456789abcdef0123456789abcdef01234567".to_string();
        let id = add_todo_5985(
            &store,
            "authorize the main push",
            None,
            Some(config.project_id),
        );
        let todo = store
            .operator_todo_operator_close(&close_request_5985(id, Some("done")), None)
            .unwrap();
        store
            .record_operator_todo_closed_notice(&todo, std::slice::from_ref(&sha))
            .unwrap()
            .expect("notified");
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let notice = notices
            .iter()
            .find(|n| n.subject_id == format!("operator_todo_closed:{id}"))
            .expect("notice");
        let state = notice.state.to_string();
        assert!(
            state.contains(&format!("Main-push grant SHA: {sha}.")),
            "{state}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_failed_notice_write_rolls_the_operator_todo_close_back_5985() {
        use rsi_common::operator_todos::{OperatorTodoListResultV1, OperatorTodoStatusV1};
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let id = add_todo_5985(&store, "decide", None, Some(config.project_id));
        let failing = |_: &rsi_common::operator_todos::OperatorTodoV1| -> crate::error::Result<()> {
            Err(crate::error::DaemonError::Store(
                "injected notice failure".into(),
            ))
        };
        let error = store
            .operator_todo_operator_close(&close_request_5985(id, None), Some(&failing))
            .unwrap_err();
        assert!(error.to_string().contains("injected notice failure"));
        let list: OperatorTodoListResultV1 = store.operator_todo_list(None).unwrap();
        let item = list.open.iter().find(|t| t.id == id).expect("still open");
        assert_eq!(item.status, OperatorTodoStatusV1::Open);
        // The retry closes it and writes the notice in the same transaction.
        let record =
            |todo: &rsi_common::operator_todos::OperatorTodoV1| -> crate::error::Result<()> {
                store
                    .record_operator_todo_closed_notice(todo, &[])?
                    .expect("notified");
                Ok(())
            };
        let todo = store
            .operator_todo_operator_close(&close_request_5985(id, None), Some(&record))
            .unwrap();
        assert_eq!(todo.status, OperatorTodoStatusV1::Done);
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        assert!(
            notices
                .iter()
                .any(|n| n.subject_id == format!("operator_todo_closed:{id}"))
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn operator_intake_notice_is_recorded_once_per_issue_and_wakes_3787() {
        use super::super::intake_notice::OperatorIntakeNotice;
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let notice = OperatorIntakeNotice {
            issue_number: 41,
            title: "the TUI will not start".into(),
            priority: 1,
            labels: vec!["operator-request".into()],
        };
        let first = store
            .record_operator_intake_notice(config.project_id, &notice)
            .unwrap();
        assert!(first.is_some(), "a live seat is notified");
        assert_eq!(
            store
                .record_operator_intake_notice(config.project_id, &notice)
                .unwrap(),
            None,
            "a replay never mails twice"
        );
        let other = OperatorIntakeNotice {
            issue_number: 42,
            ..notice.clone()
        };
        assert!(
            store
                .record_operator_intake_notice(config.project_id, &other)
                .unwrap()
                .is_some(),
            "a different Issue is its own notice"
        );
        let manager = config.current_session_id.unwrap();
        let (notices, _) = store
            .retrieve_manager_notices(&config, manager, true, 32, None)
            .unwrap();
        let mine = notices
            .iter()
            .filter(|n| n.subject_id.starts_with("operator_intake:"))
            .collect::<Vec<_>>();
        assert_eq!(mine.len(), 2);
        assert!(mine.iter().any(|n| n.subject_id == "operator_intake:41"));
        // No manager seat, no notice.
        assert_eq!(
            store
                .record_operator_intake_notice(Uuid::new_v4(), &notice)
                .unwrap(),
            None
        );
    }

    fn action_operation(
        config: &HarnessManagerConfigV1,
        action: ManagerActionV2,
        target_session_id: Option<Uuid>,
        receipt: ManagerActionReceiptV2,
    ) -> ManagerActionOperationV2 {
        ManagerActionOperationV2 {
            project_id: config.project_id,
            manager_session_id: config.manager_session_id,
            scope_version: config.row_version,
            context: crate::store::manager_actions::ManagerActionContextV2 {
                origin: crate::store::manager_actions::ManagerActionOriginV2::Agent {
                    caller: config.manager_session_id,
                },
                request: AgentManagerControlRequestV2 {
                    ..AgentManagerControlRequestV2::new(
                        ManagerFenceV2 {
                            scope_version: config.row_version,
                            policy_version: 1,
                        },
                        format!("notice-{}", receipt.operation_id),
                        action,
                    )
                },
                target_session_id,
                source: None,
                launch: None,
                manager_pause_version: 0,
                issue_binding: None,
            },
            receipt,
            effect_started: true,
            settled_fence: None,
            claim_boot_id: None,
        }
    }

    fn insert_pending_test_notice(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        job_id: Uuid,
        subject_id: &str,
    ) {
        let recorded = now();
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?8,'session_state',?9,'1','{}',?10,?10)",
                params![
                    Uuid::new_v4().to_string(),
                    job_id.to_string(),
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    lead.parent_id.unwrap().to_string(),
                    lead.id.to_string(),
                    config.manager_session_id.to_string(),
                    subject_id,
                    recorded
                ],
            )
            .unwrap();
    }

    fn add_scoped_epic(store: &Store, template_lead: &Session) -> Session {
        let template_epic = store
            .get_session(template_lead.parent_id.unwrap())
            .unwrap()
            .unwrap();
        let mut epic = template_epic.clone();
        epic.id = Uuid::new_v4();
        epic.lead_session_id = None;
        epic.title = Some("Deferred transport target".into());
        store.insert_session(&epic).unwrap();
        let mut lead = template_lead.clone();
        lead.id = Uuid::new_v4();
        lead.parent_id = Some(epic.id);
        lead.title = Some("Deferred transport lead".into());
        store.insert_session(&lead).unwrap();
        store.set_lead_session(epic.id, Some(lead.id)).unwrap();
        lead
    }

    fn seed_stale_notice_prefix(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        stale_count: usize,
    ) -> Uuid {
        let (live_job, _, _, _) = store.manager_watch_identity(config, lead, true).unwrap();
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE job_id=?1 AND settled_at IS NULL",
                params![live_job.to_string(), settled],
            )
            .unwrap();
        store.refresh_manager_notice_job(live_job).unwrap();
        for index in 0..stale_count {
            insert_pending_test_notice(
                store,
                config,
                lead,
                Uuid::new_v4(),
                &format!("stale-{index:04}"),
            );
        }
        insert_pending_test_notice(store, config, lead, live_job, "live-after-stale-prefix");
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [live_job.to_string()],
            )
            .unwrap();
        live_job
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_board_exposes_current_lead_and_container_control_fences() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let page = store
            .manager_v2_inspect_operator(
                config.project_id,
                &AgentManagerInspectRequestV2 {
                    section: ManagerInspectSectionV2::Topology,
                    ..Default::default()
                },
            )
            .unwrap();
        let epic = page
            .rows
            .iter()
            .find(|r| r["id"] == lead.parent_id.unwrap().to_string())
            .unwrap();
        let expected: ManagerLeadFenceV2 =
            serde_json::from_value(epic["expected"].clone()).unwrap();
        assert_eq!(expected.lead_session_id, Some(lead.id));
        assert_eq!(
            expected.lead_generation,
            store
                .manager_action_lead_fence(lead.parent_id.unwrap())
                .unwrap()
                .lead_generation
        );
        assert_eq!(
            epic["expected_updated_at"],
            json!(
                store
                    .get_session(lead.parent_id.unwrap())
                    .unwrap()
                    .unwrap()
                    .updated_at
            )
        );
        let overview = store
            .manager_v2_inspect_operator(
                config.project_id,
                &AgentManagerInspectRequestV2::default(),
            )
            .unwrap();
        assert!(overview.rows.iter().any(|r| r["type"] == "lead_control"
            && r["expected"]["lead_session_id"] == lead.id.to_string()));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_decision_board_refreshes_actual_question_and_protects_daemon_keys() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        raise_question(&store, lead.id, 1);
        let page = store
            .manager_v2_inspect_operator(
                config.project_id,
                &AgentManagerInspectRequestV2 {
                    section: ManagerInspectSectionV2::Decisions,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(page.rows[0]["status"], "pending");
        assert!(
            page.rows[0]["question"]
                .as_str()
                .unwrap()
                .contains("migration")
        );
        let overwrite = update(
            &store,
            config.manager_session_id,
            "overwrite",
            ManagerUpdateV2::Decision {
                key: format!("question:{}", lead.id),
                expected_row_version: 1,
                epic_id: lead.parent_id.unwrap(),
                question: "Change the human question".into(),
                request_id: None,
                work_key: None,
                gate: None,
                options: vec![],
            },
        );
        assert!(
            overwrite
                .unwrap_err()
                .to_string()
                .contains("reserved_decision_key")
        );
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", &format!("question:{}", lead.id))
                .unwrap()
                .unwrap()
                .payload["target_digest"],
            page.rows[0]["target_digest"]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_operator_answers_have_attributed_retrieval_without_breaking_pages() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        for key in ["one", "two"] {
            decision(&store, &config, &lead, key, None);
            answer(&store, &config, key).unwrap();
        }
        let query = AgentManagerInspectRequestV2 {
            section: ManagerInspectSectionV2::Decisions,
            limit: 1,
            ..Default::default()
        };
        let operator = store
            .manager_v2_inspect_operator(config.project_id, &query)
            .unwrap();
        assert_eq!(operator.rows[0]["answer_retrieval"], json!({}));
        let mut first = store.manager_v2_inspect(lead.id, &query).unwrap();
        store
            .manager_v2_retrieve_decision_answers(lead.id, &mut first)
            .unwrap();
        assert_eq!(
            first.rows[0]["answer_retrieval"]["lead"]["actor_session_id"],
            lead.id.to_string()
        );
        let second = store
            .manager_v2_inspect(
                lead.id,
                &AgentManagerInspectRequestV2 {
                    cursor: first.next_cursor.clone(),
                    ..query
                },
            )
            .unwrap();
        assert_eq!(second.rows[0]["key"], "two");
        let key = first.rows[0]["key"].as_str().unwrap().to_owned();
        let receipt = store
            .manager_v2_record(&config, "decision_retrieval", &format!("lead:{key}"))
            .unwrap()
            .unwrap();
        store
            .manager_v2_retrieve_decision_answers(lead.id, &mut first)
            .unwrap();
        assert_eq!(
            store
                .manager_v2_record(&config, "decision_retrieval", &format!("lead:{key}"))
                .unwrap()
                .unwrap()
                .row_version,
            receipt.row_version
        );
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", &key)
                .unwrap()
                .unwrap()
                .payload["delivery"]["state"],
            "available_in_scoped_inbox"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_operator_answer_refuses_a_changed_work_gate() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        update(
            &store,
            config.manager_session_id,
            "work",
            ManagerUpdateV2::Work {
                key: "work".into(),
                expected_row_version: 0,
                epic_id: lead.parent_id.unwrap(),
                title: "Plan".into(),
                kind: ManagerWorkKindV2::Program,
                priority: 1,
                weight: 1,
                required_gates: vec![ManagerWorkStageV2::Planning],
                risk_tier: Default::default(),
            },
        )
        .unwrap();
        decision(&store, &config, &lead, "choose", Some("work".into()));
        update(
            &store,
            lead.id,
            "stage",
            ManagerUpdateV2::Stage {
                key: "work".into(),
                expected_row_version: 1,
                stage: ManagerWorkStageV2::Planning,
                state: ManagerStageStateV2::Running,
                note: "A new plan changes the pending gate".into(),
                evidence: None,
                job_evidence: None,
            },
        )
        .unwrap();
        assert!(
            answer(&store, &config, "choose")
                .unwrap_err()
                .to_string()
                .contains("decision_target_changed")
        );
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", "choose")
                .unwrap()
                .unwrap()
                .payload["status"],
            "pending"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_reconciliation_deduplicates_exact_subject_versions() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store.manager_v2_reconcile_notices(&config).unwrap();
        let initial: i64 = store
            .conn
            .query_row("SELECT count(*) FROM harness_manager_notices", [], |row| {
                row.get(0)
            })
            .unwrap();
        store.manager_v2_reconcile_notices(&config).unwrap();
        let replayed: i64 = store
            .conn
            .query_row("SELECT count(*) FROM harness_manager_notices", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(replayed, initial, "the same durable versions coalesce");

        decision(&store, &config, &lead, "choose", None);
        answer(&store, &config, "choose").unwrap();
        store.manager_v2_reconcile_notices(&config).unwrap();
        let answer_notice: (String, String, String) = store
            .conn
            .query_row(
                "SELECT kind,subject_id,json_extract(state_json,'$.state')
                 FROM harness_manager_notices WHERE direction='to_lead'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            answer_notice,
            ("operator_answer".into(), "choose".into(), "answered".into())
        );
        store.manager_v2_reconcile_notices(&config).unwrap();
        let answer_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE direction='to_lead' AND kind='operator_answer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(answer_count, 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn lead_replacement_binds_new_route_and_stale_prefix_cannot_hide_live_notice() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        let (old_job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        let stale_before: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                [old_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stale_before > 0);

        let mut replacement = lead.clone();
        replacement.id = Uuid::new_v4();
        replacement.continued_from = None;
        replacement.updated_at += chrono::Duration::nanoseconds(1);
        store.insert_session(&replacement).unwrap();
        store.set_lead_session(epic, Some(replacement.id)).unwrap();
        let (new_job, _, recipient, _) = store
            .manager_watch_identity(&config, &replacement, true)
            .unwrap();
        assert_ne!(new_job, old_job);
        assert_eq!(
            store
                .record_manager_session_notice(&config, &replacement)
                .unwrap(),
            Some(new_job)
        );
        assert_eq!(store.harness_manager_watch_route(old_job).unwrap(), None);
        assert_eq!(
            store.harness_manager_watch_route(new_job).unwrap(),
            Some((replacement.id, recipient))
        );

        let inbox = store
            .manager_inbox(
                config.manager_session_id,
                &rsi_common::harness_manager::AgentManagerInboxRequestV1 {
                    after_sequence: 0,
                    request_id: None,
                    limit: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(inbox.notices.len(), 1);
        assert_eq!(inbox.notices[0].subject_id, replacement.id.to_string());
        assert_eq!(inbox.notices[0].source_session_id, Some(replacement.id));
        let stale_after: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                [old_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_after, 0);
        let retired_without_retrieval: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [old_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retired_without_retrieval, stale_before);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn inbox_stale_cleanup_is_bounded_and_reaches_a_live_notice_on_retry() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        seed_stale_notice_prefix(
            &store,
            &config,
            &lead,
            (MAX_NOTICE_RETRIEVAL_SCAN + MAX_NOTICE_RECONCILIATION_BATCH + 1) as usize,
        );

        let request = rsi_common::harness_manager::AgentManagerInboxRequestV1 {
            after_sequence: 0,
            request_id: None,
            limit: 1,
            ..Default::default()
        };
        let first = store
            .manager_inbox(config.manager_session_id, &request)
            .unwrap();
        assert!(first.notices.is_empty());
        assert!(first.more_notices);
        let stale_after_first: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NULL
                   AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_after_first, 1);
        let retired_after_first: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            retired_after_first,
            MAX_NOTICE_RETRIEVAL_SCAN + MAX_NOTICE_RECONCILIATION_BATCH
        );

        let second = store
            .manager_inbox(config.manager_session_id, &request)
            .unwrap();
        assert_eq!(second.notices.len(), 1);
        assert_eq!(second.notices[0].subject_id, "live-after-stale-prefix");
        let stale_after_second: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NULL
                   AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_after_second, 0);
        let retired_after_second: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retired_after_second, 513);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn stale_route_retirement_v118_has_job_bounded_steps_and_restart_order() {
        use rusqlite::StatementStatus;

        let mut measured_steps = Vec::new();
        for unrelated_count in [1_000, 10_000] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("retirement.sqlite");
            let store = Store::open_test_fixture(&database).unwrap();
            let (config, lead) = fixture(&store, policy());
            let (live_job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
            let obsolete_job = Uuid::new_v4();
            let tx = store.conn.unchecked_transaction().unwrap();
            for index in 0..unrelated_count {
                insert_pending_test_notice(
                    &store,
                    &config,
                    &lead,
                    live_job,
                    &format!("prefix-{index}"),
                );
            }
            // Retained, already-final rows for the target must not consume a live page.
            for index in 0..16 {
                insert_pending_test_notice(
                    &store,
                    &config,
                    &lead,
                    obsolete_job,
                    &format!("old-{index}"),
                );
            }
            store
                .conn
                .execute(
                    "UPDATE harness_manager_notices SET retired_at=?2 WHERE job_id=?1",
                    params![obsolete_job.to_string(), now()],
                )
                .unwrap();
            for index in 0..33 {
                insert_pending_test_notice(
                    &store,
                    &config,
                    &lead,
                    obsolete_job,
                    &format!("target-{index:02}"),
                );
            }
            // Delivered is not retrieved: this notice must still be retired truthfully.
            store
                .conn
                .execute(
                    "UPDATE harness_manager_notices SET delivered_at=?2
                 WHERE job_id=?1 AND subject_id='target-00'",
                    params![obsolete_job.to_string(), now()],
                )
                .unwrap();
            tx.commit().unwrap();
            let unrelated_before: i64 = store
                .conn
                .query_row(
                    "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                    [live_job.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            // Exercise a populated exact-V117 upgrade, not just a fresh V118 store.
            crate::store::tests::rewind_store_to_schema_version(&store.conn, 117);
            drop(store);
            let store = Store::open(&database).unwrap();
            let retired = now();
            let arguments = params![
                obsolete_job.to_string(),
                retired,
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                MAX_OBSOLETE_NOTICES_PER_JOB,
            ];
            let plan = store
                .conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {RETIRE_OBSOLETE_MANAGER_NOTICE_ROUTE_SQL}"
                ))
                .unwrap()
                .query_map(arguments, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(plan.iter().any(|detail| detail.contains(
                "harness_manager_notices_pending_job_route_sequence (job_id=? AND project_id=? AND manager_session_id=? AND scope_version=? AND direction=?)"
            )), "retirement must seek the exact job/route: {plan:?}");
            let mut statement = store
                .conn
                .prepare(RETIRE_OBSOLETE_MANAGER_NOTICE_ROUTE_SQL)
                .unwrap();
            assert_eq!(statement.execute(arguments).unwrap(), 16);
            let steps = statement.get_status(StatementStatus::VmStep);
            assert_eq!(statement.get_status(StatementStatus::FullscanStep), 0);
            assert_eq!(statement.get_status(StatementStatus::Sort), 0);
            assert!(
                steps > 0 && steps < 20_000,
                "unexpected retirement work: {steps}"
            );
            measured_steps.push(steps);
            eprintln!(
                "TW-019 unrelated={unrelated_count}, retired=16, vm_steps={steps}, plan={plan:?}"
            );
            drop(statement);
            drop(store);

            for expected_retired in [16, 32, 33] {
                let store = Store::open(&database).unwrap();
                if expected_retired > 16 {
                    store
                        .retire_obsolete_manager_notice_route(&config, obsolete_job)
                        .unwrap();
                }
                let rows = store
                    .conn
                    .prepare(
                        "SELECT subject_id,retired_at IS NOT NULL,retrieved_at,settled_at
                     FROM harness_manager_notices WHERE job_id=?1 AND subject_id LIKE 'target-%'
                     ORDER BY sequence",
                    )
                    .unwrap()
                    .query_map([obsolete_job.to_string()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                        ))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(rows.len(), 33);
                for (index, (subject, retired, retrieved, settled)) in rows.into_iter().enumerate()
                {
                    assert_eq!(subject, format!("target-{index:02}"));
                    assert_eq!(retired, index < expected_retired);
                    assert_eq!((retrieved, settled), (None, None));
                }
                let unrelated_after: i64 = store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM harness_manager_notices
                     WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                        [live_job.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(unrelated_after, unrelated_before);
            }
        }
        assert!(
            measured_steps[1] <= measured_steps[0] + 64,
            "tenfold unrelated growth must not grow retirement scan work: {measured_steps:?}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn deferred_recovery_retires_stale_jobs_in_bounded_forward_batches() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let live_job = seed_stale_notice_prefix(
            &store,
            &config,
            &lead,
            (MAX_NOTICE_RECONCILIATION_BATCH + 1) as usize,
        );

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();
        let stale_after_first: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NULL
                   AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_after_first, 1);
        let retired_after_first: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retired_after_first, MAX_NOTICE_RECONCILIATION_BATCH);
        assert_eq!(
            store.get_scheduled_job(&live_job).unwrap().unwrap().enabled,
            false,
            "the fixed first page must not skip its remaining stale candidate"
        );

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();
        let stale_after_second: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'stale-%' AND retired_at IS NULL
                   AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_after_second, 0);
        assert!(store.get_scheduled_job(&live_job).unwrap().unwrap().enabled);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn deferred_transport_discovery_skips_repeated_enabled_job_prefix() {
        let store = Store::open_in_memory().unwrap();
        let (old_config, first_lead) = fixture(&store, policy());
        let second_lead = add_scoped_epic(&store, &first_lead);
        let config = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: old_config.project_id,
                    session_id: old_config.manager_session_id,
                    epic_ids: Some(vec![
                        first_lead.parent_id.unwrap(),
                        second_lead.parent_id.unwrap(),
                    ]),
                    group_ids: Vec::new(),
                    expected_row_version: old_config.row_version,
                },
            )
            .unwrap();
        let (first_job, _, _, _) = store
            .manager_watch_identity(&config, &first_lead, true)
            .unwrap();
        let (second_job, _, _, _) = store
            .manager_watch_identity(&config, &second_lead, true)
            .unwrap();
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE job_id=?1 AND settled_at IS NULL",
                params![second_job.to_string(), settled],
            )
            .unwrap();
        store.refresh_manager_notice_job(second_job).unwrap();
        for index in 0..(MAX_NOTICE_RECONCILIATION_BATCH + 32) {
            insert_pending_test_notice(
                &store,
                &config,
                &first_lead,
                first_job,
                &format!("enabled-prefix-{index:04}"),
            );
        }
        // The inherited Completed lead no longer wakes by itself: arm the
        // transport from the wake-worthy rows inserted above.
        store.refresh_manager_notice_job(first_job).unwrap();
        let mut transition = second_lead.clone();
        transition.status = SessionStatus::Failed;
        transition.updated_at += chrono::Duration::nanoseconds(1);
        store
            .record_manager_session_notice(&config, &transition)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [second_job.to_string()],
            )
            .unwrap();
        assert!(
            store
                .get_scheduled_job(&first_job)
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            !store
                .get_scheduled_job(&second_job)
                .unwrap()
                .unwrap()
                .enabled
        );

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();

        assert!(
            store
                .get_scheduled_job(&second_job)
                .unwrap()
                .unwrap()
                .enabled,
            "one candidate row per job must advance past any number of notices for an enabled job"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn deferred_transport_discovery_pages_past_distinct_enabled_live_candidates() {
        use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};

        let store = Store::open_in_memory().unwrap();
        let (old_config, first_lead) = fixture(&store, policy());
        let second_lead = add_scoped_epic(&store, &first_lead);
        let config = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: old_config.project_id,
                    session_id: old_config.manager_session_id,
                    epic_ids: Some(vec![
                        first_lead.parent_id.unwrap(),
                        second_lead.parent_id.unwrap(),
                    ]),
                    group_ids: Vec::new(),
                    expected_row_version: old_config.row_version,
                },
            )
            .unwrap();
        let (target_job, _, _, _) = store
            .manager_watch_identity(&config, &second_lead, true)
            .unwrap();
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE job_id=?1 AND settled_at IS NULL",
                params![target_job.to_string(), settled],
            )
            .unwrap();
        store.refresh_manager_notice_job(target_job).unwrap();

        let mut prefix_jobs = Vec::new();
        for index in 0..=MAX_NOTICE_RECONCILIATION_BATCH {
            let timestamp = Utc::now();
            let job = ScheduledJob {
                id: Uuid::new_v4(),
                name: format!("enabled live candidate {index:04}"),
                message: String::new(),
                schedule: ScheduleSpec {
                    recurrence: Recurrence::EverySeconds(60),
                    anchor: timestamp,
                },
                last_fired_at: None,
                next_fire_at: timestamp,
                enabled: true,
                working_dir: None,
                provider: None,
                model: None,
                project_id: Some(config.project_id),
                created_at: timestamp,
                updated_at: timestamp,
                wake_mode: WakeMode::OnTerminal(first_lead.id),
                // Each live candidate targets a distinct recipient, so this
                // current-schema state respects the 64-watch per-recipient cap.
                wake_session_id: Some(Uuid::new_v4()),
            };
            store.insert_scheduled_job(&job).unwrap();
            insert_pending_test_notice(
                &store,
                &config,
                &first_lead,
                job.id,
                &format!("distinct-enabled-prefix-{index:04}"),
            );
            prefix_jobs.push(job.id);
        }

        let mut transition = second_lead.clone();
        transition.status = SessionStatus::Failed;
        transition.updated_at += chrono::Duration::nanoseconds(1);
        store
            .record_manager_session_notice(&config, &transition)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [target_job.to_string()],
            )
            .unwrap();

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();
        assert!(
            !store
                .get_scheduled_job(&target_job)
                .unwrap()
                .unwrap()
                .enabled,
            "pass one must advance only through the fixed 256-candidate page"
        );
        assert!(
            !store
                .manager_notice_cursor_after(&config, "deferred_transports", None)
                .unwrap()
                .is_empty(),
            "a full live page must persist its forward cursor"
        );

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();
        assert!(
            store
                .get_scheduled_job(&target_job)
                .unwrap()
                .unwrap()
                .enabled,
            "pass two must reach and enable the later recoverable target"
        );
        assert!(
            prefix_jobs.iter().all(|job_id| {
                store
                    .get_scheduled_job(job_id)
                    .unwrap()
                    .is_some_and(|job| job.enabled)
            }),
            "cursor progress must not disable valid live prefix owners"
        );
        let live_prefix_notices: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'distinct-enabled-prefix-%'
                   AND retired_at IS NULL AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_prefix_notices, MAX_NOTICE_RECONCILIATION_BATCH + 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn deferred_transport_discovery_progresses_past_more_than_page_of_dead_candidates() {
        let store = Store::open_in_memory().unwrap();
        let (old_config, first_lead) = fixture(&store, policy());
        let second_lead = add_scoped_epic(&store, &first_lead);
        let config = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: old_config.project_id,
                    session_id: old_config.manager_session_id,
                    epic_ids: Some(vec![
                        first_lead.parent_id.unwrap(),
                        second_lead.parent_id.unwrap(),
                    ]),
                    group_ids: Vec::new(),
                    expected_row_version: old_config.row_version,
                },
            )
            .unwrap();
        let (second_job, _, _, _) = store
            .manager_watch_identity(&config, &second_lead, true)
            .unwrap();
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE job_id=?1 AND settled_at IS NULL",
                params![second_job.to_string(), settled],
            )
            .unwrap();
        store.refresh_manager_notice_job(second_job).unwrap();

        for index in 0..(MAX_NOTICE_RECONCILIATION_BATCH + 32) {
            let dead_job = Uuid::new_v4();
            insert_pending_test_notice(
                &store,
                &config,
                &first_lead,
                dead_job,
                &format!("dead-candidate-{index:04}"),
            );
            store
                .conn
                .execute(
                    "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                     WHERE job_id=?1 AND settled_at IS NULL",
                    params![dead_job.to_string(), settled],
                )
                .unwrap();
        }
        let retained_dead_notices: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'dead-candidate-%' AND settled_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained_dead_notices, MAX_NOTICE_RECONCILIATION_BATCH + 32);
        let live_candidates_for_dead_history: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notice_transport_candidates candidate
                 JOIN harness_manager_notices notice ON notice.job_id=candidate.job_id
                 WHERE notice.subject_id LIKE 'dead-candidate-%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_candidates_for_dead_history, 0);

        let mut transition = second_lead.clone();
        transition.status = SessionStatus::Failed;
        transition.updated_at += chrono::Duration::nanoseconds(1);
        store
            .record_manager_session_notice(&config, &transition)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [second_job.to_string()],
            )
            .unwrap();

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();

        assert!(
            store
                .get_scheduled_job(&second_job)
                .unwrap()
                .unwrap()
                .enabled,
            "retained audit history must not consume the fixed live-candidate page"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn deferred_recovery_bounds_cleanup_within_one_stale_job() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let (live_job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?2,settled_at=?2
                 WHERE job_id=?1 AND settled_at IS NULL",
                params![live_job.to_string(), settled],
            )
            .unwrap();
        store.refresh_manager_notice_job(live_job).unwrap();
        let stale_job = Uuid::new_v4();
        for index in 0..=MAX_OBSOLETE_NOTICES_PER_JOB {
            insert_pending_test_notice(
                &store,
                &config,
                &lead,
                stale_job,
                &format!("stale-shared-{index:02}"),
            );
        }
        insert_pending_test_notice(
            &store,
            &config,
            &lead,
            live_job,
            "live-after-shared-stale-job",
        );
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET enabled=0 WHERE id=?1",
                [live_job.to_string()],
            )
            .unwrap();

        store
            .reconcile_deferred_manager_notice_transports(&config)
            .unwrap();

        let stale_remaining: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                [stale_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_remaining, 1);
        let retired_without_retrieval: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [stale_job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retired_without_retrieval, MAX_OBSOLETE_NOTICES_PER_JOB);
        assert!(
            store.get_scheduled_job(&live_job).unwrap().unwrap().enabled,
            "bounded stale cleanup must not hide the following live transport"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn inbox_settles_exact_notice_without_clearing_question_or_operator_answer() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        raise_question(&store, lead.id, 7);
        store.reconcile_harness_manager_watches().unwrap();
        decision(&store, &config, &lead, "approval", None);
        answer(&store, &config, "approval").unwrap();
        store.manager_v2_reconcile_notices(&config).unwrap();

        let session_versions: i64 = store
            .conn
            .query_row(
                "SELECT count(DISTINCT subject_version) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            session_versions, 2,
            "a later question/status event remains distinct from the initial completion"
        );

        let inbox = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let session_notice = inbox
            .notices
            .iter()
            .find(|notice| {
                notice.kind == "session_state" && notice.state["status"] == "WaitingApproval"
            })
            .unwrap();
        assert_eq!(session_notice.subject_id, lead.id.to_string());
        assert_eq!(session_notice.state["session_id"], lead.id.to_string());
        assert_eq!(session_notice.state["status"], "WaitingApproval");
        assert_eq!(session_notice.retrieved_at, session_notice.settled_at);
        assert!(
            store
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap()
                .notices
                .is_empty(),
            "retrieval settles the exact notice once"
        );

        let persisted = store.get_session(lead.id).unwrap().unwrap();
        assert_eq!(persisted.status, SessionStatus::WaitingApproval);
        assert!(persisted.pending_question.is_some());
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", "approval")
                .unwrap()
                .unwrap()
                .payload["delivery"]["state"],
            "available_in_scoped_inbox"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_notice_binds_operation_target_and_terminal_receipt() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let receipt = ManagerActionReceiptV2 {
            operation_id: Uuid::new_v4(),
            state: ManagerActionStateV2::Succeeded,
            action_kind: ManagerActionKindV2::PauseLead,
            target_type: ManagerActionTargetTypeV2::EpicLead,
            row_version: 3,
            target_session_id: Some(lead.id),
            outcome: Some("lead_committed".into()),
            result: Some(ManagerActionResultV2::LeadPaused),
            deduplicated: false,
            operator_result: None,
            sandbox_source: None,
            cancelled_wakes: None,
            outcome_detail: None,
        };
        let operation = action_operation(
            &config,
            ManagerActionV2::PauseLead {
                epic_id: lead.parent_id.unwrap(),
                expected: store
                    .manager_action_lead_fence(lead.parent_id.unwrap())
                    .unwrap(),
                reason: "test action notice".into(),
            },
            Some(lead.id),
            receipt.clone(),
        );
        store
            .record_manager_action_notice(&config, &operation)
            .unwrap();
        let inbox = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let notice = inbox
            .notices
            .iter()
            .find(|notice| notice.kind == "action_result")
            .unwrap();
        assert_eq!(notice.subject_id, receipt.operation_id.to_string());
        assert_eq!(notice.epic_id, lead.parent_id);
        assert_eq!(notice.subject_version, "3");
        assert_eq!(notice.source_session_id, Some(lead.id));
        assert_eq!(notice.state["state"], "succeeded");
        assert_eq!(notice.state["outcome"], "lead_committed");
    }

    /// #285: one ledger_change (an intent) and one action_result notice for a
    /// manager's seat, seeded the production way.
    fn seed_summary_notices(store: &Store) -> (HarnessManagerConfigV1, Uuid) {
        let (config, lead) = fixture(store, policy());
        let epic = lead.parent_id.unwrap();
        let payload = json!({"state":"blocked","reason":"work_plan_required","lead":"x"});
        store
            .manager_v2_record_changed(&config, "intent", "blocked-one", Some(epic), &payload)
            .unwrap();
        let record = store
            .manager_v2_record(&config, "intent", "blocked-one")
            .unwrap()
            .unwrap();
        store
            .record_manager_ledger_notice(&config, &lead, &record)
            .unwrap();
        let receipt = ManagerActionReceiptV2 {
            operation_id: Uuid::new_v4(),
            state: ManagerActionStateV2::Succeeded,
            action_kind: ManagerActionKindV2::PauseLead,
            target_type: ManagerActionTargetTypeV2::EpicLead,
            row_version: 3,
            target_session_id: Some(lead.id),
            outcome: Some("lead_committed".into()),
            result: Some(ManagerActionResultV2::LeadPaused),
            deduplicated: false,
            operator_result: None,
            sandbox_source: None,
            cancelled_wakes: None,
            outcome_detail: None,
        };
        let operation = action_operation(
            &config,
            ManagerActionV2::PauseLead {
                epic_id: epic,
                expected: store.manager_action_lead_fence(epic).unwrap(),
                reason: "summary notice".into(),
            },
            Some(lead.id),
            receipt,
        );
        store
            .record_manager_action_notice(&config, &operation)
            .unwrap();
        (config, epic)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn summary_inbox_drops_state_for_a_short_summary_and_settles_the_same_notices_285() {
        let full_store = Store::open_in_memory().unwrap();
        let (full_config, _) = seed_summary_notices(&full_store);
        let summary_store = Store::open_in_memory().unwrap();
        let (summary_config, _) = seed_summary_notices(&summary_store);

        let full = full_store
            .manager_inbox(
                full_config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    fields: rsi_common::harness_manager::AgentManagerInboxFieldsV1::Full,
                    ..Default::default()
                },
            )
            .unwrap();
        let summary = summary_store
            .manager_inbox(
                summary_config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    fields: rsi_common::harness_manager::AgentManagerInboxFieldsV1::Summary,
                    ..Default::default()
                },
            )
            .unwrap();

        // Both forms return the same notices (kind and version), whatever the
        // fixture seeds besides the two under test.
        let identity = |notices: &[HarnessManagerNoticeV1]| {
            let mut rows: Vec<(String, String)> = notices
                .iter()
                .map(|notice| (notice.kind.clone(), notice.subject_version.clone()))
                .collect();
            rows.sort();
            rows
        };
        assert_eq!(identity(&summary.notices), identity(&full.notices));
        for kind in ["action_result", "ledger_change"] {
            assert!(full.notices.iter().any(|notice| notice.kind == kind));
        }
        // A full page is unchanged: the whole payload, no summary.
        for notice in &full.notices {
            assert_eq!(notice.state_summary, None);
            assert!(!notice.state.is_null());
        }
        let ledger = summary
            .notices
            .iter()
            .find(|notice| notice.kind == "ledger_change")
            .unwrap();
        assert!(ledger.state.is_null());
        assert_eq!(
            ledger.state_summary.as_deref(),
            Some("state=blocked reason=work_plan_required")
        );
        assert_eq!(ledger.subject_id, "intent:blocked-one");
        let action = summary
            .notices
            .iter()
            .find(|notice| notice.kind == "action_result")
            .unwrap();
        assert!(action.state.is_null());
        assert_eq!(
            action.state_summary.as_deref(),
            Some("action_kind=pause_lead state=succeeded outcome=lead_committed")
        );
        // The wire form carries no `state` key on a summary notice.
        let wire = serde_json::to_value(&summary.notices).unwrap();
        assert!(
            wire.as_array()
                .unwrap()
                .iter()
                .all(|n| n.get("state").is_none())
        );
        // Both forms settled their notices: the next page is empty.
        let again = |store: &Store, manager: Uuid| {
            store
                .manager_inbox(manager, &Default::default())
                .unwrap()
                .notices
        };
        assert!(again(&full_store, full_config.manager_session_id).is_empty());
        assert!(again(&summary_store, summary_config.manager_session_id).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn daemon_written_project_subjects_are_carried_and_unknown_ones_are_not_6216() {
        for subject in [
            "runaway_process:s1",
            "runaway_disk:s1",
            "sandbox_target_reclaim:c1",
            "capacity_override:op1",
        ] {
            assert!(carried_project_ledger_subject(subject), "{subject}");
        }
        assert!(!carried_project_ledger_subject("not_a_project_subject:1"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn project_wide_action_notice_uses_manager_transport_without_fabricating_epic() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let target = Uuid::new_v4();
        let receipt = ManagerActionReceiptV2 {
            operation_id: Uuid::new_v4(),
            state: ManagerActionStateV2::Succeeded,
            action_kind: ManagerActionKindV2::CreateContainer,
            target_type: ManagerActionTargetTypeV2::GroupContainer,
            row_version: 3,
            target_session_id: Some(target),
            outcome: Some("container_committed".into()),
            result: Some(ManagerActionResultV2::ContainerCommitted { lead_state: None }),
            deduplicated: false,
            operator_result: None,
            sandbox_source: None,
            cancelled_wakes: None,
            outcome_detail: None,
        };
        let operation = action_operation(
            &config,
            ManagerActionV2::CreateContainer {
                parent_id: None,
                kind: SessionKind::Group,
                name: "New group".into(),
                tags: Vec::new(),
            },
            Some(target),
            receipt.clone(),
        );

        let job = store
            .record_manager_action_notice(&config, &operation)
            .unwrap()
            .unwrap();
        assert_eq!(
            store.harness_manager_watch_route(job).unwrap(),
            Some((config.manager_session_id, config.manager_session_id))
        );
        let inbox = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let notice = inbox
            .notices
            .iter()
            .find(|notice| notice.subject_id == receipt.operation_id.to_string())
            .unwrap();
        assert_eq!(notice.epic_id, None);
        assert_eq!(notice.source_session_id, Some(target));
        assert_eq!(notice.state["outcome"], "container_committed");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn vacant_lead_action_notice_does_not_depend_on_the_replacement_route() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        let expected = store.manager_action_lead_fence(epic).unwrap();
        store.set_lead_session(epic, None).unwrap();
        let receipt = ManagerActionReceiptV2 {
            operation_id: Uuid::new_v4(),
            state: ManagerActionStateV2::Succeeded,
            action_kind: ManagerActionKindV2::AssignLead,
            target_type: ManagerActionTargetTypeV2::EpicLead,
            row_version: 3,
            target_session_id: None,
            outcome: Some("lead_committed".into()),
            result: Some(ManagerActionResultV2::LeadUnassigned),
            deduplicated: false,
            operator_result: None,
            sandbox_source: None,
            cancelled_wakes: None,
            outcome_detail: None,
        };
        let operation = action_operation(
            &config,
            ManagerActionV2::AssignLead {
                epic_id: epic,
                expected,
                session_id: None,
            },
            None,
            receipt.clone(),
        );

        store
            .record_manager_action_notice(&config, &operation)
            .unwrap();
        let inbox = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let notice = inbox
            .notices
            .iter()
            .find(|notice| notice.subject_id == receipt.operation_id.to_string())
            .unwrap();
        assert_eq!(notice.epic_id, Some(epic));
        assert_eq!(notice.state["state"], "succeeded");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_reconciliation_queue_uses_its_bounded_pending_index() {
        let store = Store::open_in_memory().unwrap();
        let details = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT operation_id,operation_row_version,receipt_json
                 FROM harness_manager_action_notice_queue
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND reconciled_at IS NULL AND retired_at IS NULL
                 ORDER BY queued_at,operation_id,operation_row_version LIMIT ?4",
            )
            .unwrap()
            .query_map(
                params![
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    1,
                    MAX_NOTICE_RECONCILIATION_BATCH
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("harness_manager_action_notice_pending")),
            "the reconciliation page must start from the partial pending index: {details:?}"
        );
        assert!(
            details.iter().all(|detail| !detail.contains("TEMP B-TREE")),
            "the pending index must satisfy the bounded order: {details:?}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn mixed_kind_queue_prefix_retires_in_one_page_then_recovers_exact_action() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(
            &store,
            ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::LeadControl],
                ..Default::default()
            },
        );
        let policy_version = store
            .get_harness_manager_policy(config.project_id)
            .unwrap()
            .unwrap()
            .row_version;
        let poison_queued_at = "2000-01-01T00:00:00.000000000Z";
        for index in 0..MAX_NOTICE_RECONCILIATION_BATCH {
            let operation_id = store
                .manager_v2_save_receipt(
                    &config,
                    None,
                    policy_version,
                    "configure_policy",
                    &format!("mixed-kind-prefix-{index}"),
                    &json!({"index":index}),
                    &json!({"row_version":index + 1}),
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO harness_manager_action_notice_queue(
                         operation_id,project_id,manager_session_id,scope_version,
                         operation_row_version,receipt_json,queued_at)
                     SELECT id,project_id,manager_session_id,scope_version,
                            row_version,outcome_json,?2
                     FROM harness_manager_v2_operations WHERE id=?1",
                    params![operation_id.to_string(), poison_queued_at],
                )
                .unwrap();
        }

        let queued = store
            .enqueue_manager_action(
                crate::store::manager_actions::ManagerActionOriginV2::Agent {
                    caller: config.manager_session_id,
                },
                AgentManagerControlRequestV2 {
                    ..AgentManagerControlRequestV2::new(
                        ManagerFenceV2 {
                            scope_version: config.row_version,
                            policy_version,
                        },
                        "mixed-kind-exact-action".into(),
                        ManagerActionV2::PauseLead {
                            epic_id: lead.parent_id.unwrap(),
                            expected: store
                                .manager_action_lead_fence(lead.parent_id.unwrap())
                                .unwrap(),
                            reason: "recover behind retained non-action rows".into(),
                        },
                    )
                },
            )
            .unwrap();
        let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
        let receipt = store
            .finish_manager_action(&claim, ManagerActionStateV2::Succeeded, "test_terminal")
            .unwrap();
        assert_eq!(receipt.operation_id, queued.operation_id);

        store.manager_v2_reconcile_notices(&config).unwrap();
        let first_pass: (i64, i64, i64) = store
            .conn
            .query_row(
                "SELECT
                   (SELECT count(*) FROM harness_manager_action_notice_queue
                     WHERE queued_at=?1 AND retired_at IS NOT NULL
                       AND reconciled_at IS NULL),
                   (SELECT count(*) FROM harness_manager_action_notice_queue
                     WHERE operation_id=?2 AND operation_row_version=?3
                       AND reconciled_at IS NULL AND retired_at IS NULL),
                   (SELECT count(*) FROM harness_manager_notices
                     WHERE kind='action_result' AND subject_id=?2
                       AND subject_version=?4)",
                params![
                    poison_queued_at,
                    receipt.operation_id.to_string(),
                    receipt.row_version,
                    receipt.row_version.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            first_pass,
            (MAX_NOTICE_RECONCILIATION_BATCH, 1, 0),
            "one bounded pass retires the invalid prefix and preserves the exact action obligation"
        );

        store.manager_v2_reconcile_notices(&config).unwrap();
        let recovered: (i64, i64, i64) = store
            .conn
            .query_row(
                "SELECT
                   (SELECT count(*) FROM harness_manager_action_notice_queue
                     WHERE queued_at=?1 AND retired_at IS NOT NULL
                       AND reconciled_at IS NULL),
                   (SELECT count(*) FROM harness_manager_action_notice_queue
                     WHERE operation_id=?2 AND operation_row_version=?3
                       AND reconciled_at IS NOT NULL AND retired_at IS NULL),
                   (SELECT count(*) FROM harness_manager_notices
                     WHERE kind='action_result' AND subject_id=?2
                       AND subject_version=?4)",
                params![
                    poison_queued_at,
                    receipt.operation_id.to_string(),
                    receipt.row_version,
                    receipt.row_version.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(recovered, (MAX_NOTICE_RECONCILIATION_BATCH, 1, 1));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn notice_candidate_queries_use_bounded_ordered_access_paths() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4().to_string();
        let manager = Uuid::new_v4().to_string();
        let epic = Uuid::new_v4().to_string();
        let request = Uuid::new_v4().to_string();
        let manager_inbox = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN
                 SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                      INDEXED BY harness_manager_notices_pending_direction_sequence
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND direction='to_manager' AND retired_at IS NULL AND settled_at IS NULL
                 ORDER BY sequence LIMIT ?4"
            ))
            .unwrap()
            .query_map(
                params![project, manager, 1, MAX_NOTICE_RETRIEVAL_SCAN],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            manager_inbox.iter().any(|detail| detail
                .contains("harness_manager_notices_pending_direction_sequence")),
            "manager inbox must start from its ordered live-scope index: {manager_inbox:?}"
        );
        assert!(
            manager_inbox
                .iter()
                .all(|detail| !detail.contains("TEMP B-TREE")),
            "manager inbox ordering must not sort retained history: {manager_inbox:?}"
        );

        let lead_inbox = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN
                 SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                      INDEXED BY harness_manager_notices_pending_epic_sequence
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND direction='to_lead' AND epic_id=?4
                   AND retired_at IS NULL AND settled_at IS NULL
                 ORDER BY sequence LIMIT ?5"
            ))
            .unwrap()
            .query_map(
                params![project, manager, 1, epic, MAX_NOTICE_RETRIEVAL_SCAN],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            lead_inbox
                .iter()
                .any(|detail| detail.contains("harness_manager_notices_pending_epic_sequence")),
            "lead inbox must start from its ordered live-Epic index: {lead_inbox:?}"
        );
        assert!(
            lead_inbox
                .iter()
                .all(|detail| !detail.contains("TEMP B-TREE")),
            "lead inbox ordering must not sort retained history: {lead_inbox:?}"
        );

        let deferred = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT candidate.job_id,candidate.epic_id
                 FROM harness_manager_notice_transport_candidates candidate
                      INDEXED BY harness_manager_notice_transport_candidate_page
                 WHERE candidate.project_id=?1 AND candidate.manager_session_id=?2
                   AND candidate.scope_version=?3
                   AND (candidate.first_sequence>?4
                        OR (candidate.first_sequence=?4 AND candidate.job_id>?5))
                 ORDER BY candidate.first_sequence,candidate.job_id LIMIT ?6",
            )
            .unwrap()
            .query_map(
                params![project, manager, 1, 0, "", MAX_NOTICE_RECONCILIATION_BATCH],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            deferred
                .iter()
                .any(|detail| detail.contains("harness_manager_notice_transport_candidate_page")),
            "deferred recovery must start from its one-row-per-job candidate index: {deferred:?}"
        );
        assert!(
            deferred
                .iter()
                .all(|detail| !detail.contains("TEMP B-TREE")),
            "deferred recovery must not group or sort retained history: {deferred:?}"
        );

        let request_lookup = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN
                 SELECT * FROM (
                    SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                         INDEXED BY harness_manager_notices_pending_subject_sequence
                    WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                      AND direction='to_manager' AND kind='message' AND subject_id=?4
                      AND retired_at IS NULL AND settled_at IS NULL
                    UNION ALL
                    SELECT {NOTICE_COLUMNS} FROM harness_manager_notices
                         INDEXED BY harness_manager_notices_pending_request_sequence
                    WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                      AND direction='to_manager' AND kind='message'
                      AND json_extract(state_json,'$.request_id')=?4 AND subject_id<>?4
                      AND retired_at IS NULL AND settled_at IS NULL
                 ) ORDER BY sequence LIMIT ?5"
            ))
            .unwrap()
            .query_map(
                params![project, manager, 1, request, MAX_NOTICE_RETRIEVAL_SCAN],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for index in [
            "harness_manager_notices_pending_subject_sequence",
            "harness_manager_notices_pending_request_sequence",
        ] {
            assert!(
                request_lookup.iter().any(|detail| detail.contains(index)),
                "request retrieval must use exact indexed branches: {request_lookup:?}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_reconciliation_retains_each_terminal_version_for_one_operation() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(
            &store,
            ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::LeadControl],
                ..Default::default()
            },
        );
        let policy_version = store
            .get_harness_manager_policy(config.project_id)
            .unwrap()
            .unwrap()
            .row_version;
        let queued = store
            .enqueue_manager_action(
                crate::store::manager_actions::ManagerActionOriginV2::Agent {
                    caller: config.manager_session_id,
                },
                AgentManagerControlRequestV2 {
                    ..AgentManagerControlRequestV2::new(
                        ManagerFenceV2 {
                            scope_version: config.row_version,
                            policy_version,
                        },
                        "terminal-version-transition".into(),
                        ManagerActionV2::PauseLead {
                            epic_id: lead.parent_id.unwrap(),
                            expected: store
                                .manager_action_lead_fence(lead.parent_id.unwrap())
                                .unwrap(),
                            reason: "exercise terminal receipt versions".into(),
                        },
                    )
                },
            )
            .unwrap();
        let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
        assert_eq!(claim.id(), queued.operation_id);
        let uncertain = store
            .finish_manager_action(
                &claim,
                ManagerActionStateV2::Uncertain,
                "execution_owner_lost_unconfirmed",
            )
            .unwrap();
        let operation = store
            .manager_action_operation(uncertain.operation_id)
            .unwrap()
            .unwrap();
        store
            .record_manager_action_notice(&config, &operation)
            .unwrap();

        let final_receipt = ManagerActionReceiptV2 {
            state: ManagerActionStateV2::Failed,
            row_version: uncertain.row_version + 1,
            outcome: Some("manager_successor_checked_settlement".into()),
            ..uncertain.clone()
        };
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations
                 SET state='failed',row_version=?2,outcome_json=?3,updated_at=?4
                 WHERE id=?1 AND state='uncertain'",
                params![
                    final_receipt.operation_id.to_string(),
                    final_receipt.row_version,
                    serde_json::to_string(&final_receipt).unwrap(),
                    now()
                ],
            )
            .unwrap();
        store.manager_v2_reconcile_notices(&config).unwrap();

        let mut statement = store
            .conn
            .prepare(
                "SELECT subject_version,json_extract(state_json,'$.state')
                 FROM harness_manager_notices
                 WHERE kind='action_result' AND subject_id=?1 ORDER BY sequence",
            )
            .unwrap();
        let versions = statement
            .query_map([final_receipt.operation_id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            versions,
            vec![
                (uncertain.row_version.to_string(), "uncertain".into()),
                (final_receipt.row_version.to_string(), "failed".into())
            ]
        );
        let queue_state: (i64, i64) = store
            .conn
            .query_row(
                "SELECT count(*),sum(reconciled_at IS NOT NULL)
                 FROM harness_manager_action_notice_queue WHERE operation_id=?1",
                [final_receipt.operation_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(queue_state, (2, 2));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_notice_construction_rolls_back_crash_boundaries_and_recovers_after_restart() {
        for fault in [
            ManagerActionNoticeFault::AfterWatch,
            ManagerActionNoticeFault::AfterNotice,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join(format!("action-notice-{fault:?}.db"));
            let store = Store::open_test_fixture(&database).unwrap();
            let (config, lead) = fixture(
                &store,
                ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities: vec![ManagerCapabilityV2::LeadControl],
                    ..Default::default()
                },
            );
            let policy_version = store
                .get_harness_manager_policy(config.project_id)
                .unwrap()
                .unwrap()
                .row_version;
            let queued = store
                .enqueue_manager_action(
                    crate::store::manager_actions::ManagerActionOriginV2::Agent {
                        caller: config.manager_session_id,
                    },
                    AgentManagerControlRequestV2 {
                        ..AgentManagerControlRequestV2::new(
                            ManagerFenceV2 {
                                scope_version: config.row_version,
                                policy_version,
                            },
                            format!("action-notice-{fault:?}"),
                            ManagerActionV2::PauseLead {
                                epic_id: lead.parent_id.unwrap(),
                                expected: store
                                    .manager_action_lead_fence(lead.parent_id.unwrap())
                                    .unwrap(),
                                reason: "exercise atomic action notice construction".into(),
                            },
                        )
                    },
                )
                .unwrap();
            let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
            let receipt = store
                .finish_manager_action(&claim, ManagerActionStateV2::Succeeded, "test_terminal")
                .unwrap();
            let (job_id, _, _) = store.manager_action_watch_identity(&config);
            manager_action_notice_fail_next(fault);
            assert!(
                store
                    .reconcile_manager_action_notice(queued.operation_id)
                    .unwrap_err()
                    .to_string()
                    .contains("injected manager action notice fault")
            );
            let rolled_back: (i64, i64, i64, i64) = store
                .conn
                .query_row(
                    "SELECT
                       (SELECT count(*) FROM scheduled_jobs WHERE id=?1),
                       (SELECT count(*) FROM harness_manager_watches WHERE job_id=?1),
                       (SELECT count(*) FROM harness_manager_notices
                          WHERE kind='action_result' AND subject_id=?2),
                       (SELECT count(*) FROM harness_manager_action_notice_queue
                          WHERE operation_id=?2 AND operation_row_version=?3
                            AND reconciled_at IS NULL AND retired_at IS NULL)",
                    params![
                        job_id.to_string(),
                        receipt.operation_id.to_string(),
                        receipt.row_version
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(rolled_back, (0, 0, 0, 1));
            drop(store);

            let reopened = Store::open(&database).unwrap();
            assert_eq!(
                reopened
                    .reconcile_manager_action_notice(queued.operation_id)
                    .unwrap(),
                Some(job_id)
            );
            let recovered: (i64, i64, i64, String) = reopened
                .conn
                .query_row(
                    "SELECT
                       (SELECT count(*) FROM scheduled_jobs WHERE id=?1),
                       (SELECT count(*) FROM harness_manager_watches
                          WHERE job_id=?1 AND route_kind='manager_action'),
                       (SELECT count(*) FROM harness_manager_notices
                          WHERE job_id=?1 AND kind='action_result' AND subject_id=?2
                            AND subject_version=?3),
                       (SELECT message FROM scheduled_jobs WHERE id=?1)",
                    params![
                        job_id.to_string(),
                        receipt.operation_id.to_string(),
                        receipt.row_version.to_string()
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!((recovered.0, recovered.1, recovered.2), (1, 1, 1));
            // A succeeded action receipt is routine (#2533): the rendered
            // transport counts it instead of listing it.
            assert!(recovered.3.contains("- 1 routine notices settled"));
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_notice_retry_adopts_an_exact_orphaned_scheduled_job() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let (job_id, _, _) = store.manager_action_watch_identity(&config);
        store
            .ensure_manager_action_watch(&config, "orphan-before-binding")
            .unwrap();
        store
            .conn
            .execute(
                "DELETE FROM harness_manager_watches WHERE job_id=?1",
                [job_id.to_string()],
            )
            .unwrap();
        let receipt = ManagerActionReceiptV2 {
            operation_id: Uuid::new_v4(),
            state: ManagerActionStateV2::Succeeded,
            action_kind: ManagerActionKindV2::PauseLead,
            target_type: ManagerActionTargetTypeV2::EpicLead,
            row_version: 3,
            target_session_id: Some(lead.id),
            outcome: Some("lead_committed".into()),
            result: Some(ManagerActionResultV2::LeadPaused),
            deduplicated: false,
            operator_result: None,
            sandbox_source: None,
            cancelled_wakes: None,
            outcome_detail: None,
        };
        let operation = action_operation(
            &config,
            ManagerActionV2::PauseLead {
                epic_id: lead.parent_id.unwrap(),
                expected: store
                    .manager_action_lead_fence(lead.parent_id.unwrap())
                    .unwrap(),
                reason: "recover the exact orphaned transport".into(),
            },
            Some(lead.id),
            receipt.clone(),
        );
        assert_eq!(
            store
                .record_manager_action_notice(&config, &operation)
                .unwrap(),
            Some(job_id)
        );
        let recovered: (i64, i64, String) = store
            .conn
            .query_row(
                "SELECT
                   (SELECT count(*) FROM scheduled_jobs WHERE id=?1),
                   (SELECT count(*) FROM harness_manager_watches
                      WHERE job_id=?1 AND route_kind='manager_action'),
                   (SELECT message FROM scheduled_jobs WHERE id=?1)",
                [job_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((recovered.0, recovered.1), (1, 1));
        assert!(recovered.2.contains("- 1 routine notices settled"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_reconciliation_recovers_an_old_missing_receipt_beyond_latest_window() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(
            &store,
            ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::LeadControl],
                ..Default::default()
            },
        );
        let policy_version = store
            .get_harness_manager_policy(config.project_id)
            .unwrap()
            .unwrap()
            .row_version;
        let expected = store
            .manager_action_lead_fence(lead.parent_id.unwrap())
            .unwrap();
        let mut receipts = Vec::new();
        for index in 0..=MAX_NOTICE_RECONCILIATION_BATCH {
            let queued = store
                .enqueue_manager_action(
                    crate::store::manager_actions::ManagerActionOriginV2::Agent {
                        caller: config.manager_session_id,
                    },
                    AgentManagerControlRequestV2 {
                        ..AgentManagerControlRequestV2::new(
                            ManagerFenceV2 {
                                scope_version: config.row_version,
                                policy_version,
                            },
                            format!("terminal-action-{index}"),
                            ManagerActionV2::PauseLead {
                                epic_id: lead.parent_id.unwrap(),
                                expected: expected.clone(),
                                reason: "exercise terminal notice reconciliation".into(),
                            },
                        )
                    },
                )
                .unwrap();
            let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
            assert_eq!(claim.id(), queued.operation_id);
            receipts.push(
                store
                    .finish_manager_action(&claim, ManagerActionStateV2::Succeeded, "test_terminal")
                    .unwrap(),
            );
        }
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations
                 SET updated_at='2000-01-01T00:00:00.000000000Z' WHERE id=?1",
                [receipts[0].operation_id.to_string()],
            )
            .unwrap();
        for receipt in &receipts[1..] {
            let operation = store
                .manager_action_operation(receipt.operation_id)
                .unwrap()
                .unwrap();
            store
                .record_manager_action_notice(&config, &operation)
                .unwrap();
        }
        let oldest_before: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='action_result' AND subject_id=?1",
                [receipts[0].operation_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(oldest_before, 0);

        store.manager_v2_reconcile_notices(&config).unwrap();

        let oldest_after: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='action_result' AND subject_id=?1
                   AND subject_version=?2",
                params![
                    receipts[0].operation_id.to_string(),
                    receipts[0].row_version.to_string()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(oldest_after, 1);
        let action_notices: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices WHERE kind='action_result'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(action_notices, MAX_NOTICE_RECONCILIATION_BATCH + 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn retrieving_message_notice_preserves_the_genuine_pending_request() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let receipt = store
            .manager_send(
                config.manager_session_id,
                &rsi_common::harness_manager::AgentManagerSendRequestV1 {
                    epic_id: lead.parent_id.unwrap(),
                    message: "Report the focused verification evidence".into(),
                    idempotency_key: "pending-mail".into(),
                    informational: false,
                },
            )
            .unwrap();
        let inbox = store.manager_inbox(lead.id, &Default::default()).unwrap();
        assert_eq!(inbox.messages.len(), 1);
        assert_eq!(inbox.messages[0].message_id, receipt.message_id);
        let notice = inbox
            .notices
            .iter()
            .find(|notice| notice.kind == "message")
            .unwrap();
        assert_eq!(notice.subject_id, receipt.message_id.to_string());
        assert_eq!(notice.state["message_sequence"], receipt.sequence);
        assert!(
            !store.manager_request_replied(receipt.message_id).unwrap(),
            "notice retrieval is not a reply"
        );
        assert_eq!(
            store
                .manager_progress_page(
                    config.manager_session_id,
                    &rsi_common::harness_manager::AgentManagerProgressRequestV1 {
                        fields: Default::default(),
                        project_id: None,
                        after_epic_id: None,
                        limit: None,
                    },
                )
                .unwrap()
                .recent_requests[0]
                .state,
            "pending_reply"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn request_filtered_notice_retrieval_uses_exact_message_exchange() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let request = store
            .manager_send(
                config.manager_session_id,
                &rsi_common::harness_manager::AgentManagerSendRequestV1 {
                    epic_id: lead.parent_id.unwrap(),
                    message: "Report the exact request evidence".into(),
                    idempotency_key: "filtered-request".into(),
                    informational: false,
                },
            )
            .unwrap();
        let lead_page = store
            .manager_inbox(
                lead.id,
                &rsi_common::harness_manager::AgentManagerInboxRequestV1 {
                    after_sequence: 0,
                    request_id: Some(request.message_id),
                    limit: 32,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(lead_page.notices.len(), 1);
        assert_eq!(
            lead_page.notices[0].subject_id,
            request.message_id.to_string()
        );

        let reply = store
            .manager_reply(
                lead.id,
                &rsi_common::harness_manager::AgentManagerReplyRequestV1 {
                    request_id: request.message_id,
                    message: "Exact evidence attached".into(),
                    idempotency_key: "filtered-reply".into(),
                    still_running: false,
                },
            )
            .unwrap();
        let manager_page = store
            .manager_inbox(
                config.manager_session_id,
                &rsi_common::harness_manager::AgentManagerInboxRequestV1 {
                    after_sequence: 0,
                    request_id: Some(request.message_id),
                    limit: 32,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(manager_page.notices.len(), 1);
        assert_eq!(
            manager_page.notices[0].subject_id,
            reply.message_id.to_string()
        );
        assert_eq!(
            manager_page.notices[0].state["request_id"],
            request.message_id.to_string()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn failed_and_interrupted_session_versions_are_distinct_and_restart_safe() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("manager-notices.db");
        let store = Store::open_test_fixture(&database).unwrap();
        let (config, lead) = fixture(&store, policy());
        for status in [SessionStatus::Failed, SessionStatus::Interrupted] {
            store.update_session_status(lead.id, status).unwrap();
            store.reconcile_harness_manager_watches().unwrap();
        }
        let before: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(before, 3);
        drop(store);

        let reopened = Store::open(&database).unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        let after_restart_recovery: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            after_restart_recovery >= before,
            "restart may add an exact recovery transition but cannot erase history"
        );
        reopened.manager_v2_reconcile_notices(&config).unwrap();
        let after: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            after, after_restart_recovery,
            "both restart producers reuse the recovered exact version"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn session_notices_coalesce_transcript_churn_and_repeated_refusal_across_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("semantic-notices.db");
        let store = Store::open_test_fixture(&database).unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .update_session_status(lead.id, SessionStatus::Failed)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET stop_reason='provider_error:codex:attempt-one' WHERE id=?1",
                [lead.id.to_string()],
            )
            .unwrap();
        let first = store.get_session(lead.id).unwrap().unwrap();
        store
            .record_manager_session_notice(&config, &first)
            .unwrap();
        let mut churn = first.clone();
        churn.updated_at += chrono::Duration::seconds(1);
        churn.stop_reason = Some("provider_error:codex:attempt-two".into());
        store
            .record_manager_session_notice(&config, &churn)
            .unwrap();
        let before: i64 = store.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE kind='session_state' AND subject_id=?1",
            [lead.id.to_string()], |row| row.get(0),
        ).unwrap();
        assert_eq!(before, 2); // Initial state plus one failure-class transition.
        let pending: i64 = store.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE kind='session_state'
             AND subject_id=?1 AND retired_at IS NULL AND settled_at IS NULL AND delivered_at IS NULL",
            [lead.id.to_string()], |row| row.get(0),
        ).unwrap();
        assert_eq!(pending, 1);
        drop(store);

        let reopened = Store::open(&database).unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        let recovered_count: i64 = reopened.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE kind='session_state' AND subject_id=?1",
            [lead.id.to_string()], |row| row.get(0),
        ).unwrap();
        assert!(recovered_count >= before);
        let recovered = reopened.get_session(lead.id).unwrap().unwrap();
        reopened
            .record_manager_session_notice(&config, &recovered)
            .unwrap();
        let after: i64 = reopened.conn.query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE kind='session_state' AND subject_id=?1",
            [lead.id.to_string()], |row| row.get(0),
        ).unwrap();
        assert_eq!(after, recovered_count);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn settled_session_failure_is_not_republished_by_reconciliation() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("settled-session-notices.db");
        let store = Store::open_test_fixture(&database).unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .update_session_status(lead.id, SessionStatus::Failed)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET stop_reason='provider_error:codex:first' WHERE id=?1",
                [lead.id.to_string()],
            )
            .unwrap();
        store.reconcile_harness_manager_watches().unwrap();
        let inbox = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        assert!(inbox.notices.iter().any(|notice| {
            notice.kind == "session_state"
                && notice.subject_id == lead.id.to_string()
                && notice.state["stop_reason"] == "provider_error:codex:first"
        }));
        let count = |store: &Store| -> i64 {
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM harness_manager_notices
                     WHERE kind='session_state' AND subject_id=?1",
                    [lead.id.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let settled_count = count(&store);
        drop(store);

        let reopened = Store::open(&database).unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        reopened.manager_v2_reconcile_notices(&config).unwrap();
        assert_eq!(count(&reopened), settled_count);
        assert!(
            reopened
                .manager_inbox(config.manager_session_id, &Default::default())
                .unwrap()
                .notices
                .is_empty()
        );

        reopened
            .conn
            .execute(
                "UPDATE sessions SET stop_reason='provider_error:anthropic:first' WHERE id=?1",
                [lead.id.to_string()],
            )
            .unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        assert_eq!(count(&reopened), settled_count + 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn oversized_question_projects_truthfully_without_rolling_back_other_project() {
        let store = Store::open_in_memory().unwrap();
        let (oversized_config, oversized_lead) = fixture(&store, policy());
        let (other_config, other_lead) = fixture(&store, policy());
        let question = PendingQuestion {
            questions: vec![QuestionItem {
                question: "q".repeat(70_000),
                header: "Oversized gate".into(),
                options: Vec::new(),
                multi_select: false,
            }],
        };
        store
            .update_session_pending_question_json(
                oversized_lead.id,
                Some(&serde_json::to_string(&question).unwrap()),
            )
            .unwrap();
        store
            .update_session_status(oversized_lead.id, SessionStatus::WaitingApproval)
            .unwrap();
        store
            .update_session_status(other_lead.id, SessionStatus::Failed)
            .unwrap();

        store.reconcile_harness_manager_watches().unwrap();

        let projection: String = store
            .conn
            .query_row(
                "SELECT json_extract(state_json,'$.question')
                 FROM harness_manager_notices
                 WHERE project_id=?1 AND scope_version=?2 AND kind='session_state'
                   AND subject_id=?3
                 ORDER BY sequence DESC LIMIT 1",
                params![
                    oversized_config.project_id.to_string(),
                    oversized_config.row_version,
                    oversized_lead.id.to_string()
                ],
                |row| row.get(0),
            )
            .unwrap();
        let projection: Value = serde_json::from_str(&projection).unwrap();
        assert_eq!(
            projection,
            json!({
                "state": "requires_session_view",
                "safe_error_class": "manager_question_requires_session_view",
                "question_count": 1,
                "serialized_bytes_at_least": MAX_NOTICE_QUESTION_BYTES + 1,
                "projection_limit_bytes": MAX_NOTICE_QUESTION_BYTES,
            })
        );
        assert!(serde_json::to_vec(&projection).unwrap().len() < 512);
        let other_recorded: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
                 WHERE project_id=?1 AND scope_version=?2 AND kind='session_state'
                   AND subject_id=?3 AND json_extract(state_json,'$.status')='Failed')",
                params![
                    other_config.project_id.to_string(),
                    other_config.row_version,
                    other_lead.id.to_string()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            other_recorded,
            "the second project's durable work commits independently"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn v2_ledger_notice_materialization_advances_in_fixed_cursor_pages() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        for index in 0..(MAX_NOTICE_RECORDS_PER_EPIC_PASS * 2 + 3) {
            store
                .manager_v2_record_changed(
                    &config,
                    "intent",
                    &format!("bulk-{index:03}"),
                    lead.parent_id,
                    &json!({"state":"active","index":index}),
                )
                .unwrap();
        }
        let expected = MAX_NOTICE_RECORDS_PER_EPIC_PASS * 2 + 3;
        let mut previous = 0;
        for _ in 0..4 {
            store.manager_v2_reconcile_notices(&config).unwrap();
            let count: i64 = store
                .conn
                .query_row(
                    "SELECT count(*) FROM harness_manager_notices
                     WHERE project_id=?1 AND scope_version=?2 AND kind='ledger_change'
                       AND subject_id LIKE 'intent:bulk-%'",
                    params![config.project_id.to_string(), config.row_version],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(count - previous <= MAX_NOTICE_RECORDS_PER_EPIC_PASS);
            previous = count;
            if count == expected {
                break;
            }
        }
        assert_eq!(previous, expected);
        let cursor_rows: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notice_reconcile_cursors
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND lane='v2_intent' AND owner_id=?4",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    lead.parent_id.unwrap().to_string()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor_rows, 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn scope_replacement_retires_old_notices_in_restart_safe_bounded_pages() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("manager-scope-retirement.db");
        let store = Store::open_test_fixture(&database).unwrap();
        let (config, lead) = fixture(&store, policy());
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?4,settled_at=?4
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND retired_at IS NULL AND settled_at IS NULL",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    settled
                ],
            )
            .unwrap();
        for index in 0..=MAX_NOTICE_RECONCILIATION_BATCH {
            insert_pending_test_notice(
                &store,
                &config,
                &lead,
                Uuid::new_v4(),
                &format!("old-scope-{index:04}"),
            );
        }

        let revoked = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: config.manager_session_id,
                    epic_ids: Some(Vec::new()),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        let first_page: (i64, i64) = store
            .conn
            .query_row(
                "SELECT sum(retired_at IS NOT NULL),sum(retired_at IS NULL)
                 FROM harness_manager_notices WHERE subject_id LIKE 'old-scope-%'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(first_page, (MAX_NOTICE_RECONCILIATION_BATCH, 1));
        let pending_owner: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notice_scope_retirements
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND completed_at IS NULL",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_owner, 1);
        drop(store);

        let reopened = Store::open(&database).unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        let retired_without_retrieval: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'old-scope-%' AND retired_at IS NOT NULL
                   AND retrieved_at IS NULL AND settled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            retired_without_retrieval,
            MAX_NOTICE_RECONCILIATION_BATCH + 1
        );
        let completed_owner: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notice_scope_retirements
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND completed_at IS NOT NULL",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(completed_owner, 1);

        let regranted = reopened
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: config.manager_session_id,
                    epic_ids: None,
                    group_ids: Vec::new(),
                    expected_row_version: revoked.row_version,
                },
            )
            .unwrap();
        assert!(regranted.epic_ids.contains(&lead.parent_id.unwrap()));
        let old_live: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE subject_id LIKE 'old-scope-%' AND retired_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_live, 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn scope_edit_retires_its_exact_owner_without_draining_older_owners() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let settled = now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_notices SET retrieved_at=?4,settled_at=?4
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND retired_at IS NULL AND settled_at IS NULL",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    settled
                ],
            )
            .unwrap();
        for index in 0..=MAX_NOTICE_RECONCILIATION_BATCH {
            insert_pending_test_notice(
                &store,
                &config,
                &lead,
                Uuid::new_v4(),
                &format!("exact-owner-{index:04}"),
            );
        }
        for index in 0..MAX_SCOPE_RETIREMENTS_PER_PASS {
            store
                .conn
                .execute(
                    "INSERT INTO harness_manager_notice_scope_retirements(
                        project_id,manager_session_id,scope_version,retired_at)
                     VALUES(?1,?2,1,?3)",
                    params![
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string(),
                        format!("2000-01-01T00:00:{index:02}.000000000Z")
                    ],
                )
                .unwrap();
        }

        store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: config.manager_session_id,
                    epic_ids: Some(Vec::new()),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();

        let exact_page: (i64, i64) = store
            .conn
            .query_row(
                "SELECT sum(retired_at IS NOT NULL),sum(retired_at IS NULL)
                 FROM harness_manager_notices WHERE subject_id LIKE 'exact-owner-%'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(exact_page, (MAX_NOTICE_RECONCILIATION_BATCH, 1));
        let older_mutations: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notice_scope_retirements
                 WHERE retired_at LIKE '2000-%' AND completed_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(older_mutations, 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn failed_action_notice_then_scope_change_retires_exact_queue_obligation() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("action-notice-scope-retirement.db");
        let store = Store::open_test_fixture(&database).unwrap();
        let (config, lead) = fixture(
            &store,
            ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::LeadControl],
                ..Default::default()
            },
        );
        let policy_version = store
            .get_harness_manager_policy(config.project_id)
            .unwrap()
            .unwrap()
            .row_version;
        let queued = store
            .enqueue_manager_action(
                crate::store::manager_actions::ManagerActionOriginV2::Agent {
                    caller: config.manager_session_id,
                },
                AgentManagerControlRequestV2 {
                    ..AgentManagerControlRequestV2::new(
                        ManagerFenceV2 {
                            scope_version: config.row_version,
                            policy_version,
                        },
                        "failed-notice-before-scope-change".into(),
                        ManagerActionV2::PauseLead {
                            epic_id: lead.parent_id.unwrap(),
                            expected: store
                                .manager_action_lead_fence(lead.parent_id.unwrap())
                                .unwrap(),
                            reason: "retain the exact old-scope receipt".into(),
                        },
                    )
                },
            )
            .unwrap();
        let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
        let receipt = store
            .finish_manager_action(&claim, ManagerActionStateV2::Succeeded, "test_terminal")
            .unwrap();
        manager_action_notice_fail_next(ManagerActionNoticeFault::AfterWatch);
        assert!(
            store
                .reconcile_manager_action_notice(queued.operation_id)
                .is_err()
        );
        store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: config.manager_session_id,
                    epic_ids: Some(Vec::new()),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        let retired: (i64, i64, i64) = store
            .conn
            .query_row(
                "SELECT reconciled_at IS NULL,retired_at IS NOT NULL,receipt_json=?3
                 FROM harness_manager_action_notice_queue
                 WHERE operation_id=?1 AND operation_row_version=?2",
                params![
                    receipt.operation_id.to_string(),
                    receipt.row_version,
                    serde_json::to_string(&receipt).unwrap()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(retired, (1, 1, 1));
        drop(store);

        let reopened = Store::open(&database).unwrap();
        reopened.reconcile_harness_manager_watches().unwrap();
        let still_retired: (i64, i64) = reopened
            .conn
            .query_row(
                "SELECT reconciled_at IS NULL,retired_at IS NOT NULL
                 FROM harness_manager_action_notice_queue
                 WHERE operation_id=?1 AND operation_row_version=?2",
                params![receipt.operation_id.to_string(), receipt.row_version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(still_retired, (1, 1));
        let materialized: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='action_result' AND subject_id=?1 AND subject_version=?2",
                params![
                    receipt.operation_id.to_string(),
                    receipt.row_version.to_string()
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(materialized, 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn action_finishing_after_scope_change_is_immediately_retired() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(
            &store,
            ManagerPolicyV2 {
                mode: ManagerOperatingModeV2::Execute,
                capabilities: vec![ManagerCapabilityV2::LeadControl],
                ..Default::default()
            },
        );
        let policy_version = store
            .get_harness_manager_policy(config.project_id)
            .unwrap()
            .unwrap()
            .row_version;
        let queued = store
            .enqueue_manager_action(
                crate::store::manager_actions::ManagerActionOriginV2::Agent {
                    caller: config.manager_session_id,
                },
                AgentManagerControlRequestV2 {
                    ..AgentManagerControlRequestV2::new(
                        ManagerFenceV2 {
                            scope_version: config.row_version,
                            policy_version,
                        },
                        "terminal-after-scope-change".into(),
                        ManagerActionV2::PauseLead {
                            epic_id: lead.parent_id.unwrap(),
                            expected: store
                                .manager_action_lead_fence(lead.parent_id.unwrap())
                                .unwrap(),
                            reason: "finish after the old owner drains".into(),
                        },
                    )
                },
            )
            .unwrap();
        let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
        store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: config.manager_session_id,
                    epic_ids: Some(Vec::new()),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        let receipt = store
            .finish_manager_action(&claim, ManagerActionStateV2::Revoked, "scope_changed")
            .unwrap();
        assert_eq!(receipt.operation_id, queued.operation_id);
        let state: (i64, i64) = store
            .conn
            .query_row(
                "SELECT reconciled_at IS NULL,retired_at IS NOT NULL
                 FROM harness_manager_action_notice_queue
                 WHERE operation_id=?1 AND operation_row_version=?2",
                params![receipt.operation_id.to_string(), receipt.row_version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (1, 1));
    }

    /// #2533: a topology node session going Completed (parked on its job) is
    /// covered by its execution's own notice; it is retained, never waking.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn topology_node_session_state_never_wakes_the_manager() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let mut node = lead.clone();
        node.topology_node_id = Some("implement".into());
        // A semantic state the fixture has not already settled.
        node.status = SessionStatus::Interrupted;
        node.updated_at += chrono::Duration::nanoseconds(1);
        let job = store
            .record_manager_session_notice(&config, &node)
            .unwrap()
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 1);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );

        // An ordinary lead reaching the same state still wakes.
        let mut ordinary = lead.clone();
        ordinary.status = SessionStatus::Failed;
        ordinary.updated_at += chrono::Duration::nanoseconds(2);
        store
            .record_manager_session_notice(&config, &ordinary)
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    }

    /// #2533: a wake that fires names the notices that justify it and
    /// summarizes the coalesced ledger rows as one count line.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn wake_text_summarizes_coalesced_ledger_notices_as_a_count() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let open = json!({"title":"review","stages":[{"stage":"review","state":"unknown"}]});
        let mut job = None;
        for n in 0..22 {
            let key = format!("topology:{}:post_review{n}", Uuid::new_v4());
            let record = store
                .manager_v2_put_record(&config, "work", &key, Some(epic), 0, &open)
                .unwrap();
            store
                .manager_v2_event(&config, Some(lead.id), "work", &key, 1, &open)
                .unwrap();
            job = store
                .record_manager_ledger_notice(&config, &lead, &record)
                .unwrap();
        }
        let job = job.unwrap();
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        store
            .manager_v2_record_changed(
                &config,
                "intent",
                "blocked-one",
                Some(epic),
                &json!({"state":"blocked","reason":"work_plan_required"}),
            )
            .unwrap();
        let record = store
            .manager_v2_record(&config, "intent", "blocked-one")
            .unwrap()
            .unwrap();
        store
            .record_manager_ledger_notice(&config, &lead, &record)
            .unwrap();
        let message = store.get_scheduled_job(&job).unwrap().unwrap().message;
        assert!(message.contains("ledger_change subject=intent:blocked-one"));
        assert!(
            message.contains("- 22 routine notices settled"),
            "{message}"
        );
        assert!(!message.contains("subject=work:topology"), "{message}");
        assert!(!message.contains("additional notices remain"), "{message}");
    }

    /// #2620: the daemon's own integration or retirement of a topology review
    /// Work row is a routine notice; an ordinary Work row's integration by the
    /// same (daemon) actor still wakes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn topology_work_row_integration_and_retirement_never_wake_the_manager() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let open = json!({"title":"review","stages":[{"stage":"review","state":"unknown"}]});
        let integrated = json!({"title":"review","stages":[{"stage":"review","state":"unknown"}],
            "acceptance":{"accepted":true},
            "integration":{"source_commit":"a","target_commit":"b"}});
        let notice = |key: &str, payload: &Value, expected: i64, daemon: bool| {
            let record = store
                .manager_v2_put_record(&config, "work", key, Some(epic), expected, payload)
                .unwrap();
            store
                .manager_v2_event(
                    &config,
                    (!daemon).then_some(lead.id),
                    "work",
                    key,
                    record.row_version,
                    payload,
                )
                .unwrap();
            (
                record.row_version,
                store
                    .record_manager_ledger_notice(&config, &lead, &record)
                    .unwrap()
                    .unwrap(),
            )
        };
        let topology = format!("topology:{}:post_review", Uuid::new_v4());
        let (version, job) = notice(&topology, &open, 0, true);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        // The executor integrates the row (no actor session).
        let (version, _) = notice(&topology, &integrated, version, true);
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 2);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        // The executor retires another row (archived, version bumped).
        let retired = format!("topology:{}:review", Uuid::new_v4());
        let (_, _) = notice(&retired, &open, 0, true);
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_work_facts
                    SET archived=1,row_version=row_version+1
                  WHERE kind='work' AND record_key=?1",
                params![retired],
            )
            .unwrap();
        let record = store
            .manager_v2_record(&config, "work", &retired)
            .unwrap()
            .unwrap();
        assert!(record.archived);
        store
            .record_manager_ledger_notice(&config, &lead, &record)
            .unwrap();
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 4);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        let _ = version;

        // An ordinary Work row integrated by the daemon still wakes.
        notice("ordinary", &integrated, 0, true);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    }

    /// #2620: an intent bump that keeps a `complete` Epic `complete` is a
    /// routine notice; a change of state still wakes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn complete_to_complete_intent_bump_is_routine_but_a_state_change_wakes() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let complete = |version: i64, integrated: bool| {
            json!({"state":"complete","reason":"declared_work_satisfied",
                "work_versions":[{"key":"w","version":version,"integrated":integrated}]})
        };
        let job = put_intent(&store, &config, &lead, complete(1, false));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        for version in 2..6 {
            put_intent(&store, &config, &lead, complete(version, true));
        }
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 5);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        put_intent(
            &store,
            &config,
            &lead,
            json!({"state":"blocked","reason":"pending_operator_decision"}),
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 2);
    }

    /// #1318: an unchanged persisted manager pause does not re-notify as the
    /// volatile fields move; a changed acting field (lead, unfinished work,
    /// overdue requests, state) still wakes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn unchanged_manager_paused_intent_does_not_renotify_but_acting_changes_do_1318() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let paused = |version: i64, unfinished: u64, overdue: &[&str]| {
            json!({"state":"manager_paused","reason":"persisted_manager_pause",
                "manager_paused":true,"mode":"execute","lead_session_id":lead.id,
                "unfinished_count":unfinished,
                "overdue_requests":overdue.iter().map(|id| json!({"request_id":id})).collect::<Vec<_>>(),
                "manager_pause_version":version,
                "historical_uncertainties":[],
                "work_versions":[{"key":"w","version":version,"integrated":false}]})
        };
        let job = put_intent(&store, &config, &lead, paused(3, 2, &[]));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        for version in 4..9 {
            put_intent(&store, &config, &lead, paused(version, 2, &[]));
        }
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 6);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        // Unfinished work changed: the manager acts on it.
        put_intent(&store, &config, &lead, paused(9, 1, &[]));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 2);
        // A new overdue request changes what the manager must do.
        put_intent(&store, &config, &lead, paused(10, 1, &["r1"]));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 3);
        // A changed lead.
        let mut other_lead = paused(11, 1, &["r1"]);
        other_lead["lead_session_id"] = json!(Uuid::new_v4());
        put_intent(&store, &config, &lead, other_lead);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 4);
    }

    /// #7215: the observed re-record of a long-completed lead's persisted
    /// pause (hub PM, intent c8ecb460, versions 20 and 21: same state and
    /// reason, only `work_count` and the work rows moved, the pause record
    /// nested under `manager_pause`) wakes nobody. The notice is recorded
    /// coalesced and stays readable in the inbox.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn observed_manager_pause_re_record_wakes_nobody_7215() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let paused = |work_count: u64| {
            json!({"state":"manager_paused","reason":"persisted_manager_pause",
                "manager_paused":true,"mode":"execute","lead_session_id":lead.id,
                "epic_id":lead.parent_id,
                "unfinished_count":6,"work_count":work_count,"policy_version":117,
                "overdue_requests":[],
                "manager_pause_version":1,
                "manager_pause":{"paused":true,"cleared_by":null,
                    "lead_session_id":lead.id,"reason":"operator directive"},
                "historical_uncertainties":[],"historical_uncertainties_limit":16,
                "next_action":"Explicitly resume, retry or replace the lead.",
                "work_versions":[{"key":"w","version":4,"integrated":false}]})
        };
        let job = put_intent(&store, &config, &lead, paused(43));
        let first_wakes = store.manager_notice_undelivered_wake_count(job).unwrap();
        for work_count in [42, 41, 40] {
            put_intent(&store, &config, &lead, paused(work_count));
        }
        assert_eq!(
            store.manager_notice_undelivered_wake_count(job).unwrap(),
            first_wakes
        );
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 4);
        let coalesced: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE job_id=?1 AND json_extract(state_json,'$.coalesced')=1",
                [job.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            coalesced >= 3,
            "the three re-records are coalesced: {coalesced}"
        );
    }

    /// #2533: an intent bump whose only delta is the volatile worker list or a
    /// work row version is coalesced; a real change still wakes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn intent_bump_with_only_volatile_fields_changed_is_coalesced() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let epic = lead.parent_id.unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let mut job = None;
        let mut put = |payload: Value| {
            store
                .manager_v2_record_changed(&config, "intent", "epic", Some(epic), &payload)
                .unwrap();
            let record = store
                .manager_v2_record(&config, "intent", "epic")
                .unwrap()
                .unwrap();
            store
                .manager_v2_event(
                    &config,
                    Some(lead.id),
                    "intent",
                    "epic",
                    record.row_version,
                    &payload,
                )
                .unwrap();
            job = store
                .record_manager_ledger_notice(&config, &lead, &record)
                .unwrap();
            job.unwrap()
        };
        let base = |active: &str, version: i64| {
            json!({"state":"blocked","reason":"pending_operator_decision",
                "active_session_ids":[active],
                "work_versions":[{"key":"w","version":version,"integrated":false}]})
        };
        let job = put(base("a", 1));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        put(base("b", 2));
        put(base("c", 3));
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 3);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        let mut real = base("c", 3);
        real["work_versions"][0]["integrated"] = json!(true);
        put(real);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 2);
    }

    /// Records one intent version for the debounce tests and returns the
    /// manager transport job.
    fn put_intent(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        payload: Value,
    ) -> Uuid {
        let epic = lead.parent_id.unwrap();
        store
            .manager_v2_record_changed(config, "intent", "epic", Some(epic), &payload)
            .unwrap();
        let record = store
            .manager_v2_record(config, "intent", "epic")
            .unwrap()
            .unwrap();
        store
            .manager_v2_event(
                config,
                Some(lead.id),
                "intent",
                "epic",
                record.row_version,
                &payload,
            )
            .unwrap();
        store
            .record_manager_ledger_notice(config, lead, &record)
            .unwrap()
            .unwrap()
    }

    /// New blocked-intent notices recorded on this thread get this debounce
    /// (seconds; negative: already over).
    fn set_debounce(secs: Option<i64>) {
        INTENT_DEBOUNCE_OVERRIDE.with(|slot| slot.set(secs));
    }

    /// #2577: topology node turnover flips the Epic intent worker <-> blocked.
    /// Node A ends (blocked), node B starts (worker) within the debounce: no
    /// manager wake, before or after the window ends.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn intent_turnover_flap_within_debounce_never_wakes_the_manager() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let blocked = |version: i64| {
            json!({"state":"blocked","reason":"authoritative_lead_required",
                "unfinished_count":23,"active_session_ids":[],
                "work_versions":[{"key":"w","version":version,"integrated":false}]})
        };
        let worker = json!({"state":"worker","unfinished_count":23,
            "active_session_ids":["d55528f8"],
            "work_versions":[{"key":"w","version":1,"integrated":false}]});
        let job = put_intent(&store, &config, &lead, blocked(1));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );
        put_intent(&store, &config, &lead, worker);
        put_intent(&store, &config, &lead, blocked(2));
        let second_worker_payload = || {
            json!({"state":"worker","unfinished_count":23,"mode":"execute",
                "active_session_ids":["e1"],
                "work_versions":[{"key":"w","version":2,"integrated":false}]})
        };
        put_intent(&store, &config, &lead, second_worker_payload());
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        // A block whose window already ended is still superseded by `worker`.
        set_debounce(Some(-5));
        put_intent(&store, &config, &lead, blocked(3));
        put_intent(&store, &config, &lead, {
            let mut w = second_worker_payload();
            w["active_session_ids"] = json!(["f2"]);
            w
        });
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert_eq!(
            store.manager_watch_delivery_state(job).unwrap(),
            Some(false)
        );
    }

    fn stale_lead_payload(lead: &str, reason: &str, version: i64) -> Value {
        json!({"state":"stale_lead","reason":reason,"lead_session_id":lead,
            "lead_last_activity_at":"2026-09-28T00:00:00+00:00",
            "seat_appointed_at":"2026-10-01T00:00:00+00:00",
            "unfinished_count":4,"overdue_requests":[],
            "work_versions":[{"key":"w","version":version,"integrated":false}]})
    }

    fn worker_payload(active: &str, version: i64) -> Value {
        json!({"state":"worker","unfinished_count":4,"active_session_ids":[active],
            "work_versions":[{"key":"w","version":version,"integrated":false}]})
    }

    fn refusal_payload(reason: &str, version: i64) -> Value {
        json!({"state":"blocked","reason":reason,"unfinished_count":4,
            "overdue_requests":[],"active_session_ids":[],
            "work_versions":[{"key":"w","version":version,"integrated":false}]})
    }

    const DIRTY: &str = "manager_v2_source_dirty";
    const CREATION_LIMIT: &str = "manager_v2_creation_limit";
    const NO_LAUNCH: &str = "manager_v2_no_admitted_launch_choice";
    const RECOVERY_BUDGET_EXHAUSTED: &str = "manager_v2_intent_recovery_budget_exhausted";

    fn deliver_watch(store: &Store, job: Uuid) {
        let (_, capture) = store.capture_watch_fire(job).unwrap().unwrap();
        let fired_at = Utc::now();
        assert!(
            store
                .settle_watch_fire(&capture, job, Some(&fired_at), Some(&fired_at), true)
                .unwrap()
        );
    }

    fn put_and_hand_over(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        payload: Value,
    ) -> i64 {
        let job = put_intent(store, config, lead, payload);
        let wakes = store.manager_notice_undelivered_wake_count(job).unwrap();
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        wakes
    }

    fn put_deliver_and_read(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        payload: Value,
    ) -> i64 {
        let job = put_intent(store, config, lead, payload);
        let wakes = store.manager_notice_undelivered_wake_count(job).unwrap();
        if wakes > 0 {
            deliver_watch(store, job);
        }
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        wakes
    }

    fn notice_lifecycle(
        store: &Store,
        config: &HarnessManagerConfigV1,
        version: &str,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        store
            .conn
            .query_row(
                "SELECT delivered_at,retrieved_at,settled_at,retired_at
                 FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version=?1
                   AND project_id=?2 AND manager_session_id=?3 AND scope_version=?4",
                params![
                    version,
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    fn replace_epic_lead(store: &Store, previous: &Session) -> Session {
        let mut next = previous.clone();
        next.id = Uuid::new_v4();
        store.insert_session(&next).unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET lead_session_id=?2 WHERE id=?1",
                params![previous.parent_id.unwrap().to_string(), next.id.to_string()],
            )
            .unwrap();
        next
    }

    fn new_manager_scope(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
    ) -> HarnessManagerConfigV1 {
        let mut replacement = store
            .get_session(config.manager_session_id)
            .unwrap()
            .unwrap();
        replacement.id = Uuid::new_v4();
        store.insert_session(&replacement).unwrap();
        let next = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    group_ids: Vec::new(),
                    project_id: config.project_id,
                    session_id: replacement.id,
                    epic_ids: Some(vec![lead.parent_id.unwrap()]),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        let policy_version = store
            .get_harness_manager_policy(next.project_id)
            .unwrap()
            .map_or(0, |existing| existing.row_version);
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: next.project_id,
                expected_scope_version: next.row_version,
                expected_policy_version: policy_version,
                idempotency_key: format!("scope-policy-{}", next.row_version),
                policy: policy(),
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at=?2 WHERE id=?1",
                params![lead.id.to_string(), Utc::now().to_rfc3339()],
            )
            .unwrap();
        store
            .manager_inbox(next.manager_session_id, &Default::default())
            .unwrap();
        next
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn alternating_recovery_refusals_wake_once_per_distinct_refusal_1287() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        let wakes: Vec<i64> = [
            DIRTY,
            CREATION_LIMIT,
            DIRTY,
            CREATION_LIMIT,
            NO_LAUNCH,
            DIRTY,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, reason)| {
            let payload = refusal_payload(reason, index as i64 + 1);
            put_and_hand_over(&store, &config, &lead, payload)
        })
        .collect();
        set_debounce(None);
        assert_eq!(wakes, vec![1, 1, 0, 0, 1, 0]);
        let intents = notices_of(&store, "intent");
        assert_eq!(intents.len(), 6, "every refusal stays readable");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn alternating_refusals_with_real_wake_delivery_wake_once_per_refusal_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        let wakes: Vec<i64> = [
            DIRTY,
            CREATION_LIMIT,
            DIRTY,
            CREATION_LIMIT,
            NO_LAUNCH,
            DIRTY,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, reason)| {
            let mut payload = refusal_payload(reason, index as i64 + 1);
            payload["lead_session_id"] = json!(lead.id);
            put_deliver_and_read(&store, &config, &lead, payload)
        })
        .collect();
        set_debounce(None);
        assert_eq!(wakes, vec![1, 1, 0, 0, 1, 0]);
        let (delivered, retrieved, settled, retired) = notice_lifecycle(&store, &config, "1");
        assert!(delivered.is_some());
        assert!(retrieved.is_some());
        assert_eq!(retrieved, settled);
        assert_ne!(delivered, retrieved);
        assert!(retired.is_none());
        let intents = notices_of(&store, "intent");
        assert_eq!(intents.len(), 6, "every refusal stays readable");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn ack_only_settle_notice_ids_does_not_silence_blocked_refusal_repeat_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();

        set_debounce(Some(-5));
        let mut a1 = refusal_payload(DIRTY, 1);
        a1["lead_session_id"] = json!(lead.id);
        let job = put_intent(&store, &config, &lead, a1);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        deliver_watch(&store, job);

        let (notice_id, notice_seq): (String, i64) = store
            .conn
            .query_row(
                "SELECT id,sequence FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version='1'
                   AND project_id=?1 AND manager_session_id=?2 AND scope_version=?3",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let notice_uuid = Uuid::parse_str(&notice_id).unwrap();
        let settled = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    settle_notice_ids: vec![notice_uuid],
                    after_notice_sequence: notice_seq,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(settled.settled_notice_ids, vec![notice_uuid]);
        assert!(settled.notices.is_empty());
        let (delivered, retrieved, settled_at, retired) = notice_lifecycle(&store, &config, "1");
        assert!(delivered.is_some());
        assert!(retrieved.is_some());
        assert_eq!(retrieved, settled_at);
        assert_ne!(delivered, retrieved);
        assert!(retired.is_none());

        set_debounce(Some(120));
        let mut b2 = refusal_payload(CREATION_LIMIT, 2);
        b2["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, b2);
        let mut a3 = refusal_payload(DIRTY, 3);
        a3["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, a3);
        set_debounce(None);

        let state_json: String = store
            .conn
            .query_row(
                "SELECT state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version='3'
                   AND project_id=?1 AND manager_session_id=?2 AND scope_version=?3",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                ],
                |row| row.get(0),
            )
            .unwrap();
        let state: Value = serde_json::from_str(&state_json).unwrap();
        assert!(state.get("coalesced").is_none(), "{state}");
        assert!(state.get("debounce_until_unix").is_some(), "{state}");
        let armed = store.get_scheduled_job(&job).unwrap().unwrap();
        assert!(
            armed.enabled,
            "ack-only A must leave later A armed for wake"
        );

        let fetched = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    read_notice_ids: vec![notice_uuid],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(fetched.notices.len(), 1);
        assert_eq!(fetched.notices[0].notice_id, notice_uuid);

        set_debounce(Some(-5));
        let mut b4 = refusal_payload(CREATION_LIMIT, 4);
        b4["lead_session_id"] = json!(lead.id);
        put_deliver_and_read(&store, &config, &lead, b4);
        let mut a5 = refusal_payload(DIRTY, 5);
        a5["lead_session_id"] = json!(lead.id);
        let wakes_after_read = put_deliver_and_read(&store, &config, &lead, a5);
        set_debounce(None);
        assert_eq!(wakes_after_read, 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn filtered_inbox_preserves_pending_superseded_refusal_wake_9173() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();

        set_debounce(Some(-5));
        let mut first = refusal_payload(DIRTY, 1);
        first["lead_session_id"] = json!(lead.id);
        let job = put_intent(&store, &config, &lead, first);
        let mut second = refusal_payload(DIRTY, 2);
        second["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, second);
        set_debounce(None);
        let coalesced: bool = store
            .conn
            .query_row(
                "SELECT json_extract(state_json,'$.coalesced') FROM harness_manager_notices
             WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
               AND kind='ledger_change' AND subject_id='intent:epic' AND subject_version='2'",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert!(coalesced);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);

        let filtered = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    notice_kind: Some("action_result".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(filtered.notices.is_empty());
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert!(store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        assert_eq!(
            notice_lifecycle(&store, &config, "1"),
            (None, None, None, None)
        );

        let unfiltered = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        assert_eq!(unfiltered.notices.len(), 1);
        assert_eq!(unfiltered.notices[0].subject_version, "2");
        assert!(notice_lifecycle(&store, &config, "1").3.is_some());
        assert!(notice_lifecycle(&store, &config, "2").1.is_some());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn cursor_and_request_id_inbox_reads_keep_pending_refusal_wake_9265() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();

        set_debounce(Some(-5));
        let mut first = refusal_payload(DIRTY, 1);
        first["lead_session_id"] = json!(lead.id);
        let job = put_intent(&store, &config, &lead, first);
        let mut second = refusal_payload(DIRTY, 2);
        second["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, second);
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        let successor_sequence: i64 = store
            .conn
            .query_row(
                "SELECT sequence FROM harness_manager_notices
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND kind='ledger_change' AND subject_id='intent:epic' AND subject_version='2'",
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .unwrap();

        let past_successor = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    after_notice_sequence: successor_sequence,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(past_successor.notices.is_empty());
        let by_request = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    request_id: Some(Uuid::new_v4()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(by_request.notices.is_empty());
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert!(store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        assert_eq!(
            notice_lifecycle(&store, &config, "1"),
            (None, None, None, None)
        );

        let unfiltered = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        assert_eq!(unfiltered.notices.len(), 1);
        assert_eq!(unfiltered.notices[0].subject_version, "2");
        assert!(notice_lifecycle(&store, &config, "1").3.is_some());
        assert!(notice_lifecycle(&store, &config, "2").1.is_some());
    }

    fn insert_pending_intent_notice(
        store: &Store,
        config: &HarnessManagerConfigV1,
        lead: &Session,
        subject: &str,
        version: i64,
    ) {
        let (job_id, _, _, _) = store.manager_watch_identity(config, lead, true).unwrap();
        let stamp = now();
        let state = json!({
            "record_kind": "intent",
            "record_key": subject,
            "row_version": version,
            "payload": {"state": "worker"},
        });
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'ledger_change',
                        ?8,?9,?10,?11,?11)",
                params![
                    Uuid::new_v4().to_string(),
                    job_id.to_string(),
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    lead.parent_id.unwrap().to_string(),
                    lead.id.to_string(),
                    format!("intent:{subject}"),
                    version.to_string(),
                    serde_json::to_string(&state).unwrap(),
                    stamp,
                ],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn page_limit_defers_retiring_pending_refusal_until_successor_is_shown_9265() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        insert_pending_intent_notice(&store, &config, &lead, "unrelated", 1);

        set_debounce(Some(-5));
        let mut first = refusal_payload(DIRTY, 1);
        first["lead_session_id"] = json!(lead.id);
        let job = put_intent(&store, &config, &lead, first);
        let mut second = refusal_payload(DIRTY, 2);
        second["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, second);
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);

        let page = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    limit: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(page.notices.len(), 1);
        assert_eq!(page.notices[0].subject_id, "intent:unrelated");
        assert!(page.more_notices);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert!(store.get_scheduled_job(&job).unwrap().unwrap().enabled);
        assert_eq!(
            notice_lifecycle(&store, &config, "1"),
            (None, None, None, None)
        );
        assert_eq!(
            notice_lifecycle(&store, &config, "2"),
            (None, None, None, None)
        );

        let next = store
            .manager_inbox(
                config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    limit: 1,
                    after_notice_sequence: page.next_after_notice_sequence.unwrap(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(next.notices.len(), 1);
        assert_eq!(next.notices[0].subject_version, "2");
        assert!(notice_lifecycle(&store, &config, "1").3.is_some());
        assert!(notice_lifecycle(&store, &config, "2").1.is_some());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paged_cleanup_never_resurfaces_a_version_older_than_a_shown_one_9265() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        insert_pending_intent_notice(&store, &config, &lead, "unrelated", 1);
        for version in 1..=514 {
            insert_pending_intent_notice(&store, &config, &lead, "epic", version);
        }

        let mut shown = Vec::new();
        let mut cursor = 0;
        for _ in 0..40 {
            let page = store
                .manager_inbox(
                    config.manager_session_id,
                    &AgentManagerInboxRequestV1 {
                        limit: 1,
                        after_notice_sequence: cursor,
                        ..Default::default()
                    },
                )
                .unwrap();
            shown.extend(
                page.notices
                    .iter()
                    .map(|notice| (notice.subject_id.clone(), notice.subject_version.clone())),
            );
            match page.next_after_notice_sequence {
                Some(next) if page.more_notices => cursor = next,
                _ => break,
            }
        }
        let fresh = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        shown.extend(
            fresh
                .notices
                .iter()
                .map(|notice| (notice.subject_id.clone(), notice.subject_version.clone())),
        );
        let epic_versions: Vec<_> = shown
            .iter()
            .filter(|(subject, _)| subject == "intent:epic")
            .map(|(_, version)| version.as_str())
            .collect();
        assert_eq!(epic_versions, vec!["514"], "{shown:?}");
        assert!(pending_intent_versions(&store, &config).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn unread_debouncing_adjacent_refusal_bookkeeping_preserves_pending_wake_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();

        set_debounce(Some(120));
        let mut a1 = refusal_payload(DIRTY, 1);
        a1["lead_session_id"] = json!(lead.id);
        let job = put_intent(&store, &config, &lead, a1);
        let mut a2 = refusal_payload(DIRTY, 2);
        a2["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, a2);
        let mut a3 = refusal_payload(DIRTY, 3);
        a3["lead_session_id"] = json!(lead.id);
        put_intent(&store, &config, &lead, a3);
        set_debounce(None);

        let state_of = |version: &str| -> Value {
            let raw: String = store
                .conn
                .query_row(
                    "SELECT state_json FROM harness_manager_notices
                     WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version=?1
                       AND project_id=?2 AND manager_session_id=?3 AND scope_version=?4",
                    params![
                        version,
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                    ],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        assert!(state_of("1").get("debounce_until_unix").is_some());
        assert_eq!(state_of("2")["coalesced"], json!(true));
        assert_eq!(state_of("3")["coalesced"], json!(true));
        assert!(
            store.get_scheduled_job(&job).unwrap().unwrap().enabled,
            "coalesced volatile bump must keep debouncing notice armed"
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);

        let worker_job = put_intent(&store, &config, &lead, worker_payload("w1", 4));
        assert_eq!(worker_job, job);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        assert!(
            !store.get_scheduled_job(&job).unwrap().unwrap().enabled,
            "non-coalesced worker supersedes debouncing notice"
        );

        let ready_store = Store::open_in_memory().unwrap();
        let (ready_config, ready_lead) = fixture(&ready_store, policy());
        ready_store
            .manager_inbox(ready_config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        let mut r1 = refusal_payload(DIRTY, 1);
        r1["lead_session_id"] = json!(ready_lead.id);
        let ready_job = put_intent(&ready_store, &ready_config, &ready_lead, r1);
        let mut r2 = refusal_payload(DIRTY, 2);
        r2["lead_session_id"] = json!(ready_lead.id);
        put_intent(&ready_store, &ready_config, &ready_lead, r2);
        set_debounce(None);
        assert_eq!(
            ready_store
                .manager_notice_undelivered_wake_count(ready_job)
                .unwrap(),
            1,
            "coalesced volatile bump must not make unread blocked notice routine"
        );
        assert_eq!(
            ready_store.manager_watch_delivery_state(ready_job).unwrap(),
            Some(true)
        );

        deliver_watch(&ready_store, ready_job);
        let (id1, seq1): (String, i64) = ready_store
            .conn
            .query_row(
                "SELECT id,sequence FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version='1'
                   AND project_id=?1 AND manager_session_id=?2 AND scope_version=?3",
                params![
                    ready_config.project_id.to_string(),
                    ready_config.manager_session_id.to_string(),
                    ready_config.row_version,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        ready_store
            .manager_inbox(
                ready_config.manager_session_id,
                &AgentManagerInboxRequestV1 {
                    settle_notice_ids: vec![Uuid::parse_str(&id1).unwrap()],
                    after_notice_sequence: seq1 + 10,
                    ..Default::default()
                },
            )
            .unwrap();
        set_debounce(Some(-5));
        let mut r3 = refusal_payload(DIRTY, 3);
        r3["lead_session_id"] = json!(ready_lead.id);
        put_intent(&ready_store, &ready_config, &ready_lead, r3);
        set_debounce(None);
        assert_eq!(
            ready_store
                .manager_notice_undelivered_wake_count(ready_job)
                .unwrap(),
            1,
            "adjacent volatile bump after ack-only settle must still wake"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn earlier_scope_receipt_does_not_silence_new_scope_blocked_run_9151() {
        let store = Store::open_in_memory().unwrap();
        let (scope1, lead) = fixture(&store, policy());
        store
            .manager_inbox(scope1.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        assert_eq!(
            put_deliver_and_read(&store, &scope1, &lead, refusal_payload(DIRTY, 1)),
            1
        );

        let scope2 = new_manager_scope(&store, &scope1, &lead);
        set_debounce(Some(120));
        put_intent(&store, &scope2, &lead, refusal_payload(DIRTY, 1));
        put_intent(&store, &scope2, &lead, refusal_payload(CREATION_LIMIT, 2));
        let job_debounced = put_intent(&store, &scope2, &lead, refusal_payload(DIRTY, 3));
        let state_json: String = store
            .conn
            .query_row(
                "SELECT state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id='intent:epic' AND subject_version='3'
                   AND project_id=?1 AND manager_session_id=?2 AND scope_version=?3",
                params![
                    scope2.project_id.to_string(),
                    scope2.manager_session_id.to_string(),
                    scope2.row_version,
                ],
                |row| row.get(0),
            )
            .unwrap();
        let state: Value = serde_json::from_str(&state_json).unwrap();
        assert!(state.get("coalesced").is_none(), "{state}");
        assert!(state.get("debounce_until_unix").is_some(), "{state}");
        let armed = store.get_scheduled_job(&job_debounced).unwrap().unwrap();
        assert!(armed.enabled, "new scope must stay armed for wake");

        let store_ready = Store::open_in_memory().unwrap();
        let (prior_scope, prior_lead) = fixture(&store_ready, policy());
        store_ready
            .manager_inbox(prior_scope.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        assert_eq!(
            put_deliver_and_read(
                &store_ready,
                &prior_scope,
                &prior_lead,
                refusal_payload(DIRTY, 1),
            ),
            1
        );
        let fresh_scope = new_manager_scope(&store_ready, &prior_scope, &prior_lead);
        set_debounce(Some(120));
        put_intent(
            &store_ready,
            &fresh_scope,
            &prior_lead,
            refusal_payload(DIRTY, 1),
        );
        put_intent(
            &store_ready,
            &fresh_scope,
            &prior_lead,
            refusal_payload(CREATION_LIMIT, 2),
        );
        set_debounce(Some(-5));
        let job_ready = put_intent(
            &store_ready,
            &fresh_scope,
            &prior_lead,
            refusal_payload(DIRTY, 3),
        );
        set_debounce(None);
        assert_eq!(
            store_ready
                .manager_notice_undelivered_wake_count(job_ready)
                .unwrap(),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn delivered_unread_retirement_and_digest_settlement_do_not_silence_repeat_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        let job = put_intent(&store, &config, &lead, refusal_payload(DIRTY, 1));
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        deliver_watch(&store, job);
        put_intent(&store, &config, &lead, refusal_payload(CREATION_LIMIT, 2));
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let (delivered, retrieved, settled, retired) = notice_lifecycle(&store, &config, "1");
        assert!(delivered.is_some());
        assert!(retired.is_some());
        assert!(retrieved.is_none());
        assert!(settled.is_none());
        put_intent(&store, &config, &lead, refusal_payload(DIRTY, 3));
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);

        let digest_store = Store::open_in_memory().unwrap();
        let (digest_config, digest_lead) = fixture(&digest_store, policy());
        digest_store
            .manager_inbox(digest_config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(120));
        let digest_job = put_intent(
            &digest_store,
            &digest_config,
            &digest_lead,
            refusal_payload(DIRTY, 1),
        );
        set_debounce(Some(-5));
        put_intent(
            &digest_store,
            &digest_config,
            &digest_lead,
            refusal_payload(CREATION_LIMIT, 2),
        );
        deliver_watch(&digest_store, digest_job);
        let (delivered, retrieved, settled, retired) =
            notice_lifecycle(&digest_store, &digest_config, "1");
        assert!(delivered.is_some());
        assert_eq!(delivered, retrieved);
        assert_eq!(delivered, settled);
        assert!(retired.is_none());
        digest_store
            .manager_inbox(digest_config.manager_session_id, &Default::default())
            .unwrap();
        put_intent(
            &digest_store,
            &digest_config,
            &digest_lead,
            refusal_payload(DIRTY, 3),
        );
        set_debounce(None);
        assert_eq!(
            digest_store
                .manager_notice_undelivered_wake_count(digest_job)
                .unwrap(),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn same_refusal_after_lead_replacement_or_work_integration_wakes_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead1) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let make_payload =
            |lead: &Session, reason: &str, version: i64, unfinished: i64, integrated: bool| {
                json!({
                    "state": "blocked",
                    "reason": reason,
                    "lead_session_id": lead.id,
                    "unfinished_count": unfinished,
                    "overdue_requests": [],
                    "active_session_ids": [],
                    "work_versions": [
                        {"key": "w1", "version": version, "integrated": integrated},
                        {"key": "w2", "version": 1, "integrated": false}
                    ]
                })
            };
        set_debounce(Some(-5));
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead1,
                make_payload(&lead1, DIRTY, 1, 2, false)
            ),
            1
        );
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead1,
                make_payload(&lead1, CREATION_LIMIT, 2, 2, false)
            ),
            1
        );

        let lead2 = replace_epic_lead(&store, &lead1);
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead2,
                make_payload(&lead2, DIRTY, 3, 2, false)
            ),
            1
        );

        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead2,
                make_payload(&lead2, CREATION_LIMIT, 4, 2, false)
            ),
            1
        );
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead2,
                make_payload(&lead2, DIRTY, 5, 1, true)
            ),
            1
        );
        set_debounce(None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn recovery_budget_exhausted_always_wakes_9151() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        assert_eq!(
            put_deliver_and_read(&store, &config, &lead, refusal_payload(DIRTY, 1)),
            1
        );
        set_debounce(None);
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead,
                refusal_payload(RECOVERY_BUDGET_EXHAUSTED, 2),
            ),
            1
        );
        set_debounce(Some(-5));
        assert_eq!(
            put_deliver_and_read(&store, &config, &lead, refusal_payload(CREATION_LIMIT, 3)),
            1
        );
        set_debounce(None);
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead,
                refusal_payload(RECOVERY_BUDGET_EXHAUSTED, 4),
            ),
            1
        );
        assert_eq!(
            put_deliver_and_read(
                &store,
                &config,
                &lead,
                refusal_payload(
                    "Invalid parameter: manager_v2_intent_recovery_budget_exhausted; overdue requests: req-1",
                    5,
                ),
            ),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn blocked_refusal_repeat_query_plan_and_bounded_scan_for_1000_versions_9151() {
        use rusqlite::StatementStatus;

        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let epic = lead.parent_id.unwrap();
        let (job_id, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        let project_id = config.project_id.to_string();
        let manager_id = config.manager_session_id.to_string();
        let epic_id = epic.to_string();
        let lead_id = lead.id.to_string();
        let stamp = now();

        let insert_batch = |start: i64, end: i64| {
            let tx =
                Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
            for version in start..=end {
                let reason = if version % 2 == 0 {
                    CREATION_LIMIT
                } else {
                    DIRTY
                };
                let mut payload = refusal_payload(reason, version);
                payload["lead_session_id"] = json!(lead.id);
                let payload_json = serde_json::to_string(&payload).unwrap();
                tx.execute(
                    "INSERT INTO harness_manager_v2_events
                     (project_id,manager_session_id,scope_version,actor_session_id,
                      kind,record_key,row_version,payload_json,created_at)
                     VALUES(?1,?2,?3,?4,'intent','epic',?5,?6,?7)",
                    params![
                        project_id,
                        manager_id,
                        config.row_version,
                        lead_id,
                        version,
                        payload_json,
                        stamp,
                    ],
                )
                .unwrap();
                let notice_state = json!({
                    "record_kind": "intent",
                    "record_key": "epic",
                    "row_version": version,
                    "payload": payload,
                });
                tx.execute(
                    "INSERT INTO harness_manager_notices
                     (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                      source_session_id,recipient_session_id,kind,subject_id,subject_version,
                      state_json,recorded_at,queued_at,retired_at)
                     VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'ledger_change',
                            'intent:epic',?8,?9,?10,?10,?10)",
                    params![
                        Uuid::new_v4().to_string(),
                        job_id.to_string(),
                        project_id,
                        manager_id,
                        config.row_version,
                        epic_id,
                        lead_id,
                        version.to_string(),
                        serde_json::to_string(&notice_state).unwrap(),
                        stamp,
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        };

        let insert_interleaved = |count: i64, start_ver: i64| {
            let tx =
                Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
            for offset in 0..count {
                let ver = start_ver + offset;
                let (kind, key) = match offset % 3 {
                    0 => ("work", "slice-a"),
                    1 => ("action_result", "op-1"),
                    _ => ("intent", "other-epic"),
                };
                tx.execute(
                    "INSERT INTO harness_manager_v2_events
                     (project_id,manager_session_id,scope_version,actor_session_id,
                      kind,record_key,row_version,payload_json,created_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,'{\"state\":\"worker\"}',?8)",
                    params![
                        project_id,
                        manager_id,
                        config.row_version,
                        lead_id,
                        kind,
                        key,
                        ver,
                        stamp,
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        };

        insert_batch(1, 1000);
        insert_interleaved(500, 1);

        let event_plan: Vec<String> = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {BLOCKED_REFUSAL_PRIOR_EVENTS_SQL}"
            ))
            .unwrap()
            .query_map(
                params![
                    project_id,
                    manager_id,
                    config.row_version,
                    "epic",
                    1001_i64,
                    MAX_BLOCKED_REFUSAL_SCAN,
                ],
                |row| row.get(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            event_plan.iter().any(|detail| detail.contains(
                "harness_manager_v2_events_intent_record_version (project_id=? AND manager_session_id=? AND scope_version=? AND record_key=? AND row_version<?)"
            )),
            "event query must seek per-record intent version index: {event_plan:?}"
        );
        assert!(
            event_plan
                .iter()
                .all(|detail| !detail.contains("TEMP B-TREE")
                    && !detail.contains("SCAN harness_manager_v2_events")),
            "event query must not sort or scan: {event_plan:?}"
        );

        let notice_plan: Vec<String> = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {BLOCKED_REFUSAL_NOTICE_STATUS_SQL}"
            ))
            .unwrap()
            .query_map(
                params![
                    "intent:epic",
                    "500",
                    project_id,
                    manager_id,
                    config.row_version,
                    epic_id,
                    lead_id,
                ],
                |row| row.get(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            notice_plan.iter().any(|detail| detail.contains(
                "harness_manager_notices_subject_lookup (kind=? AND subject_id=? AND subject_version=? AND project_id=? AND manager_session_id=? AND scope_version=? AND epic_id=? AND direction=?)"
            )),
            "notice lookup must seek all 8 index columns: {notice_plan:?}"
        );
        assert!(
            notice_plan
                .iter()
                .all(|detail| !detail.contains("TEMP B-TREE")
                    && !detail.contains("SCAN harness_manager_notices")
                    && !detail.contains("SCAN harness_manager_notice_payload_reads")),
            "notice lookup must not sort or scan: {notice_plan:?}"
        );

        let measure_events = |before_version: i64| {
            let mut stmt = store
                .conn
                .prepare(BLOCKED_REFUSAL_PRIOR_EVENTS_SQL)
                .unwrap();
            let count = stmt
                .query_map(
                    params![
                        project_id,
                        manager_id,
                        config.row_version,
                        "epic",
                        before_version,
                        MAX_BLOCKED_REFUSAL_SCAN,
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                .count();
            assert_eq!(count, MAX_BLOCKED_REFUSAL_SCAN as usize);
            assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
            assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
            stmt.get_status(StatementStatus::VmStep)
        };
        let measure_notice = |version: &str| {
            let mut stmt = store
                .conn
                .prepare(BLOCKED_REFUSAL_NOTICE_STATUS_SQL)
                .unwrap();
            let status: Option<(bool, bool, bool)> = stmt
                .query_row(
                    params![
                        "intent:epic",
                        version,
                        project_id,
                        manager_id,
                        config.row_version,
                        epic_id,
                        lead_id,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .unwrap();
            assert!(status.is_none());
            assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
            assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
            stmt.get_status(StatementStatus::VmStep)
        };

        let event_steps_1000 = measure_events(1001);
        let notice_steps_1000 = measure_notice("500");

        insert_interleaved(4000, 1000);
        let event_steps_interleaved = measure_events(1001);
        assert!(
            event_steps_interleaved <= event_steps_1000 + 8,
            "interleaved same-scope events must not grow event scan: base={event_steps_1000} interleaved={event_steps_interleaved}"
        );

        insert_batch(1001, 2000);
        insert_interleaved(2000, 6000);
        let event_steps_2000 = measure_events(2001);
        let notice_steps_2000 = measure_notice("1500");
        assert!(
            event_steps_2000 <= event_steps_1000 + 8,
            "bounded event scan must not grow with total versions or interleaved events: 1000={event_steps_1000} 2000={event_steps_2000}"
        );
        assert!(
            notice_steps_2000 <= notice_steps_1000 + 8 && notice_steps_2000 < 100,
            "indexed notice lookup must stay O(log N): 1000={notice_steps_1000} 2000={notice_steps_2000}"
        );

        let mut payload_2001 = refusal_payload(DIRTY, 2001);
        payload_2001["lead_session_id"] = json!(lead.id);
        let record_2001 = crate::store::harness_manager_v2::ManagerRecordV2 {
            kind: "intent".into(),
            key: "epic".into(),
            epic_id: Some(epic),
            row_version: 2001,
            payload: payload_2001.clone(),
            archived: false,
            created_at: stamp.clone(),
            updated_at: stamp.clone(),
        };
        assert!(
            !store
                .blocked_refusal_repeat(&config, epic, lead.id, &record_2001)
                .unwrap()
        );

        let received_at = now();
        let notice_2001_id = Uuid::new_v4().to_string();
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_events
                 (project_id,manager_session_id,scope_version,actor_session_id,
                  kind,record_key,row_version,payload_json,created_at)
                 VALUES(?1,?2,?3,?4,'intent','epic',2001,?5,?6)",
                params![
                    project_id,
                    manager_id,
                    config.row_version,
                    lead_id,
                    serde_json::to_string(&payload_2001).unwrap(),
                    received_at,
                ],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at,retrieved_at,settled_at)
                 VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'ledger_change',
                        'intent:epic','2001',?8,?9,?9,?9,?9)",
                params![
                    notice_2001_id,
                    job_id.to_string(),
                    project_id,
                    manager_id,
                    config.row_version,
                    epic_id,
                    lead_id,
                    serde_json::to_string(&json!({
                        "record_kind": "intent",
                        "record_key": "epic",
                        "row_version": 2001,
                        "payload": payload_2001,
                    }))
                    .unwrap(),
                    received_at,
                ],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notice_payload_reads(notice_id,read_at)
                 VALUES(?1,?2)",
                params![notice_2001_id, received_at],
            )
            .unwrap();
        let mut payload_2003 = refusal_payload(DIRTY, 2003);
        payload_2003["lead_session_id"] = json!(lead.id);
        let record_2003 = crate::store::harness_manager_v2::ManagerRecordV2 {
            kind: "intent".into(),
            key: "epic".into(),
            epic_id: Some(epic),
            row_version: 2003,
            payload: payload_2003,
            archived: false,
            created_at: stamp.clone(),
            updated_at: stamp,
        };
        assert!(
            store
                .blocked_refusal_repeat(&config, epic, lead.id, &record_2003)
                .unwrap(),
            "received blocked refusal in unbroken run must count as repeat"
        );
        let mut payload_2002 = worker_payload("w1", 2002);
        payload_2002["lead_session_id"] = json!(lead.id);
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_events
                 (project_id,manager_session_id,scope_version,actor_session_id,
                  kind,record_key,row_version,payload_json,created_at)
                 VALUES(?1,?2,?3,?4,'intent','epic',2002,?5,?6)",
                params![
                    project_id,
                    manager_id,
                    config.row_version,
                    lead_id,
                    serde_json::to_string(&payload_2002).unwrap(),
                    now(),
                ],
            )
            .unwrap();
        assert!(
            !store
                .blocked_refusal_repeat(&config, epic, lead.id, &record_2003)
                .unwrap(),
            "scan must stop at the first non-blocked version"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_flip_back_to_a_refusal_never_handed_over_still_wakes_1287() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        put_intent(&store, &config, &lead, refusal_payload(DIRTY, 1));
        put_intent(&store, &config, &lead, refusal_payload(CREATION_LIMIT, 2));
        let job = put_intent(&store, &config, &lead, refusal_payload(DIRTY, 3));
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn recovery_success_resets_and_decision_block_always_wakes_1287() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        set_debounce(Some(-5));
        let mut failed = refusal_payload(DIRTY, 5);
        failed["reason"] = json!("pending_operator_decision");
        let wakes: Vec<i64> = [
            refusal_payload(DIRTY, 1),
            refusal_payload(DIRTY, 2),
            worker_payload("w1", 3),
            refusal_payload(DIRTY, 4),
            failed,
        ]
        .into_iter()
        .map(|payload| put_and_hand_over(&store, &config, &lead, payload))
        .collect();
        set_debounce(None);
        assert_eq!(wakes, vec![1, 0, 0, 1, 1]);
    }

    /// #267: a worker starting and stopping under an already-reported stale
    /// lead flips the intent `stale_lead` <-> `worker`; only the first
    /// `stale_lead` notice wakes the manager.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn worker_toggle_under_a_reported_stale_lead_does_not_wake_again() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let reason = "lead_idle_since_before_seat_appointment";
        let job = put_intent(
            &store,
            &config,
            &lead,
            stale_lead_payload("lead-a", reason, 1),
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        for round in 0..3 {
            let version = 2 + round;
            put_intent(&store, &config, &lead, worker_payload("w1", version));
            put_intent(
                &store,
                &config,
                &lead,
                stale_lead_payload("lead-a", reason, version),
            );
        }
        assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 7);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    }

    /// #335: every manager seat keeps its own parallel versions of the same
    /// intent key. A foreign seat's `stale_lead` (another `seat_appointed_at`)
    /// recorded between this seat's versions must not hide this seat's own
    /// reported stale lead: only the first `stale_lead` wakes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn foreign_seat_versions_do_not_defeat_the_stale_lead_repeat_check_335() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let mut foreign = config.clone();
        // Any other existing session stands in for another manager seat.
        foreign.manager_session_id = lead.id;
        let reason = "lead_idle_since_before_seat_appointment";
        let job = put_intent(
            &store,
            &config,
            &lead,
            stale_lead_payload("lead-a", reason, 1),
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        for round in 0..3 {
            let version = 2 + round;
            put_intent(&store, &config, &lead, worker_payload("w1", version));
            let mut other = stale_lead_payload("lead-a", reason, version);
            other["seat_appointed_at"] = json!("2026-10-16T01:19:06+00:00");
            store
                .manager_v2_event(&foreign, None, "intent", "epic", 2 * round + 2, &other)
                .unwrap();
            put_intent(
                &store,
                &config,
                &lead,
                stale_lead_payload("lead-a", reason, version),
            );
        }
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    }

    /// #267: a new stale lead, a changed reason or an overdue request after a
    /// worker still wakes the manager.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_new_stale_lead_or_changed_reason_after_a_worker_still_wakes() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let reason = "lead_idle_since_before_seat_appointment";
        let job = put_intent(
            &store,
            &config,
            &lead,
            stale_lead_payload("lead-a", reason, 1),
        );
        let mut wakes = 1;
        assert_eq!(
            store.manager_notice_undelivered_wake_count(job).unwrap(),
            wakes
        );
        let mut overdue = stale_lead_payload("lead-a", reason, 2);
        overdue["overdue_requests"] = json!([{"request_id":"r1"}]);
        let cases = [
            stale_lead_payload("lead-b", reason, 2),
            stale_lead_payload("lead-b", "another_reason", 3),
            overdue,
        ];
        for (index, next) in cases.into_iter().enumerate() {
            put_intent(
                &store,
                &config,
                &lead,
                worker_payload("w1", 10 + index as i64),
            );
            put_intent(&store, &config, &lead, next);
            wakes += 1;
            assert_eq!(
                store.manager_notice_undelivered_wake_count(job).unwrap(),
                wakes,
                "case {index}"
            );
        }
    }

    /// The pending `intent:epic` ledger versions the manager can still read.
    fn pending_intent_versions(store: &Store, config: &HarnessManagerConfigV1) -> Vec<String> {
        let mut statement = store
            .conn
            .prepare(
                "SELECT subject_version FROM harness_manager_notices
                 WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                   AND kind='ledger_change' AND subject_id='intent:epic'
                   AND retired_at IS NULL AND settled_at IS NULL
                 ORDER BY sequence",
            )
            .unwrap();
        statement
            .query_map(
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn flip_worker_and_stale_lead(store: &Store, config: &HarnessManagerConfigV1, lead: &Session) {
        let reason = "lead_idle_since_before_seat_appointment";
        put_intent(store, config, lead, stale_lead_payload("lead-a", reason, 1));
        for round in 0..5 {
            let version = 2 + round;
            put_intent(store, config, lead, worker_payload("w1", version));
            put_intent(
                store,
                config,
                lead,
                stale_lead_payload("lead-a", reason, version),
            );
        }
    }

    /// #309: a manager reads one ledger notice per subject, the latest version,
    /// however many `worker` <-> `stale_lead` flips queued behind it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn inbox_delivers_at_most_one_ledger_notice_per_subject_309() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        flip_worker_and_stale_lead(&store, &config, &lead);
        assert_eq!(pending_intent_versions(&store, &config).len(), 11);

        let read = store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let delivered: Vec<_> = read
            .notices
            .iter()
            .filter(|n| n.kind == "ledger_change" && n.subject_id == "intent:epic")
            .collect();
        assert_eq!(delivered.len(), 1, "{:?}", read.notices);
        assert_eq!(delivered[0].state["payload"]["state"], "stale_lead");
        assert_eq!(delivered[0].state["row_version"], 11);
        assert!(pending_intent_versions(&store, &config).is_empty());
        // The superseded rows are retired, never deleted.
        let total: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices WHERE subject_id='intent:epic'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(total, 11);
    }

    /// #309: a seat replacement re-homes the unsettled backlog; the successor
    /// reads one ledger notice per subject, the latest version.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn seat_replacement_rehomes_one_ledger_notice_per_subject_309() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        flip_worker_and_stale_lead(&store, &config, &lead);
        let epic = lead.parent_id.unwrap();
        let mut successor = lead.clone();
        successor.id = Uuid::new_v4();
        successor.parent_id = None;
        successor.session_kind = SessionKind::Standard;
        successor.status = SessionStatus::Running;
        store.insert_session(&successor).unwrap();
        let replaced = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: successor.id,
                    epic_ids: Some(vec![epic]),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        assert!(replaced.row_version > config.row_version);
        assert!(
            pending_intent_versions(&store, &replaced).len() <= 1,
            "{:?}",
            pending_intent_versions(&store, &replaced)
        );

        let read = store
            .manager_inbox(replaced.manager_session_id, &Default::default())
            .unwrap();
        let delivered: Vec<_> = read
            .notices
            .iter()
            .filter(|n| n.kind == "ledger_change" && n.subject_id == "intent:epic")
            .collect();
        assert_eq!(delivered.len(), 1, "{:?}", read.notices);
        assert_eq!(delivered[0].state["row_version"], 11);
        assert!(delivered[0].state["carried_over"].is_object());
    }

    /// #2977: the latest version of a work / intent subject is chosen over the
    /// whole old scope, not per reconciliation page. One subject's versions
    /// straddle the page boundary; the successor still gets exactly one notice
    /// for it (the highest version), and every other subject keeps its own.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn seat_replacement_rehomes_latest_version_across_reconciliation_pages_2977() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let epic = lead.parent_id.unwrap();
        let (job, _, _, _) = store.manager_watch_identity(&config, &lead, true).unwrap();
        let seed = |subject: &str, version: i64, record_kind: &str| {
            let state = json!({"record_kind": record_kind, "row_version": version});
            store
                .conn
                .execute(
                    "INSERT INTO harness_manager_notices
                     (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                      source_session_id,recipient_session_id,kind,subject_id,subject_version,
                      state_json,recorded_at,queued_at)
                     VALUES(?1,?2,?3,?4,?5,?6,'to_manager',?7,?4,'ledger_change',?8,?9,?10,?11,?11)",
                    params![
                        Uuid::new_v4().to_string(),
                        job.to_string(),
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        epic.to_string(),
                        lead.id.to_string(),
                        subject,
                        version.to_string(),
                        state.to_string(),
                        now(),
                    ],
                )
                .unwrap();
        };
        // 200 versions, an unrelated carried notice, then 100 more: the page
        // boundary (256) falls inside the run of versions of one subject.
        for version in 1..=200 {
            seed("work:multi-page", version, "work");
        }
        seed("review:unrelated", 1, "review");
        for version in 201..=300 {
            seed("work:multi-page", version, "work");
        }
        // Control: several subjects, interleaved, each with its own latest.
        for version in 1..=3 {
            seed("work:control-b", version, "work");
            seed("intent:control-c", version, "intent");
        }

        let mut successor = lead.clone();
        successor.id = Uuid::new_v4();
        successor.parent_id = None;
        successor.session_kind = SessionKind::Standard;
        successor.status = SessionStatus::Running;
        store.insert_session(&successor).unwrap();
        let replaced = store
            .configure_harness_manager(
                &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                    project_id: config.project_id,
                    session_id: successor.id,
                    epic_ids: Some(vec![epic]),
                    group_ids: Vec::new(),
                    expected_row_version: config.row_version,
                },
            )
            .unwrap();
        for _ in 0..8 {
            store.reconcile_manager_notice_scope_retirements().unwrap();
        }

        let rehomed = |subject: &str| -> Vec<String> {
            let mut statement = store
                .conn
                .prepare(
                    "SELECT subject_version FROM harness_manager_notices
                     WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3
                       AND kind='ledger_change' AND subject_id=?4
                     ORDER BY sequence",
                )
                .unwrap();
            statement
                .query_map(
                    params![
                        replaced.project_id.to_string(),
                        replaced.manager_session_id.to_string(),
                        replaced.row_version,
                        subject
                    ],
                    |row| row.get(0),
                )
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rehomed("work:multi-page"), vec!["300".to_string()]);
        assert_eq!(rehomed("work:control-b"), vec!["3".to_string()]);
        assert_eq!(rehomed("intent:control-c"), vec!["3".to_string()]);
        assert_eq!(rehomed("review:unrelated"), vec!["1".to_string()]);
    }

    /// #2577: a blocked Epic with no successor wakes the manager once, after
    /// the debounce, with the transport armed meanwhile.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn intent_block_that_persists_past_debounce_wakes_once() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let job = put_intent(
            &store,
            &config,
            &lead,
            json!({"state":"blocked","reason":"authoritative_lead_required",
                "unfinished_count":23,"active_session_ids":[]}),
        );
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 0);
        let armed = store.get_scheduled_job(&job).unwrap().unwrap();
        assert!(armed.enabled, "the debounce keeps the transport armed");
        // The Epic is still blocked when the window ends: one wake.
        set_debounce(Some(-5));
        put_intent(
            &store,
            &config,
            &lead,
            json!({"state":"blocked","reason":"authoritative_lead_required",
                "unfinished_count":23,"active_session_ids":[],"since":"later"}),
        );
        set_debounce(None);
        assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
        assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));
        store.refresh_manager_notice_job(job).unwrap();
        let message = store.get_scheduled_job(&job).unwrap().unwrap().message;
        assert!(
            message.contains("ledger_change subject=intent:epic"),
            "{message}"
        );
        // The superseded first block is the one routine notice.
        assert!(message.contains("- 1 routine notices settled"), "{message}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn session_state_burst_keeps_history_and_one_pending_transport() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let baseline: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        for index in 1..=300 {
            let mut transition = lead.clone();
            transition.status = if index % 2 == 0 {
                SessionStatus::Failed
            } else {
                SessionStatus::Interrupted
            };
            transition.updated_at += chrono::Duration::nanoseconds(index);
            store
                .record_manager_session_notice(&config, &transition)
                .unwrap();
        }
        let retained: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, baseline + 300);

        let job_id: String = store
            .conn
            .query_row(
                "SELECT job_id FROM harness_manager_notices
                 WHERE kind='session_state' AND subject_id=?1 LIMIT 1",
                [lead.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let job = store
            .get_scheduled_job(&Uuid::parse_str(&job_id).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            job.message
                .lines()
                .filter(|line| line.starts_with("- session_state "))
                .count(),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_question_projection_resolves_legacy_blocker_after_new_publication() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        raise_question(&store, lead.id, 1);
        store
            .manager_v2_refresh_question_decisions(&config)
            .unwrap();
        let raw = serde_json::to_string(
            &store
                .get_session(lead.id)
                .unwrap()
                .unwrap()
                .pending_question
                .unwrap(),
        )
        .unwrap();
        store
            .update_session_pending_question_json(lead.id, Some(&raw))
            .unwrap();
        store
            .manager_v2_refresh_question_decisions(&config)
            .unwrap();
        let key = format!("question:{}", lead.id);
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", &key)
                .unwrap()
                .unwrap()
                .payload["status"],
            "target_unavailable"
        );
        assert_eq!(
            store
                .manager_v2_record(&config, "intent", &key)
                .unwrap()
                .unwrap()
                .payload["state"],
            "blocked"
        );
        raise_question(&store, lead.id, 2);
        store
            .manager_v2_refresh_question_decisions(&config)
            .unwrap();
        assert_eq!(
            store
                .manager_v2_record(&config, "decision", &key)
                .unwrap()
                .unwrap()
                .payload["status"],
            "pending"
        );
        assert_eq!(
            store
                .manager_v2_record(&config, "intent", &key)
                .unwrap()
                .unwrap()
                .payload["state"],
            "resolved"
        );
    }
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn manager_v2_board_retains_unroutable_tool_approval_as_an_exact_visible_gate() {
        use rsi_common::types::{Approval, ApprovalStatus};
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let approval = Approval {
            id: Uuid::new_v4(),
            session_id: lead.id,
            tool_name: "Shell".into(),
            tool_input: json!({"command":"inspect source"}),
            status: ApprovalStatus::Pending,
            created_at: chrono::Utc::now(),
            resolved_at: None,
        };
        store.insert_approval(&approval).unwrap();
        let page = store
            .manager_v2_inspect_operator(
                config.project_id,
                &AgentManagerInspectRequestV2 {
                    section: ManagerInspectSectionV2::Decisions,
                    ..Default::default()
                },
            )
            .unwrap();
        let gate = page
            .rows
            .iter()
            .find(|r| r["approval_id"] == approval.id.to_string())
            .unwrap();
        assert_eq!(gate["session_id"], lead.id.to_string());
        assert_eq!(gate["gate_state"], "pending");
        assert_eq!(gate["route_state"], "unavailable");
        assert_eq!(
            store.get_pending_approvals(lead.id).unwrap()[0].status,
            ApprovalStatus::Pending
        );
    }
}

/// The `(code, recovery)` of a structured sandbox-custody refusal that a
/// retry cannot clear. The transient `reclaim_prepared` / `root_busy` gates
/// are not terminal: the scheduler defers those wakes instead.
fn terminal_custody_refusal(error: &DaemonError) -> Option<(String, String)> {
    let DaemonError::StructuredRpc { data, .. } = error else {
        return None;
    };
    if data.get("kind").and_then(Value::as_str) != Some("sandbox_custody")
        || crate::error::is_retryable_custody_wake_error(error)
    {
        return None;
    }
    let code = data.pointer("/error/code").and_then(Value::as_str)?;
    let recovery = data
        .pointer("/error/recovery")
        .and_then(Value::as_str)
        .unwrap_or("inspect_status");
    Some((code.to_string(), recovery.to_string()))
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[path = "manager_notices/actionable_tests.rs"]
mod actionable_tests;
