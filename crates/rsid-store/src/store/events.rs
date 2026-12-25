//! Conversation event persistence operations.

use super::Store;
use super::row_mappers::{
    event_type_to_str, parse_timestamp, role_to_str, str_to_event_type, str_to_role,
};
use crate::error::{DaemonError, Result};
use chrono::{DateTime, Utc};
use rsi_common::credential_file_guard::{
    json_may_hold_registry_credentials, redact_registry_credentials,
    redact_registry_credentials_in_json,
};
use rsi_common::credential_redaction::{redact_aws_credentials, redact_aws_credentials_in_json};
use rsi_common::event_provenance::ConversationEventProvenanceV1;
use rsi_common::types::{ConversationEvent, EventType, Role};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::borrow::Cow;
use uuid::Uuid;

impl Store {
    /// Insert a conversation event. Returns the assigned auto-increment ID.
    pub fn insert_event(&self, event: &ConversationEvent) -> Result<i64> {
        self.insert_event_inner(event, None)
    }

    pub fn insert_event_with_provenance(
        &self,
        event: &ConversationEvent,
        provenance: &ConversationEventProvenanceV1,
    ) -> Result<i64> {
        self.insert_event_inner(event, Some(provenance))
    }

    fn insert_event_inner(
        &self,
        event: &ConversationEvent,
        provenance: Option<&ConversationEventProvenanceV1>,
    ) -> Result<i64> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let event_id = Self::insert_event_in_transaction(&tx, event, provenance)?;
        // A legacy/un-normalized AskUserQuestion event must not leave a prior
        // same-text publication answerable. Only the dedicated producer path
        // can bind a pending snapshot to this newly inserted event.
        if event.event_type == EventType::ToolUse
            && event.tool_name.as_deref() == Some("AskUserQuestion")
        {
            tx.execute(
                "UPDATE pending_question_publications SET state='unresolved',
                 conversation_event_id=NULL,event_sequence=NULL,tool_use_id=NULL,
                 model_invocation_id=NULL WHERE session_id=?1",
                [event.session_id.to_string()],
            )?;
        }
        if event.role == Some(Role::User) {
            super::pending_questions::clear_superseded_in_tx(
                &tx,
                event.session_id,
                event.sequence,
            )?;
        }
        tx.commit()?;
        self.note_committed_provider_event(event, event_id);
        Ok(event_id)
    }

    pub(super) fn note_committed_provider_event(&self, event: &ConversationEvent, event_id: i64) {
        // #1343: telemetry has its own transaction after the event is durable;
        // even a database error that rolls it back cannot undo ingestion.
        if let Err(error) = super::friction::note_repeated_tool_error(&self.conn, event, event_id) {
            tracing::warn!(%error, "tool error friction not recorded");
        }
        // #46: an assistant event answers the mail handed to this session.
        // Best effort and after the commit: the event itself is already durable.
        if let Err(error) = self.acknowledge_injected_agent_mail_for_event_v1(event, event_id) {
            tracing::warn!(
                target: "agent_coordination",
                session_id = %event.session_id,
                error = %error,
                "assistant event persisted but delivered mail could not be acknowledged"
            );
        }
    }

    /// Shared event/provenance writer for transactions with additional producer
    /// state. The caller owns commit; there is never a nested transaction.
    pub fn insert_event_in_transaction(
        tx: &Transaction<'_>,
        event: &ConversationEvent,
        provenance: Option<&ConversationEventProvenanceV1>,
    ) -> Result<i64> {
        // #884: AWS-shaped credential values never reach a stored row, for
        // any provider or event type. Storage only, like the cap below: the
        // caller's `event` is unchanged. Rows stored before this are not
        // rewritten. JSON is redacted leaf by leaf before serialization.
        let tool_input = event.tool_input.as_deref().map(stored_json);
        let tool_input_json = tool_input
            .as_deref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("failed to serialize tool_input: {}", e)))?;
        let metadata = event.metadata.as_deref().map(stored_json);
        // #2373: a ToolResult body over the operator's cap is stored as head +
        // marker + tail, the cut recorded in metadata. Storage only: the caller
        // keeps `event` whole, so nothing live (provider, TUI, friction) sees
        // the cut. #886: only the kept head and tail are redacted, each cut at
        // a position no credential spans, so the cost is bounded by the cap
        // and no cut leaves part of a credential behind.
        let stored_content = stored_event_content(event.event_type, &event.content);
        let truncated = stored_content.truncation();
        let metadata_json = match truncated {
            Some(truncated) => Some(
                serde_json::to_string(&metadata_with_truncation(metadata.as_deref(), truncated))
                    .map_err(|e| {
                        DaemonError::Store(format!("failed to serialize metadata: {}", e))
                    })?,
            ),
            None => metadata
                .as_deref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| DaemonError::Store(format!("failed to serialize metadata: {}", e)))?,
        };
        let content: &str = stored_content.as_str();

        if let Some(provenance) = provenance {
            let invocation_session: String = tx
                .query_row(
                    "SELECT session_id FROM model_invocations WHERE id=?1",
                    [provenance.model_invocation_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    DaemonError::Store(format!(
                        "event provenance model invocation is unavailable: {error}"
                    ))
                })?;
            if invocation_session != event.session_id.to_string() {
                return Err(DaemonError::Store(
                    "event provenance model invocation belongs to another session".into(),
                ));
            }
            if matches!(
                provenance.producer_kind,
                rsi_common::event_provenance::ConversationEventProducerKindV1::ProviderAssistantOutput
                    | rsi_common::event_provenance::ConversationEventProducerKindV1::DaemonProviderDiagnostic
            ) && !(event.event_type == EventType::Message && event.role == Some(Role::Assistant))
            {
                return Err(DaemonError::Store(
                    "assistant/diagnostic provenance requires a Message/Assistant event".into(),
                ));
            }
        }

        tx.execute(
            "INSERT INTO conversation_events (session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                event.session_id.to_string(),
                event.sequence,
                event_type_to_str(event.event_type),
                event.role.map(role_to_str),
                content,
                event.tool_name,
                tool_input_json,
                event.created_at.to_rfc3339(),
                event.tool_use_id.as_deref(),
                metadata_json,
            ],
        )?;

        let event_id = tx.last_insert_rowid();
        if let Some(provenance) = provenance {
            tx.execute(
                "INSERT INTO conversation_event_provenance
                 (conversation_event_id,producer_kind,model_invocation_id,provider_event_type,created_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![
                    event_id,
                    provenance.producer_kind.as_str(),
                    provenance.model_invocation_id.to_string(),
                    provenance.provider_event_type,
                    event.created_at.to_rfc3339(),
                ],
            )?;
        }
        Ok(event_id)
    }

    /// One live insert, using the same decoding as the transcript. A rowid
    /// observed during a rolled-back insert has no committed row.
    pub fn load_event_by_id(&self, id: i64) -> Result<Option<ConversationEvent>> {
        self.conn.prepare_cached(
            "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata
             FROM conversation_events WHERE id = ?1",
        )?.query_row([id], Self::map_event_row)
            .optional()?
            .map(Self::convert_event_row)
            .transpose()
    }

    /// Load events for a session with sequence > since_sequence, ordered by sequence.
    /// If `since_sequence` is None, loads all events.
    pub fn load_events_since(
        &self,
        session_id: Uuid,
        since_sequence: Option<i32>,
    ) -> Result<Vec<ConversationEvent>> {
        let (sql, param_seq) = match since_sequence {
            Some(seq) => (
                "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata
                 FROM conversation_events WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence ASC",
                Some(seq),
            ),
            None => (
                "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata
                 FROM conversation_events WHERE session_id = ?1 ORDER BY sequence ASC",
                None,
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;

        let rows = if let Some(seq) = param_seq {
            stmt.query_map(params![session_id.to_string(), seq], Self::map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![session_id.to_string()], Self::map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };

        let live = rows
            .into_iter()
            .map(Self::convert_event_row)
            .collect::<Result<Vec<_>>>()?;
        // #2384: a cold session's archived rows are merged back here, in the one
        // place every transcript reader goes through.
        self.merge_cold_events(session_id, since_sequence, live)
    }

    /// Load all events for a session, ordered by sequence.
    pub fn load_events(&self, session_id: Uuid) -> Result<Vec<ConversationEvent>> {
        self.load_events_since(session_id, None)
    }

    /// Cheap change-detection summary for a session's event stream.
    ///
    /// Returns `"<count>:<max_sequence>:<total_content_len>"`, or `None` when
    /// the session has no events. Callers that would otherwise `load_events`
    /// purely to detect change (memory sync) can compare this against a stored
    /// value and skip materializing the transcript entirely.
    ///
    /// The three dimensions cover the ways an event stream can move:
    /// appends change the count and max sequence, and in-place content rewrites
    /// (context offload — see `update_event_content`) change the total length
    /// without touching either of the others.
    pub fn event_watermark(&self, session_id: Uuid) -> Result<Option<String>> {
        // #2384: the count and the content length are logical aggregates, live
        // rows plus the rows archived for a cold session, so the watermark does
        // not change when a session moves or is restored (see
        // `cold_archive::LOGICAL_EVENT_COUNT_EXPR`; the maximum sequence is exact
        // because the newest row always stays live).
        let (count, max_seq, total_len) = self.conn.query_row(
            "SELECT COUNT(*) + COALESCE((SELECT archived_event_count FROM cold_archive_sessions
                                          WHERE session_id = ?1 AND state = 'cold'), 0),
                    COALESCE(MAX(sequence), -1),
                    COALESCE(SUM(LENGTH(content)), 0) + COALESCE((SELECT archived_content_len
                                          FROM cold_archive_sessions
                                          WHERE session_id = ?1 AND state = 'cold'), 0)
             FROM conversation_events WHERE session_id = ?1",
            params![session_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;

        if count == 0 {
            return Ok(None);
        }

        Ok(Some(format!("{}:{}:{}", count, max_seq, total_len)))
    }

    /// Instant of the most recent PROVIDER-AUTHORED event for a session, or
    /// `None` if the session has never produced one.
    ///
    /// This is the evidence that a turn actually *ran*, as distinct from having
    /// merely been spawned. A resume whose turn dies before the model emits
    /// anything writes only `System` rows plus the injected prompt, so the
    /// predicate deliberately excludes both:
    ///
    /// - `System` — transport/init noise, emitted even by a turn that produced
    ///   nothing at all.
    /// - `Message` with `role = User` — includes daemon-injected prompts such as
    ///   a terminal-watch delivery, which would otherwise confirm itself.
    ///
    /// `role = 'Assistant'` covers assistant text and `ToolUse` (both carry that
    /// role); `Thinking` carries no role and is included explicitly.
    ///
    /// #6860: the Claude CLI's short usage-limit refusal (`You've hit your
    /// weekly limit · resets ...`, an assistant `Message` the model never
    /// wrote) is not output either: a delivery it answered was not consumed.
    ///
    /// Ordering is by `sequence` (per-session monotonic), NOT by comparing
    /// `created_at` strings. Stored RFC3339 values carry variable subsecond
    /// precision and legacy rows can even carry a non-UTC offset, so
    /// lexicographic comparison is not a valid ordering over this column. The
    /// caller compares the returned instant in Rust.
    pub fn last_provider_output_at(&self, session_id: Uuid) -> Result<Option<DateTime<Utc>>> {
        let mut stmt = self.conn.prepare(
            "SELECT created_at FROM conversation_events
             WHERE session_id = ?1
               AND (role = 'Assistant' OR event_type = 'Thinking')
               AND NOT (event_type = 'Message' AND length(content) <= 300
                        AND (content LIKE 'You%ve hit your%limit%'
                          OR content LIKE 'Claude AI usage limit reached%'))
             ORDER BY sequence DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![session_id.to_string()])?;
        match rows.next()? {
            Some(row) => {
                let raw: String = row.get(0)?;
                let parsed = parse_timestamp(&raw).map_err(|e| {
                    DaemonError::Store(format!(
                        "unparseable conversation_events.created_at {raw:?}: {e}"
                    ))
                })?;
                Ok(Some(parsed))
            }
            None => Ok(None),
        }
    }

    fn map_event_row(
        row: &rusqlite::Row,
    ) -> rusqlite::Result<(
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
    )> {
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

    /// A decoded cold-archive row (`cold_archive::EVENT_COLUMNS` order) as an
    /// event: the same conversion a live row gets in `load_events_since`.
    pub(super) fn event_from_cold_values(
        values: &[rusqlite::types::Value],
    ) -> Result<ConversationEvent> {
        use rusqlite::types::Value;
        let bad = |index: usize, what: &str| {
            DaemonError::Store(format!(
                "cold archive event row column {index} is not {what}: {:?}",
                values.get(index)
            ))
        };
        let text = |index: usize| match values.get(index) {
            Some(Value::Text(text)) => Ok(text.clone()),
            _ => Err(bad(index, "text")),
        };
        let optional_text = |index: usize| match values.get(index) {
            Some(Value::Null) => Ok(None),
            Some(Value::Text(text)) => Ok(Some(text.clone())),
            _ => Err(bad(index, "text or NULL")),
        };
        let id = match values.first() {
            Some(Value::Integer(id)) => *id,
            _ => return Err(bad(0, "an integer")),
        };
        let sequence = match values.get(2) {
            Some(Value::Integer(sequence)) => {
                i32::try_from(*sequence).map_err(|_| bad(2, "an i32 sequence"))?
            }
            _ => return Err(bad(2, "an integer")),
        };
        Self::convert_event_row((
            id,
            text(1)?,
            sequence,
            text(3)?,
            optional_text(4)?,
            text(5)?,
            optional_text(6)?,
            optional_text(7)?,
            text(8)?,
            optional_text(9)?,
            optional_text(10)?,
        ))
    }

    fn convert_event_row(
        row: (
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
        ),
    ) -> Result<ConversationEvent> {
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
            .map_err(|e| DaemonError::Store(format!("Invalid UUID: {}", e)))?;
        let event_type = str_to_event_type(&event_type_str)?;
        let role = role_str.as_deref().map(str_to_role).transpose()?;
        let tool_input = tool_input_str
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid tool_input JSON: {}", e)))?
            .map(Box::new);
        let metadata = metadata_str
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid metadata JSON: {}", e)))?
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
            // NOTE: `offload_id` is not persisted by this table today; it is
            // reconstructed elsewhere. Out of scope for V81.
            offload_id: None,
            tool_use_id,
            metadata,
        })
    }

    /// `AgentReadSessionEvents` (#1041): one page of a session's events.
    ///
    /// With `after_sequence` the page is forward (sequence greater, ascending);
    /// without it the page is the newest `limit` matching events, ascending.
    /// Returns `(events, has_more, has_earlier)` relative to the page. Read
    /// only.
    pub fn read_session_events_page(
        &self,
        session_id: Uuid,
        after_sequence: Option<i32>,
        limit: u32,
        event_types: Option<&[EventType]>,
    ) -> Result<(Vec<ConversationEvent>, bool, bool)> {
        // #2384: a cold session pages over the merged (archive + live tail)
        // transcript with the same rules as the SQL below.
        if let Some(page) = self.cold_events_page(session_id, after_sequence, limit, event_types)? {
            return Ok(page);
        }
        // The type filter is one bound JSON array (NULL = no filter), so every
        // statement below is a static string the protected-DML audit can prove
        // never writes: no SQL text is assembled from event-type names.
        let type_filter: Option<String> = match event_types {
            Some(types) if !types.is_empty() => {
                let names: Vec<&str> = types.iter().map(|t| event_type_to_str(*t)).collect();
                Some(serde_json::to_string(&names).map_err(|e| DaemonError::Store(e.to_string()))?)
            }
            _ => None,
        };
        let fetch = i64::from(limit) + 1;
        let sid = session_id.to_string();
        let (mut rows, has_more, has_earlier) = if let Some(after) = after_sequence {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata FROM conversation_events WHERE session_id = ?1 AND sequence > ?2 ",
                "AND (?4 IS NULL OR event_type IN (SELECT value FROM json_each(?4))) ORDER BY sequence ASC LIMIT ?3"
            ))?;
            let rows = stmt
                .query_map(params![sid, after, fetch, type_filter], Self::map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let earlier: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_events WHERE session_id = ?1 AND sequence <= ?2 AND (?3 IS NULL OR event_type IN (SELECT value FROM json_each(?3))))",
                params![sid, after, type_filter],
                |row| row.get(0),
            )?;
            let more = rows.len() as i64 > i64::from(limit);
            (rows, more, earlier)
        } else {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata FROM conversation_events WHERE session_id = ?1 ",
                "AND (?3 IS NULL OR event_type IN (SELECT value FROM json_each(?3))) ORDER BY sequence DESC LIMIT ?2"
            ))?;
            let mut rows = stmt
                .query_map(params![sid, fetch, type_filter], Self::map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let earlier = rows.len() as i64 > i64::from(limit);
            rows.reverse();
            (rows, false, earlier)
        };
        // Drop the probe row: the oldest one for a tail, the newest otherwise.
        if rows.len() as i64 > i64::from(limit) {
            if after_sequence.is_some() {
                rows.pop();
            } else {
                rows.remove(0);
            }
        }
        let events = rows
            .into_iter()
            .map(Self::convert_event_row)
            .collect::<Result<Vec<_>>>()?;
        Ok((events, has_more, has_earlier))
    }

    /// The newest assistant `Message` event of a session, if any. Provider
    /// diagnostics (marked `metadata.provider_diagnostic`) are skipped: they
    /// are not the agent's own output (#1089).
    pub fn last_assistant_message_event(
        &self,
        session_id: Uuid,
    ) -> Result<Option<ConversationEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, sequence, event_type, role, content, tool_name, tool_input, created_at, tool_use_id, metadata
             FROM conversation_events
             WHERE session_id = ?1 AND event_type = 'Message' AND role = 'Assistant'
               AND (metadata IS NULL
                    OR NOT json_valid(metadata)
                    OR COALESCE(json_extract(metadata, '$.provider_diagnostic'), 0) != 1)
             ORDER BY sequence DESC LIMIT 1",
        )?;
        let row = stmt
            .query_map(params![session_id.to_string()], Self::map_event_row)?
            .next()
            .transpose()?;
        row.map(Self::convert_event_row).transpose()
    }

    /// The rotation tip of `origin`'s `continued_from` lineage.
    pub fn session_lineage_tip(&self, origin: Uuid) -> Result<Uuid> {
        let tx = self.conn.unchecked_transaction()?;
        super::agent_coordination::resolve_lineage_tip(&tx, origin)
    }

    /// Update the content of a conversation event (for compression/offload).
    ///
    /// The row must be live (#2384): an id that matches no row, such as one
    /// whose session moved to cold storage, is an error, not a silent no-op.
    ///
    /// #179 paste-reference fence: the paste retention pass reads events up to
    /// its event mark (`Store::paste_reference_marks`, the newest id) and, late,
    /// only the rows inserted past it; an in-place rewrite moves no mark. So a
    /// rewrite never adds a pasted image name to the row's text (content,
    /// tool input, metadata): new content naming an image the row did not
    /// name is refused, in the same transaction as the write, and the row is
    /// left unchanged. A new
    /// reference is a new event (an insert past the mark).
    ///
    /// #215, the drop side of the same rule: the retention pass keeps an image
    /// only while some stored text names it ("an image a message once named is
    /// conversation history", #86), and nothing else remembers that this row
    /// once did. So new content must also keep every name the old content
    /// carried, unless the row's tool input or metadata (which this rewrite
    /// does not touch) still names it; a compressed or offloaded row keeps its
    /// image names, for example in a short stub. A dropping rewrite is refused
    /// (`paste_reference_dropped`) the same way, leaving the row unchanged.
    /// Both checks use the one paste-name matcher,
    /// `rsi_common::input_assets::paste_image_names_in`, so the row's set of
    /// named images is exactly the same before and after the write.
    pub fn update_event_content(&self, event_id: i64, new_content: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let row = tx
            .query_row(
                "SELECT content, COALESCE(tool_input, ''), COALESCE(metadata, '') \
                 FROM conversation_events WHERE id = ?1",
                params![event_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((content, tool_input, metadata)) = row else {
            return Err(DaemonError::Store(format!(
                "update_event_content: event {event_id} is not a live conversation event"
            )));
        };
        let names_in = |texts: &[&str]| {
            let mut names = std::collections::BTreeSet::new();
            for text in texts {
                rsi_common::input_assets::paste_image_names_in(text, &mut |name| {
                    names.insert(name);
                });
            }
            names
        };
        let untouched = names_in(&[tool_input.as_str(), metadata.as_str()]);
        // #884, #7345: an in-place rewrite stores no credential value either
        // (AWS shapes, session bearers, npm/Yarn registry auth values). #886:
        // the fences judge the text that is stored, so a redaction that would
        // drop a paste name is refused and a retry sees what the first write
        // stored.
        let stored_content = redact_stored_text(new_content);
        let old_names = names_in(&[content.as_str()]);
        let new_names = names_in(&[stored_content.as_ref()]);
        let added = new_names
            .difference(&old_names)
            .filter(|name| !untouched.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        if !added.is_empty() {
            let added = added.join(", ");
            return Err(DaemonError::Store(format!(
                "update_event_content: paste_reference_added: the new content of event \
                 {event_id} names pasted image(s) {added} the row did not name; an in-place \
                 rewrite moves no paste-retention mark, so a new reference must be a new event"
            )));
        }
        let dropped = old_names
            .difference(&new_names)
            .filter(|name| !untouched.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        if !dropped.is_empty() {
            let dropped = dropped.join(", ");
            return Err(DaemonError::Store(format!(
                "update_event_content: paste_reference_dropped: the new content of event \
                 {event_id} no longer names pasted image(s) {dropped} the row names; paste \
                 retention keeps an image only while stored history names it, so a rewrite \
                 must keep every pasted image name (for example in a short stub)"
            )));
        }
        let changed = tx.execute(
            "UPDATE conversation_events SET content = ?1 WHERE id = ?2",
            params![stored_content.as_ref(), event_id],
        )?;
        if changed != 1 {
            return Err(DaemonError::Store(format!(
                "update_event_content: event {event_id} is not a live conversation event"
            )));
        }
        tx.commit()?;
        Ok(())
    }
}

/// The content column of a new row: redacted (#884), and for a `ToolResult`
/// over the operator's cap, the capped head + marker + tail (#2373).
pub(crate) enum StoredContent<'a> {
    /// The whole body, redacted; borrowed (byte-identical) when nothing matched.
    Whole(Cow<'a, str>),
    /// The capped body; its head and tail are redacted.
    Capped(CappedBody),
}

impl StoredContent<'_> {
    /// The same stored content detached from the borrowed input.
    fn into_owned(self) -> StoredContent<'static> {
        match self {
            Self::Whole(content) => StoredContent::Whole(Cow::Owned(content.into_owned())),
            Self::Capped(capped) => StoredContent::Capped(capped),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Whole(content) => content,
            Self::Capped(capped) => &capped.stored.content,
        }
    }

    pub(crate) fn truncation(&self) -> Option<&CappedBody> {
        match self {
            Self::Whole(_) => None,
            Self::Capped(capped) => Some(capped),
        }
    }
}

/// #897: the key under `storage_truncation` that records a hard cut which
/// ran out of [`HARD_CUT_MAX_STEPS`] and fell back to the nearest safe
/// position. Present (`true`) only then; the other keys are unchanged.
pub(crate) const HARD_CUT_STEPS_EXHAUSTED_KEY: &str = "hard_cut_steps_exhausted";

/// A capped `ToolResult` body as the store writes it: the stored body and
/// whether a hard cut of it ran out of steps (#897). Derefs to the
/// [`StoredBody`](rsid_core::tool_result_cap::StoredBody).
pub(crate) struct CappedBody {
    pub(crate) stored: rsid_core::tool_result_cap::StoredBody,
    /// #897: a hard cut of the head or the tail ran out of
    /// [`HARD_CUT_MAX_STEPS`], so that part may have given up much of its
    /// budget; recorded under [`HARD_CUT_STEPS_EXHAUSTED_KEY`].
    pub(crate) steps_exhausted: bool,
}

impl std::ops::Deref for CappedBody {
    type Target = rsid_core::tool_result_cap::StoredBody;

    fn deref(&self) -> &Self::Target {
        &self.stored
    }
}

impl CappedBody {
    /// The value recorded under `storage_truncation`: the cut's numbers, plus
    /// [`HARD_CUT_STEPS_EXHAUSTED_KEY`] when a hard cut ran out of steps.
    pub(crate) fn metadata(&self) -> serde_json::Value {
        let mut value = self.stored.metadata();
        if !self.steps_exhausted {
            return value;
        }
        if let Some(map) = value.as_object_mut() {
            map.insert(
                HARD_CUT_STEPS_EXHAUSTED_KEY.to_string(),
                serde_json::Value::Bool(true),
            );
        }
        value
    }
}

/// #897: the step budget of the hard cuts of one body, and whether a cut
/// spent it.
struct HardCutSteps {
    max: usize,
    exhausted: bool,
}

impl HardCutSteps {
    const fn new(max: usize) -> Self {
        Self {
            max,
            exhausted: false,
        }
    }
}

/// The stored content of an event: a `ToolResult` while the operator's cap is
/// on goes through [`redact_within_cap`]; anything else is redacted whole.
pub(crate) fn stored_event_content(event_type: EventType, content: &str) -> StoredContent<'_> {
    match redact_whole_body_values(content) {
        Cow::Borrowed(_) => stored_event_content_scrubbed(event_type, content),
        Cow::Owned(scrubbed) => stored_event_content_scrubbed(event_type, &scrubbed).into_owned(),
    }
}

