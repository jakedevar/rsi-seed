// #9661: S4b Seed wakes handlers (`AgentScheduleWake`, `AgentListWakes`, `AgentCancelWake`)
// #9661: and exact-once crash-safe Seed wakes runner over `main.scheduled_jobs` +
// #9661: `operator_messages`. Zero `rsid-store` edits and zero schema migrations
// #9661: (`LATEST_SCHEMA_VERSION = 238`); lazily creates `main.scheduled_jobs` on first
// #9661: wake schedule while supporting both fresh `seed.db` and legacy upgraded schemas.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rsi_common::daemon_message::wrap_daemon_message;
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::seed_verbs::{
    AGENT_WAKE_LIMIT_EXCEEDED, AGENT_WAKE_SELF_WATCH_FORBIDDEN, ParsedSeedAgentScheduleWakeRequest,
    SEED_WAKE_MAX_ACTIVE_PER_SESSION, SEED_WAKE_MAX_JOBS_TERMINAL, SEED_WAKE_MAX_TIMEOUT_SECS,
    SEED_WAKE_RESERVED_NAME_PREFIX, SeedWakeCancelSelector, SeedWakeSchedule, WAKE_NOT_FOUND,
    parse_cancel_wake_request, parse_list_wakes_request, parse_schedule_wake_request,
};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{Recurrence, ScheduleSpec, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::row_mappers::{parse_timestamp, str_to_session_status};
use rsid_store::store::{Store, canonical_timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_reads::{parse_canonical_uuid, resolve_controlled_target_id};
use crate::daemon::Daemon;

// #9661: Deterministic `operator_messages.idempotency_key` prefix for fired Seed wakes.
pub(crate) const SEED_WAKE_FIRE_KEY_PREFIX: &str = "seed_wake_fire:";
// #9661: Unforgeable `daemon_settings` provenance key prefix (`seed_wake_msg:<message_id>`)
// #9661: written atomically when the wakes runner enqueues a wake delivery so legacy pre-L31
// #9661: operator mail with a `seed_wake_fire:` key is never confused for daemon wake mail.
pub(crate) const SEED_WAKE_MSG_SETTING_PREFIX: &str = "seed_wake_msg:";
// #9661: `daemon_settings` marker prefix (`seed_wake_withdraw_pending:<message_id>`) set by
// #9661: `AgentHalt` / `InterruptSession` on in-flight `dispatching` proven wake messages so
// #9661: pre-spawn requeue/commit paths withdraw them instead of resurrecting them to `queued`.
pub(crate) const SEED_WAKE_WITHDRAW_PENDING_PREFIX: &str = "seed_wake_withdraw_pending:";
// #9661: Daemon notice source tag for `mode: "resume"` fires.
pub(crate) const SEED_WAKE_SOURCE_RESUME: &str = "scheduled-wake";
// #9661: Daemon notice source tag for `mode: "on_terminal"` fires.
pub(crate) const SEED_WAKE_SOURCE_TERMINAL: &str = "terminal-watch";
// #9661: Maximum `operator_messages.content` byte length permitted by `seed.db` CHECK constraint.
const OPERATOR_MESSAGE_CONTENT_MAX_BYTES: usize = 65_536;
// #9661: Maximum tick interval for the Seed wakes runner loop (1 second cap).
pub(crate) const WAKE_RUNNER_MAX_TICK: Duration = Duration::from_secs(1);
// #9661: Lower bound when computing sleep duration until the next due `resume` wake.
const WAKE_RUNNER_MIN_SLEEP: Duration = Duration::from_millis(25);
// #9661: Rows fetched per SQL keyset page while scanning enabled Seed wakes.
const WAKE_RUNNER_PAGE_SIZE: usize = 64;
// #9661: Maximum wakes fired per single evaluation pass before yielding to dispatcher.
const WAKE_RUNNER_MAX_FIRED_PER_PASS: usize = 16;
// #9661: Maximum keyset pages scanned per pass (up to 1,024 held rows before rotating cursor).
const WAKE_RUNNER_MAX_PAGES_PER_PASS: usize = 16;

// #9661: Result of one `evaluate_due_wakes_once` pass driving `run_operator_message_dispatcher`.
pub(crate) struct WakeEvalPass {
    pub sleep_for: Duration,
    pub fired_any: bool,
    pub has_more: bool,
}

// #9661: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9661: Uniform refusal returned when a `job_id` is missing, foreign, or protected (zero probing).
fn wake_not_found() -> DaemonError {
    structured_refusal(WAKE_NOT_FOUND, "wake not found")
}

// #9661: Lowercase SHA-256 hex digest helper matching `lifecycle.rs` `seed_opmsg_digest` format.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// #9661: `daemon_settings` key matching `lifecycle.rs::operator_message_digest_key`.
fn wake_opmsg_digest_key(session_id: Uuid, idempotency_key: &str) -> String {
    format!(
        "seed_opmsg_digest:{session_id}:{}",
        sha256_hex(idempotency_key.as_bytes())
    )
}

// #9661: Exhaustively scrub live session tokens from an outbound JSON response object.
fn scrub_response_json(value: Value) -> Value {
    redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value)
}

// #9661: I3 — Re-verify inside the SQLite `IMMEDIATE` transaction before committing that
// #9661: `(caller_session_id, caller_invocation_id)` is still active in `TokenRegistry` and
// #9661: `sessions` is still `Running` for this invocation (returning `agent_session_not_live`).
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

// #9661: Introspected column capabilities of `main.scheduled_jobs` supporting fresh `seed.db`
// #9661: tables, legacy upgraded V35/V68 schemas, and test fixtures cleanly without migrations.
#[derive(Debug, Clone, Copy, Default)]
struct ScheduledJobsSchema {
    exists: bool,
    has_wake_session_id: bool,
    has_wake_mode: bool,
    has_enabled: bool,
    has_name: bool,
    has_protected: bool,
    has_disabled_reason: bool,
    has_last_run_at: bool,
    has_last_fired_at: bool,
    has_run_count: bool,
    has_schedule_json: bool,
    has_created_at: bool,
    has_updated_at: bool,
    has_working_dir: bool,
    has_provider: bool,
    has_model: bool,
    has_project_id: bool,
    has_harness_manager_watches: bool,
}

// #9661: Inspect `main.sqlite_master` and `PRAGMA main.table_info('scheduled_jobs')`.
fn inspect_scheduled_jobs_schema(conn: &Connection) -> Result<ScheduledJobsSchema> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'scheduled_jobs')",
        [],
        |row| row.get(0),
    )?;
    let has_harness_manager_watches: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'harness_manager_watches')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(ScheduledJobsSchema {
            exists: false,
            has_harness_manager_watches,
            ..Default::default()
        });
    }
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA main.table_info('scheduled_jobs')")?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        names
    };
    Ok(ScheduledJobsSchema {
        exists: true,
        has_wake_session_id: cols.contains("wake_session_id"),
        has_wake_mode: cols.contains("wake_mode"),
        has_enabled: cols.contains("enabled"),
        has_name: cols.contains("name"),
        has_protected: cols.contains("protected"),
        has_disabled_reason: cols.contains("disabled_reason"),
        has_last_run_at: cols.contains("last_run_at"),
        has_last_fired_at: cols.contains("last_fired_at"),
        has_run_count: cols.contains("run_count"),
        has_schedule_json: cols.contains("schedule_json"),
        has_created_at: cols.contains("created_at"),
        has_updated_at: cols.contains("updated_at"),
        has_working_dir: cols.contains("working_dir"),
        has_provider: cols.contains("provider"),
        has_model: cols.contains("model"),
        has_project_id: cols.contains("project_id"),
        has_harness_manager_watches,
    })
}

// #9661: Lazily create `main.scheduled_jobs` on fresh `seed.db` inside the caller's `IMMEDIATE`
// #9661: transaction (dropping the retired `temp.scheduled_jobs` read shim so unqualified reads
// #9661: also see the real table). Never called on boot so `seed_schema_baseline` stays untouched.
fn ensure_scheduled_jobs_table_tx(tx: &Transaction<'_>) -> Result<ScheduledJobsSchema> {
    let schema = inspect_scheduled_jobs_schema(tx)?;
    if schema.exists {
        return Ok(schema);
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS main.scheduled_jobs (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            message         TEXT NOT NULL,
            schedule_json   TEXT NOT NULL,
            last_fired_at   TEXT,
            last_run_at     TEXT,
            next_fire_at    TEXT NOT NULL,
            enabled         INTEGER NOT NULL DEFAULT 1,
            protected       INTEGER NOT NULL DEFAULT 0,
            run_count       INTEGER NOT NULL DEFAULT 0,
            disabled_reason TEXT,
            working_dir     TEXT,
            provider        TEXT,
            model           TEXT,
            project_id      TEXT,
            created_at      TEXT NOT NULL,
            updated_at      TEXT NOT NULL,
            wake_mode       TEXT NOT NULL DEFAULT 'fresh',
            wake_session_id TEXT
        );
        CREATE INDEX IF NOT EXISTS main.idx_scheduled_jobs_enabled_next
            ON scheduled_jobs(enabled, next_fire_at)
            WHERE enabled = 1;
        CREATE INDEX IF NOT EXISTS main.idx_scheduled_jobs_wake_session
            ON scheduled_jobs(wake_session_id, enabled);
        DROP VIEW IF EXISTS temp.scheduled_jobs;",
    )?;
    inspect_scheduled_jobs_schema(tx)
}

// #9661: True when a wake row name uses the reserved internal `background-process-` prefix
// #9661: (ASCII case-insensitive and whitespace-trimmed to match SQLite `LIKE` semantics).
fn is_reserved_wake_name(name: &str) -> bool {
    name.to_ascii_lowercase()
        .starts_with(SEED_WAKE_RESERVED_NAME_PREFIX)
        || name
            .trim()
            .to_ascii_lowercase()
            .starts_with(SEED_WAKE_RESERVED_NAME_PREFIX)
}

// #9664: Decoded Seed `mode: "when"` predicate metadata persisted inside `schedule_json.seed_when`.
#[derive(Debug, Clone)]
struct SeedWhenMetadata {
    job_ids: Vec<Uuid>,
    has_timeout: bool,
    internal_job_wake: bool,
    timeout_seconds: Option<u64>,
}

// #9664: Parse `schedule_json.seed_when` (`jobs_terminal`, `has_timeout`, `internal_job_wake`).
fn parse_seed_when_schedule(raw: Option<&str>) -> Option<SeedWhenMetadata> {
    let parsed: Value = serde_json::from_str(raw?).ok()?;
    let when_obj = parsed.get("seed_when")?.as_object()?;
    let raw_ids = when_obj.get("jobs_terminal")?.as_array()?;
    if raw_ids.is_empty() || raw_ids.len() > SEED_WAKE_MAX_JOBS_TERMINAL {
        return None;
    }
    let mut job_ids = Vec::with_capacity(raw_ids.len());
    for entry in raw_ids {
        let id = entry.as_str().and_then(parse_canonical_uuid)?;
        if id.is_nil() || job_ids.contains(&id) {
            return None;
        }
        job_ids.push(id);
    }
    let has_timeout = when_obj
        .get("has_timeout")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let internal_job_wake = when_obj
        .get("internal_job_wake")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_seconds = when_obj.get("timeout_seconds").and_then(Value::as_u64);
    Some(SeedWhenMetadata {
        job_ids,
        has_timeout,
        internal_job_wake,
        timeout_seconds,
    })
}

