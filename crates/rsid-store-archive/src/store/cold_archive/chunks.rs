use super::candidates::{EVENT_COLUMNS, PROVENANCE_COLUMNS};
use super::format::{decode_rows, decode_rows_streaming, decompress_checked, parse_columns_json};
use super::writer::{
    BoundedChunk, ChunkRecord, EVENTS_TABLE_NAME, PROVENANCE_TABLE_NAME, open_archive_readonly,
    open_payload_stream, read_chunk, read_chunk_bounded, read_chunk_header,
};
use super::{ColdError, ColdResult};
use rusqlite::types::Value;
use std::path::{Path, PathBuf};

/// The error code of an archive over a reader's size bound.
pub const OVER_BOUND_CODE: &str = "cold_archive_over_bound";

/// Everything needed to find and check a cold session's chunks: the index row's
/// identity fields and the archive file's path. A restore fences on all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdRef {
    pub session_id: String,
    pub generation: i64,
    pub file_id: i64,
    pub path: PathBuf,
    pub events_chunk_id: i64,
    pub provenance_chunk_id: Option<i64>,
    pub events_sha256: String,
    pub provenance_sha256: Option<String>,
    pub archived_event_count: i64,
    pub archived_provenance_count: i64,
    pub archived_content_len: i64,
    pub raw_bytes: i64,
    pub compressed_bytes: i64,
}

/// What a chunk read must find.
pub struct ChunkSpec<'a> {
    pub chunk_id: i64,
    pub session_id: &'a str,
    pub generation: i64,
    pub table: &'static str,
    pub sha256: &'a str,
    pub row_count: i64,
    /// The table's columns the reader understands, in canonical order.
    pub canonical: &'static [&'static str],
    /// A record larger than this (raw or compressed) is refused
    /// [`OVER_BOUND_CODE`] before its payload is read (`read_chunk_bounded`);
    /// `None` reads any size.
    pub max_raw_bytes: Option<i64>,
}

/// Reads, checks and decodes one chunk into rows of the canonical column order.
/// Every failure is a [`ColdError`] with a stable code: a missing file or chunk,
/// an identity, checksum, length or count mismatch, or a column set this build
/// does not understand (`cold_archive_schema_drift`).
pub fn read_decoded_chunk(path: &Path, spec: &ChunkSpec<'_>) -> ColdResult<Vec<Vec<Value>>> {
    if !path.is_file() {
        return Err(ColdError::new(
            "cold_archive_file_missing",
            format!("{} is not a file", path.display()),
        ));
    }
    let conn = open_archive_readonly(path)?;
    let record = match spec.max_raw_bytes {
        None => read_chunk(&conn, spec.chunk_id)?,
        Some(max) => match read_chunk_bounded(&conn, spec.chunk_id, max)? {
            Some(BoundedChunk::Within(record)) => Some(record),
            Some(BoundedChunk::Over {
                raw_bytes,
                payload_bytes,
            }) => {
                return Err(ColdError::new(
                    OVER_BOUND_CODE,
                    format!(
                        "chunk {} records {raw_bytes} raw and {payload_bytes} compressed bytes, \
                         over {max}",
                        spec.chunk_id
                    ),
                ));
            }
            None => None,
        },
    };
    let record = record.ok_or_else(|| chunk_missing(path, spec))?;
    let positions = check_record(&record, spec)?;
    let raw = decompress_checked(&record.payload, record.raw_bytes, &record.raw_sha256)?;
    let rows = decode_rows(&raw, positions.len())?;
    let count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    check_count(count, &record, spec)?;
    Ok(rows
        .into_iter()
        .map(|mut row| canonical_row(&positions, &mut row))
        .collect())
}

/// #178: streams the chunk `spec` names row by row into `visit` (canonical
/// column order) with bounded memory ([`decode_rows_streaming`]: the payload
/// is read a piece at a time, never whole, and a row holding more than
/// `max_row_bytes` is refused [`OVER_BOUND_CODE`]). The same identity, codec,
/// digest, column and count checks as [`read_decoded_chunk`] apply, the
/// stream's length and digest against the chunk's record once it ends; rows are
/// visited before that, so a caller discards what it collected on an error.
pub fn stream_decoded_chunk(
    path: &Path,
    spec: &ChunkSpec<'_>,
    max_row_bytes: i64,
    visit: &mut dyn FnMut(Vec<Value>) -> ColdResult<()>,
) -> ColdResult<()> {
    if !path.is_file() {
        return Err(ColdError::new(
            "cold_archive_file_missing",
            format!("{} is not a file", path.display()),
        ));
    }
    let conn = open_archive_readonly(path)?;
    let (record, _payload_bytes) =
        read_chunk_header(&conn, spec.chunk_id)?.ok_or_else(|| chunk_missing(path, spec))?;
    let positions = check_record(&record, spec)?;
    let max_row_bytes = usize::try_from(max_row_bytes).unwrap_or(0);
    let streamed = decode_rows_streaming(
        open_payload_stream(&conn, spec.chunk_id)?,
        positions.len(),
        max_row_bytes,
        &mut |mut row| visit(canonical_row(&positions, &mut row)),
    )?;
    if i64::try_from(streamed.raw_bytes).ok() != Some(record.raw_bytes) {
        return Err(ColdError::new(
            "cold_archive_verify_raw_len",
            format!(
                "decompressed {} bytes, the manifest records {}",
                streamed.raw_bytes, record.raw_bytes
            ),
        ));
    }
    if streamed.sha256 != record.raw_sha256 {
        return Err(ColdError::new(
            "cold_archive_verify_sha_mismatch",
            format!(
                "sha256 {} differs from the manifest's {}",
                streamed.sha256, record.raw_sha256
            ),
        ));
    }
    check_count(streamed.row_count, &record, spec)
}

