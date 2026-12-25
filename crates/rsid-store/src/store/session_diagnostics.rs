use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::{Transaction, TransactionBehavior};

// RSI-RELEASED-MIGRATION-BEGIN: v127-session-diagnostics-schema
const SESSION_DIAGNOSTICS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS session_diagnostics (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id  TEXT NOT NULL REFERENCES sessions(id),
        timestamp   TEXT NOT NULL,
        last_seen   TEXT NOT NULL,
        occurrence_count INTEGER NOT NULL DEFAULT 1 CHECK (occurrence_count > 0),
        level       TEXT NOT NULL CHECK (level IN ('WARN', 'ERROR')),
        message     TEXT NOT NULL,
        fields_json TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_session_diagnostics_session_id_id
        ON session_diagnostics(session_id, id);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_session_diagnostics_coalesce
        ON session_diagnostics(session_id, level, message, ifnull(fields_json, ''));
    CREATE INDEX IF NOT EXISTS idx_session_diagnostics_last_seen
        ON session_diagnostics(last_seen, id);
";
// RSI-RELEASED-MIGRATION-END: v127-session-diagnostics-schema

// RSI-RELEASED-MIGRATION-BEGIN: v127-session-diagnostics-migration
pub(crate) fn apply_v127_migration(store: &Store) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let active_version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if active_version != 126 {
        return Err(DaemonError::Store(format!(
            "V127 requires exact V126 source, found V{active_version}"
        )));
    }

    let existing_objects: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN (
             'session_diagnostics',
             'idx_session_diagnostics_session_id_id',
             'idx_session_diagnostics_coalesce',
             'idx_session_diagnostics_last_seen'
         )",
        [],
        |row| row.get(0),
    )?;
    if existing_objects != 0 {
        return Err(DaemonError::Store(format!(
            "V127 expects diagnostics objects to be absent, found {existing_objects}"
        )));
    }

    tx.execute_batch(SESSION_DIAGNOSTICS_SCHEMA)?;
    tx.execute("PRAGMA user_version = 127", [])?;
    tx.commit()?;
    tracing::info!("V127 migration complete: session diagnostics storage");
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v127-session-diagnostics-migration

#[cfg(test)]
// RSI-RELEASED-MIGRATION-BEGIN: v127-session-diagnostics-catalog
pub(crate) const V127_CATALOG_OBJECTS: [(&str, &str); 4] = [
    ("table", "session_diagnostics"),
    ("index", "idx_session_diagnostics_session_id_id"),
    ("index", "idx_session_diagnostics_coalesce"),
    ("index", "idx_session_diagnostics_last_seen"),
];
// RSI-RELEASED-MIGRATION-END: v127-session-diagnostics-catalog

/// Install the schema in isolated tests.
#[cfg(any(test, feature = "test-seam"))]
pub(crate) fn install_schema(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(SESSION_DIAGNOSTICS_SCHEMA)?;
    Ok(())
}

#[cfg(any(test, feature = "test-seam"))]
impl Store {
    pub fn install_session_diagnostics_schema_for_test(&self) -> Result<()> {
        install_schema(&self.conn)
    }
}

pub use rsid_store_archive::store::session_diagnostics::{
    MAX_SESSION_DIAGNOSTIC_FIELDS_BYTES, MAX_SESSION_DIAGNOSTIC_MESSAGE_BYTES,
    MAX_SESSION_DIAGNOSTIC_PAGE_SIZE, MAX_SESSION_DIAGNOSTICS_GLOBAL,
    MAX_SESSION_DIAGNOSTICS_PER_SESSION, SessionDiagnostics,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LATEST_SCHEMA_VERSION;
    use crate::store::tests::{rewind_store_to_schema_version, schema_version, table_exists};
    use crate::test_support::make_test_session;
    use rsi_common::types::{NewSessionDiagnosticV1, SessionDiagnosticLevelV1};

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn session_diagnostics_v127_migration_installs_and_rewinds_catalog() {
        let directory = tempfile::tempdir().expect("create migration database directory");
        let database = directory.path().join("session-diagnostics-v127.sqlite");
        let store = Store::open(&database).expect("open schema head containing V127");
        let session = make_test_session();
        store.insert_session(&session).expect("seed V127 session");
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_SCHEMA_VERSION);
        assert!(table_exists(&store.conn, "session_diagnostics"));
        (SessionDiagnostics { conn: &store.conn })
            .insert_session_diagnostic(&NewSessionDiagnosticV1 {
                session_id: session.id,
                timestamp: chrono::Utc::now(),
                level: SessionDiagnosticLevelV1::Error,
                message: "persist across reopen".to_string(),
                fields: Some(serde_json::json!({ "source": "fixture" })),
            })
            .expect("populate V127 diagnostics");
        for (object_type, name) in V127_CATALOG_OBJECTS {
            assert_eq!(
                store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type=?1 AND name=?2",
                        (object_type, name),
                        |row| row.get::<_, i64>(0)
                    )
                    .expect("check migrated schema object"),
                1,
                "V127 DDL installs {object_type} {name}"
            );
        }
        drop(store);
        let reopened = Store::open(&database).expect("reopen schema head containing V127");
        assert_eq!(
            reopened
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                .expect("read reopened schema version"),
            version
        );
        assert!(reopened.get_session(session.id).unwrap().is_some());
        let diagnostics = (SessionDiagnostics {
            conn: &reopened.conn,
        })
        .list_session_diagnostics(session.id, None, 10)
        .expect("read populated diagnostics after reopen");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "persist across reopen");
        assert_eq!(
            diagnostics[0].fields,
            Some(serde_json::json!({ "source": "fixture" }))
        );
        rewind_store_to_schema_version(&reopened.conn, 119);
        assert_eq!(schema_version(&reopened.conn), 119);
        assert!(!table_exists(&reopened.conn, "session_diagnostics"));
        drop(reopened);

        let replayed = Store::open(&database).expect("replay V120 through schema head migrations");
        assert_eq!(schema_version(&replayed.conn), LATEST_SCHEMA_VERSION);
        for (object_type, name) in V127_CATALOG_OBJECTS {
            let found: i64 = replayed
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type=?1 AND name=?2",
                    (object_type, name),
                    |row| row.get(0),
                )
                .expect("probe replayed V127 schema object");
            assert_eq!(found, 1, "V127 replay restores {object_type} {name}");
        }
    }
}
