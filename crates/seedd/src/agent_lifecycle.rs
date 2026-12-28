// #9646: S6/S4c Seed agent child lifecycle handlers (`AgentSpawnChild`, `AgentContinueChild`,
// #9646: and `AgentHalt`) strictly enforced under R2 `seed_controls` and root-only spawn.
// #9652: Extended with S6b `AgentSendMessage` and `AgentArchiveChild` under R2 `seed_controls`.
// #9646: Zero edits to `rsid-store` and zero schema migrations (`LATEST_SCHEMA_VERSION = 238`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use chrono::Utc;
use rsi_common::daemon_message::wrap_agent_message;
use rsi_common::rpc::{INVALID_PARAMS, SeedIssueRef};
use rsi_common::seed_policy::SEED_POLICY_FAILURE_METADATA_KEY;
use rsi_common::seed_verbs::{
    AGENT_ARCHIVE_IDEMPOTENCY_CONFLICT, AGENT_ARCHIVE_SELF_DENIED, AGENT_CONTINUE_SELF_FORBIDDEN,
    AGENT_HALT_INVALID_REQUEST, AGENT_SEND_IDEMPOTENCY_CONFLICT, AGENT_SEND_INVALID_REQUEST,
    AGENT_SEND_SELF_DENIED, AGENT_SPAWN_CHILD_LIMIT_EXCEEDED, AGENT_SPAWN_IDEMPOTENCY_CONFLICT,
    AGENT_SPAWN_NOT_ROOT, ParsedSeedAgentArchiveChildRequest, ParsedSeedAgentSendMessageRequest,
    SEED_SPAWN_MAX_DIRECT_CHILDREN, SeedSessionSelector, parse_archive_child_request,
    parse_continue_child_request, parse_halt_request, parse_send_message_request,
    parse_spawn_child_request,
};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{
    Project, SessionKind, SessionProvider, SessionStatus, canonical_json_bounded, is_leaf_kind,
};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::manager_actions::OperatorPause;
use rsid_store::store::row_mappers::{str_to_session_provider, str_to_session_status};
use rsid_store::store::{Store, canonical_timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_reads::{parse_canonical_uuid, resolve_controlled_target_id, session_not_found};
use crate::daemon::Daemon;
use crate::launch::{
    AgentChildLaunchSpec, checked_directory, launch_child_session, lock,
    refuse_old_harness_directory, require_served_provider, reserve_resume, resumable,
    start_agent_continued_turn,
};

// #9646: `daemon_settings` key prefix for durable `(caller, idempotency_key)` spawn receipts.
const SEED_AGENT_SPAWN_RECEIPT_PREFIX: &str = "seed_agent_spawn:";
// #9646: `daemon_settings` key prefix recording confirmed provider start for a child session.
const SEED_CHILD_PROVIDER_STARTED_PREFIX: &str = "seed_child_provider_started:";
// #9652: `daemon_settings` key prefix for durable `(caller, key_hash)` `AgentSendMessage` receipts.
const SEED_AGENT_SEND_MSG_RECEIPT_PREFIX: &str = "seed_agent_send_msg:";
// #9652: `daemon_settings` key prefix for durable `(caller, key_hash)` `AgentArchiveChild` receipts.
const SEED_AGENT_ARCHIVE_CHILD_RECEIPT_PREFIX: &str = "seed_agent_archive_child:";
// #9652: Deterministic `operator_messages.idempotency_key` prefix for S6b agent messages (<= 128 bytes,
// #9652: never starts with `satellite-relay:`, and stores zero bearer plaintext).
const SEED_AGENT_OPMSG_KEY_PREFIX: &str = "seed_agent_msg:";
// #9652: Maximum byte length accepted by `seed.db` `operator_messages` `CHECK(length(content) BETWEEN 1 AND 65536)`.
const OPERATOR_MESSAGE_CONTENT_MAX_BYTES: usize = 65_536;

// #9646: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9646: Lowercase SHA-256 hex digest.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// #9646: Format the `daemon_settings` receipt key `seed_agent_spawn:<caller_id>:<sha256_hex>`.
fn spawn_receipt_key(caller_session_id: Uuid, key_hash: &str) -> String {
    format!("{SEED_AGENT_SPAWN_RECEIPT_PREFIX}{caller_session_id}:{key_hash}")
}

// #9646: Format the `daemon_settings` key marking confirmed provider start for a child session.
pub(crate) fn child_provider_started_key(child_session_id: Uuid) -> String {
    format!("{SEED_CHILD_PROVIDER_STARTED_PREFIX}{child_session_id}")
}

// #9646: Persisted `AgentSpawnChild` two-state (`pending` | `started`) idempotency receipt
// #9646: stored in `daemon_settings`. Missing `state` decodes as legacy `"started"`.
#[derive(Debug, Clone, Deserialize)]
struct SpawnChildReceipt {
    #[serde(default)]
    state: Option<String>,
    fingerprint: String,
    child_session_id: Uuid,
}

// #9646: RAII guard serializing concurrent `AgentSpawnChild` requests for one `(caller, key_hash)`
// #9646: and pruning the weak map entry when the last waiter drops.
struct SpawnKeyLockGuard {
    permit: Option<tokio::sync::OwnedMutexGuard<()>>,
    daemon: Arc<Daemon>,
    key: (Uuid, String),
}

impl SpawnKeyLockGuard {
    async fn acquire(daemon: &Arc<Daemon>, caller_session_id: Uuid, key_hash: String) -> Self {
        let key = (caller_session_id, key_hash);
        let mutex = {
            let mut map = lock(&daemon.child_spawn_key_locks);
            if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.clone(), Arc::downgrade(&created));
                created
            }
        };
        let permit = mutex.lock_owned().await;
        Self {
            permit: Some(permit),
            daemon: Arc::clone(daemon),
            key,
        }
    }
}

impl Drop for SpawnKeyLockGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        let mut map = lock(&self.daemon.child_spawn_key_locks);
        if map
            .get(&self.key)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            map.remove(&self.key);
        }
    }
}

// #9646: RAII per-parent active-spawn reservation guard ensuring concurrent `AgentSpawnChild`
// #9646: bursts across `Sandboxes::allocate` can never exceed `SEED_SPAWN_MAX_DIRECT_CHILDREN`.
pub(crate) struct ChildSpawnSlotGuard {
    daemon: Arc<Daemon>,
    parent_id: Uuid,
    active: bool,
}

impl ChildSpawnSlotGuard {
    fn new(daemon: Arc<Daemon>, parent_id: Uuid) -> Self {
        Self {
            daemon,
            parent_id,
            active: true,
        }
    }

    // #9646: Release the in-memory reservation immediately once the child row is inserted in SQLite.
    pub(crate) fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut map = lock(&self.daemon.child_spawn_inflight);
        if let Some(count) = map.get_mut(&self.parent_id) {
            if *count <= 1 {
                map.remove(&self.parent_id);
            } else {
                *count -= 1;
            }
        }
    }
}

