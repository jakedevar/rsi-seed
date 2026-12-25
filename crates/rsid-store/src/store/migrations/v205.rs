// rsi-migration: additive
// #1023 (hub #7083): a parked worker's queued agent mail is rendered into the
// user turn that resumes it (#1020) but stays `queued` for the PostToolUse
// hook, so settlement could not know the worker had already seen it and the
// sender's receipt contradicted what the worker acted on. One typed fact per
// (message, wake job) records "rendered_in_resume_turn" once the resume turn
// was actually delivered. A new table only: no existing row or object changes.
// Replay-safe over a rewound user_version: IF NOT EXISTS.
impl Store {
    fn migrate_v205(&self, version: i32) -> Result<()> {
        if version < 205 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS resume_turn_mail_renderings (
                     message_id TEXT NOT NULL
                       REFERENCES agent_messages(id) ON DELETE RESTRICT,
                     wake_job_id TEXT NOT NULL,
                     delivery_session_id TEXT NOT NULL,
                     rendered_at TEXT NOT NULL,
                     PRIMARY KEY(message_id, wake_job_id)
                 ) WITHOUT ROWID;",
            )?;
            tx.pragma_update(None, "user_version", 205)?;
            tx.commit()?;
        }
        Ok(())
    }
}
