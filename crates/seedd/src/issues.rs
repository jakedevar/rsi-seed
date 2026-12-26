//! #9532: operator Issues workspace and to-dos served from the kept store.
//!
//! Outcomes 1 and 2 serve the 14 operator Issue workspace RPCs the terminal's
//! Issues workspace sends (`ListIssuesPage`, `GetIssueBoard`,
//! `GetIssueInProject`, `ListIssueDependencies`, `ListIssueEventsV2`,
//! `ListIssueHandoffs`, `CreateIssueV2`, `UpdateIssue`, `UpdateIssueStatusV2`,
//! `MoveIssue`, `ArchiveIssue`, `RestoreIssue`, `AddIssueDependency`,
//! `RemoveIssueDependency`) through the kept `rsid-store` and `rsid-store-dag`
//! accessors.
//!
//! Outcome 3 serves the operator to-do surface (`OperatorTodoList`,
//! `OperatorTodoClose`, `OperatorTodoReopen`, `OperatorTodoNote`) directly
//! from the `issues`, `issue_events`, and `issue_handoffs` tables, never
//! reading or writing the legacy `operator_todos` table. An Issue is a to-do
//! for the operator when `assignee = "operator"`.
//!
//! Every method here is operator-only; session-attributed callers are refused
//! before dispatch in `server::respond` and worker peers by `PeerScope`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, GetIssueBoardRequestV1,
    GetIssueInProjectRequestV1, IssueDependencyMutationRequestV1, IssueWorkspaceErrorCodeV1,
    ListIssueDependenciesRequestV1, ListIssueEventsV2RequestV1, ListIssueHandoffsRequestV1,
    ListIssuesPageRequestV1, MoveIssueRequestV1, NullablePatchV1, RestoreIssueRequestV1,
    UpdateIssueRequestV1, UpdateIssueStatusV2RequestV1,
};
use rsi_common::operator_todos::{
    OPERATOR_TODO_CLOSED, OPERATOR_TODO_INVALID_REQUEST, OPERATOR_TODO_LIST_LIMIT,
    OPERATOR_TODO_NOT_CLOSED, OPERATOR_TODO_NOT_FOUND, OPERATOR_TODO_OPERATOR,
    OPERATOR_TODO_SESSION_PREFIX, OperatorTodoCloseRequestV1, OperatorTodoCloseResultV1,
    OperatorTodoListRequestV1, OperatorTodoListResultV1, OperatorTodoNoteRequestV1,
    OperatorTodoNoteResultV1, OperatorTodoReopenRequestV1, OperatorTodoReopenResultV1,
    OperatorTodoStatusV1, OperatorTodoV1,
};
use rsi_common::rpc::RpcRequest;
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{
    Issue, IssueEventOperationV1, IssueSemanticOperationV1, IssueSemanticRequestV1, IssueStatus,
};
use rsid_core::error::{DaemonError, Result, issue_workspace_error};
use rsid_store::bus::BoardCommit;
use rsid_store::store::row_mappers::{IssueRow, map_issue_row};
use rsid_store::store::{Store, canonical_timestamp};
use rsid_store_dag::prelude::{IssueBoardStore, IssueWorkspaceStore};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::daemon::Daemon;

/// The `issues.assignee` value marking an Issue as an operator to-do.
pub const OPERATOR_TODO_ASSIGNEE: &str = OPERATOR_TODO_OPERATOR;

/// Every RPC method served by this module, routed through one arm in `server::handle`.
pub const METHODS: &[&str] = &[
    // Outcome 1: Issues workspace reads
    "ListIssuesPage",
    "GetIssueBoard",
    "GetIssueInProject",
    "ListIssueDependencies",
    "ListIssueEventsV2",
    "ListIssueHandoffs",
    // Outcome 2: Issues workspace writes
    "CreateIssueV2",
    "UpdateIssue",
    "UpdateIssueStatusV2",
    "MoveIssue",
    "ArchiveIssue",
    "RestoreIssue",
    "AddIssueDependency",
    "RemoveIssueDependency",
    // Outcome 3: Operator to-dos backed by Issues
    "OperatorTodoList",
    "OperatorTodoClose",
    "OperatorTodoReopen",
    "OperatorTodoNote",
];

