//! Transparent cold reads (#2384, slice S2; plan §4.1, §4.2).
//!
//! A cold session keeps a live tail in `conversation_events` and its bulky rows in
//! an archive chunk. [`Store::merge_cold_events`] is the one place that puts them
//! back together: every transcript reader (`load_events_since`,
//! `read_session_events_page`, the program-gate window) goes through it, so no
//! reader re-implements the merge. A hot session costs one primary-key lookup on
//! `cold_archive_sessions`.
//!
//! A chunk that cannot be read is a typed error ([`unavailable_error`]), never a
//! shorter transcript: the tail alone is not the transcript.
//!
//! #889: every decoded archived row passes through `restore::redacted_event_row`
//! before it becomes an event, so a chunk archived before #884 reads back with
//! no AWS-shaped credential value (the chunk itself is left as written; the
//! one-off scrub of stored rows is overflow #806). Reads apply no storage cap.

use super::candidates::EVENT_COLUMNS;
use super::restore::redacted_event_row;
use super::writer::EVENTS_TABLE_NAME;
use super::{ColdError, ColdResult};
use crate::error::{DaemonError, Result};
use crate::store::Store;
use rsi_common::types::{ConversationEvent, EventType};
pub(super) use rsid_store_archive::store::cold_archive::cache::cache_forget;
use rsid_store_archive::store::cold_archive::cache::{
    EVENT_CACHE_BUDGET, cache_insert, cache_lookup,
};
use rsid_store_archive::store::cold_archive::chunks::{
    ChunkSpec, read_events_chunk_bounded, stream_decoded_chunk,
};
pub use rsid_store_archive::store::cold_archive::chunks::{ColdRef, OVER_BOUND_CODE};
pub(super) use rsid_store_archive::store::cold_archive::chunks::{
    read_events_chunk, read_provenance_chunk,
};
use rusqlite::OptionalExtension;
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

/// The typed code of a cold session whose archive cannot be read.
pub const UNAVAILABLE_CODE: &str = "cold_archive_unavailable";

/// #86 (hub #3322 finding 3): the most bytes one archived session may hold
/// (its index row's raw and compressed size, and its events chunk's raw size
/// in the archive's own record) for the paste reference scan to decode it,
/// checked before anything is decompressed. The transcript cache's budget: no
/// more than a transcript read may already hold. A larger archive is streamed
/// a piece and a row at a time (#178); a single row over it, or a record over
/// it under an index row within it, fails the scan closed ([`OVER_BOUND_CODE`]).
pub const PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES: i64 = EVENT_CACHE_BUDGET as i64;

/// The bound the paste reference scan applies: an archived session over it is
/// streamed (#178). [`PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES`], or a test's
/// override on the current thread.
#[must_use]
pub fn paste_reference_archive_bound() -> i64 {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(bound) = PASTE_BOUND_OVERRIDE.with(std::cell::Cell::get) {
        return bound;
    }
    PASTE_REFERENCE_ARCHIVE_MAX_RAW_BYTES
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static PASTE_BOUND_OVERRIDE: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// #178 (tests only): lowers [`paste_reference_archive_bound`] on this thread
/// until the guard drops, so a test archive of a few KiB is "over the bound".
#[cfg(any(test, feature = "test-seam"))]
#[must_use]
pub fn override_paste_reference_archive_bound_for_test(bound: i64) -> PasteBoundOverride {
    PasteBoundOverride(PASTE_BOUND_OVERRIDE.with(|cell| cell.replace(Some(bound))))
}

/// Restores the previous bound when dropped.
#[cfg(any(test, feature = "test-seam"))]
pub struct PasteBoundOverride(Option<i64>);

#[cfg(any(test, feature = "test-seam"))]
impl Drop for PasteBoundOverride {
    fn drop(&mut self) {
        PASTE_BOUND_OVERRIDE.with(|cell| cell.set(self.0));
    }
}

/// `cold_archive_unavailable{file, code}`: the typed refusal of a cold read whose
/// archive file or chunk is missing, unreadable or fails its checksum. It names
/// the file and the stable reason; the transcript is never served short.
#[must_use]
pub fn unavailable_error(file: &str, error: &ColdError) -> DaemonError {
    tracing::warn!(
        file,
        reason = error.code,
        detail = %error.detail,
        "cold archive unavailable on read"
    );
    // A reader may sit inside a caller's transaction: the notice is raised later
    // by the cold-archive loop (plan §6.4).
    super::notices::queue_notice(
        super::notices::UNAVAILABLE_NOTICE,
        &format!("{file}: {}: {}", error.code, error.detail),
    );
    DaemonError::StructuredRpc {
        rpc_code: -32603,
        message: format!("{UNAVAILABLE_CODE}: {} ({file})", error.code),
        data: serde_json::json!({
            "code": UNAVAILABLE_CODE,
            "file": file,
            "reason": error.code,
            "detail": error.detail,
        }),
    }
}

/// True when `error` is the typed [`unavailable_error`].
#[must_use]
pub fn is_unavailable_error(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::StructuredRpc { data, .. }
            if data.get("code").and_then(serde_json::Value::as_str) == Some(UNAVAILABLE_CODE)
    )
}

