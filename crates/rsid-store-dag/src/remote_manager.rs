//! Store reads behind the RSI Remote API v2 manager routes (#2962): which
//! sessions are the manager seats of a project, and a seat's conversation
//! newest-first. Read only; the daemon (`remote_read/manager_v2.rs`) owns
//! admission, project authorization and the message write.

use super::Store;
use crate::error::Result;
use rsi_common::remote_manager_v2::{
    CONVERSATION_PREVIEW_BYTES, CONVERSATION_TEXT_BYTES, IDEMPOTENCY_PREFIX, ItemKindV2,
    MessagePartV2, SeatRoleV2,
};
use rusqlite::params;
use uuid::Uuid;

/// One conversation row of a manager seat, already classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConversationRow {
    pub id: i64,
    pub sequence: i32,
    /// True for an assistant message (the manager's own words).
    pub assistant: bool,
    /// True for a user-role message the operator queued and the daemon
    /// delivered (`metadata.source == "operator"`).
    pub operator: bool,
    pub operator_message_id: Option<Uuid>,
    /// The phone-chosen idempotency key of that operator message, when the
    /// message came through the Remote API.
    pub idempotency_key: Option<Uuid>,
    /// `Message`, `ToolUse` or `ToolResult`.
    pub kind: rsi_common::remote_manager_v2::ItemKindV2,
    pub tool_name: Option<String>,
    /// The provider call id, only when it fits the wire bound.
    pub tool_use_id: Option<String>,
    pub content: String,
    pub content_cut: bool,
    pub created_at: String,
    pub canvas_event: bool,
}

pub fn project_conversation_row(
    row: RemoteConversationRow,
    canvas: Option<rsi_common::remote_canvas_v2::CanvasCardV2>,
) -> rsi_common::remote_manager_v2::ConversationItemV2 {
    use rsi_common::remote_manager_v2::{ConversationItemV2, SpeakerV2};
    let limit = if row.assistant || row.operator {
        CONVERSATION_TEXT_BYTES
    } else {
        CONVERSATION_PREVIEW_BYTES
    };
    let mut end = row.content.len().min(limit);
    while !row.content.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = row.content_cut || end < row.content.len();
    let text = row.content[..end].to_owned();
    ConversationItemV2 {
        id: row.id.to_string(),
        sequence: row.sequence,
        speaker: if row.operator {
            SpeakerV2::Operator
        } else if row.assistant || row.kind != ItemKindV2::Message {
            SpeakerV2::Manager
        } else {
            SpeakerV2::System
        },
        text: if row.canvas_event {
            String::new()
        } else {
            text
        },
        truncated: if row.canvas_event { false } else { truncated },
        created_at: row.created_at,
        operator_message_id: row.operator_message_id,
        kind: row.kind,
        tool_name: row.tool_name,
        tool_use_id: row.tool_use_id,
        idempotency_key: row.idempotency_key,
        canvas,
    }
}

fn text_slice(bytes: &[u8], limit: usize) -> (String, bool) {
    let slice = &bytes[..bytes.len().min(limit)];
    match std::str::from_utf8(slice) {
        Ok(text) => (text.to_owned(), bytes.len() > limit),
        Err(error) => (
            String::from_utf8_lossy(&slice[..error.valid_up_to()]).into_owned(),
            true,
        ),
    }
}

fn live(status: rsi_common::types::SessionStatus) -> bool {
    !matches!(
        status,
        rsi_common::types::SessionStatus::Archived | rsi_common::types::SessionStatus::Deleted
    )
}

