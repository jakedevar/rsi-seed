//! Durable daemon-owned agent jobs (#1002 slice 1).
//!
//! One row per submitted job. The job itself runs in a `systemd-run --user`
//! unit outside every session scope; this table is the typed record. Settlement
//! CASes `running -> terminal` and, in the same transaction, inserts the single
//! owner wake (`scheduled_jobs`, mode `resume`), so a second settle (a poll
//! racing a restart reconcile) writes nothing.

use super::scheduled_jobs::insert_scheduled_job_conn;
use super::{BoardCommit, BoardNotes, Store};
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::agent_job_compact::{
    WAKE_MAX_DETAIL_CHARS, WAKE_MAX_FAILING_TESTS, tail_chars, wake_receipt,
};
use rsi_common::agent_jobs::{
    AgentJobResultV1, AgentJobV1, JOB_HELD_FOR_DEPLOY, JOB_KEY_CONFLICT, JOB_QA_LANE_LIMIT,
    JOB_QA_LANE_MAX_RUNNING, JobKind, JobParams, JobState, JobWake,
};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use uuid::Uuid;

/// #1185/#6516: the window is a `sequence` range under the `(state, sequence)`
/// index, so only the newest `?1` sequence numbers are read, never the table.
const RECENT_SCOPED_TARGET_PEAKS_SQL: &str = "SELECT \
     json_extract(result_json, '$.target_disk_usage.peak_bytes') FROM agent_jobs \
     WHERE state IN ('succeeded','failed') \
     AND sequence > (SELECT MAX(sequence) FROM agent_jobs) - ?1 \
     AND json_extract(params_json, '$.scoped_test') IS NOT NULL AND \
     json_extract(result_json, '$.target_disk_usage.peak_bytes') IS NOT NULL \
     ORDER BY sequence DESC LIMIT ?2";

// The provisional number is assigned at landing.
// RSI-RELEASED-MIGRATION-BEGIN: agent-jobs-migration
/// Provisional schema version of the agent job catalog; the lander renumbers it.
pub(crate) const AGENT_JOBS_SCHEMA_VERSION: i32 = 144;

const CATALOG: &str = "CREATE TABLE agent_jobs (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE CHECK(rsi_uuid_is_canonical(id)),
    owner_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(owner_session_id)),
    project_id TEXT CHECK(project_id IS NULL OR rsi_uuid_is_canonical(project_id)),
    kind TEXT NOT NULL CHECK(kind IN ('test','build','landing','cloud_gate')),
    name TEXT CHECK(name IS NULL OR length(name)>0),
    params_json TEXT NOT NULL CHECK(json_valid(params_json)),
    cwd TEXT NOT NULL CHECK(length(cwd)>0),
    unit_name TEXT NOT NULL UNIQUE CHECK(length(unit_name)>0),
    log_path TEXT NOT NULL CHECK(length(log_path)>0),
    status_path TEXT NOT NULL CHECK(length(status_path)>0),
    state TEXT NOT NULL CHECK(state IN ('running','succeeded','failed','lost')),
    exit_code INTEGER,
    result_json TEXT CHECK(result_json IS NULL OR json_valid(result_json)),
    idempotency_key TEXT CHECK(idempotency_key IS NULL OR length(idempotency_key)>0),
    wake_job_id TEXT UNIQUE CHECK(wake_job_id IS NULL OR rsi_uuid_is_canonical(wake_job_id)),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    finished_at TEXT CHECK(finished_at IS NULL OR rsi_rfc3339_nanos_is_canonical(finished_at)),
    row_version INTEGER NOT NULL CHECK(row_version>0)
);
CREATE UNIQUE INDEX agent_jobs_owner_key ON agent_jobs(owner_session_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX agent_jobs_by_state ON agent_jobs(state, sequence);
CREATE INDEX agent_jobs_by_owner ON agent_jobs(owner_session_id, sequence);
CREATE TRIGGER agent_jobs_no_delete BEFORE DELETE ON agent_jobs BEGIN SELECT RAISE(ABORT,'agent jobs are append only'); END;
CREATE TRIGGER agent_jobs_terminal_immutable BEFORE UPDATE ON agent_jobs WHEN OLD.state IN ('succeeded','failed','lost') BEGIN SELECT RAISE(ABORT,'terminal agent jobs are immutable'); END;";

/// Catalog objects, for the fixture rewind and presence assertions.
#[cfg(test)]
pub(crate) const CATALOG_OBJECTS: [(&str, &str); 6] = [
    ("table", "agent_jobs"),
    ("index", "agent_jobs_owner_key"),
    ("index", "agent_jobs_by_state"),
    ("index", "agent_jobs_by_owner"),
    ("trigger", "agent_jobs_no_delete"),
    ("trigger", "agent_jobs_terminal_immutable"),
];

pub(crate) fn apply_migration(store: &Store, version: i32) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let prior: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if prior != version - 1 {
        return Err(DaemonError::Store(format!(
            "agent jobs require V{}, found V{prior}",
            version - 1
        )));
    }
    tx.execute_batch(CATALOG)?;
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: agent-jobs-migration

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

/// Hand live jobs and rolling-queue outcomes to a proven successor of the same manager seat. Callers
/// validate seat custody and hold the publication transaction; ordinary scope
/// edits and uncommitted continuation rows never call this helper. Seat
/// transitions call `manager_obligations::transfer_manager_obligations_on`,
/// which runs this and then carries the rest of the seat's durable result
/// and predicate obligations (#2471).
pub(crate) fn transfer_manager_jobs_on(
    conn: &rusqlite::Connection,
    predecessor: Uuid,
    successor: Uuid,
) -> Result<usize> {
    if conn.is_autocommit() {
        return Err(DaemonError::Store(
            "manager job transfer requires a transaction".into(),
        ));
    }
    if predecessor == successor {
        return Ok(0);
    }
    let old = predecessor.to_string();
    let new = successor.to_string();
    // Replay identity is (owner, key). Refuse the whole seat publication if
    // transferring a live job would make a successor's key ambiguous.
    let conflict: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_jobs live
         JOIN agent_jobs prior ON prior.owner_session_id=?2
           AND prior.idempotency_key=live.idempotency_key
         WHERE live.owner_session_id=?1 AND live.state IN ('queued','running'))",
        params![old, new],
        |row| row.get(0),
    )?;
    if conflict {
        return Err(DaemonError::InvalidParam(
            "manager_job_transfer_key_conflict".into(),
        ));
    }
    // Queue outcomes follow the same proven project/portfolio succession,
    // even when the outgoing seat owns no live daemon job.
    super::rolling_queue::transfer_manager_queue_wakes_on(conn, predecessor, successor)?;
    let moved = conn.execute(
        "UPDATE agent_jobs SET owner_session_id=?2,row_version=row_version+1
         WHERE owner_session_id=?1 AND state IN ('queued','running')",
        params![old, new],
    )?;
    // Batch waits, predicate waits and outcome wakes follow in
    // `manager_obligations::transfer_manager_obligations_on` (#2471).
    Ok(moved)
}

/// Everything the submit verb resolves before the store write.
#[derive(Debug, Clone)]
pub struct NewAgentJob {
    pub id: Uuid,
    pub owner_session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: Option<String>,
    pub params: JobParams,
    pub cwd: String,
    pub unit_name: String,
    pub log_path: String,
    pub status_path: String,
    pub idempotency_key: Option<String>,
    /// Per-job completion wake policy (#1006).
    pub wake: JobWake,
}

/// #7377: the `params_json` key that records [`job_request_digest`] of the
/// caller's request (decoded away like `wake` and `held`).
pub(crate) const REQUEST_DIGEST_KEY: &str = "request_digest";

/// #7377: the identity of a submit request for idempotent replay: a digest of
/// the typed params exactly as the caller sent them, before the daemon stamps
/// a default timeout or normalizes anything (pins a symbolic base, fits a
/// recipe or profile timeout cap, pins a cloud tool). A retry is compared by
/// what the caller sent, so it replays even when an input of the normalization
/// (the operator's default timeout, a recipe cap, the commit a base names)
/// changed between attempts, and a request that differs in any param is still
/// the conflict.
#[must_use]
pub fn job_request_digest(params: &JobParams) -> String {
    use sha2::{Digest, Sha256};
    // Typed params serialize deterministically (struct field order, no
    // hash maps), so equal requests always give equal digests.
    let bytes = serde_json::to_vec(params).unwrap_or_default();
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// What a submit offers for replay comparison.
#[derive(Debug, Clone, Copy)]
pub struct JobReplayRequest<'a> {
    /// The params the insert would store (after normalization at insert time;
    /// as the request stands for the early lookup).
    pub params: &'a JobParams,
    /// [`job_request_digest`] of the caller's request, when known.
    pub request_digest: Option<&'a str>,
    pub name: Option<&'a str>,
    pub wake: JobWake,
}

/// How a stored job relates to a replay request under the same key.
enum ReplayMatch {
    Exact,
    Conflict,
    /// The stored row predates the request digest and its params differ from
    /// the not-yet-normalized request: only the insert, on normalized params,
    /// can decide.
    Undecided,
}

/// The stored job an exact retry replays; a key held by a different request is
/// the typed conflict. With `defer_undecided` (the early, pre-normalization
/// lookup) a legacy row whose params differ is `Ok(None)`, left to the insert.
fn replay_in(
    conn: &rusqlite::Connection,
    owner: Uuid,
    key: &str,
    request: JobReplayRequest<'_>,
    defer_undecided: bool,
) -> Result<Option<AgentJobRow>> {
    let existing = conn
        .query_row(
            &format!(
                "SELECT {COLUMNS}, json_extract(params_json, '$.request_digest') \
                 FROM agent_jobs WHERE owner_session_id=?1 AND idempotency_key=?2"
            ),
            params![owner.to_string(), key],
            |row| Ok((map_row(row)?, row.get::<_, Option<String>>(15)?)),
        )
        .optional()?;
    let Some((row, stored_digest)) = existing else {
        return Ok(None);
    };
    let same_request = match (stored_digest.as_deref(), request.request_digest) {
        (Some(stored), Some(sent)) => {
            if stored == sent {
                ReplayMatch::Exact
            } else {
                ReplayMatch::Conflict
            }
        }
        _ if row.job.params == *request.params => ReplayMatch::Exact,
        _ if defer_undecided => ReplayMatch::Undecided,
        _ => ReplayMatch::Conflict,
    };
    let same_envelope = row.job.name.as_deref() == request.name && row.job.wake == request.wake;
    match same_request {
        ReplayMatch::Exact if same_envelope => Ok(Some(row)),
        ReplayMatch::Undecided if same_envelope => Ok(None),
        _ => Err(DaemonError::InvalidParam(JOB_KEY_CONFLICT.into())),
    }
}

/// One job plus the daemon-private status file path.
#[derive(Debug, Clone)]
pub struct AgentJobRow {
    pub job: AgentJobV1,
    pub status_path: String,
}

// #9215: the columns the scratch sweep reads from one job row.
#[derive(Debug, Clone)]
pub struct AgentJobScratchFacts {
    pub id: Uuid,
    pub state: JobState,
    pub unit_name: String,
    pub log_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRestartRetryOutcome {
    Retried(Uuid),
    AlreadySettled,
    FallbackSettle,
}

#[derive(Debug)]
pub struct AgentJobRead {
    pub job: AgentJobV1,
    pub issue_selected_only: bool,
}

/// #2278: the `params_json` key that records the deploy which stopped a running
/// test job and put it back in the queue (decoded away like `wake` and `held`).
pub(crate) const REQUEUED_BY_DEPLOY_KEY: &str = "requeued_by_deploy";

/// #3554: the `params_json` key that records the deploy whose restart a running
/// job survived (decoded away like `requeued_by_deploy`).
pub(crate) const SURVIVED_DEPLOY_KEY: &str = "survived_deploy";

const COLUMNS: &str = "id, owner_session_id, kind, name, params_json, cwd, unit_name, log_path, \
    status_path, state, exit_code, result_json, created_at, finished_at, started_at";

// #9145: seeks `agent_jobs_settled_cloud_qa` instead of scanning all settled jobs.
pub(crate) const SETTLED_CLOUD_QA_SWEEPS_SQL: &str = "SELECT id, owner_session_id, kind, name, params_json, cwd, unit_name, log_path, \
    status_path, state, exit_code, result_json, created_at, finished_at, started_at \
    FROM agent_jobs WHERE kind='cloud_sweep' \
    AND state IN ('succeeded','failed','lost') \
    AND COALESCE(json_extract(params_json, '$.lane'), 'qa')='qa' \
    ORDER BY sequence DESC LIMIT ?1";

fn conversion(
    index: usize,
    message: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, message.into())
}

fn parse_uuid(index: usize, value: &str) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(value).map_err(|error| conversion(index, error))
}

/// The wake policy rides in `params_json` as a `wake` key beside the typed
/// params (no column): absent means `owner`, the default. It is stripped
/// before the typed params are decoded. The daemon-selected queue reason
/// uses a `held` key; older queued rows default to the deploy reason
/// (`held_for_deploy`, #2190).
fn decode_params(text: &str) -> serde_json::Result<(JobParams, JobWake, Option<String>)> {
    let mut value: serde_json::Value = serde_json::from_str(text)?;
    let held = value
        .as_object_mut()
        .and_then(|object| object.remove("held"))
        .map(serde_json::from_value)
        .transpose()?;
    // #2278: the deploy that stopped and requeued this job; a record, not a param.
    // #7377: the request digest is replay identity, not a param either.
    if let Some(object) = value.as_object_mut() {
        object.remove(REQUEUED_BY_DEPLOY_KEY);
        object.remove(SURVIVED_DEPLOY_KEY);
        object.remove(REQUEST_DIGEST_KEY);
    }
    let wake = match value
        .as_object_mut()
        .and_then(|object| object.remove("wake"))
    {
        Some(wake) => serde_json::from_value(wake)?,
        None => JobWake::Owner,
    };
    Ok((serde_json::from_value(value)?, wake, held))
}