const ISSUE_COLUMNS: &str = "id, project_id, display_number, title, body, status, priority, \
    labels, created_by_session_id, assignee, idea_id, source_event_id, source_finding_ref, \
    created_at, updated_at, closed_at, row_version, archived_at";

/// Open operator to-dos across all projects. `CROSS JOIN` pins `projects` as
/// the outer table and `issue_board_closed_window(project_id, status, archived_at, closed_at)`
/// seeks only unarchived `Open`/`InProgress` rows per project, never scanning
/// closed or archived history.
const OPEN_TODOS_SQL: &str = "SELECT i.id, i.project_id, i.display_number, i.title, i.body, \
    i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, \
    i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, \
    i.row_version, i.archived_at \
    FROM projects p \
    CROSS JOIN issues i INDEXED BY issue_board_closed_window \
      ON i.project_id = p.id \
     AND i.status IN ('Open', 'InProgress') \
     AND i.archived_at IS NULL \
    WHERE i.assignee = ?1 \
    ORDER BY COALESCE(i.priority, 3) ASC, i.created_at DESC, i.id ASC \
    LIMIT ?2";

/// Operator to-dos closed or cancelled at or after `?1`. Uses all four columns
/// of `issue_board_closed_window(project_id, status, archived_at, closed_at)`
/// per project, so historical closed Issues before `?1` are skipped in the index.
const RECENTLY_CLOSED_TODOS_SQL: &str = "SELECT i.id, i.project_id, i.display_number, i.title, \
    i.body, i.status, i.priority, i.labels, i.created_by_session_id, i.assignee, i.idea_id, \
    i.source_event_id, i.source_finding_ref, i.created_at, i.updated_at, i.closed_at, \
    i.row_version, i.archived_at \
    FROM projects p \
    CROSS JOIN issues i INDEXED BY issue_board_closed_window \
      ON i.project_id = p.id \
     AND i.status IN ('Closed', 'Cancelled') \
     AND i.archived_at IS NULL \
     AND i.closed_at >= ?1 \
    WHERE i.assignee = ?2 \
    ORDER BY i.closed_at DESC, i.id ASC \
    LIMIT ?3";

const DEFAULT_TODO_PRIORITY: u8 = 3;

