const OPERATOR_MESSAGES_STATE_TABLE: &str = "CREATE TABLE operator_messages (
    id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
    session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(session_id)) REFERENCES sessions(id),
    idempotency_key TEXT NOT NULL CHECK(length(idempotency_key) BETWEEN 1 AND 128),
    content TEXT NOT NULL CHECK(length(content) BETWEEN 1 AND 65536),
    original_content TEXT NOT NULL CHECK(length(original_content) BETWEEN 1 AND 65536),
    state TEXT NOT NULL CHECK(state IN ('queued','dispatching','effect_possible','delivered','withdrawn','uncertain','undeliverable')),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    delivered_at TEXT CHECK(delivered_at IS NULL OR rsi_rfc3339_nanos_is_canonical(delivered_at)),
    undeliverable_reason TEXT CHECK(undeliverable_reason IS NULL OR length(undeliverable_reason) BETWEEN 1 AND 256),
    CHECK((state = 'undeliverable') = (undeliverable_reason IS NOT NULL)),
    UNIQUE(session_id,idempotency_key)
);";

const OPERATOR_MESSAGES_INDEXES: &str =
    "CREATE INDEX operator_messages_fifo ON operator_messages(session_id,state,created_at,id);
CREATE UNIQUE INDEX operator_messages_one_dispatching
    ON operator_messages(session_id) WHERE state IN ('dispatching','effect_possible');";

impl Store {
    fn migrate_v224(&self, version: i32) -> Result<()> {
        if version < 224 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(&format!(
                "DROP INDEX operator_messages_one_dispatching;
                 DROP INDEX operator_messages_fifo;
                 ALTER TABLE operator_messages RENAME TO operator_messages_rebuild_old;
                 {OPERATOR_MESSAGES_STATE_TABLE}
                 INSERT INTO operator_messages (id, session_id, idempotency_key, content, original_content, state, created_at, updated_at, delivered_at)
                   SELECT id, session_id, idempotency_key, content, original_content, state, created_at, updated_at, delivered_at
                   FROM operator_messages_rebuild_old ORDER BY rowid;
                 DROP TABLE operator_messages_rebuild_old;
                 {OPERATOR_MESSAGES_INDEXES}"
            ))?;
            tx.pragma_update(None, "user_version", 224)?;
            tx.commit()?;
        }
        Ok(())
    }
}