impl Drop for ChildSpawnSlotGuard {
    fn drop(&mut self) {
        self.release();
    }
}

// #9646: Per-parent async lock guard serializing direct-child cap reservation and
// #9646: `(recheck + insert + slot_guard.release)` without blocking `Sandboxes::allocate`,
// #9646: eliminating any transient double-counting window across `sandboxes.insert_session`.
pub(crate) struct ParentCapLockGuard {
    permit: Option<tokio::sync::OwnedMutexGuard<()>>,
    daemon: Arc<Daemon>,
    parent_id: Uuid,
}

impl ParentCapLockGuard {
    pub(crate) async fn acquire(daemon: &Arc<Daemon>, parent_id: Uuid) -> Self {
        let mutex = {
            let mut map = lock(&daemon.child_spawn_cap_locks);
            if let Some(existing) = map.get(&parent_id).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(parent_id, Arc::downgrade(&created));
                created
            }
        };
        let permit = mutex.lock_owned().await;
        Self {
            permit: Some(permit),
            daemon: Arc::clone(daemon),
            parent_id,
        }
    }
}

impl Drop for ParentCapLockGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        let mut map = lock(&self.daemon.child_spawn_cap_locks);
        if map
            .get(&self.parent_id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            map.remove(&self.parent_id);
        }
    }
}

// #9679: SQL for "session `s` has an event that proves its provider started". The daemon's own
// #9679: record of a dropped turn policy is written before any provider, so it never does.
// #9679: `?2` is `policy_failure_path()`.
macro_rules! start_event_exists {
    () => {
        "EXISTS ( \
             SELECT 1 FROM conversation_events ce \
             WHERE ce.session_id = s.id \
               AND CASE WHEN ce.event_type = 'System' AND json_valid(ce.metadata) \
                        THEN json_type(ce.metadata, ?2) IS NULL \
                        ELSE 1 END \
         )"
    };
}

fn policy_failure_path() -> String {
    format!("$.{SEED_POLICY_FAILURE_METADATA_KEY}")
}

// #9652: Count direct children consuming the root session's <=8 started-child cap (excluding
// #9652: `Deleted`, legacy `'Rotated'`, and confirmed unstarted pre-provider failed/archived rows
// #9652: that never spawned a provider process) with canonical UUID spellings in SQLite.
// #9652: Started children archived via `AgentArchiveChild` STILL count (via `seed_child_provider_started:`
// #9652: / `turn_metrics` / `claude_session_id` / events / admitted non-`provider_unavailable`
// #9652: `model_invocations`) so spawn-then-archive loops and failed post-spawn marker writes
// #9652: cannot bypass the cap.
fn count_active_direct_children(conn: &Connection, parent_id: Uuid) -> Result<usize> {
    let mut stmt = conn.prepare(concat!(
        "SELECT s.id FROM sessions s \
         WHERE s.parent_id = ?1 \
           AND lower(s.status) NOT IN ('deleted', 'rotated') \
           AND NOT ( \
               lower(s.status) IN ('failed', 'archived') \
               AND s.claude_session_id IS NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM daemon_settings ds \
                   WHERE ds.key = 'seed_child_provider_started:' || s.id \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM turn_metrics tm WHERE tm.session_id = s.id \
               ) \
               AND NOT ",
        start_event_exists!(),
        " \
               AND NOT EXISTS ( \
                   SELECT 1 FROM model_invocations mi \
                   WHERE mi.session_id = s.id \
                     AND lower(mi.admission_status) = 'admitted' \
                     AND COALESCE(mi.error_class, '') != 'provider_unavailable' \
                     AND lower(mi.status) != 'cancelled' \
               ) \
           )",
    ))?;
    let ids = stmt
        .query_map(
            params![parent_id.to_string(), policy_failure_path()],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids
        .iter()
        .filter(|id_str| parse_canonical_uuid(id_str).is_some())
        .count())
}

// #9652: True iff `child_id` has durable provider-start evidence across any of the 5 signals:
// #9652: `claude_session_id`, `seed_child_provider_started:`, `turn_metrics`,
// #9652: `conversation_events`, or an admitted non-cancelled `model_invocations` row whose
// #9652: `error_class` is not `'provider_unavailable'` (covers post-spawn silent failures even
// #9652: if the post-spawn `daemon_settings` marker write failed).
fn child_has_provider_start_evidence_tx(tx: &Transaction<'_>, child_id: Uuid) -> Result<bool> {
    let cid = child_id.to_string();
    let started: bool = tx.query_row(
        concat!(
            "SELECT EXISTS( \
             SELECT 1 FROM sessions s \
             WHERE s.id = ?1 \
               AND ( \
                   s.claude_session_id IS NOT NULL \
                   OR EXISTS ( \
                       SELECT 1 FROM daemon_settings ds \
                       WHERE ds.key = 'seed_child_provider_started:' || s.id \
                   ) \
                   OR EXISTS ( \
                       SELECT 1 FROM turn_metrics tm WHERE tm.session_id = s.id \
                   ) \
                   OR ",
            start_event_exists!(),
            " \
                   OR EXISTS ( \
                       SELECT 1 FROM model_invocations mi \
                       WHERE mi.session_id = s.id \
                         AND lower(mi.admission_status) = 'admitted' \
                         AND COALESCE(mi.error_class, '') != 'provider_unavailable' \
                         AND lower(mi.status) != 'cancelled' \
                   ) \
               ) \
         )",
        ),
        params![&cid, policy_failure_path()],
        |row| row.get(0),
    )?;
    Ok(started)
}

// #9646: Reconcile a `"pending"` spawn receipt against SQLite while `SpawnKeyLockGuard`
// #9646: guarantees no launch for `(caller, key_hash)` is in flight. Returns `true` when
// #9652: the child row exists and is NOT a confirmed unstarted pre-provider failure (even
// #9652: if that unstarted failed row was subsequently archived via `AgentArchiveChild`,
// #9652: while still recognizing post-spawn silent failures via `model_invocations`).
fn pending_child_is_established(conn: &Connection, child_id: Uuid) -> Result<bool> {
    let cid = child_id.to_string();
    let established: bool = conn.query_row(
        concat!(
            "SELECT EXISTS( \
             SELECT 1 FROM sessions s \
             WHERE s.id = ?1 \
               AND ( \
                   lower(s.status) NOT IN ('failed', 'archived') \
                   OR s.claude_session_id IS NOT NULL \
                   OR EXISTS ( \
                       SELECT 1 FROM daemon_settings ds \
                       WHERE ds.key = 'seed_child_provider_started:' || s.id \
                   ) \
                   OR EXISTS ( \
                       SELECT 1 FROM turn_metrics tm WHERE tm.session_id = s.id \
                   ) \
                   OR ",
            start_event_exists!(),
            " \
                   OR EXISTS ( \
                       SELECT 1 FROM model_invocations mi \
                       WHERE mi.session_id = s.id \
                         AND lower(mi.admission_status) = 'admitted' \
                         AND COALESCE(mi.error_class, '') != 'provider_unavailable' \
                         AND lower(mi.status) != 'cancelled' \
                   ) \
               ) \
         )",
        ),
        params![&cid, policy_failure_path()],
        |row| row.get(0),
    )?;
    Ok(established)
}