/// Dispatch any method in [`METHODS`].
pub async fn handle(daemon: &Arc<Daemon>, request: &RpcRequest) -> Result<Value> {
    match request.method.as_str() {
        // Outcome 1: reads
        "ListIssuesPage" => workspace_call(
            daemon,
            &request.params,
            Store::list_issue_workspace_page as fn(&Store, &ListIssuesPageRequestV1) -> _,
        )
        .await
        .map_err(map_stale_cursor_to_invalid_request),
        "GetIssueBoard" => {
            workspace_call(
                daemon,
                &request.params,
                Store::get_issue_board as fn(&Store, &GetIssueBoardRequestV1) -> _,
            )
            .await
        }
        "GetIssueInProject" => {
            workspace_call(
                daemon,
                &request.params,
                Store::get_issue_workspace_in_project
                    as fn(&Store, &GetIssueInProjectRequestV1) -> _,
            )
            .await
        }
        "ListIssueDependencies" => {
            workspace_call(
                daemon,
                &request.params,
                Store::list_issue_workspace_dependencies
                    as fn(&Store, &ListIssueDependenciesRequestV1) -> _,
            )
            .await
        }
        "ListIssueEventsV2" => {
            workspace_call(
                daemon,
                &request.params,
                Store::list_issue_workspace_events as fn(&Store, &ListIssueEventsV2RequestV1) -> _,
            )
            .await
        }
        "ListIssueHandoffs" => {
            workspace_call(
                daemon,
                &request.params,
                Store::list_issue_workspace_handoffs
                    as fn(&Store, &ListIssueHandoffsRequestV1) -> _,
            )
            .await
        }
        // Outcome 2: writes
        // #9649: Scrub live session bearers at Seed's operator Issues write boundary before
        // #9649: calling `Store` so active turn tokens never persist into `issues`/`issue_events`.
        "CreateIssueV2" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_create_issue_request,
                Store::create_issue_workspace as fn(&Store, &CreateIssueV2RequestV1) -> _,
            )
            .await
        }
        "UpdateIssue" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_update_issue_request,
                Store::update_issue_workspace as fn(&Store, &UpdateIssueRequestV1) -> _,
            )
            .await
        }
        "UpdateIssueStatusV2" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_update_issue_status_request,
                Store::update_issue_status_workspace
                    as fn(&Store, &UpdateIssueStatusV2RequestV1) -> _,
            )
            .await
        }
        "MoveIssue" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_move_issue_request,
                Store::move_issue_on_board as fn(&Store, &MoveIssueRequestV1) -> _,
            )
            .await
        }
        "ArchiveIssue" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_archive_issue_request,
                Store::archive_issue_workspace as fn(&Store, &ArchiveIssueRequestV1) -> _,
            )
            .await
        }
        "RestoreIssue" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_restore_issue_request,
                Store::restore_issue_workspace as fn(&Store, &RestoreIssueRequestV1) -> _,
            )
            .await
        }
        "AddIssueDependency" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_issue_dep_request,
                Store::add_issue_dependency_workspace
                    as fn(&Store, &IssueDependencyMutationRequestV1) -> _,
            )
            .await
        }
        "RemoveIssueDependency" => {
            workspace_write_call(
                daemon,
                &request.params,
                redact_issue_dep_request,
                Store::remove_issue_dependency_workspace
                    as fn(&Store, &IssueDependencyMutationRequestV1) -> _,
            )
            .await
        }
        // Outcome 3: operator to-dos as Issues
        "OperatorTodoList" => operator_todo_list(daemon, &request.params).await,
        "OperatorTodoClose" => operator_todo_close(daemon, &request.params).await,
        "OperatorTodoReopen" => operator_todo_reopen(daemon, &request.params).await,
        "OperatorTodoNote" => operator_todo_note(daemon, &request.params).await,
        // #9624: panic-free METHOD_NOT_FOUND fallback matching live::handle.
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: serde_json::Value::Null,
        }),
    }
}

fn decode_issue_workspace_params<T: DeserializeOwned>(params: &Value) -> Result<T> {
    serde_json::from_value(params.clone()).map_err(|_| {
        issue_workspace_error(IssueWorkspaceErrorCodeV1::InvalidRequest, None, None, None)
    })
}

fn normalize_issue_workspace_failure(error: DaemonError) -> DaemonError {
    if matches!(error, DaemonError::StructuredRpc { .. }) {
        return error;
    }
    tracing::error!(error = %error, "Issue workspace RPC failed internally");
    DaemonError::Rpc("Issue workspace operation failed".to_string())
}

/// Match the reference daemon (`rpc.rs` `ListIssuesPage`): a stale or tampered
/// local list cursor surfaces as `InvalidRequest` on the local operator RPC.
fn map_stale_cursor_to_invalid_request(error: DaemonError) -> DaemonError {
    match error {
        DaemonError::StructuredRpc { ref data, .. }
            if data.get("code").and_then(Value::as_str) == Some("stale_cursor") =>
        {
            issue_workspace_error(IssueWorkspaceErrorCodeV1::InvalidRequest, None, None, None)
        }
        other => other,
    }
}

// #9649: Exhaustively redact live session bearers from operator Issue/to-do text fields.
fn redact_text(text: &str) -> String {
    redact_session_tokens_exhaustive(text).into_owned()
}

