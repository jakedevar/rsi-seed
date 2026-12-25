//! Daemon-resolved manager principals for the session navigator.

use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagerRosterEntry {
    pub session_id: Uuid,
}

#[derive(Debug, Default)]
pub struct ManagerRoster {
    pub by_project: HashMap<Uuid, ManagerRosterEntry>,
}

impl ManagerRoster {
    pub fn member_ids(&self) -> HashSet<Uuid> {
        self.by_project
            .values()
            .map(|entry| entry.session_id)
            .collect()
    }
}
