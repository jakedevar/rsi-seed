// rsi-migration: additive
// The offline recovery snapshot hashes EVERY audit whose settlement names the
// selected session, including malformed or non-v4 evidence that V199's strict
// partial index excludes, so that index cannot serve it. Index exactly the
// snapshot's own predicate: its unchanged query (and state digest) then seeks
// by session instead of parsing all retained history. No audit row changes.
// Replay-safe over a rewound user_version (hub #6124): IF NOT EXISTS.
impl Store {
    fn migrate_v201(&self, version: i32) -> Result<()> {
        if version < 201 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS recovery_attestation_session_evidence ON daemon_settings(
                 json_extract(value,'$.legacy_settlement.session_id'), key) WHERE key GLOB 'recovery_absence_attestation:*' AND json_valid(value);",
            )?;
            tx.pragma_update(None, "user_version", 201)?;
            tx.commit()?;
        }
        Ok(())
    }
}