// #9646: Re-check the <=8 direct-child cap while already holding `daemon.store.lock()`,
// #9646: accounting for this caller's own reserved in-flight slot (`in_flight - 1`).
pub(crate) fn recheck_child_cap_holding_store(
    daemon: &Daemon,
    store: &Store,
    caller_session_id: Uuid,
) -> Result<()> {
    let existing = count_active_direct_children(&store.conn, caller_session_id)?;
    let inflight = lock(&daemon.child_spawn_inflight);
    let other_inflight = inflight
        .get(&caller_session_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(1);
    if existing.saturating_add(other_inflight) >= SEED_SPAWN_MAX_DIRECT_CHILDREN {
        return Err(structured_refusal(
            AGENT_SPAWN_CHILD_LIMIT_EXCEEDED,
            format!(
                "root session {caller_session_id} reached the {SEED_SPAWN_MAX_DIRECT_CHILDREN}-child limit"
            ),
        ));
    }
    Ok(())
}

// #9646: Re-check the <=8 direct-child cap under `daemon.read` right before sandboxed insert.
pub(crate) async fn recheck_child_cap_before_insert(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
) -> Result<()> {
    let d = Arc::clone(daemon);
    daemon
        .read(move |store| recheck_child_cap_holding_store(&d, store, caller_session_id))
        .await
}

// #9646: Outcome of the atomic pre-allocation validation & reservation phase for `AgentSpawnChild`.
enum SpawnPreflight {
    Replay(Uuid),
    Proceed {
        working_dir: PathBuf,
        project: Option<Project>,
        project_id: Option<Uuid>,
        provider: SessionProvider,
        session_profile: rsi_common::session_profile::SessionProfileId,
        bound_issue: Option<(Uuid, i64)>,
        fingerprint: String,
        slot_guard: ChildSpawnSlotGuard,
        stale_pending_receipt: bool,
    },
}

// #9646: Handle `AgentSpawnChild` — validates synchronously, then runs inside a detached
// #9646: `tokio::spawn` task so a `server.rs` 8s/30s RPC deadline or client disconnect can
// #9646: never cancel an admitted child launch or its `fail_start` cleanup.
pub async fn spawn_child(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_spawn_child_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        spawn_child_inner(&daemon, caller_session_id, caller_invocation_id, req).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent spawn child task failed: {error}")))?
}

// #9646: Detached implementation of `AgentSpawnChild` — root-only leaf child launch with
// #9646: bearer-lifetime-invariant SHA-256 idempotency, atomic <=8 direct-child reservation,
// #9646: current-project `+issue` Reach verification, and exhaustive pre-persistence redaction.
async fn spawn_child_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    req: rsi_common::seed_verbs::ParsedSeedAgentSpawnChildRequest,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    // #9646: Compute one-way SHA-256 `key_hash` from the raw validated `idempotency_key` so
    // #9646: replay lookup stays invariant after the caller's turn-1 bearer retires while never
    // #9646: persisting bearer plaintext in `daemon_settings`.
    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let receipt_key = spawn_receipt_key(caller_session_id, &key_hash);

    // #9646: Exhaustively redact live 64-hex session bearers BEFORE passing query/model/effort
    // #9646: into policy evaluation, `LaunchConfig`, `sessions`, or `conversation_events`.
    let redacted_query = redact_session_tokens_exhaustive(&req.query).into_owned();
    let redacted_model = req
        .model
        .as_deref()
        .map(|s| redact_session_tokens_exhaustive(s).into_owned());
    let redacted_effort = req
        .effort
        .as_deref()
        .map(|s| redact_session_tokens_exhaustive(s).into_owned());

    // #9646: Serialize concurrent spawns sharing `(caller_session_id, key_hash)` outermost
    // #9646: inside this detached task through post-spawn receipt persistence.
    let _key_lock = SpawnKeyLockGuard::acquire(daemon, caller_session_id, key_hash).await;

    // #9646: Hold `REGISTRATIONS.read()` across workspace resolution through child
    // #9646: row + launch provenance commit, matching `launch_session`.
    let registration = crate::projects::REGISTRATIONS.read().await;
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    // #9646: Serialize slot reservation against `(recheck + insert + slot_guard.release)` for
    // #9646: this parent so no transient double-count window exists; dropped before allocation.
    let cap_lock = ParentCapLockGuard::acquire(daemon, caller_session_id).await;

    let d = Arc::clone(daemon);
    let receipt_key_for_read = receipt_key.clone();
    let raw_query_for_fp = req.query;
    let raw_model_for_fp = req.model;
    let raw_effort_for_fp = req.effort;
    let req_kind = req.kind;
    let req_provider = req.provider;
    let req_issue = req.issue;

    let preflight = daemon
        .read(move |store| -> Result<SpawnPreflight> {
            // #9646: Verify caller exists with canonical UUID wiring, is non-deleted, and is root.
            let caller_row: Option<(
                String,
                Option<String>,
                String,
                Option<String>,
                String,
                Option<String>,
            )> = store
                .conn
                .query_row(
                    "SELECT id, parent_id, status, provider, working_dir, project_id \
                     FROM sessions WHERE id = ?1",
                    params![caller_session_id.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                id_str,
                parent_id_str,
                status_str,
                provider_str,
                session_working_dir,
                session_project_id_str,
            )) = caller_row
            else {
                return Err(session_not_found());
            };
            if parse_canonical_uuid(&id_str) != Some(caller_session_id)
                || status_str.eq_ignore_ascii_case("deleted")
            {
                return Err(session_not_found());
            }
            if parent_id_str.is_some() {
                return Err(structured_refusal(
                    AGENT_SPAWN_NOT_ROOT,
                    "only root sessions (parent_id == None) may call AgentSpawnChild",
                ));
            }

            let caller_provider = provider_str
                .as_deref()
                .map(str_to_session_provider)
                .transpose()?
                .unwrap_or(SessionProvider::Claude);
            let child_provider = req_provider.unwrap_or(caller_provider);
            require_served_provider(child_provider)?;

            // #9646: Compute bearer-lifetime-invariant SHA-256 fingerprint over raw validated
            // #9646: fields (one-way digest; never stores plaintext and survives bearer retirement).
            let issue_fp = match req_issue {
                Some(SeedIssueRef::Id(id)) => json!({ "id": id }),
                Some(SeedIssueRef::Number(n)) => json!({ "number": n }),
                None => Value::Null,
            };
            let fingerprint = sha256_hex(
                canonical_json_bounded(&json!({
                    "query": raw_query_for_fp,
                    "kind": format!("{req_kind:?}"),
                    "provider": format!("{child_provider:?}"),
                    "model": raw_model_for_fp,
                    "effort": raw_effort_for_fp,
                    "issue": issue_fp,
                }))
                .map_err(DaemonError::InvalidParam)?
                .as_bytes(),
            );

            // #9646: Durable two-state (`pending` | `started`) replay check BEFORE child cap /
            // #9646: `+issue` / sandbox allocation so exact replays succeed even at 8 children.
            // #9646: Because `SpawnKeyLockGuard` guarantees no in-flight spawn for this key, a
            // #9646: `"pending"` receipt reconciles against SQLite: established children replay,
            // #9646: whereas confirmed unstarted pre-provider failures clear for a fresh retry.
            let existing_receipt: Option<String> = store
                .conn
                .query_row(
                    "SELECT value FROM daemon_settings WHERE key = ?1",
                    params![&receipt_key_for_read],
                    |row| row.get(0),
                )
                .optional()?;
            let mut stale_pending_receipt = false;
            if let Some(raw_receipt) = existing_receipt {
                let parsed: SpawnChildReceipt =
                    serde_json::from_str(&raw_receipt).map_err(|error| {
                        DaemonError::Store(format!("corrupt seed agent spawn receipt: {error}"))
                    })?;
                let established = match parsed.state.as_deref() {
                    None | Some("started") => true,
                    Some("pending") => {
                        pending_child_is_established(&store.conn, parsed.child_session_id)?
                    }
                    Some(other) => {
                        return Err(DaemonError::Store(format!(
                            "corrupt seed agent spawn receipt state: {other}"
                        )));
                    }
                };
                if established {
                    if parsed.fingerprint != fingerprint {
                        return Err(structured_refusal(
                            AGENT_SPAWN_IDEMPOTENCY_CONFLICT,
                            "idempotency_key was already used with different AgentSpawnChild parameters",
                        ));
                    }
                    return Ok(SpawnPreflight::Replay(parsed.child_session_id));
                }
                stale_pending_receipt = true;
            }

            // #9646: Resolve child's `project_id` strictly from caller's current `sessions.project_id`
            // #9646: (consistent with S2 `Reach` after `UpdateSessionProject`). Inherit `working_dir`
            // #9646: from launch provenance only while its `launch_project_id` matches current project.
            let inherited_project_id = session_project_id_str
                .as_deref()
                .and_then(parse_canonical_uuid);
            let raw_working_dir = match store.get_session_launch_provenance(caller_session_id)? {
                Some(prov) if prov.launch_project_id == inherited_project_id => {
                    PathBuf::from(prov.launch_working_dir)
                }
                _ => PathBuf::from(session_working_dir),
            };
            let working_dir = checked_directory(&raw_working_dir)?;
            let mut project = if let Some(pid) = inherited_project_id {
                Some(store.get_project(pid)?.ok_or_else(|| {
                    DaemonError::InvalidParam(format!("project not found: {pid}"))
                })?)
            } else {
                None
            };
            if let Some(path) = project.as_mut().and_then(|p| p.path.as_mut()) {
                *path = checked_directory(path)?;
            }

            // #9646: Enforce `Reach(caller, issue)` BEFORE child cap reservation / sandbox allocation
            // #9646: with uniform `issue_not_found` (`Unreached = missing`, zero `Reach` laundering).
            let bound_issue = if let Some(issue_ref) = req_issue {
                let Some(pid) = inherited_project_id else {
                    return Err(structured_refusal(
                        "agent_issue_requires_project",
                        "`issue` requires caller to belong to a project",
                    ));
                };
                let Some(issue) = crate::agent_issues::resolve_unarchived_issue_in_project(
                    &store.conn,
                    pid,
                    issue_ref,
                )?
                else {
                    return Err(structured_refusal("issue_not_found", "issue not found"));
                };
                if !crate::agent_issues::caller_reaches_issue(
                    &store.conn,
                    caller_session_id,
                    pid,
                    issue.id,
                )? {
                    return Err(structured_refusal("issue_not_found", "issue not found"));
                }
                Some((issue.id, issue.display_number))
            } else {
                None
            };

            // #9646: Atomically reserve one of the caller's 8 direct-child slots under
            // #9646: `ParentCapLockGuard` + `daemon.store.lock()` + `child_spawn_inflight`
            // #9646: BEFORE `Sandboxes::allocate`.
            let existing = count_active_direct_children(&store.conn, caller_session_id)?;
            let slot_guard = {
                let mut inflight = lock(&d.child_spawn_inflight);
                let active = *inflight.get(&caller_session_id).unwrap_or(&0);
                if existing.saturating_add(active) >= SEED_SPAWN_MAX_DIRECT_CHILDREN {
                    return Err(structured_refusal(
                        AGENT_SPAWN_CHILD_LIMIT_EXCEEDED,
                        format!(
                            "root session {caller_session_id} already has {existing} active direct children and {active} in-flight spawns (limit {SEED_SPAWN_MAX_DIRECT_CHILDREN})"
                        ),
                    ));
                }
                *inflight.entry(caller_session_id).or_insert(0) += 1;
                ChildSpawnSlotGuard::new(Arc::clone(&d), caller_session_id)
            };

            let caller_profile =
                crate::launch::read_session_profile(&store.conn, caller_session_id, caller_provider)?;
            let child_profile = rsi_common::session_profile::resolve_profile(
                child_provider,
                Some(caller_profile.as_str()),
            )
            .unwrap_or_else(|_| rsi_common::session_profile::default_profile_for(child_provider));

            Ok(SpawnPreflight::Proceed {
                working_dir,
                project,
                project_id: inherited_project_id,
                provider: child_provider,
                session_profile: child_profile,
                bound_issue,
                fingerprint,
                slot_guard,
                stale_pending_receipt,
            })
        })
        .await?;
    drop(cap_lock);

    match preflight {
        SpawnPreflight::Replay(child_session_id) => Ok(json!({
            "session_id": child_session_id,
            "deduplicated": true,
        })),
        SpawnPreflight::Proceed {
            working_dir,
            project,
            project_id,
            provider,
            session_profile,
            bound_issue,
            fingerprint,
            slot_guard,
            stale_pending_receipt,
        } => {
            // #9646: Clear any reconciled stale `"pending"` receipt from an unstarted prior crash
            // #9646: before launching the replacement child (still serialized by `_key_lock`).
            if stale_pending_receipt {
                let stale_key = receipt_key.clone();
                daemon
                    .write(move |store| {
                        store.conn.execute(
                            "DELETE FROM daemon_settings WHERE key = ?1",
                            params![stale_key],
                        )?;
                        Ok(())
                    })
                    .await?;
            }
            let child_session_id = launch_child_session(
                daemon,
                AgentChildLaunchSpec {
                    caller_session_id,
                    caller_invocation_id,
                    working_dir,
                    project,
                    project_id,
                    provider,
                    kind: req.kind,
                    query: redacted_query,
                    model: redacted_model,
                    effort: redacted_effort,
                    session_profile,
                    bound_issue,
                    receipt_key,
                    receipt_fingerprint: fingerprint,
                },
                registration,
                slot_guard,
            )
            .await?;
            Ok(json!({
                "session_id": child_session_id,
                "deduplicated": false,
            }))
        }
    }
}