fn encode_params(
    params: &JobParams,
    wake: JobWake,
    held: Option<&str>,
    request_digest: Option<&str>,
) -> serde_json::Result<String> {
    let mut value = serde_json::to_value(params)?;
    if let Some(digest) = request_digest
        && let Some(object) = value.as_object_mut()
    {
        object.insert(REQUEST_DIGEST_KEY.into(), serde_json::json!(digest));
    }
    if let Some(held) = held
        && let Some(object) = value.as_object_mut()
    {
        object.insert("held".into(), serde_json::json!(held));
    }
    if wake != JobWake::Owner
        && let Some(object) = value.as_object_mut()
    {
        object.insert("wake".into(), serde_json::json!(wake));
    }
    serde_json::to_string(&value)
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<AgentJobRow> {
    let kind_text: String = row.get(2)?;
    let kind = JobKind::parse(&kind_text)
        .ok_or_else(|| conversion(2, format!("unknown job kind {kind_text}")))?;
    let state_text: String = row.get(9)?;
    let state = JobState::parse(&state_text)
        .ok_or_else(|| conversion(9, format!("unknown job state {state_text}")))?;
    let (params, wake, held) =
        decode_params(&row.get::<_, String>(4)?).map_err(|error| conversion(4, error))?;
    let result = row
        .get::<_, Option<String>>(11)?
        .map(|text| serde_json::from_str::<AgentJobResultV1>(&text))
        .transpose()
        .map_err(|error| conversion(11, error))?;
    Ok(AgentJobRow {
        status_path: row.get(8)?,
        job: AgentJobV1 {
            id: parse_uuid(0, &row.get::<_, String>(0)?)?,
            owner_session_id: parse_uuid(1, &row.get::<_, String>(1)?)?,
            kind,
            name: row.get(3)?,
            params,
            cwd: row.get(5)?,
            unit_name: row.get(6)?,
            log_path: row.get(7)?,
            state,
            exit_code: row.get(10)?,
            result,
            created_at: row.get(12)?,
            started_at: row.get(14)?,
            finished_at: row.get(13)?,
            held: (state == JobState::Queued)
                .then(|| held.unwrap_or_else(|| JOB_HELD_FOR_DEPLOY.to_string())),
            hold: None,
            wake,
        },
    })
}

/// Human/agent-readable wake body for one terminal job.
pub fn wake_message(job: &AgentJobV1, state: JobState, result: &AgentJobResultV1) -> String {
    let mut text = format!(
        "[job] {} job {}{}: {}",
        job.kind.as_str(),
        job.id,
        job.name
            .as_deref()
            .map_or_else(String::new, |name| format!(" ({name})")),
        state.as_str()
    );
    if let Some(code) = result.exit_code {
        text.push_str(&format!("; exit_code={code}"));
    }
    if let Some(sha) = &result.landed_sha {
        text.push_str(&format!("; landed_sha={sha}"));
    }
    if let Some(refusal) = &result.refusal {
        text.push_str(&format!("; refusal={refusal}"));
    }
    if let Some(prior) = result.retry_of {
        text.push_str(&format!("; retry_of={prior}"));
    }
    // #6506: a wake is bounded; the job (`AgentGetJob`) keeps every name.
    let named = result.failing_tests.len().min(WAKE_MAX_FAILING_TESTS);
    if named > 0 {
        let names: Vec<String> = result.failing_tests[..named]
            .iter()
            .map(|name| name.chars().take(WAKE_MAX_NAME_CHARS).collect())
            .collect();
        text.push_str(&format!("; failing_tests={}", names.join(",")));
    }
    let failing_omitted =
        u64::from(result.failing_tests_omitted) + (result.failing_tests.len() - named) as u64;
    if failing_omitted > 0 {
        text.push_str(&format!("; failing_tests_omitted={failing_omitted}"));
    }
    if let Some(diff) = &result.trusted_tree_diff {
        text.push_str(&format!("; {}", diff.summary()));
    }
    if let Some(sweep) = &result.sweep {
        text.push_str(&format!(
            "; verdict={}; sha={}; results_dir={}",
            sweep.verdict.as_str(),
            sweep.sha,
            sweep.results_dir
        ));
        for (label, names) in [
            ("new_failures", &sweep.new_failures),
            ("known_failures", &sweep.known_failures),
        ] {
            if names.is_empty() {
                continue;
            }
            let kept = names.len().min(WAKE_MAX_FAILING_TESTS);
            text.push_str(&format!("; {label}={}", names[..kept].join(",")));
            if kept < names.len() {
                text.push_str(&format!("; {label}_omitted={}", names.len() - kept));
            }
        }
    }
    if let Some(receipt) = &result.receipt {
        // #1099, #6506: the wake carries the bounded compact receipt (the
        // verdict, head, failures and per-package status), never the whole
        // one: a scoped_test receipt is ~100 KB. The full receipt and the log
        // stay readable by job id.
        text.push_str(&format!("; receipt={}", wake_receipt(receipt)));
    }
    text.push_str(&format!("; log={}", job.log_path));
    if let Some(detail) = &result.detail {
        let tail = tail_chars(detail, WAKE_MAX_DETAIL_CHARS);
        if tail.len() < detail.len() {
            text.push_str("; detail_truncated=true");
        }
        text.push_str(&format!("; detail={tail}"));
    }
    text.push_str(
        "; read the rest with AgentGetJob fields:\"compact\" (or \"full\") by this job id",
    );
    text
}

/// A failing test name in a job wake is cut to this many characters.
const WAKE_MAX_NAME_CHARS: usize = 200;

impl Store {
    /// #1520: read an explicitly delegated, live Issue-launch binding for QA admission.
    /// Job params, titles, Issue labels and rotation lineage grant nothing.
    pub fn live_qa_lane_binding(&self, worker: Uuid) -> Result<Option<(Uuid, Uuid, Uuid)>> {
        let Some(binding @ (_, _, operation)) =
            Self::live_issue_binding_for_worker_on(&self.conn, worker)?
        else {
            return Ok(None);
        };
        Ok(self
            .manager_action_issue_binding(operation)?
            .filter(|grant| grant.qa_lane)
            .map(|_| binding))
    }

    /// Record a new `running` job. A replay of the same `(owner, key)` with the
    /// same kind, params and name returns the original job and `replayed=true`;
    /// a different request under the same key is refused.
    pub fn insert_agent_job(
        &self,
        new: &NewAgentJob,
        now: DateTime<Utc>,
    ) -> Result<(AgentJobRow, bool)> {
        self.insert_agent_job_in_state(new, now, JobState::Running)
    }

    /// [`Self::insert_agent_job`] with the initial state: `Running` (the unit
    /// is launched next) or `Queued` (held for a deploy, #1566/#2190; no unit
    /// until [`Self::start_queued_agent_job`]).
    pub fn insert_agent_job_in_state(
        &self,
        new: &NewAgentJob,
        now: DateTime<Utc>,
        state: JobState,
    ) -> Result<(AgentJobRow, bool)> {
        self.insert_agent_job_with_hold_reason(new, now, state, None)
    }

    /// Store a daemon-selected queue reason beside the wake policy, without
    /// changing the typed request or its idempotency comparison.
    pub fn insert_agent_job_with_hold_reason(
        &self,
        new: &NewAgentJob,
        now: DateTime<Utc>,
        state: JobState,
        held: Option<&str>,
    ) -> Result<(AgentJobRow, bool)> {
        self.insert_agent_job_for_request(new, now, state, held, None)
    }

    /// #7377: [`Self::insert_agent_job_with_hold_reason`] that also records
    /// `request_digest` ([`job_request_digest`] of the caller's request before
    /// any normalization) with the job. A keyed retry is then compared by that
    /// digest, so an exact resend replays even though `new.params` (normalized)
    /// differs from what the caller sent.
    pub fn insert_agent_job_for_request(
        &self,
        new: &NewAgentJob,
        now: DateTime<Utc>,
        state: JobState,
        held: Option<&str>,
        request_digest: Option<&str>,
    ) -> Result<(AgentJobRow, bool)> {
        debug_assert!(matches!(state, JobState::Queued | JobState::Running));
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let params_json = encode_params(&new.params, new.wake, held, request_digest)
            .map_err(|e| DaemonError::Store(e.to_string()))?;
        if let Some(key) = &new.idempotency_key
            && let Some(row) = replay_in(
                &tx,
                new.owner_session_id,
                key,
                JobReplayRequest {
                    params: &new.params,
                    request_digest,
                    name: new.name.as_deref(),
                    wake: new.wake,
                },
                false,
            )?
        {
            return Ok((row, true));
        }
        // #1520: serialize QA capacity with the insertion, after replay so
        // retries at capacity remain harmless. Ordinary jobs are unchanged.
        if matches!(&new.params, JobParams::Test(test) if test.qa_lane.is_some()) {
            let outstanding: u32 = tx.query_row(
                "SELECT count(*) FROM agent_jobs WHERE owner_session_id=?1
                 AND state IN ('queued','running') AND kind='test'
                 AND json_type(params_json,'$.qa_lane')='object'",
                [new.owner_session_id.to_string()],
                |row| row.get(0),
            )?;
            if outstanding >= JOB_QA_LANE_MAX_RUNNING {
                return Err(DaemonError::PolicyDenied(JOB_QA_LANE_LIMIT.into()));
            }
        }
        // Serialize job admission against target reclaim's Prepared gate.
        // The reclaimer checks running jobs in its writer transaction; a
        // later job waits until the old cache is detached or prepare abandoned.
        let reclaim_prepared: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sandbox_target_reclaim_intents i
             JOIN sandbox_custody_roots r ON r.custody_id=i.custody_id AND r.generation=i.generation
             WHERE i.state='Prepared'
               AND (r.owner_session_id=?1 OR r.sandbox_root=?2
                    OR substr(?2,1,length(r.sandbox_root)+1)=r.sandbox_root || '/'))",
            params![new.owner_session_id.to_string(), new.cwd],
            |row| row.get(0),
        )?;
        if reclaim_prepared {
            return Err(DaemonError::InvalidParam("sandbox_reclaim_prepared".into()));
        }
        tx.execute(
            "INSERT INTO agent_jobs(id, owner_session_id, project_id, kind, name, params_json, \
             cwd, unit_name, log_path, status_path, state, idempotency_key, created_at, \
             started_at, row_version) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?13,?11,?12,\
             CASE ?13 WHEN 'running' THEN ?12 END,1)",
            params![
                new.id.to_string(),
                new.owner_session_id.to_string(),
                new.project_id.map(|id| id.to_string()),
                new.params.kind().as_str(),
                new.name,
                params_json,
                new.cwd,
                new.unit_name,
                new.log_path,
                new.status_path,
                new.idempotency_key,
                stamp(now),
                state.as_str(),
            ],
        )?;
        let row = tx.query_row(
            &format!("SELECT {COLUMNS} FROM agent_jobs WHERE id=?1"),
            [new.id.to_string()],
            map_row,
        )?;
        tx.commit_noting_job_board(row.job.id)?;
        Ok((row, false))
    }

    pub fn get_agent_job(&self, id: Uuid) -> Result<Option<AgentJobRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agent_jobs WHERE id=?1"),
                [id.to_string()],
                map_row,
            )
            .optional()?)
    }

    // #9215: one query for any number of ids that reads only the columns the scratch sweep needs, so the store lock never decodes whole job rows.
    pub fn agent_job_scratch_facts(&self, ids: &[Uuid]) -> Result<Vec<AgentJobScratchFacts>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list = serde_json::to_string(&ids.iter().map(Uuid::to_string).collect::<Vec<_>>())
            .map_err(|error| DaemonError::Store(error.to_string()))?;
        let mut statement = self.conn.prepare(
            "SELECT id, state, unit_name, log_path FROM agent_jobs \
             WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = statement.query_map([list], |row| {
            let state_text: String = row.get(1)?;
            Ok(AgentJobScratchFacts {
                id: parse_uuid(0, &row.get::<_, String>(0)?)?,
                state: JobState::parse(&state_text)
                    .ok_or_else(|| conversion(1, format!("unknown job state {state_text}")))?,
                unit_name: row.get(2)?,
                log_path: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Daemon launch metadata in the existing result JSON. Settlement always
    /// carries this stamp forward; no script receipt can supply or replace it.
    pub fn record_agent_job_profile_verification(
        &self,
        id: Uuid,
        binding: &rsi_common::agent_jobs::ProfileVerificationBindingV1,
    ) -> Result<()> {
        let verification = rsi_common::agent_jobs::ProfileVerificationV1 {
            binding: binding.clone(),
            completed_commands: 0,
            warning_verdict: "pending".into(),
        };
        let value = serde_json::to_string(&verification)
            .map_err(|error| DaemonError::Store(error.to_string()))?;
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET result_json=json_set(COALESCE(result_json,'{}'), '$.profile_verification', json(?2)), row_version=row_version+1 WHERE id=?1 AND state IN ('queued','running') AND json_extract(result_json,'$.profile_verification') IS NULL",
            params![id.to_string(), value],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "profile verification requires an unstamped live job".into(),
            ));
        }
        Ok(())
    }

    /// Stamp the selected target before launch, independently of log retention.
    /// Uses the existing extensible result JSON; no schema migration is needed.
    pub fn record_agent_job_build_target(
        &self,
        id: Uuid,
        target: &rsi_common::agent_jobs::JobBuildTargetV1,
    ) -> Result<()> {
        let value =
            serde_json::to_string(target).map_err(|error| DaemonError::Store(error.to_string()))?;
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET result_json=json_set(COALESCE(result_json,'{}'), '$.build_target', json(?2)), row_version=row_version+1 WHERE id=?1 AND state IN ('queued','running') AND json_extract(result_json,'$.build_target') IS NULL",
            params![id.to_string(), value],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "build target identity requires an unstamped live job".into(),
            ));
        }
        Ok(())
    }

    pub fn record_agent_job_scoped_tool(
        &self,
        id: Uuid,
        provenance: &rsi_common::agent_jobs::ScopedToolProvenanceV1,
    ) -> Result<()> {
        let value = serde_json::to_string(provenance)
            .map_err(|error| DaemonError::Store(error.to_string()))?;
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET result_json=json_set(COALESCE(result_json,'{}'), '$.scoped_tool', json(?2)), row_version=row_version+1 WHERE id=?1 AND state='running'",
            params![id.to_string(), value],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "scoped-test provenance requires a running job".into(),
            ));
        }
        Ok(())
    }

    /// Record the running daemon's embedded cloud tree before its job launches.
    pub fn record_agent_job_trusted_tree(&self, id: Uuid, sha: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET result_json=json_set(COALESCE(result_json,'{}'), '$.trusted_tree_sha', ?2), row_version=row_version+1 WHERE id=?1 AND state='running' AND kind IN ('cloud_gate','cloud_sweep')",
            params![id.to_string(), sha],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "trusted cloud tree provenance requires a running cloud job".into(),
            ));
        }
        Ok(())
    }

    /// Record that the requested SHA's cloud tree differs from the embedded one
    /// (hub #4283). Settlement keeps the stamp like `trusted_tree_sha`.
    pub fn record_agent_job_trusted_tree_diff(
        &self,
        id: Uuid,
        diff: &rsi_common::agent_jobs::TrustedTreeDiffV1,
    ) -> Result<()> {
        let json = serde_json::to_string(diff)
            .map_err(|e| DaemonError::Store(format!("trusted tree diff: {e}")))?;
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET result_json=json_set(COALESCE(result_json,'{}'), '$.trusted_tree_diff', json(?2)), row_version=row_version+1 WHERE id=?1 AND state='running' AND kind IN ('cloud_gate','cloud_sweep')",
            params![id.to_string(), json],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(
                "trusted cloud tree difference requires a running cloud job".into(),
            ));
        }
        Ok(())
    }

    /// The project a job was recorded under (`None` for a legacy row or a
    /// job submitted outside any project), or `None` when the job is absent.
    pub fn agent_job_project(&self, id: Uuid) -> Result<Option<Uuid>> {
        let project: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT project_id FROM agent_jobs WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(project
            .flatten()
            .and_then(|project| Uuid::parse_str(&project).ok()))
    }

    /// #4529: `(before_bytes, growth_bytes)` of the newest daemon-measured
    /// disk-growth samples recorded under reservation `key`, newest first,
    /// among the newest `window` succeeded jobs. The window bounds the scan of
    /// this append-only table; older evidence simply ages out.
    pub fn recent_agent_job_disk_growth(
        &self,
        key: &str,
        window: u32,
        limit: u32,
    ) -> Result<Vec<(u64, u64)>> {
        // The key JSON-encoded exactly as serde writes it into result_json;
        // `instr` skips parsing every unrelated result.
        let needle = format!(
            "\"reservation_key\":{}",
            serde_json::Value::String(key.to_owned())
        );
        let mut statement = self.conn.prepare(
            "SELECT json_extract(result_json, '$.disk_growth.before_bytes'), \
                    json_extract(result_json, '$.disk_growth.growth_bytes') \
             FROM (SELECT sequence, result_json FROM agent_jobs \
                   WHERE state='succeeded' ORDER BY sequence DESC LIMIT ?3) \
             WHERE instr(result_json, ?1) > 0 \
               AND json_extract(result_json, '$.disk_growth.reservation_key') = ?2 \
             ORDER BY sequence DESC LIMIT ?4",
        )?;
        let rows = statement.query_map(rusqlite::params![needle, key, window, limit], |row| {
            Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?))
        })?;
        let mut samples = Vec::new();
        for row in rows {
            if let (Some(before), Some(growth)) = row?
                && let (Ok(before), Ok(growth)) = (u64::try_from(before), u64::try_from(growth))
            {
                samples.push((before, growth));
            }
        }
        Ok(samples)
    }

    /// #953: the widest growth any of the newest `window` jobs recorded under
    /// reservation `key` reached in `result.target_disk_usage`
    /// (`peak_bytes - before_bytes`), whatever state it settled in: a cold
    /// build stopped at its growth ceiling still proves it needed at least
    /// that much. `None` when no such job recorded both numbers.
    pub fn widest_agent_job_target_growth(&self, key: &str, window: u32) -> Result<Option<u64>> {
        let needle = format!(
            "\"reservation_key\":{}",
            serde_json::Value::String(key.to_owned())
        );
        let widest: Option<i64> = self.conn.query_row(
            "SELECT MAX(json_extract(result_json, '$.target_disk_usage.peak_bytes') \
                      - json_extract(result_json, '$.target_disk_usage.before_bytes')) \
             FROM (SELECT result_json FROM agent_jobs \
                   WHERE result_json IS NOT NULL ORDER BY sequence DESC LIMIT ?3) \
             WHERE instr(result_json, ?1) > 0 \
               AND json_extract(result_json, '$.target_disk_usage.reservation_key') = ?2 \
               AND json_extract(result_json, '$.target_disk_usage.before_bytes') IS NOT NULL \
               AND json_extract(result_json, '$.target_disk_usage.peak_bytes') \
                   >= json_extract(result_json, '$.target_disk_usage.before_bytes')",
            rusqlite::params![needle, key, window],
            |row| row.get(0),
        )?;
        Ok(widest.and_then(|bytes| u64::try_from(bytes).ok()))
    }

    /// #1185: the sampled target peak of the newest `limit` finished scoped
    /// tests among the jobs of the newest `window` sequence numbers, any
    /// outcome (a stopped run's peak is a lower bound), newest first. The
    /// sequence range is a bounded index seek (#6516).
    pub fn recent_scoped_target_peaks(&self, window: u32, limit: u32) -> Result<Vec<u64>> {
        let mut statement = self.conn.prepare(RECENT_SCOPED_TARGET_PEAKS_SQL)?;
        let rows =
            statement.query_map(params![window, limit], |row| row.get::<_, Option<i64>>(0))?;
        let mut peaks = Vec::new();
        for row in rows {
            peaks.extend(row?.and_then(|peak| u64::try_from(peak).ok()));
        }
        Ok(peaks)
    }

    /// #7306: the job an exact retry of `(owner, key)` replays, read with no
    /// write and no custody. `Ok(None)` when the key is unused; the same
    /// `job_idempotency_key_conflict` the insert raises when the key names a job
    /// with another request, name or wake. The submit verb calls it before any
    /// mutable sandbox-custody admission, so an accepted job's receipt is never
    /// hidden behind a busy custody stripe.
    ///
    /// #7377: `request.params` are not normalized yet, so they are compared
    /// only with a row that carries no request digest (stored before #7377);
    /// when they differ there, the lookup is `Ok(None)` and the insert decides
    /// on normalized params. A row with a digest is compared by digest.
    pub fn replay_agent_job(
        &self,
        owner: Uuid,
        key: &str,
        request: JobReplayRequest<'_>,
    ) -> Result<Option<AgentJobRow>> {
        replay_in(&self.conn, owner, key, request, true)
    }

    /// The newest job recorded under `key`, whichever session owns it. A
    /// satellite finds a hub QA run (#2120) by its run key even after the
    /// owning seat rotated; callers use keys that embed a unique run id.
    pub fn find_agent_job_by_key(&self, key: &str) -> Result<Option<AgentJobRow>> {
        Ok(self
            .conn
            .query_row(
                // sql-dynamic-ok: static column list; the key is a bound parameter
                &format!(
                    "SELECT {COLUMNS} FROM agent_jobs WHERE idempotency_key=?1 \
                     ORDER BY sequence DESC LIMIT 1"
                ),
                [key],
                map_row,
            )
            .optional()?)
    }

    /// Newest first, scoped to one owner.
    pub fn list_agent_jobs(&self, owner: Uuid, limit: usize) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE owner_session_id=?1 \
             ORDER BY sequence DESC LIMIT ?2"
        ))?;
        let rows = statement
            .query_map(params![owner.to_string(), limit as i64], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// #2470: whose jobs `caller` may read besides its own, because it holds
    /// the current manager seat. Returns the seat's published rotation
    /// predecessors (never `caller`) and, for a project seat, the project the
    /// job rows must also name. `None` for every caller that is not the live
    /// seat of a project, area node or portfolio node: a stale predecessor, a
    /// worker, a foreign or revoked manager. Read authority only; the job
    /// rows, their owner and the cancel rule are untouched.
    pub fn manager_job_seat_reach(
        &self,
        caller: Uuid,
    ) -> Result<Option<(Vec<Uuid>, Option<Uuid>)>> {
        let portfolio_node = if self.portfolio_seat_grant(caller)?.is_some() {
            self.portfolio_seat_node(caller)?
        } else {
            None
        };
        if let Some(node) = portfolio_node {
            // #6514: no hop bound (a 64-hop cap hid a long-rotated seat's own
            // predecessors' jobs); a cycle is logged and ends the walk, which
            // only narrows what the seat reads.
            let mut owners = Vec::new();
            let mut seen = std::collections::HashSet::from([caller]);
            let mut cursor = self.get_session(caller)?.and_then(|row| row.continued_from);
            while let Some(member) = cursor {
                if !seen.insert(member) {
                    tracing::warn!(%caller, revisited = %member, "continued_from_cycle: manager job seat reach revisits a session");
                    break;
                }
                if self.portfolio_seat_node(member)? != Some(node) {
                    break;
                }
                owners.push(member);
                cursor = self.get_session(member)?.and_then(|row| row.continued_from);
            }
            return Ok(Some((owners, None)));
        }
        let Some(project) = self.get_session(caller)?.and_then(|row| row.project_id) else {
            return Ok(None);
        };
        let project_seat = self.get_harness_manager(project)?.is_some_and(|config| {
            config.current_session_id == Some(caller) && !config.is_revoked()
        });
        if !project_seat && self.manager_area_authority_current(caller)?.is_none() {
            return Ok(None);
        }
        let Some(lineage) = self.project_seat_lineage(project, caller)? else {
            return Ok(None);
        };
        let owners = lineage.into_iter().filter(|id| *id != caller).collect();
        Ok(Some((owners, Some(project))))
    }

    /// #132: whether job `id` belongs to a published rotation predecessor of
    /// the live manager seat `caller` in the seat's own project (or portfolio
    /// node). The one observer rule behind `get_agent_job_for_reader` and the
    /// `jobs_terminal` watch authorization, so read, list and watch agree.
    /// Observation only: the job row and its owner are never changed, and no
    /// control (cancel) authority follows from it.
    pub(crate) fn seat_predecessor_job_observable(&self, caller: Uuid, id: Uuid) -> Result<bool> {
        let job: Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT owner_session_id, project_id FROM agent_jobs WHERE id=?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((owner, job_project)) = job else {
            return Ok(false);
        };
        let Ok(owner) = Uuid::parse_str(&owner) else {
            return Ok(false);
        };
        let Some((predecessors, project)) = self.manager_job_seat_reach(caller)? else {
            return Ok(false);
        };
        let project_matches = project.is_none_or(|p| job_project == Some(p.to_string()));
        Ok(project_matches && predecessors.contains(&owner))
    }

    /// #132: whether `owner` may name job `id` in a `jobs_terminal` watch: its
    /// own job in any state, or a job that already settled under a published
    /// rotation predecessor of its live seat (a job that finished before the
    /// successor was published keeps its original owner and receipt). A live
    /// predecessor job is not watchable here: succession already moved it.
    /// #584: an explicit Issue-worker successor may also watch unsettled
    /// predecessor test/build jobs; those keep their original owner.
    pub(crate) fn job_watchable_by(&self, owner: Uuid, id: Uuid) -> Result<bool> {
        let job: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT owner_session_id, state FROM agent_jobs WHERE id=?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((job_owner, state)) = job else {
            return Ok(false);
        };
        if job_owner == owner.to_string() {
            return Ok(true);
        }
        if self.worker_predecessor_job_observable(owner, id)? {
            return Ok(true);
        }
        if matches!(state.as_str(), "queued" | "running") {
            return Ok(false);
        }
        self.seat_predecessor_job_observable(owner, id)
    }

    /// #2470: `get_agent_job` for a reader. The owner always reads its own
    /// job; the current manager seat also reads (a) a job a published rotation
    /// predecessor of the seat owned in this project (or, for a portfolio
    /// seat, under the same node), settled or not, and (b) a job owned by a
    /// session inside its live manager scope, such as a worker's receipt.
    /// #7295: a live portfolio seat also reads a covered project's manager-seat `test`/`build` job.
    /// #584: explicit Issue-worker continuations read their scoped predecessor
    /// test/build evidence, without changing ownership or acceptance custody.
    // #7485: a worker assigned to an Issue also reads the test/build jobs their owners selected there.
    pub fn get_agent_job_for_reader(
        &self,
        caller: Uuid,
        id: Uuid,
        launch_active: bool,
    ) -> Result<Option<AgentJobRead>> {
        let Some(row) = self.get_agent_job(id)? else {
            return Ok(None);
        };
        let owner = row.job.owner_session_id;
        let mut row = AgentJobRead {
            job: row.job,
            issue_selected_only: false,
        };
        if owner == caller {
            return Ok(Some(row));
        }
        if self.seat_predecessor_job_observable(caller, id)? {
            return Ok(Some(row));
        }
        if launch_active && self.worker_predecessor_job_observable(caller, id)? {
            return Ok(Some(row));
        }
        if self.portfolio_seat_reads_manager_seat_job(caller, &row.job)? {
            return Ok(Some(row));
        }
        if self
            .manager_session_control_scope(caller, owner, false)?
            .is_some()
        {
            return Ok(Some(row));
        }
        // #604: a review worker (launched with `review_of`) reads the
        // implementer's verification jobs, read only.
        if launch_active && self.review_worker_may_read_job(caller, id, owner)? {
            return Ok(Some(row));
        }
        if self.assigned_worker_may_read_selected_job(caller, id, launch_active)? {
            row.issue_selected_only = true;
            return Ok(Some(row));
        }
        Ok(None)
    }

    // #7295: read only, since a PM seat has no Epic above it for `manager_session_control_scope`.
    fn portfolio_seat_reads_manager_seat_job(
        &self,
        caller: Uuid,
        job: &AgentJobV1,
    ) -> Result<bool> {
        if !matches!(job.kind, JobKind::Test | JobKind::Build) {
            return Ok(false);
        }
        let Some(project) = self.agent_job_project(job.id)? else {
            return Ok(false);
        };
        if !self
            .portfolio_seat_grant(caller)?
            .is_some_and(|grant| grant.project_ids.contains(&project))
        {
            return Ok(false);
        }
        self.global_seat_reads_manager_seat(caller, job.owner_session_id)
    }

    // #8165: own job, or one its owner named on the open Issue the caller is assigned to.
    pub fn get_agent_job_for_log_reader(
        &self,
        caller: Uuid,
        id: Uuid,
        launch_active: bool,
    ) -> Result<Option<AgentJobRead>> {
        let Some(read) = self.get_agent_job_for_reader(caller, id, launch_active)? else {
            return Ok(None);
        };
        let allowed = read.issue_selected_only
            || read.job.owner_session_id == caller
            || self.assigned_worker_may_read_selected_job(caller, id, launch_active)?;
        Ok(allowed.then_some(read))
    }

    /// #2470: `list_agent_jobs` for a reader: the caller's own jobs plus those
    /// of its seat's published rotation predecessors, newest first.
    pub fn list_agent_jobs_for_reader(
        &self,
        caller: Uuid,
        limit: usize,
    ) -> Result<Vec<AgentJobRow>> {
        let worker_predecessors = self.worker_job_predecessors(caller)?;
        let (owners, project) = self
            .manager_job_seat_reach(caller)?
            .unwrap_or((Vec::new(), None));
        let workers = serde_json::to_string(&worker_predecessors.iter().map(|s|
            serde_json::json!({"owner":s.id,"project":s.project_id,"cwd":s.sandbox_root}))
            .collect::<Vec<_>>())?;
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE owner_session_id=?1 \
             OR (owner_session_id IN (SELECT value FROM json_each(?2)) \
                 AND (?3 IS NULL OR project_id=?3)) \
             OR (kind IN ('test','build') AND EXISTS(SELECT 1 FROM json_each(?4) p \
                 WHERE owner_session_id=json_extract(p.value,'$.owner') \
                   AND project_id=json_extract(p.value,'$.project') \
                   AND cwd=json_extract(p.value,'$.cwd'))) \
             ORDER BY sequence DESC LIMIT ?5"
        ))?;
        let owners = serde_json::to_string(&owners)
            .map_err(|error| DaemonError::Store(format!("job reader owners: {error}")))?;
        let rows = statement
            .query_map(
                params![
                    caller.to_string(),
                    owners,
                    project.map(|id| id.to_string()),
                    workers,
                    limit as i64
                ],
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// #3038: the jobs `owner` submitted that are still `queued` or `running`,
    /// oldest first.
    pub fn list_open_agent_jobs_for_owner(&self, owner: Uuid) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE owner_session_id=?1 \
             AND state IN ('queued','running') ORDER BY sequence"
        ))?;
        let rows = statement
            .query_map(params![owner.to_string()], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every job still `queued` or `running`, oldest first (#646: reclaim must
    /// not take a build target a job is about to use).
    pub fn list_open_agent_jobs(&self) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE state IN ('queued','running') \
             ORDER BY sequence"
        ))?;
        let rows = statement
            .query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// #4231: the `cloud_sweep` jobs that settled `succeeded` at or after
    /// `since`, oldest first (the QA loop reads their GREEN verdicts).
    pub fn list_succeeded_cloud_sweeps_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<AgentJobRow>> {
        // sql-dynamic-ok: static column list; the cut-off is a bound parameter
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE state='succeeded' \
             AND kind='cloud_sweep' AND finished_at>=?1 ORDER BY sequence"
        ))?;
        let rows = statement
            .query_map(
                params![since.to_rfc3339_opts(SecondsFormat::Nanos, true)],
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_settled_cloud_qa_sweeps(&self, limit: usize) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(SETTLED_CLOUD_QA_SWEEPS_SQL)?;
        let rows = statement
            .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn cloud_qa_lane_state(
        &self,
        now: DateTime<Utc>,
    ) -> Result<rsi_common::cloud_qa_lane::CloudQaLaneState> {
        use rsi_common::cloud_qa_lane::{HISTORY_LIMIT, lane_state};
        let jobs: Vec<_> = self
            .list_settled_cloud_qa_sweeps(HISTORY_LIMIT)?
            .into_iter()
            .map(|row| row.job)
            .collect();
        Ok(lane_state(
            &jobs,
            rsid_core::cloud_qa_lane_window::current_hours(),
            now,
        ))
    }

    /// Every job still `running`, oldest first (the runner's poll set).
    pub fn list_running_agent_jobs(&self) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE state='running' ORDER BY sequence"
        ))?;
        let rows = statement
            .query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every job still `queued` behind a deploy drain, oldest first.
    pub fn list_queued_agent_jobs(&self) -> Result<Vec<AgentJobRow>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_jobs WHERE state='queued' ORDER BY sequence"
        ))?;
        let rows = statement
            .query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Whether `owner` has a job that is still `queued` or `running` and was
    /// submitted with the default `owner` wake policy (#2262). Its settlement
    /// inserts the owner's resume wake, so the session's turn may end now and
    /// still continue; the wake row does not exist until then. A `wake: none`
    /// job never resumes the session and does not count.
    pub fn session_has_live_owner_wake_job(&self, owner: Uuid) -> Result<bool> {
        let own: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_jobs WHERE owner_session_id=?1 \
                 AND state IN ('queued','running') \
                 AND COALESCE(json_extract(params_json,'$.wake'),'owner')='owner')",
                [owner.to_string()],
                |row| row.get(0),
            )
            .map_err(DaemonError::Database)?;
        if own {
            return Ok(true);
        }
        for predecessor in self.worker_job_predecessors(owner)? {
            for row in self.list_open_agent_jobs_for_owner(predecessor.id)? {
                if row.job.wake == JobWake::Owner
                    && self.worker_predecessor_job_observable(owner, row.job.id)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// #2476: the session's wake for a job that just settled is in flight. A
    /// `when.jobs_terminal` wake (or the owner wake a settlement inserts) is
    /// consumed when it fires, and the session stays `Completed` until the
    /// resume turn starts, so for that window it has neither an armed wake nor a
    /// live job although the daemon is about to resume it. True when `owner` has
    /// a job that reached a terminal state after the session's last assistant
    /// message (the turn that parked on it) and within `grace` of `now`. The
    /// grace bounds a resume that never arrives; with no assistant message
    /// recorded nothing can be compared and the answer is false.
    pub fn session_job_settled_since_last_turn(
        &self,
        owner: Uuid,
        now: DateTime<Utc>,
        grace: chrono::Duration,
    ) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_jobs j WHERE j.owner_session_id=?1 \
                 AND j.state NOT IN ('queued','running') AND j.finished_at IS NOT NULL \
                 AND COALESCE(json_extract(j.params_json,'$.wake'),'owner')='owner' \
                 AND julianday(j.finished_at) >= julianday(?2) \
                 AND julianday(j.finished_at) > (SELECT julianday(MAX(e.created_at)) \
                      FROM conversation_events e WHERE e.session_id=?1 \
                      AND e.event_type='Message' AND e.role='Assistant'))",
                params![owner.to_string(), stamp(now - grace)],
                |row| row.get(0),
            )
            .map_err(DaemonError::Database)
    }

    /// CAS `queued -> running` and stamp `started_at`. `false` when the job
    /// was no longer queued (cancelled, or another poll started it first).
    pub fn start_queued_agent_job(&self, id: Uuid, now: DateTime<Utc>) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE agent_jobs SET state='running', started_at=?2, \
             row_version=row_version+1 WHERE id=?1 AND state='queued'",
            params![id.to_string(), stamp(now)],
        )?;
        self.conn.note_job_board_changed(id);
        Ok(changed == 1)
    }

    /// Refresh a queued job's admission reason without changing its queue or
    /// execution clocks. The live disk projection is supplied by the governor.
    pub fn set_queued_agent_job_hold_reason(&self, id: Uuid, reason: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE agent_jobs SET params_json=json_set(params_json,'$.held',?2), \
             row_version=row_version+1 WHERE id=?1 AND state='queued' \
             AND json_extract(params_json,'$.held') IS NOT ?2",
            params![id.to_string(), reason],
        )? == 1)
    }

    /// #2278: CAS `running -> queued` for a job a staged `interrupt_workers`
    /// deploy stopped. The row keeps its id, owner, params and wake policy, so
    /// the owner's single completion wake (or its `jobs_terminal` wait) fires when
    /// the rerun ends, not when the deploy stopped it. The deploy that did it is
    /// recorded under `requeued_by_deploy` and the job reads `held_for_deploy`
    /// until the hold ends. False when the job was not `running`.
    pub fn requeue_agent_job_for_deploy(&self, id: Uuid, deploy: Uuid) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(prior_json): Option<Option<String>> = tx
            .query_row(
                "SELECT result_json FROM agent_jobs WHERE id=?1 AND state='running'",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let carried = prior_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<AgentJobResultV1>(text).ok())
            .and_then(|prior| {
                let profile_verification = prior.profile_verification.map(|mut verified| {
                    verified.completed_commands = 0;
                    verified.warning_verdict = "pending".into();
                    verified
                });
                if profile_verification.is_none()
                    && prior.retry_of.is_none()
                    && prior.interruption.is_none()
                {
                    return None;
                }
                Some(AgentJobResultV1 {
                    profile_verification,
                    retry_of: prior.retry_of,
                    interruption: prior.interruption,
                    ..AgentJobResultV1::default()
                })
            })
            .map(|result| serde_json::to_string(&result))
            .transpose()
            .map_err(|e| DaemonError::Store(e.to_string()))?;
        let requeued = tx.execute(
            "UPDATE agent_jobs SET state='queued', started_at=NULL, exit_code=NULL, \
             result_json=?4, finished_at=NULL, wake_job_id=NULL, \
             params_json=json_set(params_json,'$.held',?3,'$.requeued_by_deploy',?2), \
             row_version=row_version+1 WHERE id=?1 AND state='running'",
            params![
                id.to_string(),
                deploy.to_string(),
                JOB_HELD_FOR_DEPLOY,
                carried
            ],
        )? == 1;
        if requeued {
            tx.commit_noting_job_board(id)?;
        }
        Ok(requeued)
    }

    /// #2278/#2204: the deploy that stopped and requeued job `id`, if any. The
    /// record survives the rerun, so the owner's wake can say that the receipt
    /// it carries is the rerun's, not the interrupted run's.
    pub fn agent_job_requeued_by_deploy(&self, id: Uuid) -> Result<Option<Uuid>> {
        let deploy: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(params_json,'$.requeued_by_deploy') \
                 FROM agent_jobs WHERE id=?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(deploy.and_then(|text| Uuid::parse_str(&text).ok()))
    }

    /// CAS `running -> terminal`. With `wake`, insert the owner's single resume
    /// wake in the same transaction. Returns the wake id when one was written;
    /// `None` when the job was not `running` (already settled: nothing is
    /// written) or `wake` was false.
    pub fn settle_agent_job(
        &self,
        id: Uuid,
        terminal: JobState,
        result: &AgentJobResultV1,
        wake: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<Uuid>> {
        Ok(self
            .settle_agent_job_outcome(id, terminal, result, wake, now)?
            .flatten())
    }

    /// [`Self::settle_agent_job`] that also reports a silent settlement:
    /// `None` when the job was not `running`, `Some(None)` when it settled
    /// without a wake (`wake` false, #1006), `Some(Some(id))` with the wake.
    pub fn settle_agent_job_outcome(
        &self,
        id: Uuid,
        terminal: JobState,
        result: &AgentJobResultV1,
        wake: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<Option<Uuid>>> {
        if !terminal.is_terminal() {
            return Err(DaemonError::InvalidParam(
                "job_settle_state_not_terminal".into(),
            ));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(row) = tx
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM agent_jobs WHERE id=?1 AND state IN ('queued','running')"
                ),
                [id.to_string()],
                map_row,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let result = carry_daemon_stamps(row.job.result.as_ref(), result);
        let result = &result;
        let wake_id = wake.then(Uuid::new_v4);
        let result_json =
            serde_json::to_string(result).map_err(|e| DaemonError::Store(e.to_string()))?;
        let changed = tx.execute(
            "UPDATE agent_jobs SET state=?2, exit_code=?3, result_json=?4, wake_job_id=?5, \
             finished_at=?6, row_version=row_version+1 \
             WHERE id=?1 AND state IN ('queued','running')",
            params![
                id.to_string(),
                terminal.as_str(),
                result.exit_code,
                result_json,
                wake_id.map(|id| id.to_string()),
                stamp(now)
            ],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        super::friction::note_agent_job_friction_in(&tx, &row.job, terminal, now);
        super::red_scent::note_scoped_receipt_in(&tx, &row.job, terminal, result, now);
        if let Some(wake_id) = wake_id {
            let job = row.job;
            let message = wake_message(&job, terminal, result);
            let scheduled = ScheduledJob {
                id: wake_id,
                name: format!("job-{}", job.id),
                message,
                schedule: ScheduleSpec {
                    recurrence: Recurrence::Once,
                    anchor: now,
                },
                last_fired_at: None,
                next_fire_at: now,
                enabled: true,
                working_dir: None,
                provider: None,
                model: None,
                project_id: None,
                created_at: now,
                updated_at: now,
                wake_mode: WakeMode::Resume,
                wake_session_id: Some(
                    self.worker_job_completion_recipient(job.owner_session_id, job.id)?,
                ),
            };
            insert_scheduled_job_conn(&tx, &scheduled)?;
        }
        tx.commit_noting_job_board(id)?;
        Ok(Some(wake_id))
    }

    pub fn settle_and_retry_host_restarted_job(
        &self,
        interrupted_id: Uuid,
        interrupted_result: &AgentJobResultV1,
        retry: &NewAgentJob,
        retry_result: &AgentJobResultV1,
        held: &str,
        now: DateTime<Utc>,
    ) -> Result<HostRestartRetryOutcome> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some((row, project_id)) = tx
            .query_row(
                &format!(
                    "SELECT {COLUMNS}, project_id FROM agent_jobs WHERE id=?1 AND state='running'"
                ),
                [interrupted_id.to_string()],
                |row| Ok((map_row(row)?, row.get::<_, Option<String>>(15)?)),
            )
            .optional()?
        else {
            return Ok(HostRestartRetryOutcome::AlreadySettled);
        };
        if row.job.result.as_ref().and_then(|r| r.retry_of).is_some() {
            return Ok(HostRestartRetryOutcome::FallbackSettle);
        }
        let reclaim_prepared: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sandbox_target_reclaim_intents i
             JOIN sandbox_custody_roots r ON r.custody_id=i.custody_id AND r.generation=i.generation
             WHERE i.state='Prepared'
               AND (r.owner_session_id=?1 OR r.sandbox_root=?2
                    OR substr(?2,1,length(r.sandbox_root)+1)=r.sandbox_root || '/'))",
            params![retry.owner_session_id.to_string(), retry.cwd],
            |row| row.get(0),
        )?;
        if reclaim_prepared {
            return Ok(HostRestartRetryOutcome::FallbackSettle);
        }
        let settled_result = carry_daemon_stamps(row.job.result.as_ref(), interrupted_result);
        let settled_json = serde_json::to_string(&settled_result)
            .map_err(|e| DaemonError::Store(e.to_string()))?;
        let changed = tx.execute(
            "UPDATE agent_jobs SET state='failed', exit_code=?2, result_json=?3, wake_job_id=NULL, \
             finished_at=?4, row_version=row_version+1 \
             WHERE id=?1 AND state='running'",
            params![
                interrupted_id.to_string(),
                settled_result.exit_code,
                settled_json,
                stamp(now)
            ],
        )?;
        if changed != 1 {
            return Ok(HostRestartRetryOutcome::AlreadySettled);
        }
        super::friction::note_agent_job_friction_in(&tx, &row.job, JobState::Failed, now);
        super::red_scent::note_scoped_receipt_in(
            &tx,
            &row.job,
            JobState::Failed,
            &settled_result,
            now,
        );
        let params_json = encode_params(&retry.params, retry.wake, Some(held), None)
            .map_err(|e| DaemonError::Store(e.to_string()))?;
        let retry_result_json =
            serde_json::to_string(retry_result).map_err(|e| DaemonError::Store(e.to_string()))?;
        tx.execute(
            "INSERT INTO agent_jobs(id, owner_session_id, project_id, kind, name, params_json, \
             cwd, unit_name, log_path, status_path, state, result_json, idempotency_key, \
             created_at, started_at, row_version) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'queued',?11,NULL,?12,NULL,1)",
            params![
                retry.id.to_string(),
                retry.owner_session_id.to_string(),
                project_id,
                retry.params.kind().as_str(),
                retry.name,
                params_json,
                retry.cwd,
                retry.unit_name,
                retry.log_path,
                retry.status_path,
                retry_result_json,
                stamp(now),
            ],
        )?;
        // #7313: retarget armed jobs_terminal wakes to the retry so the owner wakes once on the final attempt.
        retarget_jobs_terminal_wakes_in(&tx, interrupted_id, retry.id, now)?;
        tx.commit_noting_job_board(retry.id)?;
        Ok(HostRestartRetryOutcome::Retried(retry.id))
    }
}

