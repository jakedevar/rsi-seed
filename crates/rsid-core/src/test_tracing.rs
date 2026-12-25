//! Shared tracing capture for tests (#4672, from the root cause found by #4645).
//!
//! A test that captures log output with a bare scoped subscriber
//! (`tracing::subscriber::with_default` / `set_default`, `WithSubscriber`) is timing
//! dependent. In tracing-core a callsite caches its interest when it first
//! registers. While exactly one dispatcher is alive that interest comes from the
//! registering thread's default alone, so a parallel test that reaches the callsite
//! first with no subscriber caches `Interest::never`, and every later capture sees
//! zero events.
//!
//! This module keeps one process-wide dispatcher (the router) alive for the life of
//! the test binary. It answers `always` for every callsite, so a callsite's cached
//! interest never depends on which thread registered it first, and it drops every
//! event itself (`enabled` is false, so a thread with no capture reaches nobody).
//! [`with_default`] and [`set_default`] then attach the test's subscriber as the
//! ordinary thread-scoped default. It sees what a scoped subscriber would see on its
//! own thread, and code that clones the current dispatch onto a worker thread still
//! carries the test's subscriber, not the router.
//!
//! Use these functions instead of the `tracing` ones.
//! `scripts/repo-guard scoped-tracing-capture` refuses a direct scoped subscriber in
//! test code.
//!
//! Limits: capture is per thread, like `with_default`. A multi-thread runtime or a
//! spawned thread needs [`dispatch_future`] on the task or [`with_dispatch`] on the
//! thread. The router owns the process-global default, so a test must never call
//! `set_global_default` or `try_init` itself.

use std::future::Future;
use std::sync::OnceLock;

use tracing::instrument::{WithDispatch, WithSubscriber};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::{DefaultGuard, Interest};
use tracing::{Dispatch, Event, Metadata, Subscriber};

static INSTALLED: OnceLock<()> = OnceLock::new();

/// The always-live global dispatcher: pins callsite interest, records nothing.
struct Router;

