use super::Store;
use super::error_disposition::{ErrorFacts, WorkEvidence};
use super::worker_baton::WorkerLauncherKind;
use crate::error::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::types::{Issue, IssueStatus};
use rusqlite::params;
use serde_json::{Value, json};
use uuid::Uuid;

/// Subject prefix of the notice: `issue_worker_stranded:<worker>`.
pub const ISSUE_WORKER_STRANDED_PREFIX: &str = "issue_worker_stranded:";
/// `record_kind` of the notice.
pub const ISSUE_WORKER_STRANDED: &str = "issue_worker_stranded";

pub(crate) const STRANDED_PERSON_ACTION: &str = "a person starts it: the seat lacks Automation, the Issue is a review, or the grant runs no starter for it; the operator grants Automation, or the manager runs it by hand from that head";

pub(crate) const STRANDED_RETIRED_ACTION: &str = "#8525: AgentManagerLaunchIssueWorker is gone. Run AgentTopologyExecute on the Issue's starter (topology_id and expected_digest from AgentTopologyList) under an Epic in your scope, with inputs.issue and base_commit set to the head this notice names, or label the Issue dispatch:auto";

// #8830: the typed reason the dispatcher would not start the Issue now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedWait {
    pub code: String,
    pub reason: String,
}

// #8830: `Err(None)` leaves the restart to a person.
pub type StrandedStart = std::result::Result<Value, Option<StrandedWait>>;

/// Format: `(store, seat, issue, base_commit, idempotency_key) -> AgentTopologyExecute request`.
pub type StrandedRequest<'a> =
    dyn Fn(&Store, Uuid, &Issue, Option<String>, String) -> StrandedStart + 'a;

/// What the disposition must do about a stranded Issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrandedIssueNotice {
    /// Not an Issue-bound worker stranded by a transient failure.
    NotStranded,
    /// The notice is recorded (now or by an earlier pass).
    Recorded,
    /// Stranded, but no manager seat can receive the notice yet.
    NoRoute,
}

impl Store {
    /// Record the stranded-Issue notice for a worker the disposition is about
    /// to archive, on the caller's open transaction.
    pub(crate) fn record_stranded_issue_worker_notice(
        &self,
        facts: &ErrorFacts,
        work: &WorkEvidence,
        stranded: &StrandedRequest<'_>,
        now: DateTime<Utc>,
    ) -> Result<StrandedIssueNotice> {
        let worker = facts.session.id;
        if !facts.transient_provider_failure(now) && !facts.launch_revoked_before_work() {
            return Ok(StrandedIssueNotice::NotStranded);
        }
        let Some(launcher) = self.worker_baton_launcher(worker)? else {
            return Ok(StrandedIssueNotice::NotStranded);
        };
        let (WorkerLauncherKind::Manager, Some(issue_id), Some(project)) =
            (launcher.kind, launcher.issue_id, launcher.project_id)
        else {
            return Ok(StrandedIssueNotice::NotStranded);
        };
        let Some(issue) = self.get_issue(issue_id)? else {
            return Ok(StrandedIssueNotice::NotStranded);
        };
        if issue.archived_at.is_some()
            || !matches!(issue.status, IssueStatus::Open | IssueStatus::InProgress)
            || self.live_issue_worker_holder(issue_id)?.is_some()
            || self.live_topology_execution_holder(issue_id)?.is_some()
        {
            return Ok(StrandedIssueNotice::NotStranded);
        }
        if !self.is_newest_issue_launch(worker, issue_id)? {
            return Ok(StrandedIssueNotice::NotStranded);
        }
        let subject = format!("{ISSUE_WORKER_STRANDED_PREFIX}{worker}");
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE project_id=?1 AND kind='ledger_change' AND subject_id=?2)",
            params![project.to_string(), subject],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(StrandedIssueNotice::Recorded);
        }
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(StrandedIssueNotice::NoRoute);
        };
        let Some(seat) = config
            .current_session_id
            .filter(|seat| *seat != worker && !config.is_revoked())
        else {
            return Ok(StrandedIssueNotice::NoRoute);
        };
        let request = stranded(
            self,
            seat,
            &issue,
            work.unlanded_head.clone(),
            format!("stranded-continue-{worker}"),
        );
        let record = stranded_record(facts, work, request, &issue);
        let version = now.to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.ensure_manager_action_watch(&config, &format!("{subject}:{version}"))?; // sql-dynamic-ok: watch signature, not SQL
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        self.insert_ledger_notice(&config, job_id, &subject, &version, &record, &version)?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(StrandedIssueNotice::Recorded)
    }

    fn is_newest_issue_launch(&self, worker: Uuid, issue_id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1
                 FROM harness_manager_v2_operations o
                 WHERE o.kind='lifecycle_action' AND o.target_session_id=?1
                   AND o.state IN ('running','succeeded')
                   AND json_extract(o.payload_json,'$.issue_binding.issue_id')=?2
                   AND NOT EXISTS (
                     SELECT 1 FROM harness_manager_v2_operations n
                     WHERE n.kind='lifecycle_action' AND n.rowid>o.rowid
                       AND n.state IN ('running','uncertain','succeeded')
                       AND n.target_session_id IS NOT ?1
                       AND json_extract(n.payload_json,'$.issue_binding.issue_id')=?2))",
            params![worker.to_string(), issue_id.to_string()],
            |row| row.get(0),
        )?)
    }
}

fn stranded_record(
    facts: &ErrorFacts,
    work: &WorkEvidence,
    request: StrandedStart,
    issue: &Issue,
) -> Value {
    let s = &facts.session;
    let display_number = issue.display_number;
    let (continue_with, next) = match request {
        Ok(request) => (
            json!({"verb": "AgentTopologyExecute", "request": request}),
            format!("start its plan from that head: AgentTopologyExecute {request}"),
        ),
        Err(Some(StrandedWait { code, reason })) => (
            json!({"waits": code, "reason": reason}),
            format!("start its plan from that head once this wait clears, {code}: {reason}"),
        ),
        Err(None) => (
            json!({"action": STRANDED_PERSON_ACTION}),
            STRANDED_PERSON_ACTION.to_owned(),
        ),
    };
    let commits = work
        .unlanded_commits
        .map_or_else(|| "an unknown number of".to_owned(), |n| n.to_string());
    let preserved = work.preserved_ref.as_deref().unwrap_or("no preserved ref");
    let detail = format!(
        "[rsi daemon, #6973 issue_worker_stranded] Issue #{display_number} has no live worker: \
         the error disposition archived its worker {worker} after a transient provider error \
         (terminal_reason {terminal}, stop_reason {stop}). It holds {commits} commit(s) not on \
         origin/rolling ({preserved}). Nothing runs for the Issue until you {next}",
        worker = s.id,
        terminal = s.terminal_reason.as_deref().unwrap_or("none"),
        stop = s.stop_reason.as_deref().unwrap_or("none"),
    );
    json!({
        "record_kind": ISSUE_WORKER_STRANDED,
        "issue": display_number,
        "issue_id": issue.id,
        "issue_status": issue.status,
        "worker_session_id": s.id,
        "terminal_reason": s.terminal_reason,
        "stop_reason": s.stop_reason,
        "preserved_ref": work.preserved_ref,
        "unlanded_commits": work.unlanded_commits,
        "continue_with": continue_with,
        "detail": detail,
    })
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-04")
))]
#[path = "stranded_issue_worker_tests.rs"]
mod tests;
