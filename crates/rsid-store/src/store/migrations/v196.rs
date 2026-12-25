// rsi-migration: additive
/// #5645: fixed-slot telemetry rings, overwritten in place without deleting
/// rows. The singleton keeps the latest dip even after its hourly slot expires.
impl Store {
    fn migrate_v196(&self, version: i32) -> Result<()> {
        if version < 196 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE disk_reserve_state (
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    last_sample_at TEXT,
                    coverage_since TEXT,
                    last_dip_at TEXT,
                    last_free_bytes INTEGER,
                    next_hold_slot INTEGER NOT NULL DEFAULT 0 CHECK(next_hold_slot BETWEEN 0 AND 1023),
                    quarantine_bytes INTEGER,
                    quarantine_complete INTEGER NOT NULL DEFAULT 0,
                    quarantine_sampled_at TEXT
                );
                INSERT INTO disk_reserve_state(id) VALUES(1);
                CREATE TABLE disk_reserve_hours (
                    slot INTEGER PRIMARY KEY CHECK(slot BETWEEN 0 AND 719),
                    hour_start TEXT NOT NULL,
                    first_sample_at TEXT NOT NULL,
                    last_sample_at TEXT NOT NULL,
                    minimum_free_bytes INTEGER NOT NULL CHECK(minimum_free_bytes>=0),
                    sample_count INTEGER NOT NULL CHECK(sample_count>0),
                    coverage_gap INTEGER NOT NULL CHECK(coverage_gap IN (0,1))
                );
                CREATE TABLE disk_reserve_job_holds (
                    slot INTEGER PRIMARY KEY CHECK(slot BETWEEN 0 AND 1023),
                    job_id TEXT NOT NULL UNIQUE CHECK(rsi_uuid_is_canonical(job_id)),
                    owner_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(owner_session_id)),
                    first_held_at TEXT NOT NULL,
                    last_held_at TEXT NOT NULL,
                    hold_json TEXT NOT NULL CHECK(json_valid(hold_json))
                );",
            )?;
            tx.pragma_update(None, "user_version", 196)?;
            tx.commit()?;
        }
        Ok(())
    }
}
