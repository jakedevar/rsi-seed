// #9105: the one durable record that a session was launched evidence-only, written once and never changed.
impl Store {
    fn migrate_v230(&self, version: i32) -> Result<()> {
        if version < 230 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS session_evidence_only (
                    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE RESTRICT
                        CHECK(rsi_uuid_is_canonical(session_id)),
                    max_call_micro_usd INTEGER NOT NULL CHECK(max_call_micro_usd >= 0),
                    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at))
                );
                CREATE TRIGGER IF NOT EXISTS session_evidence_only_no_update
                BEFORE UPDATE ON session_evidence_only
                BEGIN SELECT RAISE(ABORT,'session evidence-only records are immutable'); END;
                CREATE TRIGGER IF NOT EXISTS session_evidence_only_no_delete
                BEFORE DELETE ON session_evidence_only
                BEGIN SELECT RAISE(ABORT,'session evidence-only records are append only'); END;",
            )?;
            tx.pragma_update(None, "user_version", 230)?;
            tx.commit()?;
        }
        Ok(())
    }
}