// #9664: True when a row is a Seed-owned internal `background-process-<job_id>` `when` wake
// #9664: created by `AgentSubmitJob` `wake: "on_finish"` (hidden from user list/cancel/cap,
// #9664: evaluated by the wakes runner and withdrawn on `AgentHalt` / `InterruptSession`).
fn is_internal_seed_job_when_wake(
    name: Option<&str>,
    wake_mode: Option<&str>,
    schedule_json: Option<&str>,
) -> bool {
    name.is_some_and(is_reserved_wake_name)
        && wake_mode == Some("when")
        && parse_seed_when_schedule(schedule_json).is_some_and(|meta| meta.internal_job_wake)
}

// #9661: True when a `main.scheduled_jobs` row is protected from agent cancellation, listing,
// #9661: replacement, halt withdrawal, or Seed wake firing (`protected != 0`, reserved
// #9661: `background-process-` prefix, program guard, or `main.harness_manager_watches`).
fn is_wake_protected(
    store: &Store,
    conn: &Connection,
    schema: &ScheduledJobsSchema,
    job_id_str: &str,
    name: Option<&str>,
    protected_col: i64,
) -> Result<bool> {
    is_wake_protected_inner(store, conn, schema, job_id_str, name, protected_col, true)
}

// #9664: Protection check parameterized on whether `background-process-*` reserved names count
// #9664: as protected (true for user-facing list/cancel/cap; false for runner & halt withdrawal
// #9664: when verified as an internal Seed `when.jobs_terminal` wake).
fn is_wake_protected_inner(
    store: &Store,
    conn: &Connection,
    schema: &ScheduledJobsSchema,
    job_id_str: &str,
    name: Option<&str>,
    protected_col: i64,
    protect_reserved_name: bool,
) -> Result<bool> {
    if protected_col != 0 {
        return Ok(true);
    }
    if protect_reserved_name && name.is_some_and(is_reserved_wake_name) {
        return Ok(true);
    }
    if schema.has_harness_manager_watches {
        let is_hm_watch: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.harness_manager_watches WHERE job_id = ?1)",
                params![job_id_str],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if is_hm_watch {
            return Ok(true);
        }
    }
    if let Ok(job_uuid) = Uuid::parse_str(job_id_str)
        && store.program_guard_owner_for_job_id(&job_uuid)?.is_some()
    {
        return Ok(true);
    }
    Ok(false)
}

// #9661: Decoded Seed wake mode from `main.scheduled_jobs.wake_mode`.
// #9664: Extended with `When` for `when.jobs_terminal` waits (user `mode: "when"` and internal `on_finish`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoredWakeMode {
    Resume,
    OnTerminal(Uuid),
    When,
}

// #9664: Parse stored `wake_mode` strictly as `"resume"`, `"on_terminal:<canonical-uuid>"`, or `"when"`.
fn parse_stored_wake_mode(raw: Option<&str>) -> Option<StoredWakeMode> {
    let raw = raw?;
    if raw == "resume" {
        return Some(StoredWakeMode::Resume);
    }
    if raw == "when" {
        return Some(StoredWakeMode::When);
    }
    let watched_str = raw.strip_prefix("on_terminal:")?;
    let watched = parse_canonical_uuid(watched_str)?;
    (!watched.is_nil()).then_some(StoredWakeMode::OnTerminal(watched))
}

// #9664: Atomically insert an internal `background-process-<job_id>` `when.jobs_terminal` wake
// #9664: row inside an open `AgentSubmitJob` `IMMEDIATE` transaction (`protected = 0`, excluded
// #9664: from user wake caps/listing/cancel via the reserved `background-process-` prefix).
pub(crate) fn insert_internal_job_finish_wake_tx(
    tx: &Transaction<'_>,
    caller_session_id: Uuid,
    agent_job_id: Uuid,
    job_name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Uuid> {
    let schema = ensure_scheduled_jobs_table_tx(tx)?;
    let wake_id = Uuid::new_v4();
    let now_str = canonical_timestamp(now);
    let next_fire_dt = now + chrono::Duration::seconds(SEED_WAKE_MAX_TIMEOUT_SECS as i64);
    let next_fire_str = canonical_timestamp(next_fire_dt);
    let stored_name = format!("{SEED_WAKE_RESERVED_NAME_PREFIX}{agent_job_id}");
    let message = match job_name {
        Some(n) => format!("Background job {agent_job_id} ({n}) finished."),
        None => format!("Background job {agent_job_id} finished."),
    };
    let schedule_val = json!({
        "recurrence": { "type": "Once" },
        "anchor": now_str,
        "run_count": 0,
        "seed_when": {
            "jobs_terminal": [agent_job_id],
            "has_timeout": false,
            "internal_job_wake": true,
        },
    });
    let schedule_json = serde_json::to_string(&schedule_val)?;
    let caller_meta: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT working_dir, provider, model, project_id FROM sessions WHERE id = ?1",
            params![caller_session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let (working_dir, provider, model, project_id) =
        caller_meta.unwrap_or((None, None, None, None));

    let mut cols: Vec<&str> = vec![
        "id",
        "name",
        "message",
        "schedule_json",
        "next_fire_at",
        "enabled",
        "created_at",
        "updated_at",
        "wake_mode",
        "wake_session_id",
    ];
    let mut vals: Vec<rusqlite::types::Value> = vec![
        wake_id.to_string().into(),
        stored_name.into(),
        message.into(),
        schedule_json.into(),
        next_fire_str.into(),
        1_i64.into(),
        now_str.clone().into(),
        now_str.into(),
        "when".to_string().into(),
        caller_session_id.to_string().into(),
    ];
    if schema.has_protected {
        cols.push("protected");
        vals.push(0_i64.into());
    }
    if schema.has_run_count {
        cols.push("run_count");
        vals.push(0_i64.into());
    }
    if schema.has_working_dir {
        cols.push("working_dir");
        vals.push(working_dir.into());
    }
    if schema.has_provider {
        cols.push("provider");
        vals.push(provider.into());
    }
    if schema.has_model {
        cols.push("model");
        vals.push(model.into());
    }
    if schema.has_project_id {
        cols.push("project_id");
        vals.push(project_id.into());
    }
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    let insert_sql = format!(
        "INSERT INTO main.scheduled_jobs ({}) VALUES ({})",
        cols.join(", "),
        placeholders.join(", ")
    );
    tx.execute(&insert_sql, rusqlite::params_from_iter(vals))?;
    Ok(wake_id)
}

// #9664: Disable one enabled `main.scheduled_jobs` row by `wake_id` inside an open `IMMEDIATE`
// #9664: transaction (used by `AgentCancelJob` to disable attached `on_finish` job wakes).
pub(crate) fn disable_wake_row_by_id_tx(
    tx: &Transaction<'_>,
    wake_id: Uuid,
    now: &str,
    reason: &str,
) -> Result<usize> {
    let schema = inspect_scheduled_jobs_schema(tx)?;
    if !schema.exists || !schema.has_enabled {
        return Ok(0);
    }
    disable_wake_row_tx(tx, &schema, &wake_id.to_string(), now, reason, None)
}

// #9661: Atomically disable one enabled `main.scheduled_jobs` row inside an open `IMMEDIATE`
// #9661: transaction, updating both dedicated columns (when present) and `schedule_json` metadata.
// #9661: When `mark_fired` is `Some(new_run_count)`, also stamps `last_run_at`/`last_fired_at`
// #9661: and increments `run_count` atomically.
fn disable_wake_row_tx(
    tx: &Transaction<'_>,
    schema: &ScheduledJobsSchema,
    job_id_str: &str,
    now: &str,
    reason: &str,
    mark_fired: Option<i64>,
) -> Result<usize> {
    let mut set_clauses = vec!["enabled = 0".to_string()];
    let mut values: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(job_id_str.to_string()),
        rusqlite::types::Value::Text(now.to_string()),
        rusqlite::types::Value::Text(reason.to_string()),
    ];
    if schema.has_updated_at {
        set_clauses.push("updated_at = ?2".to_string());
    }
    if schema.has_disabled_reason {
        set_clauses.push("disabled_reason = ?3".to_string());
    }
    if let Some(new_run_count) = mark_fired {
        values.push(rusqlite::types::Value::Integer(new_run_count));
        if schema.has_last_run_at {
            set_clauses.push("last_run_at = ?2".to_string());
        }
        if schema.has_last_fired_at {
            set_clauses.push("last_fired_at = ?2".to_string());
        }
        if schema.has_run_count {
            set_clauses.push("run_count = ?4".to_string());
        }
        if schema.has_schedule_json {
            set_clauses.push(
                "schedule_json = CASE WHEN schedule_json IS NOT NULL AND json_valid(schedule_json) \
                 THEN json_set(schedule_json, '$.disabled_reason', ?3, '$.disabled_at', ?2, '$.last_run_at', ?2, '$.run_count', ?4) \
                 ELSE schedule_json END"
                    .to_string(),
            );
        }
    } else if schema.has_schedule_json {
        set_clauses.push(
            "schedule_json = CASE WHEN schedule_json IS NOT NULL AND json_valid(schedule_json) \
             THEN json_set(schedule_json, '$.disabled_reason', ?3, '$.disabled_at', ?2) \
             ELSE schedule_json END"
                .to_string(),
        );
    }
    let sql = format!(
        "UPDATE main.scheduled_jobs SET {} WHERE id = ?1 AND enabled = 1",
        set_clauses.join(", ")
    );
    let changed = tx.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(changed)
}

// #9661: Disable all enabled unprotected `main.scheduled_jobs` rows owned by `target_id`,
// #9661: atomically withdraw queued proven Seed wake deliveries (`seed_wake_msg:<id>`), AND
// #9661: mark any `dispatching` proven wake deliveries with `seed_wake_withdraw_pending:<id>`
// #9661: inside the SAME open `IMMEDIATE` transaction (Round-2 Blocker 3 + Round-3 EC1/EC2).
pub(crate) fn disable_unprotected_wakes_in_tx(
    store: &Store,
    tx: &Transaction<'_>,
    target_id: Uuid,
    now: &str,
    reason: &str,
) -> Result<usize> {
    let target_str = target_id.to_string();
    // #9661: Withdraw already-fired `queued` proven wake messages (`seed_wake_msg:<id>`)
    // #9661: without touching legacy pre-L31 operator mail lacking daemon provenance.
    let withdrawn_mail = tx.execute(
        "UPDATE main.operator_messages \
         SET state = 'withdrawn', updated_at = ?1 \
         WHERE session_id = ?2 \
           AND state = 'queued' \
           AND idempotency_key GLOB 'seed_wake_fire:*' \
           AND EXISTS ( \
               SELECT 1 FROM main.daemon_settings ds \
               WHERE ds.key = 'seed_wake_msg:' || main.operator_messages.id \
           )",
        params![now, &target_str],
    )?;
    // #9661: Round-3 EC2 — Record `seed_wake_withdraw_pending:<id>` on any in-flight
    // #9661: `dispatching` proven wake messages for `target_id` so pre-spawn requeue and
    // #9661: `run_continue_tx` settle them to `withdrawn` instead of requeuing to `queued`.
    let dispatching_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM main.operator_messages \
             WHERE session_id = ?1 \
               AND state = 'dispatching' \
               AND idempotency_key GLOB 'seed_wake_fire:*' \
               AND EXISTS ( \
                   SELECT 1 FROM main.daemon_settings ds \
                   WHERE ds.key = 'seed_wake_msg:' || main.operator_messages.id \
               )",
        )?;
        let mapped = stmt
            .query_map(params![&target_str], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        mapped
    };
    for msg_id in &dispatching_ids {
        tx.execute(
            "INSERT INTO main.daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                format!("{SEED_WAKE_WITHDRAW_PENDING_PREFIX}{msg_id}"),
                now,
                now,
            ],
        )?;
    }
    let schema = inspect_scheduled_jobs_schema(tx)?;
    if !schema.exists || !schema.has_wake_session_id || !schema.has_enabled {
        return Ok(withdrawn_mail + dispatching_ids.len());
    }
    let name_expr = if schema.has_name { "name" } else { "NULL" };
    let prot_expr = if schema.has_protected {
        "COALESCE(protected, 0)"
    } else {
        "0"
    };
    let mode_expr = if schema.has_wake_mode {
        "wake_mode"
    } else {
        "NULL"
    };
    let sched_expr = if schema.has_schedule_json {
        "schedule_json"
    } else {
        "NULL"
    };
    let select_sql = format!(
        "SELECT id, {name_expr}, {prot_expr}, {mode_expr}, {sched_expr} FROM main.scheduled_jobs \
         WHERE wake_session_id = ?1 AND enabled = 1"
    );
    type RawDisableRow = (String, Option<String>, i64, Option<String>, Option<String>);
    let rows: Vec<RawDisableRow> = {
        let mut stmt = tx.prepare(&select_sql)?;
        let mapped = stmt
            .query_map(params![&target_str], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        mapped
    };
    let mut disabled = 0_usize;
    for (id_str, name_opt, prot, mode_opt, sched_opt) in rows {
        // #9664: Withdraw Seed internal `background-process-*` job wakes alongside user wakes
        // #9664: on `AgentHalt` / `InterruptSession` while keeping protected/guard/legacy rows untouched.
        let is_internal_job = is_internal_seed_job_when_wake(
            name_opt.as_deref(),
            mode_opt.as_deref(),
            sched_opt.as_deref(),
        );
        if is_wake_protected_inner(
            store,
            tx,
            &schema,
            &id_str,
            name_opt.as_deref(),
            prot,
            !is_internal_job,
        )? {
            continue;
        }
        disabled += disable_wake_row_tx(tx, &schema, &id_str, now, reason, None)?;
    }
    Ok(disabled + withdrawn_mail + dispatching_ids.len())
}

