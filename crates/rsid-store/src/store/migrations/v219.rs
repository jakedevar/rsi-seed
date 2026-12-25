impl Store {
    fn migrate_v219(&self, version: i32) -> Result<()> {
        if version < 219 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS sandbox_published_tips (
                    custody_id TEXT NOT NULL REFERENCES sandbox_custody_roots(custody_id) ON DELETE RESTRICT,
                    sequence INTEGER NOT NULL CHECK (sequence > 0), owner_session_id TEXT NOT NULL,
                    commit_id TEXT NOT NULL CHECK (length(commit_id) = 40 AND commit_id NOT GLOB '*[^0-9a-f]*'),
                    source_commit TEXT NOT NULL, recorded_at TEXT NOT NULL,
                    PRIMARY KEY (custody_id, sequence), UNIQUE (custody_id, commit_id));",
            )?;
            tx.pragma_update(None, "user_version", 219)?;
            tx.commit()?;
        }
        Ok(())
    }
}
