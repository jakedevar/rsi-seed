// #9664: S4a confined Seed bounded jobs runner and agent RPC handlers
// #9664: (`AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, `AgentCancelJob`).
// #9664: Zero `rsid-store` edits and zero schema migrations (`LATEST_SCHEMA_VERSION = 238`);
// #9664: lazily creates V144-compatible `main.agent_jobs` ONLY inside an admitted
// #9664: `AgentSubmitJob` `IMMEDIATE` transaction while preserving the 40-table baseline.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nix::errno::Errno;
#[cfg(unix)]
use nix::fcntl::{OFlag, open, openat};
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mkdirat};
use nix::unistd::Pid;
#[cfg(unix)]
use nix::unistd::{UnlinkatFlags, geteuid, unlinkat};
use rsi_common::identity;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::seed_verbs::{
    AGENT_JOB_INVALID_REQUEST, AGENT_JOB_LIMIT_EXCEEDED, JOB_ALREADY_TERMINAL, JOB_KEY_CONFLICT,
    JOB_NOT_FOUND, ParsedSeedAgentSubmitJobRequest, SEED_JOB_LOG_MAX_BYTES,
    SEED_JOB_MAX_ACTIVE_DAEMON_WIDE, SEED_JOB_MAX_ACTIVE_PER_SESSION, SeedJobSpec, SeedJobWake,
    parse_cancel_job_request, parse_get_job_request, parse_list_jobs_request,
    parse_submit_job_request,
};
use rsi_common::session_token_redaction::{
    SESSION_TOKEN_MARKER, redact_session_tokens_exhaustive,
    redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::canonical_json_bounded;
use rsi_common::worker_fs_isolation::{
    HostAnchors, NeverGrantRule, REASON_UNSUPPORTED, SessionFsPolicy, SshInputs,
    WorkerFsIsolationMode, never_grant, never_grant_conflict, old_harness_conflict,
};
use rsid_core::error::{DaemonError, Result};
use rsid_core::process_control::OwnedGroupLeader;
use rsid_store::store::canonical_timestamp;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent_reads::{
    load_controlled_non_deleted_cohort, parse_canonical_uuid, resolve_controlled_target_id,
    session_not_found,
};
use crate::daemon::Daemon;
use crate::sandbox::fence_floor::{RuntimeSandboxStatus, fence_floor};

// #9664: Maximum concurrently executing confined Cargo job processes daemon-wide.
pub const MAX_CONCURRENT_JOB_PROCS: usize = 2;
// #9664: `daemon_settings` key prefix for raw-key SHA-256 job idempotency digests.
const SEED_JOB_DIGEST_PREFIX: &str = "seed_job_digest:";
// #9664: Grace window between `-SIGTERM` and `-SIGKILL` on a cancelled/timed-out job process group.
const JOB_CANCEL_GRACE: Duration = Duration::from_millis(500);
// #9664: Maximum wait for `AgentCancelJob` to confirm process-group teardown and SQLite settlement.
const JOB_CANCEL_RPC_WAIT: Duration = Duration::from_secs(10);
// #9664: Maximum wait for `SeedJobs::stop_all` during clean daemon shutdown.
const JOB_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
// #9664: Marker appended once when a job log reaches the hard 256 KiB cap.
const LOG_TRUNCATION_MARKER: &str = "\n[seed-job-log truncated at 256 KiB]\n";
// #9664: Minimum rolling holdback retained across non-EOF flushes so live bearers split across
// #9664: read chunks or stdout/stderr seams are redacted on the full window before disk write.
const LOG_REDACTION_HOLDBACK_BYTES: usize = 256;
// #9664: Maximum recursion depth for descriptor-relative sandbox scratch cleanup.
const MAX_SCRATCH_CLEANUP_DEPTH: usize = 64;

// #9664: Reason why a running Seed job handle was cancelled in-memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobCancelReason {
    CancelledByAgent,
    SessionHalted,
    DaemonStopping,
}

// #9664: Lifecycle state of one active in-memory Seed job process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobRuntimeState {
    QueuedForSemaphore,
    Spawning,
    Running,
    Finished,
}

// #9664: Daemon-owned handle for one active background Seed job.
// #9664: `active_pgid` pins the live process-group id strictly until right before leader reap:
// #9664: every external or runner `-pgid` signal holds the `active_pgid` mutex across `killpg`,
// #9664: and `disarm_pgid_before_reap` clears it to `None` BEFORE `OwnedGroupLeader::reap`.
struct RunningJobHandle {
    owner_session_id: Uuid,
    cancel: CancellationToken,
    settled: CancellationToken,
    state: std::sync::Mutex<JobRuntimeState>,
    active_pgid: std::sync::Mutex<Option<i32>>,
    cancel_reason: std::sync::Mutex<Option<JobCancelReason>>,
}

impl RunningJobHandle {
    fn new(owner_session_id: Uuid) -> Self {
        Self {
            owner_session_id,
            cancel: CancellationToken::new(),
            settled: CancellationToken::new(),
            state: std::sync::Mutex::new(JobRuntimeState::QueuedForSemaphore),
            active_pgid: std::sync::Mutex::new(None),
            cancel_reason: std::sync::Mutex::new(None),
        }
    }

    fn request_cancel(&self, reason: JobCancelReason) {
        {
            let mut guard = self
                .cancel_reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get_or_insert(reason);
        }
        self.cancel.cancel();
    }

    fn reason(&self) -> Option<JobCancelReason> {
        *self
            .cancel_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // #9664: Record the spawned group leader's pgid while the leader is unreaped.
    fn arm_pgid(&self, pgid: i32) {
        *self
            .active_pgid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pgid);
    }

    // #9664: Deliver `signal` to `-pgid` strictly while holding `active_pgid` mutex so no
    // #9664: caller can ever signal a pgid after `disarm_pgid_before_reap` / leader reap.
    fn signal_live_pgid(&self, signal: Signal) -> bool {
        let guard = self
            .active_pgid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pgid) = *guard else {
            return false;
        };
        send_pgid_signal(pgid, signal);
        true
    }

    // #9664: Atomically clear `active_pgid` to `None` BEFORE `leader.reap()` starts, optionally
    // #9664: sweeping `-SIGKILL` via `OwnedGroupLeader::terminate_group` while the unreaped
    // #9664: leader still pins the process group id against OS PID reuse.
    fn disarm_pgid_before_reap(
        &self,
        leader: &OwnedGroupLeader,
        sweep_sigkill: bool,
        reason: &str,
    ) {
        let mut guard = self
            .active_pgid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.take().is_some() && sweep_sigkill {
            let _ = leader.terminate_group(reason);
        }
    }
}

// #9664: Daemon-wide runtime coordinator for bounded Seed jobs (`<= 2` concurrent processes).
pub struct SeedJobs {
    semaphore: Arc<Semaphore>,
    running: std::sync::Mutex<HashMap<Uuid, Arc<RunningJobHandle>>>,
}

impl Default for SeedJobs {
    fn default() -> Self {
        Self::new()
    }
}

impl SeedJobs {
    #[must_use]
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_JOB_PROCS)),
            running: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, job_id: Uuid, handle: Arc<RunningJobHandle>) {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(job_id, handle);
    }

    fn get_active(&self, job_id: Uuid) -> Option<Arc<RunningJobHandle>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&job_id)
            .filter(|handle| !handle.settled.is_cancelled())
            .cloned()
    }

    fn remove(&self, job_id: Uuid) {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&job_id);
    }

    // #9664: Signal cancellation on every active job owned by `session_id` (used on `AgentHalt`
    // #9664: and `InterruptSession`); each runner task tears down `-pgid` and settles SQLite cleanly.
    pub fn cancel_session_jobs(&self, session_id: Uuid) -> usize {
        let handles: Vec<Arc<RunningJobHandle>> = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|h| h.owner_session_id == session_id && !h.settled.is_cancelled())
            .cloned()
            .collect();
        for handle in &handles {
            handle.request_cancel(JobCancelReason::SessionHalted);
        }
        handles.len()
    }

    // #9664: Clean daemon shutdown: cancel every running Seed job, wait boundedly for process-group
    // #9664: teardown and SQLite settlement, and force `-SIGKILL` ONLY if the leader is still
    // #9664: unreaped (`active_pgid` mutex still `Some(pgid)` — never retaining a raw pgid).
    pub async fn stop_all(&self) {
        let handles: Vec<(Uuid, Arc<RunningJobHandle>)> = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(&id, h)| (id, Arc::clone(h)))
            .collect();
        for (_, handle) in &handles {
            handle.request_cancel(JobCancelReason::DaemonStopping);
        }
        let deadline = tokio::time::Instant::now() + JOB_SHUTDOWN_GRACE;
        for (job_id, handle) in handles {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, handle.settled.cancelled())
                .await
                .is_err()
            {
                let _ = handle.signal_live_pgid(Signal::SIGKILL);
                tracing::warn!(%job_id, "Seed job did not settle before shutdown grace expired");
            }
        }
    }
}

// #9664: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9664: Uniform refusal for missing, absent-table, or uncontrolled jobs (zero probing).
pub(crate) fn job_not_found() -> DaemonError {
    structured_refusal(JOB_NOT_FOUND, "job not found")
}

// #9664: Lowercase SHA-256 hex digest helper.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// #9664: Exhaustively scrub live session tokens from an outbound JSON response.
fn scrub_response_json(value: Value) -> Value {
    redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value)
}

// #9664: Format `daemon_settings` key `seed_job_digest:<caller>:<sha256(raw_key)>`.
fn job_digest_setting_key(caller_session_id: Uuid, raw_key_hash: &str) -> String {
    format!("{SEED_JOB_DIGEST_PREFIX}{caller_session_id}:{raw_key_hash}")
}

// #9664: I3 — Re-verify inside the SQLite `IMMEDIATE` transaction before committing that
// #9664: `(caller_session_id, caller_invocation_id)` is still active in `TokenRegistry` and
// #9664: `sessions` is still `Running` for this invocation (returning `agent_session_not_live`).
fn verify_live_agent_invocation_tx(
    tokens: &crate::tokens::TokenRegistry,
    tx: &Transaction<'_>,
    session_id: Uuid,
    invocation_id: Uuid,
) -> Result<()> {
    if !tokens.is_invocation_active(session_id, invocation_id) {
        return Err(structured_refusal(
            "agent_session_not_live",
            "caller session token was revoked before write transaction committed",
        ));
    }
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT status, model_invocation_id FROM sessions WHERE id = ?1",
            params![session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((status_str, model_inv_str)) = row else {
        return Err(structured_refusal(
            "agent_session_not_live",
            "caller session row no longer exists",
        ));
    };
    let live_inv = model_inv_str.as_deref().and_then(parse_canonical_uuid);
    if !status_str.eq_ignore_ascii_case("running") || live_inv != Some(invocation_id) {
        return Err(structured_refusal(
            "agent_session_not_live",
            "caller session is no longer running for this invocation",
        ));
    }
    Ok(())
}

// #9664: Introspected column capabilities of `main.agent_jobs` supporting fresh lazy V144
// #9664: tables as well as upgraded legacy V187 schemas (which add `started_at`).
#[derive(Debug, Clone, Copy, Default)]
struct AgentJobsSchema {
    exists: bool,
    has_started_at: bool,
    has_project_id: bool,
    has_wake_job_id: bool,
    has_row_version: bool,
    has_result_json: bool,
    has_finished_at: bool,
    has_exit_code: bool,
}

// #9664: True iff `main.agent_jobs` exists as a real table in `main.sqlite_master`.
pub(crate) fn agent_jobs_table_exists(conn: &Connection) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'agent_jobs')",
        [],
        |row| row.get(0),
    )?;
    Ok(exists)
}

// #9664: Inspect `main.sqlite_master` and `PRAGMA main.table_info('agent_jobs')`.
fn inspect_agent_jobs_schema(conn: &Connection) -> Result<AgentJobsSchema> {
    if !agent_jobs_table_exists(conn)? {
        return Ok(AgentJobsSchema::default());
    }
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA main.table_info('agent_jobs')")?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        names
    };
    Ok(AgentJobsSchema {
        exists: true,
        has_started_at: cols.contains("started_at"),
        has_project_id: cols.contains("project_id"),
        has_wake_job_id: cols.contains("wake_job_id"),
        has_row_version: cols.contains("row_version"),
        has_result_json: cols.contains("result_json"),
        has_finished_at: cols.contains("finished_at"),
        has_exit_code: cols.contains("exit_code"),
    })
}

// #9664: Lazily create V144 `main.agent_jobs` (19 columns + 3 indexes + 2 triggers) ONLY inside
// #9664: an admitted `AgentSubmitJob` `IMMEDIATE` transaction, dropping `temp.agent_jobs` read shim.
fn ensure_agent_jobs_table_tx(tx: &Transaction<'_>) -> Result<AgentJobsSchema> {
    let schema = inspect_agent_jobs_schema(tx)?;
    if schema.exists {
        return Ok(schema);
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS main.agent_jobs (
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
        CREATE UNIQUE INDEX IF NOT EXISTS main.agent_jobs_owner_key
            ON agent_jobs(owner_session_id, idempotency_key)
            WHERE idempotency_key IS NOT NULL;
        CREATE INDEX IF NOT EXISTS main.agent_jobs_by_state
            ON agent_jobs(state, sequence);
        CREATE INDEX IF NOT EXISTS main.agent_jobs_by_owner
            ON agent_jobs(owner_session_id, sequence);
        CREATE TRIGGER IF NOT EXISTS main.agent_jobs_no_delete
            BEFORE DELETE ON agent_jobs
            BEGIN SELECT RAISE(ABORT,'agent jobs are append only'); END;
        CREATE TRIGGER IF NOT EXISTS main.agent_jobs_terminal_immutable
            BEFORE UPDATE ON agent_jobs
            WHEN OLD.state IN ('succeeded','failed','lost')
            BEGIN SELECT RAISE(ABORT,'terminal agent jobs are immutable'); END;
        DROP VIEW IF EXISTS temp.agent_jobs;",
    )?;
    inspect_agent_jobs_schema(tx)
}

// #9664: True iff `session_id` owns at least one `state = 'running'` row in `main.agent_jobs`.
// #9664: Never creates `main.agent_jobs` (returns `Ok(false)` when absent).
pub(crate) fn session_has_running_jobs_tx(tx: &Transaction<'_>, session_id: Uuid) -> Result<bool> {
    if !agent_jobs_table_exists(tx)? {
        return Ok(false);
    }
    let running: bool = tx.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM main.agent_jobs \
             WHERE owner_session_id = ?1 AND state = 'running' \
         )",
        params![session_id.to_string()],
        |row| row.get(0),
    )?;
    Ok(running)
}