#[rsid_store_ext::store_ext(RemoteManagerStore)]
impl Store {
    fn session_is_live(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .get_session(id)?
            .is_some_and(|session| live(session.status)))
    }

    /// The live project-manager seat of `project`: the appointment's current
    /// session when its grant is unrevoked and the session is not archived.
    pub fn remote_project_manager_seat(&self, project: Uuid) -> Result<Option<Uuid>> {
        self.on_call_project_manager_seat(project)
    }

    /// The portfolio ("global") seat covering `project`: the root-most active
    /// node whose current seat session is live. Revoked nodes never count.
    pub fn remote_global_manager_seat(&self, project: Uuid) -> Result<Option<Uuid>> {
        for coverage in self.portfolio_chain_for_project(project)? {
            let Some(node) = self.get_portfolio_node(coverage.node_id)? else {
                continue;
            };
            if node.state != "active" {
                continue;
            }
            let seat = node.grant.seat_session_id;
            if self.session_is_live(seat)? {
                return Ok(Some(seat));
            }
        }
        Ok(None)
    }

    /// The role `seat` holds for `project` right now, or `None` when it is
    /// neither the project's current manager seat nor the covering global
    /// seat. A rotated-out predecessor is `None`: the phone re-lists seats.
    pub fn remote_manager_seat_role(
        &self,
        project: Uuid,
        seat: Uuid,
    ) -> Result<Option<SeatRoleV2>> {
        if self.remote_project_manager_seat(project)? == Some(seat) {
            return Ok(Some(SeatRoleV2::ProjectManager));
        }
        if self.remote_global_manager_seat(project)? == Some(seat) {
            return Ok(Some(SeatRoleV2::GlobalManager));
        }
        Ok(None)
    }

    /// Up to `limit` conversation items of `session`, newest first,
    /// strictly before `before` (`(sequence, event id)`) when given, plus
    /// whether older ones remain. User-role and assistant-role `Message`
    /// events plus `ToolUse` and `ToolResult` events (#3797; the tool input
    /// column is never read). Provider diagnostics are not the manager's
    /// words and are skipped. The session must be neither archived nor
    /// deleted, so it is never in cold storage.
    pub fn remote_manager_events_before(
        &self,
        session: Uuid,
        before: Option<(i32, i64)>,
        limit: u32,
        canvas_project: Option<Uuid>,
        part: Option<&MessagePartV2>,
    ) -> Result<(Vec<RemoteConversationRow>, bool)> {
        let fetch = if part.is_some() {
            1
        } else {
            i64::from(limit) + 1
        };
        let (anchor_sequence, anchor_id) = match before {
            Some((sequence, id)) => (Some(i64::from(sequence)), id),
            None => (None, 0),
        };
        let select = concat!(
            "SELECT e.id, e.sequence, e.role, coalesce(substr(CAST(e.content AS BLOB),?6+1,",
            "1+CASE WHEN e.event_type='Message' THEN ?7 ELSE ?8 END),x''), e.created_at, e.metadata, ",
            "e.event_type, ",
            "CASE WHEN length(CAST(e.tool_name AS BLOB))<=256 THEN e.tool_name END, ",
            "CASE WHEN length(CAST(e.tool_use_id AS BLOB))<=256 THEN e.tool_use_id END, ",
            "(SELECT m.idempotency_key FROM operator_messages m ",
            "WHERE m.session_id=e.session_id AND m.id=CASE WHEN json_valid(e.metadata) ",
            "THEN json_extract(e.metadata,'$.operator_message_id') END) ",
            "FROM conversation_events e JOIN sessions s ON s.id=e.session_id ",
            "WHERE e.session_id=?1 AND s.status NOT IN ('Archived','Deleted') ",
            "AND ((e.event_type='Message' AND e.role IN ('User','Assistant')) ",
            "OR e.event_type IN ('ToolUse','ToolResult') OR (e.event_type='CanvasPublished' AND ?5 IS NOT NULL AND EXISTS ",
            "(SELECT 1 FROM canvas_items c WHERE c.conversation_event_id=e.id AND c.source_session_id=e.session_id AND c.project_id=?5))) ",
            "AND (e.metadata IS NULL OR NOT json_valid(e.metadata) ",
            "OR COALESCE(json_extract(e.metadata,'$.provider_diagnostic'),0)!=1) ",
            "AND (?2 IS NULL OR e.sequence<?2 OR (e.sequence=?2 AND e.id<?3)) ",
        );
        let query = if part.is_some() {
            format!("{select} AND e.id=?9 AND e.event_type='Message' LIMIT ?4")
        } else {
            format!("{select} AND ?9 IS NULL ORDER BY e.sequence DESC, e.id DESC LIMIT ?4")
        };
        let mut statement = self.conn.prepare(&query)?;
        let mut rows = statement
            .query_map(
                params![
                    session.to_string(),
                    anchor_sequence,
                    anchor_id,
                    fetch,
                    canvas_project.map(|id| id.to_string()),
                    part.map_or(0, |part| part.offset),
                    CONVERSATION_TEXT_BYTES as i64,
                    CONVERSATION_PREVIEW_BYTES as i64,
                    part.map(|part| part.id)
                ],
                |row| {
                    let event_type = row.get::<_, String>(6)?;
                    let limit = if event_type == "Message" {
                        CONVERSATION_TEXT_BYTES
                    } else {
                        CONVERSATION_PREVIEW_BYTES
                    };
                    let (content, content_cut) = text_slice(&row.get::<_, Vec<u8>>(3)?, limit);
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i32>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        content,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        content_cut,
                        event_type,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_more = rows.len() as i64 > i64::from(limit);
        rows.truncate(limit as usize);
        let rows = rows
            .into_iter()
            .map(
                |(
                    id,
                    sequence,
                    role,
                    content,
                    created_at,
                    metadata,
                    content_cut,
                    event_type,
                    tool_name,
                    tool_use_id,
                    idempotency_key,
                )| {
                    let kind = match event_type.as_str() {
                        "ToolUse" => ItemKindV2::ToolUse,
                        "ToolResult" => ItemKindV2::ToolResult,
                        _ => ItemKindV2::Message,
                    };
                    let message = kind == ItemKindV2::Message;
                    let role = role.unwrap_or_default();
                    let metadata = metadata
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
                    let operator = message
                        && role == "User"
                        && metadata
                            .as_ref()
                            .and_then(|value| value.get("source"))
                            .and_then(serde_json::Value::as_str)
                            == Some(rsi_common::types::OPERATOR_EVENT_SOURCE);
                    let operator_message_id = metadata
                        .as_ref()
                        .and_then(|value| value.get("operator_message_id"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|raw| Uuid::parse_str(raw).ok())
                        .filter(|_| operator);
                    let idempotency_key = idempotency_key
                        .as_deref()
                        .and_then(|key| key.strip_prefix(IDEMPOTENCY_PREFIX))
                        .and_then(|raw| Uuid::parse_str(raw).ok())
                        .filter(|_| operator_message_id.is_some());
                    RemoteConversationRow {
                        id,
                        sequence,
                        assistant: message && role == "Assistant",
                        operator,
                        operator_message_id,
                        idempotency_key,
                        kind,
                        tool_name: tool_name.filter(|name| !name.is_empty() && !message),
                        tool_use_id: tool_use_id.filter(|id| !id.is_empty() && !message),
                        content,
                        content_cut,
                        created_at,
                        canvas_event: event_type == "CanvasPublished",
                    }
                },
            )
            .collect();
        Ok((rows, has_more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_text_respects_utf8_boundaries_and_source_truncation() {
        use rsi_common::remote_manager_v2::CONVERSATION_TEXT_BYTES;
        let row = RemoteConversationRow {
            id: 1,
            sequence: 1,
            assistant: true,
            operator: false,
            operator_message_id: None,
            idempotency_key: None,
            kind: ItemKindV2::Message,
            tool_name: None,
            tool_use_id: None,
            content: "é".repeat(CONVERSATION_TEXT_BYTES),
            content_cut: false,
            created_at: String::new(),
            canvas_event: false,
        };
        let projected = project_conversation_row(row.clone(), None);
        assert!(projected.truncated);
        assert!(projected.text.len() <= CONVERSATION_TEXT_BYTES);
        assert!(projected.text.chars().all(|c| c == 'é'));
        let tool = RemoteConversationRow {
            kind: ItemKindV2::ToolResult,
            assistant: false,
            ..row.clone()
        };
        let preview = project_conversation_row(tool, None);
        assert!(preview.truncated);
        assert_eq!(preview.text.len(), CONVERSATION_PREVIEW_BYTES);
        let short = RemoteConversationRow {
            content: "short".into(),
            content_cut: true,
            ..row
        };
        let projected = project_conversation_row(short, None);
        assert_eq!(projected.text, "short");
        assert!(projected.truncated);
    }

    fn seat_with_events() -> (Store, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        let session = rsid_store::test_support::test_session(id, "/tmp/remote-manager".into());
        store.insert_session(&session).unwrap();
        for (sequence, event_type, role, content) in [
            (1, "Message", "User", "first"),
            (2, "Message", "Assistant", "second"),
            (3, "ToolUse", "Assistant", "third"),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO conversation_events(session_id, sequence, event_type, role,
                                                    content, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, '2026-11-18T00:00:00.000000000Z')",
                    params![id.to_string(), sequence, event_type, role, content],
                )
                .unwrap();
        }
        (store, id)
    }

    #[test]
    fn events_come_newest_first_and_page_by_the_sequence_anchor() {
        let (store, seat) = seat_with_events();
        let (rows, has_more) = store
            .remote_manager_events_before(seat, None, 2, None, None)
            .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.sequence).collect::<Vec<_>>(),
            [3, 2]
        );
        assert!(has_more);
        assert_eq!(rows[0].kind, ItemKindV2::ToolUse);
        assert!(rows[1].assistant && !rows[1].operator);

        let (older, has_more) = store
            .remote_manager_events_before(seat, Some((2, rows[1].id)), 2, None, None)
            .unwrap();
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].content, "first");
        assert!(!has_more);
    }

    #[test]
    fn a_session_that_is_no_seat_has_no_role() {
        let (store, seat) = seat_with_events();
        assert_eq!(
            store
                .remote_manager_seat_role(Uuid::new_v4(), seat)
                .unwrap(),
            None
        );
    }
}
