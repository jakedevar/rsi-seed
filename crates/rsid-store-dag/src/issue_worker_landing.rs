//! #4080: bounded discovery and durable manager notices for worker results.
//! No worker gains queue authority; the daemon uses the appointed manager's
//! existing admission path. Notices fence repeat observations across restart.

use super::Store;
use crate::error::Result;
use rsi_common::{
    agent_issue_review::{IssueReviewKindV1, issue_review_work_key},
    agent_jobs::AgentJobV1,
    review_report::{names_commit, newest_review_holds},
    types::Session,
};
use rsid_store::store::manager_reviews::effective_review_verdict;
use rusqlite::params;
use serde_json::json;
use uuid::Uuid;

// #9087: a copy of the `rsid-store` macro; the protected-DML audit resolves macros per crate.
macro_rules! intake_evidence_key_sql {
    () => {
        "(idempotency_key GLOB 'kaizen-intake:v1:*' OR idempotency_key GLOB 'decision-attach:v1:*')"
    };
}
pub(crate) use intake_evidence_key_sql;

fn id(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw).map_err(|error| crate::error::DaemonError::Store(error.to_string()))
}

pub use rsi_common::review_report::PreMergeReviewHold;

pub use rsid_store::store::ISSUE_WORKER_RESULT_PREFIX;

// #8688: the state of the typed reviews of the result's exact commit; a receipt hold is looked at again when it changes.
macro_rules! typed_review_token_sql {
    () => {
        "COALESCE((SELECT a.assignment_id||CASE WHEN a.state IN ('reserved','allocating','active')
              OR (a.state='submitted' AND inv.completed_at IS NULL) THEN ':pending' ELSE ':settled' END
            FROM manager_review_assignments a
            LEFT JOIN model_invocations inv ON inv.id=a.reviewer_invocation_id
            WHERE a.project_id=i.project_id AND a.superseded_by_assignment_id IS NULL
              AND a.source_sha=json_extract(j.result_json,'$.receipt.head')
            ORDER BY a.created_at DESC,a.assignment_id DESC LIMIT 1),'none')"
    };
}