// #9664: Verify `main.agent_jobs` exists and EVERY `job_id` in `job_ids` exists with
// #9664: `seed_controls(caller, job.owner_session_id)` (zero foreign-job probing).
pub(crate) fn verify_controlled_jobs_exist_tx(
    tx: &Transaction<'_>,
    caller_session_id: Uuid,
    job_ids: &[Uuid],
) -> Result<()> {
    if !agent_jobs_table_exists(tx)? {
        return Err(job_not_found());
    }
    let cohort = load_controlled_non_deleted_cohort(tx, caller_session_id)?;
    if cohort.is_empty() {
        return Err(job_not_found());
    }
    let mut stmt = tx.prepare("SELECT owner_session_id FROM main.agent_jobs WHERE id = ?1")?;
    for &job_id in job_ids {
        let owner_raw: Option<String> = stmt
            .query_row(params![job_id.to_string()], |row| row.get(0))
            .optional()?;
        let Some(owner_id) = owner_raw.as_deref().and_then(parse_canonical_uuid) else {
            return Err(job_not_found());
        };
        if cohort.binary_search(&owner_id).is_err() {
            return Err(job_not_found());
        }
    }
    Ok(())
}

// #9664: Summary of one watched job for `agent_wakes.rs` `when.jobs_terminal` evaluation.
#[derive(Debug, Clone)]
pub(crate) struct JobTerminalSummary {
    pub id: Uuid,
    pub state: String,
    pub exit_code: Option<i32>,
    pub name: Option<String>,
    pub is_terminal: bool,
}

// #9664: Load state/exit_code summaries for a list of `jobs_terminal` UUIDs inside an open tx.
pub(crate) fn load_jobs_terminal_summaries_tx(
    tx: &Transaction<'_>,
    job_ids: &[Uuid],
) -> Result<Vec<JobTerminalSummary>> {
    if !agent_jobs_table_exists(tx)? {
        return Ok(job_ids
            .iter()
            .map(|&id| JobTerminalSummary {
                id,
                state: "lost".to_string(),
                exit_code: None,
                name: None,
                is_terminal: true,
            })
            .collect());
    }
    let mut stmt =
        tx.prepare("SELECT state, exit_code, name FROM main.agent_jobs WHERE id = ?1")?;
    let mut out = Vec::with_capacity(job_ids.len());
    for &job_id in job_ids {
        let row: Option<(String, Option<i32>, Option<String>)> = stmt
            .query_row(params![job_id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        match row {
            Some((state, exit_code, name)) => {
                let is_terminal = matches!(state.as_str(), "succeeded" | "failed" | "lost");
                out.push(JobTerminalSummary {
                    id: job_id,
                    state,
                    exit_code,
                    name,
                    is_terminal,
                });
            }
            None => out.push(JobTerminalSummary {
                id: job_id,
                state: "lost".to_string(),
                exit_code: None,
                name: None,
                is_terminal: true,
            }),
        }
    }
    Ok(out)
}

// #9664: Startup recovery hook (`recovery.rs`): before serving RPCs or starting the dispatcher,
// #9664: if `main.agent_jobs` exists, settle any leftover `state = 'running'` rows to `'lost'`
// #9664: with `result_json = {"reason":"daemon_restart"}` and `finished_at = now`. Never creates tables.
pub(crate) async fn recover_running_jobs_at_startup(daemon: &Arc<Daemon>) -> Result<usize> {
    let settled = daemon
        .write(|store| -> Result<usize> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let schema = inspect_agent_jobs_schema(&tx)?;
            if !schema.exists {
                return Ok(0);
            }
            let now_str = canonical_timestamp(Utc::now());
            let mut set_parts = vec!["state = 'lost'".to_string()];
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if schema.has_result_json {
                set_parts.push(format!("result_json = ?{}", vals.len() + 1));
                vals.push(r#"{"reason":"daemon_restart"}"#.to_string().into());
            }
            if schema.has_finished_at {
                set_parts.push(format!("finished_at = ?{}", vals.len() + 1));
                vals.push(now_str.into());
            }
            if schema.has_row_version {
                set_parts.push("row_version = row_version + 1".to_string());
            }
            let sql = format!(
                "UPDATE main.agent_jobs SET {} WHERE state = 'running'",
                set_parts.join(", ")
            );
            let changed = tx.execute(&sql, rusqlite::params_from_iter(vals))?;
            tx.commit()?;
            Ok(changed)
        })
        .await?;
    if settled > 0 {
        eprintln!(
            "seedd start-up: settled {settled} running agent job(s) to lost (daemon_restart)"
        );
    }
    Ok(settled)
}

// #9664: Projected job view returned by `AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, and `AgentCancelJob`.
#[derive(Debug, Clone, Serialize)]
struct SeedJobView {
    id: Uuid,
    job_id: Uuid,
    owner_session_id: Uuid,
    project_id: Option<Uuid>,
    kind: String,
    name: Option<String>,
    state: String,
    exit_code: Option<i32>,
    cwd: String,
    params: Value,
    result: Option<Value>,
    wake_job_id: Option<Uuid>,
    created_at: String,
    finished_at: Option<String>,
}

// #9664: Load one `SeedJobView` from `main.agent_jobs` by canonical `job_id`.
fn load_job_view(
    conn: &Connection,
    schema: &AgentJobsSchema,
    job_id: Uuid,
) -> Result<Option<SeedJobView>> {
    if !schema.exists {
        return Ok(None);
    }
    let project_expr = if schema.has_project_id {
        "project_id"
    } else {
        "NULL"
    };
    let exit_expr = if schema.has_exit_code {
        "exit_code"
    } else {
        "NULL"
    };
    let result_expr = if schema.has_result_json {
        "result_json"
    } else {
        "NULL"
    };
    let wake_expr = if schema.has_wake_job_id {
        "wake_job_id"
    } else {
        "NULL"
    };
    let finished_expr = if schema.has_finished_at {
        "finished_at"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, owner_session_id, {project_expr}, kind, name, params_json, cwd, state, \
                {exit_expr}, {result_expr}, {wake_expr}, created_at, {finished_expr} \
         FROM main.agent_jobs WHERE id = ?1"
    );
    type RawJobRow = (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<i32>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );
    let row: Option<RawJobRow> = conn
        .query_row(&sql, params![job_id.to_string()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
            ))
        })
        .optional()?;
    let Some(raw) = row else {
        return Ok(None);
    };
    decode_job_view(raw).map(Some)
}

// #9664: Decode one raw SQLite `main.agent_jobs` row into a `SeedJobView`.
#[allow(clippy::type_complexity)]
fn decode_job_view(
    raw: (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<i32>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    ),
) -> Result<SeedJobView> {
    let (
        id_str,
        owner_str,
        project_str,
        kind,
        name,
        params_json,
        cwd,
        state,
        exit_code,
        result_json,
        wake_job_str,
        created_at,
        finished_at,
    ) = raw;
    let id = parse_canonical_uuid(&id_str)
        .ok_or_else(|| DaemonError::Store(format!("invalid agent_jobs.id: {id_str}")))?;
    let owner_session_id = parse_canonical_uuid(&owner_str).ok_or_else(|| {
        DaemonError::Store(format!("invalid agent_jobs.owner_session_id: {owner_str}"))
    })?;
    let project_id = project_str.as_deref().and_then(parse_canonical_uuid);
    let wake_job_id = wake_job_str.as_deref().and_then(parse_canonical_uuid);
    let params = serde_json::from_str::<Value>(&params_json).unwrap_or(Value::Null);
    let result = result_json
        .as_deref()
        .and_then(|raw_res| serde_json::from_str::<Value>(raw_res).ok());
    Ok(SeedJobView {
        id,
        job_id: id,
        owner_session_id,
        project_id,
        kind,
        name,
        state,
        exit_code,
        cwd,
        params,
        result,
        wake_job_id,
        created_at,
        finished_at,
    })
}

// #9664: Validate `source`'s working directory (`sandbox_root` if present, else `working_dir`):
// #9664: must exist, be a real non-symlink directory, lie outside old-harness property, outside
// #9664: the configured seed home and both default homes, except for the session's own sandbox.
fn verify_job_cwd(
    seed_home: &Path,
    sandbox_base: &Path,
    source_session_id: Uuid,
    raw_cwd: &Path,
) -> Result<PathBuf> {
    if !raw_cwd.is_absolute() {
        return Err(structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory must be an absolute path",
        ));
    }
    if identity::check_not_old_harness(raw_cwd).is_err() {
        return Err(structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory lies inside protected old-harness property",
        ));
    }
    let meta = std::fs::symlink_metadata(raw_cwd).map_err(|_| {
        structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory does not exist",
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory must be a real non-symlink directory",
        ));
    }
    let cwd = std::fs::canonicalize(raw_cwd).map_err(|_| {
        structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory could not be canonicalized",
        )
    })?;
    if identity::check_not_old_harness(&cwd).is_err() {
        return Err(structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory resolves inside protected old-harness property",
        ));
    }
    let canon_home = std::fs::canonicalize(seed_home).unwrap_or_else(|_| seed_home.to_path_buf());
    let canon_sandbox_base =
        std::fs::canonicalize(sandbox_base).unwrap_or_else(|_| sandbox_base.to_path_buf());
    let allowed_sandbox = canon_sandbox_base.join(source_session_id.to_string());
    let allowed_home_sandbox = canon_home
        .join("sandboxes")
        .join(source_session_id.to_string());
    let inside_own_sandbox =
        cwd.starts_with(&allowed_sandbox) || cwd.starts_with(&allowed_home_sandbox);

    if cwd.starts_with(&canon_home) && !inside_own_sandbox {
        return Err(structured_refusal(
            AGENT_JOB_INVALID_REQUEST,
            "source session working directory inside SEED_HOME outside its own sandbox is forbidden",
        ));
    }
    if let Some(canon_user) =
        HostAnchors::for_this_host(sandbox_base.to_path_buf()).map(|anchors| anchors.home)
    {
        for forbidden in [
            canon_user.join(identity::old_harness::HOME_DIR_NAME),
            canon_user.join(identity::HOME_DIR_NAME),
        ] {
            if cwd.starts_with(&forbidden) && !inside_own_sandbox {
                return Err(structured_refusal(
                    AGENT_JOB_INVALID_REQUEST,
                    format!(
                        "source session working directory inside ~/{} or ~/{} is forbidden",
                        identity::old_harness::HOME_DIR_NAME,
                        identity::HOME_DIR_NAME,
                    ),
                ));
            }
        }
    }
    Ok(cwd)
}

// #9664: Descriptor-relative directory open flags refusing symlinks and non-directories atomically.
#[cfg(unix)]
fn verified_dir_oflags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

// #9664: Validate that a single relative directory component is safe (no slashes, NUL, `.`, `..`).
#[cfg(unix)]
fn validate_single_component(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            "invalid relative directory component for Seed job scratch",
        ));
    }
    Ok(())
}

// #9664: Open an already-canonicalized root directory without following symlinks and verify
// #9664: via `fstat` that it is a real directory owned by the daemon's effective UID.
#[cfg(unix)]
fn open_verified_dir_root(root: &Path) -> Result<OwnedFd> {
    let fd = open(root, verified_dir_oflags(), Mode::empty()).map_err(|err| {
        structured_refusal(
            REASON_UNSUPPORTED,
            format!(
                "cannot open verified root directory {}: {err}",
                root.display()
            ),
        )
    })?;
    let st = fstat(&fd).map_err(|err| {
        DaemonError::Process(format!(
            "cannot fstat root directory {}: {err}",
            root.display()
        ))
    })?;
    if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFDIR) {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            format!("root path {} is not a directory", root.display()),
        ));
    }
    Ok(fd)
}

// #9664: Verify `fstat` invariants on an opened directory descriptor (real directory, owned by
// #9664: daemon EUID, neither group- nor world-writable).
#[cfg(unix)]
fn verify_dir_fd_metadata(fd: &OwnedFd, label: &str, expected_uid: u32) -> Result<()> {
    let st = fstat(fd).map_err(|err| {
        DaemonError::Process(format!("cannot fstat job directory `{label}`: {err}"))
    })?;
    if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFDIR) {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            format!("job scratch `{label}` is not a directory"),
        ));
    }
    if st.st_uid != expected_uid {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            format!("job scratch `{label}` is not owned by the daemon user"),
        ));
    }
    if (st.st_mode & (0o022 as nix::libc::mode_t)) != 0 {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            format!("job scratch `{label}` has unsafe group/world-writable permissions"),
        ));
    }
    Ok(())
}

// #9664: Step into or create `<parent>/<name>` strictly via descriptor-relative `mkdirat` +
// #9664: `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` + `fstat` verification.
#[cfg(unix)]
fn ensure_subdir_at(
    parent: BorrowedFd<'_>,
    name: &str,
    mode: Mode,
    must_be_new: bool,
    expected_uid: u32,
) -> Result<OwnedFd> {
    validate_single_component(name)?;
    match mkdirat(parent, name, mode) {
        Ok(()) => {}
        Err(Errno::EEXIST) if !must_be_new => {}
        Err(Errno::EEXIST) => {
            return Err(structured_refusal(
                REASON_UNSUPPORTED,
                format!("job scratch directory `{name}` already exists"),
            ));
        }
        Err(err) => {
            return Err(DaemonError::Process(format!(
                "failed to mkdirat job scratch `{name}`: {err}"
            )));
        }
    }
    let fd = openat(parent, name, verified_dir_oflags(), Mode::empty()).map_err(|err| {
        structured_refusal(
            REASON_UNSUPPORTED,
            format!("job scratch `{name}` is a symlink or non-directory: {err}"),
        )
    })?;
    verify_dir_fd_metadata(&fd, name, expected_uid)?;
    Ok(fd)
}

// #9664: Open an existing `<parent>/<name>` strictly via descriptor-relative `openat`
// #9664: (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`) + `fstat` verification.
#[cfg(unix)]
fn open_existing_subdir_at(
    parent: BorrowedFd<'_>,
    name: &str,
    expected_uid: u32,
) -> Result<OwnedFd> {
    validate_single_component(name)?;
    let fd = openat(parent, name, verified_dir_oflags(), Mode::empty()).map_err(|err| {
        structured_refusal(
            REASON_UNSUPPORTED,
            format!("job scratch `{name}` missing or replaced with symlink: {err}"),
        )
    })?;
    verify_dir_fd_metadata(&fd, name, expected_uid)?;
    Ok(fd)
}

