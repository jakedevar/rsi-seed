//! Hub #4702: the per-project Python policy as the launch path reads it.
//!
//! The operator's setting lives in `daemon_settings`; launches are synchronous
//! at the point where the provider environment is stamped, so the daemon
//! seeds this snapshot at startup and refreshes it on every save. A snapshot
//! that was never seeded forbids (the old behaviour) rather than guess.
use parking_lot::RwLock;
use rsi_common::python_policy::{PythonPolicy, default_policy};
use std::collections::HashMap;
use std::sync::OnceLock;
use uuid::Uuid;

#[derive(Default)]
struct Snapshot {
    seeded: bool,
    harness_project: Option<Uuid>,
    explicit: HashMap<Uuid, PythonPolicy>,
}

fn snapshot() -> &'static RwLock<Snapshot> {
    static SNAPSHOT: OnceLock<RwLock<Snapshot>> = OnceLock::new();
    SNAPSHOT.get_or_init(Default::default)
}

/// Replace the snapshot: the harness project and every explicit row.
pub fn seed(harness_project: Option<Uuid>, explicit: HashMap<Uuid, PythonPolicy>) {
    *snapshot().write() = Snapshot {
        seeded: true,
        harness_project,
        explicit,
    };
}

/// Record a saved explicit policy for the next launch.
pub fn record(project: Uuid, policy: PythonPolicy) {
    snapshot().write().explicit.insert(project, policy);
}

/// The policy a session of `project` launches with.
#[must_use]
pub fn effective(project: Option<Uuid>) -> PythonPolicy {
    let snapshot = snapshot().read();
    if !snapshot.seeded {
        return PythonPolicy::Forbid;
    }
    project
        .and_then(|id| snapshot.explicit.get(&id).copied())
        .unwrap_or_else(|| default_policy(project, snapshot.harness_project))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test owns the process-global snapshot.
    #[test]
    fn the_snapshot_forbids_until_seeded_then_applies_explicit_rows_over_defaults() {
        let harness = Uuid::new_v4();
        let other = Uuid::new_v4();
        let pinned = Uuid::new_v4();
        assert_eq!(effective(Some(other)), PythonPolicy::Forbid);
        seed(
            Some(harness),
            HashMap::from([(pinned, PythonPolicy::Forbid)]),
        );
        assert_eq!(effective(Some(harness)), PythonPolicy::Forbid);
        assert_eq!(effective(Some(other)), PythonPolicy::Allow);
        assert_eq!(effective(Some(pinned)), PythonPolicy::Forbid);
        assert_eq!(effective(None), PythonPolicy::Forbid);
        record(other, PythonPolicy::Forbid);
        record(harness, PythonPolicy::Allow);
        assert_eq!(effective(Some(other)), PythonPolicy::Forbid);
        assert_eq!(effective(Some(harness)), PythonPolicy::Allow);
    }
}