/// The auto-enqueue discovery read, run under the Store lock on every
/// reconcile pass (#6543). Both operation lookups seek the
/// `issue_board_operation_binding` expression index by issue id, the way the
/// issue board does (`issue_board.rs`): the unary `+` drops the TEXT affinity
/// of `i.id`, which otherwise keeps the planner off that untyped expression
/// index, and the redundant `n.kind='lifecycle_action'` (`n.kind=o.kind`, and
/// `o.kind` is that literal) satisfies the index's partial `WHERE`. Without them
/// the read walked every operation of the project and parsed its payload
/// (61,162 cold pages on the live hub; 1,273 after). Issue ids are UUID text,
/// so the comparison and the rows are unchanged.
pub(crate) const ISSUE_WORKER_LANDINGS_SQL: &str = concat!("SELECT w.id,i.id,i.display_number,o.id,h.sequence,h.body,j.id,
               EXISTS (SELECT 1 FROM scheduled_jobs wake WHERE wake.wake_session_id=w.id AND wake.enabled=1
                   AND (json_extract(wake.schedule_json,'$.wake_when.predicate.sha_on_rolling')=json_extract(j.result_json,'$.receipt.head')
                     OR EXISTS (SELECT 1 FROM json_each(wake.schedule_json,'$.wake_when.predicate.shas_on_rolling') refs
                       WHERE refs.value=json_extract(j.result_json,'$.receipt.head')))),
               ", typed_review_token_sql!(), "
             FROM issues i
             JOIN harness_manager_v2_operations o
               ON o.project_id=i.project_id AND json_extract(o.payload_json,'$.issue_binding.issue_id')=+i.id
             JOIN sessions w ON w.id=o.target_session_id AND w.project_id=i.project_id
             JOIN issue_handoffs h ON h.issue_id=i.id AND h.author_session_id=w.id
               AND h.sequence=(SELECT MAX(sequence) FROM issue_handoffs WHERE issue_id=i.id AND NOT ", intake_evidence_key_sql!(), ")
             LEFT JOIN agent_jobs j ON j.id=(SELECT a.id FROM agent_jobs a
               WHERE a.owner_session_id=w.id AND a.kind='test'
                 AND json_type(a.params_json,'$.scoped_test')='object'
               ORDER BY a.sequence DESC LIMIT 1) AND j.project_id=i.project_id
             WHERE i.project_id=?1 AND i.status IN ('Open','InProgress') AND i.archived_at IS NULL
               AND w.status='Completed' AND (?2 IS NULL OR w.id=?2)
               AND (j.id IS NULL OR j.state NOT IN ('queued','running'))
               AND o.kind='lifecycle_action' AND o.state IN ('running','succeeded')
               AND (trim(h.body) LIKE 'PIPELINE HANDOFF — IMPLEMENTATION:%'
                 OR trim(h.body) LIKE 'PIPELINE HANDOFF — FIX:%'
                 OR EXISTS (SELECT 1 FROM scheduled_jobs wake WHERE wake.wake_session_id=w.id AND wake.enabled=1
                   AND (json_extract(wake.schedule_json,'$.wake_when.predicate.sha_on_rolling')=json_extract(j.result_json,'$.receipt.head')
                     OR EXISTS (SELECT 1 FROM json_each(wake.schedule_json,'$.wake_when.predicate.shas_on_rolling') refs
                       WHERE refs.value=json_extract(j.result_json,'$.receipt.head')))))
               AND NOT EXISTS (SELECT 1 FROM harness_manager_v2_operations n
                 WHERE n.kind=o.kind AND n.kind='lifecycle_action' AND n.rowid>o.rowid AND n.project_id=i.project_id
                   AND json_extract(n.payload_json,'$.issue_binding.issue_id')=+i.id)
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices n
                 WHERE n.project_id=i.project_id AND n.kind='ledger_change'
                   AND n.subject_id='issue_worker_result:'||w.id
                   AND n.subject_version=CAST(h.sequence AS TEXT)||':'||COALESCE(j.id,'no-job'))
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices held
                 JOIN issues rv ON rv.id=json_extract(held.state_json,'$.review_hold')
                 WHERE held.project_id=i.project_id AND held.kind='ledger_change'
                   AND held.subject_id='issue_worker_result:'||w.id
                   AND held.subject_version=CAST(h.sequence AS TEXT)||':'||COALESCE(j.id,'no-job')||':review:'||rv.id
                   AND rv.status IN ('Open','InProgress') AND rv.archived_at IS NULL)
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices typed
                 WHERE typed.project_id=i.project_id AND typed.kind='ledger_change'
                   AND typed.subject_id='issue_worker_result:'||w.id
                   AND typed.subject_version=CAST(h.sequence AS TEXT)||':'||COALESCE(j.id,'no-job')
                     ||':receipt:'||", typed_review_token_sql!(), ")
               AND NOT EXISTS (SELECT 1 FROM harness_manager_notices held
                 CROSS JOIN manager_review_assignments ra ON ra.assignment_id=json_extract(held.state_json,'$.review_hold')
                 WHERE held.project_id=i.project_id AND held.kind='ledger_change'
                   AND held.subject_id='issue_worker_result:'||w.id
                   AND held.subject_version=CAST(h.sequence AS TEXT)||':'||COALESCE(j.id,'no-job')||':review:'||ra.assignment_id
                   AND ra.state IN ('reserved','allocating','active','failed','cancelled'))
             ORDER BY h.created_at,h.sequence LIMIT ?3");

pub(crate) const PRE_MERGE_REVIEWS_SQL: &str = "SELECT id,display_number,status,title,body,child FROM (
             SELECT r.id,r.display_number,r.status,r.title,r.body,
               EXISTS(SELECT 1 FROM harness_manager_v2_operations o
                 WHERE o.kind='lifecycle_action' AND o.project_id=r.project_id AND o.state IN ('running','succeeded')
                   AND json_extract(o.payload_json,'$.issue_binding.issue_id')=+r.id
                   AND json_extract(o.payload_json,'$.issue_binding.review_of')=?2) AS child
             FROM issues r
             WHERE r.project_id=?1 AND r.archived_at IS NULL AND r.display_number<>?2
               AND EXISTS(SELECT 1 FROM json_each(r.labels) l WHERE l.value IN ('review','pre-merge-review'))
               AND NOT EXISTS(SELECT 1 FROM json_each(r.labels) l WHERE l.value='post-land-review'))
             WHERE child OR (status IN ('Open','InProgress')
               AND instr(lower(title||char(10)||body),substr(?3,1,7))>0)
             ORDER BY display_number DESC LIMIT 16";

const REVIEW_VERDICTS_SQL: &str = concat!(
    "SELECT body FROM issue_handoffs WHERE issue_id=?1 AND NOT ",
    intake_evidence_key_sql!(),
    " ORDER BY sequence DESC LIMIT 8"
);

// #8825: an Issue review launched as an assignment has no review Issue, only this row.
const PRE_MERGE_ASSIGNMENTS_SQL: &str = "SELECT a.assignment_id,a.state,r.verdict,
             EXISTS(SELECT 1 FROM manager_review_findings f WHERE f.receipt_id=r.receipt_id AND f.blocking=1)
             FROM manager_review_assignments a
             LEFT JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
             WHERE a.project_id=?1 AND a.work_key=?2 AND a.superseded_by_assignment_id IS NULL
             ORDER BY a.created_at DESC";

