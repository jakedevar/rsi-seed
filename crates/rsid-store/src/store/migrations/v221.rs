impl Store {
    fn migrate_v221(&self, version: i32) -> Result<()> {
        if version < 221 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE provider_rate_limit_windows_rebuild (
                    provider TEXT NOT NULL,
                    account_id TEXT NOT NULL CHECK(account_id = 'default' OR rsi_uuid_is_canonical(account_id)),
                    window_key TEXT NOT NULL,
                    utilization REAL NOT NULL,
                    resets_at_epoch INTEGER,
                    status TEXT,
                    rate_limit_type TEXT,
                    overage_status TEXT,
                    is_using_overage INTEGER NOT NULL DEFAULT 0,
                    observed_at TEXT NOT NULL,
                    observed_session_id TEXT REFERENCES sessions(id),
                    PRIMARY KEY (provider, account_id, window_key)
                );
                INSERT INTO provider_rate_limit_windows_rebuild (
                    provider, account_id, window_key, utilization, resets_at_epoch, status,
                    rate_limit_type, overage_status, is_using_overage, observed_at, observed_session_id
                )
                SELECT provider, 'default', window_key, utilization, resets_at_epoch, status,
                       rate_limit_type, overage_status, is_using_overage, observed_at, observed_session_id
                FROM provider_rate_limit_windows;
                DROP TABLE provider_rate_limit_windows;
                ALTER TABLE provider_rate_limit_windows_rebuild RENAME TO provider_rate_limit_windows;",
            )?;
            tx.pragma_update(None, "user_version", 221)?;
            tx.commit()?;
        }
        Ok(())
    }
}
