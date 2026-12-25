impl Store {
    fn migrate_v212(&self, version: i32) -> Result<()> {
        if version < 212 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS operator_todos_open_seek ON operator_todos(priority, created_at DESC, id) WHERE status='open';
                 CREATE INDEX IF NOT EXISTS operator_todos_closed_seek ON operator_todos(closed_at DESC, id) WHERE status<>'open';",
            )?;
            tx.pragma_update(None, "user_version", 212)?;
            tx.commit()?;
        }
        Ok(())
    }
}
