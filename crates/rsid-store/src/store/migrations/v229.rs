// #9084: a database that predates this version keeps the fence off it ran with; a new one gets no row.
impl Store {
    fn migrate_v229(&self, version: i32) -> Result<()> {
        if version < 229 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR IGNORE INTO daemon_settings (key,value,updated_at)
                 SELECT 'worker_fs_isolation','off',?1 WHERE ?2 > 0",
                params![chrono::Utc::now().to_rfc3339(), version],
            )?;
            tx.pragma_update(None, "user_version", 229)?;
            tx.commit()?;
        }
        Ok(())
    }
}