fn chunk_missing(path: &Path, spec: &ChunkSpec<'_>) -> ColdError {
    ColdError::new(
        "cold_archive_chunk_missing",
        format!("chunk {} is not in {}", spec.chunk_id, path.display()),
    )
}

/// The checks of a chunk's record before its payload is decoded: identity,
/// codec, digest and a column set this build understands. Returns where each
/// canonical column sits in the record's `columns_json`.
fn check_record(record: &ChunkRecord, spec: &ChunkSpec<'_>) -> ColdResult<Vec<usize>> {
    if record.session_id != spec.session_id
        || record.generation != spec.generation
        || record.table_name != spec.table
    {
        return Err(ColdError::new(
            "cold_archive_verify_identity",
            format!(
                "chunk {} is {}/{}/{}, the index expects {}/{}/{}",
                spec.chunk_id,
                record.session_id,
                record.generation,
                record.table_name,
                spec.session_id,
                spec.generation,
                spec.table
            ),
        ));
    }
    if record.codec != "zstd" {
        return Err(ColdError::new(
            "cold_archive_verify_codec",
            format!("chunk {} uses codec {}", spec.chunk_id, record.codec),
        ));
    }
    if record.raw_sha256 != spec.sha256 {
        return Err(ColdError::new(
            "cold_archive_verify_sha_mismatch",
            format!(
                "chunk {} records sha256 {}, the index expects {}",
                spec.chunk_id, record.raw_sha256, spec.sha256
            ),
        ));
    }
    let columns = parse_columns_json(&record.columns_json)?;
    let names: Vec<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
    spec.canonical
        .iter()
        .map(|wanted| names.iter().position(|name| name == wanted))
        .collect::<Option<Vec<usize>>>()
        .filter(|positions| positions.len() == names.len())
        .ok_or_else(|| {
            ColdError::new(
                "cold_archive_schema_drift",
                format!(
                    "chunk {} has columns {names:?}; this build restores exactly {:?}",
                    spec.chunk_id, spec.canonical
                ),
            )
        })
}

/// A decoded row count that must equal both the record's and the index's.
fn check_count(count: i64, record: &ChunkRecord, spec: &ChunkSpec<'_>) -> ColdResult<()> {
    if count != record.row_count || count != spec.row_count {
        return Err(ColdError::new(
            "cold_archive_verify_count",
            format!(
                "chunk {} decodes to {count} rows, the manifest records {} and the index {}",
                spec.chunk_id, record.row_count, spec.row_count
            ),
        ));
    }
    Ok(())
}

/// A decoded row in canonical column order ([`check_record`]'s `positions`).
fn canonical_row(positions: &[usize], row: &mut [Value]) -> Vec<Value> {
    positions
        .iter()
        .map(|position| std::mem::replace(&mut row[*position], Value::Null))
        .collect()
}

/// The decoded events chunk of a cold session (canonical `EVENT_COLUMNS` order).
pub fn read_events_chunk(cold: &ColdRef) -> ColdResult<Vec<Vec<Value>>> {
    read_events_chunk_bounded(cold, None)
}

/// [`read_events_chunk`], refused [`OVER_BOUND_CODE`] before decompression
/// when the chunk's record is larger than `max_raw_bytes`.
pub fn read_events_chunk_bounded(
    cold: &ColdRef,
    max_raw_bytes: Option<i64>,
) -> ColdResult<Vec<Vec<Value>>> {
    read_decoded_chunk(
        &cold.path,
        &ChunkSpec {
            max_raw_bytes,
            chunk_id: cold.events_chunk_id,
            session_id: &cold.session_id,
            generation: cold.generation,
            table: EVENTS_TABLE_NAME,
            sha256: &cold.events_sha256,
            row_count: cold.archived_event_count,
            canonical: &EVENT_COLUMNS,
        },
    )
}

/// The decoded provenance chunk of a cold session, if it has one.
pub fn read_provenance_chunk(cold: &ColdRef) -> ColdResult<Vec<Vec<Value>>> {
    match (&cold.provenance_chunk_id, &cold.provenance_sha256) {
        (Some(chunk_id), Some(sha256)) => read_decoded_chunk(
            &cold.path,
            &ChunkSpec {
                chunk_id: *chunk_id,
                session_id: &cold.session_id,
                generation: cold.generation,
                table: PROVENANCE_TABLE_NAME,
                sha256,
                row_count: cold.archived_provenance_count,
                canonical: &PROVENANCE_COLUMNS,
                max_raw_bytes: None,
            },
        ),
        (None, None) if cold.archived_provenance_count == 0 => Ok(Vec::new()),
        _ => Err(ColdError::new(
            "cold_archive_verify_identity",
            "the index row's provenance chunk, digest and count disagree",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_with_reordered_columns_produces_the_canonical_row() {
        let mut row = [
            Value::Text("event".into()),
            Value::Blob(vec![7]),
            Value::Integer(42),
        ];
        let canonical = canonical_row(&[2, 0], &mut row);
        assert_eq!(
            canonical,
            vec![Value::Integer(42), Value::Text("event".into())]
        );
    }
}
