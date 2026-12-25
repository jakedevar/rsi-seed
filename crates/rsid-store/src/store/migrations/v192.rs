// rsi-migration: additive
/// #910 / #876 S1: inert optional Issue-label condition metadata. Legacy rows
/// remain NULL; text, attribution, replay digests and audit rows are untouched.
/// Interpretation belongs to the strict internal typed reader. No public
/// authoring or delivery path is enabled by this foundation.
impl Store {
    fn migrate_v192(&self, version: i32) -> Result<()> {
        if version < 192 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "ALTER TABLE standing_directives ADD COLUMN issue_condition_json TEXT;",
            )?;
            tx.pragma_update(None, "user_version", 192)?;
            tx.commit()?;
        }
        Ok(())
    }
}