// #9661: Round-3 EC2 — Pre-spawn settlement for a claimed `operator_messages` row: if it is
// #9661: a proven Seed wake (`seed_wake_msg:<id>`) and either `cancelled` is true,
// #9661: `seed_wake_withdraw_pending:<id>` is set, or the row is already `withdrawn`, settle
// #9661: it atomically to `withdrawn` (clearing the pending marker) instead of requeuing to
// #9661: `queued`. Returns `Ok(true)` when withdrawn, `Ok(false)` when ordinary requeue ran.
pub(crate) fn withdraw_or_requeue_pre_spawn(
    store: &mut Store,
    message_id: Uuid,
    hold_reason: Option<&str>,
    cancelled: bool,
) -> Result<bool> {
    let mid_str = message_id.to_string();
    let pending_key = format!("{SEED_WAKE_WITHDRAW_PENDING_PREFIX}{mid_str}");
    let prov_key = format!("{SEED_WAKE_MSG_SETTING_PREFIX}{mid_str}");
    let withdrawn = {
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT idempotency_key, state FROM main.operator_messages WHERE id = ?1",
                params![&mid_str],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let is_proven_wake = row
            .as_ref()
            .is_some_and(|(key, _)| key.starts_with(SEED_WAKE_FIRE_KEY_PREFIX))
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.daemon_settings WHERE key = ?1)",
                params![&prov_key],
                |row| row.get::<_, bool>(0),
            )?;
        let already_withdrawn = row.as_ref().is_some_and(|(_, state)| state == "withdrawn");
        let pending_withdraw: bool = if is_proven_wake {
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.daemon_settings WHERE key = ?1)",
                params![&pending_key],
                |row| row.get(0),
            )?
        } else {
            false
        };
        if is_proven_wake && (cancelled || pending_withdraw || already_withdrawn) {
            let now_str = canonical_timestamp(Utc::now());
            tx.execute(
                "UPDATE main.operator_messages \
                 SET state = 'withdrawn', updated_at = ?1 \
                 WHERE id = ?2 AND state IN ('queued', 'dispatching')",
                params![&now_str, &mid_str],
            )?;
            tx.execute(
                "DELETE FROM main.daemon_settings WHERE key = ?1",
                params![&pending_key],
            )?;
            tx.commit()?;
            true
        } else {
            false
        }
    };
    if withdrawn {
        return Ok(true);
    }
    store.requeue_operator_message_pre_spawn(message_id, hold_reason)?;
    Ok(false)
}

// #9661: Round-3 EC2 — Pre-commit guard called in `launch.rs::run_continue_tx` right before
// #9661: `commit_continue_attempt`: if `message_id` is a proven Seed wake whose withdrawal is
// #9661: pending or whose turn was cancelled, atomically withdraw it and return `Ok(true)`.
pub(crate) fn withdraw_pending_wake_before_commit(
    store: &Store,
    message_id: Uuid,
    cancelled: bool,
) -> Result<bool> {
    let mid_str = message_id.to_string();
    let pending_key = format!("{SEED_WAKE_WITHDRAW_PENDING_PREFIX}{mid_str}");
    let prov_key = format!("{SEED_WAKE_MSG_SETTING_PREFIX}{mid_str}");
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let is_proven_wake: bool = tx.query_row(
        "SELECT EXISTS( \
                 SELECT 1 FROM main.operator_messages m \
                 WHERE m.id = ?1 \
                   AND m.idempotency_key GLOB 'seed_wake_fire:*' \
             ) AND EXISTS ( \
                 SELECT 1 FROM main.daemon_settings ds \
                 WHERE ds.key = ?2 \
             )",
        params![&mid_str, &prov_key],
        |row| row.get(0),
    )?;
    if !is_proven_wake {
        return Ok(false);
    }
    let pending_withdraw: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.daemon_settings WHERE key = ?1)",
        params![&pending_key],
        |row| row.get(0),
    )?;
    if !cancelled && !pending_withdraw {
        return Ok(false);
    }
    let now_str = canonical_timestamp(Utc::now());
    tx.execute(
        "UPDATE main.operator_messages \
         SET state = 'withdrawn', updated_at = ?1 \
         WHERE id = ?2 AND state IN ('queued', 'dispatching')",
        params![&now_str, &mid_str],
    )?;
    tx.execute(
        "DELETE FROM main.daemon_settings WHERE key = ?1",
        params![&pending_key],
    )?;
    tx.commit()?;
    Ok(true)
}

// #9661: Blocker 4 — True iff `target_id` holds at least one enabled unprotected Seed wake
// #9661: (`resume` or `on_terminal`, owned by `wake_session_id = target_id`), used by
// #9661: `AgentArchiveChild` Safety Gate 5 to refuse archiving a child with active wakes.
pub(crate) fn target_has_enabled_unprotected_wake_tx(
    store: &Store,
    tx: &Transaction<'_>,
    target_id: Uuid,
) -> Result<bool> {
    let schema = inspect_scheduled_jobs_schema(tx)?;
    session_has_enabled_unprotected_wake_tx(store, tx, &schema, target_id)
}