// #9664: Descriptor-relative recursive directory removal (`openat(O_NOFOLLOW)` + `Dir::from_fd`
// #9664: + `unlinkat(NoRemoveDir | RemoveDir)`). NEVER follows symlinks and NEVER calls
// #9664: pathname-based `std::fs::remove_dir_all` on untrusted sandbox contents.
#[cfg(unix)]
fn remove_dir_tree_at(parent: BorrowedFd<'_>, name: &std::ffi::CStr, depth: usize) {
    if depth > MAX_SCRATCH_CLEANUP_DEPTH {
        return;
    }
    let child_fd = match openat(parent, name, verified_dir_oflags(), Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return,
        Err(Errno::ELOOP | Errno::ENOTDIR) => {
            // #9664: Target itself is a symlink or non-directory; unlink without following.
            let _ = unlinkat(parent, name, UnlinkatFlags::NoRemoveDir);
            return;
        }
        Err(_) => return,
    };
    // #9664: Ensure owner RWX on the verified directory fd so `0o500` child subdirs still unlink.
    let _ = fchmod(&child_fd, Mode::S_IRWXU);
    let Ok(mut dir) = nix::dir::Dir::from_fd(child_fd) else {
        return;
    };
    let mut entries: Vec<(CString, Option<nix::dir::Type>)> = Vec::new();
    for entry in dir.iter().flatten() {
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if let Ok(cname) = CString::new(bytes) {
            entries.push((cname, entry.file_type()));
        }
    }
    for (entry_name, entry_type) in &entries {
        match entry_type {
            Some(nix::dir::Type::Directory) => {
                remove_dir_tree_at(dir.as_fd(), entry_name.as_c_str(), depth + 1);
            }
            Some(_) => {
                // #9664: Symlinks, files, FIFOs, sockets: unlink directly without following.
                let _ = unlinkat(
                    dir.as_fd(),
                    entry_name.as_c_str(),
                    UnlinkatFlags::NoRemoveDir,
                );
            }
            None => {
                // #9664: Filesystem omitted `d_type`: attempt non-dir unlink first, recurse only on EISDIR/EPERM.
                if let Err(Errno::EISDIR | Errno::EPERM) = unlinkat(
                    dir.as_fd(),
                    entry_name.as_c_str(),
                    UnlinkatFlags::NoRemoveDir,
                ) {
                    remove_dir_tree_at(dir.as_fd(), entry_name.as_c_str(), depth + 1);
                }
            }
        }
    }
    drop(dir);
    let _ = unlinkat(parent, name, UnlinkatFlags::RemoveDir);
}

// #9664: Prepared per-job child-writable directories strictly inside `<cwd>/.rsi-tmp/seed-jobs/`.
#[derive(Debug, Clone)]
struct JobScratchDirs {
    target_dir: PathBuf,
    tmp_dir: PathBuf,
    home_dir: PathBuf,
}

// #9664: Create and verify `<cwd>/.rsi-tmp/seed-jobs/{target,tmp-<job_id>,home-<job_id>}` (`0700`)
// #9664: strictly through descriptor-relative `mkdirat`/`openat(O_NOFOLLOW)` + `fstat`.
#[cfg(unix)]
fn prepare_job_scratch_dirs(cwd: &Path, job_id: Uuid) -> Result<JobScratchDirs> {
    let euid = geteuid().as_raw();
    let cwd_fd = open_verified_dir_root(cwd)?;
    let rsi_tmp_fd = ensure_subdir_at(cwd_fd.as_fd(), ".rsi-tmp", Mode::S_IRWXU, false, euid)?;
    let seed_jobs_fd =
        ensure_subdir_at(rsi_tmp_fd.as_fd(), "seed-jobs", Mode::S_IRWXU, false, euid)?;
    let _target_fd = ensure_subdir_at(seed_jobs_fd.as_fd(), "target", Mode::S_IRWXU, false, euid)?;
    let tmp_name = format!("tmp-{job_id}");
    let home_name = format!("home-{job_id}");
    let _tmp_fd = ensure_subdir_at(seed_jobs_fd.as_fd(), &tmp_name, Mode::S_IRWXU, true, euid)?;
    let _home_fd = ensure_subdir_at(seed_jobs_fd.as_fd(), &home_name, Mode::S_IRWXU, true, euid)?;
    let base = cwd.join(".rsi-tmp").join("seed-jobs");
    Ok(JobScratchDirs {
        target_dir: base.join("target"),
        tmp_dir: base.join(tmp_name),
        home_dir: base.join(home_name),
    })
}

// #9664: Re-verify all scratch directories right before spawn strictly via descriptor-relative
// #9664: `openat(O_NOFOLLOW | O_DIRECTORY)` + `fstat` without following any symlink.
#[cfg(unix)]
fn reverify_job_scratch_dirs(cwd: &Path, job_id: Uuid) -> Result<JobScratchDirs> {
    let euid = geteuid().as_raw();
    let cwd_fd = open_verified_dir_root(cwd)?;
    let rsi_tmp_fd = open_existing_subdir_at(cwd_fd.as_fd(), ".rsi-tmp", euid)?;
    let seed_jobs_fd = open_existing_subdir_at(rsi_tmp_fd.as_fd(), "seed-jobs", euid)?;
    let _target_fd = open_existing_subdir_at(seed_jobs_fd.as_fd(), "target", euid)?;
    let tmp_name = format!("tmp-{job_id}");
    let home_name = format!("home-{job_id}");
    let _tmp_fd = open_existing_subdir_at(seed_jobs_fd.as_fd(), &tmp_name, euid)?;
    let _home_fd = open_existing_subdir_at(seed_jobs_fd.as_fd(), &home_name, euid)?;
    let base = cwd.join(".rsi-tmp").join("seed-jobs");
    Ok(JobScratchDirs {
        target_dir: base.join("target"),
        tmp_dir: base.join(tmp_name),
        home_dir: base.join(home_name),
    })
}

// #9664: Descriptor-relative post-settle removal of `tmp-<job_id>` and `home-<job_id>` anchored
// #9664: to the verified `seed-jobs` `OwnedFd` (zero `std::fs::remove_dir_all`, symlink-safe).
#[cfg(unix)]
fn cleanup_job_scratch_dirs(cwd: &Path, job_id: Uuid) {
    let euid = geteuid().as_raw();
    let Ok(cwd_fd) = open_verified_dir_root(cwd) else {
        return;
    };
    let Ok(rsi_tmp_fd) = open_existing_subdir_at(cwd_fd.as_fd(), ".rsi-tmp", euid) else {
        return;
    };
    let Ok(seed_jobs_fd) = open_existing_subdir_at(rsi_tmp_fd.as_fd(), "seed-jobs", euid) else {
        return;
    };
    for name in [format!("tmp-{job_id}"), format!("home-{job_id}")] {
        if let Ok(cname) = CString::new(name) {
            remove_dir_tree_at(seed_jobs_fd.as_fd(), cname.as_c_str(), 0);
        }
    }
}

// #9664: Opened `<SEED_HOME>/jobs/<job_id>.log` paired with its verified `<SEED_HOME>/jobs`
// #9664: directory `OwnedFd` so admission rollback or deduplication unlinks strictly via `unlinkat`.
#[cfg(unix)]
struct CreatedJobLog {
    jobs_dir_fd: OwnedFd,
    log_name: String,
    log_path: PathBuf,
    status_path: PathBuf,
    file: File,
}

#[cfg(unix)]
impl CreatedJobLog {
    // #9664: Unlink `<job_id>.log` relative to the retained verified `jobs_dir_fd` (`unlinkat`).
    fn unlink_and_drop(self) {
        let Self {
            jobs_dir_fd,
            log_name,
            file,
            ..
        } = self;
        drop(file);
        let _ = unlinkat(
            jobs_dir_fd.as_fd(),
            log_name.as_str(),
            UnlinkatFlags::NoRemoveDir,
        );
    }
}

// #9664: Ensure `<SEED_HOME>/jobs` (`0700` verified dir fd) and create `<job_id>.log` (`0600`
// #9664: `O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`) via `openat`, retaining
// #9664: `jobs_dir_fd` for descriptor-relative cleanup if admission rolls back or deduplicates.
#[cfg(unix)]
fn create_job_log_file(seed_home: &Path, job_id: Uuid) -> Result<CreatedJobLog> {
    let canon_home = std::fs::canonicalize(seed_home).map_err(|err| {
        DaemonError::Process(format!(
            "cannot canonicalize seed home {}: {err}",
            seed_home.display()
        ))
    })?;
    let euid = geteuid().as_raw();
    let home_fd = open_verified_dir_root(&canon_home)?;
    let jobs_fd = ensure_subdir_at(home_fd.as_fd(), "jobs", Mode::S_IRWXU, false, euid)?;
    let log_name = format!("{job_id}.log");
    let log_fd = openat(
        jobs_fd.as_fd(),
        log_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|err| {
        DaemonError::Process(format!(
            "cannot create job log {}/{log_name}: {err}",
            canon_home.join("jobs").display()
        ))
    })?;
    let jobs_dir = canon_home.join("jobs");
    let log_path = jobs_dir.join(&log_name);
    let status_path = jobs_dir.join(format!("{job_id}.status"));
    Ok(CreatedJobLog {
        jobs_dir_fd: jobs_fd,
        log_name,
        log_path,
        status_path,
        file: File::from(log_fd),
    })
}

// #9664: Safely read up to `max_bytes` UTF-8 tail bytes from `<SEED_HOME>/jobs/<job_id>.log`
// #9664: via descriptor-relative `openat(O_NOFOLLOW | O_CLOEXEC)` + `fstat(S_IFREG)`, applying
// #9664: `redact_session_tokens_exhaustive` BEFORE tail clipping so truncation never bisects a bearer.
#[cfg(unix)]
pub(crate) fn read_safe_job_log_tail(
    seed_home: &Path,
    job_id: Uuid,
    max_bytes: usize,
) -> (String, bool) {
    let Ok(canon_home) = std::fs::canonicalize(seed_home) else {
        return (String::new(), false);
    };
    let euid = geteuid().as_raw();
    let Ok(home_fd) = open_verified_dir_root(&canon_home) else {
        return (String::new(), false);
    };
    let Ok(jobs_fd) = open_existing_subdir_at(home_fd.as_fd(), "jobs", euid) else {
        return (String::new(), false);
    };
    let log_name = format!("{job_id}.log");
    let Ok(log_fd) = openat(
        jobs_fd.as_fd(),
        log_name.as_str(),
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) else {
        return (String::new(), false);
    };
    let Ok(st) = fstat(&log_fd) else {
        return (String::new(), false);
    };
    if !SFlag::from_bits_truncate(st.st_mode).contains(SFlag::S_IFREG) {
        return (String::new(), false);
    }
    let file = File::from(log_fd);
    let mut raw = Vec::new();
    if file
        .take((SEED_JOB_LOG_MAX_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw)
        .is_err()
    {
        return (String::new(), false);
    }
    let hit_file_cap = raw.len() > SEED_JOB_LOG_MAX_BYTES;
    if hit_file_cap {
        raw.truncate(SEED_JOB_LOG_MAX_BYTES);
    }
    let text = String::from_utf8_lossy(&raw);
    let file_marked_truncated = text.contains(LOG_TRUNCATION_MARKER.trim());
    // #9664: Exhaustively redact live session tokens BEFORE clipping the tail window.
    let redacted = redact_session_tokens_exhaustive(&text);
    if max_bytes == 0 {
        return (
            String::new(),
            hit_file_cap || file_marked_truncated || !redacted.is_empty(),
        );
    }
    if redacted.len() <= max_bytes {
        return (redacted.into_owned(), hit_file_cap || file_marked_truncated);
    }
    let mut start = redacted.len() - max_bytes;
    while start < redacted.len() && !redacted.is_char_boundary(start) {
        start += 1;
    }
    (redacted[start..].to_string(), true)
}

// #9664: Build flag-safe Cargo argv from a validated `SeedJobSpec` (ZERO shell, ZERO `--features`).
fn build_cargo_args(spec: &SeedJobSpec) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    match spec {
        SeedJobSpec::Build(b) => {
            args.push(b.command.as_str().into());
            if b.workspace {
                args.push("--workspace".into());
            }
            if let Some(ref pkg) = b.package {
                args.push("-p".into());
                args.push(pkg.into());
            }
            if b.all_targets {
                args.push("--all-targets".into());
            }
            if b.lib {
                args.push("--lib".into());
            }
            for bin in &b.bins {
                args.push("--bin".into());
                args.push(bin.into());
            }
            if let Some(ref test_name) = b.test {
                args.push("--test".into());
                args.push(test_name.into());
            }
            if b.release {
                args.push("--release".into());
            }
        }
        SeedJobSpec::Test(t) => {
            args.push("test".into());
            if t.workspace {
                args.push("--workspace".into());
            }
            if let Some(ref pkg) = t.package {
                args.push("-p".into());
                args.push(pkg.into());
            }
            if t.lib {
                args.push("--lib".into());
            }
            for bin in &t.bins {
                args.push("--bin".into());
                args.push(bin.into());
            }
            if let Some(ref test_name) = t.test {
                args.push("--test".into());
                args.push(test_name.into());
            }
            if t.no_run {
                args.push("--no-run".into());
            }
            if t.release {
                args.push("--release".into());
            }
            if !t.no_run && (!t.filters.is_empty() || t.test_threads.is_some()) {
                args.push("--".into());
                for filter in &t.filters {
                    args.push(filter.into());
                }
                if let Some(threads) = t.test_threads {
                    args.push(format!("--test-threads={threads}").into());
                }
            }
        }
    }
    args
}

// #9664: Resolve sanitized toolchain `PATH`, `cargo` executable, and optional read-only
// #9664: `RUSTUP_HOME` / `CARGO_HOME` outside `<SEED_HOME>` and old-harness property.
struct ResolvedToolchain {
    cargo_bin: PathBuf,
    sanitized_path: OsString,
    rustup_home: Option<PathBuf>,
    cargo_home: Option<PathBuf>,
}

fn resolve_toolchain(
    seed_home: &Path,
    anchors: &HostAnchors,
    rules: &[NeverGrantRule],
) -> Result<ResolvedToolchain> {
    let canon_seed_home =
        std::fs::canonicalize(seed_home).unwrap_or_else(|_| seed_home.to_path_buf());
    let safe_dirs = sanitized_path_dirs(&canon_seed_home, anchors, rules);
    let mut cargo_bin: Option<PathBuf> = None;
    for dir in &safe_dirs {
        let candidate = dir.join("cargo");
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111) != 0
            && identity::check_not_old_harness(&candidate).is_ok()
            && let Ok(real) = std::fs::canonicalize(&candidate)
            && identity::check_not_old_harness(&real).is_ok()
        {
            cargo_bin = Some(candidate);
            break;
        }
    }
    let Some(cargo_bin) = cargo_bin else {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            "could not locate a safe `cargo` executable on sanitized PATH",
        ));
    };
    let sanitized_path = std::env::join_paths(&safe_dirs).map_err(|err| {
        DaemonError::Process(format!("failed to join sanitized PATH for Seed job: {err}"))
    })?;

    let resolve_ro_dir =
        |env_name: &str, default_rel: &str, allow_cargo_home: bool| -> Option<PathBuf> {
            let candidate = identity::env_var_os(env_name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| Some(anchors.home.join(default_rel)))?;
            let meta = std::fs::symlink_metadata(&candidate).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            let canon = std::fs::canonicalize(&candidate).ok()?;
            if canon == anchors.home
                || canon.starts_with(&canon_seed_home)
                || old_harness_conflict(&canon, anchors).is_some()
            {
                return None;
            }
            // #9664: `CARGO_HOME` contains protected `credentials.toml`, so `gather_host` grants only
            // #9664: its safe read-only children (`CARGO_RO`) and `.package-cache`; every other dir
            // #9664: must clear `never_grant_conflict` completely.
            if !allow_cargo_home && never_grant_conflict(&canon, rules).is_some() {
                return None;
            }
            let canon_default_cargo = std::fs::canonicalize(anchors.home.join(".cargo")).ok();
            if allow_cargo_home
                && canon_default_cargo.as_deref() != Some(canon.as_path())
                && never_grant_conflict(&canon, rules).is_some()
            {
                return None;
            }
            Some(canon)
        };
    let rustup_home = resolve_ro_dir("RUSTUP_HOME", ".rustup", false);
    let cargo_home = resolve_ro_dir("CARGO_HOME", ".cargo", true);

    Ok(ResolvedToolchain {
        cargo_bin,
        sanitized_path,
        rustup_home,
        cargo_home,
    })
}

