//! Restore of a cold session (#2384, slice S2; plan §4.3).
//!
//! Restore puts a cold session's archived rows back into `conversation_events`
//! and `conversation_event_provenance` with their original ids, then flips the
//! index row `cold` -> `restored`. It is one store protocol in three steps so a
//! caller can decode the chunks outside the store mutex:
//!
//! 1. [`Store::cold_restore_plan`] (short, under the store): snapshot the
//!    [`ColdRef`] of a `cold` session, or learn it is already hot.
//! 2. [`decode_cold_session`] (no store): read, verify and decode the chunks.
//! 3. [`Store::cold_restore_commit`] (one `IMMEDIATE` transaction): a
//!    compare-and-set fence on the whole [`ColdRef`], then plain `INSERT`s.
//!    A fence that matches nothing is `AlreadyHot` (another caller restored it)
//!    or `Stale` (the row moved to another generation or chunk: re-plan).
//!
//! The session's spawn guard serializes a restore with a resume, an unarchive
//! and the archiver's move. Every entry point takes the guard as proof and never
//! acquires it, so a caller that already holds it cannot self-deadlock.
//! [`Store::restore_cold_session`] runs the three steps with a bounded retry.

use super::reader::{ColdRef, cache_forget, read_events_chunk, read_provenance_chunk};
use super::{ColdError, ColdResult};
use crate::store::Store;
use crate::store::events::{
    CappedBody, StoredContent, metadata_with_truncation, redact_stored_text, stored_event_content,
    stored_json,
};
use crate::store::row_mappers::str_to_event_type;
use crate::store_support::spawn_single_flight::SpawnGuard;
use rsi_common::types::EventType;
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use std::borrow::Cow;
use uuid::Uuid;

/// Attempts before a restore gives up with `cold_restore_contended`.
pub const RESTORE_ATTEMPTS: u32 = 3;
const TOTAL_EVENTS_SQL: &str = "SELECT COUNT(*) FROM conversation_events WHERE session_id = ?1";

/// The result of a restore, as `RestoreColdSession` reports it. Both outcomes
/// are success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReceipt {
    /// `restored` or `already_hot`.
    pub outcome: &'static str,
    pub generation: i64,
    /// Event rows inserted (0 for `already_hot`).
    pub events: i64,
    /// Provenance rows inserted (0 for `already_hot`).
    pub provenance: i64,
}

impl RestoreReceipt {
    /// The receipt of a session whose rows are already live.
    #[must_use]
    pub const fn already_hot(generation: i64) -> Self {
        Self {
            outcome: "already_hot",
            generation,
            events: 0,
            provenance: 0,
        }
    }
}

/// A cold session's rows, decoded and checked against the index row.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedColdSession {
    /// `conversation_events` rows in `EVENT_COLUMNS` order.
    pub events: Vec<Vec<Value>>,
    /// `conversation_event_provenance` rows in `PROVENANCE_COLUMNS` order.
    pub provenance: Vec<Vec<Value>>,
}

/// What a commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColdRestoreCommit {
    /// The rows are live again; the index row is `restored`.
    Restored(RestoreReceipt),
    /// The session was not `cold` any more (another caller restored it): nothing
    /// was inserted.
    AlreadyHot { generation: i64 },
    /// The session is still `cold` but at another generation or chunk than the
    /// decoded one: drop the decode and plan again.
    Stale,
}

/// Reads, verifies and decodes a cold session's chunks (steps 2 of the protocol).
/// Needs no store, so a daemon calls it outside the store mutex.
pub fn decode_cold_session(cold: &ColdRef) -> ColdResult<DecodedColdSession> {
    let events = read_events_chunk(cold)?;
    let provenance = read_provenance_chunk(cold)?;
    Ok(DecodedColdSession { events, provenance })
}

fn require_guard(guard: &SpawnGuard, session_id: Uuid) -> ColdResult<()> {
    if guard.session_id() == session_id {
        Ok(())
    } else {
        Err(ColdError::new(
            "cold_restore_guard_mismatch",
            format!(
                "the spawn guard held is for {}, the restore is for {session_id}",
                guard.session_id()
            ),
        ))
    }
}

fn now_string() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// The compare-and-set fence: the row must still be the one that was decoded.
const FENCE_SQL: &str = "UPDATE cold_archive_sessions
     SET state = 'restoring', updated_at = ?2
     WHERE session_id = ?1 AND state = 'cold' AND generation = ?3 AND file_id = ?4
       AND events_chunk_id = ?5 AND provenance_chunk_id IS ?6
       AND events_sha256 = ?7 AND provenance_sha256 IS ?8";

/// Plain `INSERT`s with the original ids: never `OR IGNORE`, never `REPLACE`. A
/// primary-key collision is a contradiction, not a race.
const INSERT_EVENT_SQL: &str = "INSERT INTO conversation_events
     (id, session_id, sequence, event_type, role, content, tool_name, tool_input,
      created_at, tool_use_id, metadata)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)";
