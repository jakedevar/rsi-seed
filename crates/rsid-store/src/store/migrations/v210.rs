// rsi-migration: additive
/// #7504: the front of each Harness model request on its ledger row: the number
/// of tools, the bytes of their definitions as sent, a fingerprint of the system
/// prompt, ordered tools, tool choice and effort, the reason the front changed
/// since the run's previous request, (only on a changed row) the ordered tool
/// names, and the names of the tools the response called. Observation only:
/// admission, settlement, cost and routing never read them. Every existing row
/// reads as not recorded. Plain nullable columns, so adding them rewrites no row
/// of the large ledger table. Replay-safe over a rewound user_version: each
/// column is added only when absent. Each call names its column and type as
/// literals so the gate-permit spine scanner can prove the dynamic SQL writes
/// neither protected table.
impl Store {
    fn migrate_v210(&self, version: i32) -> Result<()> {
        if version < 210 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "tool_count", "INTEGER")?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "tool_spec_bytes", "INTEGER")?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "front_fingerprint", "TEXT")?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "front_change", "TEXT")?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "front_tool_names_json", "TEXT")?;
            add_column_if_not_exists_tx(&tx, "model_invocations", "called_tools_json", "TEXT")?;
            tx.pragma_update(None, "user_version", 210)?;
            tx.commit()?;
        }
        Ok(())
    }
}
