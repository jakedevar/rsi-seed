// rsi-migration: additive
/// #4056: `rolling_queue_events` had only `rolling_queue_events_by_batch`, so every
/// `WHERE entry_id=? [AND kind=?] [AND id>?]` read (the bounded-QA landing and
/// dispatch reads, the restart and remote-read requeue counts, the held/finished
/// guards) scanned the whole append-only table. `(entry_id, kind, id)` serves the
/// equality prefix, the optional kind filter and the `MAX(id)` / `ORDER BY id DESC
/// LIMIT 1` tails from the index alone. Rows are never rewritten and the build is
/// one pass over the table. `IF NOT EXISTS` only makes a store that already holds
/// an index of this name (created by hand) a no-op; replay is guarded by `user_version`.
impl Store {
    fn migrate_v191(&self, version: i32) -> Result<()> {
        if version < 191 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS rolling_queue_events_by_entry
                    ON rolling_queue_events(entry_id, kind, id);",
            )?;
            tx.pragma_update(None, "user_version", 191)?;
            tx.commit()?;
        }
        Ok(())
    }
}
