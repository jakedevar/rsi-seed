// rsi-migration: additive
// #6543: two Store-lock holders read `model_invocations` row by row.
// The OpenRouter spend read (openrouter_spend.rs:142) found the invocations
// settled since the last usage probe by walking the session index over every
// row (~80k cold pages on the live hub): index `completed_at` so it seeks the
// few rows since the probe. Model admission (model_control/mod.rs:884) sums a
// manager's historical per-invocation cost over every invocation of thousands
// of lineage sessions (~57k pages per read, twice per admission): a covering
// index by session carries every column that per-session cost window reads,
// so it reads index pages only. `status` sits right after the admission so
// the running-invocation EXISTS checks still seek it. No row changes.
// Replay-safe over a rewound user_version: IF NOT EXISTS.
impl Store {
    fn migrate_v204(&self, version: i32) -> Result<()> {
        if version < 204 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS model_invocations_completed_at
                   ON model_invocations(completed_at);
                 CREATE INDEX IF NOT EXISTS model_invocations_session_cost
                   ON model_invocations(session_id,admission_status,status,purpose,
                     created_at,id,estimated_cost_usd,provider,model);",
            )?;
            tx.pragma_update(None, "user_version", 204)?;
            tx.commit()?;
        }
        Ok(())
    }
}