const INSERT_PROVENANCE_SQL: &str = "INSERT INTO conversation_event_provenance
     (conversation_event_id, producer_kind, model_invocation_id, provider_event_type, created_at)
     VALUES (?1, ?2, ?3, ?4, ?5)";

/// #887: the `content` column of a decoded event row (`EVENT_COLUMNS` order).
const CONTENT_COLUMN: usize = 5;
/// #887: the JSON text columns of a decoded event row: `tool_input`, `metadata`.
const JSON_COLUMNS: [usize; 2] = [7, 10];

/// #889: the `event_type` column of a decoded event row.
const EVENT_TYPE_COLUMN: usize = 3;
/// #889: the `metadata` column of a decoded event row.
const METADATA_COLUMN: usize = 10;

/// #887: an archived event row as it may be stored again. A chunk archived
/// before #884 holds the raw text, so a restore passes the content and every
/// string of `tool_input` and `metadata` through the event writer's redactor
/// (`redact_stored_text`, leaf by leaf for JSON via `stored_json`; #7345 adds
/// registry auth values to the AWS shapes and session bearers). It
/// redacts rather than flags because a flag would leave the value readable in
/// the live table by every transcript reader. Borrowed, so byte-identical,
/// when no column matches; the archive chunk itself is left as written.
///
/// #889: a restore is a write path, so a `ToolResult` body goes through the
/// live writer's own content helper (`stored_event_content`): over the
/// operator's #2373 cap it is stored as head + marker + tail, redacted, and
/// the cut is recorded in `metadata` beside the archived keys, exactly as
/// `insert_event_in_transaction` stores the same body. A row archived
/// already capped is within the cap and stays as it was.
///
/// #895 (decision): this is the intended shape, not a regression from the
/// whole rows f1bddf9c restored. A row archived whole (before #2373, or
/// with the cap off) and over the current cap comes back as head + marker +
/// tail; the archive chunk keeps the whole body, so nothing is lost, and the
/// live table stays within the operator's cap after a restore as after any
/// other write. Keeping whole rows and capping on read would need every
/// reader of the live table to cap. A row whose event type does not parse
/// is capped as a `ToolResult` ([`content_column`]).
fn stored_event_row(row: &[Value]) -> Cow<'_, [Value]> {
    event_row(row, true)
}

/// #889: an archived event row as a reader sees it while its session is
/// cold: [`stored_event_row`]'s redaction without the storage cap (reading
/// stores nothing). A chunk archived before #884 thus reads back with no
/// credential value, the same text the restore will store for a row within
/// the cap; the archive chunk itself is left as written.
pub(super) fn redacted_event_row(row: &[Value]) -> Cow<'_, [Value]> {
    event_row(row, false)
}

fn event_row(row: &[Value], capped: bool) -> Cow<'_, [Value]> {
    let mut changed: Option<Vec<Value>> = None;
    for index in JSON_COLUMNS {
        let Some(Value::Text(text)) = row.get(index) else {
            continue;
        };
        let Some(stored) = redacted_json_text(text) else {
            continue;
        };
        changed.get_or_insert_with(|| row.to_vec())[index] = Value::Text(stored);
    }
    let cut = match content_column(row, capped) {
        ContentColumn::Unchanged => None,
        ContentColumn::Redacted(text) => {
            changed.get_or_insert_with(|| row.to_vec())[CONTENT_COLUMN] = Value::Text(text);
            None
        }
        ContentColumn::Capped(body) => Some(body),
    };
    let Some(body) = cut else {
        return changed.map_or(Cow::Borrowed(row), Cow::Owned);
    };
    let mut stored = changed.unwrap_or_else(|| row.to_vec());
    stored[METADATA_COLUMN] = metadata_recording_cut(&stored[METADATA_COLUMN], &body);
    stored[CONTENT_COLUMN] = Value::Text(body.stored.content);
    Cow::Owned(stored)
}

/// What the `content` column of an archived row becomes.
enum ContentColumn {
    /// Nothing matched and nothing was cut: byte-identical.
    Unchanged,
    /// The whole body, redacted.
    Redacted(String),
    /// A `ToolResult` over the cap: head + marker + tail, redacted.
    Capped(CappedBody),
}

/// The content column of `row`: with `capped`, as the live writer stores it
/// (`stored_event_content`, by the row's event type); otherwise redacted whole.
///
/// #895: a row whose event type does not parse (a kind this build does not
/// know, a damaged chunk) is capped as a `ToolResult`, the one type the live
/// writer caps, so a restore never stores an unbounded body; its type column
/// is restored as archived. Refusing it would fail the whole session's
/// restore over one row.
fn content_column(row: &[Value], capped: bool) -> ContentColumn {
    let Some(Value::Text(text)) = row.get(CONTENT_COLUMN) else {
        return ContentColumn::Unchanged;
    };
    if !capped {
        return redacted_content(redact_stored_text(text));
    }
    let event_type = row_event_type(row).unwrap_or(EventType::ToolResult);
    match stored_event_content(event_type, text) {
        StoredContent::Capped(body) => ContentColumn::Capped(body),
        StoredContent::Whole(text) => redacted_content(text),
    }
}