// #9664: True iff `session_id` holds at least one enabled unprotected Seed wake OR enabled
// #9664: internal `background-process-<job_id>` `when` completion wake in `main.scheduled_jobs`
// #9664: (blocks parent `on_terminal` watches and `AgentArchiveChild` Gate 5 until the child's
// #9664: own wakes — including pending `wake: "on_finish"` continuations — fire or cancel,
// #9664: while `AgentListWakes`, user `AgentCancelWake`, and the user `<= 16` wake cap continue
// #9664: hiding `background-process-*`).
fn session_has_enabled_unprotected_wake_tx(
    store: &Store,
    tx: &Transaction<'_>,
    schema: &ScheduledJobsSchema,
    session_id: Uuid,
) -> Result<bool> {
    if !schema.exists || !schema.has_wake_session_id || !schema.has_enabled {
        return Ok(false);
    }
    let name_expr = if schema.has_name { "name" } else { "NULL" };
    let prot_expr = if schema.has_protected {
        "COALESCE(protected, 0)"
    } else {
        "0"
    };
    let mode_expr = if schema.has_wake_mode {
        "wake_mode"
    } else {
        "NULL"
    };
    let sched_expr = if schema.has_schedule_json {
        "schedule_json"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, {name_expr}, {prot_expr}, {mode_expr}, {sched_expr} FROM main.scheduled_jobs \
         WHERE wake_session_id = ?1 AND enabled = 1"
    );
    type RawActiveWakeRow = (String, Option<String>, i64, Option<String>, Option<String>);
    let rows: Vec<RawActiveWakeRow> = {
        let mut stmt = tx.prepare(&sql)?;
        let mapped = stmt
            .query_map(params![session_id.to_string()], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        mapped
    };
    for (id_str, name_opt, prot, mode_opt, sched_opt) in rows {
        let is_internal_job = is_internal_seed_job_when_wake(
            name_opt.as_deref(),
            mode_opt.as_deref(),
            sched_opt.as_deref(),
        );
        if !is_wake_protected_inner(
            store,
            tx,
            schema,
            &id_str,
            name_opt.as_deref(),
            prot,
            !is_internal_job,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

// #9661: Handle `AgentScheduleWake` — validates synchronously, then executes inside a detached
// #9661: `tokio::spawn` task so a socket deadline cannot abort an admitted wake commit or notify.
pub async fn schedule_wake(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_schedule_wake_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        schedule_wake_inner(&daemon, caller_session_id, caller_invocation_id, req).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent schedule wake task failed: {error}")))?
}

// #9661: Detached implementation of `AgentScheduleWake` enforcing self-target (`wake_session_id
// #9661: == caller`), R2 `seed_controls` for `on_terminal` (refusing self-watch), exhaustive
// #9661: bearer redaction before SQLite persistence, atomic same-name replacement, <=16 active
// #9661: unprotected wake cap, and I3 transactional `is_invocation_active` recheck.
async fn schedule_wake_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    req: ParsedSeedAgentScheduleWakeRequest,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }
    let tokens = Arc::clone(&daemon.tokens);
    let response = daemon
        .write(move |store| -> Result<Value> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;

            // #9661: I3 — Recheck live invocation inside the `IMMEDIATE` transaction before writes.
            verify_live_agent_invocation_tx(
                &tokens,
                &tx,
                caller_session_id,
                caller_invocation_id,
            )?;

            // #9661: Resolve `on_terminal` watched target strictly within caller's non-deleted
            // #9661: `seed_controls` cohort (uniform `session_not_found` for foreign/missing).
            // #9664: Resolve `mode: "when"` `when.jobs_terminal` strictly against controlled
            // #9664: `main.agent_jobs` rows (uniform `job_not_found` for absent/foreign jobs).
            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let (mode_label, wake_mode_str, watch_session_id, next_fire_dt, when_spec) =
                match req.schedule {
                    SeedWakeSchedule::ResumeInSeconds(secs) => {
                        let fire_at = now + chrono::Duration::seconds(secs as i64);
                        ("resume", "resume".to_string(), None, fire_at, None)
                    }
                    SeedWakeSchedule::ResumeAt(clamped_at) => {
                        let fire_at = if clamped_at <= now { now } else { clamped_at };
                        ("resume", "resume".to_string(), None, fire_at, None)
                    }
                    SeedWakeSchedule::OnTerminal(selector) => {
                        let (watched_id, _) =
                            resolve_controlled_target_id(&tx, caller_session_id, Some(&selector))?;
                        if watched_id == caller_session_id {
                            return Err(structured_refusal(
                                AGENT_WAKE_SELF_WATCH_FORBIDDEN,
                                "AgentScheduleWake mode \"on_terminal\" cannot watch the caller's own session",
                            ));
                        }
                        (
                            "on_terminal",
                            format!("on_terminal:{watched_id}"),
                            Some(watched_id),
                            now,
                            None,
                        )
                    }
                    SeedWakeSchedule::WhenJobsTerminal {
                        job_ids,
                        timeout_seconds,
                    } => {
                        crate::agent_jobs::verify_controlled_jobs_exist_tx(
                            &tx,
                            caller_session_id,
                            &job_ids,
                        )?;
                        let fire_at = match timeout_seconds {
                            Some(secs) => now + chrono::Duration::seconds(secs as i64),
                            None => {
                                now + chrono::Duration::seconds(SEED_WAKE_MAX_TIMEOUT_SECS as i64)
                            }
                        };
                        (
                            "when",
                            "when".to_string(),
                            None,
                            fire_at,
                            Some((job_ids, timeout_seconds)),
                        )
                    }
                };

            // #9661: Scrub live session bearers exhaustively BEFORE persisting into `scheduled_jobs`.
            let redacted_message = redact_session_tokens_exhaustive(&req.message).into_owned();
            let redacted_name = req
                .name
                .as_deref()
                .map(|name| redact_session_tokens_exhaustive(name).into_owned());
            let stored_name = redacted_name.clone().unwrap_or_default();

            // #9661: Load caller workspace/provider metadata for V35-compatible columns.
            let caller_meta: Option<(Option<String>, Option<String>, Option<String>, Option<String>)> =
                tx.query_row(
                    "SELECT working_dir, provider, model, project_id FROM sessions WHERE id = ?1",
                    params![caller_session_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let (working_dir, provider, model, project_id) =
                caller_meta.unwrap_or((None, None, None, None));

            // #9661: Inspect existing active unprotected wakes for `caller_session_id`, compute
            // #9661: same-`name` replacements, and enforce the `<= 16` active wake cap BEFORE
            // #9661: mutating or lazily creating `main.scheduled_jobs`.
            let pre_schema = inspect_scheduled_jobs_schema(&tx)?;
            let mut to_replace: Vec<(String, Uuid)> = Vec::new();
            let mut active_unprotected_count = 0_usize;
            if pre_schema.exists && pre_schema.has_wake_session_id && pre_schema.has_enabled {
                let name_expr = if pre_schema.has_name { "name" } else { "''" };
                let prot_expr = if pre_schema.has_protected {
                    "COALESCE(protected, 0)"
                } else {
                    "0"
                };
                let select_sql = format!(
                    "SELECT id, {name_expr}, {prot_expr} FROM main.scheduled_jobs \
                     WHERE wake_session_id = ?1 AND enabled = 1 ORDER BY created_at ASC, id ASC"
                );
                let existing_rows: Vec<(String, String, i64)> = {
                    let mut stmt = tx.prepare(&select_sql)?;
                    let mapped = stmt
                        .query_map(params![caller_session_id.to_string()], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    mapped
                };
                for (id_str, row_name, prot) in existing_rows {
                    if is_wake_protected(store, &tx, &pre_schema, &id_str, Some(&row_name), prot)? {
                        continue;
                    }
                    if let Some(ref target_name) = redacted_name
                        && row_name == *target_name
                    {
                        if let Ok(parsed_id) = Uuid::parse_str(&id_str) {
                            to_replace.push((id_str, parsed_id));
                        } else {
                            to_replace.push((id_str, Uuid::nil()));
                        }
                    } else {
                        active_unprotected_count += 1;
                    }
                }
            }
            if active_unprotected_count >= SEED_WAKE_MAX_ACTIVE_PER_SESSION {
                return Err(structured_refusal(
                    AGENT_WAKE_LIMIT_EXCEEDED,
                    format!(
                        "session {caller_session_id} reached the {SEED_WAKE_MAX_ACTIVE_PER_SESSION}-wake active limit"
                    ),
                ));
            }

            // #9661: Lazily create `main.scheduled_jobs` ONLY after all checks pass so refused
            // #9661: requests leave a fresh `seed.db` untouched with zero DDL side effects.
            let schema = ensure_scheduled_jobs_table_tx(&tx)?;
            let mut replaced_job_ids = Vec::with_capacity(to_replace.len());
            for (old_id_str, old_uuid) in to_replace {
                let changed = disable_wake_row_tx(
                    &tx,
                    &schema,
                    &old_id_str,
                    &now_str,
                    "replaced_by_name",
                    None,
                )?;
                if changed == 1 && !old_uuid.is_nil() {
                    replaced_job_ids.push(old_uuid);
                }
            }

            let job_id = Uuid::new_v4();
            let next_fire_str = canonical_timestamp(next_fire_dt);
            let schedule_spec = ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: next_fire_dt,
            };
            let mut schedule_val = serde_json::to_value(&schedule_spec)?;
            if let Value::Object(ref mut map) = schedule_val {
                map.insert("run_count".to_string(), json!(0));
                // #9664: Persist `seed_when` predicate metadata for `mode: "when"` wakes.
                if let Some((ref watched_job_ids, timeout_secs)) = when_spec {
                    map.insert(
                        "seed_when".to_string(),
                        json!({
                            "jobs_terminal": watched_job_ids,
                            "has_timeout": timeout_secs.is_some(),
                            "internal_job_wake": false,
                            "timeout_seconds": timeout_secs,
                        }),
                    );
                }
            }
            let schedule_json = serde_json::to_string(&schedule_val)?;

            // #9661: Build INSERT matching the exact columns present in `main.scheduled_jobs`
            // #9661: so both fresh Seed tables and legacy V35/V68 or fixture schemas succeed cleanly.
            let mut cols: Vec<&str> = vec![
                "id",
                "name",
                "message",
                "schedule_json",
                "next_fire_at",
                "enabled",
                "created_at",
                "updated_at",
                "wake_mode",
                "wake_session_id",
            ];
            let mut vals: Vec<rusqlite::types::Value> = vec![
                job_id.to_string().into(),
                stored_name.into(),
                redacted_message.into(),
                schedule_json.into(),
                next_fire_str.clone().into(),
                1_i64.into(),
                now_str.clone().into(),
                now_str.into(),
                wake_mode_str.into(),
                caller_session_id.to_string().into(),
            ];
            if schema.has_protected {
                cols.push("protected");
                vals.push(0_i64.into());
            }
            if schema.has_run_count {
                cols.push("run_count");
                vals.push(0_i64.into());
            }
            if schema.has_working_dir {
                cols.push("working_dir");
                vals.push(working_dir.into());
            }
            if schema.has_provider {
                cols.push("provider");
                vals.push(provider.into());
            }
            if schema.has_model {
                cols.push("model");
                vals.push(model.into());
            }
            if schema.has_project_id {
                cols.push("project_id");
                vals.push(project_id.into());
            }
            let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
            let insert_sql = format!(
                "INSERT INTO main.scheduled_jobs ({}) VALUES ({})",
                cols.join(", "),
                placeholders.join(", ")
            );
            tx.execute(&insert_sql, rusqlite::params_from_iter(vals))?;

            // #9661: I3 — Final pre-commit live-invocation recheck before committing the transaction.
            if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                return Err(structured_refusal(
                    "agent_session_not_live",
                    "caller session token was revoked before write transaction committed",
                ));
            }
            tx.commit()?;

            let mut out = json!({
                "job_id": job_id,
                "session_id": caller_session_id,
                "name": redacted_name,
                "mode": mode_label,
                "watch_session_id": watch_session_id,
                "next_fire_at": next_fire_str,
                "enabled": true,
                "replaced_job_ids": replaced_job_ids,
            });
            if let Some((watched_job_ids, timeout_secs)) = when_spec
                && let Value::Object(ref mut map) = out
            {
                map.insert(
                    "when".to_string(),
                    json!({ "jobs_terminal": watched_job_ids }),
                );
                map.insert("timeout_seconds".to_string(), json!(timeout_secs));
            }
            Ok(out)
        })
        .await?;

    // #9661: I4 — Wake the runner immediately (e.g. `on_terminal` on an already-settled child
    // #9661: or `at <= now` clamped to `now`).
    daemon.notify_operator_messages();
    Ok(scrub_response_json(response))
}

// #9661: One wake row projected by `AgentListWakes`.
#[derive(Debug, Clone, Serialize)]
struct SeedWakeView {
    job_id: Uuid,
    session_id: Uuid,
    name: Option<String>,
    mode: &'static str,
    watch_session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    when: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
    message: String,
    enabled: bool,
    next_fire_at: String,
    created_at: String,
    last_run_at: Option<String>,
    run_count: i64,
    disabled_reason: Option<String>,
}

// #9661: Handle `AgentListWakes` strictly inside caller's non-deleted `seed_controls` cohort.
pub async fn list_wakes(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_list_wakes_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let response = daemon
        .read(move |store| -> Result<Value> {
            let (target_id, _) = resolve_controlled_target_id(
                &store.conn,
                caller_session_id,
                req.session_id.as_ref(),
            )?;
            let schema = inspect_scheduled_jobs_schema(&store.conn)?;
            if !schema.exists
                || !schema.has_wake_session_id
                || !schema.has_enabled
                || !schema.has_wake_mode
            {
                return Ok(json!({
                    "session_id": target_id,
                    "wakes": [],
                }));
            }

            let prot_expr = if schema.has_protected {
                "COALESCE(protected, 0)"
            } else {
                "0"
            };
            let last_run_expr = match (
                schema.has_last_run_at,
                schema.has_last_fired_at,
                schema.has_schedule_json,
            ) {
                (true, true, true) => {
                    "COALESCE(last_run_at, last_fired_at, CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.last_run_at') END)"
                }
                (true, false, true) => {
                    "COALESCE(last_run_at, CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.last_run_at') END)"
                }
                (true, true, false) => "COALESCE(last_run_at, last_fired_at)",
                (true, false, false) => "last_run_at",
                (false, true, true) => {
                    "COALESCE(last_fired_at, CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.last_run_at') END)"
                }
                (false, true, false) => "last_fired_at",
                (false, false, true) => {
                    "CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.last_run_at') END"
                }
                (false, false, false) => "NULL",
            };
            let run_count_expr = match (
                schema.has_run_count,
                schema.has_schedule_json,
                schema.has_last_fired_at,
            ) {
                (true, _, _) => "COALESCE(run_count, 0)",
                (false, true, true) => {
                    "COALESCE(CASE WHEN json_valid(schedule_json) AND json_type(schedule_json, '$.run_count') = 'integer' THEN CAST(json_extract(schedule_json, '$.run_count') AS INTEGER) END, CASE WHEN last_fired_at IS NOT NULL THEN 1 ELSE 0 END)"
                }
                (false, true, false) => {
                    "COALESCE(CASE WHEN json_valid(schedule_json) AND json_type(schedule_json, '$.run_count') = 'integer' THEN CAST(json_extract(schedule_json, '$.run_count') AS INTEGER) END, 0)"
                }
                (false, false, true) => "CASE WHEN last_fired_at IS NOT NULL THEN 1 ELSE 0 END",
                (false, false, false) => "0",
            };
            let disabled_reason_expr = match (schema.has_disabled_reason, schema.has_schedule_json)
            {
                (true, true) => {
                    "COALESCE(disabled_reason, CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.disabled_reason') END)"
                }
                (true, false) => "disabled_reason",
                (false, true) => {
                    "CASE WHEN json_valid(schedule_json) THEN json_extract(schedule_json, '$.disabled_reason') END"
                }
                (false, false) => "NULL",
            };
            // #9661: Advisory 1 + Round-3 Advisory 2 — Push protection, exact valid `wake_mode`
            // #9664: shape (`resume`, 48-byte `on_terminal:<uuid>`, or `when`), AND bounded
            // #9664: `LIMIT`/`OFFSET` directly into SQL.
            let mut where_clauses = vec![
                "wake_session_id = ?1".to_string(),
                "(?2 = 1 OR enabled = 1)".to_string(),
                "(wake_mode = 'resume' OR wake_mode = 'when' OR (wake_mode GLOB 'on_terminal:*' AND length(wake_mode) = 48))"
                    .to_string(),
            ];
            if schema.has_protected {
                where_clauses.push("COALESCE(protected, 0) = 0".to_string());
            }
            if schema.has_name {
                where_clauses
                    .push("lower(ltrim(name)) NOT LIKE 'background-process-%'".to_string());
            }
            if schema.has_harness_manager_watches {
                where_clauses.push(
                    "NOT EXISTS (SELECT 1 FROM main.harness_manager_watches w WHERE w.job_id = main.scheduled_jobs.id)"
                        .to_string(),
                );
            }
            let updated_order_expr = if schema.has_updated_at {
                "updated_at DESC"
            } else {
                "id ASC"
            };
            let sched_expr = if schema.has_schedule_json {
                "schedule_json"
            } else {
                "NULL"
            };
            let sql = format!(
                "SELECT id, name, wake_mode, message, enabled, next_fire_at, created_at, \
                        {last_run_expr}, {run_count_expr}, {disabled_reason_expr}, {prot_expr}, {sched_expr} \
                 FROM main.scheduled_jobs \
                 WHERE {} \
                 ORDER BY enabled DESC, \
                          CASE WHEN enabled = 1 THEN next_fire_at END ASC, \
                          {updated_order_expr}, id ASC \
                 LIMIT ?3 OFFSET ?4",
                where_clauses.join(" AND ")
            );
            type RawListRow = (
                String,
                String,
                Option<String>,
                String,
                i64,
                String,
                String,
                Option<String>,
                i64,
                Option<String>,
                i64,
                Option<String>,
            );
            let mut stmt = store.conn.prepare(&sql)?;
            let mut wakes = Vec::with_capacity(req.limit);
            let page_limit = req.limit as i64;
            let mut offset = 0_i64;
            loop {
                if wakes.len() >= req.limit {
                    break;
                }
                let rows: Vec<RawListRow> = stmt
                    .query_map(
                        params![
                            target_id.to_string(),
                            i32::from(req.include_disabled),
                            page_limit,
                            offset,
                        ],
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
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let fetched = rows.len();
                for (
                    id_str,
                    name,
                    wake_mode_opt,
                    message,
                    enabled_int,
                    next_fire_at,
                    created_at,
                    last_run_at,
                    run_count,
                    disabled_reason,
                    prot,
                    sched_json_opt,
                ) in rows
                {
                    if wakes.len() >= req.limit {
                        break;
                    }
                    if is_wake_protected(store, &store.conn, &schema, &id_str, Some(&name), prot)? {
                        continue;
                    }
                    let Some(job_id) = parse_canonical_uuid(&id_str) else {
                        continue;
                    };
                    let Some(parsed_mode) = parse_stored_wake_mode(wake_mode_opt.as_deref()) else {
                        continue;
                    };
                    let (mode, watch_session_id, when, timeout_seconds) = match parsed_mode {
                        StoredWakeMode::Resume => ("resume", None, None, None),
                        StoredWakeMode::OnTerminal(watched) => {
                            ("on_terminal", Some(watched), None, None)
                        }
                        StoredWakeMode::When => {
                            let Some(meta) = parse_seed_when_schedule(sched_json_opt.as_deref())
                            else {
                                continue;
                            };
                            (
                                "when",
                                None,
                                Some(json!({ "jobs_terminal": meta.job_ids })),
                                meta.timeout_seconds,
                            )
                        }
                    };
                    let enabled = enabled_int != 0;
                    wakes.push(SeedWakeView {
                        job_id,
                        session_id: target_id,
                        name: (!name.is_empty()).then_some(name),
                        mode,
                        watch_session_id,
                        when,
                        timeout_seconds,
                        message,
                        enabled,
                        next_fire_at,
                        created_at,
                        last_run_at,
                        run_count,
                        disabled_reason: (!enabled).then_some(disabled_reason).flatten(),
                    });
                }
                if fetched < req.limit {
                    break;
                }
                offset += fetched as i64;
            }

            Ok(json!({
                "session_id": target_id,
                "wakes": wakes,
            }))
        })
        .await?;
    Ok(scrub_response_json(response))
}

// #9661: Handle `AgentCancelWake` — validates synchronously, then runs inside a detached
// #9661: `tokio::spawn` task so a socket deadline cannot abort commit or runner notification.
pub async fn cancel_wake(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let selector = parse_cancel_wake_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        cancel_wake_inner(&daemon, caller_session_id, caller_invocation_id, selector).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent cancel wake task failed: {error}")))?
}

// #9661: Detached implementation of `AgentCancelWake` enforcing strict self-ownership
// #9661: (`wake_session_id == caller`), zero foreign/protected `job_id` probing (`wake_not_found`),
// #9661: idempotent `cancelled_count: 0` on own already-disabled `job_id`, and I3 transactional
// #9661: `is_invocation_active` recheck.
async fn cancel_wake_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    selector: SeedWakeCancelSelector,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }
    let tokens = Arc::clone(&daemon.tokens);
    let (cancelled_job_ids, should_notify) = daemon
        .write(move |store| -> Result<(Vec<Uuid>, bool)> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;

            // #9661: I3 — Recheck live invocation inside the `IMMEDIATE` transaction before writes.
            verify_live_agent_invocation_tx(&tokens, &tx, caller_session_id, caller_invocation_id)?;

            let schema = inspect_scheduled_jobs_schema(&tx)?;
            let now_str = canonical_timestamp(Utc::now());

            match selector {
                SeedWakeCancelSelector::JobId(job_id) => {
                    if !schema.exists || !schema.has_wake_session_id || !schema.has_enabled {
                        return Err(wake_not_found());
                    }
                    let name_expr = if schema.has_name { "name" } else { "''" };
                    let prot_expr = if schema.has_protected {
                        "COALESCE(protected, 0)"
                    } else {
                        "0"
                    };
                    let sql = format!(
                        "SELECT wake_session_id, enabled, {name_expr}, {prot_expr} \
                         FROM main.scheduled_jobs WHERE id = ?1"
                    );
                    let row: Option<(Option<String>, i64, String, i64)> = tx
                        .query_row(&sql, params![job_id.to_string()], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                        })
                        .optional()?;
                    let Some((owner_str, enabled_int, name, prot)) = row else {
                        return Err(wake_not_found());
                    };
                    let owner = owner_str.as_deref().and_then(parse_canonical_uuid);
                    if owner != Some(caller_session_id) {
                        return Err(wake_not_found());
                    }
                    if is_wake_protected(
                        store,
                        &tx,
                        &schema,
                        &job_id.to_string(),
                        Some(&name),
                        prot,
                    )? {
                        return Err(wake_not_found());
                    }
                    let cancelled = if enabled_int != 0 {
                        let changed = disable_wake_row_tx(
                            &tx,
                            &schema,
                            &job_id.to_string(),
                            &now_str,
                            "cancelled_by_agent",
                            None,
                        )?;
                        if changed == 1 {
                            vec![job_id]
                        } else {
                            Vec::new()
                        }
                    } else {
                        // #9661: Own already-disabled `job_id` returns `cancelled_count: 0` idempotently.
                        Vec::new()
                    };
                    if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                        return Err(structured_refusal(
                            "agent_session_not_live",
                            "caller session token was revoked before write transaction committed",
                        ));
                    }
                    let notify = !cancelled.is_empty();
                    tx.commit()?;
                    Ok((cancelled, notify))
                }
                SeedWakeCancelSelector::Name(name) => {
                    let mut cancelled = Vec::new();
                    if schema.exists
                        && schema.has_wake_session_id
                        && schema.has_enabled
                        && schema.has_name
                    {
                        let redacted_name = redact_session_tokens_exhaustive(&name).into_owned();
                        let prot_expr = if schema.has_protected {
                            "COALESCE(protected, 0)"
                        } else {
                            "0"
                        };
                        let sql = format!(
                            "SELECT id, name, {prot_expr} FROM main.scheduled_jobs \
                             WHERE wake_session_id = ?1 AND name = ?2 AND enabled = 1 \
                             ORDER BY created_at ASC, id ASC"
                        );
                        let rows: Vec<(String, String, i64)> = {
                            let mut stmt = tx.prepare(&sql)?;
                            let mapped = stmt
                                .query_map(
                                    params![caller_session_id.to_string(), &redacted_name],
                                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                                )?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                            mapped
                        };
                        for (id_str, row_name, prot) in rows {
                            if is_wake_protected(
                                store,
                                &tx,
                                &schema,
                                &id_str,
                                Some(&row_name),
                                prot,
                            )? {
                                continue;
                            }
                            let changed = disable_wake_row_tx(
                                &tx,
                                &schema,
                                &id_str,
                                &now_str,
                                "cancelled_by_agent",
                                None,
                            )?;
                            if changed == 1
                                && let Some(parsed_id) = parse_canonical_uuid(&id_str)
                            {
                                cancelled.push(parsed_id);
                            }
                        }
                    }
                    if !tokens.is_invocation_active(caller_session_id, caller_invocation_id) {
                        return Err(structured_refusal(
                            "agent_session_not_live",
                            "caller session token was revoked before write transaction committed",
                        ));
                    }
                    let notify = !cancelled.is_empty();
                    tx.commit()?;
                    Ok((cancelled, notify))
                }
            }
        })
        .await?;

    // #9661: I4 — Cancelling a child's enabled wake can unblock a parent's `on_terminal` watch.
    if should_notify {
        daemon.notify_operator_messages();
    }
    Ok(scrub_response_json(json!({
        "cancelled_count": cancelled_job_ids.len(),
        "cancelled_job_ids": cancelled_job_ids,
    })))
}

