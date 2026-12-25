// rsi-migration: additive
// Hub #7221 (#1351): red scent. One append-only fact per sighting of a test on
// a `scoped_test` receipt or a merge gate: red or green, the source that saw it,
// and (for a rolling-base sighting) the rolling commit. The export to a scoped
// run and the receipt annotation are derived from these rows inside a 24 h
// window; nothing here is a verdict. A new table only: no existing row or
// object changes. Replay-safe over a rewound user_version: IF NOT EXISTS.
impl Store {
    fn migrate_v208(&self, version: i32) -> Result<()> {
        if version < 208 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS test_red_sightings (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     project_id TEXT NOT NULL,
                     test_id TEXT NOT NULL,
                     source TEXT NOT NULL
                       CHECK (source IN ('worker_receipt', 'base_run', 'gate_base_red')),
                     result TEXT NOT NULL CHECK (result IN ('red', 'green')),
                     rolling_sha TEXT,
                     session_id TEXT,
                     evidence_id TEXT NOT NULL,
                     observed_at TEXT NOT NULL,
                     CHECK ((source = 'worker_receipt') = (rolling_sha IS NULL)),
                     CHECK (source <> 'gate_base_red' OR result = 'red'),
                     CHECK (source <> 'worker_receipt' OR result = 'red')
                 );
                 CREATE UNIQUE INDEX IF NOT EXISTS test_red_sightings_evidence
                     ON test_red_sightings(evidence_id, test_id, source, result);
                 CREATE INDEX IF NOT EXISTS test_red_sightings_project_time
                     ON test_red_sightings(project_id, observed_at);",
            )?;
            tx.pragma_update(None, "user_version", 208)?;
            tx.commit()?;
        }
        Ok(())
    }
}
