use super::candidates::{
    EVENT_COLUMNS, EVENT_ROLES, EVENTS_TABLE, MOVABLE_COUNT_SQL, MOVABLE_EVENTS_SQL,
    MOVABLE_PROVENANCE_SQL, PROVENANCE_COLUMNS, PROVENANCE_ROLES, PROVENANCE_TABLE,
    TOTAL_EVENTS_SQL, TOTAL_PROVENANCE_SQL,
};
use super::format::{
    ColumnRoles, EncodedRows, RowEncoder, decode_rows, decompress_checked, parse_columns_json,
    summarize_decoded,
};
use super::writer::read_chunk;
use super::{ColdError, ColdResult};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::Serialize;

/// A row of `cold_archive_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColdSessionRow {
    pub session_id: String,
    pub state: String,
    pub generation: i64,
    pub file_id: i64,
    pub events_chunk_id: i64,
    pub provenance_chunk_id: Option<i64>,
    pub pre_event_count: i64,
    pub pre_provenance_count: i64,
    pub archived_event_count: i64,
    pub archived_provenance_count: i64,
    pub archived_content_len: i64,
    pub archived_min_sequence: Option<i64>,
    pub archived_max_sequence: Option<i64>,
    pub events_sha256: String,
    pub provenance_sha256: Option<String>,
    pub raw_bytes: i64,
    pub compressed_bytes: i64,
    pub staged_at: String,
    pub archived_at: Option<String>,
    pub restored_at: Option<String>,
    pub updated_at: String,
    pub last_error_code: Option<String>,
    pub verified_at: Option<String>,
}

/// One session's movable rows, encoded.
pub struct BuiltSession {
    pub pre_event_count: i64,
    pub pre_provenance_count: i64,
    pub events: EncodedRows,
    pub events_sha: String,
    pub provenance: Option<EncodedRows>,
    pub provenance_sha: Option<String>,
    pub snapshot_json: String,
}

