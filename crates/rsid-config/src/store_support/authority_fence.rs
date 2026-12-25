//! #4829: the process-local authority fence. It linearizes provider-launch
//! admission with every grant or ceiling tightening this daemon makes, so
//! each launch is either admitted before a tightening commits (and is then a
//! running session, stopped with `launch_dispatch_authority_revoked` at its
//! next checkpoint) or checked after it and refused before any effect.
//!
//! - A launch holds a [`LaunchHold`] (the shared side) from its dispatch
//!   check through its first provider effect: the synchronous spawn, the App
//!   Server's first `turn/start` enqueue, or an in-process provider's
//!   first-request admission.
//! - A tightening (a grant, ceiling, appointment or policy write made through
//!   the daemon) holds a [`TighteningHold`] (the exclusive side) around its
//!   commit only.
//!
//! In memory, never the Store lock: no I/O runs under it. The lock is fair,
//! so a launch that arrives while a tightening waits queues behind it and
//! is checked after the commit.
//!
//! Both sides are bounded. A tightening waits at most [`TIGHTENING_WAIT`] for
//! a hung launch, then commits anyway; that launch is then stopped at its next
//! recheck, which reruns the live gate. A launch that cannot get its hold
//! within [`LAUNCH_WAIT`] is refused (fail closed).
//!
//! Residual: a write made outside the daemon (raw SQL repair, another
//! process) takes no hold. Such a write is still caught at the launch's next
//! recheck, which reruns the gate against the live tables.
//!
//! # Lock order
//!
//! `provider-cwd admission -> authority fence -> Store`. NO thread may wait
//! for either side while holding the Store: a launch holding its hold takes
//! the Store for its checks, and a tightening takes the Store for its write.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// How long a tightening waits for launches inside their effect window.
pub const TIGHTENING_WAIT: Duration = Duration::from_secs(10);

/// How long a launch waits for its hold before it is refused. Longer than
/// [`TIGHTENING_WAIT`]: a launch queues behind at most a few tightenings,
/// each bounded by it.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(60);

/// The refusal detail of a launch that could not get its hold.
pub const LAUNCH_FENCE_BUSY: &str = "authority_fence_busy";

/// The fence. [`AuthorityFence::process`] is the daemon's one instance;
/// tests may build their own.
#[derive(Debug, Default)]
pub struct AuthorityFence {
    lock: Arc<RwLock<()>>,
    waiting_tightenings: AtomicUsize,
}

/// A launch's shared hold. Dropping it ends the launch's effect window.
pub struct LaunchHold {
    _guard: OwnedRwLockReadGuard<()>,
}

impl std::fmt::Debug for LaunchHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaunchHold")
    }
}

/// A tightening's exclusive hold, `None` when it gave up waiting.
pub struct TighteningHold {
    guard: Option<OwnedRwLockWriteGuard<()>>,
}

impl TighteningHold {
    /// Whether the tightening waited out every launch in its effect window
    /// (false: it timed out and commits unfenced).
    #[must_use]
    pub const fn fenced(&self) -> bool {
        self.guard.is_some()
    }
}

impl AuthorityFence {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The daemon's fence.
    #[must_use]
    pub fn process() -> &'static Self {
        static PROCESS: LazyLock<AuthorityFence> = LazyLock::new(AuthorityFence::new);
        &PROCESS
    }

    /// Take a launch's hold, waiting at most `wait`.
    ///
    /// # Errors
    /// [`LAUNCH_FENCE_BUSY`] when the wait elapsed.
    pub async fn hold_launch_within(&self, wait: Duration) -> Result<LaunchHold, &'static str> {
        tokio::time::timeout(wait, Arc::clone(&self.lock).read_owned())
            .await
            .map(|guard| LaunchHold { _guard: guard })
            .map_err(|_| LAUNCH_FENCE_BUSY)
    }

    /// Take a launch's hold, waiting at most [`LAUNCH_WAIT`].
    ///
    /// # Errors
    /// [`LAUNCH_FENCE_BUSY`] when the wait elapsed.
    pub async fn hold_launch(&self) -> Result<LaunchHold, &'static str> {
        self.hold_launch_within(LAUNCH_WAIT).await
    }

    /// Take a tightening's hold, waiting at most `wait`; past it the
    /// tightening proceeds unfenced (logged).
    pub async fn hold_tightening_within(&self, wait: Duration) -> TighteningHold {
        self.waiting_tightenings.fetch_add(1, Ordering::SeqCst);
        let acquired = tokio::time::timeout(wait, Arc::clone(&self.lock).write_owned()).await;
        self.waiting_tightenings.fetch_sub(1, Ordering::SeqCst);
        if acquired.is_err() {
            tracing::warn!(
                wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                "authority tightening proceeds unfenced: a launch held its effect window too long; it is stopped at its next recheck"
            );
        }
        TighteningHold {
            guard: acquired.ok(),
        }
    }

    /// Take a tightening's hold, waiting at most [`TIGHTENING_WAIT`].
    pub async fn hold_tightening(&self) -> TighteningHold {
        self.hold_tightening_within(TIGHTENING_WAIT).await
    }

    /// Tightenings waiting for their hold right now (a test observes that
    /// one queued behind a launch).
    #[must_use]
    pub fn waiting_tightenings(&self) -> usize {
        self.waiting_tightenings.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    async fn queued(fence: &AuthorityFence) {
        while fence.waiting_tightenings() == 0 {
            tokio::task::yield_now().await;
        }
        // The waiting task enqueued on the lock in the same poll.
        tokio::task::yield_now().await;
    }

    /// A launch admitted first: the tightening waits for its effect window,
    /// and a launch that arrives while the tightening waits is checked only
    /// after the commit (the lock is fair).
    #[tokio::test]
    async fn launches_and_tightenings_linearize_4829() {
        let fence = Arc::new(AuthorityFence::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = fence.hold_launch().await.unwrap();
        let tightening = tokio::spawn({
            let (fence, order) = (Arc::clone(&fence), Arc::clone(&order));
            async move {
                let hold = fence.hold_tightening().await;
                assert!(hold.fenced());
                order.lock().unwrap().push("tightened");
            }
        });
        queued(&fence).await;
        let late = tokio::spawn({
            let (fence, order) = (Arc::clone(&fence), Arc::clone(&order));
            async move {
                let _hold = fence.hold_launch().await.unwrap();
                order.lock().unwrap().push("late launch checked");
            }
        });
        tokio::task::yield_now().await;
        order.lock().unwrap().push("first launch effect");
        drop(first);
        tightening.await.unwrap();
        late.await.unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            ["first launch effect", "tightened", "late launch checked"]
        );
    }

    /// A hung launch never blocks a tightening forever: past the wait it
    /// commits unfenced. A launch that cannot get its hold is refused.
    #[tokio::test(start_paused = true)]
    async fn both_sides_are_bounded_4829() {
        let fence = AuthorityFence::new();
        let hung = fence.hold_launch().await.unwrap();
        let hold = fence.hold_tightening_within(Duration::from_secs(10)).await;
        assert!(!hold.fenced());
        assert_eq!(fence.waiting_tightenings(), 0);
        drop(hung);

        let held = fence.hold_tightening().await;
        assert!(held.fenced());
        let refused = fence
            .hold_launch_within(Duration::from_secs(60))
            .await
            .unwrap_err();
        assert_eq!(refused, LAUNCH_FENCE_BUSY);
        drop(held);
        fence.hold_launch().await.unwrap();
    }
}
