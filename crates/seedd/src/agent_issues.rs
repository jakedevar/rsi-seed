// #9639: Seed S2 agent Issue authority (`Reach` / `CreatorReach`), `daemon_settings` bindings,
// #9639: durable idempotency receipts, and direct SQLite handlers for
// #9639: `Agent{GetIssue,ListIssues,CreateIssue,UpdateIssue,UpdateIssueStatus}`.
// #9639: Zero edits to `rsid-store` and zero schema migrations (`LATEST_SCHEMA_VERSION = 238`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rsi_common::rpc::{INVALID_PARAMS, SeedIssueRef};
use rsi_common::seed_verbs::{
    AGENT_ISSUE_INVALID_REQUEST, ISSUE_ALREADY_ARCHIVED, ISSUE_ARCHIVE_REQUIRES_CREATOR,
    ISSUE_DEPENDENCY_CYCLE, ISSUE_DEPENDENCY_SELF, ISSUE_NOT_ARCHIVED, ISSUE_NOT_TERMINAL,
    ISSUE_RESTORE_REQUIRES_CREATOR, ParsedSeedAgentIssueArchiveCasRequest,
    ParsedSeedAgentSetIssueDependencyRequest, format_seed_issue_list_cursor,
    parse_archive_issue_request, parse_create_issue_request, parse_get_issue_request,
    parse_list_issue_events_request, parse_list_issues_request, parse_restore_issue_request,
    parse_set_issue_dependency_request, parse_update_issue_request,
    parse_update_issue_status_request,
};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{
    AgentGetIssueResultV1, AgentIssueDependencyRefV1, ISSUE_HANDOFF_MAX_BYTES_V1,
    ISSUE_HANDOFF_PAGE_V1, Issue, IssueContentPatchV1, IssueCreateSemanticV1,
    IssueDependencyActionV1, IssueDependencySemanticV1, IssueEventOperationV1, IssueEventV1,
    IssueSemanticOperationV1, IssueSemanticRequestV1, IssueStatus, IssueStatusTransitionErrorV1,
    canonical_json_bounded, validate_agent_issue_status_transition,
};
use rsid_core::error::{DaemonError, Result};
use rsid_store::bus::BoardCommit;
use rsid_store::store::row_mappers::{IssueRow, issue_event_from_row, map_issue_row};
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

// #9649: Canonical column order matching `rsid_store::store::row_mappers::issue_event_from_row`.
const ISSUE_EVENT_COLUMNS: &str = "id, project_id, issue_id, sequence, operation, actor_kind, \
    actor_session_id, owning_epic_id, actor_label, expected_row_version, \
    resulting_row_version, idempotency_key, request_fingerprint, request_json, \
    result_json, occurred_at";

// #9639: Format the `daemon_settings` binding key for one session.
#[must_use]
pub fn issue_binding_key(session_id: Uuid) -> String {
    format!("{SEED_ISSUE_BINDING_PREFIX}{session_id}")
}

// #9639: Format the `daemon_settings` idempotency receipt key for one `(session, op, key)`.
fn op_receipt_key(session_id: Uuid, op: &str, key: &str) -> String {
    format!("{SEED_AGENT_ISSUE_OP_PREFIX}{session_id}:{op}:{key}")
}

// #9649: Format a raw-input SHA-256 `daemon_settings` idempotency key so zero bearer plaintext
// #9649: is persisted and replay remains 100% invariant across turn-token retirement.
fn op_receipt_key_hashed(session_id: Uuid, op: &str, key_hash: &str) -> String {
    format!("{SEED_AGENT_ISSUE_OP_PREFIX}{session_id}:{op}:{key_hash}")
}