/// Where a session's rows are (`GetColdSessionStorage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColdSessionStorage {
    /// `live` (never moved, or only staged), `cold` (rows moved to the archive)
    /// or `restored` (moved once and restored).
    pub tier: &'static str,
    pub generation: Option<i64>,
    pub archived_at: Option<String>,
    pub restored_at: Option<String>,
    pub file: Option<String>,
    pub archived_events: i64,
    pub raw_bytes: i64,
    pub compressed_bytes: i64,
}

impl Store {
    /// The cold reference of a session whose rows are in the archive
    /// (`state = 'cold'`); `None` for a hot session.
    pub fn cold_ref(&self, session_id: &str) -> ColdResult<Option<ColdRef>> {
        Ok(self
            .conn
            .query_row(
                "SELECT s.session_id, s.generation, s.file_id, f.path, s.events_chunk_id,
                        s.provenance_chunk_id, s.events_sha256, s.provenance_sha256,
                        s.archived_event_count, s.archived_provenance_count,
                        s.archived_content_len, s.raw_bytes, s.compressed_bytes
                 FROM cold_archive_sessions s
                 JOIN cold_archive_files f ON f.file_id = s.file_id
                 WHERE s.session_id = ?1 AND s.state = 'cold'",
                [session_id],
                cold_ref_of,
            )
            .optional()?)
    }