// #9646: Handle `AgentContinueChild` — validates synchronously, then runs inside a detached
// #9646: `tokio::spawn` task so a `server.rs` 8s/30s RPC deadline or client disconnect can
// #9646: never cancel an admitted continuation or its `fail_start` cleanup.
pub async fn continue_child(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_continue_child_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move { continue_child_inner(&daemon, caller_session_id, req).await })
        .await
        .map_err(|error| {
            DaemonError::Process(format!("agent continue child task failed: {error}"))
        })?
}

// #9646: Detached implementation of `AgentContinueChild` under R2 `seed_controls` (`target != caller`),
// #9646: exhaustive pre-persistence bearer redaction, and race-free `OperatorPause` preservation.
async fn continue_child_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    req: rsi_common::seed_verbs::ParsedSeedAgentContinueChildRequest,
) -> Result<Value> {
    let redacted_query = redact_session_tokens_exhaustive(&req.query).into_owned();

    // #9646: Resolve target strictly inside caller's non-deleted `seed_controls` cohort via
    // #9646: lightweight SQL BEFORE decoding any full `Session` row (`Unreached = missing`).
    let selector = req.session_id.clone();
    let (target_id, _) = daemon
        .read(move |store| {
            resolve_controlled_target_id(&store.conn, caller_session_id, Some(&selector))
        })
        .await?;

    if target_id == caller_session_id {
        return Err(structured_refusal(
            AGENT_CONTINUE_SELF_FORBIDDEN,
            "AgentContinueChild cannot continue the caller's own session",
        ));
    }

    let spawns = daemon.sandboxes.hold_spawns().await;
    // #9646: Re-verify caller still controls non-deleted `target_id` under `hold_spawns`.
    daemon
        .read(move |store| {
            resolve_controlled_target_id(
                &store.conn,
                caller_session_id,
                Some(&SeedSessionSelector::Full(target_id)),
            )
            .map(|_| ())
        })
        .await?;

    let resume = reserve_resume(daemon, target_id)
        .await
        .map_err(|error| match error {
            DaemonError::SessionNotFound(_) => session_not_found(),
            other => other,
        })?;
    let session = &resume.session;
    match session.status {
        SessionStatus::Deleted => return Err(session_not_found()),
        SessionStatus::Archived => {
            return Err(structured_refusal(
                "continuation_target_archived",
                format!("session {target_id} is archived"),
            ));
        }
        status if resumable(status) => {}
        other => {
            return Err(structured_refusal(
                "session_turn_active",
                format!("session {target_id} is {other:?}; only a settled child can be continued"),
            ));
        }
    }
    if resume.pause != OperatorPause::None {
        return Err(structured_refusal(
            "operator_paused",
            format!("session {target_id} is paused by operator"),
        ));
    }
    require_served_provider(session.provider)?;
    let Some(native_session) = session.claude_session_id.clone() else {
        return Err(structured_refusal(
            "continue_without_provider_session",
            format!("session {target_id} recorded no provider session to resume"),
        ));
    };
    refuse_old_harness_directory(&session.working_dir)?;
    resume.reservation.validated();
    drop(spawns);

    let invocation_id =
        start_agent_continued_turn(daemon, resume, native_session, redacted_query).await?;
    Ok(json!({
        "session_id": target_id,
        "invocation_id": invocation_id,
    }))
}

