// #9639: Seed S2 agent Issue authority (`Reach` / `CreatorReach`), `daemon_settings` bindings,
// #9639: durable idempotency receipts, and direct SQLite handlers for
// #9639: `Agent{GetIssue,ListIssues,CreateIssue,UpdateIssue,UpdateIssueStatus}`.
// #9639: Zero edits to `rsid-store` and zero schema migrations (`LATEST_SCHEMA_VERSION = 238`).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rsi_common::rpc::{INVALID_PARAMS, SeedIssueRef};
use rsi_common::seed_verbs::{
    AGENT_ISSUE_INVALID_REQUEST, format_seed_issue_list_cursor, parse_create_issue_request,
    parse_get_issue_request, parse_list_issues_request, parse_update_issue_request,
    parse_update_issue_status_request,
};
use rsi_common::session_token_redaction::redact_session_tokens_exhaustive;
use rsi_common::types::{
    AgentGetIssueResultV1, AgentIssueDependencyRefV1, ISSUE_HANDOFF_MAX_BYTES_V1,
    ISSUE_HANDOFF_PAGE_V1, Issue, IssueContentPatchV1, IssueCreateSemanticV1,
    IssueEventOperationV1, IssueSemanticOperationV1, IssueSemanticRequestV1, IssueStatus,
    IssueStatusTransitionErrorV1, canonical_json_bounded, validate_agent_issue_status_transition,
};
use rsid_core::error::{DaemonError, Result};
use rsid_store::bus::BoardCommit;
use rsid_store::store::row_mappers::{IssueRow, map_issue_row};
use rsid_store::store::{Store, canonical_timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_controls::{MAX_CONTROL_DEPTH, seed_controls};
use crate::daemon::Daemon;

// #9639: Key prefix in `daemon_settings` storing per-session bound Issue UUIDs.
pub const SEED_ISSUE_BINDING_PREFIX: &str = "seed_issue_binding:";

// #9639: Key prefix in `daemon_settings` storing durable per-session agent Issue op receipts.
const SEED_AGENT_ISSUE_OP_PREFIX: &str = "seed_agent_issue_op:";

// #9639: Maximum reachable dependency refs returned per direction in `AgentGetIssue`.
const AGENT_ISSUE_DEP_LIMIT: usize = 64;

// #9639: Canonical column order matching `rsid_store::store::row_mappers::map_issue_row`.
const ISSUE_COLUMNS: &str = "id, project_id, display_number, title, body, status, priority, \
    labels, created_by_session_id, assignee, idea_id, source_event_id, source_finding_ref, \
    created_at, updated_at, closed_at, row_version, archived_at";

// #9639: Format the `daemon_settings` binding key for one session.
#[must_use]
pub fn issue_binding_key(session_id: Uuid) -> String {
    format!("{SEED_ISSUE_BINDING_PREFIX}{session_id}")
}

// #9639: Format the `daemon_settings` idempotency receipt key for one `(session, op, key)`.
fn op_receipt_key(session_id: Uuid, op: &str, key: &str) -> String {
    format!("{SEED_AGENT_ISSUE_OP_PREFIX}{session_id}:{op}:{key}")
}

// #9639: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9639: Uniform refusal when an Issue is missing, archived, foreign, or unreached.
fn issue_not_found() -> DaemonError {
    structured_refusal("issue_not_found", "issue not found")
}

// #9639: Structured CAS refusal when `expected_row_version` does not match the current row.
fn stale_row_version(expected: i64, actual: i64) -> DaemonError {
    let detail = format!("expected row_version {expected}, actual {actual}");
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("stale_row_version: {detail}"),
        data: json!({
            "code": "stale_row_version",
            "expected_row_version": expected,
            "actual_row_version": actual,
            "detail": detail,
        }),
    }
}

// #9639: SHA-256 lowercase hex digest.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// #9639: Canonical SHA-256 payload digest for durable idempotency conflict detection.
fn payload_digest(payload: &Value) -> Result<String> {
    let canonical = canonical_json_bounded(payload).map_err(DaemonError::InvalidParam)?;
    Ok(format!("sha256:{}", sha256_hex(canonical.as_bytes())))
}

// #9639: Derive a bounded (<= 128 byte), collision-free SQLite idempotency key that never
// #9639: matches reserved daemon intake-evidence key prefixes.
fn scoped_sqlite_idempotency_key(op: &str, key: &str) -> String {
    let direct = format!("seed:{op}:{key}");
    if direct.len() <= 128 {
        return direct;
    }
    format!("seedh:{op}:{}", sha256_hex(key.as_bytes()))
}

// #9639: Exhaustively redact any live daemon-minted session bearer tokens (including inside
// #9639: >80-char lowercase hex runs) from bounded agent-supplied Issue text.
fn redact(text: &str) -> String {
    redact_session_tokens_exhaustive(text).into_owned()
}