    /// #86 (paste image retention): the archived rows of the next session
    /// after the `cold_archive_sessions` rowid `after` whose rows are in the
    /// archive or moving to or from it (`deleting`, `cold`, `restoring`), each
    /// passed to `visit`. The chunk is decoded and verified like a transcript
    /// read but not cached (a scan of every session would evict the
    /// transcripts). Returns that session's rowid, or `None` when no such
    /// session is left. An archive that cannot be read is
    /// [`unavailable_error`], never a shorter scan.
    ///
    /// #178: a session whose index row records more than `max_raw_bytes` (raw
    /// or compressed) is not read here: the reply carries a
    /// [`ColdArchiveStream`] the caller runs after it released the store, so
    /// the unbounded read never holds the store lock. The stream reads the
    /// payload a piece at a time and holds one row at once, so the scan still
    /// covers it with bounded memory; a single row holding more than
    /// `max_raw_bytes` is an [`OVER_BOUND_CODE`] error naming the session. A
    /// streamed row is visited before the stream's digest is checked, so a
    /// caller discards what it collected on any error (the paste pass does:
    /// an error removes nothing). Because the stream runs unlocked, a move or
    /// restore can race it; the caller's cold-fingerprint fence (before and
    /// after the walk, and again under the lock before any removal) rejects
    /// such a scan.
    ///
    /// When the index row is within the bound but the chunk record's raw size
    /// or stored payload length is over it, the index and the archive disagree:
    /// that is an [`OVER_BOUND_CODE`] error naming the session, raised before
    /// the chunk's payload is read (hub #3322, hub #3332).
    pub(crate) fn cold_reference_scan_session(
        &self,
        after: i64,
        max_raw_bytes: i64,
        visit: &mut dyn FnMut(&ConversationEvent),
    ) -> Result<Option<(i64, Option<ColdArchiveStream>)>> {
        let next = self
            .conn
            .query_row(
                "SELECT s.session_id, s.generation, s.file_id, f.path, s.events_chunk_id,
                        s.provenance_chunk_id, s.events_sha256, s.provenance_sha256,
                        s.archived_event_count, s.archived_provenance_count,
                        s.archived_content_len, s.raw_bytes, s.compressed_bytes, s.rowid
                 FROM cold_archive_sessions s
                 JOIN cold_archive_files f ON f.file_id = s.file_id
                 WHERE s.rowid > ?1 AND s.state IN ('deleting','cold','restoring')
                 ORDER BY s.rowid LIMIT 1",
                [after],
                |row| Ok((cold_ref_of(row)?, row.get::<_, i64>(13)?)),
            )
            .optional()?;
        let Some((cold, rowid)) = next else {
            return Ok(None);
        };
        if cold.raw_bytes > max_raw_bytes || cold.compressed_bytes > max_raw_bytes {
            return Ok(Some((
                rowid,
                Some(ColdArchiveStream {
                    cold,
                    max_row_bytes: max_raw_bytes,
                }),
            )));
        }
        let events = match cache_lookup(&cold.session_id, &cold.events_sha256) {
            Some(events) => events,
            None => Arc::new(decode_cold_events(&cold, Some(max_raw_bytes))?),
        };
        for event in events.iter() {
            visit(event);
        }
        Ok(Some((rowid, None)))
    }

