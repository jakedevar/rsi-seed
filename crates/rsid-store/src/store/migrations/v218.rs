impl Store {
    fn migrate_v218(&self, version: i32) -> Result<()> {
        if version < 218 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS harness_manager_notices_satellite_report_rate
                 ON harness_manager_notices(substr(subject_version,1,37),recorded_at)
                 WHERE kind='ledger_change' AND subject_id='satellite_report';",
            )?;
            tx.pragma_update(None, "user_version", 218)?;
            tx.commit()?;
        }
        Ok(())
    }
}