// #9639: Redact live session tokens from an optional string.
fn redact_opt(text: Option<&str>) -> Option<String> {
    text.map(redact)
}

// #9639: Redact live session tokens from a list of labels.
fn redact_labels(labels: &[String]) -> Vec<String> {
    labels.iter().map(|label| redact(label)).collect()
}

// #9639: Refuse an `idempotency_key` carrying a live session bearer (scanning exhaustively
// #9639: across long hex runs) so keys never persist tokens.
fn reject_live_token_in_key(key: &str) -> Result<()> {
    if matches!(
        redact_session_tokens_exhaustive(key),
        std::borrow::Cow::Owned(_)
    ) {
        return Err(structured_refusal(
            AGENT_ISSUE_INVALID_REQUEST,
            "`idempotency_key` must not contain a live session token",
        ));
    }
    Ok(())
}

// #9639: Resolve one unarchived Issue inside `project_id` by UUID or display_number.
pub fn resolve_unarchived_issue_in_project(
    conn: &Connection,
    project_id: Uuid,
    selector: SeedIssueRef,
) -> Result<Option<Issue>> {
    let row = match selector {
        SeedIssueRef::Id(issue_id) => conn
            .query_row(
                &format!(
                    "SELECT {ISSUE_COLUMNS} FROM issues \
                     WHERE project_id = ?1 AND id = ?2 AND archived_at IS NULL"
                ),
                params![project_id.to_string(), issue_id.to_string()],
                map_issue_row,
            )
            .optional()?,
        SeedIssueRef::Number(display_number) => conn
            .query_row(
                &format!(
                    "SELECT {ISSUE_COLUMNS} FROM issues \
                     WHERE project_id = ?1 AND display_number = ?2 AND archived_at IS NULL"
                ),
                params![project_id.to_string(), display_number],
                map_issue_row,
            )
            .optional()?,
    };
    row.map(IssueRow::into_issue).transpose()
}

// #9639: Persist `seed_issue_binding:<session_id> -> <issue_uuid>` inside an IMMEDIATE transaction
// #9639: after re-verifying the Issue is unarchived in `project_id`.
pub fn record_session_issue_binding_tx(
    conn: &Connection,
    session_id: Uuid,
    project_id: Uuid,
    issue_id: Uuid,
) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if resolve_unarchived_issue_in_project(&tx, project_id, SeedIssueRef::Id(issue_id))?.is_none() {
        return Err(issue_not_found());
    }
    let key = issue_binding_key(session_id);
    let now = canonical_timestamp(Utc::now());
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, issue_id.to_string(), now],
    )?;
    tx.commit()?;
    Ok(())
}

// #9639: Remove a failed fresh launch's `seed_issue_binding:<session_id>` row so failed
// #9639: launches never leave orphan Issue bindings in `daemon_settings`.
pub fn remove_session_issue_binding(conn: &Connection, session_id: Uuid) -> Result<()> {
    let key = issue_binding_key(session_id);
    conn.execute("DELETE FROM daemon_settings WHERE key = ?1", params![key])?;
    Ok(())
}

// #9646: Read a session's current `sessions.project_id` (enforcing canonical lowercase UUID
// #9646: spelling, NEVER `seed_session_launch_provenance.launch_project_id`) so `Reach`
// #9646: matches S2 `load_reach_scope` 1-for-1 after `UpdateSessionProject`.
fn session_current_project_id(conn: &Connection, session_id: Uuid) -> Result<Option<Uuid>> {
    let sid = session_id.to_string();
    let session_proj: Option<Option<String>> = conn
        .query_row(
            "SELECT project_id FROM sessions WHERE id = ?1",
            params![&sid],
            |row| row.get(0),
        )
        .optional()?;
    Ok(session_proj
        .flatten()
        .as_deref()
        .and_then(crate::agent_reads::parse_canonical_uuid))
}

