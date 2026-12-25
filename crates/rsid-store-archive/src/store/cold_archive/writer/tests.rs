#![allow(clippy::unwrap_used)]

use super::super::format::{ColumnRoles, RowEncoder, columns_json, table_columns};
use super::*;
use rusqlite::types::Value;
use std::collections::BTreeSet;
use std::io::Read;

// ---------------------------------------------------------------------------
// The archive file
// ---------------------------------------------------------------------------

pub(in crate::store::cold_archive) fn sample_chunk(content: &str) -> (EncodedRows, String, String) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE s(id INTEGER PRIMARY KEY, sequence INTEGER, content TEXT);
         INSERT INTO s VALUES (1, 1, 'first');",
    )
    .unwrap();
    conn.execute("INSERT INTO s VALUES (2, 2, ?1)", [content])
        .unwrap();
    let mut encoder = RowEncoder::new(
        3,
        ColumnRoles {
            id: Some(0),
            sequence: Some(1),
            content: Some(2),
        },
    );
    let mut stmt = conn
        .prepare("SELECT id, sequence, content FROM s ORDER BY id")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        encoder.push_row(row).unwrap();
    }
    let encoded = encoder.finish();
    let sha = encoded.sha256();
    let columns = columns_json(&table_columns(&conn, "s").unwrap()).unwrap();
    (encoded, sha, columns)
}

pub(in crate::store::cold_archive) fn input<'a>(
    table: &'static str,
    chunk: &'a (EncodedRows, String, String),
) -> ChunkInput<'a> {
    ChunkInput {
        table,
        columns_json: &chunk.2,
        encoded: &chunk.0,
        sha256: &chunk.1,
        source_schema_version: 176,
    }
}

#[test]
fn archive_file_is_created_with_its_pragmas_and_refuses_foreign_files() {
    let dir = tempfile::tempdir().unwrap();
    let (file, created) = ArchiveFile::open_or_create(dir.path(), "2026-03", 176).unwrap();
    assert!(created);
    drop(file);
    let (_, created_again) = ArchiveFile::open_or_create(dir.path(), "2026-03", 176).unwrap();
    assert!(
        !created_again,
        "an existing archive is opened, not recreated"
    );

    let path = dir.path().join(archive_file_name("2026-03"));
    assert_eq!(path.file_name().unwrap(), "rsi-cold-2026-03.sqlite");
    let conn = Connection::open(&path).unwrap();
    let pragma = |name: &str| -> String {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| {
            Ok(row.get::<_, Value>(0)?)
        })
        .map(|value| match value {
            Value::Integer(number) => number.to_string(),
            Value::Text(text) => text,
            other => format!("{other:?}"),
        })
        .unwrap()
    };
    assert_eq!(pragma("page_size"), "65536");
    assert_eq!(pragma("journal_mode"), "delete");
    assert_eq!(pragma("application_id"), ARCHIVE_APPLICATION_ID.to_string());
    assert_eq!(ARCHIVE_APPLICATION_ID, 0x5253_4943);
    assert_eq!(ARCHIVE_APPLICATION_ID, 1_381_189_955);
    assert_eq!(pragma("user_version"), ARCHIVE_FORMAT_VERSION.to_string());
    let meta: BTreeSet<String> = conn
        .prepare("SELECT key FROM archive_meta")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for key in [
        "format_version",
        "month",
        "created_at",
        "writer_build",
        "codec",
        "row_codec",
        "source_schema_version_at_creation",
    ] {
        assert!(meta.contains(key), "archive_meta has {key}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "archives are owner-only");
    }

    let foreign = dir.path().join("rsi-cold-2026-04.sqlite");
    Connection::open(&foreign)
        .unwrap()
        .execute_batch("CREATE TABLE other(x)")
        .unwrap();
    let error = ArchiveFile::open_or_create(dir.path(), "2026-04", 176)
        .err()
        .unwrap();
    assert_eq!(error.code, "cold_archive_bad_format");
    let error = ArchiveFile::open_or_create(dir.path(), "2026-4", 176)
        .err()
        .unwrap();
    assert_eq!(error.code, "cold_archive_bad_month");
}

