// #9289: replace only the hub #6143 forward trigger with its Local-widened text; no row, table or other catalog object changes.
impl Store {
    fn migrate_v234(&self, version: i32) -> Result<()> {
        if version < 234 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let live: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if live != 234 - 1 {
                return Err(DaemonError::Store(format!(
                    "V234 requires its immediate predecessor, found V{live}"
                )));
            }
            manager_review_turn_purposes::apply_local_widening(&tx)?;
            tx.pragma_update(None, "user_version", 234)?;
            manager_review_turn_purposes::validate_local_turn_catalog(&tx)?;
            tx.commit()?;
        }
        Ok(())
    }
}