// #9646: Handle `AgentHalt` under R2 `seed_controls` (child halt or explicit `self_halt`),
// #9646: leaving `OperatorPause` untouched, withdrawing armed unprotected wakes, revoking
// #9646: target's live token before SIGINT, and returning immediately on self-halt.
pub async fn halt(daemon: &Arc<Daemon>, caller_session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_halt_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let selector = req.session_id.clone();
    let self_halt_flag = req.self_halt;

    let target_id = daemon
        .read(move |store| -> Result<Uuid> {
            let (resolved, _) =
                resolve_controlled_target_id(&store.conn, caller_session_id, selector.as_ref())?;
            if self_halt_flag == Some(true) && resolved != caller_session_id {
                return Err(structured_refusal(
                    AGENT_HALT_INVALID_REQUEST,
                    "`self_halt: true` conflicts with a non-self `session_id`",
                ));
            }
            if self_halt_flag == Some(false) && resolved == caller_session_id {
                return Err(structured_refusal(
                    AGENT_HALT_INVALID_REQUEST,
                    "`self_halt: false` conflicts with the caller's own `session_id`",
                ));
            }
            Ok(resolved)
        })
        .await?;

    let is_self_halt = target_id == caller_session_id;
    crate::lifecycle::agent_halt_session(daemon, target_id, is_self_halt).await?;
    Ok(json!({
        "halted": true,
        "session_id": target_id,
    }))
}

// #9652: Persisted `AgentSendMessage` receipt stored in `daemon_settings` (hashes only, zero plaintext).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SendMessageReceipt {
    digest: String,
    message_id: Uuid,
    session_id: Uuid,
    state: String,
}

// #9652: Persisted `AgentArchiveChild` receipt stored in `daemon_settings` (hashes only, zero plaintext).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveChildReceipt {
    digest: String,
    session_id: Uuid,
    prior_status: String,
    already_archived: bool,
}

// #9652: Format `daemon_settings` receipt key `seed_agent_send_msg:<caller_id>:<key_hash>`.
fn send_message_receipt_key(caller_session_id: Uuid, key_hash: &str) -> String {
    format!("{SEED_AGENT_SEND_MSG_RECEIPT_PREFIX}{caller_session_id}:{key_hash}")
}

// #9652: Format `daemon_settings` receipt key `seed_agent_archive_child:<caller_id>:<key_hash>`.
fn archive_child_receipt_key(caller_session_id: Uuid, key_hash: &str) -> String {
    format!("{SEED_AGENT_ARCHIVE_CHILD_RECEIPT_PREFIX}{caller_session_id}:{key_hash}")
}

// #9652: Format deterministic `operator_messages.idempotency_key` (`<= 128` bytes, zero bearer plaintext).
fn agent_operator_message_key(caller_session_id: Uuid, key_hash: &str) -> String {
    format!(
        "{SEED_AGENT_OPMSG_KEY_PREFIX}{caller_session_id}:{}",
        &key_hash[..32]
    )
}