// #9649: Keep normal operator idempotency keys untouched; if one carries a live session bearer,
// #9649: replace it with a bounded deterministic SHA-256 key (`76 <= 128` bytes, zero plaintext).
fn sanitize_operator_idempotency_key(key: &str) -> String {
    if matches!(
        redact_session_tokens_exhaustive(key),
        std::borrow::Cow::Owned(_)
    ) {
        format!(
            "op-redacted:{}",
            hex::encode(Sha256::digest(key.as_bytes()))
        )
    } else {
        key.to_string()
    }
}

// #9649: Redact live session bearers from operator `CreateIssueV2RequestV1` before persisting.
fn redact_create_issue_request(req: &mut CreateIssueV2RequestV1) {
    req.title = redact_text(&req.title);
    req.body = redact_text(&req.body);
    req.labels = req.labels.iter().map(|l| redact_text(l)).collect();
    req.assignee = req.assignee.as_deref().map(redact_text);
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
}

// #9649: Redact live session bearers from operator `UpdateIssueRequestV1` before persisting.
fn redact_update_issue_request(req: &mut UpdateIssueRequestV1) {
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
    req.patch.title = req.patch.title.as_deref().map(redact_text);
    req.patch.body = req.patch.body.as_deref().map(redact_text);
    req.patch.labels = req
        .patch
        .labels
        .as_ref()
        .map(|labels| labels.iter().map(|l| redact_text(l)).collect());
    if let NullablePatchV1::Set(assignee) = &mut req.patch.assignee {
        *assignee = redact_text(assignee);
    }
}

// #9649: Redact live session bearers from operator `UpdateIssueStatusV2RequestV1` idempotency key.
fn redact_update_issue_status_request(req: &mut UpdateIssueStatusV2RequestV1) {
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
}

// #9649: Redact live session bearers from operator `MoveIssueRequestV1` idempotency key.
fn redact_move_issue_request(req: &mut MoveIssueRequestV1) {
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
}

// #9649: Redact live session bearers from operator `ArchiveIssueRequestV1` idempotency key.
fn redact_archive_issue_request(req: &mut ArchiveIssueRequestV1) {
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
}

// #9649: Redact live session bearers from operator `RestoreIssueRequestV1` idempotency key.
fn redact_restore_issue_request(req: &mut RestoreIssueRequestV1) {
    req.idempotency_key = sanitize_operator_idempotency_key(&req.idempotency_key);
}

// #9649: `IssueDependencyMutationRequestV1` carries only UUID fields (no free-text strings).
fn redact_issue_dep_request(_req: &mut IssueDependencyMutationRequestV1) {}

async fn workspace_call<P, R, F>(daemon: &Arc<Daemon>, params: &Value, call: F) -> Result<Value>
where
    P: DeserializeOwned + Send + 'static,
    R: Serialize + Send + 'static,
    F: FnOnce(&Store, &P) -> Result<R> + Send + 'static,
{
    let params: P = decode_issue_workspace_params(params)?;
    let result = daemon
        .read(move |store| call(store, &params).map_err(normalize_issue_workspace_failure))
        .await?;
    Ok(serde_json::to_value(result)?)
}

// #9649: Operator Issue workspace write wrapper redacting live bearers BEFORE calling `Store`
// #9649: and defensively scrubbing the serialized JSON response.
async fn workspace_write_call<P, R, S, F>(
    daemon: &Arc<Daemon>,
    params: &Value,
    scrub: S,
    call: F,
) -> Result<Value>
where
    P: DeserializeOwned + Send + 'static,
    R: Serialize + Send + 'static,
    S: FnOnce(&mut P),
    F: FnOnce(&Store, &P) -> Result<R> + Send + 'static,
{
    let mut params: P = decode_issue_workspace_params(params)?;
    scrub(&mut params);
    let result = daemon
        .read(move |store| call(store, &params).map_err(normalize_issue_workspace_failure))
        .await?;
    let mut value = serde_json::to_value(result)?;
    if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&value) {
        value = redacted;
    }
    Ok(value)
}