fn redacted_content(text: Cow<'_, str>) -> ContentColumn {
    match text {
        Cow::Borrowed(_) => ContentColumn::Unchanged,
        Cow::Owned(redacted) => ContentColumn::Redacted(redacted),
    }
}

/// The row's event type; `None` when the column is not a known type's text.
fn row_event_type(row: &[Value]) -> Option<EventType> {
    let Some(Value::Text(text)) = row.get(EVENT_TYPE_COLUMN) else {
        return None;
    };
    str_to_event_type(text).ok()
}

/// The (already redacted) metadata column with the cut recorded, as the live
/// writer records it (`metadata_with_truncation`). NULL becomes an object
/// holding only the cut; text that is not JSON stays as it is (the marker in
/// the body still names the cut).
fn metadata_recording_cut(metadata: &Value, body: &CappedBody) -> Value {
    let existing = match metadata {
        Value::Null => None,
        Value::Text(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(value) => Some(value),
            Err(_) => return metadata.clone(),
        },
        _ => return metadata.clone(),
    };
    Value::Text(metadata_with_truncation(existing.as_ref(), body).to_string())
}

/// A JSON column redacted leaf by leaf, as the writer stores it; text that is
/// not JSON is redacted as text. `None` when it holds no credential value.
fn redacted_json_text(text: &str) -> Option<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return owned_text(redact_stored_text(text));
    };
    match stored_json(&value) {
        Cow::Borrowed(_) => None,
        Cow::Owned(redacted) => Some(redacted.to_string()),
    }
}

fn owned_text(text: Cow<'_, str>) -> Option<String> {
    match text {
        Cow::Borrowed(_) => None,
        Cow::Owned(redacted) => Some(redacted),
    }
}

const SETTLE_SQL: &str = "UPDATE cold_archive_sessions
     SET state = 'restored', restored_at = ?2, updated_at = ?2, last_error_code = NULL
     WHERE session_id = ?1 AND state = 'restoring'";