const DISCOVERY_ROWS_MAX: usize = 32;

#[derive(Clone, Debug)]
pub struct IssueWorkerLanding {
    pub worker: Session,
    pub issue_number: i64,
    pub issue_labels: Vec<String>,
    pub launch_id: Uuid,
    pub handoff_sequence: i64,
    pub handoff: String,
    pub job: Option<AgentJobV1>,
    // #8688: `none`, or `<assignment>:pending|settled` for the typed reviews of the receipt head.
    pub review_token: String,
}

impl IssueWorkerLanding {
    pub fn version(&self) -> String {
        format!(
            "{}:{}",
            self.handoff_sequence,
            self.job
                .as_ref()
                .map(|job| job.id.to_string())
                .unwrap_or_else(|| "no-job".into())
        )
    }
}

#[rsid_store_ext::store_ext(IssueWorkerLandingStore)]
impl Store {
    /// Completed includes parked workers. Use admission order for launches
    /// and jobs, and the latest handoff only; never fall back to an older green
    /// job or a superseded worker. `worker` supports the effect-time recheck.
    /// #1491: a worker parked on a wake or open job is mid-run, unless the wake names its receipt head.
    pub fn issue_worker_landings(
        &self,
        project: Uuid,
        worker: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<IssueWorkerLanding>> {
        let mut stmt = self.conn.prepare(ISSUE_WORKER_LANDINGS_SQL)?;
        let rows = stmt
            .query_map(
                params![
                    project.to_string(),
                    worker.map(|id| id.to_string()),
                    DISCOVERY_ROWS_MAX as i64
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, bool>(7)?,
                        row.get::<_, String>(8)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let mut found = Vec::new();
        for (worker, issue, number, launch, sequence, handoff, job, landing_wake, review_token) in
            rows
        {
            if found.len() >= limit.min(DISCOVERY_ROWS_MAX) {
                break;
            }
            let worker = id(&worker)?;
            if !landing_wake && self.worker_parked_for_result(worker)? {
                continue;
            }
            let Some(worker) = self.get_session(worker)? else {
                continue;
            };
            let Some(issue_row) = self.get_issue(id(&issue)?)? else {
                continue;
            };
            found.push(IssueWorkerLanding {
                worker,
                issue_number: number,
                issue_labels: issue_row.labels,
                launch_id: id(&launch)?,
                handoff_sequence: sequence,
                handoff,
                job: job
                    .map(|raw| -> Result<_> {
                        Ok(self.get_agent_job(id(&raw)?)?.map(|row| row.job))
                    })
                    .transpose()?
                    .flatten(),
                review_token,
            });
        }
        Ok(found)
    }

    /// #1491: the roster's parked_on_job, held_for_provider and parked_on_wake liveness.
    fn worker_parked_for_result(&self, worker: Uuid) -> Result<bool> {
        if self.owner_running_job_has_completion_wake(worker)? {
            return Ok(true);
        }
        if self.owner_wakes_are_moot_mail_watches(worker)? {
            return Ok(false);
        }
        Ok(self.owner_provider_held_wake(worker, chrono::Utc::now())?
            || self.owner_armed_result_wake(worker)?.is_some())
    }

    /// Immediate project-wide notice, including a held parked result. Immutable
    /// notice identity is also the observation's restart/deduplication fence.
    pub fn record_issue_worker_landing_notice(
        &self,
        result: &IssueWorkerLanding,
        detail: &str,
        entry: Option<Uuid>,
    ) -> Result<Option<Uuid>> {
        self.record_issue_worker_notice(result, detail, entry, None, false)
    }

    pub fn record_issue_worker_review_hold_notice(
        &self,
        result: &IssueWorkerLanding,
        detail: &str,
        review: Uuid,
    ) -> Result<Option<Uuid>> {
        self.record_issue_worker_notice(result, detail, None, Some(review), false)
    }

    // #8688: a hold a typed receipt can lift, keyed on the review state it was judged under.
    pub fn record_issue_worker_receipt_hold_notice(
        &self,
        result: &IssueWorkerLanding,
        detail: &str,
    ) -> Result<Option<Uuid>> {
        self.record_issue_worker_notice(result, detail, None, None, true)
    }

    pub fn pre_merge_review_hold(
        &self,
        project: Uuid,
        reviewed: i64,
        sha: &str,
    ) -> Result<Option<PreMergeReviewHold>> {
        let mut stmt = self.conn.prepare(PRE_MERGE_REVIEWS_SQL)?;
        let rows = stmt
            .query_map(
                params![project.to_string(), reviewed, sha.to_ascii_lowercase()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        format!("{}\n{}", row.get::<_, String>(3)?, row.get::<_, String>(4)?),
                        row.get::<_, bool>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let mut changes = None;
        for (issue, display_number, status, text, child) in rows {
            match status.as_str() {
                "Open" | "InProgress" if child || names_commit(&text, sha) => {
                    return Ok(Some(PreMergeReviewHold::Open {
                        issue_id: id(&issue)?,
                        display_number,
                    }));
                }
                "Closed" if child && changes.is_none() => {
                    let mut verdicts = self.conn.prepare(REVIEW_VERDICTS_SQL)?;
                    let bodies = verdicts
                        .query_map([issue.as_str()], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if newest_review_holds(&bodies, sha) {
                        changes = Some(PreMergeReviewHold::Changes { display_number });
                    }
                }
                _ => {}
            }
        }
        if changes.is_some() {
            return Ok(changes);
        }

        let work_key = issue_review_work_key(
            reviewed,
            IssueReviewKindV1::PreMerge,
            &sha.to_ascii_lowercase(),
        );
        let mut stmt = self.conn.prepare(PRE_MERGE_ASSIGNMENTS_SQL)?;
        let rows = stmt
            .query_map(params![project.to_string(), work_key], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (assignment, state, verdict, blocking) in rows {
            let verdict = verdict
                .as_deref()
                .map(|v| effective_review_verdict(v, blocking));
            let hold = PreMergeReviewHold::from_assignment(id(&assignment)?, state, verdict);
            if hold.is_some() {
                return Ok(hold);
            }
        }
        Ok(None)
    }

    fn record_issue_worker_notice(
        &self,
        result: &IssueWorkerLanding,
        detail: &str,
        entry: Option<Uuid>,
        review_hold: Option<Uuid>,
        receipt_hold: bool,
    ) -> Result<Option<Uuid>> {
        let Some(project) = result.worker.project_id else {
            return Ok(None);
        };
        let tx = self.conn.unchecked_transaction()?;
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok(None);
        };
        if config.current_session_id.is_none() || config.is_revoked() {
            return Ok(None);
        }
        let subject = format!("{ISSUE_WORKER_RESULT_PREFIX}{}", result.worker.id);
        let version = match review_hold {
            Some(review) => format!("{}:review:{review}", result.version()),
            None if receipt_hold => format!("{}:receipt:{}", result.version(), result.review_token),
            None => result.version(),
        };
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices WHERE project_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![project.to_string(),subject,version], |row|row.get(0))?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        let (job, _, _) = self.manager_action_watch_identity(&config);
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut state = json!({"record_kind":"issue_worker_result_ready","worker":result.worker.id,
            "issue":result.issue_number,"entry_id":entry,"detail":detail});
        if let Some(review) = review_hold {
            state["review_hold"] = json!(review);
        }
        tx.execute(
            "INSERT INTO harness_manager_notices
             (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
              source_session_id,recipient_session_id,kind,subject_id,subject_version,state_json,recorded_at,queued_at)
             VALUES(?1,?2,?3,?4,?5,NULL,'to_manager',?6,?4,'ledger_change',?7,?8,?9,?10,?10)",
            params![Uuid::new_v4().to_string(),job.to_string(),project.to_string(),config.manager_session_id.to_string(),
                config.row_version,result.worker.id.to_string(),subject,version,
                serde_json::to_string(&state)?,now])?;
        self.refresh_manager_notice_job(job)?;
        tx.commit()?;
        Ok(Some(job))
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    fn plan(store: &Store, sql: &str) -> Vec<String> {
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let nulls = vec![rusqlite::types::Value::Null; statement.parameter_count()];
        statement
            .query_map(rusqlite::params_from_iter(nulls), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    /// #6543: the discovery read runs under the Store lock on every reconcile
    /// pass. It starts from the project's open Issues and seeks each Issue's
    /// operations by the issue-binding expression index (both the bound
    /// operation and the newer-operation fence), never walking every operation
    /// of the project by its scope index and parsing each payload.
    #[test]
    fn issue_worker_landings_seek_operations_by_issue_binding_6543() {
        let store = Store::open_in_memory().unwrap();
        let lines = plan(&store, ISSUE_WORKER_LANDINGS_SQL);
        let joined = lines.join("\n");
        let seeks = lines
            .iter()
            .filter(|line| {
                line.contains("USING INDEX issue_board_operation_binding (<expr>=?")
                    && (line.starts_with("SEARCH o ") || line.starts_with("SEARCH n "))
            })
            .count();
        assert_eq!(
            seeks, 2,
            "both operation reads seek the binding index:\n{joined}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("harness_manager_v2_operation_scope")
                    || line.starts_with("SCAN o")
                    || line.starts_with("SCAN n ")),
            "no operation read walks the project scope:\n{joined}"
        );
    }
}