// #9649: Format a hashed `issue_events.idempotency_key` (`<= 128` bytes, NUL-free, zero bearer plaintext).
fn hashed_sqlite_idempotency_key(op: &str, key_hash: &str) -> String {
    format!("seedh:{op}:{key_hash}")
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

// #9649: Exhaustively redact live session bearers from every string field of an `Issue`
// #9649: before persisting receipts or audit events so operator-authored bearers never leak.
fn redact_issue_fields(issue: &Issue) -> Issue {
    let mut out = issue.clone();
    out.title = redact(&out.title);
    out.body = redact(&out.body);
    out.labels = redact_labels(&out.labels);
    out.assignee = redact_opt(out.assignee.as_deref());
    if out.source_finding_ref.as_ref().is_some_and(|r| {
        matches!(
            redact_session_tokens_exhaustive(r.as_str()),
            std::borrow::Cow::Owned(_)
        )
    }) {
        out.source_finding_ref = None;
    }
    out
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

// #9649: Resolve one Issue inside `project_id` regardless of `archived_at` (for audit reads
// #9649: over creator-archived Issues and post-archive/restore idempotency replay).
fn resolve_issue_in_project_any_archive(
    conn: &Connection,
    project_id: Uuid,
    selector: SeedIssueRef,
) -> Result<Option<Issue>> {
    let row = match selector {
        SeedIssueRef::Id(issue_id) => conn
            .query_row(
                &format!(
                    "SELECT {ISSUE_COLUMNS} FROM issues \
                     WHERE project_id = ?1 AND id = ?2"
                ),
                params![project_id.to_string(), issue_id.to_string()],
                map_issue_row,
            )
            .optional()?,
        SeedIssueRef::Number(display_number) => conn
            .query_row(
                &format!(
                    "SELECT {ISSUE_COLUMNS} FROM issues \
                     WHERE project_id = ?1 AND display_number = ?2"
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

    // #9649: True iff `issue` is in `scope.project_id` and was created by a controlled session
    // #9649: (archived or unarchived), supporting archived event reads and archive/restore CAS.
    fn is_project_creator(&self, issue: &Issue) -> bool {
        issue.project_id == self.project_id
            && issue
                .created_by_session_id
                .is_some_and(|creator| self.controlled.contains(&creator))
    }

    // #9649: True iff `scope` may read audit events (or see peer references / target archived rows)
    // #9649: for `issue`: unarchived `Reach` OR archived `CreatorReach`.
    fn can_read_events(&self, issue: &Issue) -> bool {
        self.reaches(issue) || (issue.archived_at.is_some() && self.is_project_creator(issue))
    }
}

// #9649: Re-verify at the `IMMEDIATE` transaction boundary (after acquiring `daemon.store`)
// #9649: that `(session_id, invocation_id)` is still active in `TokenRegistry` AND that the
// #9649: caller's `sessions` row inside `tx` is still `Running` for this invocation.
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
    let live_inv = model_inv_str
        .as_deref()
        .and_then(crate::agent_reads::parse_canonical_uuid);
    if !status_str.eq_ignore_ascii_case("running") || live_inv != Some(invocation_id) {
        return Err(structured_refusal(
            "agent_session_not_live",
            "caller session is no longer running for this invocation",
        ));
    }
    Ok(())
}

// #9649: Extract every peer Issue UUID (`!= self_issue_id`) referenced anywhere inside
// #9649: `IssueSemanticRequestV1` (`dependency`, `board_move` neighbours, and exhaustive
// #9649: `operation` check) so `AgentListIssueEvents` omits events naming unreached peers.
fn referenced_peer_issue_ids(request: &IssueSemanticRequestV1, self_issue_id: Uuid) -> Vec<Uuid> {
    let mut peers = Vec::new();
    let mut push_peer = |id: Uuid| {
        if id != self_issue_id && !peers.contains(&id) {
            peers.push(id);
        }
    };
    if let Some(dep) = &request.dependency {
        push_peer(dep.depends_on_id);
    }
    if let Some(board_move) = &request.board_move {
        if let Some(after_id) = board_move.after_issue_id {
            push_peer(after_id);
        }
        if let Some(before_id) = board_move.before_issue_id {
            push_peer(before_id);
        }
    }
    match &request.operation {
        IssueSemanticOperationV1::BaselineImported { issue_id, .. }
        | IssueSemanticOperationV1::ContentUpdated { issue_id, .. }
        | IssueSemanticOperationV1::StatusUpdated { issue_id, .. }
        | IssueSemanticOperationV1::Archived { issue_id, .. }
        | IssueSemanticOperationV1::Restored { issue_id, .. }
        | IssueSemanticOperationV1::IdeaLinked { issue_id, .. } => push_peer(*issue_id),
        IssueSemanticOperationV1::Created { create } => push_peer(create.issue_id),
    }
    peers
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
// #9649: Returns the inserted deterministic event UUID for S2b dependency receipts.
// #9649: Exhaustively redacts live bearers from both `issue` (`result_json`) and `request`
// #9649: (`request_json`) BEFORE canonicalization, fingerprinting, and SQLite insertion.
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
) -> Result<Uuid> {
    let redacted_issue = redact_issue_fields(issue);
    let redacted_request = {
        let raw_val = serde_json::to_value(request)?;
        match redact_session_tokens_in_json_exhaustive(&raw_val) {
            Some(redacted_val) => serde_json::from_value::<IssueSemanticRequestV1>(redacted_val)?,
            None => request.clone(),
        }
    };
    let mut request_json = redacted_request
        .canonical_json()
        .map_err(DaemonError::InvalidParam)?;
    if let std::borrow::Cow::Owned(cleaned) = redact_session_tokens_exhaustive(&request_json) {
        let reparsed: IssueSemanticRequestV1 = serde_json::from_str(&cleaned)?;
        request_json = reparsed
            .canonical_json()
            .map_err(DaemonError::InvalidParam)?;
    }
    let request_fingerprint = serde_json::from_str::<IssueSemanticRequestV1>(&request_json)?
        .fingerprint()
        .map_err(DaemonError::InvalidParam)?;
    let mut result_json =
        canonical_json_bounded(&redacted_issue).map_err(DaemonError::InvalidParam)?;
    if let std::borrow::Cow::Owned(cleaned) = redact_session_tokens_exhaustive(&result_json) {
        let reparsed: Issue = serde_json::from_str(&cleaned)?;
        result_json = canonical_json_bounded(&reparsed).map_err(DaemonError::InvalidParam)?;
    }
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
    Ok(event_id)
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
// #9649: Defensively redacts any live session bearers across the serialized receipt JSON.
fn write_op_receipt_tx<T: Serialize>(
    tx: &Transaction<'_>,
    key: &str,
    receipt: &T,
    now: DateTime<Utc>,
) -> Result<()> {
    let raw_val = serde_json::to_value(receipt)
        .map_err(|e| DaemonError::Store(format!("serialize seed agent issue receipt: {e}")))?;
    let safe_val = redact_session_tokens_in_json_exhaustive(&raw_val).unwrap_or(raw_val);
    let value = serde_json::to_string(&safe_val)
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
// #9649: Applies whole-JSON exhaustive bearer redaction defensively across fresh & replay replies.
fn create_response(issue: &Issue, deduplicated: bool) -> Result<Value> {
    let mut response = json!({
        "issue": issue,
        "issue_id": issue.id,
        "display_number": issue.display_number,
        "row_version": issue.row_version,
        "deduplicated": deduplicated,
    });
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
        response = redacted;
    }
    Ok(response)
}

// #9639: Format `AgentUpdateIssue` response JSON (omitting full `issue` unless `include_issue`).
// #9649: Applies whole-JSON exhaustive bearer redaction defensively across fresh & replay replies.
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
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
        response = redacted;
    }
    Ok(response)
}

// #9639: Format `AgentUpdateIssueStatus` response JSON.
// #9649: Applies whole-JSON exhaustive bearer redaction defensively across fresh & replay replies.
fn status_response(issue: &Issue, deduplicated: bool) -> Result<Value> {
    let mut response = json!({
        "issue": issue,
        "issue_id": issue.id,
        "display_number": issue.display_number,
        "status": issue.status,
        "row_version": issue.row_version,
        "closed_at": issue.closed_at,
        "updated_at": issue.updated_at,
        "deduplicated": deduplicated,
    });
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
        response = redacted;
    }
    Ok(response)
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
            let (mut handoffs, handoffs_total) = Store::issue_handoffs_page_filtered_tx(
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
            // #9649: Pre-projection live-bearer redaction across `issue`, `handoffs`, and
            // #9649: `status_note` BEFORE computing byte budgets / content digests.
            let issue = redact_issue_fields(&issue);
            for handoff in &mut handoffs {
                handoff.body = redact(&handoff.body);
            }
            let status_note = redact_opt(status_note.as_deref());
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
    let mut value = serde_json::to_value(result)?;
    // #9649: Defensively redact live session bearers across the entire projected JSON tree.
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&value) {
        value = redacted;
    }
    Ok(value)
}

// #9639: Handle `AgentListIssues`, applying `Reach(caller, issue)` BEFORE `limit` and `cursor`.
// #9649: Redacts live bearers BEFORE `labels`/`title_contains` filtering and across final JSON.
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
                // #9649: Redact live bearers before matching `labels` or `title_contains` so
                // #9649: filters cannot probe a live bearer token in an Issue's text.
                let issue = redact_issue_fields(&issue);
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
            let mut response = json!({
                "issues": matched,
                "next_cursor": next_cursor,
            });
            // #9649: Defensively redact live session bearers across the entire projected JSON tree.
            if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
                response = redacted;
            }
            Ok(response)
        })
        .await
}

