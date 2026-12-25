const VARIANT_DECIDER_COLUMN: &str = "TEXT CHECK(decided_by_session_id IS NULL OR \
     (length(decided_by_session_id) = 36 AND decided_by_session_id = lower(decided_by_session_id)))";

impl Store {
    fn migrate_v227(&self, version: i32) -> Result<()> {
        if version < 227 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(
                &tx,
                "topology_variants",
                "decided_by_session_id",
                VARIANT_DECIDER_COLUMN,
            )?;
            tx.pragma_update(None, "user_version", 227)?;
            tx.commit()?;
        }
        Ok(())
    }
}
