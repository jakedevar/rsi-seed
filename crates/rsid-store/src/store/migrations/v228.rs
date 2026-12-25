// #8536: the statement pass reads queue history by project and time; both indexes are partial so older reads keep their plans.
impl Store {
    fn migrate_v228(&self, version: i32) -> Result<()> {
        if version < 228 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS rolling_queue_settled_project_finished
                   ON rolling_queue_entries(project_id,finished_at,state,enqueued_at)
                   WHERE state IN ('published','refused');
                 CREATE INDEX IF NOT EXISTS rolling_queue_events_qa_finished_at
                   ON rolling_queue_events(at,entry_id)
                   WHERE kind='bounded_qa_finished' AND at IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 228)?;
            tx.commit()?;
        }
        Ok(())
    }
}
