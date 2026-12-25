impl Store {
    fn migrate_v216(&self, version: i32) -> Result<()> {
        if version < 216 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS canvas_delete_receipts (
                    project_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(project_id)),
                    idempotency_key TEXT NOT NULL CHECK(rsi_uuid_is_canonical(idempotency_key)),
                    item_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(item_id)),
                    deleted_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(deleted_at)),
                    deduplicated INTEGER NOT NULL CHECK(deduplicated IN (0, 1)),
                    PRIMARY KEY(project_id, idempotency_key)
                );",
            )?;
            tx.pragma_update(None, "user_version", 216)?;
            tx.commit()?;
        }
        Ok(())
    }
}
