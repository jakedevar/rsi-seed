impl Store {
    fn migrate_v236(&self, version: i32) -> Result<()> {
        if version < 236 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(&tx, "sessions", "provider_model_mismatch_json", "TEXT")?;
            tx.pragma_update(None, "user_version", 236)?;
            tx.commit()?;
        }
        Ok(())
    }
}