/// Maps an `INSERT` failure: a primary-key or unique collision is the typed
/// `cold_restore_conflict`; anything else is `cold_restore_failed`.
fn insert_error(error: &rusqlite::Error, row: &[Value]) -> ColdError {
    let id = match row.first() {
        Some(Value::Integer(id)) => id.to_string(),
        _ => "?".to_string(),
    };
    if let rusqlite::Error::SqliteFailure(failure, _) = error
        && (failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
            || failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
    {
        return ColdError::new(
            "cold_restore_conflict",
            format!("event id {id} already exists in the live table"),
        );
    }
    ColdError::new(
        "cold_restore_failed",
        format!("restoring a row (id {id}) failed: {error}"),
    )
}

impl Store {
    /// Step 1: the reference of `session_id` if its rows are in the archive.
    /// `None` means the session is already hot. Takes the spawn guard as proof
    /// that the caller serializes with every other resume path.
    pub fn cold_restore_plan(
        &self,
        guard: &SpawnGuard,
        session_id: Uuid,
    ) -> ColdResult<Option<ColdRef>> {
        require_guard(guard, session_id)?;
        self.cold_ref(&session_id.to_string())
    }

    /// The `already_hot` receipt of a session that is not `cold`: its index row's
    /// generation, or 0 when it never had one.
    pub fn cold_already_hot_receipt(&self, session_id: Uuid) -> ColdResult<RestoreReceipt> {
        let generation = self
            .cold_session_row(&session_id.to_string())?
            .map_or(0, |row| row.generation);
        Ok(RestoreReceipt::already_hot(generation))
    }

    /// Step 3: fence on `cold` (the whole reference), insert the decoded rows with
    /// their original ids, and flip the index row to `restored`, in one
    /// `IMMEDIATE` transaction. A failure rolls back and the row stays `cold`.
    pub fn cold_restore_commit(
        &self,
        guard: &SpawnGuard,
        cold: &ColdRef,
        decoded: &DecodedColdSession,
    ) -> ColdResult<ColdRestoreCommit> {
        let session_uuid = Uuid::parse_str(&cold.session_id).map_err(|error| {
            ColdError::new("cold_restore_failed", format!("bad session id: {error}"))
        })?;
        require_guard(guard, session_uuid)?;
        let session_id = cold.session_id.as_str();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now = now_string();
        let fenced = tx.execute(
            FENCE_SQL,
            params![
                session_id,
                now,
                cold.generation,
                cold.file_id,
                cold.events_chunk_id,
                cold.provenance_chunk_id,
                cold.events_sha256,
                cold.provenance_sha256,
            ],
        )?;
        if fenced == 0 {
            let current: Option<(String, i64)> = tx
                .query_row(
                    "SELECT state, generation FROM cold_archive_sessions WHERE session_id = ?1",
                    [session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            drop(tx);
            return Ok(match current {
                Some((state, _)) if state == "cold" => ColdRestoreCommit::Stale,
                Some((_, generation)) => ColdRestoreCommit::AlreadyHot { generation },
                None => ColdRestoreCommit::AlreadyHot {
                    generation: cold.generation,
                },
            });
        }

        let live_before: i64 = tx.query_row(TOTAL_EVENTS_SQL, [session_id], |row| row.get(0))?;
        let mut inserted_events = 0_i64;
        {
            let mut insert = tx.prepare(INSERT_EVENT_SQL)?;
            for row in &decoded.events {
                let row = stored_event_row(row);
                insert
                    .execute(rusqlite::params_from_iter(row.iter()))
                    .map_err(|error| insert_error(&error, &row))?;
                inserted_events += 1;
            }
        }
        let mut inserted_provenance = 0_i64;
        {
            let mut insert = tx.prepare(INSERT_PROVENANCE_SQL)?;
            for row in &decoded.provenance {
                insert
                    .execute(rusqlite::params_from_iter(row.iter()))
                    .map_err(|error| insert_error(&error, row))?;
                inserted_provenance += 1;
            }
        }
        if inserted_events != cold.archived_event_count
            || inserted_provenance != cold.archived_provenance_count
        {
            return Err(ColdError::new(
                "cold_restore_count_mismatch",
                format!(
                    "inserted {inserted_events} events and {inserted_provenance} provenance rows, \
                     the index records {} and {}",
                    cold.archived_event_count, cold.archived_provenance_count
                ),
            ));
        }
        // The logical transcript is unchanged: live rows now equal the live rows
        // before plus the archived ones.
        let live_after: i64 = tx.query_row(TOTAL_EVENTS_SQL, [session_id], |row| row.get(0))?;
        if live_after != live_before + cold.archived_event_count {
            return Err(ColdError::new(
                "cold_restore_count_mismatch",
                format!(
                    "the session holds {live_after} live events after the restore, expected {}",
                    live_before + cold.archived_event_count
                ),
            ));
        }
        let settled = tx.execute(SETTLE_SQL, params![session_id, now_string()])?;
        if settled != 1 {
            return Err(ColdError::new(
                "cold_restore_failed",
                "the index row left the restoring state inside its own transaction",
            ));
        }
        tx.commit()?;
        cache_forget(session_id);
        Ok(ColdRestoreCommit::Restored(RestoreReceipt {
            outcome: "restored",
            generation: cold.generation,
            events: inserted_events,
            provenance: inserted_provenance,
        }))
    }

    /// The whole protocol with the store held throughout: plan, decode, commit,
    /// retrying a `Stale` fence up to [`RESTORE_ATTEMPTS`] times
    /// (`cold_restore_contended` after that). A daemon that must not hold the
    /// store while it decodes runs the three steps itself.
    pub fn restore_cold_session(
        &self,
        guard: &SpawnGuard,
        session_id: Uuid,
    ) -> ColdResult<RestoreReceipt> {
        for _ in 0..RESTORE_ATTEMPTS {
            let Some(cold) = self.cold_restore_plan(guard, session_id)? else {
                return self.cold_already_hot_receipt(session_id);
            };
            let decoded = decode_cold_session(&cold)?;
            match self.cold_restore_commit(guard, &cold, &decoded)? {
                ColdRestoreCommit::Restored(receipt) => return Ok(receipt),
                ColdRestoreCommit::AlreadyHot { generation } => {
                    return Ok(RestoreReceipt::already_hot(generation));
                }
                ColdRestoreCommit::Stale => {}
            }
        }
        Err(ColdError::new(
            "cold_restore_contended",
            format!("{session_id} changed under {RESTORE_ATTEMPTS} restore attempts"),
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::super::tests::Fx;
    use super::super::{MoveOutcome, RestoreReceipt};
    use crate::store_support::spawn_single_flight::try_acquire_spawn_guard;
    use rsi_common::credential_redaction::{
        AWS_ACCESS_KEY_ID_MARKER, AWS_SECRET_ACCESS_KEY_MARKER, AWS_SESSION_TOKEN_MARKER,
    };
    use rsi_common::types::SessionStatus;
    use rusqlite::params;
    use rusqlite::types::Value;
    use serde_json::json;
    use uuid::Uuid;

    // #887: synthetic placeholders only (AWS's documented example key id and
    // obviously fake secret/token values), never real credential output.
    const EXAMPLE_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const EXAMPLE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EXAMPLE_TOKEN: &str = "FwoGZXIvYXdzEXAMPLEtokenEXAMPLE+token/EXAMPLE==";

    const SESSION_ROWS_SQL: &str = "SELECT sequence, id, session_id, event_type, role, content,
            tool_name, tool_input, created_at, tool_use_id, metadata
         FROM conversation_events WHERE session_id = ?1 ORDER BY sequence";

    fn env_lines(key_id: &str, secret: &str, token: &str) -> String {
        format!(
            "AWS_ACCESS_KEY_ID={key_id}\nAWS_SECRET_ACCESS_KEY={secret}\n\
             AWS_SESSION_TOKEN={token}\n"
        )
    }

    /// Every column of the session's rows, keyed by sequence.
    fn rows(fx: &Fx, id: Uuid) -> Vec<(i64, Vec<Value>)> {
        let mut stmt = fx.read.prepare(SESSION_ROWS_SQL).unwrap();
        let mut found = stmt.query([id.to_string()]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = found.next().unwrap() {
            let columns = (1..11).map(|index| row.get::<_, Value>(index).unwrap());
            out.push((row.get(0).unwrap(), columns.collect()));
        }
        out
    }

    fn text(value: &Value) -> &str {
        match value {
            Value::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn parsed(value: &Value) -> serde_json::Value {
        serde_json::from_str(text(value)).unwrap()
    }

    /// Writes credential values into a movable row the way a writer before
    /// #884 stored them: raw, straight into the table.
    fn plant_pre_884_row(fx: &Fx, id: Uuid, sequence: i64, column: &str, value: &str) {
        let sql = match column {
            "content" => {
                "UPDATE conversation_events SET content = ?3
                          WHERE session_id = ?1 AND sequence = ?2"
            }
            "tool_input" => {
                "UPDATE conversation_events SET tool_input = ?3
                             WHERE session_id = ?1 AND sequence = ?2"
            }
            "metadata" => {
                "UPDATE conversation_events SET metadata = ?3
                           WHERE session_id = ?1 AND sequence = ?2"
            }
            other => panic!("no such column {other}"),
        };
        let changed = fx
            .store
            .conn
            .execute(sql, params![id.to_string(), sequence, value])
            .unwrap();
        assert_eq!(changed, 1);
    }

    /// Stages, moves and restores `id`. The caller holds the tool-result cap
    /// guard (#895): a restore caps `ToolResult` rows by the process-wide cap.
    fn stage_move_restore(fx: &Fx, id: Uuid) -> RestoreReceipt {
        let report = fx.stage(14).unwrap();
        assert!(report.sessions_staged >= 1, "{report:?}");
        match fx.store.cold_move_session_for_test(id).unwrap() {
            MoveOutcome::Moved(_) => {}
            other => panic!("expected the session to move, got {other:?}"),
        }
        let guard = try_acquire_spawn_guard(id).expect("no other holder of the guard");
        fx.store.restore_cold_session(&guard, id).unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_restored_row_archived_before_884_holds_aws_credentials_redacted() {
        let _cap = rsid_core::tool_result_cap::test_serial_guard();
        // #887: rows archived before #884 hold the raw text; a restore puts them
        // back through the same redactor the event writer uses, in the content
        // and in every string of tool_input and metadata.
        let fx = Fx::new();
        let id = fx.cold_session(SessionStatus::Archived, 45, 1);
        // Sequence 3 is the ToolUse, 4 its ToolResult: both movable.
        let raw_input = json!({
            "command": format!("aws configure set aws_secret_access_key {EXAMPLE_SECRET}"),
            "env": {"AWS_ACCESS_KEY_ID": EXAMPLE_KEY_ID, "SessionToken": EXAMPLE_TOKEN},
        });
        plant_pre_884_row(&fx, id, 3, "tool_input", &raw_input.to_string());
        let raw_body = env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN);
        plant_pre_884_row(&fx, id, 4, "content", &raw_body);
        let raw_metadata = json!({"exit_code": 0, "stderr": format!("key {EXAMPLE_KEY_ID}")});
        plant_pre_884_row(&fx, id, 4, "metadata", &raw_metadata.to_string());

        let receipt = stage_move_restore(&fx, id);
        assert_eq!(receipt.outcome, "restored");

        let restored = rows(&fx, id);
        let row = |sequence: i64| &restored.iter().find(|(s, _)| *s == sequence).unwrap().1;
        assert_eq!(
            parsed(&row(3)[6]),
            json!({
                "command": format!(
                    "aws configure set aws_secret_access_key {AWS_SECRET_ACCESS_KEY_MARKER}"
                ),
                "env": {
                    "AWS_ACCESS_KEY_ID": AWS_ACCESS_KEY_ID_MARKER,
                    "SessionToken": AWS_SESSION_TOKEN_MARKER,
                },
            })
        );
        assert_eq!(
            text(&row(4)[4]),
            env_lines(
                AWS_ACCESS_KEY_ID_MARKER,
                AWS_SECRET_ACCESS_KEY_MARKER,
                AWS_SESSION_TOKEN_MARKER,
            )
        );
        assert_eq!(
            parsed(&row(4)[9]),
            json!({"exit_code": 0, "stderr": format!("key {AWS_ACCESS_KEY_ID_MARKER}")})
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_restore_keeps_every_column_of_rows_without_credentials_byte_identical() {
        let _cap = rsid_core::tool_result_cap::test_serial_guard();
        // #887: only a matching value changes; every other column of the
        // redacted row and every other row comes back exactly as archived.
        let fx = Fx::new();
        let id = fx.cold_session(SessionStatus::Archived, 45, 2);
        plant_pre_884_row(&fx, id, 4, "content", &format!("id {EXAMPLE_KEY_ID}"));
        let before = rows(&fx, id);

        assert_eq!(stage_move_restore(&fx, id).outcome, "restored");

        let mut expected = before;
        for (sequence, columns) in &mut expected {
            if *sequence == 4 {
                columns[4] = Value::Text(format!("id {AWS_ACCESS_KEY_ID_MARKER}"));
            }
        }
        assert_eq!(rows(&fx, id), expected);
    }

    /// #889: a synthetic `ToolResult` body far over the default 32 KiB cap,
    /// credential lines in its head and in the middle the cap omits.
    fn over_cap_body() -> String {
        let filler = "compiling crate ok\n".repeat(3000);
        format!(
            "{}{filler}{}{filler}done\n",
            env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN),
            env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN),
        )
    }

    /// The `content` and `metadata` the live event writer stores for a
    /// `ToolResult` with this body and metadata, in a hot session of its own.
    fn as_the_live_writer_stores(
        fx: &Fx,
        body: &str,
        metadata: &serde_json::Value,
    ) -> (String, serde_json::Value) {
        use rsi_common::types::{ConversationEvent, EventType};
        let hot = fx.session(SessionStatus::Running, 0);
        let event = ConversationEvent {
            id: 0,
            offload_id: None,
            session_id: hot,
            sequence: 1,
            event_type: EventType::ToolResult,
            role: None,
            content: body.to_string(),
            tool_name: Some("Bash".into()),
            tool_input: None,
            created_at: chrono::Utc::now(),
            tool_use_id: Some("tool-writer".into()),
            metadata: Some(Box::new(metadata.clone())),
        };
        let id = fx.store.insert_event(&event).unwrap();
        fx.read
            .query_row(
                "SELECT content, metadata FROM conversation_events WHERE id = ?1",
                [id],
                |row| {
                    let metadata: String = row.get(1)?;
                    Ok((row.get(0)?, serde_json::from_str(&metadata).unwrap()))
                },
            )
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_restored_tool_result_over_the_cap_is_stored_as_the_live_writer_stores_it() {
        // #889 item 2: a restore is a write path, so a ToolResult archived
        // whole (before #2373, or with the cap off) comes back capped and
        // redacted exactly as `insert_event_in_transaction` stores the same
        // body, with the cut recorded in metadata beside the archived keys.
        use rsid_core::tool_result_cap;
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let cap = tool_result_cap::current_cap_bytes().unwrap();
        let fx = Fx::new();
        let id = fx.cold_session(SessionStatus::Archived, 45, 1);
        let body = over_cap_body();
        let metadata = json!({"exit_code": 0});
        plant_pre_884_row(&fx, id, 4, "content", &body);
        plant_pre_884_row(&fx, id, 4, "metadata", &metadata.to_string());
        let (writer_content, writer_metadata) = as_the_live_writer_stores(&fx, &body, &metadata);

        assert_eq!(stage_move_restore(&fx, id).outcome, "restored");

        let restored = rows(&fx, id);
        let row = &restored.iter().find(|(s, _)| *s == 4).unwrap().1;
        assert_eq!(text(&row[4]), writer_content);
        assert_eq!(parsed(&row[9]), writer_metadata);
        assert!(text(&row[4]).len() <= cap, "{}", text(&row[4]).len());
        assert!(text(&row[4]).starts_with(&env_lines(
            AWS_ACCESS_KEY_ID_MARKER,
            AWS_SECRET_ACCESS_KEY_MARKER,
            AWS_SESSION_TOKEN_MARKER,
        )));
        let cut = &parsed(&row[9])[tool_result_cap::TRUNCATION_METADATA_KEY];
        assert_eq!(cut["original_bytes"], json!(body.len()));
        assert_eq!(parsed(&row[9])["exit_code"], json!(0));
    }

    /// #895 item 1 (decision): a restore keeps the live writer's shape. A
    /// `ToolResult` archived whole and over the current cap is stored as head
    /// + marker + tail with the cut in `metadata.storage_truncation`, as
    /// `insert_event_in_transaction` stores it, while the archive chunk keeps
    /// the whole body byte for byte: nothing is lost, and the live table stays
    /// within the operator's cap after a restore as after any other write.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_restored_over_cap_tool_result_is_stored_capped_and_its_archive_chunk_keeps_it_whole() {
        use super::super::reader::read_events_chunk;
        use rsid_core::tool_result_cap;
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let cap = tool_result_cap::current_cap_bytes().unwrap();
        let fx = Fx::new();
        let id = fx.cold_session(SessionStatus::Archived, 45, 1);
        let body = "compiling crate ok\n".repeat(6_000);
        assert!(body.len() > 3 * cap);
        plant_pre_884_row(&fx, id, 4, "content", &body);
        let report = fx.stage(14).unwrap();
        assert!(report.sessions_staged >= 1, "{report:?}");
        match fx.store.cold_move_session_for_test(id).unwrap() {
            MoveOutcome::Moved(_) => {}
            other => panic!("expected the session to move, got {other:?}"),
        }
        let guard = try_acquire_spawn_guard(id).expect("no other holder of the guard");
        let cold = fx.store.cold_restore_plan(&guard, id).unwrap().unwrap();

        let receipt = fx.store.restore_cold_session(&guard, id).unwrap();
        assert_eq!(receipt.outcome, "restored");

        let restored = rows(&fx, id);
        let row = &restored.iter().find(|(s, _)| *s == 4).unwrap().1;
        let content = text(&row[4]);
        assert!(content.len() <= cap, "{}", content.len());
        let cut = &parsed(&row[9])[tool_result_cap::TRUNCATION_METADATA_KEY];
        let head = usize::try_from(cut["head_bytes"].as_u64().unwrap()).unwrap();
        let tail = usize::try_from(cut["tail_bytes"].as_u64().unwrap()).unwrap();
        assert_eq!(cut["original_bytes"], json!(body.len()));
        assert_eq!(&content[..head], &body[..head]);
        assert_eq!(&content[content.len() - tail..], &body[body.len() - tail..]);
        // The archive chunk is left as written: the whole body.
        let archived = read_events_chunk(&cold).unwrap();
        let archived_row = archived
            .iter()
            .find(|row| row[2] == Value::Integer(4))
            .expect("the archived ToolResult");
        assert_eq!(archived_row[5], Value::Text(body));
    }

    /// #895 item 2: a row whose `event_type` does not parse (a future kind,
    /// a damaged chunk) is capped with the `ToolResult` default, the only
    /// event type the live writer caps, so a restore never stores an
    /// unbounded body: head + marker + tail, redacted, the cut recorded in
    /// metadata beside the archived keys and the type column kept as
    /// archived.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_restored_row_whose_event_type_does_not_parse_is_capped_as_a_tool_result() {
        use super::super::candidates::EVENT_COLUMNS;
        use super::{CONTENT_COLUMN, EVENT_TYPE_COLUMN, METADATA_COLUMN, stored_event_row};
        use crate::store::events::{StoredContent, stored_event_content};
        use rsi_common::types::EventType;
        use rsid_core::tool_result_cap;
        let _guard = tool_result_cap::test_serial_guard();
        tool_result_cap::set_cap_kib(tool_result_cap::TOOL_RESULT_STORAGE_CAP_KIB_DEFAULT);
        let cap = tool_result_cap::current_cap_bytes().unwrap();
        let body = over_cap_body();
        let mut row = vec![Value::Null; EVENT_COLUMNS.len()];
        row[EVENT_TYPE_COLUMN] = Value::Text("FutureEventKind".into());
        row[CONTENT_COLUMN] = Value::Text(body.clone());
        row[METADATA_COLUMN] = Value::Text(json!({"exit_code": 0}).to_string());
        let StoredContent::Capped(as_tool_result) =
            stored_event_content(EventType::ToolResult, &body)
        else {
            panic!("the body is over the cap");
        };

        let stored = stored_event_row(&row);

        assert_eq!(
            stored[EVENT_TYPE_COLUMN],
            Value::Text("FutureEventKind".into())
        );
        let content = text(&stored[CONTENT_COLUMN]);
        assert_eq!(content, as_tool_result.content);
        assert!(content.len() <= cap, "{}", content.len());
        assert!(content.starts_with(&env_lines(
            AWS_ACCESS_KEY_ID_MARKER,
            AWS_SECRET_ACCESS_KEY_MARKER,
            AWS_SESSION_TOKEN_MARKER,
        )));
        let metadata = parsed(&stored[METADATA_COLUMN]);
        assert_eq!(metadata["exit_code"], json!(0));
        assert_eq!(
            metadata[tool_result_cap::TRUNCATION_METADATA_KEY]["original_bytes"],
            json!(body.len())
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_cold_transcript_read_returns_rows_archived_before_884_redacted() {
        // #889 item 3: while a session is cold its transcript is read from the
        // archive chunk; a row archived before #884 reads back redacted, as the
        // restore will store it, so no reader sees the raw value meanwhile.
        let fx = Fx::new();
        let id = fx.cold_session(SessionStatus::Archived, 45, 1);
        let raw_input = json!({"env": {"AWS_ACCESS_KEY_ID": EXAMPLE_KEY_ID}});
        plant_pre_884_row(&fx, id, 3, "tool_input", &raw_input.to_string());
        let raw_body = env_lines(EXAMPLE_KEY_ID, EXAMPLE_SECRET, EXAMPLE_TOKEN);
        plant_pre_884_row(&fx, id, 4, "content", &raw_body);
        let raw_metadata = json!({"stderr": format!("key {EXAMPLE_KEY_ID}")});
        plant_pre_884_row(&fx, id, 4, "metadata", &raw_metadata.to_string());
        let report = fx.stage(14).unwrap();
        assert!(report.sessions_staged >= 1, "{report:?}");
        match fx.store.cold_move_session_for_test(id).unwrap() {
            MoveOutcome::Moved(_) => {}
            other => panic!("expected the session to move, got {other:?}"),
        }

        let cold = fx.store.load_events_since(id, None).unwrap();
        let event = |sequence: i32| cold.iter().find(|e| e.sequence == sequence).unwrap();
        assert_eq!(
            event(4).content,
            env_lines(
                AWS_ACCESS_KEY_ID_MARKER,
                AWS_SECRET_ACCESS_KEY_MARKER,
                AWS_SESSION_TOKEN_MARKER,
            )
        );
        assert_eq!(
            event(3).tool_input.as_deref(),
            Some(&json!({"env": {"AWS_ACCESS_KEY_ID": AWS_ACCESS_KEY_ID_MARKER}}))
        );
        assert_eq!(
            event(4).metadata.as_deref(),
            Some(&json!({"stderr": format!("key {AWS_ACCESS_KEY_ID_MARKER}")}))
        );

        // The same transcript after the restore: the read is what is stored.
        let guard = try_acquire_spawn_guard(id).expect("no other holder of the guard");
        assert_eq!(fx.restore(&guard, id).unwrap().outcome, "restored");
        drop(guard);
        let hot = fx.store.load_events_since(id, None).unwrap();
        assert_eq!(
            serde_json::to_value(&hot).unwrap(),
            serde_json::to_value(&cold).unwrap()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn the_redacted_columns_are_content_tool_input_and_metadata_and_non_json_text_is_redacted() {
        use super::super::candidates::EVENT_COLUMNS;
        use super::{CONTENT_COLUMN, JSON_COLUMNS, stored_event_row};
        assert_eq!(EVENT_COLUMNS[CONTENT_COLUMN], "content");
        assert_eq!(
            JSON_COLUMNS.map(|index| EVENT_COLUMNS[index]),
            ["tool_input", "metadata"]
        );
        // A JSON column holding text that is not JSON is redacted as text.
        let mut row = vec![Value::Null; EVENT_COLUMNS.len()];
        row[JSON_COLUMNS[1]] = Value::Text(format!("not json {EXAMPLE_KEY_ID}"));
        let stored = stored_event_row(&row);
        assert_eq!(
            stored[JSON_COLUMNS[1]],
            Value::Text(format!("not json {AWS_ACCESS_KEY_ID_MARKER}"))
        );
    }

    /// #7345: a row archived before the store writer redacted registry auth
    /// values comes back, through a restore or a cold read, with none: in the
    /// content, in a JSON column and in a JSON column holding plain text.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_archived_row_holding_registry_auth_values_is_restored_and_read_redacted_7345() {
        use super::super::candidates::EVENT_COLUMNS;
        use super::{CONTENT_COLUMN, JSON_COLUMNS, redacted_event_row, stored_event_row};
        use rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER as MARKER;
        // Synthetic fixture only, never a real token.
        const VALUE: &str = "fixture.not.a.token.7345";
        let mut row = vec![Value::Null; EVENT_COLUMNS.len()];
        row[CONTENT_COLUMN] = Value::Text(format!(
            "web/.npmrc://registry.example.invalid/:_authToken={VALUE}\n"
        ));
        row[JSON_COLUMNS[0]] = Value::Text(
            json!({"command": format!("echo //r.example.invalid/:_auth={VALUE} >> .npmrc")})
                .to_string(),
        );
        row[JSON_COLUMNS[1]] = Value::Text(format!("not json\nnpmAuthToken: {VALUE}"));
        for (path, stored) in [
            ("restore", stored_event_row(&row)),
            ("cold read", redacted_event_row(&row)),
        ] {
            assert_eq!(
                stored[CONTENT_COLUMN],
                Value::Text(format!(
                    "web/.npmrc://registry.example.invalid/:_authToken={MARKER}\n"
                )),
                "{path}"
            );
            let Value::Text(tool_input) = &stored[JSON_COLUMNS[0]] else {
                panic!("{path}: tool_input text");
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(tool_input).unwrap(),
                json!({"command": format!("echo //r.example.invalid/:_auth={MARKER} >> .npmrc")}),
                "{path}"
            );
            assert_eq!(
                stored[JSON_COLUMNS[1]],
                Value::Text(format!("not json\nnpmAuthToken: {MARKER}")),
                "{path}"
            );
        }
    }
}