// #9646: Verify `Reach(caller_session_id, issue_id)` inside `project_id` using lightweight
// #9646: SQL over `seed_controls`, current `sessions.project_id`, `seed_issue_binding:*`,
// #9646: and `issues.created_by_session_id` BEFORE binding `+issue` to a spawned child
// #9646: (zero `Reach` laundering, matching S2 `load_reach_scope` 1-for-1).
pub fn caller_reaches_issue(
    conn: &Connection,
    caller_session_id: Uuid,
    project_id: Uuid,
    issue_id: Uuid,
) -> Result<bool> {
    let Some(issue) =
        resolve_unarchived_issue_in_project(conn, project_id, SeedIssueRef::Id(issue_id))?
    else {
        return Ok(false);
    };
    let cohort = crate::agent_reads::load_controlled_non_deleted_cohort(conn, caller_session_id)?;
    if cohort.is_empty() {
        return Ok(false);
    }

    let mut controlled_in_project = HashSet::new();
    for sid in cohort {
        if session_current_project_id(conn, sid)? == Some(project_id) {
            controlled_in_project.insert(sid);
        }
    }
    if !controlled_in_project.contains(&caller_session_id) {
        return Ok(false);
    }
    if issue
        .created_by_session_id
        .is_some_and(|creator| controlled_in_project.contains(&creator))
    {
        return Ok(true);
    }

    let mut binding_stmt = conn.prepare("SELECT value FROM daemon_settings WHERE key = ?1")?;
    for sid in &controlled_in_project {
        let key = issue_binding_key(*sid);
        let raw: Option<String> = binding_stmt
            .query_row(params![key], |row| row.get(0))
            .optional()?;
        if let Some(val) = raw
            && crate::agent_reads::parse_canonical_uuid(val.trim()) == Some(issue.id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// #9639: Precomputed caller project scope, controlled session cohort, and bound Issue IDs.
struct SeedIssueReachScope {
    project_id: Uuid,
    controlled: HashSet<Uuid>,
    bound_issue_ids: HashSet<Uuid>,
}

impl SeedIssueReachScope {
    // #9639: `Reach(caller, issue)` iff same project, unarchived, and owned (bound or created)
    // #9639: by at least one controlled session in `caller_project_id`.
    fn reaches(&self, issue: &Issue) -> bool {
        issue.project_id == self.project_id
            && issue.archived_at.is_none()
            && (self.bound_issue_ids.contains(&issue.id)
                || issue
                    .created_by_session_id
                    .is_some_and(|creator| self.controlled.contains(&creator)))
    }

    // #9639: `CreatorReach(caller, issue)` iff `Reach` holds AND a controlled session created it.
    fn creator_reaches(&self, issue: &Issue) -> bool {
        self.reaches(issue)
            && issue
                .created_by_session_id
                .is_some_and(|creator| self.controlled.contains(&creator))
    }
}

// #9639: Resolve caller project scope, controlled descendants via `seed_controls`, and bound Issues.
fn load_reach_scope(store: &Store, caller_session_id: Uuid) -> Result<Option<SeedIssueReachScope>> {
    let Some(caller) = store.get_session(caller_session_id)? else {
        return Ok(None);
    };
    let Some(project_id) = caller.project_id else {
        return Ok(None);
    };

    let mut controlled = HashSet::new();
    if seed_controls(store, caller_session_id, caller_session_id)? {
        controlled.insert(caller_session_id);
        let mut seen = HashSet::new();
        seen.insert(caller_session_id);
        let mut frontier = vec![caller_session_id];
        let mut child_stmt = store
            .conn
            .prepare("SELECT id, project_id FROM sessions WHERE parent_id = ?1")?;
        for _ in 0..MAX_CONTROL_DEPTH {
            if frontier.is_empty() {
                break;
            }
            let mut next_frontier = Vec::new();
            for parent in &frontier {
                let rows = child_stmt
                    .query_map(params![parent.to_string()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (child_id_str, child_project_str) in rows {
                    let Ok(child_id) = Uuid::parse_str(&child_id_str) else {
                        continue;
                    };
                    if !seen.insert(child_id) {
                        continue;
                    }
                    next_frontier.push(child_id);
                    let child_project = child_project_str
                        .as_deref()
                        .and_then(|s| Uuid::parse_str(s).ok());
                    if child_project == Some(project_id)
                        && seed_controls(store, caller_session_id, child_id)?
                    {
                        controlled.insert(child_id);
                    }
                }
            }
            frontier = next_frontier;
        }
    }

    let mut bound_issue_ids = HashSet::new();
    let mut binding_stmt = store
        .conn
        .prepare("SELECT value FROM daemon_settings WHERE key = ?1")?;
    for session_id in &controlled {
        let key = issue_binding_key(*session_id);
        let raw: Option<String> = binding_stmt
            .query_row(params![key], |row| row.get(0))
            .optional()?;
        if let Some(val) = raw
            && let Ok(issue_id) = Uuid::parse_str(val.trim())
            && !issue_id.is_nil()
        {
            bound_issue_ids.insert(issue_id);
        }
    }

    Ok(Some(SeedIssueReachScope {
        project_id,
        controlled,
        bound_issue_ids,
    }))
}

// #9639: Insert one canonical V97 `issue_events` row authored by a Seed session.
#[allow(clippy::too_many_arguments)]
fn insert_seed_issue_event_tx(
    tx: &Transaction<'_>,
    issue: &Issue,
    operation: IssueEventOperationV1,
    actor_session_id: Uuid,
    owning_epic_id: Option<Uuid>,
    expected_row_version: i64,
    scoped_key: &str,
    request: &IssueSemanticRequestV1,
    occurred_at: DateTime<Utc>,
) -> Result<()> {
    let request_json = request
        .canonical_json()
        .map_err(DaemonError::InvalidParam)?;
    let request_fingerprint = request.fingerprint().map_err(DaemonError::InvalidParam)?;
    let result_json = canonical_json_bounded(issue).map_err(DaemonError::InvalidParam)?;
    let event_id = Uuid::new_v5(
        &issue.id,
        format!("rsi.issue.event/v1/{actor_session_id}/{scoped_key}").as_bytes(),
    );
    tx.execute(
        "INSERT INTO issue_events ( \
             id, project_id, issue_id, sequence, operation, actor_kind, actor_session_id, \
             owning_epic_id, actor_label, expected_row_version, resulting_row_version, \
             idempotency_key, request_fingerprint, request_json, result_json, occurred_at \
         ) VALUES ( \
             ?1, ?2, ?3, ?4, ?5, 'session', ?6, ?7, NULL, ?8, ?9, ?10, ?11, ?12, ?13, ?14 \
         )",
        params![
            event_id.to_string(),
            issue.project_id.to_string(),
            issue.id.to_string(),
            issue.row_version,
            operation.as_str(),
            actor_session_id.to_string(),
            owning_epic_id.map(|id| id.to_string()),
            expected_row_version,
            issue.row_version,
            scoped_key,
            request_fingerprint,
            request_json,
            result_json,
            canonical_timestamp(occurred_at),
        ],
    )?;
    Ok(())
}

// #9639: Read a stored durable idempotency receipt from `daemon_settings`.
fn read_op_receipt_tx<T: for<'de> Deserialize<'de>>(
    tx: &Transaction<'_>,
    key: &str,
) -> Result<Option<T>> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|value| {
        serde_json::from_str::<T>(&value)
            .map_err(|e| DaemonError::Store(format!("corrupt seed agent issue receipt: {e}")))
    })
    .transpose()
}

// #9639: Write a durable idempotency receipt into `daemon_settings`.
fn write_op_receipt_tx<T: Serialize>(
    tx: &Transaction<'_>,
    key: &str,
    receipt: &T,
    now: DateTime<Utc>,
) -> Result<()> {
    let value = serde_json::to_string(receipt)
        .map_err(|e| DaemonError::Store(format!("serialize seed agent issue receipt: {e}")))?;
    tx.execute(
        "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![key, value, canonical_timestamp(now)],
    )?;
    Ok(())
}

// #9639: Durable idempotency receipt for `AgentCreateIssue`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CreateOpReceipt {
    digest: String,
    issue: Issue,
}

// #9639: Durable idempotency receipt for `AgentUpdateIssue`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateOpReceipt {
    digest: String,
    issue: Issue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff_sequence: Option<i64>,
}

// #9639: Durable idempotency receipt for `AgentUpdateIssueStatus`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StatusOpReceipt {
    digest: String,
    issue: Issue,
}

