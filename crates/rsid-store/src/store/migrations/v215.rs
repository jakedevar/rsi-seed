impl Store {
    fn migrate_v215(&self, version: i32) -> Result<()> {
        if version < 215 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS canvas_items (
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    id TEXT NOT NULL UNIQUE CHECK(rsi_uuid_is_canonical(id)),
                    project_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(project_id)),
                    source_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(source_session_id)),
                    issue_id TEXT CHECK(issue_id IS NULL OR rsi_uuid_is_canonical(issue_id)),
                    idempotency_key TEXT NOT NULL CHECK(rsi_uuid_is_canonical(idempotency_key)),
                    conversation_event_id INTEGER NOT NULL UNIQUE CHECK(conversation_event_id > 0),
                    kind TEXT NOT NULL CHECK(kind IN ('html','graph3d')),
                    version INTEGER NOT NULL CHECK(version = 1),
                    title TEXT,
                    title_sha256 TEXT NOT NULL CHECK(length(title_sha256) = 64),
                    byte_length INTEGER NOT NULL CHECK(byte_length BETWEEN 0 AND 524288),
                    sha256 TEXT NOT NULL CHECK(length(sha256) = 64),
                    payload BLOB,
                    created_at TEXT NOT NULL CHECK(length(created_at) = 30),
                    deleted_at TEXT CHECK(deleted_at IS NULL OR length(deleted_at) = 30),
                    UNIQUE(source_session_id, idempotency_key),
                    CHECK(
                        (deleted_at IS NULL AND title IS NOT NULL
                         AND length(CAST(title AS BLOB)) BETWEEN 1 AND 160
                         AND typeof(payload) = 'blob' AND length(payload) = byte_length)
                        OR (deleted_at IS NOT NULL AND title IS NULL AND payload IS NULL)
                    )
                );
                CREATE INDEX IF NOT EXISTS canvas_project_history
                    ON canvas_items(project_id, sequence DESC) WHERE deleted_at IS NULL;
                CREATE INDEX IF NOT EXISTS canvas_source_history
                    ON canvas_items(source_session_id, sequence DESC);
                CREATE TABLE IF NOT EXISTS canvas_usage (
                    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                    active_bytes INTEGER NOT NULL CHECK(active_bytes BETWEEN 0 AND 1073741824)
                );
                INSERT OR IGNORE INTO canvas_usage(singleton, active_bytes) VALUES (1, 0);",
            )?;
            tx.pragma_update(None, "user_version", 215)?;
            tx.commit()?;
        }
        Ok(())
    }
}
