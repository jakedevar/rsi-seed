// #9646: S6/S4c Seed agent child lifecycle handlers (`AgentSpawnChild`, `AgentContinueChild`,
// #9646: and `AgentHalt`) strictly enforced under R2 `seed_controls` and root-only spawn.
// #9646: Zero edits to `rsid-store` and zero schema migrations (`LATEST_SCHEMA_VERSION = 238`).

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use rsi_common::rpc::{INVALID_PARAMS, SeedIssueRef};
use rsi_common::seed_verbs::{
    AGENT_CONTINUE_SELF_FORBIDDEN, AGENT_HALT_INVALID_REQUEST, AGENT_SPAWN_CHILD_LIMIT_EXCEEDED,
    AGENT_SPAWN_IDEMPOTENCY_CONFLICT, AGENT_SPAWN_NOT_ROOT, SEED_SPAWN_MAX_DIRECT_CHILDREN,
    SeedSessionSelector, parse_continue_child_request, parse_halt_request,
    parse_spawn_child_request,
};
use rsi_common::session_token_redaction::redact_session_tokens_exhaustive;
use rsi_common::types::{Project, SessionProvider, SessionStatus, canonical_json_bounded};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use rsid_store::store::manager_actions::OperatorPause;
use rsid_store::store::row_mappers::str_to_session_provider;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_reads::{parse_canonical_uuid, resolve_controlled_target_id, session_not_found};
use crate::daemon::Daemon;
use crate::launch::{
    AgentChildLaunchSpec, checked_directory, launch_child_session, lock,
    refuse_old_harness_directory, require_cli_provider, reserve_resume, resumable,
    start_agent_continued_turn,
};

// #9646: `daemon_settings` key prefix for durable `(caller, idempotency_key)` spawn receipts.
const SEED_AGENT_SPAWN_RECEIPT_PREFIX: &str = "seed_agent_spawn:";
// #9646: `daemon_settings` key prefix recording confirmed provider start for a child session.
const SEED_CHILD_PROVIDER_STARTED_PREFIX: &str = "seed_child_provider_started:";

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

// #9646: Count non-deleted, non-archived direct children (excluding legacy `'Rotated'` and
// #9646: confirmed unstarted pre-provider failed rows that never spawned a provider process)
// #9646: with canonical UUID spellings in SQLite. Started children that exit silently still
// #9646: count via `seed_child_provider_started:` / `turn_metrics` / `claude_session_id` / events.
fn count_active_direct_children(conn: &Connection, parent_id: Uuid) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT id FROM sessions \
         WHERE parent_id = ?1 \
           AND lower(status) NOT IN ('deleted', 'archived', 'rotated') \
           AND NOT ( \
               lower(status) = 'failed' \
               AND claude_session_id IS NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM daemon_settings ds \
                   WHERE ds.key = 'seed_child_provider_started:' || sessions.id \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM turn_metrics tm WHERE tm.session_id = sessions.id \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM conversation_events ce WHERE ce.session_id = sessions.id \
               ) \
           )",
    )?;
    let ids = stmt
        .query_map(params![parent_id.to_string()], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids
        .iter()
        .filter(|id_str| parse_canonical_uuid(id_str).is_some())
        .count())
}

// #9646: Reconcile a `"pending"` spawn receipt against SQLite while `SpawnKeyLockGuard`
// #9646: guarantees no launch for `(caller, key_hash)` is in flight. Returns `true` when
// #9646: the child row exists and is NOT a confirmed unstarted pre-provider failure.
fn pending_child_is_established(conn: &Connection, child_id: Uuid) -> Result<bool> {
    let cid = child_id.to_string();
    let established: bool = conn.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM sessions s \
             WHERE s.id = ?1 \
               AND ( \
                   lower(s.status) != 'failed' \
                   OR s.claude_session_id IS NOT NULL \
                   OR EXISTS ( \
                       SELECT 1 FROM daemon_settings ds \
                       WHERE ds.key = 'seed_child_provider_started:' || s.id \
                   ) \
                   OR EXISTS ( \
                       SELECT 1 FROM turn_metrics tm WHERE tm.session_id = s.id \
                   ) \
                   OR EXISTS ( \
                       SELECT 1 FROM conversation_events ce WHERE ce.session_id = s.id \
                   ) \
               ) \
         )",
        params![&cid],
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
            require_cli_provider(child_provider)?;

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

            Ok(SpawnPreflight::Proceed {
                working_dir,
                project,
                project_id: inherited_project_id,
                provider: child_provider,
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
    require_cli_provider(session.provider)?;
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
