impl Store {
    fn migrate_v223(&self, version: i32) -> Result<()> {
        if version < 223 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS topology_attempt_retention (
                    attempt_id TEXT PRIMARY KEY REFERENCES topology_node_attempts(id) ON DELETE RESTRICT,
                    retained_locally_json TEXT NOT NULL
                        CHECK(json_valid(retained_locally_json) AND json_type(retained_locally_json)='object'),
                    recorded_at TEXT NOT NULL);",
            )?;
            tx.pragma_update(None, "user_version", 223)?;
            tx.commit()?;
        }
        Ok(())
    }
}
