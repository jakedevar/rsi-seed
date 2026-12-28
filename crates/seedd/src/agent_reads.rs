// #9642: S3/S5 Seed agent session status (`AgentGetStatus`) and conversation event
// #9642: (`AgentReadSessionEvents`) read handlers strictly enforced under R2 `seed_controls`.
// #9642: Live session bearers are exhaustively redacted BEFORE any 512-byte or 2,000-char
// #9642: clipping so truncation can never bisect a 64-hex bearer on a boundary.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rsi_common::agent_session_events::{
    AGENT_READ_EVENT_FIELD_MAX_CHARS, AgentEventsStorageV1, AgentFinalMessageV1,
    AgentSessionEventV1, clip_chars, is_provider_diagnostic_metadata,
};
use rsi_common::agent_status::{AgentStatusFields, STATUS_TEXT_BYTES};
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::seed_verbs::{
    SEED_AMBIGUOUS_SESSION_PREFIX, SEED_SESSION_NOT_FOUND, SeedSessionSelector,
    parse_get_status_request, parse_read_session_events_request,
};
use rsi_common::session_token_redaction::{
    redact_session_tokens_exhaustive, redact_session_tokens_in_json_exhaustive,
};
use rsi_common::types::{ConversationEvent, EventType, Role, SessionProvider, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use rsid_store::store::row_mappers::{
    parse_timestamp, str_to_session_provider, str_to_session_status,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent_controls::MAX_CONTROL_DEPTH;
use crate::daemon::Daemon;

// #9642: Structured `INVALID_PARAMS` refusal with stable `data.code`.
fn structured_refusal(code: &'static str, detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

// #9642: Uniform refusal returned for missing, deleted, or uncontrolled targets
// #9642: (zero existence probing across full UUIDs and >=8-hex prefixes).
// #9646: Exposed `pub(crate)` for S6/S4c child lifecycle authorization reuse.
pub(crate) fn session_not_found() -> DaemonError {
    structured_refusal(SEED_SESSION_NOT_FOUND, "session not found")
}

// #9642: Structured refusal when an >=8-hex prefix matches >1 controlled non-deleted session.
fn ambiguous_session_prefix(prefix: &str, candidates: &[Uuid]) -> DaemonError {
    let detail = format!(
        "session_id prefix `{prefix}` matched {} controlled sessions",
        candidates.len()
    );
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{SEED_AMBIGUOUS_SESSION_PREFIX}: {detail}"),
        data: json!({
            "code": SEED_AMBIGUOUS_SESSION_PREFIX,
            "detail": detail,
            "candidates": candidates,
        }),
    }
}

// #9642: Exhaustively redact live session bearers from an optional string.
fn redact_opt(text: Option<&str>) -> Option<String> {
    text.map(|s| redact_session_tokens_exhaustive(s).into_owned())
}

// #9642: Parse a UUID strictly in canonical 36-char lowercase hyphenated form so SQLite
// #9642: rows with uppercase/unhyphenated spellings can never alias a canonical foreign row.
// #9646: Exposed `pub(crate)` for S6/S4c child lifecycle and Issue Reach SQL checks.
pub(crate) fn parse_canonical_uuid(raw: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(raw).ok()?;
    (id.to_string() == raw).then_some(id)
}

// #9642: Compute the caller's entire non-deleted controlled cohort using ONLY lightweight
// #9642: `(id, parent_id, status)` SQL queries (exact R2 `seed_controls` semantics up to
// #9642: `MAX_CONTROL_DEPTH`, cycle-safe) so foreign/uncontrolled rows are NEVER deserialized.
// #9646: Exposed `pub(crate)` for S6/S4c child lifecycle and `caller_reaches_issue` reuse.
pub(crate) fn load_controlled_non_deleted_cohort(
    conn: &Connection,
    caller_session_id: Uuid,
) -> Result<Vec<Uuid>> {
    let caller_row: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT parent_id, status FROM sessions WHERE id = ?1",
            params![caller_session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((mut current_parent, caller_status)) = caller_row else {
        return Ok(Vec::new());
    };
    if caller_status.eq_ignore_ascii_case("deleted") {
        return Ok(Vec::new());
    }

    // #9642: Verify `caller_session_id`'s ancestor chain reaches a root within `MAX_CONTROL_DEPTH`
    // #9642: hops with no cycles and no missing parents (mirroring `agent_controls::seed_controls`).
    let mut seen = HashSet::from([caller_session_id]);
    let mut caller_depth = 0_usize;
    let mut parent_stmt = conn.prepare("SELECT parent_id FROM sessions WHERE id = ?1")?;
    while let Some(parent_str) = current_parent {
        if caller_depth >= MAX_CONTROL_DEPTH {
            return Ok(Vec::new());
        }
        // #9642: Non-canonical `parent_id` cannot chain control and fails closed.
        let Some(parent_id) = parse_canonical_uuid(&parent_str) else {
            return Ok(Vec::new());
        };
        if !seen.insert(parent_id) {
            return Ok(Vec::new());
        }
        let next_row: Option<Option<String>> = parent_stmt
            .query_row(params![parent_id.to_string()], |row| row.get(0))
            .optional()?;
        let Some(next_parent) = next_row else {
            return Ok(Vec::new());
        };
        caller_depth += 1;
        current_parent = next_parent;
    }

    // #9642: Walk downward from `caller_session_id` up to `MAX_CONTROL_DEPTH - caller_depth` hops,
    // #9642: collecting every non-deleted descendant without reading any non-key column.
    let remaining_depth = MAX_CONTROL_DEPTH - caller_depth;
    let mut controlled = vec![caller_session_id];
    let mut frontier = vec![caller_session_id];
    let mut child_stmt =
        conn.prepare("SELECT id, status FROM sessions WHERE parent_id = ?1 ORDER BY id ASC")?;

    for _ in 0..remaining_depth {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier = Vec::new();
        for parent in &frontier {
            let rows = child_stmt
                .query_map(params![parent.to_string()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (child_id_str, status_str) in rows {
                // #9642: Require canonical lowercase hyphenated UUID spelling in SQLite `sessions.id`.
                let Some(child_id) = parse_canonical_uuid(&child_id_str) else {
                    continue;
                };
                if !seen.insert(child_id) {
                    continue;
                }
                next_frontier.push(child_id);
                if !status_str.eq_ignore_ascii_case("deleted") {
                    controlled.push(child_id);
                }
            }
        }
        frontier = next_frontier;
    }

    controlled.sort();
    Ok(controlled)
}

// #9642: Authorize and resolve `selector` strictly inside the caller's non-deleted controlled
// #9642: cohort via lightweight SQL BEFORE decoding any full `Session` row.
// #9646: Exposed `pub(crate)` for S6/S4c `AgentContinueChild` and `AgentHalt` target resolution.
pub(crate) fn resolve_controlled_target_id(
    conn: &Connection,
    caller_session_id: Uuid,
    selector: Option<&SeedSessionSelector>,
) -> Result<(Uuid, Vec<Uuid>)> {
    let cohort = load_controlled_non_deleted_cohort(conn, caller_session_id)?;
    if cohort.is_empty() {
        return Err(session_not_found());
    }

    match selector {
        None => Ok((caller_session_id, cohort)),
        Some(SeedSessionSelector::Full(target_id)) => {
            if cohort.binary_search(target_id).is_ok() {
                Ok((*target_id, cohort))
            } else {
                Err(session_not_found())
            }
        }
        Some(SeedSessionSelector::Prefix(hex_prefix)) => {
            let matches: Vec<Uuid> = cohort
                .iter()
                .copied()
                .filter(|id| id.simple().to_string().starts_with(hex_prefix.as_str()))
                .collect();
            match matches.as_slice() {
                [] => Err(session_not_found()),
                [only] => Ok((*only, cohort)),
                many => Err(ambiguous_session_prefix(hex_prefix, many)),
            }
        }
    }
}

// #9642: Direct child entry returned in `AgentGetStatus.children`.
#[derive(Debug, Clone, Serialize)]
struct SeedStatusChildEntry {
    id: Uuid,
    title: Option<String>,
    status: SessionStatus,
    provider: SessionProvider,
    model: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

// #9642: Query direct non-deleted, non-archived controlled children of `target_id` using
// #9642: lightweight SQL `WHERE parent_id = ?1`, filtering against `cohort` before decoding
// #9642: and excluding legacy `'Rotated'` rows (which map to `SessionStatus::Archived`).
fn load_direct_controlled_children(
    conn: &Connection,
    target_id: Uuid,
    cohort: &[Uuid],
) -> Result<Vec<SeedStatusChildEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, status, provider, model, created_at, updated_at \
         FROM sessions \
         WHERE parent_id = ?1 \
           AND lower(status) NOT IN ('deleted', 'archived', 'rotated') \
         ORDER BY created_at ASC, id ASC",
    )?;
    let raw_rows = stmt
        .query_map(params![target_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut children = Vec::with_capacity(raw_rows.len());
    for (id_str, title, status_str, provider_str, model, created_at_str, updated_at_str) in raw_rows
    {
        // #9642: Require canonical lowercase hyphenated UUID spelling in SQLite `sessions.id`.
        let Some(id) = parse_canonical_uuid(&id_str) else {
            continue;
        };
        if cohort.binary_search(&id).is_err() {
            continue;
        }
        let status = str_to_session_status(&status_str)?;
        if matches!(status, SessionStatus::Deleted | SessionStatus::Archived) {
            continue;
        }
        let provider = provider_str
            .as_deref()
            .map(str_to_session_provider)
            .transpose()?
            .unwrap_or(SessionProvider::Claude);
        let created_at = parse_timestamp(&created_at_str).map_err(DaemonError::Store)?;
        let updated_at = parse_timestamp(&updated_at_str).map_err(DaemonError::Store)?;
        children.push(SeedStatusChildEntry {
            id,
            title,
            status,
            provider,
            model,
            created_at,
            updated_at,
        });
    }
    children.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(children)
}

// #9642: Read the target session's optional `seed_issue_binding:<target_id>` from `daemon_settings`.
fn read_bound_issue_id(store: &Store, target_id: Uuid) -> Result<Option<Uuid>> {
    let key = crate::agent_issues::issue_binding_key(target_id);
    let raw: Option<String> = store
        .conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|val| Uuid::parse_str(val.trim()).ok())
        .filter(|id| !id.is_nil()))
}

// #9642: Truncate a string in place to at most `max_bytes` UTF-8 bytes on a valid char boundary.
fn truncate_utf8_bytes(text: &mut String, max_bytes: usize) {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

// #9642: Handle `AgentGetStatus` strictly within the caller's non-deleted `seed_controls` cohort.
pub async fn get_status(daemon: &Arc<Daemon>, session_id: Uuid, params: &Value) -> Result<Value> {
    let req = parse_get_status_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let d = Arc::clone(daemon);
    daemon
        .read(move |store| {
            // #9642: Authorize target ID via lightweight SQL BEFORE decoding any full `Session` row.
            let (target_id, cohort) =
                resolve_controlled_target_id(&store.conn, session_id, req.session_id.as_ref())?;
            let mut session = store
                .get_session(target_id)?
                .ok_or_else(session_not_found)?;
            if session.status == SessionStatus::Deleted {
                return Err(session_not_found());
            }
            store.stamp_usage_limit_holds(std::slice::from_mut(&mut session), Utc::now());

            // #9642: Match `reading.rs` pending_question preservation rules.
            let pending_question_publication_id =
                if crate::recovery::preserved(&d, session.id).is_some() {
                    session.pending_question = None;
                    None
                } else {
                    store.pending_question_publication_id_for_read(&mut session)?
                };

            let children = load_direct_controlled_children(&store.conn, session.id, &cohort)?;
            let bound_issue_id = read_bound_issue_id(store, session.id)?;
            let profile =
                crate::launch::read_session_profile(&store.conn, session.id, session.provider)?;

            // #9642: Assemble the complete status JSON first, then exhaustively redact live bearers
            // #9642: across the ENTIRE JSON tree (including `claude_session_id`, `model`, `children`,
            // #9642: and `pending_question`) BEFORE measuring `query_bytes` or clipping in summary mode.
            let mut value = serde_json::to_value(&session)?;
            if let Value::Object(ref mut map) = value {
                map.insert(
                    "pending_question_publication_id".to_string(),
                    serde_json::to_value(pending_question_publication_id)?,
                );
                map.insert("children".to_string(), serde_json::to_value(&children)?);
                map.insert(
                    "bound_issue_id".to_string(),
                    serde_json::to_value(bound_issue_id)?,
                );
                map.insert("profile".to_string(), serde_json::to_value(profile)?);
            }
            if let Some(redacted) = redact_session_tokens_in_json_exhaustive(&value) {
                value = redacted;
            }

            let query_bytes = value
                .get("query")
                .and_then(Value::as_str)
                .map_or(0, str::len);

            let mut truncated_fields: BTreeMap<String, usize> = BTreeMap::new();
            if req.fields == AgentStatusFields::Summary {
                for key in [
                    "query",
                    "title",
                    "description",
                    "short_summary",
                    "active_task",
                    "subagent_stats_json",
                    "stop_reason",
                    "error_message",
                ] {
                    if let Some(Value::String(text)) = value.get_mut(key)
                        && text.len() > STATUS_TEXT_BYTES
                    {
                        truncated_fields.insert(key.to_string(), text.len());
                        truncate_utf8_bytes(text, STATUS_TEXT_BYTES);
                    }
                }
                for key in ["pending_question", "tags", "provider_capabilities"] {
                    if let Some(field_val) = value.get(key) {
                        let bytes = serde_json::to_vec(field_val)?.len();
                        if bytes > STATUS_TEXT_BYTES {
                            truncated_fields.insert(key.to_string(), bytes);
                            let replacement = if field_val.is_array() {
                                json!([])
                            } else {
                                Value::Null
                            };
                            value[key] = replacement;
                        }
                    }
                }
                // #9642: In summary mode, cap each child entry's `title` at <= 512 UTF-8 bytes
                // #9642: on a valid char boundary (after whole-JSON exhaustive bearer redaction).
                if let Some(Value::Array(child_entries)) = value.get_mut("children") {
                    for child in child_entries {
                        if let Some(Value::String(title)) = child.get_mut("title")
                            && title.len() > STATUS_TEXT_BYTES
                        {
                            truncate_utf8_bytes(title, STATUS_TEXT_BYTES);
                        }
                    }
                }
            }

            if let Value::Object(ref mut map) = value {
                map.insert("query_bytes".to_string(), json!(query_bytes));
                map.insert(
                    "truncated_fields".to_string(),
                    serde_json::to_value(&truncated_fields)?,
                );
            }

            Ok(value)
        })
        .await
}

// #9642: Exhaustively redact live bearers inside a JSON field BEFORE clipping at `max_chars`
// #9642: Unicode scalar values so clipping can never bisect a 64-hex bearer.
fn redact_and_clip_json(value: Option<Box<Value>>, max_chars: usize) -> (Option<Value>, bool) {
    let Some(value) = value else {
        return (None, false);
    };
    let redacted = redact_session_tokens_in_json_exhaustive(&value).unwrap_or(*value);
    let serialized = redacted.to_string();
    let (clipped, was_clipped) = clip_chars(&serialized, max_chars);
    if was_clipped {
        (Some(Value::String(clipped)), true)
    } else {
        (Some(redacted), false)
    }
}

// #9642: Project one conversation event with pre-truncation exhaustive bearer redaction and
// #9642: 2,000-Unicode-char clipping across `content`, `tool_input`, and `metadata`.
fn project_event(event: ConversationEvent) -> AgentSessionEventV1 {
    let redacted_content = redact_session_tokens_exhaustive(&event.content);
    let (content, content_clipped) =
        clip_chars(&redacted_content, AGENT_READ_EVENT_FIELD_MAX_CHARS);
    let (tool_input, input_clipped) =
        redact_and_clip_json(event.tool_input, AGENT_READ_EVENT_FIELD_MAX_CHARS);
    let provider_diagnostic = is_provider_diagnostic_metadata(event.metadata.as_deref());
    let (metadata, metadata_clipped) =
        redact_and_clip_json(event.metadata, AGENT_READ_EVENT_FIELD_MAX_CHARS);
    AgentSessionEventV1 {
        sequence: event.sequence,
        event_type: event.event_type,
        role: event.role,
        tool_name: redact_opt(event.tool_name.as_deref()),
        tool_use_id: redact_opt(event.tool_use_id.as_deref()),
        content,
        truncated: content_clipped || input_clipped || metadata_clipped,
        tool_input,
        metadata,
        created_at: event.created_at,
        provider_diagnostic,
    }
}

// #9642: Seed response shape for `AgentReadSessionEvents`, extending `AgentReadSessionEventsResultV1`
// #9642: fields with `latest_sequence`.
#[derive(Debug, Clone, Serialize)]
struct SeedReadSessionEventsResponse {
    session_id: Uuid,
    tip_session_id: Uuid,
    status: SessionStatus,
    terminal_reason: Option<String>,
    events: Vec<AgentSessionEventV1>,
    next_after_sequence: Option<i32>,
    latest_sequence: Option<i32>,
    has_more: bool,
    has_earlier: bool,
    truncated: bool,
    final_message: Option<AgentFinalMessageV1>,
    storage: AgentEventsStorageV1,
}

// #9642: Map `EventType` to its canonical `conversation_events.event_type` string,
// #9642: preserving `CompletionGate` verbatim (unlike legacy `event_type_to_str`).
fn seed_event_type_to_str(event_type: EventType) -> &'static str {
    match event_type {
        EventType::Message => "Message",
        EventType::ToolUse => "ToolUse",
        EventType::ToolResult => "ToolResult",
        EventType::System => "System",
        EventType::Thinking => "Thinking",
        EventType::Compressed => "Compressed",
        EventType::CompletionGate => "CompletionGate",
        EventType::Plan => "Plan",
        EventType::CanvasPublished => "CanvasPublished",
        _ => "System",
    }
}

// #9642: Decode `conversation_events.event_type` including `CompletionGate`.
fn seed_str_to_event_type(raw: &str) -> Result<EventType> {
    match raw.to_ascii_lowercase().as_str() {
        "message" => Ok(EventType::Message),
        "tooluse" => Ok(EventType::ToolUse),
        "toolresult" => Ok(EventType::ToolResult),
        "system" => Ok(EventType::System),
        "thinking" => Ok(EventType::Thinking),
        "compressed" => Ok(EventType::Compressed),
        "completiongate" => Ok(EventType::CompletionGate),
        "plan" => Ok(EventType::Plan),
        "canvaspublished" => Ok(EventType::CanvasPublished),
        _ => Err(DaemonError::Store(format!("Unknown event type: {raw}"))),
    }
}

// #9642: Decode optional `conversation_events.role`.
fn seed_str_to_role(raw: &str) -> Result<Role> {
    match raw.to_ascii_lowercase().as_str() {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        _ => Err(DaemonError::Store(format!("Unknown role: {raw}"))),
    }
}

// #9642: Raw SQLite row tuple for `conversation_events` reads in `agent_reads`.
type RawEventRow = (
    i64,
    String,
    i32,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

// #9642: Extract one `RawEventRow` from a `conversation_events` SELECT.
fn map_raw_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawEventRow> {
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
    ))
}

// #9642: Convert one `RawEventRow` into a `ConversationEvent` supporting `CompletionGate`.
fn decode_raw_event_row(row: RawEventRow) -> Result<ConversationEvent> {
    let (
        id,
        session_id_str,
        sequence,
        event_type_str,
        role_str,
        content,
        tool_name,
        tool_input_str,
        created_at_str,
        tool_use_id,
        metadata_str,
    ) = row;
    let session_id = Uuid::parse_str(&session_id_str)
        .map_err(|e| DaemonError::Store(format!("Invalid session_id UUID: {e}")))?;
    let event_type = seed_str_to_event_type(&event_type_str)?;
    let role = role_str.as_deref().map(seed_str_to_role).transpose()?;
    let tool_input = tool_input_str
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|e| DaemonError::Store(format!("Invalid tool_input JSON: {e}")))?
        .map(Box::new);
    let metadata = metadata_str
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|e| DaemonError::Store(format!("Invalid metadata JSON: {e}")))?
        .map(Box::new);
    let created_at = parse_timestamp(&created_at_str).map_err(DaemonError::Store)?;
    Ok(ConversationEvent {
        id,
        session_id,
        sequence,
        event_type,
        role,
        content,
        tool_name,
        tool_input,
        created_at,
        offload_id: None,
        tool_use_id,
        metadata,
    })
}

// #9642: Read one page of `conversation_events` directly from `seed.db` supporting all
// #9642: Seed `event_types` (including `CompletionGate`) and explicit empty `Some([])`.
fn read_seed_events_page(
    store: &Store,
    session_id: Uuid,
    after_sequence: Option<i32>,
    limit: u32,
    event_types: Option<&[EventType]>,
) -> Result<(Vec<ConversationEvent>, bool, bool)> {
    if matches!(event_types, Some([])) {
        return Ok((Vec::new(), false, false));
    }
    let type_filter: Option<String> = match event_types {
        Some(types) => {
            let names: Vec<&str> = types.iter().map(|t| seed_event_type_to_str(*t)).collect();
            Some(serde_json::to_string(&names).map_err(|e| DaemonError::Store(e.to_string()))?)
        }
        None => None,
    };
    let fetch = i64::from(limit) + 1;
    let sid = session_id.to_string();
    let (mut rows, has_more, has_earlier) = if let Some(after) = after_sequence {
        let mut stmt = store.conn.prepare(
            "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, \
                    created_at, tool_use_id, metadata \
             FROM conversation_events \
             WHERE session_id = ?1 AND sequence > ?2 \
               AND (?4 IS NULL OR event_type IN (SELECT value FROM json_each(?4))) \
             ORDER BY sequence ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![sid, after, fetch, type_filter], map_raw_event_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let earlier: bool = store.conn.query_row(
            "SELECT EXISTS( \
                 SELECT 1 FROM conversation_events \
                 WHERE session_id = ?1 AND sequence <= ?2 \
                   AND (?3 IS NULL OR event_type IN (SELECT value FROM json_each(?3))) \
             )",
            params![sid, after, type_filter],
            |row| row.get(0),
        )?;
        let more = rows.len() as i64 > i64::from(limit);
        (rows, more, earlier)
    } else {
        let mut stmt = store.conn.prepare(
            "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, \
                    created_at, tool_use_id, metadata \
             FROM conversation_events \
             WHERE session_id = ?1 \
               AND (?3 IS NULL OR event_type IN (SELECT value FROM json_each(?3))) \
             ORDER BY sequence DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![sid, fetch, type_filter], map_raw_event_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let earlier = rows.len() as i64 > i64::from(limit);
        rows.reverse();
        (rows, false, earlier)
    };
    if rows.len() as i64 > i64::from(limit) {
        if after_sequence.is_some() {
            rows.pop();
        } else {
            rows.remove(0);
        }
    }
    let events = rows
        .into_iter()
        .map(decode_raw_event_row)
        .collect::<Result<Vec<_>>>()?;
    Ok((events, has_more, has_earlier))
}

// #9642: Handle `AgentReadSessionEvents` strictly within the caller's non-deleted `seed_controls` cohort.
pub async fn read_session_events(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    params: &Value,
) -> Result<Value> {
    let req =
        parse_read_session_events_request(params).map_err(|(c, d)| structured_refusal(c, d))?;
    let max_bytes = req.max_bytes as usize;
    let response = daemon
        .read(move |store| {
            // #9642: Authorize target ID via lightweight SQL BEFORE decoding any full `Session` row.
            let (target_id, _cohort) =
                resolve_controlled_target_id(&store.conn, session_id, Some(&req.session_id))?;
            let target = store
                .get_session(target_id)?
                .ok_or_else(session_not_found)?;
            if target.status == SessionStatus::Deleted {
                return Err(session_not_found());
            }
            let latest_sequence: Option<i32> = store.conn.query_row(
                "SELECT MAX(sequence) FROM conversation_events WHERE session_id = ?1",
                params![target_id.to_string()],
                |row| row.get(0),
            )?;
            let storage = if store
                .cold_ref(&target_id.to_string())
                .ok()
                .flatten()
                .is_some()
            {
                AgentEventsStorageV1::Cold
            } else {
                AgentEventsStorageV1::Live
            };

            let (raw_events, mut has_more, mut has_earlier) = read_seed_events_page(
                store,
                target_id,
                req.after_sequence,
                req.limit,
                req.event_types.as_deref(),
            )?;
            let final_event = store.last_assistant_message_event(target_id)?;

            let mut projected: Vec<AgentSessionEventV1> =
                raw_events.into_iter().map(project_event).collect();
            let mut truncated = projected.iter().any(|event| event.truncated);

            // #9642: Enforce `max_bytes` over serialized event JSON bytes while always keeping
            // #9642: at least 1 event when matching events exist so pagination never livelocks.
            let sizes: Vec<usize> = projected
                .iter()
                .map(|event| serde_json::to_vec(event).map(|bytes| bytes.len()))
                .collect::<serde_json::Result<Vec<_>>>()?;
            let total: usize = sizes.iter().sum();
            if total > max_bytes && projected.len() > 1 {
                truncated = true;
                if req.after_sequence.is_some() {
                    let mut keep = 0;
                    let mut used = 0;
                    for size in &sizes {
                        if keep > 0 && used + size > max_bytes {
                            break;
                        }
                        used += size;
                        keep += 1;
                    }
                    projected.truncate(keep);
                    has_more = true;
                } else {
                    let mut start = sizes.len() - 1;
                    let mut used = sizes[start];
                    while start > 0 && used + sizes[start - 1] <= max_bytes {
                        start -= 1;
                        used += sizes[start];
                    }
                    projected.drain(..start);
                    has_earlier = true;
                }
            }

            // #9642: Exhaustively redact `final_message.content` BEFORE clipping at 2,000 Unicode chars.
            let final_message = final_event.map(|event| {
                let redacted = redact_session_tokens_exhaustive(&event.content);
                let (content, clipped) = clip_chars(&redacted, AGENT_READ_EVENT_FIELD_MAX_CHARS);
                truncated |= clipped;
                AgentFinalMessageV1 {
                    sequence: event.sequence,
                    content,
                    truncated: clipped,
                    created_at: event.created_at,
                }
            });

            let next_after_sequence = projected.last().map(|event| event.sequence);
            let terminal_reason = target
                .status
                .is_terminal()
                .then(|| redact_opt(target.stop_reason.as_deref()))
                .flatten();

            Ok(SeedReadSessionEventsResponse {
                session_id: target_id,
                tip_session_id: target_id,
                status: target.status,
                terminal_reason,
                events: projected,
                next_after_sequence,
                latest_sequence,
                has_more,
                has_earlier,
                truncated,
                final_message,
                storage,
            })
        })
        .await?;
    Ok(serde_json::to_value(response)?)
}