// #9639: Handle `AgentCreateIssue` with bearer redaction, durable idempotency, zero auto-deps,
// #9639: `assignee = None`, `created_by_session_id = Some(session_id)`, and `BoardCommit`.
// #9649: Runs inside a detached `tokio::spawn` task and re-verifies live invocation at `IMMEDIATE` tx boundary.
pub async fn create_issue(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_create_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        let title = redact(&req.title);
        let body = redact(&req.body);
        let labels = redact_labels(&req.labels);
        let priority = req.priority;
        let idempotency_key = req.idempotency_key;
        let tokens = Arc::clone(&daemon.tokens);

        let (response, changed_project) = daemon
            .read(move |store| {
                let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
                verify_live_agent_invocation_tx(&tokens, &tx, session_id, invocation_id)?;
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
                if let Some(prior_receipt) =
                    read_op_receipt_tx::<CreateOpReceipt>(&tx, &receipt_key)?
                {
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
                let _ = insert_seed_issue_event_tx(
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
                let redacted_issue = redact_issue_fields(&issue);
                write_op_receipt_tx(
                    &tx,
                    &receipt_key,
                    &CreateOpReceipt {
                        digest,
                        issue: redacted_issue.clone(),
                    },
                    now,
                )?;
                tx.commit_noting_issue_board(project_id)?;
                Ok((create_response(&redacted_issue, false)?, Some(project_id)))
            })
            .await?;
        if let Some(project_id) = changed_project {
            daemon.bus.notify_issue_board_changed(project_id);
        }
        Ok(response)
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent create issue task failed: {error}")))?
}

// #9639: Handle `AgentUpdateIssue` with `Reach`, durable idempotency before CAS, bearer redaction,
// #9639: append-only body prefix enforcement, `issue_handoffs`, `issue_events`, and `BoardCommit`.
// #9649: Runs inside a detached `tokio::spawn` task and re-verifies live invocation at `IMMEDIATE` tx boundary.
pub async fn update_issue(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_update_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        let title = redact_opt(req.title.as_deref());
        let body = redact_opt(req.body.as_deref());
        let labels = req.labels.as_deref().map(redact_labels);
        let handoff = redact_opt(req.handoff.as_deref());
        let selector = req.selector;
        let expected_row_version = req.expected_row_version;
        let idempotency_key = req.idempotency_key;
        let include_issue = req.include_issue;
        let tokens = Arc::clone(&daemon.tokens);

        let (response, changed_project) = daemon
            .read(move |store| {
                let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
                verify_live_agent_invocation_tx(&tokens, &tx, session_id, invocation_id)?;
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
                let _ = insert_seed_issue_event_tx(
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

            let redacted_next = redact_issue_fields(&next);
            write_op_receipt_tx(
                &tx,
                &receipt_key,
                &UpdateOpReceipt {
                    digest,
                    issue: redacted_next.clone(),
                    handoff_sequence,
                },
                now,
            )?;
            tx.commit_noting_issue_board(scope.project_id)?;
            Ok((
                update_response(&redacted_next, handoff_sequence, false, include_issue)?,
                Some(scope.project_id),
            ))
        })
        .await?;
        if let Some(project_id) = changed_project {
            daemon.bus.notify_issue_board_changed(project_id);
        }
        Ok(response)
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent update issue task failed: {error}")))?
}

// #9639: Handle `AgentUpdateIssueStatus` requiring `Reach` + `CreatorReach`, durable idempotency
// #9639: before CAS, note bearer redaction, `closed_at` tracking, `issue_events`, and `BoardCommit`.
// #9649: Runs inside a detached `tokio::spawn` task and re-verifies live invocation at `IMMEDIATE` tx boundary.
pub async fn update_issue_status(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req =
        parse_update_issue_status_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    reject_live_token_in_key(&req.idempotency_key)?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        let note = redact_opt(req.note.as_deref());
        let selector = req.selector;
        let target_status = req.status;
        let expected_row_version = req.expected_row_version;
        let idempotency_key = req.idempotency_key;
        let tokens = Arc::clone(&daemon.tokens);

        let (response, changed_project) = daemon
            .read(move |store| {
                let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
                verify_live_agent_invocation_tx(&tokens, &tx, session_id, invocation_id)?;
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
            let _ = insert_seed_issue_event_tx(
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
            let redacted_next = redact_issue_fields(&next);
            write_op_receipt_tx(
                &tx,
                &receipt_key,
                &StatusOpReceipt {
                    digest,
                    issue: redacted_next.clone(),
                },
                now,
            )?;
            tx.commit_noting_issue_board(scope.project_id)?;
            Ok((status_response(&redacted_next, false)?, Some(scope.project_id)))
        })
        .await?;
        if let Some(project_id) = changed_project {
            daemon.bus.notify_issue_board_changed(project_id);
        }
        Ok(response)
    })
    .await
    .map_err(|error| {
        DaemonError::Process(format!("agent update issue status task failed: {error}"))
    })?
}

// #9649: Durable raw-SHA-256 idempotency receipt for `AgentSetIssueDependency`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DepOpReceipt {
    digest: String,
    issue_id: Uuid,
    display_number: i64,
    blocked_by_issue_id: Uuid,
    blocked_by_display_number: i64,
    action: IssueDependencyActionV1,
    changed: bool,
    row_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event_id: Option<Uuid>,
}

// #9649: Format `AgentSetIssueDependency` response JSON from a durable receipt with
// #9649: defensive whole-JSON live-bearer redaction.
fn dep_response(receipt: &DepOpReceipt, deduplicated: bool) -> Value {
    let mut response = json!({
        "issue_id": receipt.issue_id,
        "display_number": receipt.display_number,
        "blocked_by_issue_id": receipt.blocked_by_issue_id,
        "blocked_by_display_number": receipt.blocked_by_display_number,
        "action": receipt.action,
        "changed": receipt.changed,
        "deduplicated": deduplicated,
        "row_version": receipt.row_version,
    });
    if let Some(event_id) = receipt.event_id {
        response["event_id"] = json!(event_id);
    }
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
        response = redacted;
    }
    response
}

