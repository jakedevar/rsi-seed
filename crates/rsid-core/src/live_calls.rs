//! Monotonic live-call tracking for admitted model invocations (#1080). Moved
//! from `rsid-store` (#874, crate size); `rsid_store::model_control` re-exports
//! it at its old path.
//!
//! Every `rsid_store::model_control::AdmissionPermit` carries an `Arc` lease
//! registered here. While any clone of the permit is alive the call has a live
//! in-process handle; when the last clone drops the lease unregisters. The
//! stale-helper sweeper queries this registry instead of trusting wall-clock
//! ledger timestamps, which a clock jump or a long healthy stream would
//! otherwise turn into a live helper being failed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

fn registry() -> &'static Mutex<HashMap<Uuid, Weak<CallLease>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<Uuid, Weak<CallLease>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

fn lock_registry() -> std::sync::MutexGuard<'static, HashMap<Uuid, Weak<CallLease>>> {
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Liveness lease of one admitted invocation. Activity is tracked with the
/// monotonic clock only.
#[derive(Debug)]
pub struct CallLease {
    invocation_id: Uuid,
    last_activity: Mutex<Instant>,
}

impl CallLease {
    pub fn register(invocation_id: Uuid) -> Arc<Self> {
        let lease = Arc::new(Self {
            invocation_id,
            last_activity: Mutex::new(Instant::now()),
        });
        lock_registry().insert(invocation_id, Arc::downgrade(&lease));
        lease
    }

    pub fn touch(&self) {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed()
    }
}

impl Drop for CallLease {
    fn drop(&mut self) {
        let mut registry = lock_registry();
        // A newer lease for the same id (a test re-registering) must survive.
        if registry
            .get(&self.invocation_id)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            registry.remove(&self.invocation_id);
        }
    }
}

/// What the sweeper may conclude about one still-`running` ledger row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallLiveness {
    /// A permit handle is alive; the call was last active `idle` ago.
    Live { idle: Duration },
    /// No live in-process handle exists for the invocation.
    Orphaned,
}

pub fn liveness(invocation_id: Uuid) -> CallLiveness {
    let lease = lock_registry().get(&invocation_id).and_then(Weak::upgrade);
    match lease {
        Some(lease) => CallLiveness::Live {
            idle: lease.idle_for(),
        },
        None => CallLiveness::Orphaned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_is_live_until_its_last_handle_drops() {
        let id = Uuid::new_v4();
        assert_eq!(liveness(id), CallLiveness::Orphaned);
        let lease = CallLease::register(id);
        let clone = Arc::clone(&lease);
        lease.touch();
        assert!(matches!(liveness(id), CallLiveness::Live { .. }));
        drop(lease);
        assert!(matches!(liveness(id), CallLiveness::Live { .. }));
        drop(clone);
        assert_eq!(liveness(id), CallLiveness::Orphaned);
    }

    #[test]
    fn dropping_a_replaced_lease_keeps_the_newer_registration() {
        let id = Uuid::new_v4();
        let older = CallLease::register(id);
        let newer = CallLease::register(id);
        drop(older);
        assert!(matches!(liveness(id), CallLiveness::Live { .. }));
        drop(newer);
        assert_eq!(liveness(id), CallLiveness::Orphaned);
    }
}