// #9664: Build the confined (under `Enforce`) or wiped-env (under `Off`/`Probe`) Cargo command.
// #9664: Always enforces `fence_floor`, clears `policy.unix_sockets`, wipes inherited env vars,
// #9664: sets `process_group(0)`, and keeps all writable child scratch inside `<cwd>/.rsi-tmp/seed-jobs/`.
fn build_confined_cargo_command(
    daemon: &Daemon,
    cwd: &Path,
    scratch: &JobScratchDirs,
    spec: &SeedJobSpec,
) -> Result<tokio::process::Command> {
    let status = rsid_providers::worker_isolation::status();
    fence_floor(RuntimeSandboxStatus::from_worker_status(&status))?;

    let Some(mut anchors) = HostAnchors::for_this_host(daemon.sandboxes.base().to_path_buf())
    else {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            "no home directory to anchor worker filesystem isolation for Seed job",
        ));
    };
    // #9664: Pin `data_dir` and `daemon_state_dir` to the live `daemon.home` (`--home`) so
    // #9664: `never_grant` and Seatbelt protect `<SEED_HOME>` even when `SEED_HOME` is unset in env.
    anchors.data_dir = daemon.home.clone();
    anchors.daemon_state_dir = Some(daemon.home.clone());
    let anchors = anchors.canonicalized();
    let rules = never_grant(&anchors);
    let toolchain = resolve_toolchain(&daemon.home, &anchors, &rules)?;
    let args = build_cargo_args(spec);

    let configure_common = |cmd: &mut tokio::process::Command| {
        cmd.args(&args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .env("PATH", &toolchain.sanitized_path)
            .env("HOME", &scratch.home_dir)
            .env("TMPDIR", &scratch.tmp_dir)
            .env("CARGO_TARGET_DIR", &scratch.target_dir)
            .env("LANG", "C.UTF-8")
            .env("TERM", "dumb")
            .env("RUST_BACKTRACE", "1");
        if let Some(ref rustup) = toolchain.rustup_home {
            cmd.env("RUSTUP_HOME", rustup);
        }
        if let Some(ref cargo_home) = toolchain.cargo_home {
            cmd.env("CARGO_HOME", cargo_home);
        }
    };

    if status.mode != WorkerFsIsolationMode::Enforce {
        let mut cmd = tokio::process::Command::new(&toolchain.cargo_bin);
        configure_common(&mut cmd);
        return Ok(cmd);
    }

    // #9664: Build strict `SessionFsPolicy` for the confined Cargo tree with zero daemon socket
    // #9664: access (`policy.unix_sockets.clear()`), zero provider config dir, and zero SSH grants.
    let env_path = toolchain.sanitized_path.clone();
    let env_rustup = toolchain.rustup_home.clone();
    let env_cargo = toolchain.cargo_home.clone();
    let env_lookup = move |name: &str| -> Option<OsString> {
        match name {
            "PATH" => Some(env_path.clone()),
            "RUSTUP_HOME" => env_rustup.clone().map(PathBuf::into_os_string),
            "CARGO_HOME" => env_cargo.clone().map(PathBuf::into_os_string),
            _ => None,
        }
    };
    let mut host =
        rsi_worker_fence::host::gather_host(&anchors, &env_lookup, Some(&toolchain.cargo_bin));
    host.install_dir = None;
    host.guard_tools = None;
    host.provider_config_dir = None;
    host.provider_config_dir_shared = false;
    host.unix_sockets.clear();
    host.messaging_socket_dir = None;
    host.ssh = SshInputs::default();

    let sandbox = rsi_worker_fence::host::SandboxFsFacts {
        working_dir: cwd.to_path_buf(),
        cargo_target_dir: Some(scratch.target_dir.clone()),
        tmpdir: Some(scratch.tmp_dir.clone()),
        git_common_dir: None,
        daemon_rw_dirs: Vec::new(),
    };
    let extra = daemon.runtime.worker_fs_isolation_extra_paths();
    let inputs = rsi_worker_fence::host::launch_inputs(&host, &sandbox, &|_| None, &extra);
    let mut policy = SessionFsPolicy::for_launch(&inputs, &anchors);
    // #9664: Confined Cargo jobs NEVER receive any pathname Unix socket grant (blocks `<SEED_HOME>/daemon.sock`).
    policy.unix_sockets.clear();
    if let Some(refused) = policy.required_refusal() {
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            format!(
                "Seed job confinement refused required grant `{}`: {}",
                refused.source, refused.reason
            ),
        ));
    }

    // #9664: Construct the OS-native kernel fence via `LandlockFence::from_policy` (Landlock on
    // #9664: Linux; Seatbelt with object-store + protected-path routing on macOS).
    let fence = rsi_worker_fence::landlock::LandlockFence::from_policy(&policy).map_err(|err| {
        structured_refusal(
            REASON_UNSUPPORTED,
            format!("cannot construct worker filesystem fence for Seed job: {err}"),
        )
    })?;

    #[cfg(not(target_os = "macos"))]
    {
        let mut cmd = tokio::process::Command::new(&toolchain.cargo_bin);
        configure_common(&mut cmd);
        fence.confine_tokio(&mut cmd);
        Ok(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = fence.tokio_command(&toolchain.cargo_bin);
        configure_common(&mut cmd);
        Ok(cmd)
    }
}

// #9664: Send a signal safely to an isolated job process group (`-pgid`), refusing `pgid <= 1`
// #9664: or the daemon's own pid/pgrp.
fn send_pgid_signal(pgid: i32, signal: Signal) {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let self_pgrp = nix::unistd::getpgrp().as_raw();
    if pgid <= 1 || pgid == self_pid || pgid == self_pgrp {
        return;
    }
    let _ = killpg(Pid::from_raw(pgid), signal);
}

// #9664: Terminate an owned job process group (`-SIGTERM` -> grace -> `-SIGKILL`) strictly
// #9664: BEFORE reaping the leader via `OwnedGroupLeader::reap`: `active_pgid` is disarmed
// #9664: under lock before `reap()` so zero signals can ever fire after PID reuse becomes possible.
async fn kill_owned_group_and_reap(
    mut leader: OwnedGroupLeader,
    handle: &RunningJobHandle,
    reason: &str,
) {
    let _ = handle.signal_live_pgid(Signal::SIGTERM);
    // #9664: Wait boundedly for leader exit WITHOUT reaping (`waitid(WEXITED | WNOWAIT)`),
    // #9664: so the leader stays zombie and pins `-pgid` until `-SIGKILL` sweeps all descendants.
    let _ = tokio::time::timeout(JOB_CANCEL_GRACE, leader.exited()).await;
    handle.disarm_pgid_before_reap(&leader, true, reason);
    let _ = tokio::time::timeout(Duration::from_secs(2), leader.reap()).await;
}

// #9664: Single unified streaming, exhaustively bearer-redacted, 256 KiB-capped log writer
// #9664: shared across BOTH `stdout` and `stderr`. Keeps per-pipe UTF-8 continuation tails so
// #9664: multi-byte chars are never corrupted, then feeds ALL decoded text into ONE rolling
// #9664: `pending` buffer so even a bearer split half on stdout and half on stderr is redacted
// #9664: on the combined stream before any byte reaches disk.
struct RedactingCappedLogWriter {
    file: File,
    written: usize,
    truncated: bool,
    pending: String,
    out_utf8_tail: Vec<u8>,
    err_utf8_tail: Vec<u8>,
}

impl RedactingCappedLogWriter {
    fn new(file: File) -> Self {
        Self {
            file,
            written: 0,
            truncated: false,
            pending: String::new(),
            out_utf8_tail: Vec::new(),
            err_utf8_tail: Vec::new(),
        }
    }

    fn content_budget() -> usize {
        SEED_JOB_LOG_MAX_BYTES.saturating_sub(LOG_TRUNCATION_MARKER.len())
    }

    fn push_bytes(&mut self, is_stderr: bool, chunk: &[u8]) {
        if self.truncated || chunk.is_empty() {
            return;
        }
        let utf8_tail = if is_stderr {
            &mut self.err_utf8_tail
        } else {
            &mut self.out_utf8_tail
        };
        utf8_tail.extend_from_slice(chunk);
        loop {
            match std::str::from_utf8(utf8_tail) {
                Ok(valid) => {
                    self.pending.push_str(valid);
                    utf8_tail.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(prefix) = std::str::from_utf8(&utf8_tail[..valid_up_to]) {
                            self.pending.push_str(prefix);
                        }
                        utf8_tail.drain(..valid_up_to);
                    }
                    if let Some(invalid_len) = err.error_len() {
                        self.pending.push('\u{FFFD}');
                        utf8_tail.drain(..invalid_len);
                    } else {
                        // #9664: Incomplete trailing multi-byte UTF-8 sequence; wait for next read.
                        break;
                    }
                }
            }
        }
        self.flush_buffer(false);
    }

    // #9664: Flush any trailing incomplete UTF-8 bytes of one closed stream into unified `pending`.
    fn close_stream(&mut self, is_stderr: bool) {
        if self.truncated {
            return;
        }
        let utf8_tail = if is_stderr {
            &mut self.err_utf8_tail
        } else {
            &mut self.out_utf8_tail
        };
        if !utf8_tail.is_empty() {
            self.pending.push_str(&String::from_utf8_lossy(utf8_tail));
            utf8_tail.clear();
            self.flush_buffer(false);
        }
    }

    fn flush_buffer(&mut self, force_all: bool) {
        if self.truncated {
            self.pending.clear();
            self.out_utf8_tail.clear();
            self.err_utf8_tail.clear();
            return;
        }
        if force_all {
            if !self.out_utf8_tail.is_empty() {
                self.pending
                    .push_str(&String::from_utf8_lossy(&self.out_utf8_tail));
                self.out_utf8_tail.clear();
            }
            if !self.err_utf8_tail.is_empty() {
                self.pending
                    .push_str(&String::from_utf8_lossy(&self.err_utf8_tail));
                self.err_utf8_tail.clear();
            }
        }
        if self.pending.is_empty() {
            return;
        }
        let to_write = if force_all {
            let raw = std::mem::take(&mut self.pending);
            redact_session_tokens_exhaustive(&raw).into_owned()
        } else {
            // #9664: Redact the ENTIRE unified pending window FIRST so no token straddling a read
            // #9664: chunk or stdout/stderr seam can escape redaction, then hold back >= 256
            // #9664: trailing bytes (or commit up to `\n` whose prefix is already complete).
            let redacted = redact_session_tokens_exhaustive(&self.pending).into_owned();
            let split_at = if redacted.len() > LOG_REDACTION_HOLDBACK_BYTES {
                let mut idx = redacted.len() - LOG_REDACTION_HOLDBACK_BYTES;
                while idx > 0 && !redacted.is_char_boundary(idx) {
                    idx -= 1;
                }
                // #9664: Avoid splitting inside a `[REDACTED]` marker (respecting UTF-8 boundaries).
                let marker_len = SESSION_TOKEN_MARKER.len();
                let mut back_start = idx.saturating_sub(marker_len);
                while back_start > 0 && !redacted.is_char_boundary(back_start) {
                    back_start -= 1;
                }
                if let Some(rel) = redacted[back_start..idx].rfind('[')
                    && redacted[back_start + rel..].starts_with(SESSION_TOKEN_MARKER)
                {
                    idx = back_start + rel;
                }
                idx
            } else if let Some(nl) = redacted.rfind('\n') {
                nl + 1
            } else {
                0
            };
            if split_at == 0 {
                self.pending = redacted;
                return;
            }
            let mut committed = redacted;
            let remainder = committed.split_off(split_at);
            self.pending = remainder;
            committed
        };
        self.write_redacted_chunk(&to_write);
    }

    fn write_redacted_chunk(&mut self, text: &str) {
        if self.truncated || text.is_empty() {
            return;
        }
        let budget = Self::content_budget();
        let remaining = budget.saturating_sub(self.written);
        if text.len() <= remaining {
            if self.file.write_all(text.as_bytes()).is_ok() {
                self.written += text.len();
                let _ = self.file.flush();
            }
            return;
        }
        let mut end = remaining.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end > 0 && self.file.write_all(&text.as_bytes()[..end]).is_ok() {
            self.written += end;
        }
        if self
            .file
            .write_all(LOG_TRUNCATION_MARKER.as_bytes())
            .is_ok()
        {
            self.written += LOG_TRUNCATION_MARKER.len();
            let _ = self.file.flush();
        }
        self.truncated = true;
        self.pending.clear();
        self.out_utf8_tail.clear();
        self.err_utf8_tail.clear();
    }

    fn finish(mut self) -> bool {
        self.flush_buffer(true);
        let _ = self.file.flush();
        self.truncated
    }
}

// #9664: Drain stdout & stderr pipes concurrently into ONE unified `RedactingCappedLogWriter`.
async fn drain_job_pipes(
    mut stdout: Option<tokio::process::ChildStdout>,
    mut stderr: Option<tokio::process::ChildStderr>,
    mut writer: RedactingCappedLogWriter,
) -> bool {
    let mut out_buf = [0_u8; 4096];
    let mut err_buf = [0_u8; 4096];
    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            res = async { stdout.as_mut().expect("stdout").read(&mut out_buf).await }, if stdout.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        stdout = None;
                        writer.close_stream(false);
                    }
                    Ok(n) => writer.push_bytes(false, &out_buf[..n]),
                }
            }
            res = async { stderr.as_mut().expect("stderr").read(&mut err_buf).await }, if stderr.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        stderr = None;
                        writer.close_stream(true);
                    }
                    Ok(n) => writer.push_bytes(true, &err_buf[..n]),
                }
            }
        }
    }
    writer.finish()
}