// #9639: Format `AgentCreateIssue` response JSON.
fn create_response(issue: &Issue, deduplicated: bool) -> Result<Value> {
    Ok(json!({
        "issue": issue,
        "issue_id": issue.id,
        "display_number": issue.display_number,
        "row_version": issue.row_version,
        "deduplicated": deduplicated,
    }))
}

// #9639: Format `AgentUpdateIssue` response JSON (omitting full `issue` unless `include_issue`).
fn update_response(
    issue: &Issue,
    handoff_sequence: Option<i64>,
    deduplicated: bool,
    include_issue: bool,
) -> Result<Value> {
    let mut response = json!({
        "issue_id": issue.id,
        "display_number": issue.display_number,
        "row_version": issue.row_version,
        "updated_at": issue.updated_at,
        "deduplicated": deduplicated,
    });
    if let Some(seq) = handoff_sequence {
        response["handoff_sequence"] = json!(seq);
    }
    if include_issue {
        response["issue"] = serde_json::to_value(issue)?;
    }
    Ok(response)
}

// #9639: Format `AgentUpdateIssueStatus` response JSON.
fn status_response(issue: &Issue, deduplicated: bool) -> Result<Value> {
    Ok(json!({
        "issue": issue,
        "issue_id": issue.id,
        "display_number": issue.display_number,
        "status": issue.status,
        "row_version": issue.row_version,
        "closed_at": issue.closed_at,
        "updated_at": issue.updated_at,
        "deduplicated": deduplicated,
    }))
}

