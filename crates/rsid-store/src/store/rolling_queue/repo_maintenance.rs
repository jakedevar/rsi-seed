//! #677 (hub #4079): the two facts the daemon's shared-repository maintenance
//! pass reads from the store: which repositories have live sandboxes, and
//! whether a merge-queue lander is working now.

use super::*;

impl Store {
    /// The canonical repository directories that own at least one live
    /// sandbox custody root: the shared repositories whose object store every
    /// worktree shares. Sorted and distinct.
    ///
    /// # Errors
    /// A persistence error.
    pub fn live_sandbox_repository_dirs(&self) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT canonical_repo_dir FROM sandbox_custody_roots \
             WHERE state='live' ORDER BY canonical_repo_dir",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Whether any queue entry is `admitted` or `gating`: a lander holds (or
    /// is about to hold) a checkout and may push `rolling`. Maintenance never
    /// starts a task while this is true.
    ///
    /// # Errors
    /// A persistence error.
    pub fn rolling_queue_lander_active(&self) -> Result<bool> {
        let active: i64 = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_entries \
             WHERE state IN ('admitted','gating'))",
            [],
            |row| row.get(0),
        )?;
        Ok(active != 0)
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn an_empty_store_has_no_repositories_and_no_active_lander() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.live_sandbox_repository_dirs().unwrap().is_empty());
        assert!(!store.rolling_queue_lander_active().unwrap());
    }
}
