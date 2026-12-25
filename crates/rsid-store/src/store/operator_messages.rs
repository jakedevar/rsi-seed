//! Operator-authored follow-ups. A queued row is durable before any provider
//! effect; only the monitor or terminal dispatcher may claim it.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::types::{ConversationEvent, EventType, Role};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use uuid::Uuid;

// Provisional V<next> for #929. Seal after #888's V138 allocation.
#[cfg(test)]
pub(crate) const PROVISIONAL_VERSION: i32 = 142;

/// #86: see [`Store::paste_image_reference_texts`].
const PASTE_IMAGE_REFERENCE_TEXTS_SQL: &str = "SELECT m.content FROM operator_messages m \
     JOIN sessions s ON s.id=m.session_id \
     WHERE instr(m.content,'paste')>0 \
       AND (m.state IN ('queued','dispatching','effect_possible','uncertain') \
            OR (m.state='delivered' AND s.status IN ('Starting','Running','WaitingApproval'))) \
     UNION ALL \
     SELECT message FROM scheduled_jobs WHERE enabled=1 AND instr(message,'paste')>0 \
     LIMIT ?1";

/// #86: one chunk of the "ever referenced" scan over every operator message
/// (any state, any session; the edited and the original text).
/// See [`Store::paste_reference_scan_chunk`].
const PASTE_REFERENCE_MESSAGES_SQL: &str = "SELECT rowid, \
     CASE WHEN instr(content || char(10) || original_content, '.png')>0 \
            OR instr(content || char(10) || original_content, '.jpg')>0 \
            OR instr(content || char(10) || original_content, '.gif')>0 \
            OR instr(content || char(10) || original_content, '.webp')>0 \
          THEN content || char(10) || original_content END \
     FROM operator_messages WHERE rowid>?1 ORDER BY rowid LIMIT ?2";

/// #86: the same over the live rows of `conversation_events`, every event
/// type (`Message`, `ToolUse`, `ToolResult`, `System`, ...): the text a row
/// carries is its content, its tool input and its metadata. The rows of a
/// session cold storage moved out of this table are read from the archive
/// ([`PasteReferenceSource::ArchivedConversationEvents`]).
const PASTE_REFERENCE_EVENTS_SQL: &str = "SELECT id, \
     CASE WHEN instr(t,'.png')>0 OR instr(t,'.jpg')>0 OR instr(t,'.gif')>0 \
               OR instr(t,'.webp')>0 \
          THEN t END \
     FROM (SELECT id, content || char(10) || COALESCE(tool_input,'') || char(10) \
                      || COALESCE(metadata,'') AS t \
           FROM conversation_events WHERE id>?1 ORDER BY id LIMIT ?2) \
     ORDER BY id";

/// #86: the same over enabled scheduled jobs.
const PASTE_REFERENCE_SCHEDULED_SQL: &str = "SELECT rowid, \
     CASE WHEN enabled=1 \
           AND (instr(message,'.png')>0 OR instr(message,'.jpg')>0 \
                OR instr(message,'.gif')>0 OR instr(message,'.webp')>0) \
          THEN message END \
     FROM scheduled_jobs WHERE rowid>?1 ORDER BY rowid LIMIT ?2";

/// #86 (hub #3322 finding 2): the operator messages written or edited since
/// the marks of a scan ([`Store::paste_reference_late_texts`]): a row after the
/// rowid mark, or one whose `updated_at` (canonical RFC3339 nanos, so text
/// order is time order) is at or after the newest one the scan saw.
const PASTE_REFERENCE_LATE_MESSAGES_SQL: &str = "SELECT rowid, \
     CASE WHEN instr(content || char(10) || original_content, '.png')>0 \
            OR instr(content || char(10) || original_content, '.jpg')>0 \
            OR instr(content || char(10) || original_content, '.gif')>0 \
            OR instr(content || char(10) || original_content, '.webp')>0 \
          THEN content || char(10) || original_content END \
     FROM operator_messages WHERE rowid>?1 AND (rowid>?3 OR updated_at>=?4) \
     ORDER BY rowid LIMIT ?2";

/// #86 (hub #3322 finding 2): every enabled scheduled job, whatever its
/// `updated_at` (the column's text format predates the canonical check, so the
/// late check re-reads them all; the enabled set is small).
const PASTE_REFERENCE_LATE_SCHEDULED_SQL: &str = "SELECT rowid, \
     CASE WHEN instr(message,'.png')>0 OR instr(message,'.jpg')>0 \
               OR instr(message,'.gif')>0 OR instr(message,'.webp')>0 \
          THEN message END \
     FROM scheduled_jobs WHERE enabled=1 AND rowid>?1 ORDER BY rowid LIMIT ?2";

/// #178: the unfinished part of one chunk of the paste reference scan: an
/// archived session too large to read under the store lock. Run it with the
/// store released ([`PasteReferenceStream::run`]); the caller's cold
/// fingerprint fence rejects a scan a move or restore raced meanwhile.
#[derive(Debug)]
pub struct PasteReferenceStream(super::cold_archive::ColdArchiveStream);

impl PasteReferenceStream {
    /// Streams the session's archived rows, passing `visit` each text that may
    /// name an image. An error means the stream is unverified: discard what
    /// `visit` collected and remove nothing.
    pub fn run(self, visit: &mut dyn FnMut(&str)) -> Result<()> {
        self.0.run(&mut |event| visit_archived_event(event, visit))
    }
}

/// One chunk of the scan: the cursor of the next chunk (`None` once the source
/// is done) and, for an oversized archived session, the stream still to run.
#[derive(Debug)]
pub struct PasteReferenceStep {
    pub next: Option<i64>,
    pub stream: Option<PasteReferenceStream>,
}

fn visit_archived_event(event: &ConversationEvent, visit: &mut dyn FnMut(&str)) {
    let text = paste_reference_event_text(event);
    if rsi_common::input_assets::PASTE_IMAGE_MIME_ALLOWLIST
        .iter()
        .any(|(_, ext)| text.contains(&format!(".{ext}")))
    {
        visit(&text);
    }
}

/// #86 (hub #3322 finding 2): where every source of the "ever referenced"
/// scan stood when the scan started ([`Store::paste_reference_marks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteReferenceMarks {
    operator_message_rowid: i64,
    operator_message_updated_at: String,
    event_id: i64,
    cold: String,
}

/// Rows the late check reads per statement; it holds the store throughout.
const LATE_CHUNK_ROWS: i64 = 1_000;

const PASTE_REFERENCE_ACTIVE_SESSIONS_SQL: &str = "SELECT id FROM sessions \
     WHERE status IN ('Starting','Running','WaitingApproval') LIMIT ?1";

const PASTE_REFERENCE_ACTIVE_EVENTS_SQL: &str = "SELECT id, \
     CASE WHEN instr(t,'.png')>0 OR instr(t,'.jpg')>0 OR instr(t,'.gif')>0 \
               OR instr(t,'.webp')>0 \
          THEN t END \
     FROM (SELECT e.id AS id, e.content || char(10) || COALESCE(e.tool_input,'') || char(10) \
                      || COALESCE(e.metadata,'') AS t \
           FROM conversation_events e JOIN sessions s ON s.id=e.session_id \
           WHERE e.session_id=?1 AND s.status IN ('Starting','Running','WaitingApproval') \
             AND e.id>?2 ORDER BY e.id LIMIT ?3) \
     ORDER BY id";

/// #86: the tables the "ever referenced" paste image scan reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteReferenceSource {
    /// Every operator message, sent or not, of any session.
    OperatorMessages,
    /// Every live conversation event of any session, of every type.
    ConversationEvents,
    /// The archived rows of every session whose rows are in cold storage, or
    /// being moved to or restored from it.
    ArchivedConversationEvents,
    /// Every enabled scheduled job's message.
    EnabledScheduledJobs,
}

impl PasteReferenceSource {
    pub const ALL: [Self; 4] = [
        Self::OperatorMessages,
        Self::ConversationEvents,
        Self::ArchivedConversationEvents,
        Self::EnabledScheduledJobs,
    ];
}

/// #86: the text an archived conversation event carries, as
/// `PASTE_REFERENCE_EVENTS_SQL` reads a live row: content, tool input and
/// metadata, one per line.
fn paste_reference_event_text(event: &ConversationEvent) -> String {
    let json = |value: &Option<Box<serde_json::Value>>| {
        value
            .as_deref()
            .map(serde_json::Value::to_string)
            .unwrap_or_default()
    };
    format!(
        "{}\n{}\n{}",
        event.content,
        json(&event.tool_input),
        json(&event.metadata)
    )
}

pub(crate) fn apply_migration(store: &Store, version: i32) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let prior: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if prior != version - 1 {
        return Err(DaemonError::Store(format!(
            "operator messages require V{}, found V{prior}",
            version - 1
        )));
    }
    tx.execute_batch(
        "CREATE TABLE operator_messages (
            id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
            session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(session_id)) REFERENCES sessions(id),
            idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
            content TEXT NOT NULL CHECK(length(content) BETWEEN 1 AND 65536),
            original_content TEXT NOT NULL CHECK(length(original_content) BETWEEN 1 AND 65536),
            state TEXT NOT NULL CHECK(state IN ('queued','dispatching','effect_possible','delivered','withdrawn','uncertain')),
            created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
            updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
            delivered_at TEXT CHECK(delivered_at IS NULL OR rsi_rfc3339_nanos_is_canonical(delivered_at)),
            UNIQUE(session_id,idempotency_key)
        );
        CREATE INDEX operator_messages_fifo ON operator_messages(session_id,state,created_at,id);
        CREATE UNIQUE INDEX operator_messages_one_dispatching
            ON operator_messages(session_id) WHERE state IN ('dispatching','effect_possible');",
    )?;
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub struct OperatorMessage {
    pub id: Uuid,
    pub session_id: Uuid,
    pub content: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub delivered_at: Option<String>,
    pub undeliverable_reason: Option<String>,
    // #9439: `None` is a row written before the original target was recorded.
    pub original_session_id: Option<Uuid>,
    // #9439: why a queued row waits on a session that cannot run it.
    pub hold_reason: Option<String>,
    // #9439: when the row first entered its current hold; `None` while it is not held.
    pub hold_since: Option<String>,
    pub rebinds: Vec<OperatorMessageRebind>,
    #[serde(skip_serializing)]
    original_content: String,
    #[serde(skip_serializing)]
    receiver_created_at: Option<String>,
    #[serde(skip_serializing)]
    pub origin: OperatorMessageOrigin,
}

// #9439: one redirect of a message to a rotation successor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct OperatorMessageRebind {
    pub from_session_id: Uuid,
    pub to_session_id: Uuid,
    pub reason: String,
    pub at: String,
}

pub const REBIND_REASON_ROTATION_SUCCESSOR: &str = "rotation_successor_published";
pub const HOLD_SUCCESSOR_PENDING: &str = "redirect_successor_pending";
pub const HOLD_LINEAGE_UNRESOLVED: &str = "redirect_lineage_unresolved";
pub const HOLD_KEY_CONFLICT: &str = "redirect_idempotency_key_conflict";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorMessageOrigin {
    Operator,
    SatelliteRelay {
        sender_session_id: Uuid,
        hub_installation_id: Uuid,
    },
    Unknown,
}

const SATELLITE_RELAY_KEY_PREFIX: &str = "satellite-relay:";

const STALE_AFTER_SECS: i64 = 3600;

fn format_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

// #9391: a message older than an hour, or older than its receiver, is stale history.
pub(crate) fn delivery_header(
    created_at: &str,
    receiver_created_at: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> String {
    let parse = |raw: &str| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|value| value.with_timezone(&Utc))
    };
    let Some(written) = parse(created_at) else {
        return format!("[message written {created_at}]");
    };
    let age = (now - written).num_seconds();
    let predates_receiver = receiver_created_at
        .and_then(parse)
        .is_some_and(|receiver| written < receiver);
    if age <= STALE_AFTER_SECS && !predates_receiver {
        return format!("[message written {created_at}]");
    }
    let before = if predates_receiver {
        ", before this session existed"
    } else {
        ""
    };
    format!(
        "[STALE message: written {created_at}, {} ago{before}. It is history, not a live instruction: confirm with the operator before acting on it.]",
        format_age(age)
    )
}

impl OperatorMessage {
    pub fn into_attributed_content(self) -> String {
        match self.origin {
            OperatorMessageOrigin::Operator => self.content,
            OperatorMessageOrigin::SatelliteRelay { .. }
                if self.content == self.original_content =>
            {
                self.content
            }
            OperatorMessageOrigin::SatelliteRelay {
                sender_session_id,
                hub_installation_id,
            } => format!(
                "[message from hub manager (session {sender_session_id}, hub installation {hub_installation_id})]\n{}",
                self.content
            ),
            OperatorMessageOrigin::Unknown => {
                format!("[message from an unknown sender]\n{}", self.content)
            }
        }
    }

    // #9391: what the receiving model reads: the attributed text under its written-at line.
    pub fn into_delivered_content(self) -> String {
        self.delivered_content_at(Utc::now())
    }

