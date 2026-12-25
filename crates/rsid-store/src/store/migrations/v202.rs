// rsi-migration: additive
// #6423: the scheduler's provider-window release pass read
// `harness_manager_v2_events` by project and filtered `kind` / `record_key` /
// the payload id on every row (~172k rows for the hub project) once per held
// wake, and scanned the whole table for unmanaged wakes, all under the Store
// lock. Index only the provider-window kinds (a few dozen rows) so each lookup
// seeks, and index the completed lifecycle turns the capacity probe reads by
// `completed_at`. Partial indexes keep every other event write free of the
// cost. No row changes. Replay-safe over a rewound user_version: IF NOT EXISTS.
impl Store {
    fn migrate_v202(&self, version: i32) -> Result<()> {
        if version < 202 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS harness_manager_v2_events_provider_window
                   ON harness_manager_v2_events(kind,project_id,record_key)
                   WHERE kind LIKE 'provider_window_%';
                 CREATE INDEX IF NOT EXISTS model_invocations_completed_lifecycle
                   ON model_invocations(completed_at)
                   WHERE invocation_kind='session_lifecycle' AND status='completed'
                     AND error_class IS NULL AND session_id IS NOT NULL;",
            )?;
            tx.pragma_update(None, "user_version", 202)?;
            tx.commit()?;
        }
        Ok(())
    }
}