// #9661: Exhaustively redact live session bearers and wrap a Seed wake notice via
// #9661: `wrap_daemon_message`, guaranteeing the result fits within `operator_messages`'s
// #9661: 65,536-byte CHECK constraint without ever truncating the closing envelope tag.
fn build_wrapped_wake_notice(source: &str, raw_body: &str) -> String {
    let redacted_body = redact_session_tokens_exhaustive(raw_body);
    let wrapped = wrap_daemon_message(source, &redacted_body);
    if wrapped.len() <= OPERATOR_MESSAGE_CONTENT_MAX_BYTES {
        return redact_session_tokens_exhaustive(&wrapped).into_owned();
    }
    let overhead = wrap_daemon_message(source, "").len() + 2;
    let max_body = OPERATOR_MESSAGE_CONTENT_MAX_BYTES.saturating_sub(overhead);
    let mut truncated = redacted_body.into_owned();
    let mut end = max_body.min(truncated.len());
    while !truncated.is_char_boundary(end) {
        end -= 1;
    }
    truncated.truncate(end);
    let mut candidate = wrap_daemon_message(source, &truncated);
    while candidate.len() > OPERATOR_MESSAGE_CONTENT_MAX_BYTES && !truncated.is_empty() {
        let excess = candidate.len() - OPERATOR_MESSAGE_CONTENT_MAX_BYTES;
        let mut next_end = truncated.len().saturating_sub(excess.max(1));
        while !truncated.is_char_boundary(next_end) {
            next_end -= 1;
        }
        truncated.truncate(next_end);
        candidate = wrap_daemon_message(source, &truncated);
    }
    redact_session_tokens_exhaustive(&candidate).into_owned()
}