// #9639: Load dependency refs for `AgentGetIssue`, filtering strictly to `Reach(caller, dep)`.
fn load_reachable_deps(
    tx: &Transaction<'_>,
    scope: &SeedIssueReachScope,
    sql: &str,
    issue_id: Uuid,
) -> Result<(Vec<AgentIssueDependencyRefV1>, bool)> {
    let mut stmt = tx.prepare(sql)?;
    let raw_rows = stmt
        .query_map(
            params![scope.project_id.to_string(), issue_id.to_string()],
            map_issue_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut refs = Vec::new();
    let mut truncated = false;
    for raw in raw_rows {
        let dep = raw.into_issue()?;
        if !scope.reaches(&dep) {
            continue;
        }
        if refs.len() >= AGENT_ISSUE_DEP_LIMIT {
            truncated = true;
            break;
        }
        refs.push(AgentIssueDependencyRefV1 {
            id: dep.id,
            display_number: dep.display_number,
            status: dep.status,
        });
    }
    Ok((refs, truncated))
}

// #9639: Handle `AgentGetIssue` under Seed `Reach(caller, issue)` authority.
pub async fn get_issue(daemon: &Arc<Daemon>, session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_get_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let result = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            let Some(issue) =
                resolve_unarchived_issue_in_project(&tx, scope.project_id, req.selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.reaches(&issue) {
                return Err(issue_not_found());
            }
            let blocked_by_sql = format!(
                "SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, \
                        i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, \
                        i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, \
                        i.closed_at, i.row_version, i.archived_at \
                 FROM issue_deps d \
                 JOIN issues i ON i.id = d.depends_on_id AND i.project_id = d.project_id \
                 WHERE d.project_id = ?1 AND d.issue_id = ?2 AND i.archived_at IS NULL \
                 ORDER BY i.display_number ASC, i.id ASC"
            );
            let blocks_sql = format!(
                "SELECT i.id, i.project_id, i.display_number, i.title, i.body, i.status, \
                        i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, \
                        i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, \
                        i.closed_at, i.row_version, i.archived_at \
                 FROM issue_deps d \
                 JOIN issues i ON i.id = d.issue_id AND i.project_id = d.project_id \
                 WHERE d.project_id = ?1 AND d.depends_on_id = ?2 AND i.archived_at IS NULL \
                 ORDER BY i.display_number ASC, i.id ASC"
            );
            let (blocked_by, blocked_by_truncated) =
                load_reachable_deps(&tx, &scope, &blocked_by_sql, issue.id)?;
            let (blocks, blocks_truncated) =
                load_reachable_deps(&tx, &scope, &blocks_sql, issue.id)?;
            let (handoffs, handoffs_total) = Store::issue_handoffs_page_filtered_tx(
                &tx,
                issue.id,
                ISSUE_HANDOFF_PAGE_V1,
                false,
                req.handoffs_before_sequence,
            )?;
            let status_note: Option<String> = tx
                .query_row(
                    "SELECT json_extract(request_json, '$.note') FROM issue_events \
                     WHERE project_id = ?1 AND issue_id = ?2 AND operation = 'status_updated' \
                     ORDER BY sequence DESC LIMIT 1",
                    params![scope.project_id.to_string(), issue.id.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let body_bytes_remaining =
                (ISSUE_HANDOFF_MAX_BYTES_V1 as i64 - issue.body.len() as i64).max(0);
            let issue_content_digest =
                rsi_common::plan_targets::issue_content_digest_v1(&issue.title, &issue.body);
            tx.commit()?;
            Ok(AgentGetIssueResultV1 {
                consult_notes: Vec::new(),
                issue,
                blocked_by,
                blocked_by_truncated,
                blocks,
                blocks_truncated,
                handoffs,
                handoffs_total,
                status_note,
                auto_dispatch: None,
                body_bytes_remaining,
                issue_content_digest,
                reviews: Vec::new(),
                reviews_total: 0,
                review: None,
            })
        })
        .await?;
    Ok(serde_json::to_value(result)?)
}

// #9639: Handle `AgentListIssues`, applying `Reach(caller, issue)` BEFORE `limit` and `cursor`.
pub async fn list_issues(daemon: &Arc<Daemon>, session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_list_issues_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                tx.commit()?;
                return Ok(json!({
                    "issues": [],
                    "next_cursor": Value::Null,
                }));
            };
            let raw_rows = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {ISSUE_COLUMNS} FROM issues \
                     WHERE project_id = ?1 AND archived_at IS NULL \
                     ORDER BY display_number ASC, id ASC"
                ))?;
                stmt.query_map(params![scope.project_id.to_string()], map_issue_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let title_needle = req.title_contains.as_deref().map(str::to_lowercase);
            let mut matched = Vec::with_capacity(req.limit + 1);
            for raw in raw_rows {
                let issue = raw.into_issue()?;
                if !scope.reaches(&issue) {
                    continue;
                }
                if let Some(status) = req.status
                    && issue.status != status
                {
                    continue;
                }
                if !req.labels.is_empty()
                    && !req
                        .labels
                        .iter()
                        .all(|wanted| issue.labels.iter().any(|actual| actual == wanted))
                {
                    continue;
                }
                if let Some(ref needle) = title_needle
                    && !issue.title.to_lowercase().contains(needle)
                {
                    continue;
                }
                if let Some((cursor_num, cursor_id)) = req.cursor
                    && (issue.display_number, issue.id) <= (cursor_num, cursor_id)
                {
                    continue;
                }
                matched.push(issue);
                if matched.len() > req.limit {
                    break;
                }
            }
            let next_cursor = if matched.len() > req.limit {
                matched.pop();
                matched
                    .last()
                    .map(|last| format_seed_issue_list_cursor(last.display_number, last.id))
            } else {
                None
            };
            tx.commit()?;
            Ok(json!({
                "issues": matched,
                "next_cursor": next_cursor,
            }))
        })
        .await
}

