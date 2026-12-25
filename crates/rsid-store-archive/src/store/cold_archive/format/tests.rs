#![allow(clippy::unwrap_used)]

use super::*;
use rusqlite::params;

fn text(value: &str) -> Value {
    Value::Text(value.to_string())
}

// ---------------------------------------------------------------------------
// Row codec and digests
// ---------------------------------------------------------------------------

const CODEC_ROLES: ColumnRoles = ColumnRoles {
    id: Some(0),
    sequence: Some(1),
    content: Some(5),
};

fn codec_table() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, seq INTEGER, a, b, c, content TEXT)",
    )
    .unwrap();
    let rows: Vec<(i64, i64, Value, Value, Value, Value)> = vec![
        (
            1,
            1,
            Value::Null,
            Value::Integer(i64::MIN),
            Value::Real(1.5e300),
            text("plain"),
        ),
        (
            2,
            2,
            Value::Integer(i64::MAX),
            Value::Real(-2.25),
            Value::Blob(Vec::new()),
            text(""),
        ),
        (
            3,
            3,
            text("日本語 ✓ ñ \u{1F600}"),
            Value::Blob((0..=255).collect()),
            text(""),
            text("résumé — naïve"),
        ),
        (
            4,
            4,
            text("a\u{0}b"),
            Value::Null,
            Value::Real(0.0),
            text("ab\u{0}cd"),
        ),
        (
            5,
            5,
            Value::Null,
            Value::Null,
            Value::Null,
            text(&"x".repeat(1 << 20)),
        ),
    ];
    for (id, seq, a, b, c, content) in rows {
        conn.execute(
            "INSERT INTO t(id, seq, a, b, c, content) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, seq, a, b, c, content],
        )
        .unwrap();
    }
    conn
}

fn encode_table(conn: &Connection) -> (EncodedRows, Vec<Vec<Value>>) {
    let mut encoder = RowEncoder::new(6, CODEC_ROLES);
    let mut originals: Vec<Vec<Value>> = Vec::new();
    let mut stmt = conn
        .prepare("SELECT id, seq, a, b, c, content FROM t ORDER BY id")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        encoder.push_row(row).unwrap();
        originals.push((0..6).map(|i| row.get::<_, Value>(i).unwrap()).collect());
    }
    (encoder.finish(), originals)
}

#[test]
fn codec_round_trips_every_storage_class() {
    let conn = codec_table();
    let (encoded, originals) = encode_table(&conn);
    assert_eq!(encoded.row_count, 5);
    assert_eq!(encoded.min_id, Some(1));
    assert_eq!(encoded.max_id, Some(5));
    assert_eq!(encoded.min_sequence, Some(1));
    assert_eq!(encoded.max_sequence, Some(5));
    let sqlite_sum: i64 = conn
        .query_row("SELECT SUM(LENGTH(content)) FROM t", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        encoded.content_len, sqlite_sum,
        "the codec counts content exactly as SQLite's LENGTH does (non-ASCII, NUL, empty)"
    );

    let payload = compress(&encoded.raw).unwrap();
    assert!(
        payload.len() < encoded.raw.len(),
        "a repetitive megabyte compresses"
    );
    let raw = decompress_checked(
        &payload,
        i64::try_from(encoded.raw.len()).unwrap(),
        &encoded.sha256(),
    )
    .unwrap();
    assert_eq!(raw, encoded.raw);
    let decoded = decode_rows(&raw, 6).unwrap();
    assert_eq!(
        decoded, originals,
        "every storage class round-trips exactly"
    );
    let decoded_len: i64 = decoded
        .iter()
        .map(|row| sqlite_length_of_value(&row[5]))
        .sum();
    assert_eq!(decoded_len, sqlite_sum);
}

#[test]
fn codec_digest_is_stable_and_sensitive() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let conn = codec_table();
    let (first, _) = encode_table(&conn);
    let (second, _) = encode_table(&conn);
    assert_eq!(first.sha256(), second.sha256());
    assert_eq!(first.raw, second.raw);
    conn.execute("UPDATE t SET content = content || 'z' WHERE id = 1", [])
        .unwrap();
    let (third, _) = encode_table(&conn);
    assert_ne!(first.sha256(), third.sha256());
}

#[test]
fn empty_session_encodes_zero_rows() {
    let conn = codec_table();
    conn.execute("DELETE FROM t", []).unwrap();
    let (encoded, _) = encode_table(&conn);
    assert_eq!(encoded.row_count, 0);
    assert!(encoded.raw.is_empty());
    assert_eq!(encoded.min_id, None);
    assert_eq!(encoded.content_len, 0);
    assert!(decode_rows(&encoded.raw, 6).unwrap().is_empty());
}

#[test]
fn decoding_rejects_truncated_corrupt_and_mismatched_streams() {
    let conn = codec_table();
    conn.execute("DELETE FROM t WHERE id > 3", []).unwrap();
    let (encoded, _) = encode_table(&conn);
    let full = decode_rows(&encoded.raw, 6).unwrap();
    assert_eq!(full.len(), 3);
    for cut in 1..encoded.raw.len() {
        match decode_rows(&encoded.raw[..cut], 6) {
            Err(error) => assert_eq!(error.code, "cold_archive_verify_decode", "cut at {cut}"),
            Ok(rows) => assert!(rows.len() < 3, "a truncated stream never decodes whole"),
        }
    }
    assert_eq!(
        decode_rows(&[9], 1).unwrap_err().code,
        "cold_archive_verify_decode",
        "an unknown tag"
    );
    assert_eq!(
        decode_rows(&[3, 1, 0, 0, 0, 0xff], 1).unwrap_err().code,
        "cold_archive_verify_decode",
        "invalid UTF-8 in a TEXT value"
    );
    assert!(decode_rows(&[], 0).is_err(), "a chunk needs columns");

    let payload = compress(&encoded.raw).unwrap();
    let length = i64::try_from(encoded.raw.len()).unwrap();
    assert_eq!(
        decompress_checked(&payload, length, &"0".repeat(64))
            .unwrap_err()
            .code,
        "cold_archive_verify_sha_mismatch"
    );
    assert_eq!(
        decompress_checked(&payload, length + 1, &encoded.sha256())
            .unwrap_err()
            .code,
        "cold_archive_verify_raw_len"
    );
    assert_eq!(
        decompress_checked(&[0, 1, 2, 3], length, &encoded.sha256())
            .unwrap_err()
            .code,
        "cold_archive_verify_decompress"
    );
}