fn carry_daemon_stamps(
    prior: Option<&AgentJobResultV1>,
    result: &AgentJobResultV1,
) -> AgentJobResultV1 {
    let mut result = result.clone();
    result.build_target = prior.and_then(|prior| prior.build_target.clone());
    if let Some(target) = &result.build_target {
        result.target_dir = Some(target.path.clone());
    }
    result.trusted_tree_sha = prior.and_then(|prior| prior.trusted_tree_sha.clone());
    result.trusted_tree_diff = prior.and_then(|prior| prior.trusted_tree_diff.clone());
    result.scoped_tool = prior.and_then(|prior| prior.scoped_tool.clone());
    result.retry_of = prior.and_then(|prior| prior.retry_of);
    result.interruption = prior.and_then(|prior| prior.interruption.clone());
    result.profile_verification = prior
        .and_then(|prior| prior.profile_verification.as_ref())
        .map(|prior| {
            let mut verified = prior.clone();
            if let Some(completed) = result
                .profile_verification
                .as_ref()
                .filter(|completed| completed.binding == prior.binding)
            {
                verified.completed_commands = completed.completed_commands;
                verified.warning_verdict = completed.warning_verdict.clone();
            }
            verified
        });
    result
}

fn retarget_jobs_terminal_wakes_in(
    tx: &Transaction<'_>,
    old_id: Uuid,
    new_id: Uuid,
    now: DateTime<Utc>,
) -> Result<()> {
    let old_text = old_id.to_string();
    let new_text = new_id.to_string();
    let mut stmt = tx.prepare(
        "SELECT id, json_extract(schedule_json, '$.wake_when.predicate.jobs_terminal') \
         FROM scheduled_jobs \
         WHERE enabled = 1 \
           AND json_valid(schedule_json) \
           AND json_type(schedule_json, '$.wake_when.predicate.jobs_terminal') = 'array' \
           AND EXISTS ( \
               SELECT 1 FROM json_each(schedule_json, '$.wake_when.predicate.jobs_terminal') ids \
               WHERE ids.value = ?1 \
           )",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map([&old_text], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let updated_at = stamp(now);
    for (wake_id, array_json) in rows {
        let mut ids: Vec<String> =
            serde_json::from_str(&array_json).map_err(|e| DaemonError::Store(e.to_string()))?;
        for id in &mut ids {
            if *id == old_text {
                *id = new_text.clone();
            }
        }
        let rewritten =
            serde_json::to_string(&ids).map_err(|e| DaemonError::Store(e.to_string()))?;
        tx.execute(
            "UPDATE scheduled_jobs \
             SET schedule_json = json_set(schedule_json, '$.wake_when.predicate.jobs_terminal', json(?2)), \
                 updated_at = ?3 \
             WHERE id = ?1 AND enabled = 1",
            params![wake_id, rewritten, updated_at],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::agent_jobs::{BuildCommand, BuildJobParams};

    fn store() -> Store {
        Store::open_in_memory().expect("in-memory store")
    }

    fn new_job(owner: Uuid, key: Option<&str>) -> NewAgentJob {
        let id = Uuid::new_v4();
        NewAgentJob {
            id,
            owner_session_id: owner,
            project_id: None,
            name: Some("check".into()),
            params: JobParams::Build(BuildJobParams {
                release_members: Vec::new(),
                command: BuildCommand::Check,
                package: None,
                workspace: true,
                all_targets: false,
                release: false,
                no_default_features: false,
                features: Vec::new(),
                shards: Vec::new(),
                bins: Vec::new(),
                cpu_quota_percent: None,
                sha: None,
            }),
            cwd: "/tmp/sandbox".into(),
            unit_name: format!("seed-job-{id}"),
            log_path: format!("/tmp/jobs/{id}.log"),
            status_path: format!("/tmp/jobs/{id}.status"),
            idempotency_key: key.map(str::to_string),
            wake: JobWake::Owner,
        }
    }

    fn done() -> AgentJobResultV1 {
        AgentJobResultV1 {
            exit_code: Some(0),
            ..AgentJobResultV1::default()
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_cloud_qa_lane_state_survives_a_burst_of_other_lane_sweeps() {
        use rsi_common::agent_jobs::{CloudSweepJobParams, SweepLane};
        use rsi_common::cloud_qa_lane::{HISTORY_LIMIT, SPOT_PRICE_ABOVE_CAP};
        let store = Store::open_in_memory().expect("open");
        let owner = Uuid::new_v4();
        let now = DateTime::parse_from_rfc3339("2026-11-24T00:00:00Z")
            .expect("fixed time")
            .with_timezone(&Utc);
        let later = DateTime::parse_from_rfc3339("2026-11-24T01:00:00Z")
            .expect("fixed time")
            .with_timezone(&Utc);
        let settle = |lane: SweepLane, refusal: Option<&str>| {
            let mut job = new_job(owner, None);
            job.params = JobParams::CloudSweep(CloudSweepJobParams {
                sha: "0123456789abcdef0123456789abcdef01234567".into(),
                lane,
                base: (lane == SweepLane::Scoped)
                    .then(|| "fedcba9876543210fedcba9876543210fedcba98".to_owned()),
                caps: None,
                tool: None,
            });
            store.insert_agent_job(&job, now).expect("insert");
            let result = AgentJobResultV1 {
                refusal: refusal.map(str::to_owned),
                ..AgentJobResultV1::default()
            };
            store
                .settle_agent_job(job.id, JobState::Failed, &result, false, now)
                .expect("settle");
        };
        settle(SweepLane::Qa, Some(SPOT_PRICE_ABOVE_CAP));
        for n in 0..HISTORY_LIMIT + 4 {
            settle(
                if n % 2 == 0 {
                    SweepLane::Build
                } else {
                    SweepLane::Scoped
                },
                None,
            );
        }
        let swept: Vec<_> = store
            .list_settled_cloud_qa_sweeps(HISTORY_LIMIT)
            .expect("list");
        assert_eq!(swept.len(), 1);
        let state = store.cloud_qa_lane_state(later).expect("state");
        assert_eq!(
            state.suspension().expect("suspended").failure,
            SPOT_PRICE_ABOVE_CAP
        );
    }

    /// #6506: a receipt over 100 KB yields a wake under 8 KB that names the job,
    /// its verdict and head, and where to read the rest.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_huge_receipt_wake_is_bounded_and_names_the_job() {
        let job: AgentJobV1 = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "kind": "test", "name": null, "state": "failed",
            "owner_session_id": Uuid::nil(), "unit_name": "u", "cwd": "/tmp/x",
            "log_path": "/tmp/x.log",
            "params": {"kind": "test", "scoped_test": {"base": "origin/rolling"}},
            "exit_code": 1, "result": null, "created_at": "2026-10-23T00:00:00Z",
            "finished_at": "2026-10-23T01:00:00Z", "wake": "owner",
        }))
        .unwrap();
        let names: Vec<String> = (0..200).map(|n| format!("a::b::test_{n}")).collect();
        let receipt = serde_json::json!({
            "schema": 1, "ok": false, "exit_code": 1, "head": "abc123def456",
            "failure_class": "test_failed", "merges_cleanly_onto_rolling": true,
            "failures": [{"package": "a", "kind": "test", "test": "a::b::test_0"}],
            "filters_not_run": (0..4000).map(|n| format!("pkg::module_{n}::tests::long_name_{n}")).collect::<Vec<_>>(),
            "crate_size": {"blob": "x".repeat(30_000)},
            "warnings": {"status": "ok", "packages": {"p": "y".repeat(30_000)}},
        });
        assert!(receipt.to_string().len() > 100_000);
        let result = AgentJobResultV1 {
            exit_code: Some(1),
            failure_class: Some("test_failed".into()),
            failing_tests: names,
            detail: Some("z".repeat(60_000)),
            receipt: Some(receipt),
            ..AgentJobResultV1::default()
        };
        let wake = wake_message(&job, JobState::Failed, &result);
        assert!(wake.len() < 8 * 1024, "wake is {} bytes", wake.len());
        assert!(wake.contains(&job.id.to_string()), "{wake}");
        assert!(wake.contains("\"head\":\"abc123def456\""), "{wake}");
        assert!(wake.contains("\"failure_class\":\"test_failed\""), "{wake}");
        assert!(wake.contains("a::b::test_0"), "{wake}");
        assert!(wake.contains("failing_tests_omitted=190"), "{wake}");
        assert!(
            wake.contains("filters_not_run"),
            "dropped keys are named: {wake}"
        );
        assert!(wake.contains("log=/tmp/x.log"), "{wake}");
        assert!(wake.contains("detail_truncated=true"), "{wake}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn profile_binding_is_daemon_only_immutable_and_survives_settlement() {
        use rsi_common::agent_jobs::{ProfileVerificationBindingV1, ProfileVerificationV1};
        let store = store();
        let new = new_job(Uuid::new_v4(), None);
        let now = Utc::now();
        store.insert_agent_job(&new, now).unwrap();
        let binding = ProfileVerificationBindingV1 {
            version: 1,
            head: "a".repeat(40),
            cwd: new.cwd.clone(),
            clean: true,
            profile_digest: "b".repeat(64),
            tools: vec![],
            argv: vec![],
            commands: 1,
            warning_policy: "generic".into(),
        };
        store
            .record_agent_job_profile_verification(new.id, &binding)
            .unwrap();
        assert!(
            store
                .requeue_agent_job_for_deploy(new.id, Uuid::new_v4())
                .unwrap()
        );
        let queued = store.get_agent_job(new.id).unwrap().unwrap().job;
        assert_eq!(
            queued.result.unwrap().profile_verification.unwrap().binding,
            binding
        );
        assert!(store.start_queued_agent_job(new.id, now).unwrap());
        assert!(
            store
                .record_agent_job_profile_verification(new.id, &binding)
                .is_err()
        );
        let mut forged = binding.clone();
        forged.head = "c".repeat(40);
        let report = AgentJobResultV1 {
            profile_verification: Some(ProfileVerificationV1 {
                binding: forged,
                completed_commands: 999,
                warning_verdict: "generic_command_exit".into(),
            }),
            ..done()
        };
        store
            .settle_agent_job(new.id, JobState::Succeeded, &report, false, now)
            .unwrap();
        let evidence = store
            .get_agent_job(new.id)
            .unwrap()
            .unwrap()
            .job
            .result
            .unwrap()
            .profile_verification
            .unwrap();
        assert_eq!(evidence.binding, binding);
        assert_eq!(evidence.completed_commands, 0);
        assert_eq!(evidence.warning_verdict, "pending");
        let unstamped = new_job(Uuid::new_v4(), None);
        store.insert_agent_job(&unstamped, now).unwrap();
        store
            .settle_agent_job(unstamped.id, JobState::Succeeded, &report, false, now)
            .unwrap();
        assert!(
            store
                .get_agent_job(unstamped.id)
                .unwrap()
                .unwrap()
                .job
                .result
                .unwrap()
                .profile_verification
                .is_none()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_tool_provenance_survives_settlement_and_is_refreshed_after_requeue() {
        use rsi_common::agent_jobs::{ScopedToolFileV1, ScopedToolProvenanceV1, ScopedToolSource};
        let store = store();
        let new = new_job(Uuid::new_v4(), None);
        let now = Utc::now();
        store.insert_agent_job(&new, now).unwrap();
        let mut provenance = ScopedToolProvenanceV1 {
            source: ScopedToolSource::Candidate,
            path: "/sandbox/scripts/scoped-test".into(),
            rev: Some("a".repeat(40)),
            files: vec![ScopedToolFileV1 {
                path: "/sandbox/scripts/scoped-test".into(),
                blob: Some("b".repeat(40)),
            }],
            behind_rolling: None,
        };
        store
            .record_agent_job_scoped_tool(new.id, &provenance)
            .unwrap();
        assert_eq!(
            store
                .get_agent_job(new.id)
                .unwrap()
                .unwrap()
                .job
                .result
                .unwrap()
                .scoped_tool,
            Some(provenance.clone())
        );
        let deploy = Uuid::new_v4();
        assert!(store.requeue_agent_job_for_deploy(new.id, deploy).unwrap());
        assert_eq!(
            store.get_agent_job(new.id).unwrap().unwrap().job.result,
            None
        );
        assert!(store.start_queued_agent_job(new.id, now).unwrap());
        provenance.source = ScopedToolSource::Sandbox;
        provenance.rev = Some("c".repeat(40));
        store
            .record_agent_job_scoped_tool(new.id, &provenance)
            .unwrap();
        let mut reported = done();
        let mut forged = provenance.clone();
        forged.source = ScopedToolSource::Rolling;
        reported.scoped_tool = Some(forged);
        reported.receipt = Some(serde_json::json!({"ok":true,"tool":{"source":"rolling"}}));
        store
            .settle_agent_job(new.id, JobState::Succeeded, &reported, false, now)
            .unwrap();
        let finished = store.get_agent_job(new.id).unwrap().unwrap().job;
        assert_eq!(finished.result.unwrap().scoped_tool, Some(provenance));
        assert_eq!(finished.state, JobState::Succeeded);
    }

    /// #2278: a running job a deploy stopped goes back to `queued` under its own
    /// id, owner, params and wake policy, held for the deploy, with no outcome
    /// and no wake; the deploy that did it is recorded and the job can run again.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_job_requeued_for_a_deploy_keeps_its_identity_and_names_the_deploy() {
        let store = store();
        let owner = Uuid::new_v4();
        let now = Utc::now();
        let mut new = new_job(owner, Some("k"));
        new.wake = JobWake::None;
        let (row, _) = store.insert_agent_job(&new, now).unwrap();
        let deploy = Uuid::new_v4();
        assert!(
            store
                .requeue_agent_job_for_deploy(row.job.id, deploy)
                .unwrap()
        );

        let queued = store.get_agent_job(row.job.id).unwrap().unwrap().job;
        assert_eq!(queued.state, JobState::Queued);
        assert_eq!(queued.held.as_deref(), Some(JOB_HELD_FOR_DEPLOY));
        assert_eq!(queued.owner_session_id, owner);
        assert_eq!(queued.params, new.params);
        assert_eq!(queued.wake, JobWake::None);
        assert_eq!(
            store.agent_job_requeued_by_deploy(row.job.id).unwrap(),
            Some(deploy),
            "#2204: the requeue is readable for the owner's wake"
        );
        assert_eq!(
            store.agent_job_requeued_by_deploy(Uuid::new_v4()).unwrap(),
            None
        );
        assert_eq!(queued.started_at, None);
        assert!(queued.result.is_none() && queued.finished_at.is_none());
        assert_eq!(store.deploy_cancelled_jobs(deploy).unwrap(), [row.job.id]);
        assert!(
            store
                .deploy_cancelled_jobs(Uuid::new_v4())
                .unwrap()
                .is_empty()
        );
        // A replay of the original submit still finds the one job.
        let (replayed, was_replay) = store.insert_agent_job(&new, now).unwrap();
        assert!(was_replay);
        assert_eq!(replayed.job.id, row.job.id);
        // Only a running job is requeued; the rerun starts and can end.
        assert!(
            !store
                .requeue_agent_job_for_deploy(row.job.id, deploy)
                .unwrap()
        );
        assert!(store.start_queued_agent_job(row.job.id, now).unwrap());
        assert!(
            store
                .requeue_agent_job_for_deploy(row.job.id, deploy)
                .unwrap()
        );
        assert!(store.start_queued_agent_job(row.job.id, now).unwrap());
        assert!(
            store
                .settle_agent_job(row.job.id, JobState::Succeeded, &done(), false, now)
                .unwrap()
                .is_none()
        );
        let ended = store.get_agent_job(row.job.id).unwrap().unwrap().job;
        assert_eq!(ended.state, JobState::Succeeded);
        assert_eq!(store.deploy_cancelled_jobs(deploy).unwrap(), [row.job.id]);
        assert_eq!(
            store.agent_job_requeued_by_deploy(row.job.id).unwrap(),
            Some(deploy),
            "the record outlives the rerun"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn qa_lane_admission_is_per_owner_replay_safe_and_releases_capacity() {
        let store = store();
        let owner = Uuid::new_v4();
        let qa = |owner, key| {
            let mut new = new_job(owner, Some(key));
            new.params = rsi_common::agent_jobs::AgentSubmitJobRequestV1 {
                kind: JobKind::Test,
                params: serde_json::json!({"shard":"store-01",
                    "qa_lane":{"sha":"a".repeat(40)},"timeout_minutes":90}),
                name: None,
                idempotency_key: None,
                worktree: None,
                wake: None,
                project_id: None,
                sandbox_session_id: None,
            }
            .typed_params()
            .unwrap();
            new
        };
        let first = qa(owner, "one");
        store.insert_agent_job(&first, Utc::now()).unwrap();
        store
            .insert_agent_job_in_state(&qa(owner, "two"), Utc::now(), JobState::Queued)
            .unwrap();
        assert!(
            store
                .insert_agent_job(&qa(owner, "three"), Utc::now())
                .unwrap_err()
                .to_string()
                .contains("job_qa_lane_limit")
        );
        let (replay, replayed) = store
            .insert_agent_job(&qa(owner, "one"), Utc::now())
            .unwrap();
        assert!(replayed);
        assert_eq!(replay.job.id, first.id);
        store
            .insert_agent_job(&qa(Uuid::new_v4(), "other"), Utc::now())
            .unwrap();
        store
            .insert_agent_job(&new_job(owner, None), Utc::now())
            .unwrap();
        store
            .settle_agent_job(first.id, JobState::Succeeded, &done(), false, Utc::now())
            .unwrap();
        store
            .insert_agent_job(&qa(owner, "three"), Utc::now())
            .unwrap();
        assert_eq!(store.list_running_agent_jobs().unwrap().len(), 3);
        assert_eq!(store.list_queued_agent_jobs().unwrap().len(), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_job_records_every_field_and_replays_by_key() {
        let store = store();
        let owner = Uuid::new_v4();
        let new = new_job(owner, Some("k1"));
        let (row, replayed) = store.insert_agent_job(&new, Utc::now()).expect("insert");
        assert!(!replayed);
        assert_eq!(row.job.id, new.id);
        assert_eq!(row.job.state, JobState::Running);
        assert_eq!(row.job.kind, JobKind::Build);
        assert_eq!(row.job.log_path, new.log_path);
        assert_eq!(row.status_path, new.status_path);

        let mut again = new_job(owner, Some("k1"));
        again.id = Uuid::new_v4();
        let (replay, replayed) = store.insert_agent_job(&again, Utc::now()).expect("replay");
        assert!(replayed);
        assert_eq!(replay.job.id, new.id);

        let mut different = new_job(owner, Some("k1"));
        different.name = Some("other".into());
        let error = store
            .insert_agent_job(&different, Utc::now())
            .expect_err("conflicting key");
        assert!(error.to_string().contains(JOB_KEY_CONFLICT));
    }

    /// #7377: a keyed job is replayed by the digest of the request the caller
    /// sent, whatever params the daemon stored for it; a different digest is
    /// the conflict; the digest never shows in the decoded params. A row stored
    /// without a digest (before #7377) is compared by params, and the early
    /// lookup leaves a params mismatch there to the insert instead of refusing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn keyed_jobs_replay_by_request_digest_and_legacy_rows_defer_to_the_insert_7377() {
        let store = store();
        let owner = Uuid::new_v4();
        let stored = new_job(owner, Some("digest"));
        let JobParams::Build(mut build) = stored.params.clone() else {
            panic!("a build job")
        };
        build.all_targets = true;
        let sent = JobParams::Build(build);
        let digest = job_request_digest(&sent);
        assert_eq!(digest, job_request_digest(&sent.clone()), "deterministic");
        let (row, replayed) = store
            .insert_agent_job_for_request(
                &stored,
                Utc::now(),
                JobState::Running,
                None,
                Some(&digest),
            )
            .unwrap();
        assert!(!replayed);
        assert_eq!(row.job.params, stored.params, "decoded without the digest");
        let request = |params, request_digest| JobReplayRequest {
            params,
            request_digest,
            name: Some("check"),
            wake: JobWake::Owner,
        };
        let early = store
            .replay_agent_job(owner, "digest", request(&sent, Some(&digest)))
            .unwrap()
            .expect("the sent request replays");
        assert_eq!(early.job.id, stored.id);
        let other = job_request_digest(&stored.params);
        let error = store
            .replay_agent_job(owner, "digest", request(&stored.params, Some(&other)))
            .expect_err("another request under the key");
        assert!(error.to_string().contains(JOB_KEY_CONFLICT));
        let mut again = new_job(owner, Some("digest"));
        again.id = Uuid::new_v4();
        let (replay, replayed) = store
            .insert_agent_job_for_request(
                &again,
                Utc::now(),
                JobState::Running,
                None,
                Some(&digest),
            )
            .unwrap();
        assert!(replayed);
        assert_eq!(replay.job.id, stored.id);

        let legacy = new_job(owner, Some("legacy"));
        store.insert_agent_job(&legacy, Utc::now()).unwrap();
        let undecided = store
            .replay_agent_job(owner, "legacy", request(&sent, Some(&digest)))
            .unwrap();
        assert!(undecided.is_none(), "left to the insert");
        let exact = store
            .replay_agent_job(owner, "legacy", request(&legacy.params, Some(&other)))
            .unwrap()
            .expect("equal params replay a legacy row");
        assert_eq!(exact.job.id, legacy.id);
        let renamed = JobReplayRequest {
            name: Some("other"),
            ..request(&sent, Some(&digest))
        };
        assert!(store.replay_agent_job(owner, "legacy", renamed).is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn settling_twice_inserts_exactly_one_owner_wake() {
        let store = store();
        let owner = Uuid::new_v4();
        let new = new_job(owner, None);
        store.insert_agent_job(&new, Utc::now()).expect("insert");
        let now = Utc::now();
        let wake = store
            .settle_agent_job(new.id, JobState::Succeeded, &done(), true, now)
            .expect("settle")
            .expect("first settle wakes");
        let second = store
            .settle_agent_job(new.id, JobState::Failed, &done(), true, now)
            .expect("second settle");
        assert!(second.is_none(), "a settled job must not wake again");
        let wakes: Vec<_> = store
            .list_scheduled_jobs()
            .expect("wakes")
            .into_iter()
            .filter(|job| job.wake_session_id == Some(owner))
            .collect();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].id, wake);
        assert_eq!(wakes[0].wake_mode, WakeMode::Resume);
        assert!(wakes[0].message.contains(&new.id.to_string()));
        assert!(wakes[0].message.contains("succeeded"));
        let job = store.get_agent_job(new.id).expect("get").expect("row").job;
        assert_eq!(job.state, JobState::Succeeded);
        assert_eq!(job.exit_code, Some(0));
    }

    /// #2262: only a live job with the default `owner` wake will resume its
    /// owner when it settles; a `wake: none` job, a settled job and another
    /// session's job do not count.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn live_owner_wake_job_is_found_only_for_its_owner_while_unsettled() {
        let store = store();
        let owner = Uuid::new_v4();
        assert!(!store.session_has_live_owner_wake_job(owner).expect("none"));

        let mut silent = new_job(owner, None);
        silent.wake = JobWake::None;
        store.insert_agent_job(&silent, Utc::now()).expect("insert");
        assert!(
            !store
                .session_has_live_owner_wake_job(owner)
                .expect("silent"),
            "a wake:none job never resumes its owner"
        );

        let waking = new_job(owner, None);
        store.insert_agent_job(&waking, Utc::now()).expect("insert");
        assert!(store.session_has_live_owner_wake_job(owner).expect("live"));
        assert!(
            !store
                .session_has_live_owner_wake_job(Uuid::new_v4())
                .expect("other owner")
        );

        let queued = new_job(Uuid::new_v4(), None);
        store
            .insert_agent_job_in_state(&queued, Utc::now(), JobState::Queued)
            .expect("insert queued");
        assert!(
            store
                .session_has_live_owner_wake_job(queued.owner_session_id)
                .expect("queued"),
            "a job held for a deploy still wakes its owner when it settles"
        );

        store
            .settle_agent_job(waking.id, JobState::Succeeded, &done(), true, Utc::now())
            .expect("settle");
        assert!(
            !store
                .session_has_live_owner_wake_job(owner)
                .expect("settled"),
            "once settled the wake row exists and the job no longer counts"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_settle_without_wake_writes_no_scheduled_job() {
        let store = store();
        let owner = Uuid::new_v4();
        let new = new_job(owner, None);
        store.insert_agent_job(&new, Utc::now()).expect("insert");
        let wake = store
            .settle_agent_job(new.id, JobState::Failed, &done(), false, Utc::now())
            .expect("settle");
        assert!(wake.is_none());
        assert!(
            store
                .list_scheduled_jobs()
                .expect("wakes")
                .iter()
                .all(|job| job.wake_session_id != Some(owner))
        );
        assert!(store.list_running_agent_jobs().expect("running").is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn terminal_jobs_are_immutable_and_undeletable() {
        let store = store();
        let new = new_job(Uuid::new_v4(), None);
        store.insert_agent_job(&new, Utc::now()).expect("insert");
        store
            .settle_agent_job(new.id, JobState::Lost, &done(), true, Utc::now())
            .expect("settle");
        assert!(
            store
                .conn
                .execute("UPDATE agent_jobs SET state='running'", [])
                .is_err()
        );
        assert!(store.conn.execute("DELETE FROM agent_jobs", []).is_err());
    }

    /// #1333: a lost job is friction; a failed build is ordinary iteration.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn lost_jobs_record_friction_and_failed_builds_do_not() {
        let store = store();
        let owner = Uuid::new_v4();
        let (lost, failed) = (new_job(owner, None), new_job(owner, None));
        store.insert_agent_job(&lost, Utc::now()).expect("insert");
        store.insert_agent_job(&failed, Utc::now()).expect("insert");
        store
            .settle_agent_job(lost.id, JobState::Lost, &done(), true, Utc::now())
            .expect("settle lost");
        store
            .settle_agent_job(failed.id, JobState::Failed, &done(), true, Utc::now())
            .expect("settle failed");
        let rows: Vec<(String, String, String)> = store
            .conn
            .prepare("SELECT signature, session_id, evidence_ref FROM friction_events")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(
                "agent_job:build:lost".to_string(),
                owner.to_string(),
                format!("job:{}", lost.id)
            )]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn listing_is_scoped_to_the_owner_newest_first() {
        let store = store();
        let (mine, other) = (Uuid::new_v4(), Uuid::new_v4());
        let first = new_job(mine, None);
        let second = new_job(mine, None);
        store.insert_agent_job(&first, Utc::now()).expect("insert");
        store.insert_agent_job(&second, Utc::now()).expect("insert");
        store
            .insert_agent_job(&new_job(other, None), Utc::now())
            .expect("insert");
        let listed = store.list_agent_jobs(mine, 10).expect("list");
        let ids: Vec<_> = listed.iter().map(|row| row.job.id).collect();
        assert_eq!(ids, vec![second.id, first.id]);
    }
    /// #1077 review: the rebuild carries the AUTOINCREMENT high-water mark over
    /// (the larger of the old `sqlite_sequence` value and `MAX(sequence)`), so a
    /// sequence number is never reissued: empty table, sequence above the rows,
    /// and the ordinary case.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_cloud_sweep_migration_keeps_the_autoincrement_high_water_mark() {
        use rsi_common::agent_jobs::CloudSweepJobParams;
        for (rows, recorded, expected_next) in [
            (0usize, Some(7i64), 8i64),
            (2, Some(10), 11),
            (3, None, 4),
            (0, None, 1),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let path = dir.path().join("agent-jobs-sequence.db");
            let store = Store::open(&path).expect("open");
            let owner = Uuid::new_v4();
            for _ in 0..rows {
                store
                    .insert_agent_job(&new_job(owner, None), Utc::now())
                    .expect("insert");
            }
            crate::store::tests::rewind_post_v121_tail_to(
                &store.conn,
                crate::store::AGENT_JOBS_CLOUD_SWEEP_SCHEMA_VERSION - 1,
            );
            if let Some(recorded) = recorded {
                let updated = store
                    .conn
                    .execute(
                        "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'agent_jobs'",
                        [recorded],
                    )
                    .expect("set sequence");
                if updated == 0 {
                    store
                        .conn
                        .execute(
                            "INSERT INTO sqlite_sequence (name, seq) VALUES ('agent_jobs', ?1)",
                            [recorded],
                        )
                        .expect("insert sequence");
                }
            }
            drop(store);
            let upgraded = Store::open(&path).expect("upgrade");
            let mut sweep = new_job(owner, None);
            sweep.params = JobParams::CloudSweep(CloudSweepJobParams {
                sha: "0123456789abcdef0123456789abcdef01234567".into(),
                lane: Default::default(),
                base: None,
                caps: None,
                tool: None,
            });
            upgraded
                .insert_agent_job(&sweep, Utc::now())
                .expect("insert after migration");
            let next: i64 = upgraded
                .conn
                .query_row(
                    "SELECT sequence FROM agent_jobs WHERE id = ?1",
                    [sweep.id.to_string()],
                    |row| row.get(0),
                )
                .expect("sequence");
            assert_eq!(
                next, expected_next,
                "rows={rows} recorded={recorded:?}: the next sequence continues the high-water mark"
            );
        }
    }

    /// #1077: the cloud_sweep rebuild keeps every row, index and trigger of a V148
    /// database, then admits `cloud_sweep`.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_cloud_sweep_migration_keeps_every_row_and_admits_the_new_kind() {
        use rsi_common::agent_jobs::{CloudSweepJobParams, LandingJobParams, TestJobParams};
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("agent-jobs-cloud-sweep.db");
        let store = Store::open(&path).expect("open");
        let owner = Uuid::new_v4();
        let landing = LandingJobParams {
            accepted: "0123456789abcdef0123456789abcdef01234567".into(),
            test_filters: vec!["rsid=agent_jobs".into()],
        };
        let mut ids = Vec::new();
        for (index, params) in [
            JobParams::Build(BuildJobParams {
                release_members: Vec::new(),
                command: BuildCommand::Check,
                package: None,
                workspace: true,
                all_targets: false,
                release: false,
                no_default_features: false,
                features: Vec::new(),
                shards: Vec::new(),
                bins: Vec::new(),
                cpu_quota_percent: None,
                sha: None,
            }),
            JobParams::Test(TestJobParams {
                package: Some("rsid".into()),
                filters: vec!["agent_jobs".into()],
                lib_only: true,
                ..TestJobParams::default()
            }),
            JobParams::Landing(landing.clone()),
            JobParams::CloudGate(landing),
        ]
        .into_iter()
        .enumerate()
        {
            let mut new = new_job(owner, Some(&format!("key-{index}")));
            new.params = params;
            store.insert_agent_job(&new, Utc::now()).expect("insert");
            ids.push(new.id);
        }
        // One terminal job (with its wake) and three still running.
        store
            .settle_agent_job(ids[1], JobState::Failed, &done(), true, Utc::now())
            .expect("settle");
        let snapshot = |store: &Store| -> Vec<String> {
            let mut statement = store
                .conn
                .prepare(
                    "SELECT sequence, id, owner_session_id, project_id, kind, name, params_json, cwd, \
                     unit_name, log_path, status_path, state, exit_code, result_json, idempotency_key, \
                     wake_job_id, created_at, finished_at, row_version FROM agent_jobs ORDER BY sequence",
                )
                .expect("prepare");
            let count = statement.column_count();
            statement
                .query_map([], |row| {
                    (0..count)
                        .map(|column| {
                            row.get::<_, rusqlite::types::Value>(column)
                                .map(|v| format!("{v:?}"))
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map(|values| values.join("|"))
                })
                .expect("query")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("rows")
        };
        let before = snapshot(&store);
        assert_eq!(before.len(), 4);

        // Rewind to a genuine V148 database: the old kind CHECK, no cloud_sweep.
        crate::store::tests::rewind_post_v121_tail_to(
            &store.conn,
            crate::store::AGENT_JOBS_CLOUD_SWEEP_SCHEMA_VERSION - 1,
        );
        let table_sql: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='agent_jobs'",
                [],
                |row| row.get(0),
            )
            .expect("table sql");
        assert!(!table_sql.contains("cloud_sweep"));
        assert_eq!(snapshot(&store), before, "the rewind keeps the rows too");
        let mut sweep = new_job(owner, None);
        sweep.params = JobParams::CloudSweep(CloudSweepJobParams {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            lane: Default::default(),
            base: None,
            caps: None,
            tool: None,
        });
        assert!(
            store.insert_agent_job(&sweep, Utc::now()).is_err(),
            "a V148 database refuses cloud_sweep"
        );
        drop(store);

        let upgraded = Store::open(&path).expect("upgrade");
        assert_eq!(
            upgraded
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                .expect("version"),
            crate::store::LATEST_SCHEMA_VERSION
        );
        assert_eq!(
            snapshot(&upgraded),
            before,
            "every row survives byte for byte"
        );
        for (kind, name) in CATALOG_OBJECTS {
            let present: bool = upgraded
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2)",
                    [kind, name],
                    |row| row.get(0),
                )
                .expect("probe");
            assert!(present, "{kind} {name} is recreated");
        }
        let (row, replayed) = upgraded
            .insert_agent_job(&sweep, Utc::now())
            .expect("cloud_sweep accepted after the migration");
        assert!(!replayed);
        assert_eq!(row.job.kind, JobKind::CloudSweep);
        let sequences: Vec<i64> = upgraded
            .conn
            .prepare("SELECT sequence FROM agent_jobs ORDER BY sequence")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(sequences.len(), 5);
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        // Triggers and the owner-key index still hold.
        assert!(upgraded.conn.execute("DELETE FROM agent_jobs", []).is_err());
        assert!(
            upgraded
                .conn
                .execute(
                    "UPDATE agent_jobs SET state='running' WHERE state='failed'",
                    []
                )
                .is_err()
        );
        let mut duplicate = new_job(owner, Some("key-0"));
        duplicate.name = Some("different".into());
        assert!(upgraded.insert_agent_job(&duplicate, Utc::now()).is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn v159_keeps_legacy_jobs_results_wakes_and_sequence() {
        let store = store();
        let owner = Uuid::new_v4();
        let mut expected = Vec::new();
        for (index, state) in [
            JobState::Running,
            JobState::Succeeded,
            JobState::Failed,
            JobState::Lost,
        ]
        .into_iter()
        .enumerate()
        {
            let new = new_job(owner, Some(&format!("legacy-{index}")));
            store.insert_agent_job(&new, Utc::now()).unwrap();
            if state.is_terminal() {
                store
                    .settle_agent_job(new.id, state, &done(), true, Utc::now())
                    .unwrap();
            }
            let mut row = store.get_agent_job(new.id).unwrap().unwrap().job;
            row.started_at = None;
            expected.push(row);
        }
        let wakes = store.list_scheduled_jobs().unwrap();
        // A genuine V158 job table, without the V159 column or state CHECK.
        crate::store::rebuild_agent_jobs(&store.conn, crate::store::AGENT_JOBS_CLOUD_SWEEP_TABLE)
            .unwrap();
        store.conn.pragma_update(None, "user_version", 158).unwrap();
        store
            .conn
            .execute(
                "UPDATE sqlite_sequence SET seq=100 WHERE name='agent_jobs'",
                [],
            )
            .unwrap();

        store.migrate_v159(158).unwrap();
        for old in expected {
            let restored = store.get_agent_job(old.id).unwrap().unwrap().job;
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(old).unwrap(),
                "legacy timing falls back to created_at; all job data survives"
            );
        }
        assert_eq!(store.list_scheduled_jobs().unwrap().len(), wakes.len());
        let next = new_job(owner, Some("after-upgrade"));
        store
            .insert_agent_job_in_state(&next, Utc::now(), JobState::Queued)
            .unwrap();
        let sequence: i64 = store
            .conn
            .query_row(
                "SELECT sequence FROM agent_jobs WHERE id=?1",
                [next.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sequence, 101);
        assert!(
            store
                .conn
                .execute("DELETE FROM agent_jobs WHERE id=?1", [next.id.to_string()])
                .is_err()
        );
    }

    /// #3181: the bench migration widens the kind CHECK to `bench` and keeps every
    /// row, every column (`started_at` included), the triggers and the sequence.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_bench_migration_admits_the_kind_and_keeps_every_job_column() {
        use rsi_common::agent_jobs::BenchJobParams;
        const BENCH_MIGRATION_VERSION: i32 = 187;
        let store = store();
        let owner = Uuid::new_v4();
        let mut expected = Vec::new();
        for (index, state) in [JobState::Queued, JobState::Running, JobState::Failed]
            .into_iter()
            .enumerate()
        {
            let new = new_job(owner, Some(&format!("pre-{index}")));
            let initial = if state == JobState::Queued {
                JobState::Queued
            } else {
                JobState::Running
            };
            store
                .insert_agent_job_in_state(&new, Utc::now(), initial)
                .unwrap();
            if state == JobState::Queued {
                assert!(store.start_queued_agent_job(new.id, Utc::now()).unwrap());
            }
            if state.is_terminal() {
                store
                    .settle_agent_job(new.id, state, &done(), true, Utc::now())
                    .unwrap();
            }
            expected.push(store.get_agent_job(new.id).unwrap().unwrap().job);
        }
        assert!(
            expected.iter().any(|job| job.started_at.is_some()),
            "the fixture holds a started_at to preserve"
        );
        // A genuine pre-migration table: the head SQL without the `bench` kind.
        let head_sql: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='agent_jobs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(head_sql.contains(",'bench'"));
        let old_sql = head_sql.replace(",'bench'", "");
        store
            .conn
            .execute_batch(&format!(
                "DROP TRIGGER agent_jobs_no_delete;
                 DROP TRIGGER agent_jobs_terminal_immutable;
                 DROP INDEX agent_jobs_owner_key;
                 DROP INDEX agent_jobs_by_state;
                 DROP INDEX agent_jobs_by_owner;
                 ALTER TABLE agent_jobs RENAME TO agent_jobs_rebuild_old;
                 {old_sql};
                 INSERT INTO agent_jobs SELECT * FROM agent_jobs_rebuild_old ORDER BY sequence;
                 DROP TABLE agent_jobs_rebuild_old;
                 {}",
                crate::store::AGENT_JOBS_CLOUD_SWEEP_OBJECTS
            ))
            .unwrap();
        store
            .conn
            .pragma_update(None, "user_version", BENCH_MIGRATION_VERSION - 1)
            .unwrap();
        let mut bench = new_job(owner, Some("bench"));
        bench.params = JobParams::Bench(BenchJobParams {
            config: "eval/bench/tb2/runs/smoke.toml".into(),
            budget_usd: 1.0,
            replay: None,
        });
        assert!(
            store.insert_agent_job(&bench, Utc::now()).is_err(),
            "a database before the migration refuses the bench kind"
        );

        store.migrate_v187(BENCH_MIGRATION_VERSION - 1).unwrap();
        for old in expected {
            let kept = store.get_agent_job(old.id).unwrap().unwrap().job;
            assert_eq!(
                serde_json::to_value(kept).unwrap(),
                serde_json::to_value(old).unwrap(),
                "every column of every job survives the rebuild"
            );
        }
        let (row, replayed) = store.insert_agent_job(&bench, Utc::now()).unwrap();
        assert!(!replayed);
        assert_eq!(row.job.kind, JobKind::Bench);
        let sequences: Vec<i64> = store
            .conn
            .prepare("SELECT sequence FROM agent_jobs ORDER BY sequence")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(sequences.len(), 4);
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(store.conn.execute("DELETE FROM agent_jobs", []).is_err());
        assert!(
            store
                .conn
                .execute(
                    "UPDATE agent_jobs SET state='running' WHERE state='failed'",
                    []
                )
                .is_err()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_queued_job_starts_once_settles_from_queued_and_never_counts_as_running() {
        let store = store();
        let owner = Uuid::new_v4();
        let (row, _) = store
            .insert_agent_job_in_state(&new_job(owner, None), Utc::now(), JobState::Queued)
            .unwrap();
        assert_eq!(row.job.state, JobState::Queued);
        assert_eq!(row.job.held.as_deref(), Some("held_for_deploy"));
        assert_eq!(row.job.started_at, None);
        assert!(store.list_running_agent_jobs().unwrap().is_empty());
        assert_eq!(store.list_queued_agent_jobs().unwrap().len(), 1);
        assert!(!JobState::Queued.is_terminal());

        assert!(
            store
                .start_queued_agent_job(row.job.id, Utc::now())
                .unwrap()
        );
        assert!(
            !store
                .start_queued_agent_job(row.job.id, Utc::now())
                .unwrap(),
            "the start is a CAS"
        );
        let started = store.get_agent_job(row.job.id).unwrap().unwrap().job;
        assert_eq!(started.state, JobState::Running);
        assert_eq!(started.held, None);
        assert!(started.started_at.is_some());
        assert_eq!(store.list_running_agent_jobs().unwrap().len(), 1);

        let (queued, _) = store
            .insert_agent_job_in_state(&new_job(owner, None), Utc::now(), JobState::Queued)
            .unwrap();
        let settled = store
            .settle_agent_job_outcome(
                queued.job.id,
                JobState::Failed,
                &AgentJobResultV1::default(),
                false,
                Utc::now(),
            )
            .unwrap();
        assert!(settled.is_some(), "a queued job can be cancelled");
        assert!(
            !store
                .start_queued_agent_job(queued.job.id, Utc::now())
                .unwrap(),
            "a settled job never starts"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn disk_growth_history_reads_one_keys_newest_succeeded_samples_first() {
        use rsi_common::agent_jobs::JobDiskGrowthV1;
        let store = store();
        let owner = Uuid::new_v4();
        let rows = [
            ("p/check/rsid", 1, 10, JobState::Succeeded),
            ("p/check/rsid-jobs", 2, 20, JobState::Succeeded),
            ("p/check/rsid", 3, 30, JobState::Failed),
            ("p/check/rsid", 4, 40, JobState::Succeeded),
        ];
        for (key, before, growth, state) in rows {
            let new = new_job(owner, None);
            store.insert_agent_job(&new, Utc::now()).unwrap();
            let result = AgentJobResultV1 {
                disk_growth: Some(JobDiskGrowthV1 {
                    reservation_key: key.into(),
                    target_dir: "/tmp/sandbox/target".into(),
                    before_bytes: before,
                    after_bytes: before + growth,
                    peak_bytes: before + growth,
                    growth_bytes: growth,
                }),
                ..done()
            };
            store
                .settle_agent_job_outcome(new.id, state, &result, false, Utc::now())
                .unwrap();
        }
        let read = |key, window, limit| {
            store
                .recent_agent_job_disk_growth(key, window, limit)
                .unwrap()
        };
        assert_eq!(read("p/check/rsid", 1000, 64), vec![(4, 40), (1, 10)]);
        assert_eq!(read("p/check/rsid", 1, 64), vec![(4, 40)]);
        assert_eq!(read("p/check/rsid", 1000, 1), vec![(4, 40)]);
        assert_eq!(read("p/check/rsid-jobs", 1000, 64), vec![(2, 20)]);
        assert!(read("p/check/rsi", 1000, 64).is_empty());
    }

    /// #953: a red or stopped run's reached growth counts toward the widest
    /// growth of its key; a record without a launch size, a target that
    /// shrank and another key do not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn widest_target_growth_reads_any_settled_state_of_one_key_953() {
        use rsi_common::agent_jobs::JobTargetDiskUsageV1;
        let store = store();
        let owner = Uuid::new_v4();
        let key = "p/scoped_test/workspace";
        let rows = [
            (Some(key), Some(1), 10, JobState::Succeeded),
            (Some(key), Some(0), 37, JobState::Failed), // stopped cold build
            (Some("p/check/rsid"), Some(0), 90, JobState::Failed),
            (Some(key), None, 80, JobState::Failed), // no complete launch walk
            (Some(key), Some(50), 40, JobState::Failed), // shrank
            (None, Some(0), 70, JobState::Succeeded), // shared target, no key
        ];
        for (key, before, peak, state) in rows {
            let new = new_job(owner, None);
            store.insert_agent_job(&new, Utc::now()).unwrap();
            let result = AgentJobResultV1 {
                target_disk_usage: Some(JobTargetDiskUsageV1 {
                    target_dir: "/tmp/sandbox/target".into(),
                    peak_bytes: peak,
                    requested_growth_bytes: 24,
                    reservation_key: key.map(Into::into),
                    before_bytes: before,
                }),
                ..done()
            };
            store
                .settle_agent_job_outcome(new.id, state, &result, false, Utc::now())
                .unwrap();
        }
        let widest = |key, window| store.widest_agent_job_target_growth(key, window).unwrap();
        assert_eq!(widest(key, 1000), Some(37));
        assert_eq!(widest("p/check/rsid", 1000), Some(90));
        // The window bounds the scan: the newest three rows hold nothing usable.
        assert_eq!(widest(key, 3), None);
        assert_eq!(widest("p/check/rsi", 1000), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn scoped_target_peaks_read_any_finished_scoped_test_newest_first_1185() {
        use rsi_common::agent_jobs::JobTargetDiskUsageV1;
        let store = store();
        let owner = Uuid::new_v4();
        let scoped: JobParams = serde_json::from_value(
            serde_json::json!({"kind": "test", "scoped_test": {"base": "origin/rolling"}}),
        )
        .unwrap();
        for (scoped_test, peak, state) in [
            (true, Some(30), JobState::Succeeded),
            (false, Some(99), JobState::Succeeded),
            (true, Some(44), JobState::Failed),
            (true, None, JobState::Failed),
        ] {
            let mut new = new_job(owner, None);
            if scoped_test {
                new.params = scoped.clone();
            }
            store.insert_agent_job(&new, Utc::now()).unwrap();
            let result = AgentJobResultV1 {
                target_disk_usage: peak.map(|peak| JobTargetDiskUsageV1 {
                    target_dir: "/tmp/sandbox/target".into(),
                    peak_bytes: peak,
                    requested_growth_bytes: 0,
                    reservation_key: None,
                    before_bytes: None,
                }),
                ..done()
            };
            store
                .settle_agent_job_outcome(new.id, state, &result, false, Utc::now())
                .unwrap();
        }
        assert_eq!(
            store.recent_scoped_target_peaks(100, 10).unwrap(),
            vec![44, 30]
        );
        assert_eq!(store.recent_scoped_target_peaks(100, 1).unwrap(), vec![44]);
        assert_eq!(
            store.recent_scoped_target_peaks(1, 10).unwrap(),
            Vec::<u64>::new()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn scoped_target_peaks_window_and_limit_hold_over_many_rows_6516() {
        use rsi_common::agent_jobs::JobTargetDiskUsageV1;
        let store = store();
        let owner = Uuid::new_v4();
        let scoped: JobParams = serde_json::from_value(
            serde_json::json!({"kind": "test", "scoped_test": {"base": "origin/rolling"}}),
        )
        .unwrap();
        for peak in 1..=50_i64 {
            let mut new = new_job(owner, None);
            new.params = scoped.clone();
            store.insert_agent_job(&new, Utc::now()).unwrap();
            let result = AgentJobResultV1 {
                target_disk_usage: Some(JobTargetDiskUsageV1 {
                    target_dir: "/tmp/sandbox/target".into(),
                    peak_bytes: peak as u64,
                    requested_growth_bytes: 0,
                    reservation_key: None,
                    before_bytes: None,
                }),
                ..done()
            };
            let state = if peak % 2 == 0 {
                JobState::Succeeded
            } else {
                JobState::Failed
            };
            store
                .settle_agent_job_outcome(new.id, state, &result, false, Utc::now())
                .unwrap();
        }
        let peaks = |window, limit| store.recent_scoped_target_peaks(window, limit).unwrap();
        // Newest first across both states; the limit cuts the list.
        assert_eq!(peaks(20, 5), vec![50, 49, 48, 47, 46]);
        // The window cuts the scan: only the newest 20 rows are read.
        assert_eq!(peaks(20, 100), (31..=50).rev().collect::<Vec<u64>>());
        assert_eq!(peaks(1000, 100).len(), 50);
    }

    /// #6516: the read is a bounded seek, not a walk of every terminal row.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn scoped_target_peaks_plan_is_a_bounded_index_seek_6516() {
        let store = store();
        let mut statement = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {RECENT_SCOPED_TARGET_PEAKS_SQL}"
            ))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(rusqlite::params![600, 30], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        // The terminal rows are reached by a state AND sequence-range seek on
        // the state index; any table SCAN, or a state-only SEARCH, reads (and
        // sorts) every terminal row before the LIMIT. The remaining temp
        // B-tree sorts only the bounded range.
        assert!(
            plan.iter().any(|step| step
                == "SEARCH agent_jobs USING INDEX agent_jobs_by_state (state=? AND sequence>?)"),
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN")),
            "{plan:#?}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn host_restart_retry_preserves_interruption_lineage_and_retargets_jobs_terminal_wakes_7313() {
        use rsi_common::agent_jobs::{
            FAILURE_CLASS_HOST_RESTART, JOB_HELD_FOR_HOST_RESTART_RETRY, JOB_HOST_RESTARTED,
            JobInterruptionV1,
        };
        use rsi_common::wake_predicate::{WakePredicate, WakeWhenState};

        let store = store();
        let owner = Uuid::new_v4();
        let now = Utc::now();
        let mut first = new_job(owner, Some("retry-key"));
        first.wake = JobWake::None;
        let (first_row, _) = store.insert_agent_job(&first, now).unwrap();

        let wake_id = Uuid::new_v4();
        let wake_job = ScheduledJob {
            id: wake_id,
            name: "wait-test".into(),
            message: "check test".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(owner),
        };
        let state = WakeWhenState {
            predicate: WakePredicate {
                jobs_terminal: Some(vec![first_row.job.id]),
                ..WakePredicate::default()
            },
            armed_at: now,
            deadline: None,
            repo_dir: None,
            delivered_shas: Vec::new(),
        };
        store.insert_wake_when(&wake_job, &state, false).unwrap();

        let mut retry = new_job(owner, None);
        retry.wake = JobWake::None;
        let interruption = JobInterruptionV1 {
            job_id: first_row.job.id,
            refusal: JOB_HOST_RESTARTED.into(),
            failure_class: FAILURE_CLASS_HOST_RESTART.into(),
            booted_at: now.to_rfc3339(),
            boot_id: Some("boot-1".into()),
            last_activity_at: Some(now.to_rfc3339()),
            detail: Some("restarted".into()),
        };
        let interrupted_result = AgentJobResultV1 {
            refusal: Some(JOB_HOST_RESTARTED.into()),
            failure_class: Some(FAILURE_CLASS_HOST_RESTART.into()),
            ..AgentJobResultV1::default()
        };
        let retry_result = AgentJobResultV1 {
            retry_of: Some(first_row.job.id),
            interruption: Some(interruption.clone()),
            ..AgentJobResultV1::default()
        };

        let outcome = store
            .settle_and_retry_host_restarted_job(
                first_row.job.id,
                &interrupted_result,
                &retry,
                &retry_result,
                JOB_HELD_FOR_HOST_RESTART_RETRY,
                now,
            )
            .unwrap();
        assert_eq!(outcome, HostRestartRetryOutcome::Retried(retry.id));

        let updated_wake = store.wake_when_state(wake_id).unwrap().unwrap();
        assert_eq!(updated_wake.predicate.jobs_terminal, Some(vec![retry.id]));

        assert!(store.start_queued_agent_job(retry.id, now).unwrap());
        let deploy_id = Uuid::new_v4();
        assert!(
            store
                .requeue_agent_job_for_deploy(retry.id, deploy_id)
                .unwrap()
        );
        let after_deploy = store.get_agent_job(retry.id).unwrap().unwrap().job;
        let after_deploy_result = after_deploy.result.as_ref().unwrap();
        assert_eq!(after_deploy_result.retry_of, Some(first_row.job.id));
        assert_eq!(after_deploy_result.interruption, Some(interruption.clone()));

        assert!(store.start_queued_agent_job(retry.id, now).unwrap());
        let settled = store
            .settle_agent_job_outcome(retry.id, JobState::Succeeded, &done(), false, now)
            .unwrap();
        assert!(settled.is_some());
        let final_job = store.get_agent_job(retry.id).unwrap().unwrap().job;
        let final_result = final_job.result.as_ref().unwrap();
        assert_eq!(final_result.retry_of, Some(first_row.job.id));
        assert_eq!(final_result.interruption, Some(interruption));
        assert!(
            wake_message(&final_job, JobState::Succeeded, final_result)
                .contains(&format!("retry_of={}", first_row.job.id))
        );
    }
}