// #9649: Check whether adding edge `blocked_id -> blocker_id` introduces a cycle in `issue_deps`
// #9649: within `project_id` (`UNION` visits each node at most once, cycle-safe on pre-existing edges).
fn issue_dep_creates_cycle_tx(
    tx: &Transaction<'_>,
    project_id: Uuid,
    blocked_id: Uuid,
    blocker_id: Uuid,
) -> Result<bool> {
    let creates_cycle: bool = tx.query_row(
        "WITH RECURSIVE reach(id) AS ( \
             SELECT ?1 \
             UNION \
             SELECT d.depends_on_id \
             FROM issue_deps d JOIN reach ON d.issue_id = reach.id \
             WHERE d.project_id = ?3 \
         ) \
         SELECT EXISTS(SELECT 1 FROM reach WHERE id = ?2)",
        params![
            blocker_id.to_string(),
            blocked_id.to_string(),
            project_id.to_string(),
        ],
        |row| row.get(0),
    )?;
    Ok(creates_cycle)
}

// #9649: Handle `AgentSetIssueDependency` — validates synchronously then runs inside a detached
// #9649: `tokio::spawn` task so `server.rs` 8s/30s cancellation never aborts an admitted SQLite
// #9649: transaction or drops its board notification.
pub async fn set_issue_dependency(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req =
        parse_set_issue_dependency_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        set_issue_dependency_inner(&daemon, session_id, invocation_id, req).await
    })
    .await
    .map_err(|error| {
        DaemonError::Process(format!("agent set issue dependency task failed: {error}"))
    })?
}