    /// #86: a value every cold-storage move and restore changes (each state
    /// change writes `updated_at`; a move or a restore also changes how many
    /// sessions are in the archive). A reference scan that sees the same value
    /// before and after its walk saw every row exactly once, live or archived.
    pub fn paste_reference_cold_fingerprint(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) || ':' || TOTAL(generation) || ':'
                    || COALESCE(SUM(state IN ('deleting','cold','restoring')), 0) || ':'
                    || COALESCE(MAX(updated_at), '')
             FROM cold_archive_sessions",
            [],
            |row| row.get(0),
        )?)
    }

    /// Where `session_id`'s rows live, for the operator and the TUI badge.
    pub fn cold_session_storage(&self, session_id: &str) -> ColdResult<ColdSessionStorage> {
        let Some(row) = self.cold_session_row(session_id)? else {
            return Ok(ColdSessionStorage::live());
        };
        let tier = match row.state.as_str() {
            "cold" | "deleting" => "cold",
            "restored" | "restoring" => "restored",
            _ => "live",
        };
        if tier == "live" {
            return Ok(ColdSessionStorage::live());
        }
        let file: Option<String> = self
            .conn
            .query_row(
                "SELECT path FROM cold_archive_files WHERE file_id = ?1",
                [row.file_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(ColdSessionStorage {
            tier,
            generation: Some(row.generation),
            archived_at: row.archived_at,
            restored_at: row.restored_at,
            file,
            archived_events: row.archived_event_count,
            raw_bytes: row.raw_bytes,
            compressed_bytes: row.compressed_bytes,
        })
    }

    /// Puts a cold session's archived rows back into `live` (its tail), in
    /// `(sequence, id)` order, keeping only rows after `since_sequence`. A hot
    /// session returns `live` untouched. An archive that cannot be read is
    /// [`unavailable_error`], never the tail alone.
    ///
    /// The one merge point of every transcript reader (plan §4.1, class
    /// *merge*).
    pub(crate) fn merge_cold_events(
        &self,
        session_id: Uuid,
        since_sequence: Option<i32>,
        mut live: Vec<ConversationEvent>,
    ) -> Result<Vec<ConversationEvent>> {
        let Some(cold) = self.cold_ref(&session_id.to_string())? else {
            return Ok(live);
        };
        let archived = cold_decoded_events(&cold)?;
        // A restore can commit between the caller's live read and this lookup;
        // an id present in both is the same row.
        let live_ids: HashSet<i64> = live.iter().map(|event| event.id).collect();
        live.extend(
            archived
                .iter()
                .filter(|event| {
                    since_sequence.is_none_or(|since| event.sequence > since)
                        && !live_ids.contains(&event.id)
                })
                .cloned(),
        );
        live.sort_by_key(|event| (event.sequence, event.id));
        Ok(live)
    }

    /// One `AgentReadSessionEvents` page of a cold session, equal to what the
    /// same query returned before the move. `None` for a hot session (the caller
    /// runs its SQL page).
    pub(crate) fn cold_events_page(
        &self,
        session_id: Uuid,
        after_sequence: Option<i32>,
        limit: u32,
        event_types: Option<&[EventType]>,
    ) -> Result<Option<(Vec<ConversationEvent>, bool, bool)>> {
        if self.cold_ref(&session_id.to_string())?.is_none() {
            return Ok(None);
        }
        let all = self.load_events_since(session_id, None)?;
        Ok(Some(page_of_merged(
            all,
            after_sequence,
            limit,
            event_types,
        )))
    }

    /// The assistant-role window the program gate reads after `last_user`
    /// (sequence order, at most `limit` rows, each content clipped to
    /// `max_chars` characters and paired with its full byte length), for a cold
    /// session; `None` for a hot one. The same rows the gate's SQL returns for
    /// the unmoved transcript, including `ToolUse` rows (role `Assistant`).
    pub(crate) fn cold_assistant_window(
        &self,
        session_id: Uuid,
        last_user: i64,
        limit: usize,
        max_chars: usize,
    ) -> Result<Option<Vec<(String, usize)>>> {
        if self.cold_ref(&session_id.to_string())?.is_none() {
            return Ok(None);
        }
        let all = self.load_events_since(session_id, None)?;
        Ok(Some(
            all.into_iter()
                .filter(|event| {
                    event.role == Some(rsi_common::types::Role::Assistant)
                        && i64::from(event.sequence) > last_user
                })
                .take(limit)
                .map(|event| {
                    let bytes = event.content.len();
                    let clipped: String = event.content.chars().take(max_chars).collect();
                    (clipped, bytes)
                })
                .collect(),
        ))
    }
}

impl ColdSessionStorage {
    const fn live() -> Self {
        Self {
            tier: "live",
            generation: None,
            archived_at: None,
            restored_at: None,
            file: None,
            archived_events: 0,
            raw_bytes: 0,
            compressed_bytes: 0,
        }
    }
}

/// The `read_session_events_page` result over a merged, ascending transcript:
/// the same paging and probe-row rules as its SQL (forward page after
/// `after_sequence`, else the newest `limit` matching events).
fn page_of_merged(
    all: Vec<ConversationEvent>,
    after_sequence: Option<i32>,
    limit: u32,
    event_types: Option<&[EventType]>,
) -> (Vec<ConversationEvent>, bool, bool) {
    let limit = limit as usize;
    let wanted = |event: &ConversationEvent| match event_types {
        Some(types) if !types.is_empty() => types.contains(&event.event_type),
        _ => true,
    };
    let matching: Vec<ConversationEvent> = all.into_iter().filter(wanted).collect();
    if let Some(after) = after_sequence {
        let has_earlier = matching.iter().any(|event| event.sequence <= after);
        let mut rows: Vec<ConversationEvent> = matching
            .into_iter()
            .filter(|event| event.sequence > after)
            .take(limit + 1)
            .collect();
        let has_more = rows.len() > limit;
        if has_more {
            rows.pop();
        }
        (rows, has_more, has_earlier)
    } else {
        let skip = matching.len().saturating_sub(limit + 1);
        let mut rows: Vec<ConversationEvent> = matching.into_iter().skip(skip).collect();
        let has_earlier = rows.len() > limit;
        if has_earlier {
            rows.remove(0);
        }
        (rows, false, has_earlier)
    }
}

/// A [`ColdRef`] from the first 13 columns of a `cold_archive_sessions` /
/// `cold_archive_files` join, in [`Store::cold_ref`]'s order.
fn cold_ref_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<ColdRef> {
    Ok(ColdRef {
        session_id: row.get(0)?,
        generation: row.get(1)?,
        file_id: row.get(2)?,
        path: PathBuf::from(row.get::<_, String>(3)?),
        events_chunk_id: row.get(4)?,
        provenance_chunk_id: row.get(5)?,
        events_sha256: row.get(6)?,
        provenance_sha256: row.get(7)?,
        archived_event_count: row.get(8)?,
        archived_provenance_count: row.get(9)?,
        archived_content_len: row.get(10)?,
        raw_bytes: row.get(11)?,
        compressed_bytes: row.get(12)?,
    })
}

/// The archived events of a cold session as `ConversationEvent`s, verified
/// against the index row's digest on every decompression. Cached by digest.
fn cold_decoded_events(cold: &ColdRef) -> Result<Arc<Vec<ConversationEvent>>> {
    if let Some(events) = cache_lookup(&cold.session_id, &cold.events_sha256) {
        return Ok(events);
    }
    let events = Arc::new(decode_cold_events(cold, None)?);
    cache_insert(
        &cold.session_id,
        &cold.events_sha256,
        usize::try_from(cold.raw_bytes).unwrap_or(usize::MAX),
        &events,
    );
    Ok(events)
}

/// The archived events of a cold session, decompressed and verified against
/// the index row's digest, without the cache. With `max_raw_bytes`, a chunk
/// whose record is larger is an [`OVER_BOUND_CODE`] error before it is
/// decompressed.
fn decode_cold_events(
    cold: &ColdRef,
    max_raw_bytes: Option<i64>,
) -> Result<Vec<ConversationEvent>> {
    let file = cold.path.to_string_lossy().into_owned();
    let rows = read_events_chunk_bounded(cold, max_raw_bytes).map_err(|error| {
        if error.code == OVER_BOUND_CODE {
            over_bound_error(
                &cold.session_id,
                &format!(
                    "its archived events chunk records over the {}-byte bound of this reader",
                    max_raw_bytes.unwrap_or(-1)
                ),
            )
        } else {
            unavailable_error(&file, &error)
        }
    })?;
    rows.iter()
        .map(|row| Store::event_from_cold_values(&redacted_event_row(row)))
        .collect::<Result<Vec<_>>>()
        .map_err(|error| {
            unavailable_error(
                &file,
                &ColdError::new("cold_archive_verify_decode", error.to_string()),
            )
        })
}

/// #178: the deferred read of an archived session too large to decode at once
/// ([`Store::cold_reference_scan_session`]). It owns the session's cold
/// reference and needs no store: run it with the store released.
#[derive(Debug)]
pub struct ColdArchiveStream {
    cold: ColdRef,
    max_row_bytes: i64,
}

impl ColdArchiveStream {
    /// Streams the session's archived events into `visit`, one row at a time
    /// ([`stream_cold_events`]), verifying length, digest and row count at the
    /// end. Any error means `visit` may have seen rows of an unverified stream.
    pub fn run(self, visit: &mut dyn FnMut(&ConversationEvent)) -> Result<()> {
        stream_cold_events(&self.cold, self.max_row_bytes, visit)
    }
}

/// #178: the archived events of a cold session too large to decode at once,
/// streamed into `visit` one at a time ([`stream_decoded_chunk`]), never
/// cached. A row over `max_row_bytes` is an [`OVER_BOUND_CODE`] error naming
/// the session; any other failure is [`unavailable_error`].
fn stream_cold_events(
    cold: &ColdRef,
    max_row_bytes: i64,
    visit: &mut dyn FnMut(&ConversationEvent),
) -> Result<()> {
    let file = cold.path.to_string_lossy().into_owned();
    let spec = ChunkSpec {
        max_raw_bytes: None,
        chunk_id: cold.events_chunk_id,
        session_id: &cold.session_id,
        generation: cold.generation,
        table: EVENTS_TABLE_NAME,
        sha256: &cold.events_sha256,
        row_count: cold.archived_event_count,
        canonical: &EVENT_COLUMNS,
    };
    stream_decoded_chunk(&cold.path, &spec, max_row_bytes, &mut |row| {
        let event = Store::event_from_cold_values(&redacted_event_row(&row))
            .map_err(|error| ColdError::new("cold_archive_verify_decode", error.to_string()))?;
        visit(&event);
        Ok(())
    })
    .map_err(|error| {
        if error.code == OVER_BOUND_CODE {
            over_bound_error(&cold.session_id, &error.detail)
        } else {
            unavailable_error(&file, &error)
        }
    })
}

/// The error of an archived session over a reader's size bound: it names the
/// session, so the caller's warning does (hub #3322).
fn over_bound_error(session_id: &str, detail: &str) -> DaemonError {
    DaemonError::Store(format!(
        "{OVER_BOUND_CODE}: archived session {session_id}: {detail}"
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::super::MoveOutcome;
    use super::super::tests::Fx;
    use rsi_common::credential_redaction::{
        AWS_ACCESS_KEY_ID_MARKER, AWS_SECRET_ACCESS_KEY_MARKER,
    };
    use rsi_common::types::{ConversationEvent, SessionStatus};
    use rusqlite::params;
    use uuid::Uuid;

    // #889: synthetic placeholders only (AWS's documented example key id and
    // an obviously fake secret), never real credential output.
    const EXAMPLE_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const EXAMPLE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    fn body(key_id: &str, secret: &str) -> String {
        format!("AWS_ACCESS_KEY_ID={key_id}\nAWS_SECRET_ACCESS_KEY={secret}\n")
    }

    /// A cold session whose ToolResult (sequence 4) was archived raw, the way
    /// a writer before #884 stored it.
    fn cold_session_archived_before_884(fx: &Fx) -> Uuid {
        let id = fx.cold_session(SessionStatus::Archived, 45, 1);
        let changed = fx
            .store
            .conn
            .execute(
                "UPDATE conversation_events SET content = ?2
                 WHERE session_id = ?1 AND sequence = 4",
                params![id.to_string(), body(EXAMPLE_KEY_ID, EXAMPLE_SECRET)],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let report = fx.stage(14).unwrap();
        assert!(report.sessions_staged >= 1, "{report:?}");
        match fx.store.cold_move_session_for_test(id).unwrap() {
            MoveOutcome::Moved(_) => {}
            other => panic!("expected the session to move, got {other:?}"),
        }
        id
    }

    fn content_of(events: &[ConversationEvent], id: Uuid, sequence: i32) -> String {
        events
            .iter()
            .find(|event| event.session_id == id && event.sequence == sequence)
            .unwrap()
            .content
            .clone()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn decoded_and_streamed_cold_rows_both_read_back_redacted() {
        // #889 item 3: both decoders of an archived chunk (the cached decode
        // and the bounded stream of a large session) hand out redacted rows.
        let redacted = body(AWS_ACCESS_KEY_ID_MARKER, AWS_SECRET_ACCESS_KEY_MARKER);
        let fx = Fx::new();
        let id = cold_session_archived_before_884(&fx);

        let mut decoded = Vec::new();
        let (_, stream) = fx
            .store
            .cold_reference_scan_session(0, i64::MAX, &mut |event| decoded.push(event.clone()))
            .unwrap()
            .expect("the cold session is scanned");
        assert!(stream.is_none(), "a session within the bound is decoded");
        assert_eq!(content_of(&decoded, id, 4), redacted);

        // A bound just under the session's raw size streams it; every single
        // row still fits under that bound.
        let raw_bytes: i64 = fx
            .store
            .conn
            .query_row(
                "SELECT raw_bytes FROM cold_archive_sessions WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let mut streamed = Vec::new();
        let (_, stream) = fx
            .store
            .cold_reference_scan_session(0, raw_bytes - 1, &mut |_| {})
            .unwrap()
            .expect("the cold session is scanned");
        stream
            .expect("a session over the bound is streamed")
            .run(&mut |event| streamed.push(event.clone()))
            .unwrap();
        assert_eq!(content_of(&streamed, id, 4), redacted);
    }
}