// #9664: CAS-settle a `running` job row in `main.agent_jobs` (`running -> succeeded|failed|lost`),
// #9664: optionally disabling its attached internal `wake_job_id` inside the same `IMMEDIATE` tx.
async fn settle_job_row(
    daemon: &Arc<Daemon>,
    job_id: Uuid,
    target_state: &'static str,
    exit_code: Option<i32>,
    result_value: Value,
    disable_wake_reason: Option<&'static str>,
) -> Result<bool> {
    let scrubbed_result =
        redact_session_tokens_in_json_exhaustive(&result_value).unwrap_or(result_value);
    let result_json = serde_json::to_string(&scrubbed_result)?;
    let settled = daemon
        .write(move |store| -> Result<bool> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let schema = inspect_agent_jobs_schema(&tx)?;
            if !schema.exists {
                return Ok(false);
            }
            let wake_id: Option<Uuid> = if schema.has_wake_job_id {
                tx.query_row(
                    "SELECT wake_job_id FROM main.agent_jobs WHERE id = ?1",
                    params![job_id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .as_deref()
                .and_then(parse_canonical_uuid)
            } else {
                None
            };
            let now_str = canonical_timestamp(Utc::now());
            let mut set_parts = vec!["state = ?1".to_string()];
            let mut vals: Vec<rusqlite::types::Value> = vec![target_state.to_string().into()];
            if schema.has_exit_code {
                set_parts.push(format!("exit_code = ?{}", vals.len() + 1));
                vals.push(exit_code.map(i64::from).into());
            }
            if schema.has_result_json {
                set_parts.push(format!("result_json = ?{}", vals.len() + 1));
                vals.push(result_json.into());
            }
            if schema.has_finished_at {
                set_parts.push(format!("finished_at = ?{}", vals.len() + 1));
                vals.push(now_str.clone().into());
            }
            if schema.has_row_version {
                set_parts.push("row_version = row_version + 1".to_string());
            }
            let id_param = vals.len() + 1;
            vals.push(job_id.to_string().into());
            let sql = format!(
                "UPDATE main.agent_jobs SET {} WHERE id = ?{id_param} AND state = 'running'",
                set_parts.join(", ")
            );
            let changed = tx.execute(&sql, rusqlite::params_from_iter(vals))?;
            if changed == 1
                && let (Some(reason), Some(wid)) = (disable_wake_reason, wake_id)
            {
                let _ = crate::agent_wakes::disable_wake_row_by_id_tx(&tx, wid, &now_str, reason)?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
        .await?;
    Ok(settled)
}

// #9664: Background runner task owning one admitted Seed job from semaphore acquisition through
// #9664: confined spawn, log streaming, timeout/cancellation teardown, scratch cleanup, and settlement.
struct JobRunnerTaskInput {
    daemon: Arc<Daemon>,
    job_id: Uuid,
    source_session_id: Uuid,
    cwd: PathBuf,
    spec: SeedJobSpec,
    timeout_seconds: u64,
    log_file: File,
    handle: Arc<RunningJobHandle>,
}

// #9664: Durably CAS-settle a job row in SQLite, retrying with bounded exponential backoff
// #9664: (`25ms..500ms`) until SQLite commits OR `daemon.shutdown.is_cancelled()`. Never marks
// #9664: `handle.settled` or removes the active runtime entry while SQLite is still `'running'`.
#[allow(clippy::too_many_arguments)]
async fn finalize_and_settle_job_task(
    daemon: &Arc<Daemon>,
    handle: &Arc<RunningJobHandle>,
    job_id: Uuid,
    cwd: &Path,
    target_state: &'static str,
    exit_code: Option<i32>,
    result_value: Value,
    disable_wake_reason: Option<&'static str>,
) {
    cleanup_job_scratch_dirs(cwd, job_id);
    let mut backoff = Duration::from_millis(25);
    let mut attempt: u64 = 0;
    loop {
        attempt = attempt.saturating_add(1);
        match settle_job_row(
            daemon,
            job_id,
            target_state,
            exit_code,
            result_value.clone(),
            disable_wake_reason,
        )
        .await
        {
            Ok(_) => break,
            Err(err) => {
                if daemon.shutdown.is_cancelled() {
                    tracing::error!(
                        %job_id,
                        attempt,
                        %err,
                        target_state,
                        "daemon shutdown aborted Seed job SQLite settlement"
                    );
                    break;
                }
                if attempt == 1 || attempt == 5 || attempt.is_multiple_of(20) {
                    tracing::warn!(
                        %job_id,
                        attempt,
                        %err,
                        "transient Seed job SQLite settlement error; retrying until committed"
                    );
                }
                tokio::select! {
                    biased;
                    () = daemon.shutdown.cancelled() => {
                        tracing::error!(
                            %job_id,
                            attempt,
                            target_state,
                            "daemon shutdown interrupted Seed job SQLite settlement retry"
                        );
                        break;
                    }
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_millis(500));
            }
        }
    }
    *handle
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = JobRuntimeState::Finished;
    daemon.jobs.remove(job_id);
    handle.settled.cancel();
    if !daemon.shutdown.is_cancelled() {
        daemon.notify_operator_messages();
    }
}

async fn run_seed_job_task(input: JobRunnerTaskInput) {
    let JobRunnerTaskInput {
        daemon,
        job_id,
        source_session_id,
        cwd,
        spec,
        timeout_seconds,
        log_file,
        handle,
    } = input;

    // #9664: Acquire one of the `MAX_CONCURRENT_JOB_PROCS = 2` execution slots while staying
    // #9664: immediately cancellable if `AgentCancelJob`, `AgentHalt`, or daemon shutdown arrives.
    let permit: Option<OwnedSemaphorePermit> = tokio::select! {
        biased;
        () = handle.cancel.cancelled() => None,
        () = daemon.shutdown.cancelled() => {
            handle.request_cancel(JobCancelReason::DaemonStopping);
            None
        }
        acquired = Arc::clone(&daemon.jobs.semaphore).acquire_owned() => acquired.ok(),
    };

    let Some(_permit) = permit else {
        let (state, result, wake_disable) = match handle.reason() {
            Some(JobCancelReason::DaemonStopping) => {
                ("lost", json!({ "reason": "daemon_shutdown" }), None)
            }
            Some(JobCancelReason::SessionHalted) => (
                "failed",
                json!({ "cancelled": true, "reason": "session_halted" }),
                Some("job_cancelled"),
            ),
            _ => (
                "failed",
                json!({ "cancelled": true }),
                Some("job_cancelled"),
            ),
        };
        drop(log_file);
        finalize_and_settle_job_task(
            &daemon,
            &handle,
            job_id,
            &cwd,
            state,
            None,
            result,
            wake_disable,
        )
        .await;
        return;
    };

    // #9664: Hold `sandboxes.hold_spawns()` across pre-spawn re-verification + fence construction
    // #9664: + `cmd.spawn()` so a concurrent `UpdateDaemonConfig` cannot race confinement mode.
    let spawn_result = {
        let _spawns = daemon.sandboxes.hold_spawns().await;
        if handle.cancel.is_cancelled() || daemon.shutdown.is_cancelled() {
            Err(None)
        } else {
            *handle
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = JobRuntimeState::Spawning;
            match verify_job_cwd(
                &daemon.home,
                daemon.sandboxes.base(),
                source_session_id,
                &cwd,
            )
            .and_then(|verified_cwd| {
                if verified_cwd != cwd {
                    Err(structured_refusal(
                        REASON_UNSUPPORTED,
                        "job working directory changed before spawn",
                    ))
                } else {
                    reverify_job_scratch_dirs(&cwd, job_id)
                }
            })
            .and_then(|scratch| build_confined_cargo_command(&daemon, &cwd, &scratch, &spec))
            .and_then(|mut cmd| {
                // #9680: an unfenced job is recorded before it exists.
                cmd.env(rsi_common::identity::ENV_JOB_ID, job_id.to_string());
                let unfenced =
                    daemon.runtime.worker_fs_isolation() != WorkerFsIsolationMode::Enforce;
                if unfenced {
                    crate::unfenced::starting(&daemon.home, format!("job {job_id}"), job_id)?;
                }
                Ok((cmd, unfenced))
            }) {
                Ok((mut cmd, unfenced)) => match cmd.spawn() {
                    Ok(child) => {
                        if unfenced {
                            crate::unfenced::started(&daemon.home, job_id, child.id());
                        }
                        Ok(child)
                    }
                    Err(err) => Err(Some(format!("failed to spawn cargo job: {err}"))),
                },
                Err(err) => Err(Some(err.to_string())),
            }
        }
    };

    let mut child = match spawn_result {
        Ok(child) => child,
        Err(None) => {
            let (state, result, wake_disable) = match handle.reason() {
                Some(JobCancelReason::DaemonStopping) => {
                    ("lost", json!({ "reason": "daemon_shutdown" }), None)
                }
                Some(JobCancelReason::SessionHalted) => (
                    "failed",
                    json!({ "cancelled": true, "reason": "session_halted" }),
                    Some("job_cancelled"),
                ),
                _ => (
                    "failed",
                    json!({ "cancelled": true }),
                    Some("job_cancelled"),
                ),
            };
            drop(log_file);
            finalize_and_settle_job_task(
                &daemon,
                &handle,
                job_id,
                &cwd,
                state,
                None,
                result,
                wake_disable,
            )
            .await;
            return;
        }
        Err(Some(detail)) => {
            drop(log_file);
            finalize_and_settle_job_task(
                &daemon,
                &handle,
                job_id,
                &cwd,
                "failed",
                None,
                json!({ "error": detail }),
                None,
            )
            .await;
            return;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut leader = match OwnedGroupLeader::new(child) {
        Ok(leader) => leader,
        Err(err) => {
            drop(log_file);
            finalize_and_settle_job_task(
                &daemon,
                &handle,
                job_id,
                &cwd,
                "failed",
                None,
                json!({ "error": format!("failed to bind owned job process group: {err}") }),
                None,
            )
            .await;
            return;
        }
    };
    handle.arm_pgid(leader.pgid().as_raw());
    *handle
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = JobRuntimeState::Running;

    let log_task = tokio::spawn(drain_job_pipes(
        stdout,
        stderr,
        RedactingCappedLogWriter::new(log_file),
    ));

    let wall_sleep = tokio::time::sleep(Duration::from_secs(timeout_seconds));
    tokio::pin!(wall_sleep);

    let (final_state, exit_code, result_val, wake_disable) = tokio::select! {
        biased;
        () = handle.cancel.cancelled() => {
            kill_owned_group_and_reap(leader, &handle, "seed_job_cancelled").await;
            let _ = tokio::time::timeout(Duration::from_secs(1), log_task).await;
            match handle.reason() {
                Some(JobCancelReason::DaemonStopping) => (
                    "lost",
                    None,
                    json!({ "reason": "daemon_shutdown" }),
                    None,
                ),
                Some(JobCancelReason::SessionHalted) => (
                    "failed",
                    None,
                    json!({ "cancelled": true, "reason": "session_halted" }),
                    Some("job_cancelled"),
                ),
                _ => (
                    "failed",
                    None,
                    json!({ "cancelled": true }),
                    Some("job_cancelled"),
                ),
            }
        }
        () = daemon.shutdown.cancelled() => {
            handle.request_cancel(JobCancelReason::DaemonStopping);
            kill_owned_group_and_reap(leader, &handle, "seed_job_daemon_shutdown").await;
            let _ = tokio::time::timeout(Duration::from_secs(1), log_task).await;
            ("lost", None, json!({ "reason": "daemon_shutdown" }), None)
        }
        () = &mut wall_sleep => {
            kill_owned_group_and_reap(leader, &handle, "seed_job_wall_timeout").await;
            let log_truncated = tokio::time::timeout(Duration::from_secs(1), log_task)
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .unwrap_or(false);
            (
                "failed",
                None,
                json!({
                    "timed_out": true,
                    "timeout_seconds": timeout_seconds,
                    "log_truncated": log_truncated,
                }),
                None,
            )
        }
        exited_res = leader.exited() => {
            // #9664: Leader exited WITHOUT being reaped (`WNOWAIT`), so `-pgid` is still pinned.
            // #9664: Sweep `-SIGKILL` to any remaining grandchild and disarm `active_pgid` BEFORE
            // #9664: `leader.reap()` so zero group signals can ever run post-reap.
            handle.disarm_pgid_before_reap(&leader, true, "seed_job_natural_exit_cleanup");
            let wait_res = match exited_res {
                Ok(()) => leader.reap().await,
                Err(err) => Err(err),
            };
            let log_truncated = tokio::time::timeout(Duration::from_secs(2), log_task)
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .unwrap_or(false);
            match wait_res {
                Ok(status) => {
                    let code = status.code();
                    let succeeded = status.success();
                    (
                        if succeeded { "succeeded" } else { "failed" },
                        code,
                        json!({
                            "exit_code": code,
                            "log_truncated": log_truncated,
                        }),
                        None,
                    )
                }
                Err(err) => (
                    "failed",
                    None,
                    json!({
                        "error": format!("wait failed: {err}"),
                        "log_truncated": log_truncated,
                    }),
                    None,
                ),
            }
        }
    };

    finalize_and_settle_job_task(
        &daemon,
        &handle,
        job_id,
        &cwd,
        final_state,
        exit_code,
        result_val,
        wake_disable,
    )
    .await;
}

// #9664: Outcome of Phase 1 preflight for `AgentSubmitJob`.
enum SubmitPreflight {
    Replay(SeedJobView),
    Admit {
        source_session_id: Uuid,
        caller_project_id: Option<Uuid>,
        cwd: PathBuf,
        req_digest: String,
    },
}

// #9664: Handle `AgentSubmitJob` — validates synchronously, then runs inside a detached
// #9664: `tokio::spawn` task so a socket deadline cannot abort an admitted DB commit or spawn.
pub async fn submit_job(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_submit_job_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        submit_job_inner(&daemon, caller_session_id, caller_invocation_id, req).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent submit job task failed: {error}")))?
}

// #9664: Parse `<job_id>:<sha256_hex>` stored under `seed_job_digest:<caller>:<key_hash>`.
fn parse_job_digest_setting(raw: &str) -> Option<(Uuid, &str)> {
    let (id_part, digest_part) = raw.split_once(':')?;
    let id = parse_canonical_uuid(id_part)?;
    if digest_part.len() != 64 || !digest_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((id, digest_part))
}

// #9664: Detached implementation of `AgentSubmitJob` enforcing I2/I3/I4:
// #9664: R2 `source_session_id` isolation, raw-digest idempotency (`deduplicated: true` vs
// #9664: `job_key_conflict`), `<= 8` per-session & `<= 16` daemon-wide active caps, `fence_floor`
// #9664: preflight, lazy V144 `main.agent_jobs` DDL, exhaustive bearer redaction, atomic
// #9664: `wake: "on_finish"` system wake insertion, and I3 transactional `is_invocation_active`.
async fn submit_job_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    req: ParsedSeedAgentSubmitJobRequest,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let digest_key = job_digest_setting_key(caller_session_id, &key_hash);

    // #9664: Hold `sandboxes.hold_spawns()` before `daemon.store.lock()` (same lock order as
    // #9664: `agent_lifecycle.rs`) so mode changes cannot race preflight or admission.
    let spawns = daemon.sandboxes.hold_spawns().await;

    let seed_home = daemon.home.clone();
    let sandbox_base = daemon.sandboxes.base().to_path_buf();
    let tokens = Arc::clone(&daemon.tokens);
    let req_clone = req.clone();
    let digest_key_read = digest_key.clone();

    // #9664: Phase 1 — Inside an `IMMEDIATE` read/check tx (with zero table creation!), verify I3
    // #9664: live invocation, R2 `source_session_id`, exact replay vs `job_key_conflict`, active
    // #9664: caps, and `cwd` safety.
    let preflight = daemon
        .write(move |store| -> Result<SubmitPreflight> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            verify_live_agent_invocation_tx(
                &tokens,
                &tx,
                caller_session_id,
                caller_invocation_id,
            )?;

            let (source_id, _) = resolve_controlled_target_id(
                &tx,
                caller_session_id,
                req_clone.source_session_id.as_ref(),
            )?;

            let req_digest = sha256_hex(
                canonical_json_bounded(&json!({
                    "kind": req_clone.spec.kind_str(),
                    "name": req_clone.name,
                    "wake": req_clone.wake.as_str(),
                    "source_session_id": source_id,
                    "timeout_seconds": req_clone.timeout_seconds,
                    "params": req_clone.spec.canonical_json(),
                }))
                .map_err(DaemonError::InvalidParam)?
                .as_bytes(),
            );

            // #9664: Check durable raw-key SHA-256 idempotency receipt BEFORE active caps or DDL.
            let existing_setting: Option<String> = tx
                .query_row(
                    "SELECT value FROM main.daemon_settings WHERE key = ?1",
                    params![&digest_key_read],
                    |row| row.get(0),
                )
                .optional()?;
            let schema = inspect_agent_jobs_schema(&tx)?;
            if let Some(raw_val) = existing_setting {
                let (existing_id, stored_digest) =
                    parse_job_digest_setting(&raw_val).ok_or_else(|| {
                        DaemonError::Store("corrupt seed_job_digest receipt".to_string())
                    })?;
                if stored_digest != req_digest {
                    return Err(structured_refusal(
                        JOB_KEY_CONFLICT,
                        "idempotency_key was already used with different AgentSubmitJob parameters",
                    ));
                }
                let view = load_job_view(&tx, &schema, existing_id)?.ok_or_else(|| {
                    DaemonError::Store(format!(
                        "seed_job_digest points to missing job {existing_id}"
                    ))
                })?;
                return Ok(SubmitPreflight::Replay(view));
            }

            // #9664: Also guard against pre-existing legacy rows in `main.agent_jobs` without a digest.
            if schema.exists {
                let redacted_key =
                    redact_session_tokens_exhaustive(&req_clone.idempotency_key).into_owned();
                let legacy_collision: Option<String> = tx
                    .query_row(
                        "SELECT id FROM main.agent_jobs \
                         WHERE owner_session_id = ?1 AND idempotency_key IN (?2, ?3)",
                        params![
                            caller_session_id.to_string(),
                            &req_clone.idempotency_key,
                            &redacted_key,
                        ],
                        |row| row.get(0),
                    )
                    .optional()?;
                if legacy_collision.is_some() {
                    return Err(structured_refusal(
                        JOB_KEY_CONFLICT,
                        "idempotency_key already exists on a prior job record",
                    ));
                }

                // #9664: Enforce `<= 8` running jobs per caller and `<= 16` daemon-wide BEFORE DDL/files.
                let caller_running: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM main.agent_jobs \
                     WHERE owner_session_id = ?1 AND state = 'running'",
                    params![caller_session_id.to_string()],
                    |row| row.get(0),
                )?;
                if caller_running >= SEED_JOB_MAX_ACTIVE_PER_SESSION as i64 {
                    return Err(structured_refusal(
                        AGENT_JOB_LIMIT_EXCEEDED,
                        format!(
                            "session {caller_session_id} reached the {SEED_JOB_MAX_ACTIVE_PER_SESSION} active job limit"
                        ),
                    ));
                }
                let total_running: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM main.agent_jobs WHERE state = 'running'",
                    [],
                    |row| row.get(0),
                )?;
                if total_running >= SEED_JOB_MAX_ACTIVE_DAEMON_WIDE as i64 {
                    return Err(structured_refusal(
                        AGENT_JOB_LIMIT_EXCEEDED,
                        format!(
                            "daemon reached the {SEED_JOB_MAX_ACTIVE_DAEMON_WIDE} daemon-wide active job limit"
                        ),
                    ));
                }
            }

            let source_row: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT sandbox_root, working_dir FROM sessions WHERE id = ?1",
                    params![source_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((sandbox_root, working_dir)) = source_row else {
                return Err(session_not_found());
            };
            let raw_cwd = sandbox_root
                .filter(|s| !s.trim().is_empty())
                .map_or_else(|| PathBuf::from(working_dir), PathBuf::from);
            let cwd = verify_job_cwd(&seed_home, &sandbox_base, source_id, &raw_cwd)?;

            let caller_project_id: Option<Uuid> = tx
                .query_row(
                    "SELECT project_id FROM sessions WHERE id = ?1",
                    params![caller_session_id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .as_deref()
                .and_then(parse_canonical_uuid);

            Ok(SubmitPreflight::Admit {
                source_session_id: source_id,
                caller_project_id,
                cwd,
                req_digest,
            })
        })
        .await?;

    let (source_session_id, caller_project_id, cwd, req_digest) = match preflight {
        SubmitPreflight::Replay(view) => {
            drop(spawns);
            let mut val = serde_json::to_value(view)?;
            if let Value::Object(ref mut map) = val {
                map.insert("deduplicated".to_string(), json!(true));
            }
            return Ok(scrub_response_json(val));
        }
        SubmitPreflight::Admit {
            source_session_id,
            caller_project_id,
            cwd,
            req_digest,
        } => (source_session_id, caller_project_id, cwd, req_digest),
    };

    // #9664: Check `fence_floor` and toolchain availability BEFORE creating any table or file.
    let status = rsid_providers::worker_isolation::status();
    fence_floor(RuntimeSandboxStatus::from_worker_status(&status))?;

    let job_id = Uuid::new_v4();
    let scratch = prepare_job_scratch_dirs(&cwd, job_id)?;

    // #9664: Validate confinement ruleset construction up front so an unconfinable host or
    // #9664: symlinked scratch fails closed BEFORE creating `main.agent_jobs` or `<SEED_HOME>/jobs`.
    if let Err(err) = build_confined_cargo_command(daemon, &cwd, &scratch, &req.spec) {
        cleanup_job_scratch_dirs(&cwd, job_id);
        return Err(err);
    }

    let created_log = match create_job_log_file(&daemon.home, job_id) {
        Ok(created) => created,
        Err(err) => {
            cleanup_job_scratch_dirs(&cwd, job_id);
            return Err(err);
        }
    };

    // #9664: Phase 2 — Atomic admission transaction: re-verify I3 + replay + caps, lazily create
    // #9664: V144 `main.agent_jobs`, optionally insert `background-process-<job_id>` wake in
    // #9664: `main.scheduled_jobs`, insert scrubbed `main.agent_jobs` row, store `seed_job_digest`,
    // #9664: and perform final pre-commit `is_invocation_active` recheck.
    let tokens = Arc::clone(&daemon.tokens);
    let cwd_for_db = cwd.to_string_lossy().into_owned();
    let log_path_for_db = created_log.log_path.to_string_lossy().into_owned();
    let status_path_for_db = created_log.status_path.to_string_lossy().into_owned();
    let req_for_db = req.clone();
    let digest_key_for_db = digest_key.clone();
    let key_hash_for_db = key_hash.clone();
    let req_digest_for_db = req_digest.clone();

    // #9664: Register handle BEFORE committing to SQLite so any concurrent `AgentCancelJob`
    // #9664: or `AgentHalt` that observes the committed row is guaranteed to see the live handle.
    let handle = Arc::new(RunningJobHandle::new(caller_session_id));
    daemon.jobs.insert(job_id, Arc::clone(&handle));

    let commit_result = daemon
        .write(move |store| -> Result<(SeedJobView, bool)> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            verify_live_agent_invocation_tx(
                &tokens,
                &tx,
                caller_session_id,
                caller_invocation_id,
            )?;

            // #9664: Re-check idempotency receipt inside commit tx for concurrent duplicate callers.
            let pre_schema = inspect_agent_jobs_schema(&tx)?;
            if let Some(raw_val) = tx
                .query_row(
                    "SELECT value FROM main.daemon_settings WHERE key = ?1",
                    params![&digest_key_for_db],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                let (existing_id, stored_digest) =
                    parse_job_digest_setting(&raw_val).ok_or_else(|| {
                        DaemonError::Store("corrupt seed_job_digest receipt".to_string())
                    })?;
                if stored_digest != req_digest_for_db {
                    return Err(structured_refusal(
                        JOB_KEY_CONFLICT,
                        "idempotency_key was already used with different AgentSubmitJob parameters",
                    ));
                }
                let view = load_job_view(&tx, &pre_schema, existing_id)?.ok_or_else(|| {
                    DaemonError::Store(format!(
                        "seed_job_digest points to missing job {existing_id}"
                    ))
                })?;
                return Ok((view, true));
            }

            if pre_schema.exists {
                let caller_running: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM main.agent_jobs \
                     WHERE owner_session_id = ?1 AND state = 'running'",
                    params![caller_session_id.to_string()],
                    |row| row.get(0),
                )?;
                if caller_running >= SEED_JOB_MAX_ACTIVE_PER_SESSION as i64 {
                    return Err(structured_refusal(
                        AGENT_JOB_LIMIT_EXCEEDED,
                        format!(
                            "session {caller_session_id} reached the {SEED_JOB_MAX_ACTIVE_PER_SESSION} active job limit"
                        ),
                    ));
                }
                let total_running: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM main.agent_jobs WHERE state = 'running'",
                    [],
                    |row| row.get(0),
                )?;
                if total_running >= SEED_JOB_MAX_ACTIVE_DAEMON_WIDE as i64 {
                    return Err(structured_refusal(
                        AGENT_JOB_LIMIT_EXCEEDED,
                        format!(
                            "daemon reached the {SEED_JOB_MAX_ACTIVE_DAEMON_WIDE} daemon-wide active job limit"
                        ),
                    ));
                }
            }

            // #9664: Exhaustively redact live session bearers BEFORE persisting any column in SQLite.
            let redacted_name = req_for_db
                .name
                .as_deref()
                .map(|n| redact_session_tokens_exhaustive(n).into_owned());
            let redacted_idem_raw =
                redact_session_tokens_exhaustive(&req_for_db.idempotency_key).into_owned();
            // #9664: If a live bearer was redacted from `idempotency_key`, disambiguate with a
            // #9664: short one-way hash suffix so distinct bearer-bearing keys never collide on
            // #9664: `agent_jobs_owner_key` while still storing zero plaintext bearer in SQLite.
            let stored_idem_key = if redacted_idem_raw == req_for_db.idempotency_key {
                redacted_idem_raw
            } else {
                format!("{redacted_idem_raw}#{}", &key_hash_for_db[..16])
            };
            let params_val = json!({
                "spec": req_for_db.spec.canonical_json(),
                "wake": req_for_db.wake.as_str(),
                "timeout_seconds": req_for_db.timeout_seconds,
                "source_session_id": source_session_id,
            });
            let redacted_params =
                redact_session_tokens_in_json_exhaustive(&params_val).unwrap_or(params_val);
            let params_json = serde_json::to_string(&redacted_params)?;

            let now = Utc::now();
            let now_str = canonical_timestamp(now);

            // #9664: Lazily create `main.agent_jobs` ONLY inside this admitted transaction.
            let schema = ensure_agent_jobs_table_tx(&tx)?;

            // #9664: When `wake == OnFinish`, atomically insert the internal `background-process-<job_id>`
            // #9664: `when.jobs_terminal` wake row in `main.scheduled_jobs` in this same transaction.
            let wake_job_id = if req_for_db.wake == SeedJobWake::OnFinish {
                let wid = crate::agent_wakes::insert_internal_job_finish_wake_tx(
                    &tx,
                    caller_session_id,
                    job_id,
                    redacted_name.as_deref(),
                    now,
                )?;
                Some(wid)
            } else {
                None
            };

            let unit_name = format!("seed-job-{job_id}");
            let mut cols = vec![
                "id",
                "owner_session_id",
                "project_id",
                "kind",
                "name",
                "params_json",
                "cwd",
                "unit_name",
                "log_path",
                "status_path",
                "state",
                "idempotency_key",
                "wake_job_id",
                "created_at",
                "row_version",
            ];
            let mut vals: Vec<rusqlite::types::Value> = vec![
                job_id.to_string().into(),
                caller_session_id.to_string().into(),
                caller_project_id.map(|id| id.to_string()).into(),
                req_for_db.spec.kind_str().to_string().into(),
                redacted_name.into(),
                params_json.into(),
                cwd_for_db.into(),
                unit_name.into(),
                log_path_for_db.into(),
                status_path_for_db.into(),
                "running".to_string().into(),
                stored_idem_key.into(),
                wake_job_id.map(|id| id.to_string()).into(),
                now_str.clone().into(),
                1_i64.into(),
            ];
            if schema.has_started_at {
                cols.push("started_at");
                vals.push(now_str.clone().into());
            }
            let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
            let insert_sql = format!(
                "INSERT INTO main.agent_jobs ({}) VALUES ({})",
                cols.join(", "),
                placeholders.join(", ")
            );
            tx.execute(&insert_sql, rusqlite::params_from_iter(vals))?;

            let digest_val = format!("{job_id}:{req_digest_for_db}");
            tx.execute(
                "INSERT INTO main.daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![&digest_key_for_db, &digest_val, &now_str],
            )?;

            // #9664: I3 — Final pre-commit live-invocation recheck before committing.
            if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                return Err(structured_refusal(
                    "agent_session_not_live",
                    "caller session token was revoked before write transaction committed",
                ));
            }
            let view = load_job_view(&tx, &schema, job_id)?
                .ok_or_else(|| DaemonError::Store("inserted job row not readable".to_string()))?;
            tx.commit()?;
            Ok((view, false))
        })
        .await;

    let (view, deduplicated) = match commit_result {
        Ok(pair) => pair,
        Err(err) => {
            daemon.jobs.remove(job_id);
            handle.settled.cancel();
            created_log.unlink_and_drop();
            cleanup_job_scratch_dirs(&cwd, job_id);
            return Err(err);
        }
    };

    if deduplicated {
        daemon.jobs.remove(job_id);
        handle.settled.cancel();
        created_log.unlink_and_drop();
        cleanup_job_scratch_dirs(&cwd, job_id);
        drop(spawns);
        let mut val = serde_json::to_value(view)?;
        if let Value::Object(ref mut map) = val {
            map.insert("deduplicated".to_string(), json!(true));
        }
        return Ok(scrub_response_json(val));
    }

    drop(spawns);
    let CreatedJobLog {
        file: log_file,
        jobs_dir_fd,
        ..
    } = created_log;
    drop(jobs_dir_fd);

    tokio::spawn(run_seed_job_task(JobRunnerTaskInput {
        daemon: Arc::clone(daemon),
        job_id,
        source_session_id,
        cwd,
        spec: req.spec,
        timeout_seconds: req.timeout_seconds,
        log_file,
        handle,
    }));

    let mut val = serde_json::to_value(view)?;
    if let Value::Object(ref mut map) = val {
        map.insert("deduplicated".to_string(), json!(false));
    }
    Ok(scrub_response_json(val))
}

// #9664: Handle `AgentGetJob` strictly within caller's non-deleted `seed_controls` cohort.
// #9664: Never creates `main.agent_jobs`; missing table, missing ID, or uncontrolled owner
// #9664: all return uniform `job_not_found`.
pub async fn get_job(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_get_job_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let job_id = req.job_id;
    let view = daemon
        .read(move |store| -> Result<SeedJobView> {
            let schema = inspect_agent_jobs_schema(&store.conn)?;
            if !schema.exists {
                return Err(job_not_found());
            }
            let cohort = load_controlled_non_deleted_cohort(&store.conn, caller_session_id)?;
            if cohort.is_empty() {
                return Err(job_not_found());
            }
            // #9664: Check R2 `seed_controls` ownership BEFORE decoding the full job view so a
            // #9664: malformed foreign row still returns uniform `job_not_found` (zero probing).
            let owner_raw: Option<String> = store
                .conn
                .query_row(
                    "SELECT owner_session_id FROM main.agent_jobs WHERE id = ?1",
                    params![job_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(owner_id) = owner_raw.as_deref().and_then(parse_canonical_uuid) else {
                return Err(job_not_found());
            };
            if cohort.binary_search(&owner_id).is_err() {
                return Err(job_not_found());
            }
            load_job_view(&store.conn, &schema, job_id)?.ok_or_else(job_not_found)
        })
        .await?;

    let home = daemon.home.clone();
    let max_bytes = req.log_tail_bytes;
    let (log_tail, log_truncated) =
        tokio::task::spawn_blocking(move || read_safe_job_log_tail(&home, job_id, max_bytes))
            .await
            .map_err(|err| DaemonError::Process(format!("read job log task failed: {err}")))?;

    let mut val = serde_json::to_value(view)?;
    if let Value::Object(ref mut map) = val {
        map.insert("log_tail".to_string(), json!(log_tail));
        map.insert("log_truncated".to_string(), json!(log_truncated));
    }
    Ok(scrub_response_json(val))
}

// #9664: Handle `AgentListJobs` strictly within caller's non-deleted `seed_controls` cohort.
// #9664: Never creates `main.agent_jobs`; returns `{"session_id": target_id, "jobs": []}` when absent.
pub async fn list_jobs(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_list_jobs_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let response = daemon
        .read(move |store| -> Result<Value> {
            let (target_id, _) = resolve_controlled_target_id(
                &store.conn,
                caller_session_id,
                req.session_id.as_ref(),
            )?;
            let schema = inspect_agent_jobs_schema(&store.conn)?;
            if !schema.exists {
                return Ok(json!({
                    "session_id": target_id,
                    "jobs": [],
                }));
            }
            let project_expr = if schema.has_project_id {
                "project_id"
            } else {
                "NULL"
            };
            let exit_expr = if schema.has_exit_code {
                "exit_code"
            } else {
                "NULL"
            };
            let result_expr = if schema.has_result_json {
                "result_json"
            } else {
                "NULL"
            };
            let wake_expr = if schema.has_wake_job_id {
                "wake_job_id"
            } else {
                "NULL"
            };
            let finished_expr = if schema.has_finished_at {
                "finished_at"
            } else {
                "NULL"
            };
            let sql = format!(
                "SELECT id, owner_session_id, {project_expr}, kind, name, params_json, cwd, state, \
                        {exit_expr}, {result_expr}, {wake_expr}, created_at, {finished_expr} \
                 FROM main.agent_jobs \
                 WHERE owner_session_id = ?1 \
                   AND (?2 IS NULL OR state = ?2) \
                 ORDER BY sequence DESC \
                 LIMIT ?3"
            );
            type RawJobRow = (
                String,
                String,
                Option<String>,
                String,
                Option<String>,
                String,
                String,
                String,
                Option<i32>,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
            );
            let mut stmt = store.conn.prepare(&sql)?;
            let state_filter = req.state.map(|s| s.as_str().to_string());
            let rows: Vec<RawJobRow> = stmt
                .query_map(
                    params![target_id.to_string(), state_filter, req.limit as i64],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                            row.get(9)?,
                            row.get(10)?,
                            row.get(11)?,
                            row.get(12)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut jobs = Vec::with_capacity(rows.len());
            for row in rows {
                jobs.push(decode_job_view(row)?);
            }
            Ok(json!({
                "session_id": target_id,
                "jobs": jobs,
            }))
        })
        .await?;
    Ok(scrub_response_json(response))
}

// #9664: Handle `AgentCancelJob` — validates synchronously, then runs inside a detached
// #9664: `tokio::spawn` task so a socket deadline cannot abort process-group teardown or commit.
pub async fn cancel_job(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_cancel_job_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        cancel_job_inner(&daemon, caller_session_id, caller_invocation_id, req.job_id).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent cancel job task failed: {error}")))?
}

// #9664: Detached implementation of `AgentCancelJob` enforcing I3 transactional live recheck,
// #9664: R2 `seed_controls` ownership BEFORE terminal state check (zero foreign-UUID probing),
// #9664: `job_already_terminal` on settled jobs, `-SIGTERM -> -SIGKILL` process-group kill,
// #9664: CAS settlement to `failed` (`{"cancelled": true}`), disabling attached internal
// #9664: `wake_job_id` (`job_cancelled`), and waking `operator_messages_notify`.
async fn cancel_job_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    job_id: Uuid,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    // #9664: Inspect active unsettled handle BEFORE acquiring the SQLite transaction.
    let live_handle = daemon.jobs.get_active(job_id);
    let live_handle_for_tx = live_handle.clone();
    let tokens = Arc::clone(&daemon.tokens);

    // #9664: Step 1 — Inside an `IMMEDIATE` tx, recheck I3 live invocation, check R2 ownership
    // #9664: BEFORE decoding full view or inspecting terminal state (`job_not_found` vs
    // #9664: `job_already_terminal`), and either signal the live runner handle atomically under
    // #9664: the tx OR settle an orphaned row directly.
    let direct_settled: Option<SeedJobView> = daemon
        .write(move |store| -> Result<Option<SeedJobView>> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            verify_live_agent_invocation_tx(&tokens, &tx, caller_session_id, caller_invocation_id)?;

            let schema = inspect_agent_jobs_schema(&tx)?;
            if !schema.exists {
                return Err(job_not_found());
            }
            let cohort = load_controlled_non_deleted_cohort(&tx, caller_session_id)?;
            if cohort.is_empty() {
                return Err(job_not_found());
            }
            let wake_expr = if schema.has_wake_job_id {
                "wake_job_id"
            } else {
                "NULL"
            };
            let check_sql = format!(
                "SELECT owner_session_id, state, {wake_expr} FROM main.agent_jobs WHERE id = ?1"
            );
            let meta_row: Option<(String, String, Option<String>)> = tx
                .query_row(&check_sql, params![job_id.to_string()], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            let Some((owner_raw, state, wake_job_raw)) = meta_row else {
                return Err(job_not_found());
            };
            // #9664: Check R2 ownership BEFORE decoding view or checking terminal state (zero probing).
            let Some(owner_id) = parse_canonical_uuid(&owner_raw) else {
                return Err(job_not_found());
            };
            if cohort.binary_search(&owner_id).is_err() {
                return Err(job_not_found());
            }
            if matches!(state.as_str(), "succeeded" | "failed" | "lost") {
                return Err(structured_refusal(
                    JOB_ALREADY_TERMINAL,
                    format!("job {job_id} is already terminal ({state})"),
                ));
            }
            if let Some(ref handle) = live_handle_for_tx {
                // #9664: I3 — Recheck live invocation before triggering in-memory cancellation.
                if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                    return Err(structured_refusal(
                        "agent_session_not_live",
                        "caller session token was revoked before cancellation started",
                    ));
                }
                // #9664: Signal `-pgid` cancellation atomically before releasing the `IMMEDIATE` tx.
                handle.request_cancel(JobCancelReason::CancelledByAgent);
                return Ok(None);
            }

            // #9664: Orphaned `running` row with no in-memory handle: CAS-settle immediately.
            let now_str = canonical_timestamp(Utc::now());
            let mut set_parts = vec!["state = 'failed'".to_string()];
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if schema.has_result_json {
                set_parts.push(format!("result_json = ?{}", vals.len() + 1));
                vals.push(r#"{"cancelled":true}"#.to_string().into());
            }
            if schema.has_finished_at {
                set_parts.push(format!("finished_at = ?{}", vals.len() + 1));
                vals.push(now_str.clone().into());
            }
            if schema.has_row_version {
                set_parts.push("row_version = row_version + 1".to_string());
            }
            let id_param = vals.len() + 1;
            vals.push(job_id.to_string().into());
            let sql = format!(
                "UPDATE main.agent_jobs SET {} WHERE id = ?{id_param} AND state = 'running'",
                set_parts.join(", ")
            );
            let changed = tx.execute(&sql, rusqlite::params_from_iter(vals))?;
            if changed != 1 {
                return Err(structured_refusal(
                    JOB_ALREADY_TERMINAL,
                    format!("job {job_id} settled concurrently before cancellation"),
                ));
            }
            if let Some(wid) = wake_job_raw.as_deref().and_then(parse_canonical_uuid) {
                let _ = crate::agent_wakes::disable_wake_row_by_id_tx(
                    &tx,
                    wid,
                    &now_str,
                    "job_cancelled",
                )?;
            }
            // #9664: I3 — Final pre-commit live-invocation recheck before committing.
            if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                return Err(structured_refusal(
                    "agent_session_not_live",
                    "caller session token was revoked before write transaction committed",
                ));
            }
            let updated = load_job_view(&tx, &schema, job_id)?
                .ok_or_else(|| DaemonError::Store("cancelled job row missing".to_string()))?;
            tx.commit()?;
            Ok(Some(updated))
        })
        .await?;

    if let Some(view) = direct_settled {
        daemon.notify_operator_messages();
        let mut val = serde_json::to_value(view)?;
        if let Value::Object(ref mut map) = val {
            map.insert("cancelled".to_string(), json!(true));
        }
        return Ok(scrub_response_json(val));
    }

    // #9664: Step 2 — Await bounded settlement of the live runner handle signaled in Step 1.
    // #9664: Because `finalize_and_settle_job_task` only cancels `handle.settled` AFTER SQLite
    // #9664: commits (or on daemon shutdown), re-reading SQLite here distinguishes a genuinely
    // #9664: terminal job from an unsettled SQLite error (never returning false `job_already_terminal`).
    if let Some(handle) = live_handle {
        let _ = tokio::time::timeout(JOB_CANCEL_RPC_WAIT, handle.settled.cancelled()).await;
    }

    let settled = daemon
        .read(move |store| -> Result<SeedJobView> {
            let schema = inspect_agent_jobs_schema(&store.conn)?;
            load_job_view(&store.conn, &schema, job_id)?.ok_or_else(job_not_found)
        })
        .await?;
    if !matches!(settled.state.as_str(), "succeeded" | "failed" | "lost") {
        return Err(DaemonError::Store(format!(
            "job {job_id} cancellation did not settle in SQLite within {}s (state={})",
            JOB_CANCEL_RPC_WAIT.as_secs(),
            settled.state
        )));
    }
    let was_cancelled = settled
        .result
        .as_ref()
        .and_then(|r| r.get("cancelled"))
        .and_then(Value::as_bool)
        == Some(true);
    if !was_cancelled {
        return Err(structured_refusal(
            JOB_ALREADY_TERMINAL,
            format!(
                "job {job_id} finished before cancellation ({})",
                settled.state
            ),
        ));
    }
    daemon.notify_operator_messages();
    let mut val = serde_json::to_value(settled)?;
    if let Value::Object(ref mut map) = val {
        map.insert("cancelled".to_string(), json!(true));
    }
    Ok(scrub_response_json(val))
}

fn sanitized_path_dirs(
    canon_seed_home: &Path,
    anchors: &HostAnchors,
    rules: &[NeverGrantRule],
) -> Vec<PathBuf> {
    let raw_path = identity::env_var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut safe_dirs = Vec::new();
    for dir in std::env::split_paths(&raw_path) {
        if !dir.is_absolute() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if !canon.is_dir()
            || canon == anchors.home
            || canon.starts_with(canon_seed_home)
            || old_harness_conflict(&canon, anchors).is_some()
            || never_grant_conflict(&canon, rules).is_some()
        {
            continue;
        }
        if !safe_dirs.contains(&canon) {
            safe_dirs.push(canon);
        }
    }
    safe_dirs
}

/// #9693: Outcome of executing one bounded goal-tree machine check via `seedd`'s job runner.
pub(crate) struct GoalCheckExecOutcome {
    pub passed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_tail: String,
}

fn make_goal_check_scratch(
    canon_seed_home: &Path,
    anchors: &HostAnchors,
    rules: &[NeverGrantRule],
) -> Result<(tempfile::TempDir, PathBuf, PathBuf, PathBuf, File, PathBuf)> {
    let candidates: Vec<PathBuf> = {
        let mut dirs = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
        let fallback = std::env::temp_dir();
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
        dirs
    };
    let mut chosen: Option<tempfile::TempDir> = None;
    for base in candidates {
        let Ok(canon_base) = std::fs::canonicalize(&base) else {
            continue;
        };
        if !canon_base.is_dir()
            || canon_base == anchors.home
            || canon_base.starts_with(canon_seed_home)
            || old_harness_conflict(&canon_base, anchors).is_some()
            || never_grant_conflict(&canon_base, rules).is_some()
        {
            continue;
        }
        if let Ok(dir) = tempfile::Builder::new()
            .prefix("seed-gt-")
            .tempdir_in(&canon_base)
        {
            chosen = Some(dir);
            break;
        }
    }
    let dir = chosen.ok_or_else(|| {
        structured_refusal(
            REASON_UNSUPPORTED,
            "could not allocate isolated scratch directory for goal check",
        )
    })?;
    let root = std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
    let home_dir = root.join("home");
    let tmp_dir = root.join("tmp");
    let target_dir = root.join("target");
    for sub in [&home_dir, &tmp_dir, &target_dir] {
        std::fs::create_dir_all(sub)?;
        std::fs::set_permissions(sub, std::fs::Permissions::from_mode(0o700))?;
    }
    let log_path = root.join("output.log");
    let log_file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&log_path)?;
    std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o600))?;
    Ok((dir, home_dir, tmp_dir, target_dir, log_file, log_path))
}