// #9649: Detached implementation of `AgentSetIssueDependency` enforcing live invocation re-check
// #9649: at `IMMEDIATE` tx boundary, unarchived `Reach` on BOTH endpoints BEFORE self-dep/cycle/replay
// #9649: checks (`Unreached = missing`), raw-SHA-256 idempotency, DAG cycle refusal, V97
// #9649: `content_updated` dependency event, and `BoardCommit`.
async fn set_issue_dependency_inner(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    req: ParsedSeedAgentSetIssueDependencyRequest,
) -> Result<Value> {
    // #9649: Hash raw validated `idempotency_key` via SHA-256 so zero bearer plaintext is persisted
    // #9649: and replay stays 100% invariant across turn-token retirement.
    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let receipt_key = op_receipt_key_hashed(session_id, "dep", &key_hash);
    let scoped_key = hashed_sqlite_idempotency_key("dep", &key_hash);
    let blocked_selector = req.blocked;
    let blocker_selector = req.blocker;
    let action = req.action;
    let tokens = Arc::clone(&daemon.tokens);

    let (response, changed_project) = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            verify_live_agent_invocation_tx(&tokens, &tx, session_id, invocation_id)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            // #9649: Resolve BOTH endpoints unarchived in `scope.project_id` and require `Reach`
            // #9649: BEFORE replay, self-dep, or cycle checks (zero existence probing).
            let Some(blocked) =
                resolve_unarchived_issue_in_project(&tx, scope.project_id, blocked_selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.reaches(&blocked) {
                return Err(issue_not_found());
            }
            let Some(blocker) =
                resolve_unarchived_issue_in_project(&tx, scope.project_id, blocker_selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.reaches(&blocker) {
                return Err(issue_not_found());
            }

            let digest = payload_digest(&json!({
                "project_id": scope.project_id,
                "issue_id": blocked.id,
                "blocked_by_issue_id": blocker.id,
                "action": action,
            }))?;
            if let Some(prior_receipt) = read_op_receipt_tx::<DepOpReceipt>(&tx, &receipt_key)? {
                if prior_receipt.digest != digest {
                    return Err(structured_refusal(
                        "idempotency_conflict",
                        "idempotency_key was already used with a different AgentSetIssueDependency payload",
                    ));
                }
                tx.commit()?;
                return Ok((dep_response(&prior_receipt, true), None));
            }

            if blocked.id == blocker.id {
                return Err(structured_refusal(
                    ISSUE_DEPENDENCY_SELF,
                    "an Issue cannot depend on itself",
                ));
            }

            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let changed = match action {
                IssueDependencyActionV1::Add => {
                    if issue_dep_creates_cycle_tx(&tx, scope.project_id, blocked.id, blocker.id)? {
                        return Err(structured_refusal(
                            ISSUE_DEPENDENCY_CYCLE,
                            "adding this dependency would create a cycle in issue_deps",
                        ));
                    }
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO issue_deps \
                             (project_id, issue_id, depends_on_id, created_at) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            scope.project_id.to_string(),
                            blocked.id.to_string(),
                            blocker.id.to_string(),
                            &now_str,
                        ],
                    )?;
                    inserted > 0
                }
                IssueDependencyActionV1::Remove => {
                    let deleted = tx.execute(
                        "DELETE FROM issue_deps \
                         WHERE project_id = ?1 AND issue_id = ?2 AND depends_on_id = ?3",
                        params![
                            scope.project_id.to_string(),
                            blocked.id.to_string(),
                            blocker.id.to_string(),
                        ],
                    )?;
                    deleted > 0
                }
            };

            if changed {
                let mut next = blocked.clone();
                next.updated_at = now;
                next.row_version = blocked.row_version + 1;
                let updated = tx.execute(
                    "UPDATE issues \
                     SET updated_at = ?1, row_version = row_version + 1 \
                     WHERE id = ?2 AND project_id = ?3 AND row_version = ?4 \
                       AND archived_at IS NULL",
                    params![
                        &now_str,
                        blocked.id.to_string(),
                        scope.project_id.to_string(),
                        blocked.row_version,
                    ],
                )?;
                if updated != 1 {
                    return Err(stale_row_version(blocked.row_version, blocked.row_version));
                }
                let dependency = IssueDependencySemanticV1 {
                    depends_on_id: blocker.id,
                    action,
                };
                let semantic = IssueSemanticRequestV1::with_dependency(
                    blocked.id,
                    blocked.row_version,
                    dependency,
                );
                let event_id = insert_seed_issue_event_tx(
                    &tx,
                    &next,
                    IssueEventOperationV1::ContentUpdated,
                    session_id,
                    Some(session_id),
                    blocked.row_version,
                    &scoped_key,
                    &semantic,
                    now,
                )?;
                let receipt = DepOpReceipt {
                    digest,
                    issue_id: blocked.id,
                    display_number: blocked.display_number,
                    blocked_by_issue_id: blocker.id,
                    blocked_by_display_number: blocker.display_number,
                    action,
                    changed: true,
                    row_version: next.row_version,
                    event_id: Some(event_id),
                };
                write_op_receipt_tx(&tx, &receipt_key, &receipt, now)?;
                tx.commit_noting_issue_board(scope.project_id)?;
                Ok((dep_response(&receipt, false), Some(scope.project_id)))
            } else {
                // #9649: Already-satisfied edge records no duplicate event and leaves row_version untouched.
                let receipt = DepOpReceipt {
                    digest,
                    issue_id: blocked.id,
                    display_number: blocked.display_number,
                    blocked_by_issue_id: blocker.id,
                    blocked_by_display_number: blocker.display_number,
                    action,
                    changed: false,
                    row_version: blocked.row_version,
                    event_id: None,
                };
                write_op_receipt_tx(&tx, &receipt_key, &receipt, now)?;
                tx.commit()?;
                Ok((dep_response(&receipt, false), None))
            }
        })
        .await?;
    if let Some(project_id) = changed_project {
        daemon.bus.notify_issue_board_changed(project_id);
    }
    Ok(response)
}