// #9661: True iff `session_id` has an active `running` or `cancellation_requested` model invocation.
fn session_has_active_invocation_tx(tx: &Transaction<'_>, session_id: Uuid) -> Result<bool> {
    let active: bool = tx.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM model_invocations \
             WHERE session_id = ?1 AND status IN ('running', 'cancellation_requested') \
         )",
        params![session_id.to_string()],
        |row| row.get(0),
    )?;
    Ok(active)
}

// #9661: True iff `session_id` has an active `OperatorPause` (`manager_operator_pause:<sid>` != absent/`false`).
fn session_is_operator_paused_tx(tx: &Transaction<'_>, session_id: Uuid) -> Result<bool> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![format!("manager_operator_pause:{session_id}")],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.is_some_and(|v| v != "false"))
}

// #9661: Blocker 1 — True iff `watched_id` has pending `operator_messages` work that must
// #9661: hold a parent's `on_terminal` watch: ALWAYS holds when any row is `dispatching` or
// #9661: `effect_possible`, and holds when any row is `queued` and `watched_id` is dispatch-
// #9661: eligible (`Completed | Failed | Interrupted` and not `OperatorPaused`).
fn session_has_pending_mail_for_terminal_watch_tx(
    tx: &Transaction<'_>,
    watched_id: Uuid,
    watched_status: Option<SessionStatus>,
) -> Result<bool> {
    let inflight: bool = tx.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM main.operator_messages \
             WHERE session_id = ?1 \
               AND state IN ('dispatching', 'effect_possible') \
         )",
        params![watched_id.to_string()],
        |row| row.get(0),
    )?;
    if inflight {
        return Ok(true);
    }
    if matches!(
        watched_status,
        Some(SessionStatus::Completed | SessionStatus::Failed | SessionStatus::Interrupted)
    ) && !session_is_operator_paused_tx(tx, watched_id)?
    {
        let queued: bool = tx.query_row(
            "SELECT EXISTS( \
                 SELECT 1 FROM main.operator_messages \
                 WHERE session_id = ?1 AND state = 'queued' \
             )",
            params![watched_id.to_string()],
            |row| row.get(0),
        )?;
        if queued {
            return Ok(true);
        }
    }
    Ok(false)
}

// #9661: Blocker 6 + Round-3 EC3 — Fail-closed check preserving legacy predicate/recurring/
// #9661: guard/corrupt `resume` rows in `main.scheduled_jobs`: returns `true` (hold untouched)
// #9661: when `schedule_json` is present (`Some`) and empty/whitespace-only, invalid JSON,
// #9661: non-object, or carries any legacy directive (`wake_when`, `when`, `consult_settled`,
// #9661: `program_guard`, `every_seconds`, `fresh: true`, `provider_window_hold`,
// #9661: `continuation_retry`, or non-`Once` recurrence/type). `None` occurs only when a
// #9661: minimal fixture table omits the `schedule_json` column.
fn schedule_json_has_legacy_directive(raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return true;
    };
    let Some(map) = parsed.as_object() else {
        return true;
    };
    for forbidden_key in [
        "wake_when",
        "when",
        "consult_settled",
        "program_guard",
        "every_seconds",
        "provider_window_hold",
        "continuation_retry",
    ] {
        if map.get(forbidden_key).is_some_and(|v| !v.is_null()) {
            return true;
        }
    }
    if let Some(fresh) = map.get("fresh")
        && !fresh.is_null()
        && *fresh != Value::Bool(false)
    {
        return true;
    }
    if let Some(recurrence) = map.get("recurrence")
        && !recurrence.is_null()
    {
        let is_once = match recurrence {
            Value::String(s) => s.eq_ignore_ascii_case("once"),
            Value::Object(rmap) => rmap
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("once")),
            _ => false,
        };
        if !is_once {
            return true;
        }
    }
    if let Some(kind) = map.get("type")
        && !kind.is_null()
        && !kind
            .as_str()
            .is_some_and(|t| t.eq_ignore_ascii_case("once"))
    {
        return true;
    }
    false
}

// #9661: Outcome of evaluating one candidate wake inside its own `IMMEDIATE` transaction.
enum WakeEvalOutcome {
    Fired,
    DisabledOwnerInactive,
    Held,
}

