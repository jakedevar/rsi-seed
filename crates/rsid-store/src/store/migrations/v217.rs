impl Store {
    fn migrate_v217(&self, version: i32) -> Result<()> {
        if version < 217 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS consult_deliveries (
                    consult TEXT PRIMARY KEY REFERENCES consult_requests(id),
                    inputs_json TEXT CHECK(inputs_json IS NULL OR json_valid(inputs_json)),
                    settled_at TEXT,
                    note_visible INTEGER NOT NULL DEFAULT 0 CHECK(note_visible IN (0,1)),
                    refusal TEXT,
                    billing_evidence TEXT UNIQUE,
                    reconciled_at TEXT
                 );
                 CREATE INDEX IF NOT EXISTS consult_issue_notes
                    ON consult_requests(project,note_issue,created_at DESC,id);",
            )?;
            tx.pragma_update(None, "user_version", 217)?;
            tx.commit()?;
        }
        Ok(())
    }
}