// #9649: Handle `AgentListIssueEvents` allowing unarchived `Reach` OR archived `CreatorReach`,
// #9649: omitting dependency events whose peer Issue is unreached before slicing `limit`, and
// #9649: running `redact_session_tokens_in_json_exhaustive` across the entire response JSON.
pub async fn list_issue_events(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_list_issue_events_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            let Some(issue) =
                resolve_issue_in_project_any_archive(&tx, scope.project_id, req.selector)?
            else {
                return Err(issue_not_found());
            };
            if !scope.can_read_events(&issue) {
                return Err(issue_not_found());
            }

            let mut stmt = tx.prepare(&format!(
                "SELECT {ISSUE_EVENT_COLUMNS} FROM issue_events \
                 WHERE project_id = ?1 AND issue_id = ?2 AND sequence > ?3 \
                 ORDER BY sequence ASC"
            ))?;
            let mut rows = stmt.query(params![
                scope.project_id.to_string(),
                issue.id.to_string(),
                req.after_sequence,
            ])?;
            let mut events: Vec<IssueEventV1> = Vec::with_capacity(req.limit + 1);
            let mut peer_visibility_cache: HashMap<Uuid, bool> = HashMap::new();
            while let Some(row) = rows.next()? {
                let event = issue_event_from_row(row)?;
                // #9649: Omit any event referencing an unreached peer Issue UUID (`dependency`,
                // #9649: `board_move.after_issue_id`/`before_issue_id`, or any other peer UUID)
                // #9649: BEFORE slicing `limit` so foreign Issue UUIDs and phantom pages never leak.
                let peer_ids = referenced_peer_issue_ids(&event.request, issue.id);
                let mut peer_hidden = false;
                for peer_id in peer_ids {
                    let visible = match peer_visibility_cache.get(&peer_id) {
                        Some(&cached) => cached,
                        None => {
                            let peer = resolve_issue_in_project_any_archive(
                                &tx,
                                scope.project_id,
                                SeedIssueRef::Id(peer_id),
                            )?;
                            let is_visible =
                                peer.as_ref().is_some_and(|p| scope.can_read_events(p));
                            peer_visibility_cache.insert(peer_id, is_visible);
                            is_visible
                        }
                    };
                    if !visible {
                        peer_hidden = true;
                        break;
                    }
                }
                if peer_hidden {
                    continue;
                }
                events.push(event);
                if events.len() > req.limit {
                    break;
                }
            }
            drop(rows);
            drop(stmt);

            let has_more = events.len() > req.limit;
            if has_more {
                events.pop();
            }
            let next_after_sequence = if has_more {
                events.last().map(|event| event.sequence)
            } else {
                None
            };
            tx.commit()?;

            let mut value = json!({
                "issue_id": issue.id,
                "display_number": issue.display_number,
                "events": events,
                "has_more": has_more,
                "next_after_sequence": next_after_sequence,
            });
            // #9649: Exhaustively redact live session bearers across the entire projected JSON tree.
            if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&value) {
                value = redacted;
            }
            Ok(value)
        })
        .await
}