fn blob_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// The session row as JSON (the archive's `session_snapshots`).
fn session_snapshot_json(conn: &Connection, session_id: &str) -> ColdResult<String> {
    let mut stmt = conn.prepare("SELECT * FROM sessions WHERE id = ?1")?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let mut rows = stmt.query([session_id])?;
    let Some(row) = rows.next()? else {
        return Err(ColdError::new(
            "cold_archive_session_missing",
            format!("{session_id} has no sessions row"),
        ));
    };
    let mut map = serde_json::Map::new();
    for (index, name) in names.iter().enumerate() {
        let value = match row.get_ref(index)? {
            ValueRef::Null => serde_json::Value::Null,
            ValueRef::Integer(number) => serde_json::Value::from(number),
            ValueRef::Real(number) => serde_json::Number::from_f64(number)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            ValueRef::Text(bytes) => {
                serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
            ValueRef::Blob(bytes) => serde_json::Value::String(blob_hex(bytes)),
        };
        map.insert(name.clone(), value);
    }
    Ok(serde_json::Value::Object(map).to_string())
}

/// Reads and encodes the movable rows of one session (P3) in one read snapshot.
pub fn build_session(read: &Connection, session_id: &str) -> ColdResult<BuiltSession> {
    let tx = Transaction::new_unchecked(read, TransactionBehavior::Deferred)?;
    let built = build_session_in(&tx, session_id)?;
    drop(tx);
    Ok(built)
}

/// [`build_session`] on a connection that already holds its snapshot (the move
/// seam digests the live rows inside its own write transaction).
pub fn build_session_in(tx: &Connection, session_id: &str) -> ColdResult<BuiltSession> {
    let pre_event_count: i64 = tx.query_row(TOTAL_EVENTS_SQL, [session_id], |row| row.get(0))?;
    let pre_provenance_count: i64 =
        tx.query_row(TOTAL_PROVENANCE_SQL, [session_id], |row| row.get(0))?;

    let mut encoder = RowEncoder::new(EVENT_COLUMNS.len(), EVENT_ROLES);
    {
        let mut stmt = tx.prepare_cached(MOVABLE_EVENTS_SQL)?;
        let mut rows = stmt.query([session_id])?;
        while let Some(row) = rows.next()? {
            encoder.push_row(row)?;
        }
    }
    let events = encoder.finish();
    let events_sha = events.sha256();

    let mut provenance = None;
    let mut provenance_sha = None;
    if events.row_count > 0 {
        let mut encoder = RowEncoder::new(PROVENANCE_COLUMNS.len(), PROVENANCE_ROLES);
        {
            let mut stmt = tx.prepare_cached(MOVABLE_PROVENANCE_SQL)?;
            let mut rows = stmt.query([session_id])?;
            while let Some(row) = rows.next()? {
                encoder.push_row(row)?;
            }
        }
        let encoded = encoder.finish();
        if encoded.row_count > 0 {
            provenance_sha = Some(encoded.sha256());
            provenance = Some(encoded);
        }
    }
    let snapshot_json = session_snapshot_json(tx, session_id)?;
    Ok(BuiltSession {
        pre_event_count,
        pre_provenance_count,
        events,
        events_sha,
        provenance,
        provenance_sha,
        snapshot_json,
    })
}

/// Cheap change test for a staged, verified session: the row counts and the
/// movable set's size and sequence range. (A content rewrite in place is caught
/// by the digest compare before any delete, in the move slice.)
pub fn fingerprint_matches(read: &Connection, row: &ColdSessionRow) -> ColdResult<bool> {
    let session_id = row.session_id.as_str();
    let total: i64 = read.query_row(TOTAL_EVENTS_SQL, [session_id], |r| r.get(0))?;
    if total != row.pre_event_count {
        return Ok(false);
    }
    let provenance_total: i64 = read.query_row(TOTAL_PROVENANCE_SQL, [session_id], |r| r.get(0))?;
    if provenance_total != row.pre_provenance_count {
        return Ok(false);
    }
    let (count, min_sequence, max_sequence): (i64, Option<i64>, Option<i64>) =
        read.query_row(MOVABLE_COUNT_SQL, [session_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    Ok(count == row.archived_event_count
        && min_sequence == row.archived_min_sequence
        && max_sequence == row.archived_max_sequence)
}

/// What a chunk must look like on read-back (P5).
pub struct ChunkExpectation<'a> {
    pub chunk_id: i64,
    pub session_id: &'a str,
    pub generation: i64,
    pub table: &'static str,
    pub roles: ColumnRoles,
    pub columns_json: Option<&'a str>,
    pub sha256: &'a str,
    pub row_count: i64,
    pub content_len: i64,
    pub min_id: Option<i64>,
    pub max_id: Option<i64>,
    pub min_sequence: Option<i64>,
    pub max_sequence: Option<i64>,
}

fn mismatch(
    code: &'static str,
    what: &str,
    expected: impl std::fmt::Debug,
    actual: impl std::fmt::Debug,
) -> ColdError {
    ColdError::new(
        code,
        format!("{what}: the manifest records {expected:?}, the chunk holds {actual:?}"),
    )
}

/// Reads one chunk back and checks it against what was written (P5): the row's
/// identity and manifest, the decompressed length and `SHA-256`, and that the
/// stream decodes to the recorded number of rows with the recorded content
/// length and id and sequence range. Returns `(raw_bytes, compressed_bytes)`.
pub fn verify_chunk(ro: &Connection, expect: &ChunkExpectation<'_>) -> ColdResult<(i64, i64)> {
    let record = read_chunk(ro, expect.chunk_id)?.ok_or_else(|| {
        ColdError::new(
            "cold_archive_verify_missing",
            format!("chunk {} is not in the archive file", expect.chunk_id),
        )
    })?;
    if record.session_id != expect.session_id
        || record.generation != expect.generation
        || record.table_name != expect.table
    {
        return Err(ColdError::new(
            "cold_archive_verify_identity",
            format!(
                "chunk {} is {}/{}/{}, expected {}/{}/{}",
                expect.chunk_id,
                record.session_id,
                record.generation,
                record.table_name,
                expect.session_id,
                expect.generation,
                expect.table
            ),
        ));
    }
    if record.codec != "zstd" {
        return Err(ColdError::new(
            "cold_archive_verify_codec",
            format!("chunk {} uses codec {}", expect.chunk_id, record.codec),
        ));
    }
    if let Some(columns) = expect.columns_json
        && record.columns_json != columns
    {
        return Err(mismatch(
            "cold_archive_verify_columns",
            "columns",
            columns,
            &record.columns_json,
        ));
    }
    if record.raw_sha256 != expect.sha256 {
        return Err(mismatch(
            "cold_archive_verify_sha_mismatch",
            "sha256",
            expect.sha256,
            &record.raw_sha256,
        ));
    }
    let raw = decompress_checked(&record.payload, record.raw_bytes, &record.raw_sha256)?;
    let columns = parse_columns_json(&record.columns_json)?;
    let rows = decode_rows(&raw, columns.len())?;
    let summary = summarize_decoded(&rows, expect.roles);
    if summary.row_count != record.row_count || summary.row_count != expect.row_count {
        return Err(mismatch(
            "cold_archive_verify_count",
            "row count",
            expect.row_count,
            summary.row_count,
        ));
    }
    if summary.content_len != record.content_len || summary.content_len != expect.content_len {
        return Err(mismatch(
            "cold_archive_verify_content_len",
            "content length",
            expect.content_len,
            summary.content_len,
        ));
    }
    for (what, expected, recorded, actual) in [
        ("min id", expect.min_id, record.min_id, summary.min_id),
        ("max id", expect.max_id, record.max_id, summary.max_id),
        (
            "min sequence",
            expect.min_sequence,
            record.min_sequence,
            summary.min_sequence,
        ),
        (
            "max sequence",
            expect.max_sequence,
            record.max_sequence,
            summary.max_sequence,
        ),
    ] {
        if recorded != actual || expected.is_some_and(|value| Some(value) != actual) {
            return Err(mismatch(
                "cold_archive_verify_range",
                what,
                expected,
                actual,
            ));
        }
    }
    let compressed = i64::try_from(record.payload.len()).unwrap_or(i64::MAX);
    Ok((record.raw_bytes, compressed))
}

/// The `columns_json` the live tables have now: what the chunks of a session
/// whose rows are still live must record.
#[derive(Clone, Copy)]
pub struct LiveColumns<'a> {
    pub events: &'a str,
    pub provenance: &'a str,
}

/// Verifies the chunks an index row names, from the row's own manifest. With
/// `columns`, each chunk must also record exactly the live tables' ordered
/// `(name, type)` lists (`cold_archive_verify_columns` otherwise); `None` is for
/// a row whose live rows are already gone, where the archive is the only copy
/// and a column list that differs from today's is a read concern, not a proof.
pub fn verify_indexed_session(
    ro: &Connection,
    row: &ColdSessionRow,
    columns: Option<LiveColumns<'_>>,
) -> ColdResult<(i64, i64)> {
    let session_id = row.session_id.as_str();
    let (raw, compressed) = verify_chunk(
        ro,
        &ChunkExpectation {
            chunk_id: row.events_chunk_id,
            session_id,
            generation: row.generation,
            table: EVENTS_TABLE,
            roles: EVENT_ROLES,
            columns_json: columns.map(|live| live.events),
            sha256: &row.events_sha256,
            row_count: row.archived_event_count,
            content_len: row.archived_content_len,
            min_id: None,
            max_id: None,
            min_sequence: row.archived_min_sequence,
            max_sequence: row.archived_max_sequence,
        },
    )?;
    match (row.provenance_chunk_id, row.provenance_sha256.as_deref()) {
        (Some(chunk_id), Some(sha256)) => {
            let (more_raw, more_compressed) = verify_chunk(
                ro,
                &ChunkExpectation {
                    chunk_id,
                    session_id,
                    generation: row.generation,
                    table: PROVENANCE_TABLE,
                    roles: PROVENANCE_ROLES,
                    columns_json: columns.map(|live| live.provenance),
                    sha256,
                    row_count: row.archived_provenance_count,
                    content_len: 0,
                    min_id: None,
                    max_id: None,
                    min_sequence: None,
                    max_sequence: None,
                },
            )?;
            Ok((raw + more_raw, compressed + more_compressed))
        }
        (None, None) if row.archived_provenance_count == 0 => Ok((raw, compressed)),
        _ => Err(ColdError::new(
            "cold_archive_verify_identity",
            "the index row's provenance chunk, digest and count disagree",
        )),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::writer::tests::{input, sample_chunk};
    use super::super::writer::{ArchiveFile, archive_file_name, open_archive_readonly};
    use super::*;

    #[test]
    fn verification_binds_the_chunk_to_the_expected_digest() {
        let dir = tempfile::tempdir().unwrap();
        let (mut archive, _) = ArchiveFile::open_or_create(dir.path(), "2026-03", 176).unwrap();
        let session = "11111111-1111-4111-8111-111111111111";
        let fixture = sample_chunk("second");
        let (rows, sha256, columns) = &fixture;
        let written = archive
            .write_session(session, 1, &input(EVENTS_TABLE, &fixture), None, "{}")
            .unwrap();
        let read = open_archive_readonly(&dir.path().join(archive_file_name("2026-03"))).unwrap();
        let mut expect = ChunkExpectation {
            chunk_id: written.events_chunk_id,
            session_id: session,
            generation: written.generation,
            table: EVENTS_TABLE,
            roles: ColumnRoles {
                id: Some(0),
                sequence: Some(1),
                content: Some(2),
            },
            columns_json: Some(columns),
            sha256,
            row_count: rows.row_count,
            content_len: rows.content_len,
            min_id: rows.min_id,
            max_id: rows.max_id,
            min_sequence: rows.min_sequence,
            max_sequence: rows.max_sequence,
        };
        assert_eq!(
            verify_chunk(&read, &expect).unwrap().0,
            i64::try_from(rows.raw.len()).unwrap()
        );
        expect.sha256 = "another digest";
        assert_eq!(
            verify_chunk(&read, &expect).unwrap_err().code,
            "cold_archive_verify_sha_mismatch"
        );
    }

    #[test]
    fn a_session_snapshot_names_every_sessions_column() {
        let conn = Connection::open_in_memory().unwrap();
        let id = "11111111-1111-4111-8111-111111111111";
        conn.execute(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, query TEXT, working_dir TEXT,
                 status TEXT, created_at TEXT, updated_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, query, working_dir, status, created_at, updated_at)
             VALUES (?1, 'snapshot test', '/tmp', 'Archived', '2001-01-01T00:00:00Z', '2001-01-01T00:00:00Z')",
            [id],
        )
        .unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_str(&session_snapshot_json(&conn, id).unwrap()).unwrap();
        let columns: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('sessions')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(snapshot.as_object().unwrap().len() as i64, columns);
        assert_eq!(snapshot["id"], id);
        assert_eq!(snapshot["query"], "snapshot test");
        assert_eq!(snapshot["status"], "Archived");
    }
}
