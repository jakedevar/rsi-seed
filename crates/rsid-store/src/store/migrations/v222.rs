// #7218: additive; one new table, no existing row or object changes.
impl Store {
    fn migrate_v222(&self, version: i32) -> Result<()> {
        if version < 222 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS decision_log (
                     id TEXT PRIMARY KEY NOT NULL CHECK(length(id) = 36 AND id = lower(id)),
                     kind TEXT NOT NULL CHECK(length(kind) BETWEEN 1 AND 64),
                     project_id TEXT NOT NULL CHECK(length(project_id) = 36),
                     subject_key TEXT NOT NULL CHECK(length(subject_key) BETWEEN 1 AND 128),
                     state_json TEXT NOT NULL
                       CHECK(json_valid(state_json) AND length(CAST(state_json AS BLOB)) <= 65536),
                     state_digest TEXT NOT NULL CHECK(state_digest GLOB 'sha256:*'),
                     mode TEXT NOT NULL CHECK(mode IN ('off','shadow','act')),
                     holdout INTEGER NOT NULL CHECK(holdout IN (0,1)),
                     action TEXT NOT NULL CHECK(length(action) BETWEEN 1 AND 64),
                     action_issue_id TEXT,
                     model TEXT,
                     endpoint TEXT,
                     answer_json TEXT CHECK(answer_json IS NULL OR json_valid(answer_json)),
                     band TEXT CHECK(band IS NULL OR band IN ('attach','related','file')),
                     failure TEXT CHECK(failure IS NULL OR length(failure) <= 64),
                     latency_ms INTEGER,
                     input_tokens INTEGER,
                     cost_usd REAL,
                     answered_at TEXT,
                     outcome TEXT,
                     outcome_note TEXT,
                     outcome_at TEXT,
                     created_at TEXT NOT NULL,
                     UNIQUE(kind, subject_key)
                 );
                 CREATE INDEX IF NOT EXISTS decision_log_by_kind_time
                     ON decision_log(kind, created_at);
                 CREATE TRIGGER IF NOT EXISTS decision_log_no_delete
                 BEFORE DELETE ON decision_log
                 BEGIN
                     SELECT RAISE(ABORT, 'decision_log rows are never deleted');
                 END;",
            )?;
            tx.pragma_update(None, "user_version", 222)?;
            tx.commit()?;
        }
        Ok(())
    }
}
