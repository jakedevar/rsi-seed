//! #8283: durable owner rows for the pins a legacy in-memory topology run writes.

use std::path::{Path, PathBuf};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Store;
use crate::error::Result;

const OWNER_PREFIX: &str = "topology.legacy_pin_owner.";

#[derive(Serialize, Deserialize)]
struct StoredOwner {
    repo_root: PathBuf,
    boot_id: Uuid,
    settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyPinOwner {
    pub execution_id: Uuid,
    pub repo_root: PathBuf,
    pub boot_id: Uuid,
    pub settled: bool,
}

fn key(execution_id: Uuid) -> String {
    format!("{OWNER_PREFIX}{execution_id}")
}

impl Store {
    pub fn upsert_legacy_topology_pin_owner(
        &self,
        execution_id: Uuid,
        repo_root: &Path,
        settled: bool,
    ) -> Result<()> {
        let owner = StoredOwner {
            repo_root: repo_root.to_owned(),
            boot_id: self.daemon_boot_id(),
            settled,
        };
        self.set_daemon_setting(&key(execution_id), &serde_json::to_string(&owner)?)
    }

    pub fn legacy_topology_pin_owners(&self) -> Result<Vec<LegacyPinOwner>> {
        let mut owners = Vec::new();
        for (name, value) in self.list_daemon_settings_with_prefix(OWNER_PREFIX)? {
            let Some(execution_id) = name
                .strip_prefix(OWNER_PREFIX)
                .and_then(|id| Uuid::parse_str(id).ok())
            else {
                continue;
            };
            let Ok(stored) = serde_json::from_str::<StoredOwner>(&value) else {
                continue;
            };
            owners.push(LegacyPinOwner {
                execution_id,
                repo_root: stored.repo_root,
                boot_id: stored.boot_id,
                settled: stored.settled,
            });
        }
        Ok(owners)
    }

    pub fn retire_legacy_topology_pin_owner(&self, execution_id: Uuid) -> Result<()> {
        self.conn.execute(
            "DELETE FROM daemon_settings WHERE key = ?1",
            params![key(execution_id)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_owner_row_is_upserted_listed_and_retired() {
        use crate::store::Store;
        use crate::store::legacy_topology_pin_owners::LegacyPinOwner;
        use std::path::Path;
        use uuid::Uuid;
        let store = Store::open_in_memory().unwrap();
        let execution = Uuid::new_v4();
        let repo = Path::new("/repo");
        store
            .upsert_legacy_topology_pin_owner(execution, repo, false)
            .unwrap();
        store
            .upsert_legacy_topology_pin_owner(execution, repo, true)
            .unwrap();
        assert_eq!(
            store.legacy_topology_pin_owners().unwrap(),
            vec![LegacyPinOwner {
                execution_id: execution,
                repo_root: repo.to_owned(),
                boot_id: store.daemon_boot_id(),
                settled: true,
            }]
        );
        store.retire_legacy_topology_pin_owner(execution).unwrap();
        assert!(store.legacy_topology_pin_owners().unwrap().is_empty());
    }
}