/// The passes that run over a whole body before any storage-cap cut, so a cut
/// can never leave a fragment of what they replace in the head or tail:
/// - #1242: live session bearers, by exact value (`redact_aws_credentials`
///   repeats this pass per kept part);
/// - #7345: npm and Yarn registry auth values
///   (`credential_file_guard::redact_registry_credentials`, the pattern the
///   Claude `PostToolUse` hook applies to tool results since #7300). Its
///   values are any run of non-blank characters, so no position
///   `is_redaction_safe_cut` names is safe for it; redacting the whole body
///   first means the cap's safe-cut and hard-cut rules stay about the AWS
///   patterns only. Its marker holds no AWS label or key-id shape, so the AWS
///   pass after it leaves the marker as it is.
///
/// Borrowed (byte-identical) when neither changes anything.
fn redact_whole_body_values(text: &str) -> Cow<'_, str> {
    let scrubbed = rsi_common::session_token_redaction::redact_session_tokens(text);
    let registry = match redact_registry_credentials(&scrubbed) {
        Cow::Owned(redacted) => Some(redacted),
        Cow::Borrowed(_) => None,
    };
    registry.map_or(scrubbed, Cow::Owned)
}

/// #884, #7345: `text` as a whole-text column may be stored: session bearers
/// and registry auth values ([`redact_whole_body_values`]), then AWS shapes
/// (`redact_aws_credentials`). The same passes, in the same order, as an
/// uncapped [`stored_event_content`]; borrowed when nothing matched. Every
/// writer of a whole `conversation_events.content` (in-place rewrite, the
/// acknowledgement writer, a cold restore) uses this.
pub(crate) fn redact_stored_text(text: &str) -> Cow<'_, str> {
    match redact_whole_body_values(text) {
        Cow::Borrowed(_) => redact_aws_credentials(text),
        Cow::Owned(scrubbed) => Cow::Owned(redact_aws_credentials(&scrubbed).into_owned()),
    }
}