// #9639: Handle `AgentCreateIssue` with bearer redaction, durable idempotency, zero auto-deps,
// #9639: `assignee = None`, `created_by_session_id = Some(session_id)`, and `BoardCommit`.
pub async fn create_issue(daemon: &Arc<Daemon>, session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_create_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let title = redact(&req.title);
    let body = redact(&req.body);
    let labels = redact_labels(&req.labels);
    let priority = req.priority;
    let idempotency_key = req.idempotency_key;

    let (response, changed_project) = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let caller = store.get_session(session_id)?;
            let Some(project_id) = caller.and_then(|s| s.project_id) else {
                return Err(structured_refusal(
                    "agent_issue_requires_project",
                    "AgentCreateIssue requires the caller session to belong to a project",
                ));
            };
            let project_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                params![project_id.to_string()],
                |row| row.get(0),
            )?;
            if !project_exists {
                return Err(structured_refusal(
                    "agent_issue_requires_project",
                    "caller session project does not exist",
                ));
            }
            let digest = payload_digest(&json!({
                "project_id": project_id,
                "title": &title,
                "body": &body,
                "priority": priority,
                "labels": &labels,
            }))?;
            let receipt_key = op_receipt_key(session_id, "create", &idempotency_key);
            if let Some(prior_receipt) = read_op_receipt_tx::<CreateOpReceipt>(&tx, &receipt_key)? {
                if prior_receipt.digest != digest {
                    return Err(structured_refusal(
                        "idempotency_conflict",
                        "idempotency_key was already used with a different AgentCreateIssue payload",
                    ));
                }
                tx.commit()?;
                return Ok((create_response(&prior_receipt.issue, true)?, None));
            }

            let issue_id = Uuid::new_v4();
            let display_number: i64 = tx.query_row(
                "SELECT COALESCE(MAX(display_number), 0) + 1 FROM issues",
                [],
                |row| row.get(0),
            )?;
            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let labels_json = serde_json::to_string(&labels)?;
            tx.execute(
                "INSERT INTO issues ( \
                     id, project_id, display_number, title, body, status, priority, labels, \
                     created_by_session_id, assignee, idea_id, source_event_id, \
                     source_finding_ref, created_at, updated_at, closed_at, row_version, \
                     archived_at \
                 ) VALUES ( \
                     ?1, ?2, ?3, ?4, ?5, 'Open', ?6, ?7, ?8, NULL, NULL, NULL, NULL, \
                     ?9, ?9, NULL, 1, NULL \
                 )",
                params![
                    issue_id.to_string(),
                    project_id.to_string(),
                    display_number,
                    &title,
                    &body,
                    priority,
                    labels_json,
                    session_id.to_string(),
                    &now_str,
                ],
            )?;
            let issue = Issue {
                id: issue_id,
                project_id,
                display_number,
                title: title.clone(),
                body: body.clone(),
                status: IssueStatus::Open,
                priority,
                labels: labels.clone(),
                created_by_session_id: Some(session_id),
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
                created_at: now,
                updated_at: now,
                closed_at: None,
                row_version: 1,
                archived_at: None,
            };
            let semantic = IssueSemanticRequestV1::new(IssueSemanticOperationV1::Created {
                create: IssueCreateSemanticV1 {
                    project_id,
                    issue_id,
                    title,
                    body,
                    priority,
                    labels,
                    created_by_session_id: Some(session_id),
                    assignee: None,
                },
            });
            let scoped_key = scoped_sqlite_idempotency_key("create", &idempotency_key);
            insert_seed_issue_event_tx(
                &tx,
                &issue,
                IssueEventOperationV1::Created,
                session_id,
                None,
                0,
                &scoped_key,
                &semantic,
                now,
            )?;
            write_op_receipt_tx(
                &tx,
                &receipt_key,
                &CreateOpReceipt {
                    digest,
                    issue: issue.clone(),
                },
                now,
            )?;
            tx.commit_noting_issue_board(project_id)?;
            Ok((create_response(&issue, false)?, Some(project_id)))
        })
        .await?;
    if let Some(project_id) = changed_project {
        daemon.bus.notify_issue_board_changed(project_id);
    }
    Ok(response)
}

