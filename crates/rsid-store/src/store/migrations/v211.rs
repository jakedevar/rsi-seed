// #7763: additive; cache writes by TTL on the ledger row, and the session split at a resume admission as baselines.
impl Store {
    fn migrate_v211(&self, version: i32) -> Result<()> {
        if version < 211 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(
                &tx,
                "model_invocations",
                "cache_creation_5m_tokens",
                "INTEGER",
            )?;
            add_column_if_not_exists_tx(
                &tx,
                "model_invocations",
                "cache_creation_1h_tokens",
                "INTEGER",
            )?;
            add_column_if_not_exists_tx(
                &tx,
                "model_invocations",
                "baseline_cache_creation_5m_tokens",
                "INTEGER",
            )?;
            add_column_if_not_exists_tx(
                &tx,
                "model_invocations",
                "baseline_cache_creation_1h_tokens",
                "INTEGER",
            )?;
            tx.pragma_update(None, "user_version", 211)?;
            tx.commit()?;
        }
        Ok(())
    }
}
