impl Store {
    fn migrate_v220(&self, version: i32) -> Result<()> {
        if version < 220 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS provider_accounts (
                    id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(id)),
                    provider TEXT NOT NULL CHECK(provider IN ('claude', 'codex')),
                    label TEXT NOT NULL COLLATE NOCASE
                        CHECK(length(label) BETWEEN 1 AND 40 AND label NOT GLOB '*[^a-zA-Z0-9_-]*'),
                    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 2147483647),
                    home_dir BLOB NOT NULL CHECK(typeof(home_dir) = 'blob'),
                    fingerprint TEXT,
                    enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
                    is_default INTEGER NOT NULL CHECK(is_default IN (0, 1)),
                    state TEXT NOT NULL DEFAULT 'unknown'
                        CHECK(state IN ('logged_in', 'logged_out', 'revoked', 'mismatch', 'unknown')),
                    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
                    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
                    tombstoned_at TEXT CHECK(rsi_rfc3339_nanos_is_canonical(tombstoned_at)),
                    CHECK(is_default = 0 OR (enabled = 1 AND tombstoned_at IS NULL)),
                    CHECK(is_default = 1 OR label <> 'default')
                );
                CREATE UNIQUE INDEX IF NOT EXISTS provider_accounts_default
                    ON provider_accounts(provider) WHERE is_default = 1;
                CREATE UNIQUE INDEX IF NOT EXISTS provider_accounts_active_label
                    ON provider_accounts(provider, label) WHERE tombstoned_at IS NULL;
                CREATE UNIQUE INDEX IF NOT EXISTS provider_accounts_active_ordinal
                    ON provider_accounts(provider, ordinal) WHERE tombstoned_at IS NULL;
                CREATE TABLE IF NOT EXISTS session_account_bindings (
                    session_id TEXT NOT NULL REFERENCES sessions(id),
                    account_id TEXT NOT NULL REFERENCES provider_accounts(id),
                    bound_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(bound_at)),
                    reason TEXT NOT NULL CHECK(reason IN ('launch', 'pinned', 'rotation', 'operator_move')),
                    PRIMARY KEY(session_id, bound_at)
                );
                CREATE INDEX IF NOT EXISTS session_account_bindings_account
                    ON session_account_bindings(account_id);
                CREATE TABLE IF NOT EXISTS provider_account_pins (
                    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('seat', 'project', 'session')),
                    scope_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(scope_id)),
                    provider TEXT NOT NULL CHECK(provider IN ('claude', 'codex')),
                    account_id TEXT NOT NULL REFERENCES provider_accounts(id),
                    PRIMARY KEY(scope_kind, scope_id, provider)
                );
                CREATE INDEX IF NOT EXISTS provider_account_pins_account ON provider_account_pins(account_id);",
            )?;
            tx.pragma_update(None, "user_version", 220)?;
            tx.commit()?;
        }
        Ok(())
    }
}
