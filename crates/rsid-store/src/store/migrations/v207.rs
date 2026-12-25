// rsi-migration: additive
/// #7219: what the queue recorded about an entry's source at enqueue (the
/// producing session, its `scoped_test` receipt, the changed files, line counts
/// and crates), as one JSON document. Observation only: nothing in admission,
/// batching, filters, the gate or publication reads it. Every existing row reads
/// as no record. A new nullable column keeps the bulky document out of the
/// `test_filters_json` pages the claim and QA scans read. Replay-safe over a
/// rewound user_version: the column is added only when absent.
const QUEUE_PROVENANCE_COLUMN: &str =
    "TEXT CHECK(provenance_json IS NULL OR json_valid(provenance_json))";

impl Store {
    fn migrate_v207(&self, version: i32) -> Result<()> {
        if version < 207 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(
                &tx,
                "rolling_queue_entries",
                "provenance_json",
                QUEUE_PROVENANCE_COLUMN,
            )?;
            tx.pragma_update(None, "user_version", 207)?;
            tx.commit()?;
        }
        Ok(())
    }
}
