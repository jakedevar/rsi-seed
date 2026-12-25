//! The D05 ProgramRun schema catalog: the table set, trigger count and semantic
//! fingerprints that the released V78-V80 migrations validate.

use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) const D05_TABLES: [&str; 7] = [
    "idea_program_runs",
    "idea_program_run_transitions",
    "idea_program_run_gates",
    "idea_program_run_budgets",
    "idea_program_run_locks",
    "idea_program_run_actions",
    "idea_program_run_attempt_refs",
];

pub(super) const D05_TRIGGER_COUNT: i64 = 9;
pub(super) const D05_V78_SCHEMA_FINGERPRINT: &str =
    "sha256:e9947ede18ad2ded6e7a8d545b0d65db4b2f6c5612c3d39acfb04bb2b44db0f7";
pub(super) const D05_V79_SCHEMA_FINGERPRINT: &str =
    "sha256:9d7139598d76a773aec9ad9d781ca1c995722ec68a95b0e3cea96aef72b298a2";

pub(super) fn d05_schema_fingerprint(connection: &Connection) -> Result<String> {
    let mut material = String::new();
    let mut objects = connection.prepare(
        "SELECT type, name, tbl_name, COALESCE(sql, '')
         FROM sqlite_master
         WHERE tbl_name LIKE 'idea_program_run%'
         ORDER BY type, name",
    )?;
    let rows = objects.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (kind, name, table, sql) = row?;
        material.push_str(&format!(
            "object|{kind}|{name}|{table}|{}\n",
            normalize_catalog_sql(&sql)
        ));
    }

    for table in D05_TABLES {
        let mut columns = connection.prepare(&format!("PRAGMA table_xinfo('{table}')"))?;
        let rows = columns.query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}|{}|{}|{}",
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            material.push_str(&format!("column|{table}|{}\n", row?));
        }

        let mut foreign_keys =
            connection.prepare(&format!("PRAGMA foreign_key_list('{table}')"))?;
        let rows = foreign_keys.query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}|{}|{}|{}|{}",
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?;
        for row in rows {
            material.push_str(&format!("foreign|{table}|{}\n", row?));
        }

        let mut indexes = connection.prepare(&format!("PRAGMA index_list('{table}')"))?;
        let indexes = indexes
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (sequence, name, unique, origin, partial) in indexes {
            material.push_str(&format!(
                "index|{table}|{sequence}|{name}|{unique}|{origin}|{partial}\n"
            ));
            let mut index_info = connection.prepare(&format!("PRAGMA index_xinfo('{name}')"))?;
            let rows = index_info.query_map([], |row| {
                Ok(format!(
                    "{}|{}|{}|{}|{}|{}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            for row in rows {
                material.push_str(&format!("index-column|{name}|{}\n", row?));
            }
        }
    }
    let digest = Sha256::digest(material.as_bytes());
    Ok(format!("sha256:{}", hex::encode(digest)))
}

pub(super) fn d05_v78_schema_fingerprint(connection: &Connection) -> Result<String> {
    d05_schema_fingerprint(connection)
}

pub(super) fn validate_d05_v79_table_rows(connection: &Connection, table: &str) -> Result<()> {
    let (uuid_columns, time_columns): (&[&str], &[&str]) = match table {
        "idea_program_runs" => (
            &["id", "project_id", "idea_id", "controller_session_id"],
            &[
                "created_at",
                "updated_at",
                "settled_at",
                "cancelled_at",
                "failed_at",
            ],
        ),
        "idea_program_run_transitions" => (
            &["id", "program_run_id", "actor_session_id", "idea_event_id"],
            &["created_at"],
        ),
        "idea_program_run_gates" => (
            &[
                "id",
                "program_run_id",
                "transition_id",
                "evaluator_session_id",
            ],
            &["created_at"],
        ),
        "idea_program_run_budgets" => (&["program_run_id"], &["updated_at"]),
        "idea_program_run_locks" => (
            &[
                "id",
                "project_id",
                "program_run_id",
                "requesting_transition_id",
                "controller_session_id",
                "owner_boot_id",
            ],
            &[
                "requested_at",
                "acquired_at",
                "heartbeat_at",
                "expires_at",
                "released_at",
            ],
        ),
        "idea_program_run_actions" => (
            &[
                "id",
                "program_run_id",
                "creating_transition_id",
                "controller_session_id",
                "claim_boot_id",
                "external_model_invocation_id",
                "external_session_id",
                "scheduled_job_id",
            ],
            &[
                "not_before",
                "claimed_at",
                "claim_expires_at",
                "created_at",
                "updated_at",
                "published_at",
                "acknowledged_at",
            ],
        ),
        "idea_program_run_attempt_refs" => (
            &[
                "id",
                "program_run_id",
                "action_id",
                "session_id",
                "model_invocation_id",
                "creating_transition_id",
                "completing_transition_id",
            ],
            &["observed_at", "created_at", "updated_at"],
        ),
        _ => {
            return Err(DaemonError::Store(format!(
                "V79 validator received unknown table {table}"
            )));
        }
    };
    for column in uuid_columns {
        let mut statement = connection.prepare(&format!(
            "SELECT {column} FROM {table} WHERE {column} IS NOT NULL"
        ))?;
        let values = statement.query_map([], |row| row.get::<_, String>(0))?;
        for value in values {
            let value = value?;
            let parsed = Uuid::parse_str(&value).map_err(|_| {
                DaemonError::Store(format!("V79 rejects noncanonical UUID in {table}.{column}"))
            })?;
            if parsed.is_nil() || parsed.to_string() != value {
                return Err(DaemonError::Store(format!(
                    "V79 rejects noncanonical UUID in {table}.{column}"
                )));
            }
        }
    }
    for column in time_columns {
        let mut statement = connection.prepare(&format!(
            "SELECT {column} FROM {table} WHERE {column} IS NOT NULL"
        ))?;
        let values = statement.query_map([], |row| row.get::<_, String>(0))?;
        for value in values {
            let value = value?;
            let parsed = chrono::DateTime::parse_from_rfc3339(&value).map_err(|_| {
                DaemonError::Store(format!(
                    "V79 rejects malformed timestamp in {table}.{column}"
                ))
            })?;
            if parsed.offset().local_minus_utc() != 0
                || parsed
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Nanos, true)
                    != value
            {
                return Err(DaemonError::Store(format!(
                    "V79 rejects malformed timestamp in {table}.{column}"
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_d05_catalog(connection: &Connection) -> Result<()> {
    let tables: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table' AND name IN (
            'idea_program_runs','idea_program_run_transitions','idea_program_run_gates',
            'idea_program_run_budgets','idea_program_run_locks','idea_program_run_actions',
            'idea_program_run_attempt_refs')",
        [],
        |row| row.get(0),
    )?;
    let triggers: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'trigger' AND tbl_name LIKE 'idea_program_run%'",
        [],
        |row| row.get(0),
    )?;
    if tables != D05_TABLES.len() as i64 || triggers != D05_TRIGGER_COUNT {
        return Err(DaemonError::Store(format!(
            "V78 ProgramRun catalog mismatch: tables={tables}, triggers={triggers}"
        )));
    }
    let fingerprint = d05_v78_schema_fingerprint(connection)?;
    if fingerprint != D05_V78_SCHEMA_FINGERPRINT {
        return Err(DaemonError::Store(format!(
            "V78 ProgramRun semantic fingerprint mismatch: {fingerprint}"
        )));
    }
    Ok(())
}

fn normalize_catalog_sql(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_empty_d05_catalog_fingerprints_as_the_empty_sha256_hex_7829() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        assert_eq!(
            super::d05_schema_fingerprint(&connection).unwrap(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