fn stored_event_content_scrubbed(event_type: EventType, content: &str) -> StoredContent<'_> {
    let cap = (event_type == EventType::ToolResult)
        .then(rsid_core::tool_result_cap::current_cap_bytes)
        .flatten();
    let Some(cap) = cap else {
        return StoredContent::Whole(redact_aws_credentials(content));
    };
    redact_within_cap(content, cap, |_| {})
}

/// The farthest (#886 review, Mac #1098) a cut walks back from its budget
/// looking for a safe position: at most this, and at most a quarter of the
/// budget. No pattern has a maximum match length (separators and values are
/// unbounded runs), so the bound is a retention choice, not a match length:
/// a kept part gives up at most this much of its budget, and a body with no
/// safe position that close to a cut takes [`redact_whole_then_cut`].
const CUT_SEARCH_MAX_BYTES: usize = 1024;

fn cut_search_bytes(budget: usize) -> usize {
    (budget / 4).min(CUT_SEARCH_MAX_BYTES)
}

/// #886: the stored form of a `ToolResult` body under a `cap`-byte storage
/// cap, redacted. `on_scan` is told the length of every slice handed to the
/// redactor (tests count it).
///
/// A body over the cap is cut first, and only the kept head and tail are
/// redacted ([`cut_then_redact`]); the omitted middle is never read. That
/// needs a position no credential match spans (`is_redaction_safe_cut`)
/// within [`cut_search_bytes`] of each cut. When either cut has none (a
/// single-line base64 blob, a newline-free run of words), that body is
/// redacted whole and the redacted text is cut ([`redact_whole_then_cut`]):
/// the scan cost bound is given up for that body only, so that the head and
/// tail still keep their budget. A body within the cap is redacted whole the
/// same way.
fn redact_within_cap(content: &str, cap: usize, on_scan: impl FnMut(usize)) -> StoredContent<'_> {
    redact_within_cap_steps(content, cap, HARD_CUT_MAX_STEPS, on_scan)
}

/// [`redact_within_cap`] with hard cuts of at most `max_steps` steps (tests
/// run a cut out of steps with a smaller budget).
fn redact_within_cap_steps(
    content: &str,
    cap: usize,
    max_steps: usize,
    mut on_scan: impl FnMut(usize),
) -> StoredContent<'_> {
    let mut steps = HardCutSteps::new(max_steps);
    if content.len() <= cap {
        return redact_whole_then_cut(content, cap, &mut steps, &mut on_scan);
    }
    let Some(stored) = cut_then_redact(content, cap, &mut steps, &mut on_scan) else {
        return redact_whole_then_cut(content, cap, &mut steps, &mut on_scan);
    };
    StoredContent::Capped(CappedBody {
        stored,
        steps_exhausted: steps.exhausted,
    })
}

/// `content` redacted whole, then, if that is over the cap, cut. The stored
/// head is a real prefix and the tail a real suffix of the redacted text,
/// which holds no match of any pattern (each became its marker), so no match
/// can be stored in part; each is also a redaction fixed point. A text the
/// patterns do not match can still hold a key-id shape a letter or digit
/// touches; a hard cut through it keeps no fragment of it (#890,
/// [`hard_cut_head_end`], [`hard_cut_tail_start`]).
fn redact_whole_then_cut<'c>(
    content: &'c str,
    cap: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> StoredContent<'c> {
    on_scan(content.len());
    let redacted = redact_aws_credentials(content);
    if redacted.len() <= cap {
        return StoredContent::Whole(redacted);
    }
    let (head_budget, tail_budget) = rsid_core::tool_result_cap::cut_budgets(cap);
    // Longer than the cap, so the two kept parts cannot overlap.
    let (head, head_end) = keep_head(&redacted, head_budget, steps, on_scan);
    let (tail, tail_start) = keep_tail(&redacted, tail_budget, steps, on_scan);
    let stored = rsid_core::tool_result_cap::assemble_stored_body(
        head,
        tail,
        tail_start - head_end,
        content.len(),
        cap,
    );
    StoredContent::Capped(CappedBody {
        stored,
        steps_exhausted: steps.exhausted,
    })
}

