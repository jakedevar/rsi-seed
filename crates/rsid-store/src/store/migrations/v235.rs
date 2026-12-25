impl Store {
    fn migrate_v235(&self, version: i32) -> Result<()> {
        if version < 235 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS satellite_receiver_inbox_bound_project
                 ON satellite_receiver_inbox(local_project_id, local_session_id)
                 WHERE state='bound' AND local_session_id IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 235)?;
            tx.commit()?;
        }
        Ok(())
    }
}