fn decode_todo_params<T: DeserializeOwned>(params: &Value) -> Result<T> {
    let params = if params.is_null() {
        serde_json::json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(params)
        .map_err(|_| DaemonError::InvalidParam(OPERATOR_TODO_INVALID_REQUEST.into()))
}

fn todo_refused(code: &'static str) -> DaemonError {
    DaemonError::InvalidParam(code.into())
}

const fn issue_status_to_todo(status: IssueStatus) -> OperatorTodoStatusV1 {
    match status {
        IssueStatus::Open | IssueStatus::InProgress => OperatorTodoStatusV1::Open,
        IssueStatus::Closed => OperatorTodoStatusV1::Done,
        IssueStatus::Cancelled => OperatorTodoStatusV1::Dismissed,
    }
}

fn issue_to_todo(issue: &Issue, closed_by: Option<String>) -> OperatorTodoV1 {
    let added_by = issue.created_by_session_id.map_or_else(
        || OPERATOR_TODO_OPERATOR.to_string(),
        |session_id| format!("{OPERATOR_TODO_SESSION_PREFIX}{session_id}"),
    );
    OperatorTodoV1 {
        id: issue.id,
        scope: format!("project:{}", issue.project_id),
        project_id: Some(issue.project_id),
        todo_key: format!("issue-{}", issue.display_number),
        title: issue.title.clone(),
        how: issue.body.clone(),
        commands: Vec::new(),
        link: Some(format!("issue:#{}", issue.display_number)),
        priority: issue.priority.unwrap_or(DEFAULT_TODO_PRIORITY),
        added_by,
        status: issue_status_to_todo(issue.status),
        evidence: None,
        evidence_observed: false,
        closed_by,
        created_at: issue.created_at,
        updated_at: issue.updated_at,
        closed_at: issue.closed_at,
    }
}

fn load_todo_issue(conn: &Connection, id: Uuid) -> Result<Issue> {
    let issue = conn
        .query_row(
            &format!("SELECT {ISSUE_COLUMNS} FROM issues WHERE id = ?1"),
            params![id.to_string()],
            map_issue_row,
        )
        .optional()?
        .map(IssueRow::into_issue)
        .transpose()?
        .ok_or_else(|| todo_refused(OPERATOR_TODO_NOT_FOUND))?;
    if issue.assignee.as_deref() != Some(OPERATOR_TODO_ASSIGNEE) {
        return Err(todo_refused(OPERATOR_TODO_NOT_FOUND));
    }
    Ok(issue)
}

/// Resolve who closed a terminal Issue from its latest `status_updated` event
/// via the `UNIQUE(issue_id, sequence)` index on `issue_events`.
fn latest_closer_label(conn: &Connection, issue_id: Uuid) -> Result<Option<String>> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT actor_kind, actor_session_id FROM issue_events \
             WHERE issue_id = ?1 AND operation = 'status_updated' \
             ORDER BY sequence DESC LIMIT 1",
            params![issue_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((kind, _)) if kind == "operator" => Some(OPERATOR_TODO_OPERATOR.to_string()),
        Some((kind, Some(session_id))) if kind == "session" || kind == "manager" => {
            Some(format!("{OPERATOR_TODO_SESSION_PREFIX}{session_id}"))
        }
        Some((kind, _)) if kind == "system" => Some("system".to_string()),
        _ => None,
    })
}

fn append_operator_handoff_tx(
    tx: &Transaction<'_>,
    issue: &Issue,
    key_prefix: &str,
    body: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let sequence: i64 = tx.query_row(
        "SELECT COALESCE(MAX(sequence), 0) + 1 FROM issue_handoffs WHERE issue_id = ?1",
        params![issue.id.to_string()],
        |row| row.get(0),
    )?;
    let idempotency_key = format!("{key_prefix}:{}", Uuid::new_v4());
    tx.execute(
        "INSERT INTO issue_handoffs \
            (issue_id, sequence, project_id, author_session_id, idempotency_key, body, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            issue.id.to_string(),
            sequence,
            issue.project_id.to_string(),
            Uuid::nil().to_string(),
            idempotency_key,
            body,
            canonical_timestamp(now),
        ],
    )?;
    Ok(())
}

