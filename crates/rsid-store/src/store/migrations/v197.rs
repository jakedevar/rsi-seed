// rsi-migration: additive
/// `session_ticket_budgets` probes one session's lifecycle operations on every
/// lifecycle admission, under the Store lock, and `harness_manager_v2_operations`
/// had no index on `target_session_id`: the planner built an automatic index or
/// scanned the table, payload rows included, for each probe. The partial index
/// holds only the lifecycle rows that name a target. Rows are never deleted and the
/// build is one pass over the table. `IF NOT EXISTS` only makes a store that already
/// holds an index of this name (created by hand) a no-op; replay is guarded by
/// `user_version`.
impl Store {
    fn migrate_v197(&self, version: i32) -> Result<()> {
        if version < 197 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS harness_manager_v2_operation_lifecycle_target
                    ON harness_manager_v2_operations(target_session_id)
                    WHERE kind='lifecycle_action' AND target_session_id IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 197)?;
            tx.commit()?;
        }
        Ok(())
    }
}
