// #9441: the background-helper sweep read every helper-purpose invocation row under the Store lock; a partial index over live admitted rows bounds it.
impl Store {
    fn migrate_v237(&self, version: i32) -> Result<()> {
        if version < 237 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_model_invocations_live_admitted
                   ON model_invocations(created_at)
                   WHERE admission_status='admitted' AND status IN ('running','cancellation_requested');",
            )?;
            tx.pragma_update(None, "user_version", 237)?;
            tx.commit()?;
        }
        Ok(())
    }
}
