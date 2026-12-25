// #9254: typed known-red policy (fail-safe mark, recording time) and its renewal history, read by the qa_deployable mark.
impl Store {
    fn migrate_v233(&self, version: i32) -> Result<()> {
        if version < 233 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS qa_known_red_policy (project_id TEXT NOT NULL, owner_issue INTEGER NOT NULL CHECK(owner_issue > 0), test_id TEXT NOT NULL CHECK(length(test_id) > 0), fails_safe INTEGER NOT NULL CHECK(fails_safe IN (0,1)), reason TEXT NOT NULL CHECK(length(reason) > 0), set_by_session TEXT NOT NULL, recorded_at TEXT NOT NULL, PRIMARY KEY(project_id, owner_issue, test_id)) WITHOUT ROWID; CREATE TABLE IF NOT EXISTS qa_known_red_renewals (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL, owner_issue INTEGER NOT NULL, test_id TEXT NOT NULL, manager_session TEXT NOT NULL, reason TEXT NOT NULL CHECK(length(reason) > 0), renewed_at TEXT NOT NULL); CREATE INDEX IF NOT EXISTS qa_known_red_renewals_entry ON qa_known_red_renewals(project_id, owner_issue, test_id, id); PRAGMA user_version = 233;",
            )?;
            tx.commit()?;
        }
        Ok(())
    }
}