/// Head + marker + tail of `text` (longer than the cap), cut at safe
/// positions near the cap's head and tail budgets, each part then redacted;
/// `None` when either cut finds no safe position within
/// [`cut_search_bytes`]. Redacting a part cut at a safe position gives the
/// same text as redacting the whole and keeping that part. It reads only the
/// first head budget and the last tail budget of `text`, plus, when
/// redaction grew a part and no safe position is near its budget, that part
/// again for each hard-cut step ([`hard_cut_head_end`]).
fn cut_then_redact(
    text: &str,
    cap: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> Option<rsid_core::tool_result_cap::StoredBody> {
    use rsi_common::credential_redaction::{
        redaction_safe_cut_at_or_after_within, redaction_safe_cut_at_or_before_within,
    };
    let (head_budget, tail_budget) = rsid_core::tool_result_cap::cut_budgets(cap);
    let head_end =
        redaction_safe_cut_at_or_before_within(text, head_budget, cut_search_bytes(head_budget))?;
    let tail_start = redaction_safe_cut_at_or_after_within(
        text,
        text.len().saturating_sub(tail_budget),
        cut_search_bytes(tail_budget),
    )?
    .max(head_end);
    on_scan(head_end);
    let head = redact_aws_credentials(&text[..head_end]);
    on_scan(text.len() - tail_start);
    let tail = redact_aws_credentials(&text[tail_start..]);
    let (head, _) = keep_head(&head, head_budget, steps, on_scan);
    let (tail, _) = keep_tail(&tail, tail_budget, steps, on_scan);
    Some(rsid_core::tool_result_cap::assemble_stored_body(
        &head,
        &tail,
        tail_start - head_end,
        text.len(),
        cap,
    ))
}

/// At most `budget` bytes from the start of `redacted` (text the redactor
/// leaves unchanged): always a real prefix of it, and its length.
/// Preferably one ending at a safe position near the budget, which the
/// redactor also leaves unchanged. Without one, the prefix is cut hard at a
/// character boundary ([`hard_cut_head_end`]).
fn keep_head<'r>(
    redacted: &'r str,
    budget: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> (&'r str, usize) {
    use rsi_common::credential_redaction::redaction_safe_cut_at_or_before_within;
    if redacted.len() <= budget {
        return (redacted, redacted.len());
    }
    let window = cut_search_bytes(budget);
    let end =
        redaction_safe_cut_at_or_before_within(redacted, budget, window).unwrap_or_else(|| {
            hard_cut_head_end(
                redacted,
                redacted.floor_char_boundary(budget),
                steps,
                on_scan,
            )
        });
    (&redacted[..end], end)
}

/// #892: the most steps a hard cut takes, each one dropped key-id fragment
/// (reading at most 20 x 20 bytes) or one redaction of the kept part (at
/// most its budget). The patterns need at most three per part (see
/// [`hard_cut_head_end`]; `a_hard_cut_redacts_each_kept_part_at_most_three_times`
/// pins that on bodies built against the cut), so the bound only makes the
/// work finite by construction. #897: the edge rule (a whole key-id shape
/// against the marker gives up one byte) adds at most one step that reads
/// 20 bytes and redacts nothing. Past the bound the cut falls back to the
/// nearest safe position, which is always correct (#900: a fixed point that
/// splits no key-id run) but may give up much of the part; the stored body
/// records that (`hard_cut_steps_exhausted`).
const HARD_CUT_MAX_STEPS: usize = 6;

/// #890: where a hard cut of `redacted` (no safe position near the budget)
/// at or before `end` ends the kept head, so that the head stays a real
/// prefix of `redacted` and:
/// - ends in no key-id fragment: no `AKIA`/`ASIA` plus 0 to 16 of
///   `[A-Z0-9]` (`access_key_id_fragment_before`; one to three bytes of the
///   prefix alone hold no key-specific byte and stay, and #892 a shape
///   inside a longer `[A-Z0-9]` run on both sides is no fragment);
/// - is a redaction fixed point. The cut can turn a run that matched nothing
///   in the whole into a match. With the current patterns that is a key id
///   now ending the text (dropped as a fragment, or from its first byte, the
///   first byte the redactor would change) or a labelled identifier the cut
///   leaves exactly 40 letters long, a secret-key length: #892 the head then
///   first gives up one character, which makes it an identifier again,
///   instead of the whole value.
///
/// #892 bound: at most [`HARD_CUT_MAX_STEPS`] steps, so at most that many
/// redactions of the head. A dropped fragment leaves a byte that is not
/// `[A-Z0-9]`, or a run edge within a key id's length, before the end, and a
/// dropped value leaves its separator, so a cut needs at most three steps
/// and gives up at most two key-id lengths plus one character (41 bytes)
/// [inferred from the patterns; `a_hard_cut_keeps_all_but_two_key_id_lengths_of_each_budget`
/// checks it at every offset of bodies built against the cut].
///
/// It takes at most `steps.max` steps ([`HARD_CUT_MAX_STEPS`] outside
/// tests). Out of steps, it ends at the safe position at or before the end
/// reached (a prefix of a fixed point cut where no match spans is a fixed
/// point, and holds no part of a key id the cut hides) and sets
/// `steps.exhausted`, which the stored body records (#897).
fn hard_cut_head_end(
    redacted: &str,
    mut end: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> usize {
    use rsi_common::credential_redaction::{
        access_key_id_fragment_before, access_key_id_shape_ends_at, redaction_safe_cut_at_or_before,
    };
    let mut backed_off = false;
    for _ in 0..steps.max {
        if let Some(at) = access_key_id_fragment_before(redacted, end) {
            end = at;
            continue;
        }
        // #897: a whole shape left here is interior (a fragment would have
        // been dropped above); the head gives up its last byte so the marker
        // never sits right after a whole shape.
        if access_key_id_shape_ends_at(redacted, end) {
            end -= 1;
            continue;
        }
        let Some(changed) = first_changed_byte(&redacted[..end], on_scan) else {
            return end;
        };
        end = shorter_head_end(redacted, end, changed, &mut backed_off);
    }
    // #897: kept as defensive code, not asserted unreachable. No known body
    // gets here (`assert_hard_cut_keeps_real_head_and_tail` checks every body
    // built against the cut), but the patterns may change, and a panic on
    // the store's write path would lose the whole event instead of part of
    // its body. The stored body records the fallback.
    //
    // #900: it needs no key-id fragment check of its own. A safe position
    // never lies between two characters a match can hold, and every key-id
    // byte is one, so the fallback splits no `[A-Z0-9]` run: it keeps no part
    // of a shape, only whole ones with the boundary the text gives them (as
    // a safe cut near the budget does). The steps above never leave `end` at
    // a safe position right after a key-id byte (each moves to a match start,
    // a fragment start or into a run), so the head even ends at a character
    // no match can hold. It does not keep the 41-byte bound (that is what is
    // recorded). Pinned by
    // `a_hard_cut_out_of_steps_keeps_no_key_id_fragment_and_splits_no_run`.
    steps.exhausted = true;
    redaction_safe_cut_at_or_before(redacted, end)
}

/// Where redacting `head` first changes it, or `None` when it is a fixed
/// point. A marker starts with `[`, which no match does, so this is the
/// first match's start.
fn first_changed_byte(head: &str, on_scan: &mut impl FnMut(usize)) -> Option<usize> {
    on_scan(head.len());
    let Cow::Owned(rewritten) = redact_aws_credentials(head) else {
        return None;
    };
    let unchanged = head
        .bytes()
        .zip(rewritten.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    (unchanged < head.len()).then_some(unchanged)
}

/// The next head end once the head ending at `end` is not a fixed point and
/// first changes at `changed`: the first time, one character less (#892: a
/// 40-letter value becomes a 39-letter identifier), then the first changed
/// byte. Either is checked again by the next step.
fn shorter_head_end(redacted: &str, end: usize, changed: usize, backed_off: &mut bool) -> usize {
    let one_less = redacted.floor_char_boundary(end - 1);
    if !*backed_off && one_less > changed {
        *backed_off = true;
        return one_less;
    }
    redacted.floor_char_boundary(changed)
}

/// The mirror of [`keep_head`]: at most `budget` bytes from the end of
/// `redacted`, always a real suffix of it, and where in `redacted` it starts.
fn keep_tail<'r>(
    redacted: &'r str,
    budget: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> (&'r str, usize) {
    use rsi_common::credential_redaction::redaction_safe_cut_at_or_after_within;
    if redacted.len() <= budget {
        return (redacted, 0);
    }
    let window = cut_search_bytes(budget);
    let from = redacted.len() - budget;
    let start =
        redaction_safe_cut_at_or_after_within(redacted, from, window).unwrap_or_else(|| {
            hard_cut_tail_start(redacted, redacted.ceil_char_boundary(from), steps, on_scan)
        });
    (&redacted[start..], start)
}

/// #890: the mirror of [`hard_cut_head_end`]: where a hard cut at or after
/// `start` starts the kept tail. It starts with no part of a key-id shape the
/// cut splits (`access_key_id_fragment_after`: every byte of it would be a
/// key id's suffix), and after the last byte the redactor would change in
/// it, so it is a real suffix of `redacted` and a redaction fixed point.
///
/// #892: with every label judged on its own value (a label inside an
/// identifier is checked too), the only match a tail cut creates is a key id
/// now starting the text, so a cut gives up at most two key-id lengths,
/// within the same [`HARD_CUT_MAX_STEPS`] bound. Out of steps, it starts at
/// the safe position at or after the start reached and sets
/// `steps.exhausted` (#897).
fn hard_cut_tail_start(
    redacted: &str,
    mut start: usize,
    steps: &mut HardCutSteps,
    on_scan: &mut impl FnMut(usize),
) -> usize {
    use rsi_common::credential_redaction::{
        access_key_id_fragment_after, access_key_id_shape_starts_at, redaction_safe_cut_at_or_after,
    };
    for _ in 0..steps.max {
        if let Some(at) = access_key_id_fragment_after(redacted, start) {
            start = at;
            continue;
        }
        // #897: the mirror of the head's edge rule: no whole shape starts
        // right after the marker (its first byte is given up).
        if access_key_id_shape_starts_at(redacted, start) {
            start += 1;
            continue;
        }
        let Some(kept_from) = end_of_last_change(&redacted[start..], on_scan) else {
            return start;
        };
        start += kept_from;
    }
    // #897: defensive, as for the head; recorded in the stored body. #900:
    // the head's argument holds mirrored: the safe position splits no run,
    // so the tail starts with no part of a shape, and from the positions the
    // steps leave it starts at a character no match can hold.
    steps.exhausted = true;
    redaction_safe_cut_at_or_after(redacted, start)
}

/// Where in `tail` the bytes after the last one redacting it changes start,
/// or `None` when it is a fixed point. A marker ends with `]`, which no
/// match does.
fn end_of_last_change(tail: &str, on_scan: &mut impl FnMut(usize)) -> Option<usize> {
    on_scan(tail.len());
    let Cow::Owned(rewritten) = redact_aws_credentials(tail) else {
        return None;
    };
    let unchanged = tail
        .bytes()
        .rev()
        .zip(rewritten.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (unchanged < tail.len()).then(|| tail.ceil_char_boundary(tail.len() - unchanged))
}

/// #884: a `tool_input` or `metadata` value as it may be stored: every string
/// and key with AWS-shaped credential values redacted; borrowed (no copy)
/// when nothing matched. #7345: every string also has its npm and Yarn
/// registry auth values redacted first (a Bash `tool_input` such as
/// `echo //host/:_authToken=VALUE >> .npmrc`). #7437: a string under an
/// object key that names a registry auth value (`{"_authToken": "V"}`) is
/// redacted whole, and a string holding JSON text is redacted in its encoded
/// form (`{\"_auth\":\"V\"}`, `x\n_authToken=V`).
pub(crate) fn stored_json(value: &serde_json::Value) -> Cow<'_, serde_json::Value> {
    if !json_may_hold_registry_credentials(value) {
        return redact_aws_credentials_in_json(value).map_or(Cow::Borrowed(value), Cow::Owned);
    }
    let mut registry = value.clone();
    if !redact_registry_credentials_in_json(&mut registry) {
        return redact_aws_credentials_in_json(value).map_or(Cow::Borrowed(value), Cow::Owned);
    }
    match redact_aws_credentials_in_json(&registry) {
        Some(redacted) => Cow::Owned(redacted),
        None => Cow::Owned(registry),
    }
}

/// The row's metadata with the cut recorded under
/// [`rsid_core::tool_result_cap::TRUNCATION_METADATA_KEY`]. Existing keys
/// (`is_error`, ...) are kept; a metadata value that is not an object stays as
/// it is, and the marker inside the body still names the cut.
pub(crate) fn metadata_with_truncation(
    existing: Option<&serde_json::Value>,
    truncated: &CappedBody,
) -> serde_json::Value {
    let mut map = match existing {
        Some(serde_json::Value::Object(map)) => map.clone(),
        None | Some(serde_json::Value::Null) => serde_json::Map::new(),
        Some(other) => return other.clone(),
    };
    map.insert(
        rsid_core::tool_result_cap::TRUNCATION_METADATA_KEY.to_string(),
        truncated.metadata(),
    );
    serde_json::Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_session;
    use rsid_core::tool_result_cap;
    use serde_json::json;
    use std::path::PathBuf;

    fn tool_result(
        session_id: Uuid,
        sequence: i32,
        content: String,
        metadata: Option<serde_json::Value>,
    ) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            offload_id: None,
            session_id,
            sequence,
            event_type: EventType::ToolResult,
            role: None,
            content,
            tool_name: Some("Bash".into()),
            tool_input: None,
            created_at: Utc::now(),
            tool_use_id: Some(format!("tool-{sequence}")),
            metadata: metadata.map(Box::new),
        }
    }

    fn store_with_session() -> (Store, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store
            .insert_session(&test_session(id, PathBuf::from("/tmp/events")))
            .unwrap();
        (store, id)
    }

    fn stored(store: &Store, session: Uuid, sequence: i32) -> ConversationEvent {
        store
            .load_events(session)
            .unwrap()
            .into_iter()
            .find(|event| event.sequence == sequence)
            .expect("stored event")
    }

    /// 200 KB of numbered lines: the first and last lines are recognisable.
    fn big_body() -> String {
        (0..8000)
            .map(|line| format!("line {line:05} of the cargo output\n"))
            .collect()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_over_cap_tool_result_is_stored_as_head_marker_tail() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let cap = 32 * 1024;
        let (store, session) = store_with_session();
        let body = big_body();
        assert!(body.len() > 6 * cap);
        let event = tool_result(session, 1, body.clone(), Some(json!({"is_error": true})));
        store.insert_event(&event).unwrap();

        let row = stored(&store, session, 1);
        assert!(row.content.len() <= cap, "{}", row.content.len());
        assert!(row.content.starts_with("line 00000 of the cargo output\n"));
        assert!(row.content.ends_with("line 07999 of the cargo output\n"));
        assert!(
            row.content
                .contains(&format!("of {} bytes omitted", body.len())),
            "the marker names the original byte count"
        );
        let truncation = row
            .metadata
            .as_deref()
            .and_then(|metadata| metadata.get(tool_result_cap::TRUNCATION_METADATA_KEY))
            .cloned()
            .expect("the cut is recorded in metadata");
        let head = usize::try_from(truncation["head_bytes"].as_u64().unwrap()).unwrap();
        let tail = usize::try_from(truncation["tail_bytes"].as_u64().unwrap()).unwrap();
        assert_eq!(truncation["original_bytes"], body.len());
        assert_eq!(truncation["cap_bytes"], cap);
        assert!(body.starts_with(&row.content[..head]));
        assert!(body.ends_with(&row.content[row.content.len() - tail..]));
        assert_eq!(
            row.metadata.as_deref().and_then(|m| m.get("is_error")),
            Some(&json!(true)),
            "existing metadata keys survive"
        );
        // Storage only: the event the caller holds is the whole body.
        assert_eq!(event.content, body);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_over_cap_tool_result_without_metadata_still_records_the_cut() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();
        let body = big_body();
        store
            .insert_event(&tool_result(session, 1, body.clone(), None))
            .unwrap();
        let row = stored(&store, session, 1);
        let metadata = row.metadata.expect("cut recorded");
        assert_eq!(
            metadata[tool_result_cap::TRUNCATION_METADATA_KEY]["original_bytes"],
            body.len()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_tool_result_within_the_cap_and_other_event_types_are_stored_unchanged() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();
        let small = "ok\n".repeat(10_000);
        assert!(small.len() < 32 * 1024);
        let exact = "y".repeat(32 * 1024);
        store
            .insert_event(&tool_result(
                session,
                1,
                small.clone(),
                Some(json!({"is_error": false})),
            ))
            .unwrap();
        store
            .insert_event(&tool_result(session, 2, exact.clone(), None))
            .unwrap();
        let mut message = tool_result(session, 3, big_body(), None);
        message.event_type = EventType::Message;
        message.role = Some(Role::Assistant);
        message.tool_name = None;
        message.tool_use_id = None;
        store.insert_event(&message).unwrap();

        let small_row = stored(&store, session, 1);
        assert_eq!(small_row.content, small);
        assert_eq!(
            small_row.metadata.as_deref(),
            Some(&json!({"is_error": false}))
        );
        let exact_row = stored(&store, session, 2);
        assert_eq!(exact_row.content, exact);
        assert_eq!(exact_row.metadata, None);
        assert_eq!(stored(&store, session, 3).content, message.content);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn turning_the_cap_off_stores_tool_results_whole() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(0);
        let (store, session) = store_with_session();
        let body = big_body();
        store
            .insert_event(&tool_result(session, 1, body.clone(), None))
            .unwrap();
        let row = stored(&store, session, 1);
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        assert_eq!(row.content, body);
        assert_eq!(row.metadata, None);
    }

    /// #179 and #215: an in-place rewrite must keep exactly the pasted image
    /// names its row carries. It may move a name out of its content only when
    /// the row's tool input or metadata still names it; it may neither add a
    /// name nor drop one, and a refused rewrite leaves the row exactly as it
    /// was.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn update_event_content_keeps_the_rows_paste_names_and_refuses_a_new_one() {
        let (store, session) = store_with_session();
        let upload = format!("{}.png", "a".repeat(64));
        let in_metadata = format!("{}.webp", "b".repeat(64));
        let fresh = format!("{}.jpg", "c".repeat(64));
        let tui = "0123abcd-0123-4abc-8def-0123456789ab.png";
        let original = format!("ran it\n/home/op/.rsi/paste/rsid/{upload}\nexit 0");
        let mut event = tool_result(
            session,
            1,
            original,
            Some(json!({ "attachment": in_metadata })),
        );
        event.tool_input = Some(Box::new(json!({ "path": tui })));
        let id = store.insert_event(&event).unwrap();

        let kept = format!("[offloaded] {upload} {in_metadata} {tui}");
        store.update_event_content(id, &kept).unwrap();
        assert_eq!(stored(&store, session, 1).content, kept);
        // `in_metadata` and `tui` leave the content but the row's metadata
        // and tool input, which the rewrite does not touch, still name them.
        let stub = format!("[offloaded] {upload}");
        store.update_event_content(id, &stub).unwrap();
        assert_eq!(stored(&store, session, 1).content, stub);

        let refused = store.update_event_content(id, "[offloaded]").unwrap_err();
        assert!(
            refused.to_string().contains("paste_reference_dropped")
                && refused.to_string().contains(&upload),
            "{refused}"
        );
        assert_eq!(stored(&store, session, 1).content, stub);

        for adding in [
            format!("[offloaded] {upload} now names {fresh}"),
            format!("[offloaded] {fresh}"),
        ] {
            let refused = store.update_event_content(id, &adding).unwrap_err();
            assert!(
                refused.to_string().contains("paste_reference_added"),
                "{refused}"
            );
            assert_eq!(stored(&store, session, 1).content, stub);
        }

        let missing = store.update_event_content(id + 1, "anything").unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("is not a live conversation event"),
            "{missing}"
        );
    }

    /// #215: the invariant the drop refusal protects. A row that is the only
    /// stored text naming a pasted image still names it, for the "ever
    /// referenced" scan paste retention runs, after every rewrite attempt:
    /// a rewrite that would drop the name is refused, one that keeps it in a
    /// stub succeeds, and the scan finds the name either way.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_rewrite_that_would_drop_the_only_paste_reference_is_refused_and_the_scan_still_finds_it() {
        let _guard = tool_result_cap::test_serial_guard();
        let (store, session) = store_with_session();
        let only = format!("{}.gif", "d".repeat(64));
        let original = format!(
            "cat /home/op/.rsi/paste/rsid/{only}\n{}",
            "a long tool output line\n".repeat(50)
        );
        let id = store
            .insert_event(&tool_result(session, 1, original.clone(), None))
            .unwrap();
        let scanned = |store: &Store| {
            let mut names = std::collections::BTreeSet::new();
            let mut after = 0;
            loop {
                let next = store
                    .paste_reference_scan_chunk(
                        crate::store::PasteReferenceSource::ConversationEvents,
                        after,
                        16,
                        &mut |text: &str| {
                            rsi_common::input_assets::paste_image_names_in(text, &mut |name| {
                                names.insert(name);
                            });
                        },
                    )
                    .unwrap();
                match next {
                    Some(next) => after = next,
                    None => break,
                }
            }
            names
        };
        assert!(scanned(&store).contains(&only));

        for dropping in ["[offloaded]", "[offloaded] see the earlier read", ""] {
            let refused = store.update_event_content(id, dropping).unwrap_err();
            assert!(
                refused.to_string().contains("paste_reference_dropped"),
                "{refused}"
            );
            assert_eq!(stored(&store, session, 1).content, original);
            assert!(scanned(&store).contains(&only), "after {dropping:?}");
        }

        let stub = format!("[offloaded] read {only}");
        store.update_event_content(id, &stub).unwrap();
        assert_eq!(stored(&store, session, 1).content, stub);
        assert!(scanned(&store).contains(&only));
    }

    // #884: synthetic placeholders only (AWS's documented example key id and
    // obviously fake secret/token values), never real credential output.
    const EXAMPLE_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const EXAMPLE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EXAMPLE_TOKEN: &str = "FwoGZXIvYXdzEXAMPLEtokenEXAMPLE+token/EXAMPLE==";

    fn aws_env_lines(key_id: &str, secret: &str, token: &str) -> String {
        format!(
            "AWS_ACCESS_KEY_ID={key_id}\nAWS_SECRET_ACCESS_KEY={secret}\n\
             AWS_SESSION_TOKEN={token}\n"
        )
    }

    fn redacted_env_lines() -> String {
        use rsi_common::credential_redaction::{
            AWS_ACCESS_KEY_ID_MARKER, AWS_SECRET_ACCESS_KEY_MARKER, AWS_SESSION_TOKEN_MARKER,
        };
        aws_env_lines(
            AWS_ACCESS_KEY_ID_MARKER,
            AWS_SECRET_ACCESS_KEY_MARKER,
            AWS_SESSION_TOKEN_MARKER,
        )
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn aws_credentials_are_stored_redacted_in_content_tool_input_and_metadata() {
        use rsi_common::credential_redaction::{
            AWS_ACCESS_KEY_ID_MARKER, AWS_SECRET_ACCESS_KEY_MARKER,
        };
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();

        let mut tool_use = tool_result(session, 1, String::new(), None);
        tool_use.event_type = EventType::ToolUse;
        tool_use.tool_input = Some(Box::new(json!({
            "command": format!("aws configure set aws_secret_access_key {EXAMPLE_SECRET}")
        })));
        let raw_output = format!(
            "HOME=/home/agent\n{}AWS_REGION=us-east-1\n",
            aws_env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN)
        );
        let result = tool_result(
            session,
            2,
            raw_output.clone(),
            Some(
                json!({"is_error": false, "stdout": format!("ok\n{EXAMPLE_KEY_ID}"), "raw": format!("{{\"SecretAccessKey\": \"{EXAMPLE_SECRET}\"}}")}),
            ),
        );
        let mut message = tool_result(session, 3, format!("The key id is {EXAMPLE_KEY_ID}."), None);
        message.event_type = EventType::Message;
        message.role = Some(Role::Assistant);
        store.insert_event(&tool_use).unwrap();
        store.insert_event(&result).unwrap();
        let message_id = store.insert_event(&message).unwrap();

        assert_eq!(
            stored(&store, session, 1).tool_input.as_deref(),
            Some(&json!({
                "command": format!("aws configure set aws_secret_access_key {AWS_SECRET_ACCESS_KEY_MARKER}")
            }))
        );
        let row = stored(&store, session, 2);
        assert_eq!(
            row.content,
            format!(
                "HOME=/home/agent\n{}AWS_REGION=us-east-1\n",
                redacted_env_lines()
            )
        );
        assert_eq!(
            row.metadata.as_deref(),
            Some(&json!({
                "is_error": false,
                "stdout": format!("ok\n{AWS_ACCESS_KEY_ID_MARKER}"),
                "raw": format!("{{\"SecretAccessKey\": \"{AWS_SECRET_ACCESS_KEY_MARKER}\"}}")
            }))
        );
        assert_eq!(
            stored(&store, session, 3).content,
            format!("The key id is {AWS_ACCESS_KEY_ID_MARKER}.")
        );
        // Storage only: the event the caller holds is unchanged.
        assert_eq!(result.content, raw_output);

        // An in-place rewrite is redacted the same way.
        store
            .update_event_content(message_id, &format!("stub {EXAMPLE_KEY_ID}"))
            .unwrap();
        assert_eq!(
            stored(&store, session, 3).content,
            format!("stub {AWS_ACCESS_KEY_ID_MARKER}")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn text_without_aws_credentials_is_stored_byte_identical() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();
        let plain = "commit 18ba85c6fe3dc80bec270a5639060ad42ed878b4\n\
             sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\n\
             blob QUtJQUlPU0ZPRE5ON0VYQU1QTEU=\n\
             wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n\
             rotate the secret access key and the session token weekly\n"
            .to_string();
        let metadata = json!({"is_error": false, "digest": "QUtJQUlPU0ZPRE5ON0VYQU1QTEU="});
        store
            .insert_event(&tool_result(
                session,
                1,
                plain.clone(),
                Some(metadata.clone()),
            ))
            .unwrap();
        let row = stored(&store, session, 1);
        assert_eq!(row.content, plain);
        assert_eq!(row.metadata.as_deref(), Some(&metadata));
    }

    /// Credentials on every 7th line, so the head and the tail both hold some.
    fn lines_with_env_every_seventh(env: &str, count: usize) -> String {
        (0..count)
            .map(|line| match line % 7 {
                0 => env.to_string(),
                _ => format!("line {line:05} of the cargo output\n"),
            })
            .collect()
    }

    /// Every stored line is a whole redacted env line, a whole filler line or
    /// part of the cap marker, and the stored text is a fixed point of the
    /// redaction.
    fn assert_stored_lines_are_whole_and_redacted(content: &str) {
        let redacted_env = redacted_env_lines();
        let allowed: Vec<&str> = redacted_env.lines().collect();
        for line in content.lines() {
            let whole = allowed.contains(&line)
                || (line.starts_with("line ") && line.ends_with(" of the cargo output"))
                || line.starts_with("[... ")
                || line.is_empty();
            assert!(whole, "stored line {line:?}");
        }
        assert_eq!(redact_aws_credentials(content), content);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_over_cap_tool_result_stores_a_redacted_head_and_tail_and_the_raw_length() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let cap = 32 * 1024;
        let (store, session) = store_with_session();
        let raw = lines_with_env_every_seventh(
            &aws_env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN),
            6000,
        );
        store
            .insert_event(&tool_result(session, 1, raw.clone(), None))
            .unwrap();

        let row = stored(&store, session, 1);
        assert!(row.content.len() <= cap, "{}", row.content.len());
        assert!(row.content.starts_with(&redacted_env_lines()));
        assert!(
            row.content
                .contains(&format!("of {} bytes omitted", raw.len()))
        );
        assert_stored_lines_are_whole_and_redacted(&row.content);
        let truncation =
            &row.metadata.expect("cut recorded")[tool_result_cap::TRUNCATION_METADATA_KEY];
        // The provider's byte count, not the redacted one (#886).
        assert_eq!(truncation["original_bytes"], raw.len());
    }

    /// The 8-byte windows of `content` that are also inside the credential
    /// `value`: any stored fragment of 8 or more bytes of it shows up here.
    fn leaked_fragments<'c>(content: &'c str, value: &str) -> Vec<&'c str> {
        content
            .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')))
            .filter(|run| run.len() >= 8)
            .flat_map(|run| (0..=run.len() - 8).map(move |start| &run[start..start + 8]))
            .filter(|window| value.contains(window))
            .collect()
    }

    /// #886 item 5: a credential at every offset across the head cut and the
    /// tail cut is never stored in part, and the stored body stays within the
    /// cap and is a fixed point of the redaction.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_credential_straddling_the_cap_cut_is_never_stored_in_part() {
        let cap = 4096;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let long_token = format!("FwoGZXIvYXdzEXAMPLE{}+/token==", "0aB9".repeat(300));
        let credentials = [
            (EXAMPLE_KEY_ID.to_string(), EXAMPLE_KEY_ID.to_string()),
            (
                format!("aws_secret_access_key={EXAMPLE_SECRET}"),
                EXAMPLE_SECRET.to_string(),
            ),
            (
                format!("\"SessionToken\": \"{EXAMPLE_TOKEN}\""),
                EXAMPLE_TOKEN.to_string(),
            ),
            // Longer than the whole omitted region: it spans both cuts.
            (
                format!("aws_session_token={long_token}"),
                long_token.clone(),
            ),
        ];
        let filler = |bytes: usize| ".".repeat(bytes);
        for (credential, value) in &credentials {
            let len = credential.len();
            for body_len in [cap + 300, 3 * cap] {
                let tail_cut = body_len - tail_budget;
                let starts = (head_budget.saturating_sub(len + 2)..head_budget + 2)
                    .chain(tail_cut.saturating_sub(len + 2)..tail_cut + 2);
                for start in starts {
                    let Some(rest) = body_len.checked_sub(start + len) else {
                        continue;
                    };
                    let body = format!("{}{credential}{}", filler(start), filler(rest));
                    let stored = redact_within_cap(&body, cap, |_| {});
                    let content = stored.as_str();
                    assert!(content.len() <= cap, "{} at {start}", content.len());
                    assert_eq!(redact_aws_credentials(content), content, "at {start}");
                    assert_eq!(
                        leaked_fragments(content, value),
                        Vec::<&str>::new(),
                        "{credential:.40} at {start}"
                    );
                }
            }
        }
    }

    /// #886 item 5: redacting a capped body reads at most the cap of it,
    /// whatever its size.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn capped_redaction_scans_at_most_the_cap_of_a_multi_megabyte_body() {
        let cap = 32 * 1024;
        let raw = lines_with_env_every_seventh(
            &aws_env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN),
            220_000,
        );
        assert!(raw.len() >= 8 * 1024 * 1024, "{}", raw.len());
        let mut scanned = 0;
        let stored = redact_within_cap(&raw, cap, |bytes| scanned += bytes);
        assert!(scanned <= cap, "scanned {scanned} of {} bytes", raw.len());
        let truncation = stored.truncation().expect("over the cap");
        assert_eq!(truncation.original_bytes, raw.len());
        assert!(stored.as_str().len() <= cap);
        assert!(stored.as_str().starts_with(&redacted_env_lines()));
        assert_stored_lines_are_whole_and_redacted(stored.as_str());
    }

    /// #886 review (Mac #1098): a body whose cut regions hold no position a
    /// match cannot span (a single-line base64 blob, a newline-free run of
    /// words and blanks) keeps substantially its head and tail budget, not
    /// just the marker, and still stores no credential in part.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_body_with_no_safe_cut_near_the_cap_still_keeps_its_head_and_tail() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        // The floor: at most 1 KiB of either budget may be given up.
        let (head_floor, tail_floor) = (head_budget - 1024, tail_budget - 1024);
        assert_eq!((head_floor, tail_floor), (15_232, 15_232));
        let base64 = "QmFzZTY0IGJsb2Igd2l0aCBubyBwdW5jdHVhdGlvbg+/".repeat(3_000);
        let words = "lorem ipsum dolor sit amet ".repeat(5_000);
        let blobs = [
            base64.clone(),
            words.clone(),
            // Credentials beside both cuts, inside the unbroken run.
            format!(
                "{} {EXAMPLE_KEY_ID} aws_session_token={EXAMPLE_TOKEN} {}",
                &base64[..head_budget - 30],
                &base64[..3 * cap]
            ),
            format!(
                "{}aws_secret_access_key={EXAMPLE_SECRET} {EXAMPLE_KEY_ID} {}",
                &words[..3 * cap],
                &words[..tail_budget - 40]
            ),
            // Not a key id in the whole (a letter or digit touches each), but
            // one once a cut at the budget ends or starts the kept part there:
            // the kept part then stops short of it (#890).
            format!(
                "{}{EXAMPLE_KEY_ID}{}{EXAMPLE_KEY_ID}+/{}",
                &base64[..head_budget - 20],
                &base64[..2 * cap + 440],
                &base64[..tail_budget - 22]
            ),
        ];
        for (case, blob) in blobs.iter().enumerate() {
            assert!(blob.len() > 3 * cap, "{}", blob.len());
            let (head, tail) = assert_hard_cut_keeps_real_head_and_tail(blob, cap);
            assert!(
                head.len() >= head_floor && tail.len() >= tail_floor,
                "case {case}: kept {} + {} of {head_budget} + {tail_budget}",
                head.len(),
                tail.len()
            );
            for value in [EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN] {
                assert_eq!(
                    leaked_fragments(&format!("{head}\n{tail}"), value),
                    Vec::<&str>::new(),
                    "case {case}"
                );
            }
        }
    }

    /// The stored head and tail of `blob` capped at `cap`, after checking the
    /// stored body: within the cap, the raw length recorded, a redaction
    /// fixed point, and its head and tail the real prefix and suffix of the
    /// redacted blob (#890), not only of the right length.
    fn assert_hard_cut_keeps_real_head_and_tail(blob: &str, cap: usize) -> (String, String) {
        let redacted = redact_aws_credentials(blob);
        let stored = redact_within_cap(blob, cap, |_| {});
        let content = stored.as_str();
        let truncation = stored.truncation().expect("over the cap");
        assert!(content.len() <= cap, "{}", content.len());
        assert_eq!(truncation.original_bytes, blob.len());
        // #897: no body built against the cut runs a hard cut out of steps.
        assert!(!truncation.steps_exhausted);
        assert_eq!(redact_aws_credentials(content), content);
        let head = &content[..truncation.head_bytes];
        let tail = &content[content.len() - truncation.tail_bytes..];
        let head_end = head.len().saturating_sub(40);
        assert!(
            redacted.starts_with(head),
            "head ends {:?}",
            &head[head_end..]
        );
        assert!(
            redacted.ends_with(tail),
            "tail starts {:?}",
            &tail[..tail.len().min(40)]
        );
        (head.to_string(), tail.to_string())
    }

    /// #890: a key id the whole body does not redact (a letter or digit
    /// touches it) that straddles a hard cut at any offset leaves no
    /// recognisable fragment in the stored body: the head ends in no `AKIA`
    /// plus 0..16 of the following characters, the tail starts with no
    /// suffix of the key id, and no 8 bytes of it are stored. One to three
    /// bytes of the public prefix (`A`, `AK`, `AKI`) at the head end hold no
    /// key-specific byte and may stay.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_key_id_straddling_a_hard_cut_leaves_no_fragment_of_it_stored() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let (head_floor, tail_floor) = (head_budget - 1024, tail_budget - 1024);
        let key = EXAMPLE_KEY_ID;
        let base64 = "QmFzZTY0IGJsb2Igd2l0aCBubyBwdW5jdHVhdGlvbg+/".repeat(3_000);
        let mut blobs = Vec::new();
        // `into` bytes of the key id lie before the head cut.
        for (left, right) in [('x', 'Q'), ('/', 'Q'), ('x', '+')] {
            for into in 0..=key.len() {
                let start = head_budget - into;
                blobs.push(format!(
                    "{}{left}{key}{right}{}",
                    &base64[..start - 1],
                    &base64[..3 * cap]
                ));
            }
        }
        // `into` bytes of the key id lie before the tail cut.
        for (left, right) in [('x', '+'), ('7', '/')] {
            for into in 0..=key.len() {
                let after = tail_budget + into - key.len() - 1;
                blobs.push(format!(
                    "{}{left}{key}{right}{}",
                    &base64[..3 * cap],
                    &base64[..after]
                ));
            }
        }
        for blob in &blobs {
            // Not a credential in the whole body: only a cut can make it one.
            assert_eq!(redact_aws_credentials(blob), blob.as_str());
            let (head, tail) = assert_hard_cut_keeps_real_head_and_tail(blob, cap);
            assert!(head.len() >= head_floor && tail.len() >= tail_floor);
            let tail_start = &tail[..tail.len().min(40)];
            let head_end = &head[head.len() - 40..];
            for n in 4..=key.len() {
                assert!(!head.ends_with(&key[..n]), "head ends {head_end:?}");
            }
            for n in 0..key.len() {
                assert!(!tail.starts_with(&key[n..]), "tail starts {tail_start:?}");
            }
            assert_eq!(
                leaked_fragments(&format!("{head}\n{tail}"), key),
                Vec::<&str>::new()
            );
        }
    }

    /// #892: bodies with no safe cut, built against the hard cut: a dense run
    /// of key-id prefixes (upper case, then with digits), base64 with such a
    /// run across both cuts, labelled 41-letter identifiers (a cut makes one
    /// 40 letters long, a secret-key length), identifiers ending in a key-id
    /// shape, and the reverse order of the last two.
    fn hard_cut_adversarial_bodies(cap: usize) -> Vec<(&'static str, String)> {
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let base64 = "QmFzZTY0IGJsb2Igd2l0aCBubyBwdW5jdHVhdGlvbg+/".repeat(3_000);
        let run = "AKIA".repeat(25);
        let units = |unit: String, count: usize| unit.repeat(count);
        vec![
            ("dense prefixes", "AKIA".repeat(30_000)),
            ("dense prefixes and digits", "ASIA7".repeat(24_000)),
            (
                "base64 with a prefix run across both cuts",
                format!(
                    "{}{run}{}{run}{}",
                    &base64[..head_budget - 50],
                    &base64[..2 * cap + 400],
                    &base64[..tail_budget - 50]
                ),
            ),
            (
                "41-letter identifiers",
                units(format!("secretaccesskey: {} ", "q".repeat(41)), 2_000),
            ),
            (
                "identifiers ending in a key-id shape",
                units(format!("secretaccesskey:{}AKIAXYZ", "q".repeat(40)), 1_700),
            ),
            (
                "key-id shapes then identifiers",
                units(
                    format!("xAKIAXYZ secretaccesskey: {} ", "q".repeat(41)),
                    1_700,
                ),
            ),
        ]
    }

    /// `body` with `shift` filler letters before and after it, so the head
    /// and the tail cut land at every offset of its repeating unit.
    fn shifted(body: &str, shift: usize) -> String {
        let filler = "q".repeat(shift);
        format!("{filler}{body}{filler}")
    }

    /// #892 item 1: a hard cut keeps all but at most 41 bytes (two key-id
    /// lengths and one character) of each kept part's budget, wherever it
    /// lands in a body built against it, and the stored body keeps every
    /// #886/#890 invariant. A cut that shortens a labelled identifier to a
    /// secret-key length gives up one character, not the value.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_hard_cut_keeps_all_but_two_key_id_lengths_of_each_budget() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        for (name, body) in hard_cut_adversarial_bodies(cap) {
            for shift in 0..64 {
                let blob = shifted(&body, shift);
                assert!(blob.len() > 3 * cap, "{name}: {}", blob.len());
                let (head, tail) = assert_hard_cut_keeps_real_head_and_tail(&blob, cap);
                assert!(
                    head.len() + 41 >= head_budget && tail.len() + 41 >= tail_budget,
                    "{name} +{shift}: kept {} + {} of {head_budget} + {tail_budget}",
                    head.len(),
                    tail.len()
                );
                for value in [EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN] {
                    assert_eq!(
                        leaked_fragments(&format!("{head}\n{tail}"), value),
                        Vec::<&str>::new(),
                        "{name} +{shift}"
                    );
                }
                if name == "41-letter identifiers" {
                    assert!(head.len() + 1 >= head_budget, "+{shift}: {}", head.len());
                }
            }
        }
    }

    /// #892 item 1: a label inside a value kept as an identifier has its own
    /// 40-letter value redacted in the whole body, so a tail cut that drops
    /// the outer label creates no new match there and the tail keeps its
    /// budget (#886 floor) instead of shrinking to the last unit.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_label_freed_by_the_tail_cut_was_already_redacted_and_the_tail_keeps_its_budget() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let (head_floor, tail_floor) = (head_budget - 1024, tail_budget - 1024);
        // Each label's value runs into the next label: 30 + 15 letters (an
        // identifier), then 25 + 15 letters (a secret-key length); the last
        // value has no label after it and stays a 25-letter identifier.
        let body: String = (0..2_400)
            .map(|unit| {
                let letters = if unit % 2 == 0 { 30 } else { 25 };
                format!("secretaccesskey:{}", "q".repeat(letters))
            })
            .collect();
        let redacted = redact_aws_credentials(&body);
        assert_eq!(
            redacted
                .matches(rsi_common::credential_redaction::AWS_SECRET_ACCESS_KEY_MARKER)
                .count(),
            1_199
        );
        for shift in 0..64 {
            let blob = shifted(&body, shift);
            assert!(blob.len() > 3 * cap, "{}", blob.len());
            let (head, tail) = assert_hard_cut_keeps_real_head_and_tail(&blob, cap);
            assert!(
                head.len() >= head_floor && tail.len() >= tail_floor,
                "+{shift}: kept {} + {} of {head_budget} + {tail_budget}",
                head.len(),
                tail.len()
            );
        }
    }

    /// #892 item 2: the hard cut redacts each kept part a bounded number of
    /// times (at most three scans of at most its budget), whatever the body:
    /// the body is read once whole, then the head and the tail at most three
    /// times each. The counter is the bytes handed to the redactor.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_hard_cut_redacts_each_kept_part_at_most_three_times() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        for (name, body) in hard_cut_adversarial_bodies(cap) {
            for shift in (0..64).step_by(3) {
                let blob = shifted(&body, shift);
                let (mut scans, mut scanned) = (0, 0);
                let stored = redact_within_cap(&blob, cap, |bytes| {
                    scans += 1;
                    scanned += bytes;
                });
                assert!(stored.truncation().is_some(), "{name}");
                assert!(scans <= 1 + 3 + 3, "{name} +{shift}: {scans} scans");
                assert!(
                    scanned <= blob.len() + 3 * (head_budget + tail_budget),
                    "{name} +{shift}: scanned {scanned} of {}",
                    blob.len()
                );
            }
        }
    }

    /// #892 item 2: a hard cut that runs out of steps ends at the nearest
    /// safe position instead (here the line break), which is a fixed point;
    /// with its steps the same cut gives up only what it must.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_hard_cut_out_of_steps_falls_back_to_the_nearest_safe_position() {
        let unit = format!("secretaccesskey: {} ", "q".repeat(41));
        let text = format!("{}\n{}", "q".repeat(100), unit.repeat(10));
        assert_eq!(redact_aws_credentials(&text), text.as_str());
        // The cut leaves the sixth value exactly 40 letters long.
        let end = 101 + 5 * unit.len() + "secretaccesskey: ".len() + 40;
        assert_eq!(
            hard_cut_head_end(&text, end, &mut default_steps(), &mut |_| {}),
            end - 1
        );
        let fallback = hard_cut_head_end(&text, end, &mut HardCutSteps::new(1), &mut |_| {});
        assert_eq!(fallback, 101);
        for head_end in [end - 1, fallback] {
            let head = &text[..head_end];
            assert_eq!(redact_aws_credentials(head), head);
        }
        // A key id the whole does not redact (a letter before it) starts the
        // tail once the cut drops that letter.
        let text = format!("x{EXAMPLE_KEY_ID}+{}\n{}", "q".repeat(50), "q".repeat(100));
        assert_eq!(redact_aws_credentials(&text), text.as_str());
        let full = 1 + EXAMPLE_KEY_ID.len();
        assert_eq!(
            hard_cut_tail_start(&text, 1, &mut default_steps(), &mut |_| {}),
            full
        );
        let fallback = hard_cut_tail_start(&text, 1, &mut HardCutSteps::new(1), &mut |_| {});
        assert_eq!(fallback, full + 1 + 50);
        for tail_start in [full, fallback] {
            let tail = &text[tail_start..];
            assert_eq!(redact_aws_credentials(tail), tail);
        }
    }

    fn default_steps() -> HardCutSteps {
        HardCutSteps::new(HARD_CUT_MAX_STEPS)
    }

    /// #897 item 1: a hard cut that runs out of steps falls back to the
    /// nearest safe position (here the line break more than a search window
    /// before the head budget), and the stored body records that under
    /// `storage_truncation.hard_cut_steps_exhausted`. With its steps the same
    /// cut gives up one character and records only the cut's four numbers.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_hard_cut_out_of_steps_is_recorded_in_the_storage_truncation() {
        let cap = 32 * 1024;
        let (head_budget, _) = tool_result_cap::cut_budgets(cap);
        let label = "secretaccesskey: ";
        let unit = format!("{label}{} ", "q".repeat(41));
        // The head budget leaves the 21st value exactly 40 letters long, and
        // the line break before the values lies outside the search window,
        // so the head is cut hard.
        let pad = head_budget - 1 - 20 * unit.len() - label.len() - 40;
        let body = format!("{}\n{}", "q".repeat(pad), unit.repeat(2_000));
        assert_eq!(redact_aws_credentials(&body), body.as_str());
        assert!(head_budget - pad > CUT_SEARCH_MAX_BYTES);

        let stored = redact_within_cap_steps(&body, cap, 1, |_| {});
        let truncation = stored.truncation().expect("over the cap");
        assert!(truncation.steps_exhausted);
        assert_eq!(truncation.head_bytes, pad + 1);
        assert_eq!(&stored.as_str()[..=pad], &body[..=pad]);
        let metadata = metadata_with_truncation(Some(&json!({"is_error": false})), truncation);
        let recorded = &metadata[tool_result_cap::TRUNCATION_METADATA_KEY];
        assert_eq!(recorded[HARD_CUT_STEPS_EXHAUSTED_KEY], json!(true));
        assert_eq!(recorded["original_bytes"], json!(body.len()));
        assert_eq!(metadata["is_error"], json!(false));

        let stored = redact_within_cap(&body, cap, |_| {});
        let truncation = stored.truncation().expect("over the cap");
        assert_eq!(truncation.head_bytes, head_budget - 1);
        assert_eq!(
            metadata_with_truncation(None, truncation),
            json!({
                (tool_result_cap::TRUNCATION_METADATA_KEY): {
                    "original_bytes": body.len(),
                    "head_bytes": head_budget - 1,
                    "tail_bytes": truncation.tail_bytes,
                    "cap_bytes": cap,
                }
            })
        );
    }

    /// Whether no match of any pattern can hold `c`: a cut between it and a
    /// letter (which every pattern can hold) is then redaction-safe.
    fn no_match_can_hold(c: char) -> bool {
        let pair = format!("{c}A");
        rsi_common::credential_redaction::is_redaction_safe_cut(&pair, c.len_utf8())
    }

    /// #900: a body whose safe positions lie more than a search window apart,
    /// each next to a key-id shape the body does not redact (a letter or
    /// digit touches it) or a bare key-id fragment, with a real key id and a
    /// real secret key between them; neither shape is part of
    /// `EXAMPLE_KEY_ID`.
    fn sparse_safe_positions_body(cap: usize) -> String {
        let base64 = "QmFzZTY0IGJsb2Igd2l0aCBubyBwdW5jdHVhdGlvbg+/".repeat(40);
        let shape = "AKIA7777777777777777";
        let unit = format!(
            "{}\n{EXAMPLE_KEY_ID} aws_secret_access_key={EXAMPLE_SECRET} x{shape}.AKIA7777.9{shape}Q.",
            &base64[..1_500]
        );
        unit.repeat(3 * cap / unit.len() + 2)
    }

    /// #900 (invariant pin, decision (b)): a hard cut that runs out of steps
    /// falls back to the nearest redaction-safe position, and a safe position
    /// never lies between two characters a match can hold, so it splits no
    /// `[A-Z0-9]` run: the fallback keeps no part of a key-id shape, only
    /// whole shapes with the boundary the whole body gives them (as a cut at
    /// a safe position near the budget does), and every credential the
    /// redactor matches is already its marker. The fallback is reached only
    /// from a position the hard-cut steps leave (never a safe one beside a
    /// key-id byte), so a part it keeps even ends (head) or starts (tail) at
    /// a character no match can hold, and the hard cut's key-id rules (no
    /// fragment, no whole shape against the marker) hold for it too.
    ///
    /// Swept over every step budget below and at [`HARD_CUT_MAX_STEPS`]:
    /// through the write path (`redact_within_cap_steps`) every stored body
    /// keeps the #886/#890/#892 invariants (within the cap, the raw length
    /// recorded, a fixed point, the real prefix and suffix, no 8 bytes of a
    /// credential), and at the real budget no cut runs out of steps (the
    /// 41-byte bound, which the fallback does not keep, stays unreachable).
    /// Each part's cut on its own (`keep_head`, `keep_tail`; the step flag of
    /// the write path covers both parts of a body) that runs out of steps
    /// keeps the fallback's rules above, and the fallback is exercised with
    /// bytes kept on both sides. A pattern or step change that lets the
    /// fallback keep a fragment fails here.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_hard_cut_out_of_steps_keeps_no_key_id_fragment_and_splits_no_run() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let sparse = sparse_safe_positions_body(cap);
        let mut blobs: Vec<(String, String)> = (0..1_620)
            .step_by(47)
            .map(|shift| (format!("sparse +{shift}"), shifted(&sparse, shift)))
            .collect();
        for (name, body) in hard_cut_adversarial_bodies(cap) {
            for shift in (0..64).step_by(12) {
                blobs.push((format!("{name} +{shift}"), shifted(&body, shift)));
            }
        }
        let (mut fallback_heads, mut fallback_tails) = (0, 0);
        for (name, blob) in &blobs {
            let redacted = redact_aws_credentials(blob);
            for max_steps in 0..=HARD_CUT_MAX_STEPS {
                let case = format!("{name}, {max_steps} steps");
                assert_stored_body_keeps_its_invariants(blob, &redacted, cap, max_steps, &case);
                let mut steps = HardCutSteps::new(max_steps);
                let (head, _) = keep_head(&redacted, head_budget, &mut steps, &mut |_| {});
                fallback_heads += fallback_head_kept_bytes(&redacted, head, &steps, &case);
                let mut steps = HardCutSteps::new(max_steps);
                let (tail, start) = keep_tail(&redacted, tail_budget, &mut steps, &mut |_| {});
                fallback_tails += fallback_tail_kept_bytes(&redacted, start, &steps, &case);
                assert_eq!(&redacted[start..], tail, "{case}");
            }
        }
        // The fallback ran with bytes kept on both sides.
        assert!(fallback_heads > 0 && fallback_tails > 0);
    }

    /// The stored body of `blob` capped at `cap` with hard cuts of at most
    /// `max_steps` steps keeps the #886/#890/#892 invariants, and at
    /// [`HARD_CUT_MAX_STEPS`] runs no cut out of steps.
    fn assert_stored_body_keeps_its_invariants(
        blob: &str,
        redacted: &str,
        cap: usize,
        max_steps: usize,
        case: &str,
    ) {
        let stored = redact_within_cap_steps(blob, cap, max_steps, |_| {});
        let content = stored.as_str();
        let truncation = stored.truncation().expect("over the cap");
        assert!(content.len() <= cap, "{case}: {}", content.len());
        assert_eq!(truncation.original_bytes, blob.len(), "{case}");
        assert_eq!(redact_aws_credentials(content), content, "{case}");
        assert!(
            max_steps < HARD_CUT_MAX_STEPS || !truncation.steps_exhausted,
            "{case}"
        );
        let head = &content[..truncation.head_bytes];
        let tail = &content[content.len() - truncation.tail_bytes..];
        assert!(redacted.starts_with(head), "{case}");
        assert!(redacted.ends_with(tail), "{case}");
        for value in [EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN] {
            assert_eq!(
                leaked_fragments(&format!("{head}\n{tail}"), value),
                Vec::<&str>::new(),
                "{case}"
            );
        }
    }

    /// 1 when the head cut ran out of `steps` and its fallback kept bytes,
    /// after checking the fallback's rules on the kept `head` of `redacted`;
    /// 0 when the cut kept its steps.
    fn fallback_head_kept_bytes(
        redacted: &str,
        head: &str,
        steps: &HardCutSteps,
        case: &str,
    ) -> usize {
        use rsi_common::credential_redaction::{
            access_key_id_fragment_before, access_key_id_shape_ends_at,
        };
        if !steps.exhausted {
            return 0;
        }
        assert_eq!(redact_aws_credentials(head), head, "{case}");
        let end = head.len();
        assert_eq!(access_key_id_fragment_before(redacted, end), None, "{case}");
        assert!(!access_key_id_shape_ends_at(redacted, end), "{case}");
        let last = head.chars().next_back();
        assert!(last.is_none_or(no_match_can_hold), "{case}: head {last:?}");
        usize::from(!head.is_empty())
    }

    /// The mirror of [`fallback_head_kept_bytes`] for a tail kept from
    /// `start` on.
    fn fallback_tail_kept_bytes(
        redacted: &str,
        start: usize,
        steps: &HardCutSteps,
        case: &str,
    ) -> usize {
        use rsi_common::credential_redaction::{
            access_key_id_fragment_after, access_key_id_shape_starts_at,
        };
        if !steps.exhausted {
            return 0;
        }
        let tail = &redacted[start..];
        assert_eq!(redact_aws_credentials(tail), tail, "{case}");
        assert_eq!(
            access_key_id_fragment_after(redacted, start),
            None,
            "{case}"
        );
        assert!(!access_key_id_shape_starts_at(redacted, start), "{case}");
        let first = tail.chars().next();
        assert!(
            first.is_none_or(no_match_can_hold),
            "{case}: tail {first:?}"
        );
        usize::from(!tail.is_empty())
    }

    /// #897 item 2: a key-id shape inside a longer `[A-Z0-9]` run (#892:
    /// interior, so no key id and no fragment) that ends exactly at the head
    /// cut, or starts exactly at the tail cut, would be stored whole with the
    /// marker beside it: the cut gives it a boundary on that side that the
    /// body does not. The edge rule: the kept part gives up the one byte that
    /// completes the shape (the head ends one byte short, the tail starts one
    /// byte later). Swept across both cuts, every placement keeps the
    /// #886/#890/#892 invariants and the 41-byte bound, no kept part has a
    /// whole shape against the marker, and the edge placements lose exactly
    /// that one byte.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_interior_key_id_shape_at_a_hard_cut_edge_is_never_kept_whole_against_the_marker() {
        let cap = 32 * 1024;
        let (head_budget, tail_budget) = tool_result_cap::cut_budgets(cap);
        let key = EXAMPLE_KEY_ID;
        let base64 = "QmFzZTY0IGJsb2Igd2l0aCBubyBwdW5jdHVhdGlvbg+/".repeat(3_000);
        // `9{key}Q`: a body character on each side of the shape.
        for offset in 0..=2 * key.len() {
            // The shape ends `offset - key.len()` bytes after the head cut.
            let shape_end = head_budget + offset - key.len();
            let blob = format!(
                "{}9{key}Q{}",
                &base64[..shape_end - key.len() - 1],
                &base64[..3 * cap]
            );
            assert_eq!(redact_aws_credentials(&blob), blob.as_str());
            let (head, _) = assert_hard_cut_keeps_real_head_and_tail(&blob, cap);
            let head_end = &head[head.len() - 24..];
            assert!(head.len() + 41 >= head_budget, "+{offset}: {}", head.len());
            assert!(!head.ends_with(key), "+{offset}: head ends {head_end:?}");
            if shape_end == head_budget {
                assert_eq!(head, &blob[..head_budget - 1], "head ends {head_end:?}");
            }
        }
        for offset in 0..=2 * key.len() {
            // The shape starts `offset - key.len()` bytes after the tail cut.
            let after = tail_budget - 1 - offset;
            let blob = format!("{}9{key}Q{}", &base64[..3 * cap], &base64[..after]);
            assert_eq!(redact_aws_credentials(&blob), blob.as_str());
            let (_, tail) = assert_hard_cut_keeps_real_head_and_tail(&blob, cap);
            let tail_start = &tail[..24];
            assert!(tail.len() + 41 >= tail_budget, "+{offset}: {}", tail.len());
            assert!(
                !tail.starts_with(key),
                "+{offset}: tail starts {tail_start:?}"
            );
            if offset == key.len() {
                let from = blob.len() - tail_budget;
                assert_eq!(tail, &blob[from + 1..], "tail starts {tail_start:?}");
            }
        }
    }

    /// #886 item 4: the paste-name fence judges the text that is stored (the
    /// redacted form), so a rewrite whose redaction would drop the row's only
    /// paste name is refused, and a retry of an accepted rewrite is accepted
    /// again with the same stored row.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_rewrite_fence_judges_the_redacted_content_and_a_retry_is_idempotent() {
        use rsi_common::credential_redaction::AWS_ACCESS_KEY_ID_MARKER;
        let (store, session) = store_with_session();
        let hex = "0123456789abcdef".repeat(4);
        let upload = format!("{hex}.png");
        let original = format!("ran it\n/home/op/.rsi/paste/rsid/{upload}\nexit 0");
        let event_id = store
            .insert_event(&tool_result(session, 1, original.clone(), None))
            .unwrap();

        // The raw text names the image, but its stored (redacted) form would
        // not: the label swallows the hex name.
        let error = store
            .update_event_content(event_id, &format!("stub aws_session_token={upload}"))
            .expect_err("the redacted rewrite drops the paste name");
        assert!(
            error.to_string().contains("paste_reference_dropped"),
            "{error}"
        );
        assert_eq!(stored(&store, session, 1).content, original);

        let rewrite = format!("stub {upload}\nkey {EXAMPLE_KEY_ID}");
        let expected = format!("stub {upload}\nkey {AWS_ACCESS_KEY_ID_MARKER}");
        for _attempt in 0..2 {
            store.update_event_content(event_id, &rewrite).unwrap();
            assert_eq!(stored(&store, session, 1).content, expected);
        }
    }

    // #1242: synthetic bearer invented for these tests, registered the way
    // the daemon's token registry registers a mint (verifier only).
    const SYNTHETIC_BEARER: &str =
        "0badc0de0badc0de0badc0de0badc0de0badc0de0badc0de0badc0de0badc0de";

    fn register_bearer(token: &str) -> [u8; 32] {
        let verifier =
            rsi_common::session_token_redaction::transport_verifier(token).expect("shape");
        rsi_common::session_token_redaction::track_live_verifier(verifier);
        verifier
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_live_session_bearer_is_stored_redacted_in_content_tool_input_and_metadata() {
        let verifier = register_bearer(SYNTHETIC_BEARER);
        let marker = rsi_common::session_token_redaction::SESSION_TOKEN_MARKER;
        let (store, session) = store_with_session();
        let mut event = tool_result(
            session,
            1,
            format!("SEED_SESSION_TOKEN={SYNTHETIC_BEARER}\nHOME=/h"),
            Some(json!({"note": SYNTHETIC_BEARER, "is_error": false})),
        );
        event.tool_input = Some(Box::new(
            json!({"command": format!("echo {SYNTHETIC_BEARER}"), "n": 3}),
        ));
        store.insert_event(&event).unwrap();
        let row = stored(&store, session, 1);
        assert_eq!(row.content, format!("SEED_SESSION_TOKEN={marker}\nHOME=/h"));
        assert_eq!(
            row.tool_input.as_deref(),
            Some(&json!({"command": format!("echo {marker}"), "n": 3}))
        );
        assert_eq!(
            row.metadata.as_deref(),
            Some(&json!({"note": marker, "is_error": false}))
        );
        // The caller's own event is unchanged: storage only.
        assert!(event.content.contains(SYNTHETIC_BEARER));
        rsi_common::session_token_redaction::untrack_live_verifier(&verifier);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_session_bearer_on_a_cap_cut_leaves_no_fragment_in_the_stored_head_or_tail() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(1);
        let verifier = register_bearer(SYNTHETIC_BEARER);
        let (store, session) = store_with_session();
        // A bearer on every 70-byte line puts one across any cut position.
        let body: String = (0..400)
            .map(|line| format!("l{line:03} {SYNTHETIC_BEARER}\n"))
            .collect();
        store
            .insert_event(&tool_result(session, 1, body, None))
            .unwrap();
        let row = stored(&store, session, 1);
        assert!(row.content.contains("[REDACTED]"));
        assert!(
            !row.content.contains(&SYNTHETIC_BEARER[..12]),
            "{}",
            row.content
        );
        assert!(
            !row.content.contains(&SYNTHETIC_BEARER[52..]),
            "{}",
            row.content
        );
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        rsi_common::session_token_redaction::untrack_live_verifier(&verifier);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_rewrite_never_stores_a_live_session_bearer() {
        let verifier = register_bearer(SYNTHETIC_BEARER);
        let (store, session) = store_with_session();
        let event_id = store
            .insert_event(&tool_result(session, 1, "plain".into(), None))
            .unwrap();
        store
            .update_event_content(event_id, &format!("rewritten {SYNTHETIC_BEARER}"))
            .unwrap();
        assert_eq!(stored(&store, session, 1).content, "rewritten [REDACTED]");
        rsi_common::session_token_redaction::untrack_live_verifier(&verifier);
    }

    // #7345: synthetic registry values invented for these tests, never real
    // credential output. The value is cut into distinct 4-character chunks by
    // `.`, a character `is_redaction_safe_cut` accepts as a cut position, so a
    // cap cut that only knew the AWS rules could land inside it.
    const REGISTRY_FIXTURE: &str = "Q7vX.p2Lm.R9tK.w4Zs.H8yN.c3Bf.J6dG.u1Ae";
    const REGISTRY_MARKER: &str = rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER;

    fn registry_chunks() -> impl Iterator<Item = &'static str> {
        REGISTRY_FIXTURE.split('.')
    }

    fn assert_no_registry_fragment(stored: &str) {
        for chunk in registry_chunks() {
            assert!(!stored.contains(chunk), "{chunk} stored in {stored}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn registry_auth_values_are_stored_redacted_in_content_tool_input_and_metadata_7345() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();
        // A recursive grep over a tree that holds an `.npmrc` and a
        // `.yarnrc.yml`, the gap #7300 left on every path but the Claude hook.
        let content = format!(
            "pkg/.npmrc://registry.example/:_authToken={REGISTRY_FIXTURE}\n\
             pkg/.yarnrc.yml:npmAuthToken: \"{REGISTRY_FIXTURE}\"\n\
             pkg/README.md:see the _authToken docs\n"
        );
        let mut event = tool_result(
            session,
            1,
            content.clone(),
            Some(json!({"note": format!("_auth={REGISTRY_FIXTURE}"), "is_error": false})),
        );
        event.tool_input = Some(Box::new(json!({
            "command": format!("echo //registry.example/:_authToken={REGISTRY_FIXTURE} >> .npmrc"),
            "n": 3,
        })));
        store.insert_event(&event).unwrap();
        let row = stored(&store, session, 1);
        assert_eq!(
            row.content,
            format!(
                "pkg/.npmrc://registry.example/:_authToken={REGISTRY_MARKER}\n\
                 pkg/.yarnrc.yml:npmAuthToken: \"{REGISTRY_MARKER}\"\n\
                 pkg/README.md:see the _authToken docs\n"
            )
        );
        assert_eq!(
            row.tool_input.as_deref(),
            Some(&json!({
                "command": format!("echo //registry.example/:_authToken={REGISTRY_MARKER} >> .npmrc"),
                "n": 3,
            }))
        );
        assert_eq!(
            row.metadata.as_deref(),
            Some(&json!({"note": format!("_auth={REGISTRY_MARKER}"), "is_error": false}))
        );
        // Storage only: the caller's event keeps its value.
        assert_eq!(event.content, content);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_non_tool_result_event_and_a_rewrite_store_no_registry_value_7345() {
        let (store, session) = store_with_session();
        let mut event = tool_result(session, 1, format!("_password={REGISTRY_FIXTURE}"), None);
        event.event_type = EventType::Message;
        event.tool_name = None;
        let event_id = store.insert_event(&event).unwrap();
        assert_eq!(
            stored(&store, session, 1).content,
            format!("_password={REGISTRY_MARKER}")
        );
        store
            .update_event_content(
                event_id,
                &format!("rewritten\n//host/:npmAuthIdent={REGISTRY_FIXTURE}"),
            )
            .unwrap();
        let rewritten = stored(&store, session, 1).content;
        assert_eq!(
            rewritten,
            format!("rewritten\n//host/:npmAuthIdent={REGISTRY_MARKER}")
        );
        // A retry of the same rewrite stores the same text (a fixed point).
        store.update_event_content(event_id, &rewritten).unwrap();
        assert_eq!(stored(&store, session, 1).content, rewritten);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_registry_value_on_a_cap_cut_leaves_no_fragment_in_the_stored_head_or_tail_7345() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(1);
        let (store, session) = store_with_session();
        // A value on every line puts one across any cut position, and each
        // value offers a safe-looking cut (`.`) every five bytes.
        let body: String = (0..400)
            .map(|line| format!("l{line:03}/.npmrc://r.example/:_authToken={REGISTRY_FIXTURE}\n"))
            .collect();
        store
            .insert_event(&tool_result(session, 1, body, None))
            .unwrap();
        let row = stored(&store, session, 1);
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        assert!(row.content.starts_with("l000/.npmrc"), "{}", row.content);
        assert!(row.content.contains(REGISTRY_MARKER), "{}", row.content);
        assert!(
            row.metadata
                .as_deref()
                .and_then(|metadata| metadata.get(tool_result_cap::TRUNCATION_METADATA_KEY))
                .is_some(),
            "the cut is recorded"
        );
        assert_no_registry_fragment(&row.content);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_registry_value_split_by_every_cut_position_is_never_stored_in_part_7345() {
        use rsi_common::credential_redaction::is_redaction_safe_cut;
        let line = format!(
            "{}\n.npmrc://r.example/:_authToken={REGISTRY_FIXTURE}\n",
            "x".repeat(300)
        );
        let body = format!("{line}{}{line}", "y\n".repeat(400));
        let value_at = line.find(REGISTRY_FIXTURE).unwrap();
        let value_end = value_at + REGISTRY_FIXTURE.len();
        // Why the registry pass runs before the cut: the AWS rule calls a
        // position inside the value safe (beside a `.`), so cutting first and
        // redacting each part would keep the value's other half.
        let inner_dot = value_at + REGISTRY_FIXTURE.find('.').unwrap();
        assert!(is_redaction_safe_cut(&body, inner_dot));
        assert!(is_redaction_safe_cut(&body, inner_dot + 1));
        // Every head budget from just before the value to just past it, and
        // the tail budget the same cap gives: the stored head and tail never
        // hold a chunk of it, whichever side of a `.` a cut lands.
        let mut tried = 0;
        for cap in 0..body.len() {
            let (head, _) = tool_result_cap::cut_budgets(cap);
            if !(value_at.saturating_sub(8)..value_end + 8).contains(&head) {
                continue;
            }
            tried += 1;
            let scrubbed = redact_whole_body_values(&body);
            let stored = redact_within_cap(&scrubbed, cap, |_| {});
            assert!(stored.truncation().is_some(), "cap {cap} cuts");
            assert!(stored.as_str().contains(REGISTRY_MARKER), "cap {cap}");
            assert_no_registry_fragment(stored.as_str());
        }
        assert!(tried > REGISTRY_FIXTURE.len(), "{tried} caps tried");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn registry_environment_references_and_prose_are_stored_byte_identical_7345() {
        let kept = [
            "//registry.example/:_authToken=${NPM_TOKEN}",
            "npmAuthToken: \"${NPM_TOKEN:-}\"",
            "_auth=$NPM_AUTH",
            "see the _authToken docs for the npmAuthToken setting",
            "PASSWORD_auth_flow is documented",
        ];
        for text in kept {
            assert!(
                matches!(redact_stored_text(text), Cow::Borrowed(_)),
                "{text}"
            );
            assert!(
                matches!(stored_json(&json!({"command": text})), Cow::Borrowed(_)),
                "{text}"
            );
        }
        // Plain text with no hint is never copied, JSON included.
        let plain = json!({"command": "cargo test", "args": ["-p", "rsid"]});
        assert!(matches!(stored_json(&plain), Cow::Borrowed(_)));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn registry_and_aws_values_in_one_text_are_both_redacted_7345() {
        let text =
            format!("_authToken={REGISTRY_FIXTURE}\nAWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n");
        let stored = redact_stored_text(&text);
        assert_eq!(
            stored,
            format!(
                "_authToken={REGISTRY_MARKER}\nAWS_ACCESS_KEY_ID={}\n",
                rsi_common::credential_redaction::AWS_ACCESS_KEY_ID_MARKER
            )
        );
        // Redacting the stored text again changes nothing.
        assert!(matches!(redact_stored_text(&stored), Cow::Borrowed(_)));
        let value = json!({"a": [text.clone()], "b": {"c": text}});
        let Cow::Owned(stored_value) = stored_json(&value) else {
            panic!("redacted");
        };
        assert_eq!(stored_value["a"][0], json!(stored.as_ref()));
        assert_eq!(stored_value["b"]["c"], json!(stored.as_ref()));
        assert!(matches!(stored_json(&stored_value), Cow::Borrowed(_)));
    }

    /// #7437 (review #7436 of #7345): a body stored as JSON text (a Codex
    /// `custom_tool_call_output`, the monitor's generic `tool_result`, a Harness
    /// rsi_control result) holds a newline as `\n`, a tab as `\t` and a key as a
    /// JSON key. The four forms the review probed as missed, plus a JSON column
    /// under a registry key and JSON text inside a column string, are stored
    /// with no fragment of the value.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn registry_values_in_json_encoded_bodies_are_stored_redacted_7437() {
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let (store, session) = store_with_session();
        let output = format!(
            "x\n_authToken={REGISTRY_FIXTURE}\n    npmAuthToken: {REGISTRY_FIXTURE}\n   1\t_auth={REGISTRY_FIXTURE}\ndone"
        );
        let content = json!({
            "output": output,
            "_authToken": REGISTRY_FIXTURE,
            "doc": "see the _authToken docs",
        })
        .to_string();
        let mut event = tool_result(
            session,
            1,
            content,
            Some(json!({"_authToken": REGISTRY_FIXTURE, "is_error": false})),
        );
        event.tool_input = Some(Box::new(json!({
            "raw": json!({"npmAuthToken": REGISTRY_FIXTURE}).to_string(),
        })));
        store.insert_event(&event).unwrap();
        let row = stored(&store, session, 1);
        assert_no_registry_fragment(&row.content);
        let decoded: serde_json::Value = serde_json::from_str(&row.content).unwrap();
        assert_eq!(
            decoded,
            json!({
                "output": format!(
                    "x\n_authToken={REGISTRY_MARKER}\n    npmAuthToken: {REGISTRY_MARKER}\n   1\t_auth={REGISTRY_MARKER}\ndone"
                ),
                "_authToken": REGISTRY_MARKER,
                "doc": "see the _authToken docs",
            })
        );
        assert_eq!(
            row.metadata.as_deref(),
            Some(&json!({"_authToken": REGISTRY_MARKER, "is_error": false}))
        );
        assert_eq!(
            row.tool_input.as_deref(),
            Some(&json!({"raw": json!({"npmAuthToken": REGISTRY_MARKER}).to_string()}))
        );
        // A rewrite of the content goes through the same pass.
        store
            .update_event_content(
                row.id,
                &format!("{{\"text\":\"{{\\\"_password\\\":\\\"{REGISTRY_FIXTURE}\\\"}}\"}}"),
            )
            .unwrap();
        let rewritten = stored(&store, session, 1);
        assert_no_registry_fragment(&rewritten.content);
        assert_eq!(
            rewritten.content,
            format!("{{\"text\":\"{{\\\"_password\\\":\\\"{REGISTRY_MARKER}\\\"}}\"}}")
        );
    }

    /// #7437: JSON-encoded prose, a JSON value that only names a key, and
    /// environment references are stored byte-identical.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn json_encoded_registry_prose_and_references_are_stored_byte_identical_7437() {
        let kept = [
            json!({"out": "see the \"_authToken\" field\n_authToken is required"}).to_string(),
            json!({"key": "_authToken", "value": "documented"}).to_string(),
            json!({"_authToken": "${NPM_TOKEN}", "out": "x\n_auth=$NPM_AUTH\n"}).to_string(),
        ];
        for text in &kept {
            assert!(
                matches!(redact_stored_text(text), Cow::Borrowed(_)),
                "{text}"
            );
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            assert!(matches!(stored_json(&value), Cow::Borrowed(_)), "{text}");
        }
    }
}