fn query_open_todos(conn: &Connection, limit: usize) -> Result<(Vec<OperatorTodoV1>, bool)> {
    let fetch_limit = i64::try_from(limit.saturating_add(1))
        .map_err(|_| DaemonError::Store("todo list limit overflow".into()))?;
    let mut stmt = conn.prepare(OPEN_TODOS_SQL)?;
    let raw_rows = stmt
        .query_map(params![OPERATOR_TODO_ASSIGNEE, fetch_limit], map_issue_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut issues = raw_rows
        .into_iter()
        .map(IssueRow::into_issue)
        .collect::<Result<Vec<_>>>()?;
    let truncated = issues.len() > limit;
    if truncated {
        issues.pop();
    }
    let open = issues
        .iter()
        .map(|issue| issue_to_todo(issue, None))
        .collect();
    Ok((open, truncated))
}

fn query_recently_closed_todos(
    conn: &Connection,
    closed_since: DateTime<Utc>,
    limit: usize,
) -> Result<(Vec<OperatorTodoV1>, bool)> {
    let fetch_limit = i64::try_from(limit.saturating_add(1))
        .map_err(|_| DaemonError::Store("todo list limit overflow".into()))?;
    let since = canonical_timestamp(closed_since);
    let mut stmt = conn.prepare(RECENTLY_CLOSED_TODOS_SQL)?;
    let raw_rows = stmt
        .query_map(
            params![since, OPERATOR_TODO_ASSIGNEE, fetch_limit],
            map_issue_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut issues = raw_rows
        .into_iter()
        .map(IssueRow::into_issue)
        .collect::<Result<Vec<_>>>()?;
    let truncated = issues.len() > limit;
    if truncated {
        issues.pop();
    }
    let mut recently_closed = Vec::with_capacity(issues.len());
    for issue in &issues {
        let closer = latest_closer_label(conn, issue.id)?;
        recently_closed.push(issue_to_todo(issue, closer));
    }
    Ok((recently_closed, truncated))
}

async fn operator_todo_list(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let request: OperatorTodoListRequestV1 = decode_todo_params(params)?;
    let result = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Deferred)?;
            let (open, open_truncated) = query_open_todos(&tx, OPERATOR_TODO_LIST_LIMIT)?;
            let (recently_closed, closed_truncated) = match request.closed_since {
                Some(since) => query_recently_closed_todos(&tx, since, OPERATOR_TODO_LIST_LIMIT)?,
                None => (Vec::new(), false),
            };
            tx.commit()?;
            Ok(OperatorTodoListResultV1 {
                open,
                recently_closed,
                truncated: open_truncated || closed_truncated,
            })
        })
        .await?;
    Ok(serde_json::to_value(result)?)
}