    fn delivered_content_at(self, now: chrono::DateTime<Utc>) -> String {
        let passthrough = matches!(self.origin, OperatorMessageOrigin::SatelliteRelay { .. })
            && self.content == self.original_content;
        let header = delivery_header(&self.created_at, self.receiver_created_at.as_deref(), now);
        let body = self.into_attributed_content();
        if passthrough {
            return body;
        }
        format!("{header}\n{body}")
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperatorMessage> {
    let parse = |index| {
        let raw: String = row.get(index)?;
        Uuid::parse_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    };
    let original_content: String = row.get(7)?;
    let key: String = row.get(8)?;
    let sender: Option<String> = row.get(9)?;
    let hub: Option<String> = row.get(10)?;
    // #7917: older satellite rows have a bare message id and an agent envelope.
    let relay_key = key.starts_with(SATELLITE_RELAY_KEY_PREFIX);
    let agent_envelope = rsi_common::daemon_message::daemon_message_source(&original_content)
        == Some(rsi_common::daemon_message::AGENT_MESSAGE_SOURCE);
    let origin = if relay_key || agent_envelope {
        match (
            sender.and_then(|id| id.parse().ok()),
            hub.and_then(|id| id.parse().ok()),
        ) {
            (Some(sender_session_id), Some(hub_installation_id)) => {
                OperatorMessageOrigin::SatelliteRelay {
                    sender_session_id,
                    hub_installation_id,
                }
            }
            _ => OperatorMessageOrigin::Unknown,
        }
    } else {
        OperatorMessageOrigin::Operator
    };
    Ok(OperatorMessage {
        id: parse(0)?,
        session_id: parse(1)?,
        content: row.get(2)?,
        state: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        delivered_at: row.get(6)?,
        undeliverable_reason: row.get(11)?,
        receiver_created_at: row.get(12)?,
        original_session_id: row
            .get::<_, Option<String>>(13)?
            .map(|raw| {
                Uuid::parse_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        13,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        hold_reason: row.get(14)?,
        hold_since: row.get(15)?,
        rebinds: {
            let raw: String = row.get(16)?;
            serde_json::from_str(&raw).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    16,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?
        },
        original_content,
        origin,
    })
}

const SELECT: &str = "SELECT id,session_id,content,operator_messages.state,created_at,updated_at,
    delivered_at,original_content,idempotency_key,relay.sender_session_id,relay.hub_installation_id,
    undeliverable_reason,
    (SELECT s.created_at FROM sessions s WHERE s.id=operator_messages.session_id),
    original_session_id,hold_reason,hold_since,
    (SELECT COALESCE(json_group_array(json_object('from_session_id',b.from_session_id,
        'to_session_id',b.to_session_id,'reason',b.reason,'at',b.at)),'[]')
     FROM (SELECT * FROM operator_message_rebinds r WHERE r.message_id=operator_messages.id
           ORDER BY r.id) b)
    FROM operator_messages LEFT JOIN satellite_inbound_attempts relay
    ON relay.message_id=CASE WHEN idempotency_key GLOB 'satellite-relay:*'
        THEN substr(idempotency_key,length('satellite-relay:')+1) ELSE idempotency_key END";

const RETIRE_UNDELIVERABLE_OPERATOR_MESSAGES_SQL: &str = "UPDATE operator_messages SET
        undeliverable_reason=CASE
            WHEN state='queued' THEN COALESCE(hold_reason,'target_session_ended_no_successor')
            ELSE 'target_session_ended_outcome_unknown' END,
        hold_reason=NULL,hold_since=NULL,
        state='undeliverable',updated_at=?1
     WHERE state IN ('queued','uncertain')
       AND session_id IN (SELECT id FROM sessions WHERE status IN ('Archived','Deleted'))
       AND NOT (state='queued'
                AND COALESCE(hold_reason,'') IN ('redirect_successor_pending','redirect_lineage_unresolved')
                AND session_id IN (SELECT id FROM sessions WHERE status='Archived'))";

const SUCCESSOR_PENDING_SQL: &str = "SELECT EXISTS(SELECT 1 FROM sessions s
    WHERE s.continued_from=?1 AND s.status NOT IN ('Failed','Archived','Deleted')
      AND NOT EXISTS(SELECT 1 FROM agent_successor_reservations r
                     WHERE r.candidate_session_id=s.id AND r.state IN ('failed','blocked','revoked'))
      AND (NOT EXISTS(SELECT 1 FROM rotation_events m
                      WHERE m.session_id=?1 AND m.event_type='successor_reserved'
                        AND json_valid(m.metadata) AND json_extract(m.metadata,'$.successor_id')=s.id)
           OR EXISTS(SELECT 1 FROM rotation_events m
                     WHERE m.session_id=?1 AND m.event_type='successor_reserved'
                       AND json_valid(m.metadata) AND json_extract(m.metadata,'$.successor_id')=s.id
                       AND NOT EXISTS(SELECT 1 FROM rotation_events t
                                      WHERE t.session_id=?1 AND t.rotation_id=m.rotation_id
                                        AND (t.event_type IN ('suppressed_final_handoff','aborted_empty_session')
                                             OR t.event_type LIKE 'refused:%'
                                             OR t.phase='depth_limit_hit')))))";

fn valid_content(content: &str) -> Result<()> {
    if content.trim().is_empty() || content.len() > 65536 || content.contains('\0') {
        return Err(DaemonError::InvalidParam(
            "operator message must contain 1 to 65536 bytes of text".into(),
        ));
    }
    Ok(())
}

/// The refusal for a prompt addressed to a rotated predecessor: it names the
/// live successor the prompt belongs to (#3978 defect a).
pub fn rotation_successor_refusal(predecessor: Uuid, successor: Uuid) -> DaemonError {
    DaemonError::InvalidParam(format!(
        "session_rotation_successor_current: session {predecessor} was rotated; send the prompt to its live successor {successor}"
    ))
}

fn key_reused_with_different_content() -> DaemonError {
    let d = "operator message idempotency key reused with different content";
    DaemonError::StructuredRpc {
        rpc_code: rsi_common::rpc::INVALID_PARAMS,
        message: format!("operator_message_idempotency_conflict: {d}"),
        data: serde_json::json!({"code": "operator_message_idempotency_conflict", "detail": d}),
    }
}

fn continued_from(conn: &Connection, session: Uuid) -> Result<Option<Uuid>> {
    let parent: Option<String> = conn
        .prepare_cached("SELECT continued_from FROM sessions WHERE id=?1")?
        .query_row([session.to_string()], |row| row.get(0))
        .optional()?
        .flatten();
    parent
        .map(|raw| Uuid::parse_str(&raw).map_err(|error| DaemonError::Store(error.to_string())))
        .transpose()
}

/// #8724: the rotation chain of `origin`, root first, following published edges only.
fn rotation_lineage_members(conn: &Connection, origin: Uuid) -> Result<Vec<Uuid>> {
    let mut seen = std::collections::HashSet::from([origin]);
    let mut root = origin;
    while let Some(parent) = continued_from(conn, root)? {
        if !seen.insert(parent)
            || Store::find_published_rotation_successor_conn(conn, parent)? != Some(root)
        {
            break;
        }
        root = parent;
    }
    let mut members = vec![root];
    let mut seen = std::collections::HashSet::from([root]);
    let mut tip = root;
    while let Some(next) = Store::find_published_rotation_successor_conn(conn, tip)? {
        if !seen.insert(next) {
            return Err(DaemonError::Store(format!(
                "published_rotation_cycle: the rotation lineage of {origin} revisits {next}"
            )));
        }
        members.push(next);
        tip = next;
    }
    Ok(members)
}

impl Store {
    /// The live rotation tip of `session_id` when that session is an Archived
    /// rotated predecessor (its published lineage leads elsewhere); `None` for
    /// every other session. An Archived predecessor never runs another turn, so
    /// an operator prompt addressed to it belongs to the tip (#3978).
    pub fn archived_rotation_tip(&self, session_id: Uuid) -> Result<Option<Uuid>> {
        let archived = self
            .get_session(session_id)?
            .is_some_and(|session| session.status == rsi_common::types::SessionStatus::Archived);
        if !archived {
            return Ok(None);
        }
        Ok(self
            .published_lineage_tip(session_id)?
            .filter(|tip| *tip != session_id))
    }

    /// Refuse (naming the live successor) a prompt addressed to an Archived
    /// rotated predecessor; `Ok` for every other session (#3978).
    pub fn refuse_rotated_predecessor_prompt(&self, session_id: Uuid) -> Result<()> {
        match self.archived_rotation_tip(session_id)? {
            Some(tip) => Err(rotation_successor_refusal(session_id, tip)),
            None => Ok(()),
        }
    }

    /// Re-address every still-queued operator message of an Archived rotated
    /// predecessor to its live rotation tip. A message queued while the session
    /// ran, then stranded when the rotation archived it, is never dispatched
    /// (the dispatcher serves only terminal sessions), so without this the
    /// operator prompt is silently dropped (#3978). Returns the rows moved.
    pub fn redirect_rotated_operator_messages(&mut self) -> Result<usize> {
        let stranded: Vec<String> = self
            .conn
            .prepare(
                "SELECT DISTINCT m.session_id FROM operator_messages m JOIN sessions s ON s.id=m.session_id
                 WHERE m.state='queued' AND s.status='Archived'",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut moved = 0;
        // #9439: a hold only describes an Archived target; a restored one dispatches normally.
        self.conn.execute(
            "UPDATE operator_messages SET hold_reason=NULL,hold_since=NULL
             WHERE state='queued' AND hold_reason IS NOT NULL
               AND session_id IN (SELECT id FROM sessions WHERE status<>'Archived')",
            [],
        )?;
        for raw in stranded {
            let predecessor =
                Uuid::parse_str(&raw).map_err(|error| DaemonError::Store(error.to_string()))?;
            let tip = match self.archived_rotation_tip(predecessor) {
                Ok(tip) => tip,
                Err(DaemonError::Store(_)) => {
                    self.hold_queued_operator_messages(predecessor, Some(HOLD_LINEAGE_UNRESOLVED))?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let Some(tip) = tip else {
                let pending = self.successor_pending(predecessor)?;
                self.hold_queued_operator_messages(
                    predecessor,
                    pending.then_some(HOLD_SUCCESSOR_PENDING),
                )?;
                continue;
            };
            moved += self.rebind_queued_operator_messages(predecessor, tip)?;
            // #9439: the tip may itself be archived with a successor still unpublished.
            let tip_archived = self.get_session(tip)?.is_some_and(|session| {
                session.status == rsi_common::types::SessionStatus::Archived
            });
            if tip_archived {
                let pending = self.successor_pending(tip)?;
                self.hold_queued_operator_messages(tip, pending.then_some(HOLD_SUCCESSOR_PENDING))?;
            }
        }
        Ok(moved)
    }

    // #9439: a continuation that may still publish: its session is not Failed, Archived or Deleted, its reservation is not failed, blocked or revoked, and no rotation naming it as successor has reached a terminal event.
    fn successor_pending(&self, predecessor: Uuid) -> Result<bool> {
        Ok(self
            .conn
            .query_row(SUCCESSOR_PENDING_SQL, [predecessor.to_string()], |row| {
                row.get(0)
            })?)
    }

    // #9439: record why queued mail waits on `session`; `None` clears it. Idempotent, and a held row keeps the time its hold began.
    fn hold_queued_operator_messages(&self, session: Uuid, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE operator_messages SET hold_reason=?1,
                    hold_since=CASE WHEN ?1 IS NULL THEN NULL ELSE COALESCE(hold_since,?3) END
             WHERE session_id=?2 AND state='queued' AND hold_reason IS NOT ?1",
            params![reason, session.to_string(), now()],
        )?;
        Ok(())
    }

    // #9439: queued rows move to the tip with a rebind record; a key conflict holds the row typed.
    fn rebind_queued_operator_messages(&self, predecessor: Uuid, tip: Uuid) -> Result<usize> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = tx
            .prepare(
                "SELECT id,idempotency_key FROM operator_messages
                 WHERE session_id=?1 AND state='queued' ORDER BY created_at,id",
            )?
            .query_map([predecessor.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut moved = 0;
        for (id, key) in rows {
            let conflict: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM operator_messages WHERE session_id=?1 AND idempotency_key=?2)",
                params![tip.to_string(), key],
                |row| row.get(0),
            )?;
            if conflict {
                tx.execute(
                    "UPDATE operator_messages SET hold_reason=?1,hold_since=COALESCE(hold_since,?3)
                     WHERE id=?2 AND hold_reason IS NOT ?1",
                    params![HOLD_KEY_CONFLICT, id, now()],
                )?;
                continue;
            }
            let timestamp = now();
            tx.execute(
                "UPDATE operator_messages SET session_id=?1,hold_reason=NULL,hold_since=NULL,updated_at=?2 WHERE id=?3",
                params![tip.to_string(), timestamp, id],
            )?;
            tx.execute(
                "INSERT INTO operator_message_rebinds(message_id,from_session_id,to_session_id,reason,at)
                 VALUES(?1,?2,?3,?4,?5)",
                params![
                    id,
                    predecessor.to_string(),
                    tip.to_string(),
                    REBIND_REASON_ROTATION_SUCCESSOR,
                    timestamp
                ],
            )?;
            moved += 1;
        }
        tx.commit()?;
        Ok(moved)
    }

    /// #8724: probe every other lineage member for the same `(session, key)` row.
    fn lineage_operator_message(
        conn: &Connection,
        origin: Uuid,
        content: &str,
        idempotency_key: &str,
    ) -> Result<Option<OperatorMessage>> {
        let mut found = Vec::new();
        for member in rotation_lineage_members(conn, origin)? {
            if member == origin {
                continue;
            }
            let receipt = conn
                .query_row(
                    &format!("{SELECT} WHERE session_id=?1 AND idempotency_key=?2"),
                    params![member.to_string(), idempotency_key],
                    row,
                )
                .optional()?;
            found.extend(receipt);
        }
        if found.is_empty() {
            return Ok(None);
        }
        found.sort_by_key(|message| (message.created_at.clone(), message.id));
        found
            .into_iter()
            .find(|message| message.original_content == content)
            .map_or_else(
                || Err(key_reused_with_different_content()),
                |receipt| Ok(Some(receipt)),
            )
    }

    /// #8346: retire queued or uncertain mail of an Archived or Deleted session as `undeliverable`.
    pub fn retire_undeliverable_operator_messages(&mut self) -> Result<usize> {
        let retired = self
            .conn
            .execute(RETIRE_UNDELIVERABLE_OPERATOR_MESSAGES_SQL, params![now()])?;
        Ok(retired)
    }

    /// #8724: a key replay is deduplicated across the target's rotation lineage.
    pub fn queue_operator_message(
        &mut self,
        session_id: Uuid,
        content: &str,
        idempotency_key: &str,
    ) -> Result<OperatorMessage> {
        self.queue_operator_message_with_resume(session_id, content, idempotency_key, false)
            .map(|(message, _)| message)
    }

    /// Return whether this inserted a new message. Only a new insert may
    /// lift an idle session's pause, in the same transaction as the send.
    pub fn queue_operator_message_with_resume(
        &mut self,
        session_id: Uuid,
        content: &str,
        idempotency_key: &str,
        resume_idle: bool,
    ) -> Result<(OperatorMessage, bool)> {
        if idempotency_key.starts_with(SATELLITE_RELAY_KEY_PREFIX) {
            return Err(DaemonError::InvalidParam(
                "invalid operator message idempotency key".into(),
            ));
        }
        self.queue_boundary_message(session_id, content, idempotency_key, resume_idle)
    }

    pub fn replay_operator_message(
        &self,
        sid: Uuid,
        text: &str,
        key: &str,
    ) -> Result<Option<OperatorMessage>> {
        valid_content(text)?;
        if key.starts_with(SATELLITE_RELAY_KEY_PREFIX) {
            return Err(DaemonError::InvalidParam(
                "invalid operator message idempotency key".into(),
            ));
        }
        let q = format!("{SELECT} WHERE session_id=?1 AND idempotency_key=?2");
        if let Some(ex) = self
            .conn
            .query_row(&q, [sid.to_string(), key.into()], row)
            .optional()?
        {
            return (ex.original_content == text)
                .then_some(Some(ex))
                .ok_or_else(key_reused_with_different_content);
        }
        Self::lineage_operator_message(&self.conn, sid, text, key)
    }

    pub fn queue_satellite_relay_message(
        &mut self,
        session_id: Uuid,
        content: &str,
        message_id: Uuid,
    ) -> Result<OperatorMessage> {
        self.queue_boundary_message(
            session_id,
            content,
            &format!("{SATELLITE_RELAY_KEY_PREFIX}{message_id}"),
            false,
        )
        .map(|(message, _)| message)
    }

    fn queue_boundary_message(
        &mut self,
        session_id: Uuid,
        content: &str,
        idempotency_key: &str,
        resume_idle: bool,
    ) -> Result<(OperatorMessage, bool)> {
        valid_content(content)?;
        if idempotency_key.is_empty()
            || idempotency_key.len() > 128
            || idempotency_key.contains('\0')
        {
            return Err(DaemonError::InvalidParam(
                "invalid operator message idempotency key".into(),
            ));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                &format!("{SELECT} WHERE session_id=?1 AND idempotency_key=?2"),
                params![session_id.to_string(), idempotency_key],
                row,
            )
            .optional()?;
        if let Some(existing) = existing {
            if existing.original_content != content {
                return Err(key_reused_with_different_content());
            }
            tx.commit()?;
            return Ok((existing, false));
        }
        if let Some(receipt) =
            Self::lineage_operator_message(&tx, session_id, content, idempotency_key)?
        {
            tx.commit()?;
            return Ok((receipt, false));
        }
        let kind_status: Option<(String, String)> = tx
            .query_row(
                "SELECT session_kind,status FROM sessions WHERE id=?1",
                [session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((kind, status)) = kind_status else {
            return Err(DaemonError::SessionNotFound(session_id));
        };
        let kind: rsi_common::types::SessionKind =
            serde_json::from_value(serde_json::Value::String(kind))?;
        if status == "Archived"
            && let Some(tip) = self.archived_rotation_tip(session_id)?
        {
            return Err(rotation_successor_refusal(session_id, tip));
        }
        if !rsi_common::is_leaf_kind(kind) || matches!(status.as_str(), "Archived" | "Deleted") {
            return Err(DaemonError::InvalidParam(
                "operator messages require a live leaf session".into(),
            ));
        }
        let id = Uuid::new_v4();
        let timestamp = now();
        tx.execute(
            "INSERT INTO operator_messages(id,session_id,idempotency_key,content,original_content,state,created_at,updated_at,original_session_id)
             VALUES(?1,?2,?3,?4,?4,'queued',?5,?5,?2)",
            params![id.to_string(),session_id.to_string(),idempotency_key,content,timestamp],
        )?;
        let message = tx.query_row(&format!("{SELECT} WHERE id=?1"), [id.to_string()], row)?;
        if resume_idle {
            self.set_operator_pause(session_id, super::manager_actions::OperatorPause::None)?;
        }
        tx.commit()?;
        Ok((message, true))
    }

    pub fn list_operator_messages(&self, session_id: Uuid) -> Result<Vec<OperatorMessage>> {
        let mut statement = self.conn.prepare(&format!(
            "{SELECT} WHERE session_id=?1 ORDER BY created_at,id"
        ))?;
        let messages = statement
            .query_map([session_id.to_string()], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(messages)
    }

    /// #86: the texts that may still make a provider read a pasted image:
    /// operator messages not yet surely delivered (`queued`, `dispatching`,
    /// `effect_possible`, `uncertain`), delivered ones of a session that is
    /// starting, running or waiting on an approval, and enabled scheduled-job
    /// messages, each only when it mentions `paste`. At most `limit` texts;
    /// the flag is true when more exist (the caller must then keep every
    /// image). Read only.
    pub fn paste_image_reference_texts(&self, limit: usize) -> Result<(Vec<String>, bool)> {
        let mut statement = self.conn.prepare(PASTE_IMAGE_REFERENCE_TEXTS_SQL)?;
        let bound = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut texts = statement
            .query_map([bound], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = texts.len() > limit;
        texts.truncate(limit);
        Ok((texts, truncated))
    }

    /// #86: one chunk of the scan for pasted image names any message,
    /// conversation or enabled scheduled job ever held: the next `rows` rows of
    /// `source` after the cursor `after` (a rowid; start at 0), in rowid
    /// order. `visit` gets each text that may name an image (it holds an image
    /// extension); other rows are walked but not copied, so a chunk always
    /// covers exactly `rows` rows and a caller can release the store between
    /// chunks. A chunk of [`PasteReferenceSource::ArchivedConversationEvents`]
    /// is every archived row of one session instead. Returns the cursor of the
    /// next chunk, or `None` once the source is done. An archive larger than
    /// `PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES` is streamed with bounded memory
    /// (#178; a caller that must not hold the store for it uses
    /// [`Store::paste_reference_scan_step`]); an archive that cannot be read, one whose record disagrees with
    /// its index row about the bound (hub #3322, checked before it is
    /// decompressed), or a single archived row over the bound is an error
    /// naming the session or file, never a shorter scan. Read only.
    ///
    /// Cold storage can move or restore a session while a caller walks the
    /// sources; a caller compares [`Store::paste_reference_cold_fingerprint`]
    /// before and after the walk and trusts it only when they are equal.
    pub fn paste_reference_scan_chunk(
        &self,
        source: PasteReferenceSource,
        after: i64,
        rows: usize,
        visit: &mut dyn FnMut(&str),
    ) -> Result<Option<i64>> {
        let step = self.paste_reference_scan_step(source, after, rows, visit)?;
        if let Some(stream) = step.stream {
            stream.run(visit)?;
        }
        Ok(step.next)
    }

    /// [`Store::paste_reference_scan_chunk`] without the unbounded part (#178):
    /// an archived session over the bound is returned as a
    /// [`PasteReferenceStream`] for the caller to run after it released the
    /// store, so a large or slow archive never holds the store lock. Every
    /// other chunk is read here, bounded by `rows` or the bound.
    pub fn paste_reference_scan_step(
        &self,
        source: PasteReferenceSource,
        after: i64,
        rows: usize,
        visit: &mut dyn FnMut(&str),
    ) -> Result<PasteReferenceStep> {
        let rows = rows.max(1);
        let limit = i64::try_from(rows).unwrap_or(i64::MAX);
        let mut statement = match source {
            PasteReferenceSource::OperatorMessages => {
                self.conn.prepare(PASTE_REFERENCE_MESSAGES_SQL)?
            }
            PasteReferenceSource::ConversationEvents => {
                self.conn.prepare(PASTE_REFERENCE_EVENTS_SQL)?
            }
            PasteReferenceSource::ArchivedConversationEvents => {
                let bound = super::cold_archive::paste_reference_archive_bound();
                let session = self.cold_reference_scan_session(after, bound, &mut |event| {
                    visit_archived_event(event, visit);
                })?;
                return Ok(match session {
                    Some((cursor, stream)) => PasteReferenceStep {
                        next: Some(cursor),
                        stream: stream.map(PasteReferenceStream),
                    },
                    None => PasteReferenceStep {
                        next: None,
                        stream: None,
                    },
                });
            }
            PasteReferenceSource::EnabledScheduledJobs => {
                self.conn.prepare(PASTE_REFERENCE_SCHEDULED_SQL)?
            }
        };
        let mut query = statement.query(params![after, limit])?;
        let mut last = after;
        let mut seen = 0usize;
        while let Some(row) = query.next()? {
            last = row.get::<_, i64>(0)?;
            seen += 1;
            if let Some(text) = row.get::<_, Option<String>>(1)? {
                visit(&text);
            }
        }
        Ok(PasteReferenceStep {
            next: (seen == rows).then_some(last),
            stream: None,
        })
    }

    /// #86 (hub #3322 finding 2): the high-water mark of every source of the
    /// "ever referenced" scan, taken before the scan reads anything: the newest
    /// operator message rowid and `updated_at`, the newest conversation event
    /// id and the cold-storage fingerprint. Read only.
    pub fn paste_reference_marks(&self) -> Result<PasteReferenceMarks> {
        let (operator_message_rowid, operator_message_updated_at) = self.conn.query_row(
            "SELECT COALESCE(MAX(rowid), 0), COALESCE(MAX(updated_at), '') \
             FROM operator_messages",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let event_id = self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM conversation_events",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(PasteReferenceMarks {
            operator_message_rowid,
            operator_message_updated_at,
            event_id,
            cold: self.paste_reference_cold_fingerprint()?,
        })
    }

    /// #86 (hub #3322 finding 2): the texts written after `marks` that may
    /// name a pasted image, each passed to `visit`: operator messages added or
    /// edited since, conversation events added since (any type) and every
    /// enabled scheduled job. A caller holds the store from this call until it
    /// has removed the images, so no reference can be committed in between.
    /// An error, never a shorter read, when cold storage moved or restored a
    /// session since the marks, more than `max_rows` rows are late, or
    /// `deadline` passes. Read only.
    pub fn paste_reference_late_texts(
        &self,
        marks: &PasteReferenceMarks,
        max_rows: usize,
        deadline: std::time::Instant,
        visit: &mut dyn FnMut(&str),
    ) -> Result<()> {
        if self.paste_reference_cold_fingerprint()? != marks.cold {
            return Err(DaemonError::Store(
                "cold storage moved or restored a session since the reference scan".into(),
            ));
        }
        let mut rows = 0usize;
        for (sql, start) in [
            (PASTE_REFERENCE_LATE_MESSAGES_SQL, 0),
            (PASTE_REFERENCE_EVENTS_SQL, marks.event_id),
            (PASTE_REFERENCE_LATE_SCHEDULED_SQL, 0),
        ] {
            let mut statement = self.conn.prepare(sql)?;
            let mut after = start;
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err(DaemonError::Store(
                        "the late reference check outlasted its budget".into(),
                    ));
                }
                let mut query = if sql == PASTE_REFERENCE_LATE_MESSAGES_SQL {
                    statement.query(params![
                        after,
                        LATE_CHUNK_ROWS,
                        marks.operator_message_rowid,
                        marks.operator_message_updated_at
                    ])?
                } else {
                    statement.query(params![after, LATE_CHUNK_ROWS])?
                };
                let mut seen = 0i64;
                while let Some(row) = query.next()? {
                    after = row.get::<_, i64>(0)?;
                    seen += 1;
                    rows += 1;
                    if rows > max_rows {
                        return Err(DaemonError::Store(format!(
                            "more than {max_rows} rows were written during the reference scan"
                        )));
                    }
                    if let Some(text) = row.get::<_, Option<String>>(1)? {
                        visit(&text);
                    }
                }
                if seen < LATE_CHUNK_ROWS {
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn paste_reference_active_session_texts(
        &self,
        max_rows: usize,
        deadline: std::time::Instant,
        visit: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let overran = || {
            (std::time::Instant::now() >= deadline).then(|| {
                DaemonError::Store("the live session reference check outlasted its budget".into())
            })
        };
        let mut sessions = Vec::new();
        {
            if let Some(error) = overran() {
                return Err(error);
            }
            let mut statement = self.conn.prepare(PASTE_REFERENCE_ACTIVE_SESSIONS_SQL)?;
            let bound = i64::try_from(max_rows.saturating_add(1)).unwrap_or(i64::MAX);
            let mut query = statement.query([bound])?;
            while let Some(row) = query.next()? {
                if let Some(error) = overran() {
                    return Err(error);
                }
                if sessions.len() >= max_rows {
                    return Err(DaemonError::Store(format!(
                        "more than {max_rows} sessions are live"
                    )));
                }
                sessions.push(row.get::<_, String>(0)?);
            }
        }
        let mut statement = self.conn.prepare(PASTE_REFERENCE_ACTIVE_EVENTS_SQL)?;
        let mut rows = 0usize;
        for session in &sessions {
            let mut after = 0i64;
            loop {
                if let Some(error) = overran() {
                    return Err(error);
                }
                let mut query = statement.query(params![session, after, LATE_CHUNK_ROWS])?;
                let mut seen = 0i64;
                while let Some(row) = query.next()? {
                    after = row.get::<_, i64>(0)?;
                    seen += 1;
                    rows += 1;
                    if rows > max_rows {
                        return Err(DaemonError::Store(format!(
                            "live sessions hold more than {max_rows} events"
                        )));
                    }
                    if let Some(text) = row.get::<_, Option<String>>(1)? {
                        visit(&text);
                    }
                }
                if seen < LATE_CHUNK_ROWS {
                    break;
                }
            }
        }
        overran().map_or(Ok(()), Err)
    }

    /// The newest `limit` operator messages of a session with their delivery
    /// state, newest first and without their text (#2962, the phone's
    /// delivery view). Read only.
    /// #8358: spans the seat and its same-project `continued_from` predecessors.
    pub fn recent_operator_message_states(
        &self,
        session_id: Uuid,
        limit: u32,
    ) -> Result<Vec<rsi_common::remote_manager_v2::OperatorMessageStateV2>> {
        let lineage = super::manager_obligations::slot_lineage_on(&self.conn, session_id)?
            .into_iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = self.conn.prepare(&format!(
            "{SELECT} WHERE session_id IN (SELECT value FROM json_each(?1))
             AND idempotency_key NOT GLOB ?3
             AND ltrim(original_content, ' '||char(9)||char(10)||char(13))
                 NOT GLOB '<rsid-daemon-message source=\"agent-message\"*'
             ORDER BY created_at DESC,id DESC LIMIT ?2"
        ))?;
        let messages = statement
            .query_map(
                params![
                    format!("[{lineage}]"),
                    i64::from(limit),
                    format!("{SATELLITE_RELAY_KEY_PREFIX}*")
                ],
                |r| Ok((row(r)?, r.get::<_, String>(8)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(messages
            .into_iter()
            .filter(|(message, _)| message.origin == OperatorMessageOrigin::Operator)
            .map(
                |(message, key)| rsi_common::remote_manager_v2::OperatorMessageStateV2 {
                    message_id: message.id,
                    state: message.state,
                    created_at: message.created_at,
                    updated_at: message.updated_at,
                    delivered_at: message.delivered_at,
                    text_len: u32::try_from(message.original_content.len()).unwrap_or(u32::MAX),
                    idempotency_key: key
                        .strip_prefix(rsi_common::remote_manager_v2::IDEMPOTENCY_PREFIX)
                        .and_then(|raw| Uuid::parse_str(raw).ok()),
                },
            )
            .collect())
    }

    pub fn edit_operator_message(&mut self, id: Uuid, content: &str) -> Result<OperatorMessage> {
        valid_content(content)?;
        let changed = self.conn.execute(
            "UPDATE operator_messages SET content=?1,updated_at=?2 WHERE id=?3 AND state='queued'",
            params![content, now(), id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message is no longer editable".into(),
            ));
        }
        self.conn
            .query_row(&format!("{SELECT} WHERE id=?1"), [id.to_string()], row)
            .map_err(Into::into)
    }

    pub fn withdraw_operator_message(&mut self, id: Uuid) -> Result<OperatorMessage> {
        let changed = self.conn.execute(
            "UPDATE operator_messages SET state='withdrawn',hold_reason=NULL,hold_since=NULL,updated_at=?1 WHERE id=?2 AND state='queued'",
            params![now(),id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message is no longer withdrawable".into(),
            ));
        }
        self.conn
            .query_row(&format!("{SELECT} WHERE id=?1"), [id.to_string()], row)
            .map_err(Into::into)
    }

    pub fn claim_operator_message(&mut self, session_id: Uuid) -> Result<Option<OperatorMessage>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM operator_messages WHERE session_id=?1 AND state='queued'
             ORDER BY created_at,id LIMIT 1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            tx.commit()?;
            return Ok(None);
        };
        // A prior dispatch remains an explicit recovery owner. Never claim a
        // second row until its outcome is known.
        let changed = tx.execute(
            "UPDATE operator_messages SET state='dispatching',hold_reason=NULL,hold_since=NULL,updated_at=?1 WHERE id=?2
             AND state='queued' AND NOT EXISTS (
               SELECT 1 FROM operator_messages WHERE session_id=?3 AND state IN ('dispatching','effect_possible','uncertain'))",
            params![now(),id,session_id.to_string()],
        )?;
        let message = if changed == 1 {
            tx.query_row(&format!("{SELECT} WHERE id=?1"), [id], row)
                .optional()?
        } else {
            None
        };
        tx.commit()?;
        Ok(message)
    }

    /// Persist the last recoverable boundary before invoking a provider. A
    /// crashed `dispatching` claim has no provider effect and may be retried;
    /// an `effect_possible` claim cannot be retried without provider evidence.
    pub fn mark_operator_message_effect_possible(&mut self, id: Uuid) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operator_messages SET state='effect_possible',updated_at=?1
             WHERE id=?2 AND state='dispatching'",
            params![now(), id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message claim is no longer dispatchable".into(),
            ));
        }
        Ok(())
    }

    /// Call once at daemon startup, before any monitor or dispatcher can send
    /// a turn. Only pre-effect claims are retryable. An interrupted provider
    /// call may already have sent bytes, so its outcome remains uncertain.
    pub fn reconcile_operator_messages_at_startup(&mut self) -> Result<(usize, usize)> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let timestamp = now();
        let retryable = tx.execute(
            "UPDATE operator_messages SET state='queued',updated_at=?1 WHERE state='dispatching'",
            [&timestamp],
        )?;
        let uncertain = tx.execute(
            "UPDATE operator_messages SET state='uncertain',updated_at=?1 WHERE state='effect_possible'",
            [&timestamp],
        )?;
        tx.commit()?;
        Ok((retryable, uncertain))
    }

    pub fn settle_operator_message(&mut self, id: Uuid, delivered: bool) -> Result<()> {
        let timestamp = now();
        let changed = self.conn.execute(
            "UPDATE operator_messages SET state=CASE
                WHEN ?1='delivered' THEN 'delivered'
                WHEN state='dispatching' THEN 'queued'
                ELSE 'uncertain' END,
                updated_at=?2,delivered_at=?3
             WHERE id=?4 AND state IN ('dispatching','effect_possible')
               AND (?1!='delivered' OR state='effect_possible')",
            params![
                if delivered { "delivered" } else { "uncertain" },
                timestamp,
                delivered.then_some(timestamp.as_str()),
                id.to_string()
            ],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message effect is no longer settleable".into(),
            ));
        }
        Ok(())
    }

    pub fn mark_operator_message_uncertain(&mut self, id: Uuid) -> Result<()> {
        settle_state_on(&self.conn, id, false)
    }
    pub fn settle_session_and_operator_message(
        &mut self,
        sid: Uuid,
        st: rsi_common::types::SessionStatus,
        msg: Option<(Uuid, bool)>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.update_session_status(sid, st)?;
        if let Some((id, ok)) = msg {
            settle_state_on(&tx, id, ok)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// #9522 W3: return a claimed or `effect_possible` message back to `queued`
    /// when a spawn refusal or pre-spawn error proved no provider process ever
    /// started (no bytes were sent to any provider). Records an optional
    /// bounded `hold_reason` so `ListOperatorMessages` explains why it waits.
    pub fn requeue_operator_message_pre_spawn(
        &mut self,
        id: Uuid,
        hold_reason: Option<&str>,
    ) -> Result<()> {
        let bounded_reason: Option<String> = hold_reason.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.chars().take(256).collect())
            }
        });
        let timestamp = now();
        let changed = self.conn.execute(
            "UPDATE operator_messages
             SET state='queued',
                 hold_reason=?1,
                 hold_since=CASE WHEN ?1 IS NULL THEN NULL ELSE COALESCE(hold_since,?2) END,
                 updated_at=?2
             WHERE id=?3 AND state IN ('dispatching','effect_possible')",
            params![bounded_reason.as_deref(), timestamp, id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message claim is no longer requeueable".into(),
            ));
        }
        Ok(())
    }

    /// #9522 W3: operator explicitly dismisses an `uncertain` row (via
    /// `WithdrawOperatorMessage`) after inspecting the transcript, moving it to
    /// `withdrawn` so subsequent queued messages on the session are unblocked.
    pub fn dismiss_uncertain_operator_message(&mut self, id: Uuid) -> Result<OperatorMessage> {
        let changed = self.conn.execute(
            "UPDATE operator_messages
             SET state='withdrawn',hold_reason=NULL,hold_since=NULL,updated_at=?1
             WHERE id=?2 AND state='uncertain'",
            params![now(), id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message is no longer withdrawable".into(),
            ));
        }
        self.conn
            .query_row(&format!("{SELECT} WHERE id=?1"), [id.to_string()], row)
            .map_err(Into::into)
    }

    /// #9522 W3: retire a message whose target session can permanently never
    /// take a turn (for example no recorded provider session id or an
    /// unsupported non-CLI provider) into `undeliverable` with a typed reason,
    /// ending any retry loop.
    pub fn mark_operator_message_undeliverable(&mut self, id: Uuid, reason: &str) -> Result<()> {
        let bounded: String = reason.trim().chars().take(256).collect();
        if bounded.is_empty() {
            return Err(DaemonError::InvalidParam(
                "undeliverable reason must not be empty".into(),
            ));
        }
        let timestamp = now();
        let changed = self.conn.execute(
            "UPDATE operator_messages
             SET state='undeliverable',
                 undeliverable_reason=?1,
                 hold_reason=NULL,
                 hold_since=NULL,
                 updated_at=?2
             WHERE id=?3 AND state IN ('queued','dispatching','effect_possible')",
            params![bounded, timestamp, id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message is no longer retirable".into(),
            ));
        }
        Ok(())
    }

    /// The session an operator message belongs to, or `None` if it is unknown.
    pub fn operator_message_session(&self, id: Uuid) -> Result<Option<Uuid>> {
        let session: Option<String> = self
            .conn
            .query_row(
                "SELECT session_id FROM operator_messages WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        session
            .map(|session| {
                Uuid::parse_str(&session).map_err(|error| DaemonError::Store(error.to_string()))
            })
            .transpose()
    }

    /// Settle a boundary-delivered operator message `delivered` AND write its
    /// operator-labelled transcript event in ONE transaction (#1062). Either
    /// both are durable or neither is: a crash leaves the row `effect_possible`
    /// (reconciled to `uncertain`, #945) with no event, never a delivered row
    /// with no transcript line, and a retry cannot write a second event because
    /// only an `effect_possible` row is settleable.
    ///
    /// `sequence` is the monitor's next per-session sequence, allocated by the
    /// monitor that owns the counter. `None` (no live monitor for the session,
    /// so no racing writer exists) allocates `MAX(sequence)+1` inside this
    /// transaction.
    pub fn deliver_operator_message_with_transcript(
        &mut self,
        id: Uuid,
        sequence: Option<i32>,
    ) -> Result<ConversationEvent> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let message = tx
            .query_row(
                &format!("{SELECT} WHERE id=?1 AND operator_messages.state='effect_possible'"),
                [id.to_string()],
                row,
            )
            .optional()?
            .ok_or_else(|| {
                DaemonError::InvalidParam("operator message effect is no longer settleable".into())
            })?;
        let sequence = match sequence {
            Some(sequence) => sequence,
            None => tx.query_row(
                "SELECT COALESCE(MAX(sequence),0)+1 FROM conversation_events WHERE session_id=?1",
                [message.session_id.to_string()],
                |row| row.get(0),
            )?,
        };
        let metadata = match message.origin {
            OperatorMessageOrigin::Operator => serde_json::json!({
                "source": rsi_common::types::OPERATOR_EVENT_SOURCE,
                "operator_message_id": id,
                "delivery": "tool_boundary",
            }),
            OperatorMessageOrigin::SatelliteRelay {
                sender_session_id,
                hub_installation_id,
            } => serde_json::json!({
                "source": rsi_common::daemon_message::AGENT_MESSAGE_SOURCE,
                "sender_session_id": sender_session_id,
                "hub_installation_id": hub_installation_id,
                "delivery": "tool_boundary",
            }),
            OperatorMessageOrigin::Unknown => serde_json::json!({
                "source": "unattributed-queued-mail",
                "delivery": "tool_boundary",
            }),
        };
        let mut event = ConversationEvent {
            id: 0,
            session_id: message.session_id,
            sequence,
            event_type: EventType::Message,
            role: Some(Role::User),
            content: message.into_attributed_content(),
            tool_name: None,
            tool_input: None,
            created_at: Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: Some(Box::new(metadata)),
        };
        event.id = Self::insert_event_in_transaction(&tx, &event, None)?;
        let timestamp = now();
        let changed = tx.execute(
            "UPDATE operator_messages SET state='delivered',updated_at=?1,delivered_at=?1
             WHERE id=?2 AND state='effect_possible'",
            params![timestamp, id.to_string()],
        )?;
        if changed != 1 {
            return Err(DaemonError::InvalidParam(
                "operator message effect is no longer settleable".into(),
            ));
        }
        tx.commit()?;
        Ok(event)
    }

    pub fn next_terminal_operator_message_session(&self) -> Result<Option<Uuid>> {
        self.next_terminal_operator_message_session_excluding(&[])
    }

    /// #7970: the oldest queued terminal session not in `skipped`, so one session whose head row was refused before effect cannot starve the rest of a pass.
    pub fn next_terminal_operator_message_session_excluding(
        &self,
        skipped: &[Uuid],
    ) -> Result<Option<Uuid>> {
        let mut statement = self.conn.prepare(
            "SELECT m.session_id FROM operator_messages m JOIN sessions s ON s.id=m.session_id
             WHERE m.state='queued' AND s.status IN ('Completed','Failed','Interrupted')
               AND NOT EXISTS (SELECT 1 FROM operator_messages d WHERE d.session_id=m.session_id AND d.state IN ('dispatching','effect_possible','uncertain'))
               AND NOT EXISTS (SELECT 1 FROM daemon_settings p WHERE p.key='manager_operator_pause:'||m.session_id AND p.value<>'false')
             ORDER BY m.created_at,m.id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let id = Uuid::parse_str(&id).map_err(|error| DaemonError::Store(error.to_string()))?;
            if !skipped.contains(&id) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }
}

