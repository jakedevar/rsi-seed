impl Store {
    fn migrate_v213(&self, version: i32) -> Result<()> {
        if version < 213 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS issues_remote_updated_seek ON issues(project_id, updated_at DESC, display_number, id);
                 CREATE INDEX IF NOT EXISTS issues_remote_priority_seek ON issues(project_id, (priority IS NULL), COALESCE(priority, 0), display_number, id);",
            )?;
            tx.pragma_update(None, "user_version", 213)?;
            tx.commit()?;
        }
        Ok(())
    }
}
