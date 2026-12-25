use crate::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::canvas::{
    CanvasDeleteReceiptV1, CanvasDeleteRequestV1, CanvasError, CanvasHistoryPageV1,
    CanvasHistoryRequestV1, CanvasItemV1, CanvasKindV1, CanvasPublishReceiptV1,
    PROJECT_MAP_AUTHOR_ID, ValidatedCanvas, project_map_key,
};
use rsi_common::rpc::{AgentGetIssueRequestV1, INTERNAL_ERROR, INVALID_PARAMS};
use rsi_common::types::{ConversationEvent, EventType};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

const PROJECT_ITEMS: i64 = 512;
const PROJECT_BYTES: i64 = 64 * 1024 * 1024;
const HUB_BYTES: i64 = 1024 * 1024 * 1024;

pub fn canvas_error(code: CanvasError) -> DaemonError {
    DaemonError::StructuredRpc {
        rpc_code: if code == CanvasError::StorageFailure {
            INTERNAL_ERROR
        } else {
            INVALID_PARAMS
        },
        message: code.code().into(),
        data: serde_json::json!({"code": code.code()}),
    }
}

fn storage_error(error: DaemonError) -> DaemonError {
    match error {
        DaemonError::StructuredRpc { .. } => error,
        _ => canvas_error(CanvasError::StorageFailure),
    }
}

#[rsid_store_ext::store_ext(CanvasStore)]
impl Store {
    pub fn publish_canvas(
        &self,
        caller: Uuid,
        sequence: i32,
        input: &ValidatedCanvas,
    ) -> Result<(CanvasPublishReceiptV1, Option<ConversationEvent>)> {
        self.publish_canvas_transaction(caller, sequence, input)
            .map_err(storage_error)
    }

