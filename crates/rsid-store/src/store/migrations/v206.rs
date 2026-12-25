// rsi-migration: contract
// Hub #6143: a resumed Harness reviewer's continuation root settles `completed`
// after its first model request, with later requests admitted as
// `session.harness.turn` children of it. The review forward trigger admitted a
// rebind only to a `running` root, so a reconcile pass that landed after the
// root settled could never rebind. Replace ONLY that trigger with the exact
// predecessor text plus one widened clause: the new root is `running`, or
// `completed` with an admitted `session.harness.turn` child in the same
// session. No row, table or other object changes.
impl Store {
    fn migrate_v206(&self, version: i32) -> Result<()> {
        if version < 206 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let live: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if live != 206 - 1 {
                return Err(DaemonError::Store(format!(
                    "V206 requires its immediate predecessor, found V{live}"
                )));
            }
            manager_review_continuation::apply_forward_widening(&tx)?;
            tx.pragma_update(None, "user_version", 206)?;
            manager_review_continuation::validate_widened_catalog(&tx)?;
            tx.commit()?;
        }
        Ok(())
    }
}