// #9661: Evaluate and atomically fire (or hold/retire) one enabled wake inside ONE
// #9661: `TransactionBehavior::Immediate` transaction per I4.
fn evaluate_single_wake_tx(
    daemon: &Daemon,
    store: &Store,
    job_id_str: &str,
    now: DateTime<Utc>,
) -> Result<WakeEvalOutcome> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let schema = inspect_scheduled_jobs_schema(&tx)?;
    if !schema.exists || !schema.has_wake_session_id || !schema.has_enabled || !schema.has_wake_mode
    {
        return Ok(WakeEvalOutcome::Held);
    }

    let name_expr = if schema.has_name { "name" } else { "''" };
    let prot_expr = if schema.has_protected {
        "COALESCE(protected, 0)"
    } else {
        "0"
    };
    let sched_expr = if schema.has_schedule_json {
        "schedule_json"
    } else {
        "NULL"
    };
    let run_count_expr = match (
        schema.has_run_count,
        schema.has_schedule_json,
        schema.has_last_fired_at,
    ) {
        (true, _, _) => "COALESCE(run_count, 0)",
        (false, true, true) => {
            "COALESCE(CASE WHEN json_valid(schedule_json) AND json_type(schedule_json, '$.run_count') = 'integer' THEN CAST(json_extract(schedule_json, '$.run_count') AS INTEGER) END, CASE WHEN last_fired_at IS NOT NULL THEN 1 ELSE 0 END)"
        }
        (false, true, false) => {
            "COALESCE(CASE WHEN json_valid(schedule_json) AND json_type(schedule_json, '$.run_count') = 'integer' THEN CAST(json_extract(schedule_json, '$.run_count') AS INTEGER) END, 0)"
        }
        (false, false, true) => "CASE WHEN last_fired_at IS NOT NULL THEN 1 ELSE 0 END",
        (false, false, false) => "0",
    };
    let select_sql = format!(
        "SELECT id, {name_expr}, message, next_fire_at, enabled, wake_mode, wake_session_id, \
                {prot_expr}, {run_count_expr}, {sched_expr} \
         FROM main.scheduled_jobs WHERE id = ?1"
    );
    type RawWakeRow = (
        String,
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<String>,
    );
    let row: Option<RawWakeRow> = tx
        .query_row(&select_sql, params![job_id_str], |row| {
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
            ))
        })
        .optional()?;
    let Some((
        id_str,
        name,
        message,
        next_fire_at_str,
        enabled_int,
        wake_mode_opt,
        owner_str,
        prot,
        run_count,
        schedule_json_opt,
    )) = row
    else {
        return Ok(WakeEvalOutcome::Held);
    };

    // #9661: Re-verify `enabled = 1` and unprotected inside the `IMMEDIATE` transaction.
    // #9664: Allow Seed-owned internal `background-process-*` `when` wakes while keeping
    // #9664: `protected != 0`, `harness_manager_watches`, `program_guard`, and legacy rows protected.
    let is_internal_job = is_internal_seed_job_when_wake(
        Some(&name),
        wake_mode_opt.as_deref(),
        schedule_json_opt.as_deref(),
    );
    if enabled_int == 0
        || is_wake_protected_inner(
            store,
            &tx,
            &schema,
            &id_str,
            Some(&name),
            prot,
            !is_internal_job,
        )?
    {
        return Ok(WakeEvalOutcome::Held);
    }
    let Some(job_id) = parse_canonical_uuid(&id_str) else {
        return Ok(WakeEvalOutcome::Held);
    };
    let Some(parsed_mode) = parse_stored_wake_mode(wake_mode_opt.as_deref()) else {
        return Ok(WakeEvalOutcome::Held);
    };

    // #9661: Blocker 6 — Preserve legacy predicate/recurring/guard `resume` rows untouched
    // #9661: (do not fire AND do not retire them via `owner_inactive`).
    if matches!(parsed_mode, StoredWakeMode::Resume)
        && schedule_json_has_legacy_directive(schedule_json_opt.as_deref())
    {
        return Ok(WakeEvalOutcome::Held);
    }

    let now_str = canonical_timestamp(now);

    // #9661: Load owner (`wake_session_id`). Missing, Deleted, or Archived -> disable `owner_inactive`.
    let Some(owner_id) = owner_str.as_deref().and_then(parse_canonical_uuid) else {
        disable_wake_row_tx(&tx, &schema, &id_str, &now_str, "owner_inactive", None)?;
        tx.commit()?;
        return Ok(WakeEvalOutcome::DisabledOwnerInactive);
    };
    let owner_status_raw: Option<String> = tx
        .query_row(
            "SELECT status FROM sessions WHERE id = ?1",
            params![owner_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let owner_status = match owner_status_raw.as_deref() {
        Some(raw) => str_to_session_status(raw)?,
        None => {
            disable_wake_row_tx(&tx, &schema, &id_str, &now_str, "owner_inactive", None)?;
            tx.commit()?;
            return Ok(WakeEvalOutcome::DisabledOwnerInactive);
        }
    };
    if matches!(
        owner_status,
        SessionStatus::Deleted | SessionStatus::Archived
    ) {
        disable_wake_row_tx(&tx, &schema, &id_str, &now_str, "owner_inactive", None)?;
        tx.commit()?;
        return Ok(WakeEvalOutcome::DisabledOwnerInactive);
    }

    // #9661: Hold (`enabled = 1` untouched) while owner has active OperatorPause,
    // #9661: WaitingApproval, or startup recovery preservation.
    if session_is_operator_paused_tx(&tx, owner_id)?
        || owner_status == SessionStatus::WaitingApproval
        || crate::recovery::preserved(daemon, owner_id).is_some()
    {
        return Ok(WakeEvalOutcome::Held);
    }

    let (source, raw_body) = match parsed_mode {
        StoredWakeMode::Resume => {
            let Ok(next_fire_dt) = parse_timestamp(&next_fire_at_str) else {
                return Ok(WakeEvalOutcome::Held);
            };
            if now < next_fire_dt {
                return Ok(WakeEvalOutcome::Held);
            }
            // #9661: `mode == "resume"` requires `owner` to be settled/idle so a self-wake never
            // #9661: fires mid-turn during the turn that scheduled it.
            let owner_settled = matches!(
                owner_status,
                SessionStatus::Completed | SessionStatus::Failed | SessionStatus::Interrupted
            );
            if !owner_settled
                || daemon.turns.is_live(owner_id)
                || session_has_active_invocation_tx(&tx, owner_id)?
            {
                return Ok(WakeEvalOutcome::Held);
            }
            let body = if name.is_empty() {
                format!("[seed-wake job_id={job_id}]\n{message}")
            } else {
                format!("[seed-wake name={name} job_id={job_id}]\n{message}")
            };
            (SEED_WAKE_SOURCE_RESUME, body)
        }
        StoredWakeMode::OnTerminal(watched_id) => {
            if daemon.turns.is_live(watched_id)
                || crate::recovery::preserved(daemon, watched_id).is_some()
            {
                return Ok(WakeEvalOutcome::Held);
            }
            let watched_status_raw: Option<String> = tx
                .query_row(
                    "SELECT status FROM sessions WHERE id = ?1",
                    params![watched_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            let watched_status = watched_status_raw
                .as_deref()
                .map(str_to_session_status)
                .transpose()?;
            let watched_terminal = match watched_status {
                None => true,
                Some(
                    SessionStatus::Completed
                    | SessionStatus::Failed
                    | SessionStatus::Interrupted
                    | SessionStatus::Archived
                    | SessionStatus::Deleted,
                ) => true,
                Some(_) => false,
            };
            if !watched_terminal
                || session_has_active_invocation_tx(&tx, watched_id)?
                || session_has_enabled_unprotected_wake_tx(store, &tx, &schema, watched_id)?
                || crate::agent_jobs::session_has_running_jobs_tx(&tx, watched_id)?
                || session_has_pending_mail_for_terminal_watch_tx(&tx, watched_id, watched_status)?
            {
                return Ok(WakeEvalOutcome::Held);
            }
            let status_label = match watched_status {
                Some(status) => format!("{status:?}"),
                None => "Missing".to_string(),
            };
            let body = if name.is_empty() {
                format!(
                    "[seed-watch job_id={job_id} session_id={watched_id} status={status_label}]\n{message}"
                )
            } else {
                format!(
                    "[seed-watch name={name} job_id={job_id} session_id={watched_id} status={status_label}]\n{message}"
                )
            };
            (SEED_WAKE_SOURCE_TERMINAL, body)
        }
        StoredWakeMode::When => {
            // #9664: Evaluate `when.jobs_terminal` wakes (both user `mode: "when"` and internal
            // #9664: `background-process-*` `on_finish` wakes): fire as soon as ALL listed jobs
            // #9664: reach `('succeeded','failed','lost')` OR optional `timeout_seconds` expires.
            let Some(when_meta) = parse_seed_when_schedule(schedule_json_opt.as_deref()) else {
                return Ok(WakeEvalOutcome::Held);
            };
            let summaries =
                crate::agent_jobs::load_jobs_terminal_summaries_tx(&tx, &when_meta.job_ids)?;
            let all_terminal = summaries.iter().all(|s| s.is_terminal);
            let timed_out = !all_terminal
                && when_meta.has_timeout
                && parse_timestamp(&next_fire_at_str).is_ok_and(|ts| now >= ts);
            if !all_terminal && !timed_out {
                return Ok(WakeEvalOutcome::Held);
            }
            let job_entries: Vec<Value> = summaries
                .iter()
                .map(|summary| {
                    let (excerpt, excerpt_truncated) =
                        crate::agent_jobs::read_safe_job_log_tail(&daemon.home, summary.id, 1_024);
                    json!({
                        "id": summary.id,
                        "state": summary.state,
                        "exit_code": summary.exit_code,
                        "name": summary.name,
                        "log_excerpt": excerpt,
                        "log_excerpt_truncated": excerpt_truncated,
                    })
                })
                .collect();
            let payload_json = serde_json::to_string(&json!({
                "timed_out": timed_out,
                "jobs": job_entries,
            }))?;
            let header = if name.is_empty() {
                format!("[seed-wake mode=when job_id={job_id} timed_out={timed_out}]")
            } else {
                format!("[seed-wake mode=when name={name} job_id={job_id} timed_out={timed_out}]")
            };
            let body = format!("{header}\n{payload_json}\n{message}");
            (SEED_WAKE_SOURCE_RESUME, body)
        }
    };

    // #9661: Wrap notice via `wrap_daemon_message`, exhaustively bearer-redacted and <= 65,536 bytes.
    let wrapped_content = build_wrapped_wake_notice(source, &raw_body);
    let new_run_count = run_count.saturating_add(1);

    // #9661: Atomically disable `job` (`enabled = 0, last_run_at = now, updated_at = now,
    // #9661: run_count = run_count + 1, disabled_reason = 'fired'`) AND insert the queued
    // #9661: `operator_messages` row + `seed_opmsg_digest` in the SAME `IMMEDIATE` transaction.
    let changed = disable_wake_row_tx(
        &tx,
        &schema,
        &id_str,
        &now_str,
        "fired",
        Some(new_run_count),
    )?;
    if changed != 1 {
        return Ok(WakeEvalOutcome::Held);
    }

    let idempotency_key = format!("{SEED_WAKE_FIRE_KEY_PREFIX}{job_id}");
    let message_id = Uuid::new_v5(
        &owner_id,
        format!("seed-wake-fire-opmsg:{job_id}").as_bytes(),
    );
    let inserted_opmsg = tx.execute(
        "INSERT INTO operator_messages \
         (id, session_id, idempotency_key, content, original_content, state, created_at, updated_at, original_session_id) \
         VALUES (?1, ?2, ?3, ?4, ?4, 'queued', ?5, ?5, ?2) \
         ON CONFLICT(session_id, idempotency_key) DO NOTHING",
        params![
            message_id.to_string(),
            owner_id.to_string(),
            &idempotency_key,
            &wrapped_content,
            &now_str,
        ],
    )?;

    // #9661: Round-3 EC1 — Record unforgeable daemon provenance (`seed_wake_msg:<message_id>`)
    // #9661: inside the same IMMEDIATE transaction ONLY when our wake row was inserted.
    if inserted_opmsg == 1 {
        let prov_key = format!("{SEED_WAKE_MSG_SETTING_PREFIX}{message_id}");
        tx.execute(
            "INSERT INTO main.daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![&prov_key, &id_str, &now_str],
        )?;
    }

    let digest_key = wake_opmsg_digest_key(owner_id, &idempotency_key);
    let raw_digest = sha256_hex(wrapped_content.as_bytes());
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![&digest_key, &raw_digest, &now_str],
    )?;

    tx.commit()?;
    Ok(WakeEvalOutcome::Fired)
}

// #9661: I4 + Blocker 2 — Fairly scan enabled Seed wakes via keyset pagination `(created_at, id)`
// #9661: with SQL future-`resume` skipping and a rotating cursor in `Daemon::wake_runner_cursor`,
// #9661: capping fired wakes at `WAKE_RUNNER_MAX_FIRED_PER_PASS` per pass so arbitrarily many
// #9661: held wakes can never starve later due wakes.
pub(crate) async fn evaluate_due_wakes_once(daemon: &Arc<Daemon>) -> Result<WakeEvalPass> {
    if daemon.shutdown.is_cancelled() {
        return Ok(WakeEvalPass {
            sleep_for: WAKE_RUNNER_MAX_TICK,
            fired_any: false,
            has_more: false,
        });
    }
    let now = Utc::now();
    let now_str = canonical_timestamp(now);
    let initial_cursor = daemon
        .wake_runner_cursor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut cursor = initial_cursor.clone();
    let mut wrapped = false;
    let mut fired_count = 0_usize;
    let mut pages_scanned = 0_usize;
    let mut earliest_future_resume: Option<DateTime<Utc>> = None;

    while pages_scanned < WAKE_RUNNER_MAX_PAGES_PER_PASS
        && fired_count < WAKE_RUNNER_MAX_FIRED_PER_PASS
    {
        if daemon.shutdown.is_cancelled() {
            break;
        }
        let page_cursor = cursor.clone();
        let page_now = now;
        let page_now_str = now_str.clone();
        let (page_candidates, raw_fetched, next_cursor, page_future) = daemon
            .read(
                move |store| -> Result<(
                    Vec<(String, String, String)>,
                    usize,
                    Option<(String, String)>,
                    Option<DateTime<Utc>>,
                )> {
                    let schema = inspect_scheduled_jobs_schema(&store.conn)?;
                    if !schema.exists
                        || !schema.has_wake_session_id
                        || !schema.has_enabled
                        || !schema.has_wake_mode
                    {
                        return Ok((Vec::new(), 0, None, None));
                    }
                    let prot_expr = if schema.has_protected {
                        "COALESCE(protected, 0)"
                    } else {
                        "0"
                    };
                    let name_expr = if schema.has_name { "name" } else { "''" };
                    let created_expr = if schema.has_created_at {
                        "created_at"
                    } else {
                        "''"
                    };
                    let mut where_clauses = vec![
                        "enabled = 1".to_string(),
                        "(wake_mode = 'resume' OR wake_mode LIKE 'on_terminal:%' OR wake_mode = 'when')"
                            .to_string(),
                        "NOT (wake_mode = 'resume' AND next_fire_at LIKE '%Z' AND next_fire_at > ?1)"
                            .to_string(),
                    ];
                    if schema.has_protected {
                        where_clauses.push("COALESCE(protected, 0) = 0".to_string());
                    }
                    if schema.has_name {
                        // #9664: Scan internal `background-process-*` wakes ONLY when `wake_mode = 'when'`.
                        where_clauses.push(
                            "(wake_mode = 'when' OR lower(ltrim(name)) NOT LIKE 'background-process-%')"
                                .to_string(),
                        );
                    }
                    if schema.has_harness_manager_watches {
                        where_clauses.push(
                            "NOT EXISTS (SELECT 1 FROM main.harness_manager_watches w WHERE w.job_id = main.scheduled_jobs.id)"
                                .to_string(),
                        );
                    }
                    let (cursor_ts, cursor_id) = match page_cursor {
                        Some((ts, id)) => (Some(ts), Some(id)),
                        None => (None, None),
                    };
                    if cursor_ts.is_some() {
                        where_clauses.push(format!(
                            "({created_expr} > ?2 OR ({created_expr} = ?2 AND id > ?3))"
                        ));
                    }
                    let sched_expr = if schema.has_schedule_json {
                        "schedule_json"
                    } else {
                        "NULL"
                    };
                    let sql = format!(
                        "SELECT id, {name_expr}, wake_mode, next_fire_at, {created_expr}, {prot_expr}, {sched_expr} \
                         FROM main.scheduled_jobs \
                         WHERE {} \
                         ORDER BY {created_expr} ASC, id ASC \
                         LIMIT {}",
                        where_clauses.join(" AND "),
                        WAKE_RUNNER_PAGE_SIZE,
                    );
                    type RawPageRow = (
                        String,
                        String,
                        Option<String>,
                        String,
                        String,
                        i64,
                        Option<String>,
                    );
                    let rows: Vec<RawPageRow> = {
                        let mut stmt = store.conn.prepare(&sql)?;
                        let mapped = if let (Some(ts), Some(id)) =
                            (cursor_ts.as_deref(), cursor_id.as_deref())
                        {
                            stmt.query_map(params![&page_now_str, ts, id], |row| {
                                Ok((
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                    row.get(5)?,
                                    row.get(6)?,
                                ))
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?
                        } else {
                            stmt.query_map(params![&page_now_str], |row| {
                                Ok((
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                    row.get(5)?,
                                    row.get(6)?,
                                ))
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?
                        };
                        mapped
                    };
                    let fetched = rows.len();
                    let last_key = rows.last().map(|r| (r.4.clone(), r.0.clone()));
                    let mut candidates = Vec::with_capacity(fetched);
                    let mut earliest_future: Option<DateTime<Utc>> = None;
                    for (id_str, name, wake_mode_opt, next_fire_at, created_at, prot, sched_opt) in
                        rows
                    {
                        let is_internal_job = is_internal_seed_job_when_wake(
                            Some(&name),
                            wake_mode_opt.as_deref(),
                            sched_opt.as_deref(),
                        );
                        if is_wake_protected_inner(
                            store,
                            &store.conn,
                            &schema,
                            &id_str,
                            Some(&name),
                            prot,
                            !is_internal_job,
                        )? {
                            continue;
                        }
                        match parse_stored_wake_mode(wake_mode_opt.as_deref()) {
                            Some(StoredWakeMode::Resume) => {
                                let is_due = parse_timestamp(&next_fire_at)
                                    .map(|ts| ts <= page_now)
                                    .unwrap_or_else(|_| next_fire_at <= page_now_str);
                                if is_due {
                                    candidates.push((id_str, created_at, next_fire_at));
                                } else if let Ok(ts) = parse_timestamp(&next_fire_at) {
                                    earliest_future = Some(match earliest_future {
                                        Some(prev) => prev.min(ts),
                                        None => ts,
                                    });
                                }
                            }
                            Some(StoredWakeMode::OnTerminal(_)) => {
                                candidates.push((id_str, created_at, next_fire_at));
                            }
                            Some(StoredWakeMode::When) => {
                                if let Some(meta) = parse_seed_when_schedule(sched_opt.as_deref()) {
                                    if meta.has_timeout
                                        && let Ok(ts) = parse_timestamp(&next_fire_at)
                                        && ts > page_now
                                    {
                                        earliest_future = Some(match earliest_future {
                                            Some(prev) => prev.min(ts),
                                            None => ts,
                                        });
                                    }
                                    candidates.push((id_str, created_at, next_fire_at));
                                }
                            }
                            None => {}
                        }
                    }
                    Ok((candidates, fetched, last_key, earliest_future))
                },
            )
            .await?;

        pages_scanned += 1;
        if let Some(ts) = page_future {
            earliest_future_resume = Some(match earliest_future_resume {
                Some(prev) => prev.min(ts),
                None => ts,
            });
        }

        let mut stopped_mid_page = false;
        for (id_str, created_at, _) in page_candidates {
            if daemon.shutdown.is_cancelled() {
                stopped_mid_page = true;
                break;
            }
            if fired_count >= WAKE_RUNNER_MAX_FIRED_PER_PASS {
                stopped_mid_page = true;
                break;
            }
            let d = Arc::clone(daemon);
            let eval_id = id_str.clone();
            let eval_now = Utc::now();
            match daemon
                .write(move |store| evaluate_single_wake_tx(&d, store, &eval_id, eval_now))
                .await
            {
                Ok(WakeEvalOutcome::Fired) => {
                    fired_count += 1;
                }
                Ok(WakeEvalOutcome::DisabledOwnerInactive | WakeEvalOutcome::Held) => {}
                Err(error) => {
                    tracing::warn!(%error, "failed evaluating due Seed wake");
                }
            }
            cursor = Some((created_at, id_str));
        }
        if stopped_mid_page {
            break;
        }
        if raw_fetched < WAKE_RUNNER_PAGE_SIZE {
            // #9661: Reached EOF; reset cursor to `None` and wrap once if we started mid-table.
            cursor = None;
            if initial_cursor.is_some() && !wrapped {
                wrapped = true;
                continue;
            }
            break;
        }
        cursor = next_cursor;
        // #9661: Round-3 Advisory 1 — If we already wrapped and caught up to `initial_cursor`,
        // #9661: stop cleanly without double-scanning rows from the start of this pass.
        if wrapped
            && let (Some(cur), Some(init)) = (&cursor, &initial_cursor)
            && cur >= init
        {
            break;
        }
    }

    *daemon
        .wake_runner_cursor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = cursor;

    // #9661: Query the earliest future unprotected `resume` wake for tight sleep scheduling.
    let future_now = Utc::now();
    let future_now_str = canonical_timestamp(future_now);
    let sql_earliest_future = daemon
        .read(move |store| -> Result<Option<DateTime<Utc>>> {
            let schema = inspect_scheduled_jobs_schema(&store.conn)?;
            if !schema.exists
                || !schema.has_wake_session_id
                || !schema.has_enabled
                || !schema.has_wake_mode
            {
                return Ok(None);
            }
            let prot_expr = if schema.has_protected {
                "COALESCE(protected, 0)"
            } else {
                "0"
            };
            let name_expr = if schema.has_name { "name" } else { "''" };
            let mut where_clauses = vec![
                "enabled = 1".to_string(),
                if schema.has_schedule_json {
                    "(wake_mode = 'resume' OR (wake_mode = 'when' AND json_valid(schedule_json) AND json_extract(schedule_json, '$.seed_when.has_timeout') = 1))"
                        .to_string()
                } else {
                    "wake_mode = 'resume'".to_string()
                },
                "next_fire_at > ?1".to_string(),
            ];
            if schema.has_protected {
                where_clauses.push("COALESCE(protected, 0) = 0".to_string());
            }
            if schema.has_name {
                where_clauses
                    .push("lower(ltrim(name)) NOT LIKE 'background-process-%'".to_string());
            }
            if schema.has_harness_manager_watches {
                where_clauses.push(
                    "NOT EXISTS (SELECT 1 FROM main.harness_manager_watches w WHERE w.job_id = main.scheduled_jobs.id)"
                        .to_string(),
                );
            }
            let sql = format!(
                "SELECT id, {name_expr}, next_fire_at, {prot_expr} \
                 FROM main.scheduled_jobs \
                 WHERE {} \
                 ORDER BY next_fire_at ASC \
                 LIMIT 16",
                where_clauses.join(" AND ")
            );
            let mut stmt = store.conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![&future_now_str], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (id_str, name, next_fire_at, prot) in rows {
                if is_wake_protected(store, &store.conn, &schema, &id_str, Some(&name), prot)? {
                    continue;
                }
                if let Ok(ts) = parse_timestamp(&next_fire_at)
                    && ts > future_now
                {
                    return Ok(Some(ts));
                }
            }
            Ok(None)
        })
        .await?;
    if let Some(ts) = sql_earliest_future {
        earliest_future_resume = Some(match earliest_future_resume {
            Some(prev) => prev.min(ts),
            None => ts,
        });
    }

    let sleep_for = match earliest_future_resume {
        Some(next_ts) => {
            let remaining = (next_ts - Utc::now()).to_std().unwrap_or(Duration::ZERO);
            remaining.clamp(WAKE_RUNNER_MIN_SLEEP, WAKE_RUNNER_MAX_TICK)
        }
        None => WAKE_RUNNER_MAX_TICK,
    };
    Ok(WakeEvalPass {
        sleep_for,
        fired_any: fired_count > 0,
        has_more: fired_count >= WAKE_RUNNER_MAX_FIRED_PER_PASS,
    })
}