// #9649: Durable raw-SHA-256 idempotency receipt for `AgentArchiveIssue` and `AgentRestoreIssue`.
// #9649: Stores an already-redacted Issue JSON snapshot so `daemon_settings` never holds bearers.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveStateOpReceipt {
    digest: String,
    issue: Value,
    issue_id: Uuid,
    display_number: i64,
    row_version: i64,
    archived_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

// #9649: Format `AgentArchiveIssue` / `AgentRestoreIssue` response JSON with whole-JSON bearer redaction.
fn archive_state_response(receipt: &ArchiveStateOpReceipt, deduplicated: bool) -> Value {
    let mut response = json!({
        "issue": receipt.issue,
        "issue_id": receipt.issue_id,
        "display_number": receipt.display_number,
        "row_version": receipt.row_version,
        "archived_at": receipt.archived_at,
        "updated_at": receipt.updated_at,
        "deduplicated": deduplicated,
    });
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&response) {
        response = redacted;
    }
    response
}

// #9649: Handle `AgentArchiveIssue` — validates synchronously then runs inside a detached
// #9649: `tokio::spawn` task so `server.rs` 8s/30s cancellation never aborts an admitted commit.
pub async fn archive_issue(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_archive_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        archive_or_restore_issue_inner(&daemon, session_id, invocation_id, req, false).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent archive issue task failed: {error}")))?
}

// #9649: Handle `AgentRestoreIssue` — validates synchronously then runs inside a detached
// #9649: `tokio::spawn` task so `server.rs` 8s/30s cancellation never aborts an admitted commit.
pub async fn restore_issue(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req = parse_restore_issue_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let daemon = Arc::clone(daemon);
    tokio::spawn(async move {
        archive_or_restore_issue_inner(&daemon, session_id, invocation_id, req, true).await
    })
    .await
    .map_err(|error| DaemonError::Process(format!("agent restore issue task failed: {error}")))?
}