// #9652: Re-verify at the SQLite `IMMEDIATE` transaction boundary that `(session_id, invocation_id)`
// #9652: is still active in `TokenRegistry` AND the caller's `sessions` row is still `Running`
// #9652: for this invocation (`-32602` with zero DB mutation if revoked while waiting on locks).
fn verify_live_agent_invocation_tx(
    tokens: &crate::tokens::TokenRegistry,
    tx: &Transaction<'_>,
    session_id: Uuid,
    invocation_id: Uuid,
) -> Result<()> {
    if !tokens.is_invocation_active(session_id, invocation_id) {
        return Err(structured_refusal(
            "agent_verb_unknown_session_token",
            "session token was revoked before write transaction began",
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

// #9652: True iff `manager_operator_pause:<target_id>` is active (`Hard`, `Soft`, `"answer_hold"`, etc.).
fn is_target_operator_paused_tx(tx: &Transaction<'_>, target_id: Uuid) -> Result<bool> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![format!("manager_operator_pause:{target_id}")],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.is_some_and(|v| v != "false"))
}

// #9652: True iff `target_id` has any pending (`queued`, `dispatching`, `effect_possible`, `uncertain`)
// #9652: row in `operator_messages` that would be orphaned by archiving.
fn target_has_pending_mail_tx(tx: &Transaction<'_>, target_id: Uuid) -> Result<bool> {
    let pending: bool = tx.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM operator_messages \
             WHERE session_id = ?1 \
               AND state IN ('queued', 'dispatching', 'effect_possible', 'uncertain') \
         )",
        params![target_id.to_string()],
        |row| row.get(0),
    )?;
    Ok(pending)
}

// #9652: Cycle-safe BFS over `sessions.parent_id` returning `true` iff any non-deleted
// #9652: descendant of `target_id` is not `Archived` (or legacy `'Rotated'`).
fn target_has_unarchived_descendant_tx(tx: &Transaction<'_>, target_id: Uuid) -> Result<bool> {
    let mut seen = HashSet::from([target_id]);
    let mut frontier = vec![target_id];
    let mut stmt = tx.prepare("SELECT id, status FROM sessions WHERE parent_id = ?1")?;
    while let Some(parent) = frontier.pop() {
        let rows = stmt
            .query_map(params![parent.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (child_id_str, status_str) in rows {
            if !status_str.eq_ignore_ascii_case("deleted")
                && !status_str.eq_ignore_ascii_case("archived")
                && !status_str.eq_ignore_ascii_case("rotated")
            {
                return Ok(true);
            }
            if let Some(child_id) = parse_canonical_uuid(&child_id_str)
                && seen.insert(child_id)
            {
                frontier.push(child_id);
            }
        }
    }
    Ok(false)
}

// #9652: Exhaustively scrub live session tokens from an outbound JSON response object.
fn scrub_response_json(value: Value) -> Value {
    redact_session_tokens_in_json_exhaustive(&value).unwrap_or(value)
}

// #9652: Handle `AgentSendMessage` — validates synchronously, then runs inside a detached
// #9652: `tokio::spawn` task so `server.rs` 8s/30s deadlines cannot cancel mid-flight commit
// #9652: or `notify_operator_messages()`.
pub async fn send_message(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_send_message_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        send_message_inner(&daemon, caller_session_id, caller_invocation_id, req).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent send message task failed: {error}")))?
}

// #9652: Detached implementation of `AgentSendMessage` under R2 `seed_controls` (`target != caller`),
// #9652: `IMMEDIATE` tx-boundary token + caller-Running recheck, raw-input SHA-256 idempotency,
// #9652: pre-persistence live-bearer redaction, and `resume_idle: false` (`OperatorPause` untouched).
async fn send_message_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    req: ParsedSeedAgentSendMessageRequest,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    // #9652: One-way SHA-256 key hash over raw `idempotency_key` (bearer-lifetime invariant, zero plaintext).
    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let receipt_key = send_message_receipt_key(caller_session_id, &key_hash);
    let store_idem_key = agent_operator_message_key(caller_session_id, &key_hash);

    // #9652: Acquire `hold_spawns` before `daemon.store.lock()` (same lock order as `lifecycle.rs`).
    let spawns = daemon.sandboxes.hold_spawns().await;
    let (response, wake_dispatcher) = {
        let store = daemon.store.lock().await;
        tokio::task::block_in_place(|| -> Result<(Value, bool)> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;

            // #9652: Re-verify live token + caller `Running` inside `IMMEDIATE` tx before any write.
            verify_live_agent_invocation_tx(
                &daemon.tokens,
                &tx,
                caller_session_id,
                caller_invocation_id,
            )?;

            // #9652: Authorize target strictly inside caller's non-deleted `seed_controls` cohort.
            let (target_id, _) =
                resolve_controlled_target_id(&tx, caller_session_id, Some(&req.session_id))?;
            if target_id == caller_session_id {
                return Err(structured_refusal(
                    AGENT_SEND_SELF_DENIED,
                    "AgentSendMessage cannot send a message to the caller's own session",
                ));
            }

            // #9652: Raw-input SHA-256 digest over `(caller_id, target_id, raw_message)` survives
            // #9652: turn-token retirement while never persisting raw message or bearer plaintext.
            let digest = sha256_hex(
                canonical_json_bounded(&json!({
                    "caller_session_id": caller_session_id,
                    "target_session_id": target_id,
                    "message": req.message,
                }))
                .map_err(DaemonError::InvalidParam)?
                .as_bytes(),
            );

            // #9652: Durable replay / conflict check AFTER `seed_controls` authorization.
            let existing_receipt: Option<String> = tx
                .query_row(
                    "SELECT value FROM daemon_settings WHERE key = ?1",
                    params![&receipt_key],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw_receipt) = existing_receipt {
                let parsed: SendMessageReceipt =
                    serde_json::from_str(&raw_receipt).map_err(|error| {
                        DaemonError::Store(format!("corrupt seed agent send receipt: {error}"))
                    })?;
                if parsed.digest != digest {
                    return Err(structured_refusal(
                        AGENT_SEND_IDEMPOTENCY_CONFLICT,
                        "idempotency_key was already used with different AgentSendMessage parameters",
                    ));
                }
                let live_state: String = tx
                    .query_row(
                        "SELECT state FROM operator_messages WHERE id = ?1",
                        params![parsed.message_id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(parsed.state);
                tx.commit()?;
                return Ok((
                    json!({
                        "message_id": parsed.message_id,
                        "session_id": parsed.session_id,
                        "state": live_state,
                        "deduplicated": true,
                    }),
                    false,
                ));
            }

            // #9652: Inspect controlled target's status, leaf kind, provider, and provider session id.
            let target_row: Option<(String, String, Option<String>, Option<String>, String)> = tx
                .query_row(
                    "SELECT status, session_kind, provider, claude_session_id, working_dir \
                     FROM sessions WHERE id = ?1",
                    params![target_id.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((status_str, kind_str, provider_str, claude_session_id, working_dir)) =
                target_row
            else {
                return Err(session_not_found());
            };
            let status = str_to_session_status(&status_str)?;
            let kind: SessionKind = serde_json::from_value(Value::String(kind_str))?;
            let provider = provider_str
                .as_deref()
                .map(str_to_session_provider)
                .transpose()?
                .unwrap_or(SessionProvider::Claude);

            match status {
                SessionStatus::Deleted => return Err(session_not_found()),
                SessionStatus::Archived => {
                    return Err(structured_refusal(
                        "session_cannot_accept_messages",
                        format!("session {target_id} is Archived"),
                    ));
                }
                _ => {}
            }
            if !is_leaf_kind(kind) {
                return Err(structured_refusal(
                    "session_cannot_accept_messages",
                    format!("session {target_id} is not a leaf session"),
                ));
            }
            require_served_provider(provider)?;

            // #9652: Never lift, mutate, or queue behind an active `OperatorPause` (`Hard`/`Soft`/`answer_hold`).
            if is_target_operator_paused_tx(&tx, target_id)? {
                return Err(structured_refusal(
                    "target_operator_paused",
                    format!("session {target_id} is paused by operator"),
                ));
            }
            // #9652: Never queue hidden turns behind a human approval gate (`WaitingApproval`).
            if status == SessionStatus::WaitingApproval {
                return Err(structured_refusal(
                    "target_waiting_approval",
                    format!("session {target_id} is waiting for operator approval"),
                ));
            }

            let is_live = daemon.turns.is_live(target_id)
                || crate::recovery::preserved(daemon, target_id).is_some();
            let terminal = matches!(
                status,
                SessionStatus::Completed | SessionStatus::Interrupted | SessionStatus::Failed
            );
            let active = matches!(status, SessionStatus::Starting | SessionStatus::Running);
            if !terminal && !active {
                return Err(structured_refusal(
                    "session_cannot_accept_messages",
                    format!("session {target_id} is {status:?}"),
                ));
            }
            if terminal && claude_session_id.is_none() {
                return Err(structured_refusal(
                    "continue_without_provider_session",
                    format!("session {target_id} recorded no provider session to resume"),
                ));
            }
            refuse_old_harness_directory(Path::new(&working_dir))?;

            // #9652: Exhaustively redact live session bearers inside the tx, wrap in the
            // #9652: non-operator agent-message envelope (neutralizing forged closing tags and
            // #9652: classifying the row as non-operator mail in `operator_messages.rs`), verify
            // #9652: the 65,536-byte SQLite `CHECK` limit, and persist with `resume_idle: false`.
            let redacted_message = redact_session_tokens_exhaustive(&req.message).into_owned();
            let message_id = Uuid::new_v5(
                &caller_session_id,
                format!("seed-agent-msg:{target_id}:{key_hash}").as_bytes(),
            );
            let wrapped_content =
                wrap_agent_message(message_id, caller_session_id, &redacted_message);
            if wrapped_content.len() > OPERATOR_MESSAGE_CONTENT_MAX_BYTES {
                return Err(structured_refusal(
                    AGENT_SEND_INVALID_REQUEST,
                    format!(
                        "`message` exceeds the {OPERATOR_MESSAGE_CONTENT_MAX_BYTES}-byte wrapped envelope limit"
                    ),
                ));
            }
            let now = canonical_timestamp(Utc::now());
            tx.execute(
                "INSERT INTO operator_messages \
                 (id, session_id, idempotency_key, content, original_content, state, created_at, updated_at, original_session_id) \
                 VALUES (?1, ?2, ?3, ?4, ?4, 'queued', ?5, ?5, ?2)",
                params![
                    message_id.to_string(),
                    target_id.to_string(),
                    &store_idem_key,
                    &wrapped_content,
                    &now,
                ],
            )?;

            let receipt = SendMessageReceipt {
                digest,
                message_id,
                session_id: target_id,
                state: "queued".to_string(),
            };
            let receipt_json = serde_json::to_string(&receipt)?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![&receipt_key, &receipt_json, &now],
            )?;

            tx.commit()?;
            Ok((
                json!({
                    "message_id": message_id,
                    "session_id": target_id,
                    "state": "queued",
                    "deduplicated": false,
                }),
                terminal && !is_live,
            ))
        })?
    };
    drop(spawns);
    if wake_dispatcher {
        daemon.notify_operator_messages();
    }
    Ok(scrub_response_json(response))
}

// #9652: Handle `AgentArchiveChild` — validates synchronously, then runs inside a detached
// #9652: `tokio::spawn` task so `server.rs` 8s/30s deadlines cannot cancel mid-flight archiving.
pub async fn archive_child(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_archive_child_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        archive_child_inner(&daemon, caller_session_id, caller_invocation_id, req).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent archive child task failed: {error}")))?
}

// #9652: Detached implementation of `AgentArchiveChild` under R2 `seed_controls` (`target != caller`),
// #9652: `IMMEDIATE` tx-boundary token + caller-Running recheck, raw-input SHA-256 idempotency,
// #9652: pause/settled/pending-mail/active-descendant safety gates, and preserved spawn-cap accounting.
async fn archive_child_inner(
    daemon: &Arc<Daemon>,
    caller_session_id: Uuid,
    caller_invocation_id: Uuid,
    req: ParsedSeedAgentArchiveChildRequest,
) -> Result<Value> {
    if daemon.shutdown.is_cancelled() {
        return Err(structured_refusal(
            "daemon_stopping",
            "this daemon is stopping",
        ));
    }

    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let receipt_key = archive_child_receipt_key(caller_session_id, &key_hash);

    // #9652: Hold `spawns` before `daemon.store.lock()` so no concurrent turn starts while archiving.
    let spawns = daemon.sandboxes.hold_spawns().await;
    let response = {
        let store = daemon.store.lock().await;
        tokio::task::block_in_place(|| -> Result<(Value, bool)> {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;

            // #9652: Re-verify live token + caller `Running` inside `IMMEDIATE` tx before any write.
            verify_live_agent_invocation_tx(
                &daemon.tokens,
                &tx,
                caller_session_id,
                caller_invocation_id,
            )?;

            // #9652: Authorize target strictly inside caller's non-deleted `seed_controls` cohort.
            let (target_id, _) =
                resolve_controlled_target_id(&tx, caller_session_id, Some(&req.session_id))?;
            if target_id == caller_session_id {
                return Err(structured_refusal(
                    AGENT_ARCHIVE_SELF_DENIED,
                    "AgentArchiveChild cannot archive the caller's own session",
                ));
            }

            let digest = sha256_hex(
                canonical_json_bounded(&json!({
                    "caller_session_id": caller_session_id,
                    "target_session_id": target_id,
                }))
                .map_err(DaemonError::InvalidParam)?
                .as_bytes(),
            );

            // #9652: Durable replay / conflict check AFTER `seed_controls` authorization.
            let existing_receipt: Option<String> = tx
                .query_row(
                    "SELECT value FROM daemon_settings WHERE key = ?1",
                    params![&receipt_key],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw_receipt) = existing_receipt {
                let parsed: ArchiveChildReceipt =
                    serde_json::from_str(&raw_receipt).map_err(|error| {
                        DaemonError::Store(format!("corrupt seed agent archive receipt: {error}"))
                    })?;
                if parsed.digest != digest {
                    return Err(structured_refusal(
                        AGENT_ARCHIVE_IDEMPOTENCY_CONFLICT,
                        "idempotency_key was already used with a different AgentArchiveChild target",
                    ));
                }
                tx.commit()?;
                return Ok((
                    json!({
                        "session_id": parsed.session_id,
                        "status": "Archived",
                        "prior_status": parsed.prior_status,
                        "already_archived": parsed.already_archived,
                        "deduplicated": true,
                    }),
                    false,
                ));
            }

            let target_row: Option<(String, String)> = tx
                .query_row(
                    "SELECT status, session_kind FROM sessions WHERE id = ?1",
                    params![target_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((status_str, kind_str)) = target_row else {
                return Err(session_not_found());
            };
            let status = str_to_session_status(&status_str)?;
            let kind: SessionKind = serde_json::from_value(Value::String(kind_str))?;

            if status == SessionStatus::Deleted {
                return Err(session_not_found());
            }
            if !is_leaf_kind(kind) {
                return Err(structured_refusal(
                    "child_not_leaf",
                    format!("session {target_id} is not a leaf session"),
                ));
            }

            // #9652: Safety gate 1 — never archive an operator-paused session.
            if is_target_operator_paused_tx(&tx, target_id)? {
                return Err(structured_refusal(
                    "target_operator_paused",
                    format!("session {target_id} is paused by operator"),
                ));
            }

            // #9652: Safety gate 2 — target must be settled (not live, not recovery-preserved,
            // #9652: no active `model_invocations`, and terminal or already `Archived`).
            let active_inv: bool = tx.query_row(
                "SELECT EXISTS( \
                     SELECT 1 FROM model_invocations \
                     WHERE session_id = ?1 AND status IN ('running', 'cancellation_requested') \
                 )",
                params![target_id.to_string()],
                |row| row.get(0),
            )?;
            let settled_status = matches!(
                status,
                SessionStatus::Completed
                    | SessionStatus::Failed
                    | SessionStatus::Interrupted
                    | SessionStatus::Archived
            );
            if daemon.turns.is_live(target_id)
                || crate::recovery::preserved(daemon, target_id).is_some()
                || active_inv
                || !settled_status
            {
                return Err(structured_refusal(
                    "child_not_settled",
                    format!("session {target_id} is not settled ({status:?})"),
                ));
            }

            // #9652: Safety gate 3 — never orphan queued, in-flight, or uncertain mail.
            if target_has_pending_mail_tx(&tx, target_id)? {
                return Err(structured_refusal(
                    "child_has_pending_mail",
                    format!("session {target_id} has pending queued or uncertain mail"),
                ));
            }

            // #9652: Safety gate 4 — require bottom-up archiving (zero unarchived non-deleted descendants).
            if target_has_unarchived_descendant_tx(&tx, target_id)? {
                return Err(structured_refusal(
                    "child_has_active_descendants",
                    format!(
                        "session {target_id} has unarchived descendants; archive descendants first"
                    ),
                ));
            }

            // #9664: Safety gate 5 (jobs) — refuse archiving a child while it still owns any
            // #9664: `state = 'running'` row in `main.agent_jobs` (`child_not_settled`).
            if crate::agent_jobs::session_has_running_jobs_tx(&tx, target_id)? {
                return Err(structured_refusal(
                    "child_not_settled",
                    format!(
                        "session {target_id} still owns a running background job; wait for or cancel it before archiving"
                    ),
                ));
            }

            // #9664: Safety gate 5 (wakes) — refuse archiving a child that still holds ANY enabled
            // #9664: unprotected wake (`resume`, `on_terminal`, `when`) OR enabled internal
            // #9664: `background-process-<job_id>` `on_finish` wake until it fires or cancels
            // #9664: (queued/dispatching `seed_wake_fire:*` mail is also blocked by Safety gate 3).
            if crate::agent_wakes::target_has_enabled_unprotected_wake_tx(&store, &tx, target_id)? {
                return Err(structured_refusal(
                    "child_has_active_wake",
                    format!(
                        "session {target_id} still has an enabled wake; cancel or wait for it to fire before archiving"
                    ),
                ));
            }

            let now = canonical_timestamp(Utc::now());
            let (prior_status, already_archived) = if status == SessionStatus::Archived {
                // #9652: Clean idempotent behavior on a fresh key when child is already `Archived`.
                ("Archived".to_string(), true)
            } else {
                // #9652: Transition strictly `status = 'Archived'` + `updated_at`, preserving
                // #9652: `sessions.parent_id` and `seed_child_provider_started:<target_id>` so
                // #9652: `AgentSpawnChild`'s <=8 started-child cap cannot be bypassed.
                let changed = tx.execute(
                    "UPDATE sessions SET status = 'Archived', updated_at = ?1 \
                     WHERE id = ?2 AND status IN ('Completed', 'Failed', 'Interrupted')",
                    params![&now, target_id.to_string()],
                )?;
                if changed != 1 {
                    return Err(structured_refusal(
                        "child_not_settled",
                        format!("session {target_id} changed state before archive committed"),
                    ));
                }
                // #9652: Whenever pre-archive status is `Completed` / `Interrupted` OR the child
                // #9652: has durable provider-start evidence (including post-spawn silent `Failed`
                // #9652: rows whose initial marker write failed, proven via `model_invocations`),
                // #9652: atomically stamp `seed_child_provider_started:<target_id> = "1"` so
                // #9652: archiving never releases its <=8 started-child slot. Genuine unstarted
                // #9652: pre-provider `Failed` rows remain unmarked and retryable on `"pending"`.
                if matches!(
                    status,
                    SessionStatus::Completed | SessionStatus::Interrupted
                ) || child_has_provider_start_evidence_tx(&tx, target_id)?
                {
                    let started_key = child_provider_started_key(target_id);
                    tx.execute(
                        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, '1', ?2) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        params![&started_key, &now],
                    )?;
                }
                (format!("{status:?}"), false)
            };

            let receipt = ArchiveChildReceipt {
                digest,
                session_id: target_id,
                prior_status: prior_status.clone(),
                already_archived,
            };
            let receipt_json = serde_json::to_string(&receipt)?;
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![&receipt_key, &receipt_json, &now],
            )?;

            tx.commit()?;
            Ok((
                json!({
                    "session_id": target_id,
                    "status": "Archived",
                    "prior_status": prior_status,
                    "already_archived": already_archived,
                    "deduplicated": false,
                }),
                !already_archived,
            ))
        })?
    };
    drop(spawns);
    // #9661: I4 — Notify the Seed wakes runner after archiving a child so dependent watches evaluate promptly.
    if response.1 {
        daemon.notify_operator_messages();
    }
    Ok(scrub_response_json(response.0))
}
