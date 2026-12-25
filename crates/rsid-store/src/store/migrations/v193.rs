// rsi-migration: additive
/// #4452 S2: the gate a queue entry is published through and the Cargo package
/// selection a generic Cargo source is recorded with. Every existing row reads
/// as `rsi` with no selection; a selection is only ever stored on a
/// `generic_cargo` row. The rest of the cross-column rule (no RSI filters or
/// fix claims on a generic row) is checked by the store in Rust, in the
/// writing transaction.
impl Store {
    fn migrate_v193(&self, version: i32) -> Result<()> {
        if version < 193 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "ALTER TABLE rolling_queue_entries ADD COLUMN gate TEXT NOT NULL DEFAULT 'rsi' CHECK(gate IN ('rsi','generic_cargo'));
                 ALTER TABLE rolling_queue_entries ADD COLUMN cargo_selection_json TEXT CHECK(cargo_selection_json IS NULL OR (gate='generic_cargo' AND json_valid(cargo_selection_json)));",
            )?;
            tx.pragma_update(None, "user_version", 193)?;
            tx.commit()?;
        }
        Ok(())
    }
}
