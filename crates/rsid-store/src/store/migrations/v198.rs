// rsi-migration: additive
/// #6018: an operator to-do may carry an ordered list of shell command lines the
/// operator runs with one approval (`rsi todo run`). `commands_json` is NULL for
/// every existing row (prose only, not runnable) and otherwise a JSON array of
/// strings; `rsi_common::operator_todos::validate_commands` bounds and screens the
/// list (count, length, printable characters, no secret-shaped text) before the
/// store writes it. The daemon never executes the commands. Only the row gains a
/// column, so the identity trigger and the closed-row trigger keep their meaning:
/// a closed row, its commands included, never changes.
impl Store {
    fn migrate_v198(&self, version: i32) -> Result<()> {
        if version < 198 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch("ALTER TABLE operator_todos ADD COLUMN commands_json TEXT CHECK(commands_json IS NULL OR (json_valid(commands_json) AND json_type(commands_json)='array'));")?;
            tx.pragma_update(None, "user_version", 198)?;
            tx.commit()?;
        }
        Ok(())
    }
}