fn resolve_goal_check_invocation(
    daemon: &Daemon,
    project_dir: &Path,
    run: &rsi_common::goal_tree::MachineCheckRun,
    anchors: &HostAnchors,
    rules: &[NeverGrantRule],
) -> std::result::Result<(PathBuf, Vec<OsString>, OsString, Option<PathBuf>, Option<PathBuf>), String>
{
    use rsi_common::goal_tree::MachineCheckRun;

    let canon_seed_home =
        std::fs::canonicalize(&daemon.home).unwrap_or_else(|_| daemon.home.clone());
    match run {
        MachineCheckRun::CargoTest(t) => {
            let tc = resolve_toolchain(&daemon.home, anchors, rules).map_err(|e| e.to_string())?;
            let mut args: Vec<OsString> = vec!["test".into()];
            if let Some(ref pkg) = t.package {
                args.push("-p".into());
                args.push(pkg.into());
            }
            if t.lib {
                args.push("--lib".into());
            }
            if let Some(ref bin) = t.bin {
                args.push("--bin".into());
                args.push(bin.into());
            }
            if let Some(ref test_name) = t.test {
                args.push("--test".into());
                args.push(test_name.into());
            }
            if let Some(ref filter) = t.filter {
                args.push("--".into());
                args.push(filter.into());
                if t.exact {
                    args.push("--exact".into());
                }
            }
            Ok((
                tc.cargo_bin,
                args,
                tc.sanitized_path,
                tc.rustup_home,
                tc.cargo_home,
            ))
        }
        MachineCheckRun::CargoBuild(b) => {
            let tc = resolve_toolchain(&daemon.home, anchors, rules).map_err(|e| e.to_string())?;
            let mut args: Vec<OsString> = vec![b.command.as_str().into()];
            if let Some(ref pkg) = b.package {
                args.push("-p".into());
                args.push(pkg.into());
            }
            if b.all_targets {
                args.push("--all-targets".into());
            }
            if b.lib {
                args.push("--lib".into());
            }
            if let Some(ref bin) = b.bin {
                args.push("--bin".into());
                args.push(bin.into());
            }
            if let Some(ref test_name) = b.test {
                args.push("--test".into());
                args.push(test_name.into());
            }
            Ok((
                tc.cargo_bin,
                args,
                tc.sanitized_path,
                tc.rustup_home,
                tc.cargo_home,
            ))
        }
        MachineCheckRun::Command(c) => {
            let safe_dirs = sanitized_path_dirs(&canon_seed_home, anchors, rules);
            let sanitized_path = std::env::join_paths(&safe_dirs)
                .map_err(|err| format!("failed to join sanitized PATH: {err}"))?;
            let program_path = if c.program.contains('/') {
                let candidate = project_dir.join(&c.program);
                let canon_proj =
                    std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
                let canon_prog = std::fs::canonicalize(&candidate)
                    .map_err(|_| format!("check program not found: {}", c.program))?;
                if !canon_prog.starts_with(&canon_proj) {
                    return Err(format!(
                        "check program escapes project repository: {}",
                        c.program
                    ));
                }
                let meta = std::fs::metadata(&canon_prog)
                    .map_err(|err| format!("cannot inspect {}: {err}", c.program))?;
                if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
                    return Err(format!("check program is not executable: {}", c.program));
                }
                identity::check_not_old_harness(&canon_prog)
                    .map_err(|err| format!("refused check program path: {err}"))?;
                canon_prog
            } else {
                let mut found = None;
                for dir in &safe_dirs {
                    let candidate = dir.join(&c.program);
                    if let Ok(meta) = std::fs::metadata(&candidate)
                        && meta.is_file()
                        && (meta.permissions().mode() & 0o111) != 0
                        && identity::check_not_old_harness(&candidate).is_ok()
                        && let Ok(real) = std::fs::canonicalize(&candidate)
                        && identity::check_not_old_harness(&real).is_ok()
                    {
                        found = Some(candidate);
                        break;
                    }
                }
                found.ok_or_else(|| {
                    format!("check program `{}` not found on sanitized PATH", c.program)
                })?
            };
            let args: Vec<OsString> = c.args.iter().map(OsString::from).collect();
            Ok((program_path, args, sanitized_path, None, None))
        }
    }
}