async fn operator_todo_close(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let request: OperatorTodoCloseRequestV1 = decode_todo_params(params)?;
    request.validate().map_err(todo_refused)?;
    let target_status = match request.status {
        OperatorTodoStatusV1::Done => IssueStatus::Closed,
        OperatorTodoStatusV1::Dismissed => IssueStatus::Cancelled,
        OperatorTodoStatusV1::Open => return Err(todo_refused(OPERATOR_TODO_INVALID_REQUEST)),
    };
    // #9649: Scrub live session bearers from operator close note before writing `issue_events`/`issue_handoffs`.
    let trimmed_note = request.note.as_deref().map(|n| redact_text(n.trim()));
    let todo_id = request.todo_id;
    let todo = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let prior = load_todo_issue(&tx, todo_id)?;
            if prior.archived_at.is_some() {
                return Err(todo_refused(OPERATOR_TODO_CLOSED));
            }
            if prior.status.is_terminal() {
                let closer = latest_closer_label(&tx, prior.id)?;
                if prior.status == target_status
                    && closer.as_deref() == Some(OPERATOR_TODO_OPERATOR)
                {
                    tx.commit()?;
                    return Ok(issue_to_todo(&prior, closer));
                }
                return Err(todo_refused(OPERATOR_TODO_CLOSED));
            }
            let now = Utc::now();
            let mut next = prior.clone();
            next.status = target_status;
            next.closed_at = prior.closed_at.or(Some(now));
            next.updated_at = now;
            next.row_version += 1;
            let semantic = IssueSemanticRequestV1::new(IssueSemanticOperationV1::StatusUpdated {
                issue_id: prior.id,
                expected_row_version: prior.row_version,
                status: target_status,
                note: trimmed_note.clone(),
            });
            let idempotency_key = format!("operator-todo-close:{}", Uuid::new_v4());
            let mutation = Store::operator_issue_projection_cas_tx(
                &tx,
                &prior,
                &next,
                IssueEventOperationV1::StatusUpdated,
                semantic,
                &idempotency_key,
                "seed-rpc:OperatorTodoClose",
            )?;
            if let Some(note) = trimmed_note.as_deref() {
                append_operator_handoff_tx(&tx, &mutation.issue, "operator-todo-close", note, now)?;
            }
            tx.commit_noting_issue_board(prior.project_id)?;
            Ok(issue_to_todo(
                &mutation.issue,
                Some(OPERATOR_TODO_OPERATOR.to_string()),
            ))
        })
        .await?;
    Ok(serde_json::to_value(OperatorTodoCloseResultV1 { todo })?)
}

async fn operator_todo_reopen(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let request: OperatorTodoReopenRequestV1 = decode_todo_params(params)?;
    request.validate().map_err(todo_refused)?;
    let todo_id = request.todo_id;
    let todo = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let prior = load_todo_issue(&tx, todo_id)?;
            if prior.archived_at.is_some() {
                return Err(todo_refused(OPERATOR_TODO_CLOSED));
            }
            if !prior.status.is_terminal() {
                return Err(todo_refused(OPERATOR_TODO_NOT_CLOSED));
            }
            let now = Utc::now();
            let mut next = prior.clone();
            next.status = IssueStatus::Open;
            next.closed_at = None;
            next.updated_at = now;
            next.row_version += 1;
            let semantic = IssueSemanticRequestV1::new(IssueSemanticOperationV1::StatusUpdated {
                issue_id: prior.id,
                expected_row_version: prior.row_version,
                status: IssueStatus::Open,
                note: None,
            });
            let idempotency_key = format!("operator-todo-reopen:{}", Uuid::new_v4());
            let mutation = Store::operator_issue_projection_cas_tx(
                &tx,
                &prior,
                &next,
                IssueEventOperationV1::StatusUpdated,
                semantic,
                &idempotency_key,
                "seed-rpc:OperatorTodoReopen",
            )?;
            tx.commit_noting_issue_board(prior.project_id)?;
            Ok(issue_to_todo(&mutation.issue, None))
        })
        .await?;
    Ok(serde_json::to_value(OperatorTodoReopenResultV1 {
        todo,
        deduplicated: false,
    })?)
}

async fn operator_todo_note(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let request: OperatorTodoNoteRequestV1 = decode_todo_params(params)?;
    request.validate().map_err(todo_refused)?;
    let todo_id = request.todo_id;
    // #9649: Scrub live session bearers from operator note before writing `issue_handoffs`.
    let note = redact_text(request.note.trim());
    let todo = daemon
        .read(move |store| {
            let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
            let issue = load_todo_issue(&tx, todo_id)?;
            if issue.archived_at.is_some() || issue.status.is_terminal() {
                return Err(todo_refused(OPERATOR_TODO_CLOSED));
            }
            append_operator_handoff_tx(&tx, &issue, "operator-todo-note", &note, Utc::now())?;
            tx.commit()?;
            Ok(issue_to_todo(&issue, None))
        })
        .await?;
    Ok(serde_json::to_value(OperatorTodoNoteResultV1 { todo })?)
}
