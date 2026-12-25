// rsi-migration: additive
// Existing audit UUID keys cannot locate a session without parsing all history.
// Build this covering index once as the legacy transition, without touching any
// audit row. SQLite maintains it atomically on all subsequent writes, including
// offline confirmations. Only the small settlement is materialized; oversized
// evidence becomes a NULL sentinel that keeps the ordinary recovery hold.
impl Store {
    fn migrate_v199(&self, version: i32) -> Result<()> {
        if version < 199 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX recovery_legacy_session_evidence ON daemon_settings(
                    json_extract(value,'$.legacy_settlement.session_id'), key,
                    CASE WHEN length(CAST(json_extract(value,'$.legacy_settlement') AS BLOB))<=4096
                    THEN json_extract(value,'$.legacy_settlement') END
                 ) WHERE key GLOB 'recovery_absence_attestation:*'
                 AND CASE WHEN json_valid(value) THEN json_extract(value,'$.version')=4
                 AND json_extract(value,'$.settlement')='operator_attested_absence'
                 AND json_extract(value,'$.actor')='offline_operator'
                 AND json_extract(value,'$.attestation_scope')='baseline_and_all_process_churn_through_commit'
                 AND json_array_length(value,'$.sessions')=1
                 AND json_extract(value,'$.sessions[0]')=json_extract(value,'$.legacy_settlement.session_id')
                 ELSE 0 END;",
            )?;
            tx.pragma_update(None, "user_version", 199)?;
            tx.commit()?;
        }
        Ok(())
    }
}
