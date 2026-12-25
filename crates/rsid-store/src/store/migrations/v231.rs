// #9151: record notice payload reads separately from ID-only settlement and index intent events per record version.
impl Store {
    fn migrate_v231(&self, version: i32) -> Result<()> {
        if version < 231 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS harness_manager_notice_payload_reads (
                    notice_id TEXT PRIMARY KEY NOT NULL REFERENCES harness_manager_notices(id)
                        CHECK(rsi_uuid_is_canonical(notice_id)),
                    read_at TEXT NOT NULL
                        CHECK(rsi_rfc3339_nanos_is_canonical(read_at))
                );
                CREATE TRIGGER IF NOT EXISTS harness_manager_notice_payload_reads_no_update
                BEFORE UPDATE ON harness_manager_notice_payload_reads
                BEGIN SELECT RAISE(ABORT,'manager notice payload reads are immutable'); END;
                CREATE TRIGGER IF NOT EXISTS harness_manager_notice_payload_reads_no_delete
                BEFORE DELETE ON harness_manager_notice_payload_reads
                BEGIN SELECT RAISE(ABORT,'manager notice payload reads are retained'); END;
                CREATE INDEX IF NOT EXISTS harness_manager_v2_events_intent_record_version
                    ON harness_manager_v2_events(
                        project_id,manager_session_id,scope_version,record_key,row_version,sequence)
                    WHERE kind='intent';",
            )?;
            tx.pragma_update(None, "user_version", 231)?;
            tx.commit()?;
        }
        Ok(())
    }
}