fn read_capped_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    redact_session_tokens_exhaustive(&text).into_owned()
}

/// #9693: Run one goal-tree machine check as a bounded, confined daemon job.
/// Uses `daemon.jobs.semaphore`, registers a `RunningJobHandle` so clean daemon
/// shutdown cancels its process group, enforces `fence_floor` and `LandlockFence`
/// (with zero socket grants) under `Enforce`, wipes the environment, captures a
/// redacted 256 KiB log, and kills the entire process group on wall timeout.
pub(crate) async fn run_bounded_goal_check(
    daemon: &Arc<Daemon>,
    project_dir: &Path,
    run: &rsi_common::goal_tree::MachineCheckRun,
    timeout_seconds: u64,
) -> Result<GoalCheckExecOutcome> {
    let started = std::time::Instant::now();
    let job_id = Uuid::new_v4();
    let handle = Arc::new(RunningJobHandle::new(Uuid::nil()));
    daemon.jobs.insert(job_id, Arc::clone(&handle));

    let permit: Option<OwnedSemaphorePermit> = tokio::select! {
        biased;
        () = handle.cancel.cancelled() => None,
        () = daemon.shutdown.cancelled() => {
            handle.request_cancel(JobCancelReason::DaemonStopping);
            None
        }
        acquired = Arc::clone(&daemon.jobs.semaphore).acquire_owned() => acquired.ok(),
    };
    let Some(_permit) = permit else {
        daemon.jobs.remove(job_id);
        handle.settled.cancel();
        return Ok(GoalCheckExecOutcome {
            passed: false,
            timed_out: false,
            exit_code: None,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            output_tail: "goal check cancelled during daemon shutdown".into(),
        });
    };

    let status = rsid_providers::worker_isolation::status();
    fence_floor(RuntimeSandboxStatus::from_worker_status(&status))?;

    let Some(mut anchors) = HostAnchors::for_this_host(daemon.sandboxes.base().to_path_buf())
    else {
        daemon.jobs.remove(job_id);
        handle.settled.cancel();
        return Err(structured_refusal(
            REASON_UNSUPPORTED,
            "no home directory to anchor worker filesystem isolation for goal check",
        ));
    };
    anchors.data_dir = daemon.home.clone();
    anchors.daemon_state_dir = Some(daemon.home.clone());
    let anchors = anchors.canonicalized();
    let rules = never_grant(&anchors);
    let canon_seed_home =
        std::fs::canonicalize(&daemon.home).unwrap_or_else(|_| daemon.home.clone());
    let canon_project =
        std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());

    let (_scratch_guard, home_dir, tmp_dir, target_dir, log_file, log_path) =
        match make_goal_check_scratch(&canon_seed_home, &anchors, &rules) {
            Ok(parts) => parts,
            Err(err) => {
                daemon.jobs.remove(job_id);
                handle.settled.cancel();
                return Err(err);
            }
        };

    let (program_path, args, sanitized_path, rustup_home, cargo_home) =
        match resolve_goal_check_invocation(daemon, &canon_project, run, &anchors, &rules) {
            Ok(parts) => parts,
            Err(detail) => {
                daemon.jobs.remove(job_id);
                handle.settled.cancel();
                return Ok(GoalCheckExecOutcome {
                    passed: false,
                    timed_out: false,
                    exit_code: None,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    output_tail: detail,
                });
            }
        };

    let scratch_root = std::fs::canonicalize(_scratch_guard.path())
        .unwrap_or_else(|_| _scratch_guard.path().to_path_buf());

    let spawn_result = {
        let _spawns = daemon.sandboxes.hold_spawns().await;
        if handle.cancel.is_cancelled() || daemon.shutdown.is_cancelled() {
            Err("goal check cancelled before spawn".to_string())
        } else {
            let configure_common = |cmd: &mut tokio::process::Command| {
                cmd.args(&args)
                    .current_dir(&canon_project)
                    .env_clear()
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0)
                    .env("PATH", &sanitized_path)
                    .env("HOME", &home_dir)
                    .env("TMPDIR", &tmp_dir)
                    .env("CARGO_TARGET_DIR", &target_dir)
                    .env("LANG", "C.UTF-8")
                    .env("TERM", "dumb")
                    .env("RUST_BACKTRACE", "1")
                    .env(identity::ENV_JOB_ID, job_id.to_string());
                if let Some(ref rustup) = rustup_home {
                    cmd.env("RUSTUP_HOME", rustup);
                }
                if let Some(ref cargo) = cargo_home {
                    cmd.env("CARGO_HOME", cargo);
                }
            };

            let built_cmd: Result<tokio::process::Command> =
                if status.mode != WorkerFsIsolationMode::Enforce {
                    let mut cmd = tokio::process::Command::new(&program_path);
                    configure_common(&mut cmd);
                    Ok(cmd)
                } else {
                    let env_path = sanitized_path.clone();
                    let env_rustup = rustup_home.clone();
                    let env_cargo = cargo_home.clone();
                    let env_lookup = move |name: &str| -> Option<OsString> {
                        match name {
                            "PATH" => Some(env_path.clone()),
                            "RUSTUP_HOME" => env_rustup.clone().map(PathBuf::into_os_string),
                            "CARGO_HOME" => env_cargo.clone().map(PathBuf::into_os_string),
                            _ => None,
                        }
                    };
                    let mut host = rsi_worker_fence::host::gather_host(
                        &anchors,
                        &env_lookup,
                        Some(&program_path),
                    );
                    host.install_dir = None;
                    host.guard_tools = None;
                    host.provider_config_dir = None;
                    host.provider_config_dir_shared = false;
                    host.unix_sockets.clear();
                    host.messaging_socket_dir = None;
                    host.ssh = SshInputs::default();

                    let sandbox = rsi_worker_fence::host::SandboxFsFacts {
                        working_dir: canon_project.clone(),
                        cargo_target_dir: Some(target_dir.clone()),
                        tmpdir: Some(scratch_root.clone()),
                        git_common_dir: None,
                        daemon_rw_dirs: Vec::new(),
                    };
                    let extra = daemon.runtime.worker_fs_isolation_extra_paths();
                    let inputs =
                        rsi_worker_fence::host::launch_inputs(&host, &sandbox, &|_| None, &extra);
                    let mut policy = SessionFsPolicy::for_launch(&inputs, &anchors);
                    policy.unix_sockets.clear();
                    if let Some(refused) = policy.required_refusal() {
                        Err(structured_refusal(
                            REASON_UNSUPPORTED,
                            format!(
                                "goal check confinement refused required grant `{}`: {}",
                                refused.source, refused.reason
                            ),
                        ))
                    } else {
                        let fence =
                            rsi_worker_fence::landlock::LandlockFence::from_policy(&policy)
                                .map_err(|err| {
                                    structured_refusal(
                                        REASON_UNSUPPORTED,
                                        format!("cannot construct fence for goal check: {err}"),
                                    )
                                })?;
                        #[cfg(not(target_os = "macos"))]
                        {
                            let mut cmd = tokio::process::Command::new(&program_path);
                            configure_common(&mut cmd);
                            fence.confine_tokio(&mut cmd);
                            Ok(cmd)
                        }
                        #[cfg(target_os = "macos")]
                        {
                            let mut cmd = fence.tokio_command(&program_path);
                            configure_common(&mut cmd);
                            Ok(cmd)
                        }
                    }
                };

            match built_cmd {
                Ok(mut cmd) => {
                    let unfenced =
                        daemon.runtime.worker_fs_isolation() != WorkerFsIsolationMode::Enforce;
                    let rec = if unfenced {
                        crate::unfenced::starting(
                            &daemon.home,
                            format!("goal-check {job_id}"),
                            job_id,
                        )
                    } else {
                        Ok(())
                    };
                    match rec {
                        Ok(()) => match cmd.spawn() {
                            Ok(child) => {
                                if unfenced {
                                    crate::unfenced::started(&daemon.home, job_id, child.id());
                                }
                                Ok(child)
                            }
                            Err(err) => Err(format!("failed to spawn goal check: {err}")),
                        },
                        Err(err) => Err(err.to_string()),
                    }
                }
                Err(err) => Err(err.to_string()),
            }
        }
    };

    let mut child = match spawn_result {
        Ok(child) => child,
        Err(detail) => {
            drop(log_file);
            daemon.jobs.remove(job_id);
            handle.settled.cancel();
            return Ok(GoalCheckExecOutcome {
                passed: false,
                timed_out: false,
                exit_code: None,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                output_tail: detail,
            });
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut leader = match OwnedGroupLeader::new(child) {
        Ok(leader) => leader,
        Err(err) => {
            drop(log_file);
            daemon.jobs.remove(job_id);
            handle.settled.cancel();
            return Ok(GoalCheckExecOutcome {
                passed: false,
                timed_out: false,
                exit_code: None,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                output_tail: format!("failed to bind owned process group: {err}"),
            });
        }
    };
    handle.arm_pgid(leader.pgid().as_raw());
    let log_task = tokio::spawn(drain_job_pipes(
        stdout,
        stderr,
        RedactingCappedLogWriter::new(log_file),
    ));

    let wall_sleep = tokio::time::sleep(Duration::from_secs(timeout_seconds));
    tokio::pin!(wall_sleep);

    let (passed, timed_out, exit_code) = tokio::select! {
        biased;
        () = handle.cancel.cancelled() => {
            kill_owned_group_and_reap(leader, &handle, "goal_check_cancelled").await;
            let _ = tokio::time::timeout(Duration::from_secs(1), log_task).await;
            (false, false, None)
        }
        () = daemon.shutdown.cancelled() => {
            handle.request_cancel(JobCancelReason::DaemonStopping);
            kill_owned_group_and_reap(leader, &handle, "goal_check_daemon_shutdown").await;
            let _ = tokio::time::timeout(Duration::from_secs(1), log_task).await;
            (false, false, None)
        }
        () = &mut wall_sleep => {
            kill_owned_group_and_reap(leader, &handle, "goal_check_timed_out").await;
            let _ = tokio::time::timeout(Duration::from_secs(1), log_task).await;
            (false, true, None)
        }
        exited_res = leader.exited() => {
            handle.disarm_pgid_before_reap(&leader, true, "goal_check_exit_sweep");
            let wait_res = match exited_res {
                Ok(()) => leader.reap().await,
                Err(err) => Err(err),
            };
            let _ = tokio::time::timeout(Duration::from_secs(2), log_task).await;
            match wait_res {
                Ok(exit_status) => {
                    let code = exit_status.code();
                    (exit_status.success(), false, code)
                }
                Err(_) => (false, false, None),
            }
        }
    };

    let output_tail = read_capped_tail(
        &log_path,
        rsi_common::goal_tree::GOAL_CHECK_OUTPUT_TAIL_MAX_BYTES,
    );
    *handle
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = JobRuntimeState::Finished;
    daemon.jobs.remove(job_id);
    handle.settled.cancel();

    Ok(GoalCheckExecOutcome {
        passed,
        timed_out,
        exit_code,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        output_tail,
    })
}