#[test]
fn archive_chunks_and_snapshots_are_append_only() {
    let dir = tempfile::tempdir().unwrap();
    let (mut file, _) = ArchiveFile::open_or_create(dir.path(), "2026-03", 176).unwrap();
    let chunk = sample_chunk("second");
    file.write_session(
        "11111111-1111-4111-8111-111111111111",
        1,
        &input("conversation_events", &chunk),
        None,
        "{\"id\":\"1\"}",
    )
    .unwrap();
    let conn = Connection::open(dir.path().join(archive_file_name("2026-03"))).unwrap();
    for sql in [
        "UPDATE chunks SET codec = 'zstd'",
        "DELETE FROM chunks",
        "UPDATE session_snapshots SET session_json = '{}'",
        "DELETE FROM session_snapshots",
    ] {
        let error = conn.execute(sql, []).unwrap_err();
        assert!(
            error.to_string().contains("append-only"),
            "{sql} must be refused: {error}"
        );
    }
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn writing_a_session_twice_reuses_the_chunk_and_changed_data_takes_a_new_generation() {
    let dir = tempfile::tempdir().unwrap();
    let (mut file, _) = ArchiveFile::open_or_create(dir.path(), "2026-03", 176).unwrap();
    let session = "22222222-2222-4222-8222-222222222222";
    let first = sample_chunk("second");
    let provenance = sample_chunk("prov");
    let written = file
        .write_session(
            session,
            1,
            &input("conversation_events", &first),
            Some(&input("conversation_event_provenance", &provenance)),
            "{}",
        )
        .unwrap();
    assert_eq!(written.generation, 1);
    assert!(!written.reused);
    assert!(written.provenance_chunk_id.is_some());
    assert!(written.compressed_bytes > 0);

    let again = file
        .write_session(
            session,
            1,
            &input("conversation_events", &first),
            Some(&input("conversation_event_provenance", &provenance)),
            "{}",
        )
        .unwrap();
    assert!(again.reused, "identical data is not written twice");
    assert_eq!(again.events_chunk_id, written.events_chunk_id);
    assert_eq!(again.provenance_chunk_id, written.provenance_chunk_id);
    assert_eq!(file.stats().unwrap().0, 2);

    let changed = sample_chunk("a different second row");
    let moved = file
        .write_session(
            session,
            1,
            &input("conversation_events", &changed),
            Some(&input("conversation_event_provenance", &provenance)),
            "{}",
        )
        .unwrap();
    assert_eq!(
        moved.generation, 2,
        "a changed session takes the next generation"
    );
    assert!(!moved.reused);
    let replay = file
        .write_session(
            session,
            1,
            &input("conversation_events", &changed),
            Some(&input("conversation_event_provenance", &provenance)),
            "{}",
        )
        .unwrap();
    assert!(replay.reused);
    assert_eq!(replay.generation, 2);
    assert_eq!(file.stats().unwrap().0, 4);

    // A session without provenance never reuses a generation that has one.
    let no_provenance = file
        .write_session(
            session,
            1,
            &input("conversation_events", &changed),
            None,
            "{}",
        )
        .unwrap();
    assert_eq!(no_provenance.generation, 3);
    assert_eq!(no_provenance.provenance_chunk_id, None);
}

#[test]
fn a_payload_stream_reads_the_whole_main_database_blob() {
    let conn = Connection::open_in_memory().unwrap();
    let payload: Vec<u8> = (0..=255_u8)
        .cycle()
        .take(3 * format::STREAM_BUFFER_BYTES)
        .collect();
    conn.execute(
        "CREATE TABLE chunks(chunk_id INTEGER PRIMARY KEY, payload BLOB)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO chunks VALUES (7, ?1)", [&payload])
        .unwrap();
    let mut read = Vec::new();
    open_payload_stream(&conn, 7)
        .unwrap()
        .read_to_end(&mut read)
        .unwrap();
    assert_eq!(read, payload);
}