impl Subscriber for Router {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        // Deterministic whichever thread registers first (#4645). Merged with a
        // capture's own interest the result is `sometimes`, never a cached `never`.
        Interest::always()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        // Adds nothing to the process-wide maximum: only captures raise it.
        Some(LevelFilter::OFF)
    }

    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }

    fn event_enabled(&self, _: &Event<'_>) -> bool {
        false
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

/// Make sure the router is the process-global default. Idempotent.
fn install() {
    INSTALLED.get_or_init(|| {
        tracing::dispatcher::set_global_default(Dispatch::new(Router)).expect(
            "another test in this binary installed a global tracing subscriber; \
             capture through rsid_core::test_tracing only (#4672)",
        );
    });
}

/// Attach `dispatch` to this thread until the guard drops (the routed
/// `tracing::dispatcher::set_default`).
pub fn set_default_dispatch(dispatch: &Dispatch) -> DefaultGuard {
    install();
    tracing::dispatcher::set_default(dispatch)
}

/// Attach `subscriber` to this thread until the guard drops (the routed
/// `tracing::subscriber::set_default`).
pub fn set_default<S>(subscriber: S) -> DefaultGuard
where
    S: Subscriber + Send + Sync + 'static,
{
    set_default_dispatch(&Dispatch::new(subscriber))
}

/// Run `f` with `dispatch` attached to this thread (the routed
/// `tracing::dispatcher::with_default`).
pub fn with_dispatch<R>(dispatch: &Dispatch, f: impl FnOnce() -> R) -> R {
    let _guard = set_default_dispatch(dispatch);
    f()
}

/// Run `f` with `subscriber` attached to this thread (the routed
/// `tracing::subscriber::with_default`).
pub fn with_default<S, R>(subscriber: S, f: impl FnOnce() -> R) -> R
where
    S: Subscriber + Send + Sync + 'static,
{
    let _guard = set_default(subscriber);
    f()
}

/// A future polled with `dispatch` attached to whichever thread polls it (the
/// routed `tracing::instrument::WithSubscriber`), for a task that may run on a
/// worker thread.
pub fn dispatch_future<F: Future>(dispatch: Dispatch, future: F) -> WithDispatch<F> {
    install();
    future.with_subscriber(dispatch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<String>>>);

    struct LineLayer {
        lines: Lines,
        max: tracing::Level,
    }

    struct Message(String);

    impl tracing::field::Visit for Message {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl Subscriber for LineLayer {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= self.max
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut message = Message(String::new());
            event.record(&mut message);
            self.lines.0.lock().unwrap().push(message.0);
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    fn capture(max: tracing::Level) -> (Lines, LineLayer) {
        let lines = Lines::default();
        (lines.clone(), LineLayer { lines, max })
    }

    #[test]
    fn capture_survives_another_thread_hitting_the_callsite_first_with_no_subscriber() {
        install();
        // The callsite is hit on another thread before this thread attaches
        // anything: a scoped-subscriber capture would see `Interest::never` here.
        let barrier = Arc::new(Barrier::new(2));
        let hits = Arc::new(AtomicUsize::new(0));
        let (thread_barrier, thread_hits) = (Arc::clone(&barrier), Arc::clone(&hits));
        let racer = std::thread::spawn(move || {
            emit_shared_callsite(&thread_hits);
            thread_barrier.wait();
        });
        barrier.wait();
        racer.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let (lines, subscriber) = capture(tracing::Level::INFO);
        with_default(subscriber, || {
            emit_shared_callsite(&hits);
            tracing::debug!("filtered out by the capture's own level");
        });
        assert_eq!(lines.0.lock().unwrap().as_slice(), ["shared callsite"]);
        // After the capture ends, the same callsite reaches nobody.
        emit_shared_callsite(&hits);
        assert_eq!(lines.0.lock().unwrap().len(), 1);
    }

    /// One callsite, shared by every caller in the test above.
    fn emit_shared_callsite(hits: &AtomicUsize) {
        hits.fetch_add(1, Ordering::SeqCst);
        tracing::info!("shared callsite");
    }

    #[test]
    fn a_capture_sees_its_own_thread_only() {
        let (mine, subscriber) = capture(tracing::Level::INFO);
        let guard = set_default(subscriber);
        std::thread::spawn(|| tracing::info!("from another thread"))
            .join()
            .unwrap();
        let (other, other_subscriber) = capture(tracing::Level::INFO);
        std::thread::spawn(move || {
            with_default(other_subscriber, || {
                tracing::info!("from the other capture")
            });
        })
        .join()
        .unwrap();
        tracing::info!("from this thread");
        drop(guard);
        tracing::info!("after the guard");
        assert_eq!(mine.0.lock().unwrap().as_slice(), ["from this thread"]);
        assert_eq!(
            other.0.lock().unwrap().as_slice(),
            ["from the other capture"]
        );
    }

    #[test]
    fn nested_captures_restore_the_outer_one() {
        let (outer, outer_subscriber) = capture(tracing::Level::INFO);
        let (inner, inner_subscriber) = capture(tracing::Level::INFO);
        with_default(outer_subscriber, || {
            tracing::info!("outer one");
            with_default(inner_subscriber, || tracing::info!("inner"));
            tracing::info!("outer two");
        });
        assert_eq!(
            outer.0.lock().unwrap().as_slice(),
            ["outer one", "outer two"]
        );
        assert_eq!(inner.0.lock().unwrap().as_slice(), ["inner"]);
    }

    #[test]
    fn spans_open_with_and_without_a_capture() {
        let _outside = tracing::info_span!("outside").entered();
        let (lines, subscriber) = capture(tracing::Level::INFO);
        with_default(subscriber, || {
            let span = tracing::info_span!("inside");
            let _entered = span.enter();
            tracing::info!("in span");
        });
        assert_eq!(lines.0.lock().unwrap().as_slice(), ["in span"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_future_follows_the_task_across_worker_threads() {
        let (lines, subscriber) = capture(tracing::Level::INFO);
        let dispatch = Dispatch::new(subscriber);
        tokio::spawn(dispatch_future(dispatch, async {
            tokio::task::yield_now().await;
            tracing::info!("from the task");
        }))
        .await
        .unwrap();
        assert_eq!(lines.0.lock().unwrap().as_slice(), ["from the task"]);
    }
}