// #9639: Handle `AgentUpdateIssue` with `Reach`, durable idempotency before CAS, bearer redaction,
// #9639: append-only body prefix enforcement, `issue_handoffs`, `issue_events`, and `BoardCommit`.
pub async fn update_issue(daemon: &Arc<Daemon>, session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_update_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let title = redact_opt(req.title.as_deref());
    let body = redact_opt(req.body.as_deref());
    let labels = req.labels.as_deref().map(redact_labels);
    let handoff = redact_opt(req.handoff.as_deref());
    let selector = req.selector;
    let expected_row_version = req.expected_row_version;
    let idempotency_key = req.idempotency_key;
    let include_issue = req.include_issue;

    let (response, changed_project) = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            let Some(prior) =
                resolve_unarchived_issue_in_project(&tx, scope.project_id, selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.reaches(&prior) {
                return Err(issue_not_found());
            }

            let digest = payload_digest(&json!({
                "issue_id": prior.id,
                "expected_row_version": expected_row_version,
                "title": &title,
                "body": &body,
                "labels": &labels,
                "handoff": &handoff,
            }))?;
            let receipt_key = op_receipt_key(session_id, "update", &idempotency_key);
            if let Some(prior_receipt) = read_op_receipt_tx::<UpdateOpReceipt>(&tx, &receipt_key)? {
                if prior_receipt.digest != digest {
                    return Err(structured_refusal(
                        "idempotency_conflict",
                        "idempotency_key was already used with a different AgentUpdateIssue payload",
                    ));
                }
                tx.commit()?;
                return Ok((
                    update_response(
                        &prior_receipt.issue,
                        prior_receipt.handoff_sequence,
                        true,
                        include_issue,
                    )?,
                    None,
                ));
            }

            if prior.row_version != expected_row_version {
                return Err(stale_row_version(expected_row_version, prior.row_version));
            }

            if let Some(ref new_body) = body
                && !new_body.starts_with(&prior.body)
            {
                return Err(structured_refusal(
                    "body_would_drop_tail",
                    "AgentUpdateIssue body must preserve the existing body as an exact prefix",
                ));
            }

            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let mut next = prior.clone();
            let has_content_patch = title.is_some() || body.is_some() || labels.is_some();
            if has_content_patch {
                if let Some(ref new_title) = title {
                    next.title = new_title.clone();
                }
                if let Some(ref new_body) = body {
                    next.body = new_body.clone();
                }
                if let Some(ref new_labels) = labels {
                    next.labels = new_labels.clone();
                }
                next.updated_at = now;
                next.row_version = prior.row_version + 1;
                let changed = tx.execute(
                    "UPDATE issues \
                     SET title = ?1, body = ?2, labels = ?3, updated_at = ?4, \
                         row_version = row_version + 1 \
                     WHERE id = ?5 AND project_id = ?6 AND row_version = ?7 \
                       AND archived_at IS NULL",
                    params![
                        &next.title,
                        &next.body,
                        serde_json::to_string(&next.labels)?,
                        &now_str,
                        prior.id.to_string(),
                        scope.project_id.to_string(),
                        prior.row_version,
                    ],
                )?;
                if changed != 1 {
                    return Err(stale_row_version(expected_row_version, prior.row_version));
                }
                let semantic =
                    IssueSemanticRequestV1::new(IssueSemanticOperationV1::ContentUpdated {
                        issue_id: prior.id,
                        expected_row_version: prior.row_version,
                        patch: IssueContentPatchV1 {
                            title,
                            body,
                            labels,
                            priority: None,
                            clear_priority: false,
                            assignee: None,
                            clear_assignee: false,
                        },
                    });
                let scoped_key = scoped_sqlite_idempotency_key("update", &idempotency_key);
                insert_seed_issue_event_tx(
                    &tx,
                    &next,
                    IssueEventOperationV1::ContentUpdated,
                    session_id,
                    Some(session_id),
                    prior.row_version,
                    &scoped_key,
                    &semantic,
                    now,
                )?;
            } else {
                // #9639: Handoff-only update still bumps `updated_at` while keeping `row_version`
                // #9639: aligned with `issue_events.sequence` (no empty content patch event).
                next.updated_at = now;
                let changed = tx.execute(
                    "UPDATE issues SET updated_at = ?1 \
                     WHERE id = ?2 AND project_id = ?3 AND row_version = ?4 \
                       AND archived_at IS NULL",
                    params![
                        &now_str,
                        prior.id.to_string(),
                        scope.project_id.to_string(),
                        prior.row_version,
                    ],
                )?;
                if changed != 1 {
                    return Err(stale_row_version(expected_row_version, prior.row_version));
                }
            }

            let handoff_sequence = if let Some(ref handoff_body) = handoff {
                let seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(sequence), 0) + 1 FROM issue_handoffs WHERE issue_id = ?1",
                    params![prior.id.to_string()],
                    |row| row.get(0),
                )?;
                let handoff_key = scoped_sqlite_idempotency_key("handoff", &idempotency_key);
                tx.execute(
                    "INSERT INTO issue_handoffs \
                         (issue_id, sequence, project_id, author_session_id, idempotency_key, \
                          body, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        prior.id.to_string(),
                        seq,
                        scope.project_id.to_string(),
                        session_id.to_string(),
                        handoff_key,
                        handoff_body,
                        &now_str,
                    ],
                )?;
                Some(seq)
            } else {
                None
            };

            write_op_receipt_tx(
                &tx,
                &receipt_key,
                &UpdateOpReceipt {
                    digest,
                    issue: next.clone(),
                    handoff_sequence,
                },
                now,
            )?;
            tx.commit_noting_issue_board(scope.project_id)?;
            Ok((
                update_response(&next, handoff_sequence, false, include_issue)?,
                Some(scope.project_id),
            ))
        })
        .await?;
    if let Some(project_id) = changed_project {
        daemon.bus.notify_issue_board_changed(project_id);
    }
    Ok(response)
}