// #9649: Detached shared implementation of `AgentArchiveIssue` (`restore == false`) and
// #9649: `AgentRestoreIssue` (`restore == true`): re-checks live invocation at `IMMEDIATE` tx
// #9649: boundary, enforces `scope.can_read_events` before creator-only refusal (zero archived
// #9649: existence leak to bound non-creators), checks raw-SHA-256 replay before `archived_at` /
// #9649: status / CAS, records V97 `archived`/`restored` event, persists redacted receipt, and
// #9649: emits `notify_issue_board_changed`.
async fn archive_or_restore_issue_inner(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    invocation_id: Uuid,
    req: ParsedSeedAgentIssueArchiveCasRequest,
    restore: bool,
) -> Result<Value> {
    let op = if restore { "restore" } else { "archive" };
    // #9649: Hash raw validated `idempotency_key` via SHA-256 so zero bearer plaintext is persisted
    // #9649: and replay remains 100% invariant across turn-token retirement.
    let key_hash = sha256_hex(req.idempotency_key.as_bytes());
    let receipt_key = op_receipt_key_hashed(session_id, op, &key_hash);
    let scoped_key = hashed_sqlite_idempotency_key(op, &key_hash);
    let selector = req.selector;
    let expected_row_version = req.expected_row_version;
    let tokens = Arc::clone(&daemon.tokens);

    let (response, changed_project) = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            verify_live_agent_invocation_tx(&tokens, &tx, session_id, invocation_id)?;
            let Some(scope) = load_reach_scope(store, session_id)? else {
                return Err(issue_not_found());
            };
            // #9649: Include archived rows so creator replay & restore work cleanly, while gating
            // #9649: visibility through `scope.can_read_events` (`Unreached = missing`).
            let Some(prior) =
                resolve_issue_in_project_any_archive(&tx, scope.project_id, selector)?
            else {
                return Err(issue_not_found());
            };
            // #9649: Under S2 `Reach`, archived rows are visible ONLY via `CreatorReach`.
            // #9649: A bound non-creator receives uniform `issue_not_found` once archived,
            // #9649: and `issue_{archive,restore}_requires_creator` only while unarchived.
            if !scope.can_read_events(&prior) {
                return Err(issue_not_found());
            }
            if !scope.is_project_creator(&prior) {
                let (code, detail) = if restore {
                    (
                        ISSUE_RESTORE_REQUIRES_CREATOR,
                        "AgentRestoreIssue requires CreatorReach; bound-only Issues cannot be restored by workers",
                    )
                } else {
                    (
                        ISSUE_ARCHIVE_REQUIRES_CREATOR,
                        "AgentArchiveIssue requires CreatorReach; bound-only Issues cannot be archived by workers",
                    )
                };
                return Err(structured_refusal(code, detail));
            }

            let digest = payload_digest(&json!({
                "project_id": scope.project_id,
                "issue_id": prior.id,
                "expected_row_version": expected_row_version,
                "op": op,
            }))?;
            // #9649: Check durable replay BEFORE `archived_at`, terminal status, or `expected_row_version`
            // #9649: so exact replays succeed after the transition has already committed.
            if let Some(prior_receipt) =
                read_op_receipt_tx::<ArchiveStateOpReceipt>(&tx, &receipt_key)?
            {
                if prior_receipt.digest != digest {
                    let verb = if restore {
                        "AgentRestoreIssue"
                    } else {
                        "AgentArchiveIssue"
                    };
                    return Err(structured_refusal(
                        "idempotency_conflict",
                        format!("idempotency_key was already used with a different {verb} payload"),
                    ));
                }
                tx.commit()?;
                return Ok((archive_state_response(&prior_receipt, true), None));
            }

            if restore {
                if prior.archived_at.is_none() {
                    return Err(structured_refusal(
                        ISSUE_NOT_ARCHIVED,
                        "issue is not archived",
                    ));
                }
            } else {
                if prior.archived_at.is_some() {
                    return Err(structured_refusal(
                        ISSUE_ALREADY_ARCHIVED,
                        "issue is already archived",
                    ));
                }
                if !prior.status.is_terminal() {
                    return Err(structured_refusal(
                        ISSUE_NOT_TERMINAL,
                        format!(
                            "issue status {} is not terminal; close or cancel before archiving",
                            prior.status.as_str()
                        ),
                    ));
                }
            }

            if prior.row_version != expected_row_version {
                return Err(stale_row_version(expected_row_version, prior.row_version));
            }

            let now = Utc::now();
            let now_str = canonical_timestamp(now);
            let mut next = prior.clone();
            next.archived_at = if restore { None } else { Some(now) };
            next.updated_at = now;
            next.row_version = prior.row_version + 1;

            let updated = if restore {
                tx.execute(
                    "UPDATE issues \
                     SET archived_at = NULL, updated_at = ?1, row_version = row_version + 1 \
                     WHERE id = ?2 AND project_id = ?3 AND row_version = ?4 \
                       AND archived_at IS NOT NULL",
                    params![
                        &now_str,
                        prior.id.to_string(),
                        scope.project_id.to_string(),
                        prior.row_version,
                    ],
                )?
            } else {
                tx.execute(
                    "UPDATE issues \
                     SET archived_at = ?1, updated_at = ?1, row_version = row_version + 1 \
                     WHERE id = ?2 AND project_id = ?3 AND row_version = ?4 \
                       AND archived_at IS NULL",
                    params![
                        &now_str,
                        prior.id.to_string(),
                        scope.project_id.to_string(),
                        prior.row_version,
                    ],
                )?
            };
            if updated != 1 {
                return Err(stale_row_version(expected_row_version, prior.row_version));
            }

            let (event_op, semantic) = if restore {
                (
                    IssueEventOperationV1::Restored,
                    IssueSemanticRequestV1::new(IssueSemanticOperationV1::Restored {
                        issue_id: prior.id,
                        expected_row_version: prior.row_version,
                    }),
                )
            } else {
                (
                    IssueEventOperationV1::Archived,
                    IssueSemanticRequestV1::new(IssueSemanticOperationV1::Archived {
                        issue_id: prior.id,
                        expected_row_version: prior.row_version,
                    }),
                )
            };
            let _ = insert_seed_issue_event_tx(
                &tx,
                &next,
                event_op,
                session_id,
                Some(session_id),
                prior.row_version,
                &scoped_key,
                &semantic,
                now,
            )?;

            let raw_issue_json = serde_json::to_value(&next)?;
            let redacted_issue_json =
                redact_session_tokens_in_json_exhaustive(&raw_issue_json).unwrap_or(raw_issue_json);
            let receipt = ArchiveStateOpReceipt {
                digest,
                issue: redacted_issue_json,
                issue_id: next.id,
                display_number: next.display_number,
                row_version: next.row_version,
                archived_at: next.archived_at,
                updated_at: next.updated_at,
            };
            write_op_receipt_tx(&tx, &receipt_key, &receipt, now)?;
            tx.commit_noting_issue_board(scope.project_id)?;
            Ok((archive_state_response(&receipt, false), Some(scope.project_id)))
        })
        .await?;
    if let Some(project_id) = changed_project {
        daemon.bus.notify_issue_board_changed(project_id);
    }
    Ok(response)
}
