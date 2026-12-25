//! #4967: the worktrees where a provider whose dispatch was revoked after its
//! start may still run, because its stop was not confirmed.
//!
//! The reaper of such a provider holds a [`TreeQuarantine`] for the session's
//! worktree identity (the daemon's tree-admission identity) and drops it once
//! the provider is confirmed gone. While it lives, the daemon's tree admission
//! refuses every writer into that worktree, retryably, so nothing becomes a
//! second writer beside a provider that may still be running. Process-local
//! and in memory, like the tree admission itself.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use uuid::Uuid;

static QUARANTINED: LazyLock<Mutex<HashMap<Uuid, PathBuf>>> = LazyLock::new(Default::default);

fn quarantined() -> MutexGuard<'static, HashMap<Uuid, PathBuf>> {
    QUARANTINED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One session's quarantined worktree; dropping it lifts the quarantine.
pub struct TreeQuarantine(Uuid);

impl TreeQuarantine {
    /// Quarantine `identity` (a tree-admission worktree identity) for
    /// `session_id`'s revoked provider until the returned value is dropped.
    #[must_use]
    pub fn hold(session_id: Uuid, identity: PathBuf) -> Self {
        quarantined().insert(session_id, identity);
        Self(session_id)
    }

    /// Whether `session_id`'s revoked provider still holds its worktree.
    #[must_use]
    pub fn holds(session_id: Uuid) -> bool {
        quarantined().contains_key(&session_id)
    }

    /// Whether a revoked provider may still write the worktree `identity`.
    #[must_use]
    pub fn covers(identity: &Path) -> bool {
        quarantined().values().any(|held| held == identity)
    }
}

impl Drop for TreeQuarantine {
    fn drop(&mut self) {
        quarantined().remove(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quarantine_covers_its_worktree_until_it_is_dropped() {
        let (session, tree) = (
            Uuid::new_v4(),
            PathBuf::from(format!("/q/{}", Uuid::new_v4())),
        );
        let held = TreeQuarantine::hold(session, tree.clone());
        assert!(TreeQuarantine::holds(session) && TreeQuarantine::covers(&tree));
        drop(held);
        assert!(!TreeQuarantine::holds(session) && !TreeQuarantine::covers(&tree));
    }
}