// #9639: Handle `AgentUpdateIssueStatus` requiring `Reach` + `CreatorReach`, durable idempotency
// #9639: before CAS, note bearer redaction, `closed_at` tracking, `issue_events`, and `BoardCommit`.
pub async fn update_issue_status(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req =
        parse_update_issue_status_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let note = redact_opt(req.note.as_deref());
    let selector = req.selector;
    let target_status = req.status;
    let expected_row_version = req.expected_row_version;
    let idempotency_key = req.idempotency_key;

    let (response, changed_project) = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            let Some(prior) =
                resolve_unarchived_issue_in_project(&tx, scope.project_id, selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.reaches(&prior) {
                return Err(issue_not_found());
            }
            if !scope.creator_reaches(&prior) {
                return Err(structured_refusal(
                    "issue_status_requires_creator",
                    "AgentUpdateIssueStatus requires CreatorReach; bound-only Issues cannot be transitioned by workers",
                ));
            }

            let digest = payload_digest(&json!({
                "issue_id": prior.id,
                "status": target_status.as_str(),
                "expected_row_version": expected_row_version,
                "note": &note,
            }))?;
            let receipt_key = op_receipt_key(session_id, "status", &idempotency_key);
            if let Some(prior_receipt) = read_op_receipt_tx::<StatusOpReceipt>(&tx, &receipt_key)? {
                if prior_receipt.digest != digest {
                    return Err(structured_refusal(
                        "idempotency_conflict",
                        "idempotency_key was already used with a different AgentUpdateIssueStatus payload",
                    ));
                }
                tx.commit()?;
                return Ok((status_response(&prior_receipt.issue, true)?, None));
            }

            if prior.row_version != expected_row_version {
                return Err(stale_row_version(expected_row_version, prior.row_version));
            }

            // #9639: Reject no-op same-status updates and invalid terminal transitions cleanly.
            if let Err(err) = validate_agent_issue_status_transition(prior.status, target_status) {
                return Err(match err {
                    IssueStatusTransitionErrorV1::NoSemanticChange => structured_refusal(
                        "no_semantic_change",
                        format!("issue is already in status {}", prior.status.as_str()),
                    ),
                    IssueStatusTransitionErrorV1::InvalidTransition => structured_refusal(
                        "invalid_status_transition",
                        format!(
                            "cannot transition issue from {} to {}",
                            prior.status.as_str(),
                            target_status.as_str()
                        ),
                    ),
                });
            }

            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let closed_at = match target_status {
                IssueStatus::Closed | IssueStatus::Cancelled => prior.closed_at.or(Some(now)),
                IssueStatus::Open | IssueStatus::InProgress => None,
            };
            let mut next = prior.clone();
            next.status = target_status;
            next.closed_at = closed_at;
            next.updated_at = now;
            next.row_version = prior.row_version + 1;
            let changed = tx.execute(
                "UPDATE issues \
                 SET status = ?1, closed_at = ?2, updated_at = ?3, \
                     row_version = row_version + 1 \
                 WHERE id = ?4 AND project_id = ?5 AND row_version = ?6 \
                   AND archived_at IS NULL",
                params![
                    next.status.as_str(),
                    next.closed_at.map(canonical_timestamp),
                    &now_str,
                    prior.id.to_string(),
                    scope.project_id.to_string(),
                    prior.row_version,
                ],
            )?;
            if changed != 1 {
                return Err(stale_row_version(expected_row_version, prior.row_version));
            }

            let semantic = IssueSemanticRequestV1::new(IssueSemanticOperationV1::StatusUpdated {
                issue_id: prior.id,
                expected_row_version: prior.row_version,
                status: target_status,
                note,
            });
            let scoped_key = scoped_sqlite_idempotency_key("status", &idempotency_key);
            insert_seed_issue_event_tx(
                &tx,
                &next,
                IssueEventOperationV1::StatusUpdated,
                session_id,
                Some(session_id),
                prior.row_version,
                &scoped_key,
                &semantic,
                now,
            )?;
            write_op_receipt_tx(
                &tx,
                &receipt_key,
                &StatusOpReceipt {
                    digest,
                    issue: next.clone(),
                },
                now,
            )?;
            tx.commit_noting_issue_board(scope.project_id)?;
            Ok((status_response(&next, false)?, Some(scope.project_id)))
        })
        .await?;
    if let Some(project_id) = changed_project {
        daemon.bus.notify_issue_board_changed(project_id);
    }
    Ok(response)
}