    fn publish_canvas_transaction(
        &self,
        caller: Uuid,
        sequence: i32,
        input: &ValidatedCanvas,
    ) -> Result<(CanvasPublishReceiptV1, Option<ConversationEvent>)> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let caller_id = caller.to_string();
        let project: Uuid = tx
            .query_row(
                "SELECT p.id FROM sessions s JOIN projects p ON p.id = s.project_id
                 WHERE s.id = ?1 AND s.status IN ('Starting','Running','WaitingApproval')
                   AND s.session_kind NOT IN ('Group','Epic')",
                [&caller_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|id| Uuid::parse_str(&id).ok())
            .ok_or_else(|| canvas_error(CanvasError::OutOfScope))?;

        let issue_id = input.issue_id().map(|id| id.to_string());
        if let Some(issue) = input.issue_id() {
            let request = AgentGetIssueRequestV1 {
                issue_id: Some(issue),
                ..Default::default()
            };
            let in_scope = matches!(
                Self::agent_get_issue_scope_tx(&tx, caller, &request),
                Ok((authorized_project, id)) if authorized_project == project && id == issue
            );
            if !in_scope
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM issues WHERE project_id = ?1 AND id = ?2)",
                    params![project.to_string(), issue_id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Err(canvas_error(CanvasError::OutOfScope));
            }
        }
        let key = input.idempotency_key().to_string();
        let project_id = project.to_string();
        let prior = tx
            .query_row(
                "SELECT id, created_at, sha256,
                        (project_id = ?3 AND kind = ?4 AND issue_id IS ?5
                         AND title_sha256 = ?6 AND sha256 = ?7 AND byte_length = ?8)
                 FROM canvas_items WHERE source_session_id = ?1 AND idempotency_key = ?2",
                params![
                    caller_id,
                    key,
                    project_id,
                    input.kind().as_str(),
                    issue_id,
                    input.title_sha256(),
                    input.sha256(),
                    input.payload().len() as i64,
                ],
                |row| {
                    Ok((
                        canvas_uuid(row, 0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((item_id, created_at, sha256, matches)) = prior {
            if !matches {
                return Err(canvas_error(CanvasError::IdempotencyConflict));
            }
            return Ok((
                CanvasPublishReceiptV1 {
                    item_id,
                    created_at,
                    sha256,
                    deduplicated: true,
                },
                None,
            ));
        }
        let byte_length = input.payload().len() as i64;
        reserve_agent_canvas_bytes(&tx, &project_id, byte_length)?;

        let item_id = Uuid::new_v4();
        let mut event = ConversationEvent {
            id: 0,
            session_id: caller,
            sequence,
            event_type: EventType::CanvasPublished,
            role: None,
            created_at: Utc::now(),
            content: item_id.to_string(),
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        };
        event.id = Self::insert_event_in_transaction(&tx, &event, None)?;
        let created_at = event.created_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "INSERT INTO canvas_items
             (id, project_id, source_session_id, issue_id, idempotency_key, conversation_event_id,
              kind, version, title, title_sha256, byte_length, sha256, payload, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,1,?8,?9,?10,?11,?12,?13)",
            params![
                item_id.to_string(),
                project_id,
                caller_id,
                issue_id,
                key,
                event.id,
                input.kind().as_str(),
                input.title(),
                input.title_sha256(),
                byte_length,
                input.sha256(),
                input.payload(),
                created_at,
            ],
        )?;
        tx.commit()?;
        Ok((
            CanvasPublishReceiptV1 {
                item_id,
                created_at,
                sha256: input.sha256().into(),
                deduplicated: false,
            },
            Some(event),
        ))
    }

    pub fn replace_project_map_canvas(
        &self,
        project_id: Uuid,
        input: &ValidatedCanvas,
    ) -> Result<ProjectMapWrite> {
        self.replace_project_map_transaction(project_id, input)
            .map_err(storage_error)
    }

    fn replace_project_map_transaction(
        &self,
        project_id: Uuid,
        input: &ValidatedCanvas,
    ) -> Result<ProjectMapWrite> {
        if project_id.is_nil()
            || input.idempotency_key() != project_map_key(project_id)
            || input.issue_id().is_some()
        {
            return Err(canvas_error(CanvasError::OutOfScope));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let project = project_id.to_string();
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
            [&project],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(canvas_error(CanvasError::OutOfScope));
        }
        let author = PROJECT_MAP_AUTHOR_ID.to_string();
        let key = input.idempotency_key().to_string();
        let prior: Option<(Uuid, String, i64, bool, String)> = tx
            .query_row(
                "SELECT id, sha256, byte_length, deleted_at IS NOT NULL, project_id
                 FROM canvas_items WHERE source_session_id = ?1 AND idempotency_key = ?2",
                params![author, key],
                |row| {
                    Ok((
                        canvas_uuid(row, 0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let byte_length = input.payload().len() as i64;
        let created_at = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let Some((item_id, sha256, old_bytes, deleted, owner)) = prior else {
            reserve_hub_canvas_bytes(&tx, 0, byte_length)?;
            let event_id: i64 = tx.query_row(
                "SELECT COALESCE(MIN(conversation_event_id) - 1, 9223372036854775807)
                 FROM canvas_items WHERE source_session_id = ?1",
                [&author],
                |row| row.get(0),
            )?;
            let item_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO canvas_items
                 (id, project_id, source_session_id, issue_id, idempotency_key, conversation_event_id,
                  kind, version, title, title_sha256, byte_length, sha256, payload, created_at)
                 VALUES (?1,?2,?3,NULL,?4,?5,?6,1,?7,?8,?9,?10,?11,?12)",
                params![
                    item_id.to_string(),
                    project,
                    author,
                    key,
                    event_id,
                    input.kind().as_str(),
                    input.title(),
                    input.title_sha256(),
                    byte_length,
                    input.sha256(),
                    input.payload(),
                    created_at,
                ],
            )?;
            tx.commit()?;
            return Ok(ProjectMapWrite::Created(item_id));
        };
        if owner != project {
            return Err(canvas_error(CanvasError::IdempotencyConflict));
        }
        if sha256 == input.sha256() {
            return Ok(if deleted {
                ProjectMapWrite::KeptDeleted(item_id)
            } else {
                ProjectMapWrite::Unchanged(item_id)
            });
        }
        let active_bytes = if deleted { 0 } else { old_bytes };
        reserve_hub_canvas_bytes(&tx, active_bytes, byte_length)?;
        tx.execute(
            "UPDATE canvas_items
             SET kind = ?2, title = ?3, title_sha256 = ?4, byte_length = ?5, sha256 = ?6,
                 payload = ?7, created_at = ?8, deleted_at = NULL
             WHERE id = ?1",
            params![
                item_id.to_string(),
                input.kind().as_str(),
                input.title(),
                input.title_sha256(),
                byte_length,
                input.sha256(),
                input.payload(),
                created_at,
            ],
        )?;
        tx.commit()?;
        Ok(ProjectMapWrite::Replaced(item_id))
    }

    pub fn canvas_history(&self, request: &CanvasHistoryRequestV1) -> Result<CanvasHistoryPageV1> {
        self.canvas_history_page(request).map_err(storage_error)
    }

    fn canvas_history_page(&self, request: &CanvasHistoryRequestV1) -> Result<CanvasHistoryPageV1> {
        let limit = usize::from(request.page_size().map_err(canvas_error)?);
        let mut statement = self.conn.prepare(
            "SELECT sequence, id, project_id, source_session_id, issue_id,
                    title, kind, version, byte_length, sha256, created_at
             FROM canvas_items WHERE project_id = ?1 AND deleted_at IS NULL AND sequence <= ?2
             ORDER BY sequence DESC LIMIT ?3",
        )?;
        let mut items = statement
            .query_map(
                params![
                    request.project_id.to_string(),
                    request.before_sequence.map_or(i64::MAX, |n| n - 1),
                    limit + 1
                ],
                |row| {
                    let kind = match row.get::<_, String>(6)?.as_str() {
                        "html" => CanvasKindV1::Html,
                        "graph3d" => CanvasKindV1::Graph3d,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    let issue_id = row
                        .get::<_, Option<String>>(4)?
                        .map(|id| Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery))
                        .transpose()?;
                    Ok((
                        row.get(0)?,
                        CanvasItemV1 {
                            id: canvas_uuid(row, 1)?,
                            project_id: canvas_uuid(row, 2)?,
                            source_session_id: canvas_uuid(row, 3)?,
                            issue_id,
                            title: row.get(5)?,
                            kind,
                            version: row.get(7)?,
                            content_type: kind.content_type().into(),
                            byte_length: row.get(8)?,
                            sha256: row.get(9)?,
                            created_at: row.get(10)?,
                        },
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<(i64, CanvasItemV1)>>>()?;
        let next_before_sequence = if items.len() > limit {
            items.pop();
            items.last().map(|(sequence, _)| *sequence)
        } else {
            None
        };
        Ok(CanvasHistoryPageV1 {
            items: items.into_iter().map(|(_, item)| item).collect(),
            next_before_sequence,
        })
    }

    pub fn delete_canvas(&self, request: &CanvasDeleteRequestV1) -> Result<CanvasDeleteReceiptV1> {
        self.delete_canvas_transaction(request, None)
            .map_err(storage_error)
    }

    pub fn delete_canvas_with_key(
        &self,
        request: &CanvasDeleteRequestV1,
        key: Uuid,
    ) -> Result<CanvasDeleteReceiptV1> {
        self.delete_canvas_transaction(request, Some(key))
            .map_err(storage_error)
    }

    fn delete_canvas_transaction(
        &self,
        request: &CanvasDeleteRequestV1,
        key: Option<Uuid>,
    ) -> Result<CanvasDeleteReceiptV1> {
        if request.project_id.is_nil()
            || request.item_id.is_nil()
            || key.is_some_and(|key| key.is_nil())
        {
            return Err(canvas_error(CanvasError::InvalidContent));
        }
        // #8510: S8, the statements page is the daemon's own item and nobody deletes it.
        if request.item_id == rsi_common::statements::page_item_id(request.project_id) {
            return Err(canvas_error(CanvasError::OutOfScope));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id = request.item_id.to_string();
        let project = request.project_id.to_string();
        if let Some(key) = key {
            let replay: Option<(String, String, bool)> = tx
                .query_row(
                    "SELECT item_id, deleted_at, deduplicated FROM canvas_delete_receipts
                 WHERE project_id = ?1 AND idempotency_key = ?2",
                    params![project, key.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((item_id, deleted_at, deduplicated)) = replay {
                if item_id != id {
                    return Err(canvas_error(CanvasError::IdempotencyConflict));
                }
                return Ok(CanvasDeleteReceiptV1 {
                    item_id: request.item_id,
                    deleted_at,
                    deduplicated,
                });
            }
        }
        let (prior, bytes): (Option<String>, i64) = tx.query_row(
            "SELECT deleted_at, byte_length FROM canvas_items WHERE id = ?1 AND project_id = ?2",
            params![id, project],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| canvas_error(CanvasError::NotFound))?;
        let (deleted_at, deduplicated) = if let Some(prior) = prior {
            (prior, true)
        } else {
            let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            tx.execute(
                "UPDATE canvas_items SET deleted_at = ?3, title = NULL, payload = NULL
                 WHERE id = ?1 AND project_id = ?2 AND deleted_at IS NULL",
                params![id, project, timestamp],
            )?;
            tx.execute(
                "UPDATE canvas_usage SET active_bytes = active_bytes - ?1 WHERE singleton = 1",
                [bytes],
            )?;
            (timestamp, false)
        };
        if let Some(key) = key {
            tx.execute(
                "INSERT INTO canvas_delete_receipts
                 (project_id, idempotency_key, item_id, deleted_at, deduplicated)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![project, key.to_string(), id, deleted_at, deduplicated],
            )?;
        }
        tx.commit()?;
        Ok(CanvasDeleteReceiptV1 {
            item_id: request.item_id,
            deleted_at,
            deduplicated,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectMapWrite {
    Created(Uuid),
    Replaced(Uuid),
    Unchanged(Uuid),
    KeptDeleted(Uuid),
}

impl ProjectMapWrite {
    pub const fn item_id(self) -> Uuid {
        match self {
            Self::Created(id)
            | Self::Replaced(id)
            | Self::Unchanged(id)
            | Self::KeptDeleted(id) => id,
        }
    }
}

fn reserve_agent_canvas_bytes(tx: &Transaction<'_>, project: &str, added: i64) -> Result<()> {
    let (count, bytes): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(byte_length),0)
         FROM canvas_items
         WHERE project_id = ?1 AND deleted_at IS NULL AND source_session_id <> ?2",
        params![project, PROJECT_MAP_AUTHOR_ID.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count >= PROJECT_ITEMS || bytes + added > PROJECT_BYTES {
        return Err(canvas_error(CanvasError::StorageFull));
    }
    reserve_hub_canvas_bytes(tx, 0, added)
}

fn reserve_hub_canvas_bytes(tx: &Transaction<'_>, released: i64, added: i64) -> Result<()> {
    if tx.execute(
        "UPDATE canvas_usage SET active_bytes = active_bytes + ?1
         WHERE singleton = 1 AND active_bytes + ?1 <= ?2",
        params![added - released, HUB_BYTES],
    )? != 1
    {
        return Err(canvas_error(CanvasError::StorageFull));
    }
    Ok(())
}

fn canvas_uuid(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&row.get::<_, String>(index)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

#[cfg(test)]
#[path = "canvas_tests.rs"]
mod tests;
