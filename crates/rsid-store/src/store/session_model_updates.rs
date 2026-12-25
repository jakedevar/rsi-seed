use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::{Transaction, TransactionBehavior};

// RSI-RELEASED-MIGRATION-BEGIN: v132-session-model-updates-schema
const SESSION_MODEL_UPDATES_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS session_model_updates (
        id TEXT PRIMARY KEY CHECK (length(id) = 36),
        session_id TEXT NOT NULL REFERENCES sessions(id),
        idempotency_key TEXT NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 128),
        expected_model_invocation_id TEXT NOT NULL CHECK (length(expected_model_invocation_id) = 36),
        new_model TEXT NOT NULL CHECK (length(new_model) BETWEEN 1 AND 256),
        new_effort TEXT,
        state TEXT NOT NULL CHECK (state IN ('queued', 'applied', 'superseded', 'stale')),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        applied_at TEXT,
        UNIQUE (session_id, idempotency_key),
        CHECK ((state = 'applied' AND applied_at IS NOT NULL)
            OR (state != 'applied' AND applied_at IS NULL))
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_session_model_updates_one_queued
        ON session_model_updates(session_id) WHERE state = 'queued';
    CREATE INDEX IF NOT EXISTS idx_session_model_updates_session_created
        ON session_model_updates(session_id, created_at, id);
";
// RSI-RELEASED-MIGRATION-END: v132-session-model-updates-schema

// RSI-RELEASED-MIGRATION-BEGIN: v132-session-model-updates-migration
pub(crate) fn apply_v132_migration(store: &Store) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let active_version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if active_version != 131 {
        return Err(DaemonError::Store(format!(
            "V132 requires exact V131 source, found V{active_version}"
        )));
    }

    let existing_objects: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN (
             'session_model_updates',
             'idx_session_model_updates_one_queued',
             'idx_session_model_updates_session_created'
         )",
        [],
        |row| row.get(0),
    )?;
    if existing_objects != 0 {
        return Err(DaemonError::Store(format!(
            "V132 expects model update objects to be absent, found {existing_objects}"
        )));
    }

    tx.execute_batch(SESSION_MODEL_UPDATES_SCHEMA)?;
    tx.execute("PRAGMA user_version = 132", [])?;
    tx.commit()?;
    tracing::info!("V132 migration complete: queued session model updates");
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: v132-session-model-updates-migration

#[cfg(test)]
// RSI-RELEASED-MIGRATION-BEGIN: v132-session-model-updates-catalog
pub(crate) const V132_CATALOG_OBJECTS: [(&str, &str); 3] = [
    ("index", "idx_session_model_updates_one_queued"),
    ("index", "idx_session_model_updates_session_created"),
    ("table", "session_model_updates"),
];
// RSI-RELEASED-MIGRATION-END: v132-session-model-updates-catalog

pub use rsid_store_archive::store::session_model_updates::{
    AppliedSessionModelUpdate, SessionModelUpdateReceipt, SessionModelUpdates,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_test_session;
    use rsi_common::types::{SessionProvider, SessionStatus};
    use rusqlite::params;
    use uuid::Uuid;

    fn store_with_running_session() -> (tempfile::TempDir, Store, Uuid, Uuid) {
        store_with_running_provider(SessionProvider::Codex)
    }

    fn store_with_running_provider(
        provider: SessionProvider,
    ) -> (tempfile::TempDir, Store, Uuid, Uuid) {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open_test_fixture(&dir.path().join("model-updates.db"))
            .expect("open test store");
        let invocation_id = Uuid::new_v4();
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        session.model = Some(
            match provider {
                SessionProvider::Antigravity => "gemini-3.6-flash",
                _ => "claude-sonnet-4-5",
            }
            .to_string(),
        );
        session.provider = provider;
        session.project_id = None;
        store.insert_session(&session).expect("insert test session");
        store
            .set_session_model_invocation(session.id, Some(invocation_id))
            .expect("set invocation fence");
        (dir, store, session.id, invocation_id)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn v132_migration_recreates_the_pinned_catalog() {
        let (_dir, store, _session_id, _invocation_id) = store_with_running_session();
        store
            .conn
            .execute_batch(
                "DROP INDEX idx_session_model_updates_one_queued;
                 DROP INDEX idx_session_model_updates_session_created;
                 DROP TABLE session_model_updates;
                 PRAGMA user_version = 131;",
            )
            .expect("rewind V132 fixture");

        apply_v132_migration(&store).expect("replay V132 migration");
        for (kind, name) in V132_CATALOG_OBJECTS {
            let count: i64 = store
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
                    params![kind, name],
                    |row| row.get(0),
                )
                .expect("query V132 catalog object");
            assert_eq!(count, 1, "V132 installs {kind} {name}");
        }
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read schema version");
        assert_eq!(version, 132);
    }
}