fn settle_state_on(c: &Connection, id: Uuid, ok: bool) -> Result<()> {
    let sql = if ok {
        "UPDATE operator_messages SET state='delivered',updated_at=?1,delivered_at=?1 WHERE id=?2 AND state='effect_possible'"
    } else {
        "UPDATE operator_messages SET state='uncertain',updated_at=?1 WHERE id=?2 AND state IN ('dispatching','effect_possible')"
    };
    let e = "operator message effect is no longer settleable";
    (c.execute(sql, params![now(), id.to_string()])? == 1)
        .then_some(())
        .ok_or_else(|| DaemonError::InvalidParam(e.into()))
}
pub(crate) fn mark_effect_possible_in_tx(
    tx: &Transaction<'_>,
    sid: Uuid,
    id: Uuid,
    at: chrono::DateTime<Utc>,
) -> Result<(String, serde_json::Value)> {
    use OperatorMessageOrigin as O;
    use rsi_common::{
        daemon_message::AGENT_MESSAGE_SOURCE as AG, types::OPERATOR_EVENT_SOURCE as OP,
    };
    use serde_json::json;
    let (s, m) = (sid.to_string(), id.to_string());
    let ts = at.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let e = || DaemonError::InvalidParam("operator message claim is no longer dispatchable".into());
    let q = format!(
        "{SELECT} WHERE id=?1 AND operator_messages.session_id=?2 AND operator_messages.state='dispatching'"
    );
    let msg = tx.query_row(&q, [&m, &s], row).optional()?.ok_or_else(e)?;
    let u = "UPDATE operator_messages SET state='effect_possible',updated_at=?1 WHERE id=?2 AND session_id=?3 AND state='dispatching'";
    if tx.execute(u, [&ts, &m, &s])? != 1 {
        return Err(e());
    }
    let meta = match msg.origin {
        O::Operator => {
            json!({"source": OP, "operator_message_id": id, "delivery": "tool_boundary"})
        }
        O::SatelliteRelay {
            sender_session_id: a,
            hub_installation_id: b,
        } => {
            json!({"source": AG, "sender_session_id": a, "hub_installation_id": b, "delivery": "tool_boundary"})
        }
        O::Unknown => json!({"source": "unattributed-queued-mail", "delivery": "tool_boundary"}),
    };
    Ok((msg.into_attributed_content(), meta))
}
#[cfg(test)]
#[path = "operator_messages_part7_tests.rs"]
mod part7_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::make_test_session;
    use rsi_common::types::SessionStatus;

    /// #6582: the stored conversation event and the queued operator message keep
    /// a multi-paragraph prompt byte-identical: newlines, blank-line runs, inner
    /// spaces and leading indentation.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn multi_paragraph_operator_text_round_trips_byte_identical() {
        use rsi_common::types::{ConversationEvent, EventType, Role};
        let message = "First paragraph,\nsecond line.\n\nSecond  paragraph.\n\n\n  Third.";
        let mut store = Store::open_in_memory().expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");

        let queued = store
            .queue_operator_message(session.id, message, "multi-paragraph")
            .expect("queue");
        assert_eq!(queued.content, message);
        let listed = store.list_operator_messages(session.id).expect("list");
        assert_eq!(listed[0].content, message);
        assert_eq!(listed[0].original_content, message);

        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: session.id,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::User),
                content: message.to_string(),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .expect("insert event");
        let events = store.load_events(session.id).expect("load events");
        assert_eq!(events[0].content, message);
    }

    /// #86: only texts a provider may still read name a pasted image.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paste_image_reference_texts_are_pending_live_or_scheduled_messages() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut live = make_test_session();
        live.status = SessionStatus::Running;
        store.insert_session(&live).expect("insert live session");
        let mut done = make_test_session();
        done.status = SessionStatus::Running;
        store.insert_session(&done).expect("insert done session");

        let queued = store
            .queue_operator_message(live.id, "see @/h/.rsi/paste/rsid/queued.png", "k1")
            .expect("queue");
        let withdrawn = store
            .queue_operator_message(live.id, "@/h/.rsi/paste/rsid/withdrawn.png", "k2")
            .expect("queue");
        store
            .withdraw_operator_message(withdrawn.id)
            .expect("withdraw");
        store
            .queue_operator_message(live.id, "no image here", "k3")
            .expect("queue");
        let finished = store
            .queue_operator_message(done.id, "@/h/.rsi/paste/rsid/finished.png", "k4")
            .expect("queue");
        let claimed = store
            .claim_operator_message(done.id)
            .expect("claim")
            .expect("row");
        assert_eq!(claimed.id, finished.id);
        store
            .mark_operator_message_effect_possible(finished.id)
            .expect("effect");
        store
            .settle_operator_message(finished.id, true)
            .expect("deliver");
        store
            .update_session_status(done.id, SessionStatus::Completed)
            .expect("complete");
        for (id, message, enabled) in [
            ("job-on", "@/h/.rsi/paste/rsid/scheduled.png", 1),
            ("job-off", "@/h/.rsi/paste/rsid/disabled.png", 0),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO scheduled_jobs (id,name,message,schedule_json,next_fire_at,
                         enabled,created_at,updated_at)
                     VALUES (?1,?1,?2,'{}','2026-01-01T00:00:00.000000000Z',?3,
                         '2026-01-01T00:00:00.000000000Z','2026-01-01T00:00:00.000000000Z')",
                    params![id, message, enabled],
                )
                .expect("insert scheduled job");
        }

        let (mut texts, truncated) = store.paste_image_reference_texts(100).expect("read");
        texts.sort();
        assert!(!truncated);
        assert_eq!(
            texts,
            [
                "@/h/.rsi/paste/rsid/scheduled.png".to_string(),
                queued.content.clone(),
            ]
        );

        let (texts, truncated) = store.paste_image_reference_texts(1).expect("read");
        assert_eq!(texts.len(), 1);
        assert!(truncated);

        // A delivered message still counts while its session is running.
        store
            .update_session_status(done.id, SessionStatus::Running)
            .expect("resume");
        let (texts, _) = store.paste_image_reference_texts(100).expect("read");
        assert!(texts.contains(&finished.content));
    }

    /// #86: the "ever referenced" scan reads every operator message (any
    /// state, both texts), every Message event and enabled scheduled jobs
    /// only, in chunks of exactly `rows` rows.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paste_reference_scan_reads_every_message_every_event_type_and_enabled_jobs() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut done = make_test_session();
        done.status = SessionStatus::Running;
        store.insert_session(&done).expect("insert session");

        let withdrawn = store
            .queue_operator_message(done.id, "unsent @/h/withdrawn.png", "k1")
            .expect("queue");
        store
            .withdraw_operator_message(withdrawn.id)
            .expect("withdraw");
        let edited = store
            .queue_operator_message(done.id, "see @/h/original.webp", "k2")
            .expect("queue");
        store
            .conn
            .execute(
                "UPDATE operator_messages SET content='edited, no image' WHERE id=?1",
                params![edited.id.to_string()],
            )
            .expect("edit");
        store
            .queue_operator_message(done.id, "nothing to see", "k3")
            .expect("queue");
        store
            .update_session_status(done.id, SessionStatus::Completed)
            .expect("complete");
        for (sequence, event_type, content, tool_input) in [
            (1, EventType::Message, "user sent @/h/event.jpg", None),
            (2, EventType::ToolResult, "listing /h/tool.gif", None),
            (3, EventType::Message, "plain words", None),
            (
                4,
                EventType::ToolUse,
                "",
                Some(serde_json::json!({"file_path": "/h/input.webp"})),
            ),
            (5, EventType::System, "attached /h/system.png", None),
            (6, EventType::ToolResult, "no image here", None),
        ] {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: done.id,
                    sequence,
                    event_type,
                    role: Some(Role::User),
                    content: content.to_string(),
                    tool_name: tool_input.as_ref().map(|_| "Read".to_string()),
                    tool_input: tool_input.map(Box::new),
                    created_at: Utc::now(),
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .expect("insert event");
        }
        for (id, message, enabled) in [
            ("job-on", "@/h/scheduled.png", 1),
            ("job-off", "@/h/disabled.png", 0),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO scheduled_jobs (id,name,message,schedule_json,next_fire_at,
                         enabled,created_at,updated_at)
                     VALUES (?1,?1,?2,'{}','2026-01-01T00:00:00.000000000Z',?3,
                         '2026-01-01T00:00:00.000000000Z','2026-01-01T00:00:00.000000000Z')",
                    params![id, message, enabled],
                )
                .expect("insert scheduled job");
        }

        let scan = |source, rows| {
            let mut texts = Vec::new();
            let mut chunks = 0;
            let mut after = 0;
            loop {
                chunks += 1;
                let next = store
                    .paste_reference_scan_chunk(source, after, rows, &mut |text: &str| {
                        texts.push(text.to_string());
                    })
                    .expect("scan");
                match next {
                    Some(cursor) => after = cursor,
                    None => break,
                }
            }
            (texts, chunks)
        };
        let (messages, chunks) = scan(PasteReferenceSource::OperatorMessages, 1);
        assert_eq!(
            messages,
            [
                "unsent @/h/withdrawn.png\nunsent @/h/withdrawn.png".to_string(),
                "edited, no image\nsee @/h/original.webp".to_string(),
            ]
        );
        assert_eq!(chunks, 4, "three rows in chunks of one, then the end");
        // Every event type that carries text counts: a name only a tool
        // result, a tool input or a system row holds is a reference.
        let (events, _) = scan(PasteReferenceSource::ConversationEvents, 2);
        assert_eq!(
            events,
            [
                "user sent @/h/event.jpg\n\n".to_string(),
                "listing /h/tool.gif\n\n".to_string(),
                "\n{\"file_path\":\"/h/input.webp\"}\n".to_string(),
                "attached /h/system.png\n\n".to_string(),
            ]
        );
        // No session is in cold storage: the archived source is empty.
        let (archived, chunks) = scan(PasteReferenceSource::ArchivedConversationEvents, 2);
        assert!(archived.is_empty());
        assert_eq!(chunks, 1);
        let (jobs, _) = scan(PasteReferenceSource::EnabledScheduledJobs, 10);
        assert_eq!(jobs, ["@/h/scheduled.png".to_string()]);
    }

    /// #86: every scan statement looks for every extension an upload stores.
    /// #86 (hub #3322 finding 2): the late check reads only what was written
    /// after the marks (new and edited operator messages, new events of any
    /// type) plus every enabled scheduled job, and fails closed on a cold move
    /// or restore since the marks, on its row bound and on its deadline.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paste_reference_late_texts_read_rows_written_after_the_marks() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");
        let event = |sequence, event_type, content: &str| ConversationEvent {
            id: 0,
            session_id: session.id,
            sequence,
            event_type,
            role: Some(Role::Assistant),
            content: content.to_string(),
            tool_name: None,
            tool_input: None,
            created_at: Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        };
        let job = |store: &Store, id: &str, message: &str, enabled: i64| {
            store
                .conn
                .execute(
                    "INSERT INTO scheduled_jobs (id,name,message,schedule_json,next_fire_at,
                         enabled,created_at,updated_at)
                     VALUES (?1,?1,?2,'{}','2026-01-01T00:00:00.000000000Z',?3,
                         '2026-01-01T00:00:00.000000000Z','2026-01-01T00:00:00.000000000Z')",
                    params![id, message, enabled],
                )
                .expect("insert scheduled job");
        };
        store
            .queue_operator_message(session.id, "seen @/h/old.png", "k1")
            .expect("queue");
        let to_edit = store
            .queue_operator_message(session.id, "plain words", "k2")
            .expect("queue");
        store
            .insert_event(&event(1, EventType::ToolResult, "seen /h/old-event.png"))
            .expect("insert event");
        job(&store, "job-on", "@/h/job.png", 1);
        job(&store, "job-off", "@/h/off.png", 0);

        let marks = store.paste_reference_marks().expect("marks");
        let late = |store: &Store, max_rows, budget| {
            let mut texts = Vec::new();
            store
                .paste_reference_late_texts(
                    &marks,
                    max_rows,
                    std::time::Instant::now() + budget,
                    &mut |text: &str| texts.push(text.to_string()),
                )
                .map(|()| texts.join("|"))
        };
        let minute = std::time::Duration::from_secs(60);
        assert_eq!(
            late(&store, 100, minute).expect("late"),
            "@/h/job.png",
            "only enabled jobs before anything was written"
        );

        store
            .queue_operator_message(session.id, "new @/h/new.png", "k3")
            .expect("queue");
        store
            .edit_operator_message(to_edit.id, "edited @/h/edited.jpg")
            .expect("edit");
        store
            .insert_event(&event(2, EventType::ToolResult, "late /h/late.gif"))
            .expect("insert event");
        job(&store, "job-late", "@/h/late-job.webp", 1);
        let texts = late(&store, 100, minute).expect("late");
        for name in [
            "new.png",
            "edited.jpg",
            "late.gif",
            "job.png",
            "late-job.webp",
        ] {
            assert!(texts.contains(name), "{name} in {texts}");
        }
        for name in ["old.png", "old-event.png", "off.png"] {
            assert!(!texts.contains(name), "{name} in {texts}");
        }

        assert!(late(&store, 2, minute).is_err(), "row bound");
        assert!(
            late(&store, 100, std::time::Duration::ZERO).is_err(),
            "deadline"
        );
        let mut archived = make_test_session();
        archived.status = SessionStatus::Archived;
        store.insert_session(&archived).expect("insert session");
        store
            .cold_index_row_for_test(archived.id, 1)
            .expect("index row");
        let moved = late(&store, 100, minute).expect_err("cold move since the marks");
        assert!(moved.to_string().contains("cold storage"), "{moved}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn active_session_reference_query_stops_at_its_sql_limit_without_sorting() {
        let store = Store::open_in_memory().expect("open store");
        for status in [
            SessionStatus::Starting,
            SessionStatus::Running,
            SessionStatus::WaitingApproval,
        ] {
            let mut session = make_test_session();
            session.status = status;
            store.insert_session(&session).expect("insert session");
        }
        let mut statement = store
            .conn
            .prepare(PASTE_REFERENCE_ACTIVE_SESSIONS_SQL)
            .expect("prepare session query");
        let rows = statement
            .query_map([2i64], |row| row.get::<_, String>(0))
            .expect("run session query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("read session ids");
        assert_eq!(rows.len(), 2);
        assert_eq!(statement.get_status(rusqlite::StatementStatus::Sort), 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn active_session_reference_scan_fails_closed_on_a_bounded_enumeration_or_a_late_overrun() {
        use crate::sandbox::startup_restore_tests::vm_ops_during;

        let mut store = Store::open_in_memory().expect("open store");
        let (expired, steps) = vm_ops_during(&mut store, |store| {
            store.paste_reference_active_session_texts(100, std::time::Instant::now(), &mut |_| {})
        });
        let budget_gone = expired.expect_err("no work after the deadline still fails closed");
        assert!(budget_gone.to_string().contains("budget"), "{budget_gone}");
        assert_eq!(steps, 0, "an expired deadline must prevent the query");

        let scan = |max_rows, budget, visit: &mut dyn FnMut(&str)| {
            store.paste_reference_active_session_texts(
                max_rows,
                std::time::Instant::now() + budget,
                visit,
            )
        };
        let minute = std::time::Duration::from_secs(60);

        let mut first = make_test_session();
        first.status = SessionStatus::Running;
        store.insert_session(&first).expect("insert session");
        let mut second = make_test_session();
        second.status = SessionStatus::WaitingApproval;
        store.insert_session(&second).expect("insert session");
        let enumerated =
            scan(1, minute, &mut |_| {}).expect_err("two live sessions over a cap of one");
        assert!(
            enumerated.to_string().contains("sessions are live"),
            "{enumerated}"
        );

        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: second.id,
                sequence: 1,
                event_type: EventType::ToolResult,
                role: Some(Role::Assistant),
                content: "seen /h/live.png".to_string(),
                tool_name: None,
                tool_input: None,
                created_at: Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .expect("insert event");
        let mut seen = Vec::new();
        scan(2, minute, &mut |text| seen.push(text.to_string())).expect("within budget");
        assert!(
            seen.iter().any(|text| text.contains("live.png")),
            "{seen:?}"
        );

        let budget = std::time::Duration::from_millis(200);
        let overran = scan(100, budget, &mut |_| std::thread::sleep(budget * 2))
            .expect_err("the last chunk ran past the deadline");
        assert!(overran.to_string().contains("budget"), "{overran}");
    }

    /// #178 (was #86, hub #3322 finding 3): an archive over the scan's size
    /// bound is no longer refused from its index row alone: the scan streams
    /// it, so an archive that cannot be read still fails the scan closed
    /// (`cold_archive_unavailable`, naming its file), never a shorter scan.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paste_reference_scan_streams_an_archive_over_its_bound_and_fails_closed_when_unreadable() {
        let store = Store::open_in_memory().expect("open store");
        let mut archived = make_test_session();
        archived.status = SessionStatus::Archived;
        store.insert_session(&archived).expect("insert session");
        store
            .cold_index_row_for_test(
                archived.id,
                super::super::cold_archive::PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES + 1,
            )
            .expect("index row");
        let mut visited = 0;
        let refused = store
            .paste_reference_scan_chunk(
                PasteReferenceSource::ArchivedConversationEvents,
                0,
                1,
                &mut |_: &str| visited += 1,
            )
            .expect_err("no archive at the indexed path");
        let text = refused.to_string();
        assert!(
            text.contains(super::super::cold_archive::UNAVAILABLE_CODE),
            "{text}"
        );
        assert!(text.contains("cold_archive_file_missing"), "{text}");
        assert!(text.contains(&archived.id.to_string()), "{text}");
        assert_eq!(visited, 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn paste_reference_scans_filter_on_every_stored_extension() {
        for sql in [
            PASTE_REFERENCE_MESSAGES_SQL,
            PASTE_REFERENCE_EVENTS_SQL,
            PASTE_REFERENCE_SCHEDULED_SQL,
        ] {
            for (_, ext) in rsi_common::input_assets::PASTE_IMAGE_MIME_ALLOWLIST {
                assert!(sql.contains(&format!("'.{ext}')>0")), "{ext} in {sql}");
            }
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn idle_pause_reset_is_atomic_with_a_new_operator_message() {
        use crate::store::manager_actions::OperatorPause;

        let mut store = Store::open_in_memory().unwrap();
        let mut session = make_test_session();
        session.status = SessionStatus::Interrupted;
        let id = session.id;
        store.insert_session(&session).unwrap();
        store.set_operator_pause(id, OperatorPause::Hard).unwrap();
        let send =
            |store: &mut Store| store.queue_operator_message_with_resume(id, "hello", "key", true);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_clear BEFORE UPDATE ON daemon_settings
             WHEN NEW.key LIKE 'manager_operator_pause:%' AND NEW.value='false'
             BEGIN SELECT RAISE(ABORT,'pause write failed'); END;",
            )
            .unwrap();
        assert!(send(&mut store).is_err());
        assert!(store.list_operator_messages(id).unwrap().is_empty());
        assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Hard);
        store.conn.execute_batch("DROP TRIGGER fail_clear").unwrap();
        let (new, inserted) = send(&mut store).unwrap();
        assert!(inserted);
        assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::None);
        store.set_operator_pause(id, OperatorPause::Soft).unwrap();
        let (replay, inserted) = send(&mut store).unwrap();
        assert!(!inserted);
        assert_eq!(new.id, replay.id);
        assert_eq!(store.get_operator_pause(id).unwrap(), OperatorPause::Soft);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn operator_queue_edit_withdraw_and_restart_preserve_fifo() {
        let directory = tempfile::tempdir().expect("test directory");
        let path = directory.path().join("operator-messages.db");
        let mut store = Store::open_test_fixture(&path).expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");

        let first = store
            .queue_operator_message(session.id, "first", "first-key")
            .expect("queue first");
        let second = store
            .queue_operator_message(session.id, "second", "second-key")
            .expect("queue second");
        let edited = store
            .edit_operator_message(first.id, "first edited")
            .expect("edit queued message");
        assert_eq!(edited.content, "first edited");
        let retried = store
            .queue_operator_message(session.id, "first", "first-key")
            .expect("exact acceptance retry");
        assert_eq!(retried.id, first.id);
        assert_eq!(retried.content, "first edited");
        assert_eq!(
            store
                .list_operator_messages(session.id)
                .expect("list")
                .len(),
            2
        );

        drop(store);
        let mut store = Store::open(&path).expect("reopen store");
        let claimed = store
            .claim_operator_message(session.id)
            .expect("claim")
            .expect("first row");
        assert_eq!(claimed.id, first.id);
        assert_eq!(claimed.content, "first edited");
        assert!(
            store
                .claim_operator_message(session.id)
                .expect("blocked claim")
                .is_none()
        );
        store
            .mark_operator_message_effect_possible(first.id)
            .expect("cross effect boundary");
        store
            .settle_operator_message(first.id, true)
            .expect("record delivery");
        let claimed = store
            .claim_operator_message(session.id)
            .expect("claim second")
            .expect("second row");
        assert_eq!(claimed.id, second.id);
        store
            .mark_operator_message_effect_possible(second.id)
            .expect("cross effect boundary");
        store
            .settle_operator_message(second.id, false)
            .expect("record uncertainty");
        let third = store
            .queue_operator_message(session.id, "third", "third-key")
            .expect("queue third");
        assert!(
            store
                .claim_operator_message(session.id)
                .expect("uncertain predecessor blocks")
                .is_none()
        );
        let withdrawn = store
            .withdraw_operator_message(third.id)
            .expect("withdraw queued third");
        assert_eq!(withdrawn.state, "withdrawn");
        let rows = store
            .list_operator_messages(session.id)
            .expect("list durable outcomes");
        assert_eq!(
            rows.iter()
                .map(|row| row.state.as_str())
                .collect::<Vec<_>>(),
            ["delivered", "uncertain", "withdrawn"]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn terminal_cli_pre_effect_claim_requeues_after_restart() {
        let directory = tempfile::tempdir().expect("test directory");
        let path = directory.path().join("terminal-operator-message.db");
        let mut store = Store::open_test_fixture(&path).expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");
        let message = store
            .queue_operator_message(session.id, "after tool completes", "cli-key")
            .expect("queue");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("scan"),
            None
        );
        store
            .update_session_status(session.id, SessionStatus::Completed)
            .expect("finish current turn");
        drop(store);

        let mut store = Store::open(&path).expect("reopen after daemon restart");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("scan"),
            Some(session.id)
        );
        assert_eq!(
            store
                .claim_operator_message(session.id)
                .expect("claim")
                .expect("message")
                .id,
            message.id
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("second scan"),
            None
        );
        drop(store);
        let mut store = Store::open(&path).expect("reopen during dispatch");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("restart scan"),
            None
        );
        assert_eq!(
            store
                .list_operator_messages(session.id)
                .expect("read state")[0]
                .state,
            "dispatching"
        );
        assert_eq!(
            store
                .reconcile_operator_messages_at_startup()
                .expect("startup recovery"),
            (1, 0)
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("recovered scan"),
            Some(session.id)
        );
        let recovered = store
            .claim_operator_message(session.id)
            .expect("reclaim")
            .expect("one retryable row");
        assert_eq!(recovered.id, message.id);
        store
            .settle_operator_message(message.id, false)
            .expect("pre-effect refusal returns to queue");
        assert_eq!(
            store
                .claim_operator_message(session.id)
                .expect("claim after refusal")
                .expect("same message")
                .id,
            message.id
        );
        store
            .mark_operator_message_effect_possible(message.id)
            .expect("effect boundary");
        store
            .settle_operator_message(message.id, true)
            .expect("provider accepted one turn");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("no second turn"),
            None
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn post_effect_crash_preserves_uncertainty_and_blocks_replay() {
        let directory = tempfile::tempdir().expect("test directory");
        let path = directory.path().join("operator-post-effect.db");
        let mut store = Store::open_test_fixture(&path).expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Completed;
        store.insert_session(&session).expect("insert session");
        let first = store
            .queue_operator_message(session.id, "possibly sent", "first")
            .expect("queue first");
        store
            .queue_operator_message(session.id, "next", "second")
            .expect("queue second");
        store
            .claim_operator_message(session.id)
            .expect("claim")
            .expect("first message");
        store
            .mark_operator_message_effect_possible(first.id)
            .expect("provider boundary");
        drop(store);

        let mut store = Store::open(&path).expect("restart");
        assert_eq!(
            store
                .reconcile_operator_messages_at_startup()
                .expect("reconcile"),
            (0, 1)
        );
        assert_eq!(
            store.list_operator_messages(session.id).expect("rows")[0].state,
            "uncertain"
        );
        assert!(
            store
                .claim_operator_message(session.id)
                .expect("blocked retry")
                .is_none()
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("blocked dispatcher"),
            None
        );
    }

    /// #3978 (a): an operator prompt for a session that rotates is never lost.
    /// A new prompt to the Archived predecessor is refused naming the live
    /// successor; a message already queued on it is re-addressed to the
    /// successor, where the dispatcher serves it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn prompt_to_a_rotated_predecessor_reaches_or_names_its_live_successor() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut predecessor = make_test_session();
        predecessor.status = SessionStatus::Running;
        store
            .insert_session(&predecessor)
            .expect("insert predecessor");
        let queued = store
            .queue_operator_message(predecessor.id, "composed before the rotation", "k-before")
            .expect("queue while the predecessor runs");

        let mut successor = make_test_session();
        successor.status = SessionStatus::Completed;
        successor.continued_from = Some(predecessor.id);
        store.insert_session(&successor).expect("insert successor");
        store
            .update_session_status(predecessor.id, SessionStatus::Archived)
            .expect("rotation archives the predecessor");

        let refusal = store
            .queue_operator_message(predecessor.id, "composed after the rotation", "k-after")
            .expect_err("a new prompt to the rotated predecessor is refused");
        let text = refusal.to_string();
        assert!(
            text.contains("session_rotation_successor_current"),
            "{text}"
        );
        assert!(text.contains(&successor.id.to_string()), "{text}");
        assert!(
            store
                .refuse_rotated_predecessor_prompt(predecessor.id)
                .expect_err("ContinueSession guard")
                .to_string()
                .contains(&successor.id.to_string())
        );
        store
            .refuse_rotated_predecessor_prompt(successor.id)
            .expect("the live successor itself is not refused");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("next"),
            None,
            "the stranded message is not dispatchable on the Archived predecessor"
        );

        assert_eq!(
            store
                .redirect_rotated_operator_messages()
                .expect("redirect"),
            1
        );
        assert_eq!(
            store
                .redirect_rotated_operator_messages()
                .expect("idempotent"),
            0
        );
        assert!(
            store
                .list_operator_messages(predecessor.id)
                .expect("predecessor rows")
                .is_empty()
        );
        let moved = store
            .list_operator_messages(successor.id)
            .expect("successor rows");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, queued.id);
        assert_eq!(moved[0].content, "composed before the rotation");
        assert_eq!(moved[0].state, "queued");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("next"),
            Some(successor.id)
        );

        let replay = store
            .queue_operator_message(predecessor.id, "composed before the rotation", "k-before")
            .expect("#8724: an exact replay to the archived predecessor returns the receipt");
        assert_eq!(replay.id, queued.id);
        assert_eq!(replay.session_id, successor.id);
        assert_eq!(replay.state, "queued");
        assert_eq!(
            store
                .list_operator_messages(successor.id)
                .expect("successor rows")
                .len(),
            1,
            "the replay adds no second row to the lineage"
        );
        assert!(
            store
                .list_operator_messages(predecessor.id)
                .expect("predecessor rows")
                .is_empty()
        );
    }

    /// #8724: a chain of `hops` sessions joined by `continued_from`, root first.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn rotation_chain(store: &mut Store, hops: usize) -> Vec<Uuid> {
        let mut chain: Vec<Uuid> = Vec::new();
        for _ in 0..hops {
            let mut session = make_test_session();
            session.status = SessionStatus::Running;
            session.continued_from = chain.last().copied();
            store.insert_session(&session).expect("insert hop");
            chain.push(session.id);
        }
        chain
    }

    /// #8724: a retry to the successor before the redirect finds the predecessor row.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_to_the_successor_before_the_redirect_returns_the_original_receipt_8724() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "composed before the rotation", "k-before")
            .expect("queue while the predecessor runs");

        let replay = store
            .queue_operator_message(successor, "composed before the rotation", "k-before")
            .expect("a retry to the successor returns the original receipt");
        assert_eq!(replay.id, queued.id);
        assert_eq!(replay.session_id, predecessor);
        assert_eq!(
            store
                .list_operator_messages(predecessor)
                .expect("predecessor rows")
                .len(),
            1
        );
        assert!(
            store
                .list_operator_messages(successor)
                .expect("successor rows")
                .is_empty(),
            "the replay inserts nothing on the successor"
        );

        store
            .update_session_status(predecessor, SessionStatus::Archived)
            .expect("rotation archives the predecessor");
        assert_eq!(
            store
                .redirect_rotated_operator_messages()
                .expect("redirect"),
            1
        );
        let moved = store
            .list_operator_messages(successor)
            .expect("successor rows");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, queued.id);
        assert_eq!(
            store
                .queue_operator_message(successor, "composed before the rotation", "k-before")
                .expect("receipt after the redirect")
                .id,
            queued.id
        );
    }

    /// #8724: a delivered predecessor row still answers a replay to the successor.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_of_a_delivered_predecessor_row_returns_it_to_the_successor_8724() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "answered before the rotation", "k-sent")
            .expect("queue while the predecessor runs");
        let claimed = store
            .claim_operator_message(predecessor)
            .expect("claim")
            .expect("the queued row");
        store
            .mark_operator_message_effect_possible(claimed.id)
            .expect("provider boundary");
        store
            .settle_operator_message(claimed.id, true)
            .expect("delivered");
        store
            .update_session_status(predecessor, SessionStatus::Archived)
            .expect("rotation archives the predecessor");

        let replay = store
            .queue_operator_message(successor, "answered before the rotation", "k-sent")
            .expect("a retry after an uncertain send returns the receipt");
        assert_eq!(replay.id, queued.id);
        assert_eq!(replay.session_id, predecessor);
        assert_eq!(replay.state, "delivered");
        assert!(replay.delivered_at.is_some());
        assert!(
            store
                .list_operator_messages(successor)
                .expect("successor rows")
                .is_empty()
        );
    }

    /// #8724: the same key with another text anywhere on the chain is a conflict.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn key_reused_with_different_content_across_the_lineage_is_refused_8724() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "the original prompt", "k-shared")
            .expect("queue while the predecessor runs");

        let refusal = store
            .queue_operator_message(successor, "a different prompt", "k-shared")
            .expect_err("another text under the same key is a conflict");
        assert!(
            refusal
                .to_string()
                .contains("reused with different content"),
            "{refusal}"
        );
        let rows = store
            .list_operator_messages(predecessor)
            .expect("predecessor rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].content, "the original prompt");
        assert!(
            store
                .list_operator_messages(successor)
                .expect("successor rows")
                .is_empty()
        );
    }

    /// #8724: a replay to any hop of a long lineage returns the one receipt.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replay_to_any_hop_of_a_long_lineage_returns_the_original_receipt_8724() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 3);
        let (root, middle, tip) = (chain[0], chain[1], chain[2]);
        let queued = store
            .queue_operator_message(root, "composed before two rotations", "k-long")
            .expect("queue while the root runs");

        let replay = store
            .queue_operator_message(tip, "composed before two rotations", "k-long")
            .expect("a retry two hops away returns the receipt");
        assert_eq!(replay.id, queued.id);
        assert_eq!(replay.session_id, root);

        store
            .update_session_status(root, SessionStatus::Archived)
            .expect("archive the root");
        store
            .update_session_status(middle, SessionStatus::Archived)
            .expect("archive the middle hop");
        assert_eq!(
            store
                .redirect_rotated_operator_messages()
                .expect("redirect"),
            1
        );
        let replay = store
            .queue_operator_message(root, "composed before two rotations", "k-long")
            .expect("a retry to the archived root returns the receipt");
        assert_eq!(replay.id, queued.id);
        assert_eq!(replay.session_id, tip);
        let moved = store.list_operator_messages(tip).expect("tip rows");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, queued.id);
    }

    /// #8724: the same key on an unrelated session stays a separate row.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn the_same_key_on_an_unrelated_session_stays_independent_8724() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let predecessor = chain[0];
        let mut unrelated = make_test_session();
        unrelated.status = SessionStatus::Running;
        store.insert_session(&unrelated).expect("insert unrelated");

        let first = store
            .queue_operator_message(predecessor, "send the report", "k-shared")
            .expect("queue on the predecessor");
        let second = store
            .queue_operator_message(unrelated.id, "send the report", "k-shared")
            .expect("the unrelated session is outside the lineage");
        assert_ne!(second.id, first.id);
        assert_eq!(second.session_id, unrelated.id);
        assert_eq!(
            store
                .list_operator_messages(unrelated.id)
                .expect("unrelated rows")
                .len(),
            1
        );
        assert_eq!(
            store
                .list_operator_messages(predecessor)
                .expect("predecessor rows")
                .len(),
            1
        );
    }

    /// #8346: an archived target with no successor ends `undeliverable`; a rotated one is redirected.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn archived_target_without_successor_ends_undeliverable_8346() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut ended = make_test_session();
        ended.status = SessionStatus::Running;
        store.insert_session(&ended).expect("insert ended");
        let queued = store
            .queue_operator_message(ended.id, "queued before the end", "k-queued")
            .expect("queue");
        let delivered = store
            .queue_operator_message(ended.id, "went through", "k-delivered")
            .expect("queue second");
        let claimed = store
            .claim_operator_message(ended.id)
            .expect("claim")
            .expect("the oldest row is claimed");
        assert_eq!(claimed.id, queued.id);
        store
            .mark_operator_message_effect_possible(claimed.id)
            .expect("effect possible");
        store
            .reconcile_operator_messages_at_startup()
            .expect("restart leaves the claim uncertain");
        store
            .conn
            .execute(
                "UPDATE operator_messages SET state='delivered',delivered_at=updated_at WHERE id=?1",
                [delivered.id.to_string()],
            )
            .expect("settle the second row delivered");

        let mut moving = make_test_session();
        moving.status = SessionStatus::Running;
        store.insert_session(&moving).expect("insert predecessor");
        let rotated = store
            .queue_operator_message(moving.id, "queued across the rotation", "k-rotated")
            .expect("queue to the predecessor");
        let mut successor = make_test_session();
        successor.status = SessionStatus::Completed;
        successor.continued_from = Some(moving.id);
        store.insert_session(&successor).expect("insert successor");

        let mut queued_later = make_test_session();
        queued_later.status = SessionStatus::Running;
        store.insert_session(&queued_later).expect("insert later");
        let late = store
            .queue_operator_message(queued_later.id, "queued then archived", "k-late")
            .expect("queue late");

        assert_eq!(
            store
                .retire_undeliverable_operator_messages()
                .expect("nothing has ended yet"),
            0
        );

        for id in [ended.id, moving.id, queued_later.id] {
            store
                .update_session_status(id, SessionStatus::Archived)
                .expect("archive");
        }
        store
            .redirect_rotated_operator_messages()
            .expect("redirect");
        assert_eq!(
            store
                .retire_undeliverable_operator_messages()
                .expect("retire"),
            2
        );
        assert_eq!(
            store
                .retire_undeliverable_operator_messages()
                .expect("idempotent"),
            0
        );

        let ended_rows = store.list_operator_messages(ended.id).expect("rows");
        let state_of = |rows: &[OperatorMessage], id: Uuid| {
            let row = rows.iter().find(|row| row.id == id).expect("row kept");
            (row.state.clone(), row.undeliverable_reason.clone())
        };
        assert_eq!(
            state_of(&ended_rows, queued.id),
            (
                "undeliverable".into(),
                Some("target_session_ended_outcome_unknown".into())
            )
        );
        assert_eq!(
            state_of(&ended_rows, delivered.id),
            ("delivered".into(), None)
        );
        let late_rows = store.list_operator_messages(queued_later.id).expect("rows");
        assert_eq!(
            state_of(&late_rows, late.id),
            (
                "undeliverable".into(),
                Some("target_session_ended_no_successor".into())
            )
        );
        let successor_rows = store.list_operator_messages(successor.id).expect("rows");
        assert_eq!(
            state_of(&successor_rows, rotated.id),
            ("queued".into(), None)
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("next"),
            Some(successor.id)
        );

        let states = store
            .recent_operator_message_states(late_rows[0].session_id, 10)
            .expect("remote delivery view");
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].state, "undeliverable");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn successor_states_list_the_messages_its_predecessors_accepted_8358() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut predecessor = make_test_session();
        predecessor.status = SessionStatus::Running;
        store.insert_session(&predecessor).expect("predecessor");
        let delivered = store
            .queue_operator_message(predecessor.id, "delivered before", "remote-v2:d")
            .expect("queue delivered");
        let claimed = store
            .claim_operator_message(predecessor.id)
            .expect("claim")
            .expect("claimed row");
        assert_eq!(claimed.id, delivered.id);
        store
            .mark_operator_message_effect_possible(claimed.id)
            .expect("effect possible");
        store
            .deliver_operator_message_with_transcript(claimed.id, None)
            .expect("deliver");
        let accepted = store
            .queue_operator_message(predecessor.id, "accepted before", "remote-v2:a")
            .expect("queue accepted");

        let mut successor = make_test_session();
        successor.status = SessionStatus::Running;
        successor.continued_from = Some(predecessor.id);
        store.insert_session(&successor).expect("successor");
        let mut stranger = make_test_session();
        stranger.status = SessionStatus::Running;
        store.insert_session(&stranger).expect("stranger");
        store
            .queue_operator_message(stranger.id, "someone else's", "remote-v2:s")
            .expect("queue stranger");

        let states = store
            .recent_operator_message_states(successor.id, 10)
            .expect("successor states");
        let by_id = |id: Uuid| {
            states
                .iter()
                .find(|state| state.message_id == id)
                .map(|state| state.state.clone())
        };
        assert_eq!(states.len(), 2);
        assert_eq!(by_id(delivered.id).as_deref(), Some("delivered"));
        assert_eq!(by_id(accepted.id).as_deref(), Some("queued"));
        assert_eq!(
            store
                .recent_operator_message_states(predecessor.id, 10)
                .expect("predecessor states")
                .len(),
            2,
            "the predecessor's own window is unchanged"
        );
    }

    /// #7970: a session skipped for one pass does not hide the next oldest session.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn excluded_session_does_not_hide_the_next_queued_session_7970() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut held = make_test_session();
        held.status = SessionStatus::Completed;
        store.insert_session(&held).expect("insert held");
        let mut other = make_test_session();
        other.status = SessionStatus::Completed;
        store.insert_session(&other).expect("insert other");
        store
            .queue_satellite_relay_message(held.id, "relay", Uuid::new_v4())
            .expect("queue relay");
        store
            .queue_operator_message(other.id, "operator", "key-7970")
            .expect("queue operator message");
        assert_eq!(
            store
                .next_terminal_operator_message_session()
                .expect("scan"),
            Some(held.id)
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session_excluding(&[held.id])
                .expect("scan excluding"),
            Some(other.id)
        );
        assert_eq!(
            store
                .next_terminal_operator_message_session_excluding(&[held.id, other.id])
                .expect("scan excluding both"),
            None
        );
    }

    fn ts(offset: chrono::Duration) -> String {
        (Utc::now() + offset).to_rfc3339_opts(SecondsFormat::Nanos, true)
    }

    /// #9391: a fresh message shows when it was written and carries no stale mark.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_fresh_operator_message_renders_with_its_timestamp_and_no_stale_mark_9391() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");
        let queued = store
            .queue_operator_message(session.id, "run the checks", "k-fresh")
            .expect("queue");
        let claimed = store
            .claim_operator_message(session.id)
            .expect("claim")
            .expect("row");
        let delivered = claimed.into_delivered_content();
        assert_eq!(
            delivered,
            format!("[message written {}]\nrun the checks", queued.created_at)
        );
        assert!(!delivered.contains("STALE"));
    }

    /// #9391: a message older than an hour is stale history with its age.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_operator_message_older_than_an_hour_renders_stale_with_created_at_and_age_9391() {
        let mut store = Store::open_in_memory().expect("open store");
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).expect("insert session");
        let created = ts(-chrono::Duration::hours(2));
        let queued = store
            .queue_operator_message(session.id, "old order", "k-old")
            .expect("queue");
        store
            .conn
            .execute(
                "UPDATE operator_messages SET created_at=?1 WHERE id=?2",
                params![created, queued.id.to_string()],
            )
            .expect("age the row");
        store
            .conn
            .execute(
                "UPDATE sessions SET created_at=?1 WHERE id=?2",
                params![ts(-chrono::Duration::hours(3)), session.id.to_string()],
            )
            .expect("older session");
        let claimed = store
            .claim_operator_message(session.id)
            .expect("claim")
            .expect("row");
        let delivered = claimed.into_delivered_content();
        assert!(delivered.starts_with(&format!(
            "[STALE message: written {created}, 2h 0m ago. It is history, not a live instruction"
        )));
        assert!(!delivered.contains("before this session existed"));
        assert!(delivered.ends_with("\nold order"));
    }

    /// #9391: the redirect keeps created_at, so the successor sees the row stale.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_redirected_message_keeps_created_at_and_is_stale_before_the_successor_existed_9391() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "queued before rotation", "k-redirect")
            .expect("queue");
        store
            .conn
            .execute(
                "UPDATE sessions SET created_at=?1 WHERE id=?2",
                params![ts(chrono::Duration::minutes(5)), successor.to_string()],
            )
            .expect("successor created after the message");
        store
            .update_session_status(predecessor, SessionStatus::Archived)
            .expect("archive predecessor");
        store
            .redirect_rotated_operator_messages()
            .expect("redirect");
        let claimed = store
            .claim_operator_message(successor)
            .expect("claim")
            .expect("redirected row");
        assert_eq!(claimed.created_at, queued.created_at);
        let delivered = claimed.into_delivered_content();
        assert!(delivered.starts_with(&format!("[STALE message: written {}, ", queued.created_at)));
        assert!(delivered.contains(" ago, before this session existed."));
        assert!(delivered.ends_with("\nqueued before rotation"));
    }

    fn archive_predecessor_of(store: &mut Store, predecessor: Uuid) {
        store
            .update_session_status(predecessor, SessionStatus::Archived)
            .expect("archive predecessor");
    }

    fn publish_rotation(store: &Store, predecessor: Uuid, successor: Uuid) {
        store
            .insert_rotation_event(
                predecessor,
                "rotation-9439",
                "completed",
                "completed",
                Some(&serde_json::json!({ "successor_id": successor }).to_string()),
            )
            .expect("publish rotation");
    }

    /// #9439: a redirect keeps the original target and records each rebind; replay is idempotent.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_redirect_to_a_published_tip_keeps_the_original_target_and_its_history_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "before rotation", "k-9439")
            .expect("queue");
        assert_eq!(queued.original_session_id, Some(predecessor));
        assert!(queued.rebinds.is_empty());
        let legacy = Uuid::new_v4();
        let stamp = now();
        store
            .conn
            .execute(
                "INSERT INTO operator_messages(id,session_id,idempotency_key,content,original_content,state,created_at,updated_at)
                 VALUES(?1,?2,'legacy-9439','legacy','legacy','queued',?3,?3)",
                params![legacy.to_string(), predecessor.to_string(), stamp],
            )
            .expect("a row written before the original target was recorded");
        archive_predecessor_of(&mut store, predecessor);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 2);
        assert_eq!(
            store.retire_undeliverable_operator_messages().unwrap(),
            0,
            "a redirected row is not retired"
        );
        let rows = store.list_operator_messages(successor).expect("rows");
        assert_eq!(rows.len(), 2);
        let moved = rows.iter().find(|row| row.id == queued.id).unwrap();
        assert_eq!(moved.session_id, successor);
        assert_eq!(moved.original_session_id, Some(predecessor));
        assert_eq!(moved.hold_reason, None);
        assert_eq!(moved.rebinds.len(), 1);
        assert_eq!(moved.rebinds[0].from_session_id, predecessor);
        assert_eq!(moved.rebinds[0].to_session_id, successor);
        assert_eq!(moved.rebinds[0].reason, REBIND_REASON_ROTATION_SUCCESSOR);
        let old = rows.iter().find(|row| row.id == legacy).unwrap();
        assert_eq!(
            old.original_session_id, None,
            "a legacy row never claims the current target as its original"
        );
        assert_eq!(old.rebinds.len(), 1);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        let again = store.list_operator_messages(successor).expect("rows");
        assert!(again.iter().all(|row| row.rebinds.len() == 1));
        let json = serde_json::to_value(moved).unwrap();
        assert_eq!(json["original_session_id"], predecessor.to_string());
        assert_eq!(json["rebinds"][0]["to_session_id"], successor.to_string());
    }

    /// #9439: no tip retires the row as a typed undeliverable state, never as delivered.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_missing_tip_retires_the_message_with_a_typed_reason_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 1);
        let target = chain[0];
        let queued = store
            .queue_operator_message(target, "nobody left", "k-retire")
            .expect("queue");
        archive_predecessor_of(&mut store, target);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 1);
        let rows = store.list_operator_messages(target).expect("rows");
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].state, "undeliverable");
        assert_eq!(
            rows[0].undeliverable_reason.as_deref(),
            Some("target_session_ended_no_successor")
        );
        assert_eq!(rows[0].delivered_at, None);
        assert_eq!(rows[0].original_session_id, Some(target));
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
    }

    /// #9439: an unpublished successor keeps the row queued with a typed reason until it publishes.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_pending_successor_holds_the_message_until_published_or_failed_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        store
            .insert_rotation_event(
                predecessor,
                "rotation-9439",
                "reserved",
                "successor_reserved",
                Some(&serde_json::json!({ "successor_id": successor }).to_string()),
            )
            .expect("reserve successor");
        let queued = store
            .queue_operator_message(predecessor, "wait for it", "k-pending")
            .expect("queue");
        archive_predecessor_of(&mut store, predecessor);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
        let held = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(held[0].state, "queued");
        assert_eq!(held[0].hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));

        publish_rotation(&store, predecessor, successor);
        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 1);
        let moved = store.list_operator_messages(successor).expect("rows");
        assert_eq!(moved[0].id, queued.id);
        assert_eq!(moved[0].hold_reason, None);
        assert_eq!(moved[0].rebinds.len(), 1);

        let other = rotation_chain(&mut store, 2);
        let message = store
            .queue_operator_message(other[0], "abandoned", "k-failed")
            .expect("queue");
        store
            .insert_rotation_event(
                other[0],
                "rotation-9439-b",
                "reserved",
                "successor_reserved",
                Some(&serde_json::json!({ "successor_id": other[1] }).to_string()),
            )
            .expect("reserve");
        archive_predecessor_of(&mut store, other[0]);
        store.redirect_rotated_operator_messages().unwrap();
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
        store
            .update_session_status(other[1], SessionStatus::Failed)
            .expect("successor fails");
        store.redirect_rotated_operator_messages().unwrap();
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 1);
        let rows = store.list_operator_messages(other[0]).expect("rows");
        assert_eq!(rows[0].id, message.id);
        assert_eq!(rows[0].state, "undeliverable");
        assert_eq!(
            rows[0].undeliverable_reason.as_deref(),
            Some("target_session_ended_no_successor")
        );
    }

    fn insert_reservation(store: &Store, predecessor: Uuid, candidate: Uuid, state: &str) {
        let stamp = now();
        let digest = format!("sha256:{}", "c".repeat(64));
        store
            .conn
            .execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO agent_successor_reservations
                   (reservation_id,predecessor_session_id,epic_id,candidate_session_id,caller_key_digest,
                    request_json,request_fingerprint,candidate_kind,inherited_launch_json,
                    expected_lead_session_id,expected_lead_generation,state,state_version,reserved_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,'{}',?5,'Task','{}',?2,1,?6,1,?7,?7)",
                params![
                    Uuid::new_v4().to_string(),
                    predecessor.to_string(),
                    Uuid::new_v4().to_string(),
                    candidate.to_string(),
                    digest,
                    state,
                    stamp
                ],
            )
            .unwrap();
        store
            .conn
            .execute_batch("PRAGMA ignore_check_constraints=OFF; PRAGMA foreign_keys=ON;")
            .unwrap();
    }

    /// #9439: a failed reservation is not a pending successor, even when its candidate was archived.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_failed_reservation_never_holds_the_message_pending_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, candidate) = (chain[0], chain[1]);
        insert_reservation(&store, predecessor, candidate, "failed");
        store
            .update_session_status(candidate, SessionStatus::Archived)
            .expect("archive the failed candidate");
        let queued = store
            .queue_operator_message(predecessor, "baton failed", "k-failed-reservation")
            .expect("queue");
        archive_predecessor_of(&mut store, predecessor);

        for _ in 0..2 {
            assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
            store.retire_undeliverable_operator_messages().unwrap();
        }
        let rows = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].state, "undeliverable");
        assert_eq!(
            rows[0].undeliverable_reason.as_deref(),
            Some("target_session_ended_no_successor")
        );
        assert_eq!(rows[0].hold_reason, None);
    }

    /// #9439: a restored predecessor drops its pending hold and dispatches normally.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn restoring_a_held_predecessor_clears_the_hold_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        insert_reservation(&store, predecessor, successor, "reserved");
        let queued = store
            .queue_operator_message(predecessor, "wait", "k-restore")
            .expect("queue");
        archive_predecessor_of(&mut store, predecessor);
        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        let held = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(held[0].hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));

        store
            .update_session_status(predecessor, SessionStatus::Completed)
            .expect("restore predecessor");
        store.redirect_rotated_operator_messages().unwrap();
        let rows = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].state, "queued");
        assert_eq!(rows[0].hold_reason, None);
    }

    /// #9439: mail moved to an archived tip whose own successor is pending waits there and follows it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn mail_waits_at_an_archived_tip_with_a_pending_successor_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 3);
        let (first, second, third) = (chain[0], chain[1], chain[2]);
        publish_rotation(&store, first, second);
        store
            .insert_rotation_event(
                second,
                "rotation-9439-b",
                "reserved",
                "successor_reserved",
                Some(&serde_json::json!({ "successor_id": third }).to_string()),
            )
            .expect("reserve the second hop");
        let queued = store
            .queue_operator_message(first, "two rotations", "k-two-hops")
            .expect("queue");
        archive_predecessor_of(&mut store, second);
        archive_predecessor_of(&mut store, first);

        for expected in [1, 0] {
            assert_eq!(
                store.redirect_rotated_operator_messages().unwrap(),
                expected
            );
            assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
        }
        let held = store.list_operator_messages(second).expect("rows");
        assert_eq!(held[0].id, queued.id);
        assert_eq!(held[0].state, "queued");
        assert_eq!(held[0].hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
        assert_eq!(held[0].rebinds.len(), 1);

        publish_rotation(&store, second, third);
        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 1);
        let moved = store.list_operator_messages(third).expect("rows");
        assert_eq!(moved[0].id, queued.id);
        assert_eq!(moved[0].hold_reason, None);
        assert_eq!(moved[0].original_session_id, Some(first));
        assert_eq!(moved[0].rebinds.len(), 2);
        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
    }

    /// #9439: a key the tip already holds is never skipped silently: the row retires with that reason.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_key_conflict_on_the_tip_retires_the_message_with_its_reason_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(predecessor, "from before", "k-conflict")
            .expect("queue");
        let stamp = now();
        store
            .conn
            .execute(
                "INSERT INTO operator_messages(id,session_id,idempotency_key,content,original_content,state,created_at,updated_at,original_session_id)
                 VALUES(?1,?2,'k-conflict','on the tip','on the tip','queued',?3,?3,?2)",
                params![Uuid::new_v4().to_string(), successor.to_string(), stamp],
            )
            .expect("the tip already holds the key");
        archive_predecessor_of(&mut store, predecessor);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 1);
        let rows = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].state, "undeliverable");
        assert_eq!(
            rows[0].undeliverable_reason.as_deref(),
            Some(HOLD_KEY_CONFLICT)
        );
        assert_eq!(
            store.list_operator_messages(successor).expect("rows").len(),
            1
        );
    }

    /// #9439: a corrupt lineage keeps the row queued with a typed reason.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unresolved_lineage_keeps_the_message_queued_with_a_typed_reason_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (first, second) = (chain[0], chain[1]);
        let queued = store
            .queue_operator_message(first, "lost in a loop", "k-cycle")
            .expect("queue");
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?1 WHERE id=?2",
                params![second.to_string(), first.to_string()],
            )
            .expect("close the cycle");
        publish_rotation(&store, first, second);
        publish_rotation(&store, second, first);
        archive_predecessor_of(&mut store, first);

        assert_eq!(store.redirect_rotated_operator_messages().unwrap(), 0);
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
        let rows = store.list_operator_messages(first).expect("rows");
        assert_eq!(rows[0].id, queued.id);
        assert_eq!(rows[0].state, "queued");
        assert_eq!(
            rows[0].hold_reason.as_deref(),
            Some(HOLD_LINEAGE_UNRESOLVED)
        );
    }

    /// #9439: a rewound store replays the migration; a legacy row keeps its content and backfills its history as unknown, and a second replay changes nothing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn replaying_the_rebind_migration_backfills_unknown_and_is_idempotent_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 1);
        let queued = store
            .queue_operator_message(chain[0], "from before the migration", "k-replay")
            .expect("queue");
        crate::store::tests::rewind_store_to_schema_version(&store.conn, 237);
        let prior_catalog = crate::store::catalog_sql_by_name(&store.conn);
        store.init_schema().expect("replay");
        crate::store::assert_catalog_preserved_across_replay(&prior_catalog, &store.conn, 237);
        let replayed = store.list_operator_messages(chain[0]).unwrap().remove(0);
        assert_eq!(replayed.id, queued.id);
        assert_eq!(replayed.content, "from before the migration");
        assert_eq!(replayed.state, "queued");
        assert_eq!(replayed.original_session_id, None);
        assert_eq!(replayed.hold_reason, None);
        assert_eq!(replayed.hold_since, None);
        assert!(replayed.rebinds.is_empty());
        store.init_schema().expect("second replay");
        let again = store.list_operator_messages(chain[0]).unwrap().remove(0);
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&replayed).unwrap()
        );
    }

    fn reserve_in_rotation(store: &Store, predecessor: Uuid, rotation: &str, successor: Uuid) {
        store
            .insert_rotation_event(
                predecessor,
                rotation,
                "reserved",
                "successor_reserved",
                Some(&serde_json::json!({ "successor_id": successor }).to_string()),
            )
            .expect("reserve successor");
    }

    fn queue_and_archive(store: &mut Store, predecessor: Uuid, key: &str) -> OperatorMessage {
        let queued = store
            .queue_operator_message(predecessor, "wait", key)
            .expect("queue");
        archive_predecessor_of(store, predecessor);
        queued
    }

    fn assert_retired_no_successor(store: &mut Store, predecessor: Uuid, id: Uuid) {
        store.redirect_rotated_operator_messages().unwrap();
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 1);
        let rows = store.list_operator_messages(predecessor).expect("rows");
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].state, "undeliverable");
        assert_eq!(
            rows[0].undeliverable_reason.as_deref(),
            Some("target_session_ended_no_successor")
        );
        assert_eq!(rows[0].hold_reason, None);
        assert_eq!(rows[0].hold_since, None);
        assert_eq!(rows[0].delivered_at, None);
    }

    /// #9439 I1: an Archived or Deleted candidate is no pending successor, so the mail retires.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_archived_or_deleted_candidate_never_holds_the_message_pending_9439() {
        for ended in [SessionStatus::Archived, SessionStatus::Deleted] {
            let mut store = Store::open_in_memory().expect("open store");
            let chain = rotation_chain(&mut store, 2);
            let (predecessor, candidate) = (chain[0], chain[1]);
            reserve_in_rotation(&store, predecessor, "rotation-9439", candidate);
            let queued = queue_and_archive(&mut store, predecessor, "k-ended");
            store.redirect_rotated_operator_messages().unwrap();
            assert_eq!(
                store.list_operator_messages(predecessor).unwrap()[0]
                    .hold_reason
                    .as_deref(),
                Some(HOLD_SUCCESSOR_PENDING),
                "a live candidate holds"
            );
            store.update_session_status(candidate, ended).unwrap();
            assert_retired_no_successor(&mut store, predecessor, queued.id);
        }
    }

    /// #9439 I1: a reservation row whose candidate was archived or deleted retires the mail too.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_ended_reservation_candidate_never_holds_the_message_pending_9439() {
        for ended in [SessionStatus::Archived, SessionStatus::Deleted] {
            let mut store = Store::open_in_memory().expect("open store");
            let chain = rotation_chain(&mut store, 2);
            let (predecessor, candidate) = (chain[0], chain[1]);
            insert_reservation(&store, predecessor, candidate, "launching");
            let queued = queue_and_archive(&mut store, predecessor, "k-ended-reservation");
            store.redirect_rotated_operator_messages().unwrap();
            assert_eq!(
                store.list_operator_messages(predecessor).unwrap()[0]
                    .hold_reason
                    .as_deref(),
                Some(HOLD_SUCCESSOR_PENDING)
            );
            store.update_session_status(candidate, ended).unwrap();
            assert_retired_no_successor(&mut store, predecessor, queued.id);
        }
    }

    /// #9439 I1: a rotation with a terminal event holds no mail for its reserved successor.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_closed_rotation_never_holds_the_message_pending_9439() {
        let terminals = [
            ("refused", "refused:reserve_failed"),
            ("refused", "aborted_empty_session"),
            ("refused", "suppressed_final_handoff"),
            ("depth_limit_hit", "entered"),
        ];
        for (phase, event_type) in terminals {
            let mut store = Store::open_in_memory().expect("open store");
            let chain = rotation_chain(&mut store, 2);
            let (predecessor, candidate) = (chain[0], chain[1]);
            reserve_in_rotation(&store, predecessor, "rotation-9439", candidate);
            let queued = queue_and_archive(&mut store, predecessor, "k-closed");
            store.redirect_rotated_operator_messages().unwrap();
            assert_eq!(
                store.list_operator_messages(predecessor).unwrap()[0]
                    .hold_reason
                    .as_deref(),
                Some(HOLD_SUCCESSOR_PENDING),
                "{event_type}: open rotation holds"
            );
            store
                .insert_rotation_event(predecessor, "rotation-9439", phase, event_type, None)
                .expect("close rotation");
            assert_retired_no_successor(&mut store, predecessor, queued.id);
        }
    }

    /// #9439 I1: a closed rotation does not mask a later live rotation of the same candidate, nor another rotation's terminal event.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn only_the_rotation_that_reserved_the_candidate_closes_the_hold_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, candidate) = (chain[0], chain[1]);
        reserve_in_rotation(&store, predecessor, "rotation-old", candidate);
        store
            .insert_rotation_event(predecessor, "rotation-old", "refused", "refused:x", None)
            .unwrap();
        reserve_in_rotation(&store, predecessor, "rotation-new", candidate);
        store
            .insert_rotation_event(predecessor, "rotation-other", "refused", "refused:y", None)
            .unwrap();
        queue_and_archive(&mut store, predecessor, "k-live-rotation");
        store.redirect_rotated_operator_messages().unwrap();
        let rows = store.list_operator_messages(predecessor).unwrap();
        assert_eq!(rows[0].state, "queued");
        assert_eq!(rows[0].hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
        assert_eq!(store.retire_undeliverable_operator_messages().unwrap(), 0);
    }

    /// #9439: the hold time is set with the hold, preserved on replay, cleared with it.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn hold_since_is_set_with_the_hold_kept_on_replay_and_cleared_with_it_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        insert_reservation(&store, predecessor, successor, "reserved");
        let fresh = store
            .queue_operator_message(predecessor, "wait", "k-since")
            .expect("queue");
        assert_eq!(fresh.hold_since, None);
        archive_predecessor_of(&mut store, predecessor);

        store.redirect_rotated_operator_messages().unwrap();
        let held = store.list_operator_messages(predecessor).unwrap().remove(0);
        assert_eq!(held.hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
        let since = held.hold_since.clone().expect("hold time recorded");
        assert!(since.parse::<chrono::DateTime<Utc>>().is_ok());

        store.redirect_rotated_operator_messages().unwrap();
        let replay = store.list_operator_messages(predecessor).unwrap().remove(0);
        assert_eq!(replay.hold_since.as_deref(), Some(since.as_str()));
        let json = serde_json::to_value(&replay).unwrap();
        assert_eq!(json["hold_since"], since);

        store
            .update_session_status(predecessor, SessionStatus::Completed)
            .unwrap();
        store.redirect_rotated_operator_messages().unwrap();
        let released = store.list_operator_messages(predecessor).unwrap().remove(0);
        assert_eq!(released.hold_reason, None);
        assert_eq!(released.hold_since, None);
    }

    /// #9439 I3: leaving `queued` (withdraw, claim) clears the hold reason and its time.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn withdrawing_or_claiming_a_held_message_clears_the_hold_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 2);
        let (predecessor, successor) = (chain[0], chain[1]);
        insert_reservation(&store, predecessor, successor, "reserved");
        let withdrawn = store
            .queue_operator_message(predecessor, "withdraw me", "k-withdraw")
            .expect("queue");
        let claimed = store
            .queue_operator_message(predecessor, "claim me", "k-claim")
            .expect("queue");
        archive_predecessor_of(&mut store, predecessor);
        store.redirect_rotated_operator_messages().unwrap();
        for row in store.list_operator_messages(predecessor).unwrap() {
            assert_eq!(row.hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
            assert!(row.hold_since.is_some());
        }

        let row = store.withdraw_operator_message(withdrawn.id).unwrap();
        assert_eq!(row.state, "withdrawn");
        assert_eq!((row.hold_reason, row.hold_since), (None, None));

        let row = store
            .claim_operator_message(predecessor)
            .unwrap()
            .expect("the held row is claimed");
        assert_eq!(row.id, claimed.id);
        assert_eq!(row.state, "dispatching");
        assert_eq!((row.hold_reason, row.hold_since), (None, None));
    }

    /// #9439 P5: a queued row carries a hold reason, but an undeliverable row still requires its reason.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_undeliverable_row_without_a_reason_is_refused_and_the_queued_row_is_kept_9439() {
        let mut store = Store::open_in_memory().expect("open store");
        let chain = rotation_chain(&mut store, 1);
        let queued = store
            .queue_operator_message(chain[0], "keep me", "k-check")
            .expect("queue");
        store
            .conn
            .execute(
                "UPDATE operator_messages SET hold_reason='redirect_successor_pending',hold_since=?1 WHERE id=?2",
                params![now(), queued.id.to_string()],
            )
            .expect("a queued row may carry a hold reason");
        let held = store.list_operator_messages(chain[0]).unwrap().remove(0);
        assert_eq!(held.hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
        assert!(held.hold_since.is_some());

        let refused = store.conn.execute(
            "UPDATE operator_messages SET state='undeliverable',undeliverable_reason=NULL WHERE id=?1",
            [queued.id.to_string()],
        );
        assert!(
            refused.is_err(),
            "the V224 CHECK refuses a reasonless retirement"
        );
        let kept = store.list_operator_messages(chain[0]).unwrap().remove(0);
        assert_eq!(kept.state, "queued");
        assert_eq!(kept.hold_reason.as_deref(), Some(HOLD_SUCCESSOR_PENDING));
        assert_eq!(kept.undeliverable_reason, None);

        let bad_stamp = store.conn.execute(
            "UPDATE operator_messages SET hold_since='yesterday' WHERE id=?1",
            [queued.id.to_string()],
        );
        assert!(
            bad_stamp.is_err(),
            "hold_since must be a canonical timestamp"
        );
    }

    /// #9391: the header is a pure function of the stamps and the clock.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn delivery_header_marks_only_old_or_pre_receiver_messages_9391() {
        let now = Utc::now();
        let stamp =
            |offset: chrono::Duration| (now + offset).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let recent = stamp(-chrono::Duration::minutes(59));
        assert_eq!(
            delivery_header(&recent, None, now),
            format!("[message written {recent}]")
        );
        let old = stamp(-chrono::Duration::days(9) - chrono::Duration::hours(4));
        assert!(delivery_header(&old, None, now).contains("9d 4h ago."));
        let receiver = stamp(-chrono::Duration::minutes(10));
        assert!(
            delivery_header(&recent, Some(&receiver), now).contains("before this session existed")
        );
        assert!(
            !delivery_header(&recent, Some(&stamp(-chrono::Duration::hours(1))), now)
                .contains("STALE")
        );
    }

    /// #9522 W3: pre-spawn requeue returns `effect_possible` to `queued` with a
    /// hold reason; dismissing an `uncertain` row unblocks later queued rows;
    /// permanent undeliverability retires the row with its typed reason.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn operator_message_pre_spawn_requeue_uncertain_dismiss_and_undeliverable_9522() {
        let mut store = Store::open_in_memory().unwrap();
        let mut session = make_test_session();
        session.status = SessionStatus::Completed;
        let sid = session.id;
        store.insert_session(&session).unwrap();

        let m1 = store.queue_operator_message(sid, "first", "k1").unwrap();
        let m2 = store.queue_operator_message(sid, "second", "k2").unwrap();
        let claimed = store.claim_operator_message(sid).unwrap().unwrap();
        assert_eq!(claimed.id, m1.id);
        store.mark_operator_message_effect_possible(m1.id).unwrap();

        // Pre-spawn refusal: returns to queued (not uncertain) with hold_reason.
        store
            .requeue_operator_message_pre_spawn(m1.id, Some("worker_fs_isolation_unsupported"))
            .unwrap();
        let rows = store.list_operator_messages(sid).unwrap();
        assert_eq!(rows[0].state, "queued");
        assert_eq!(
            rows[0].hold_reason.as_deref(),
            Some("worker_fs_isolation_unsupported")
        );

        // Re-claim succeeds on the next attempt and clears hold_reason.
        let reclaimed = store.claim_operator_message(sid).unwrap().unwrap();
        assert_eq!(reclaimed.id, m1.id);
        assert_eq!(reclaimed.hold_reason, None);
        store.mark_operator_message_effect_possible(m1.id).unwrap();
        store.settle_operator_message(m1.id, false).unwrap();
        assert!(
            store.claim_operator_message(sid).unwrap().is_none(),
            "uncertain m1 holds m2 until dismissed"
        );

        // Dismissing uncertain m1 unblocks m2.
        let dismissed = store.dismiss_uncertain_operator_message(m1.id).unwrap();
        assert_eq!(dismissed.state, "withdrawn");
        let next = store.claim_operator_message(sid).unwrap().unwrap();
        assert_eq!(next.id, m2.id);

        // Permanent undeliverability retires m2 cleanly.
        store
            .mark_operator_message_undeliverable(m2.id, "continue_without_provider_session")
            .unwrap();
        let rows = store.list_operator_messages(sid).unwrap();
        assert_eq!(rows[1].state, "undeliverable");
        assert_eq!(
            rows[1].undeliverable_reason.as_deref(),
            Some("continue_without_provider_session")
        );
    }
}
