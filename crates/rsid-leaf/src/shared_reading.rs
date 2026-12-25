//! #4915, #4946: one slow reading that concurrent callers share.
//!
//! The reading runs on an OS thread of its own, never on a Tokio worker, so a
//! blocking call inside it (synchronous SQL under a lock, a filesystem call on
//! a hung mount) cannot stall the runtime that runs its callers' timeouts. At
//! most one reading is in flight: a reading that never ends keeps its one
//! thread and is never started a second time. A caller waits at most until the
//! reading's start plus its wait (#4943), so once a reading has run past that
//! every later caller is answered at once instead of each waiting again.
//!
//! #5029: a reading that never returns keeps its one thread for good, so
//! [`SharedReading::running_for`] tells how long it has run, for the callers'
//! degraded reply. No second reading is started beside it: a replacement would
//! block on the same Store guard or mount, and a bounded thread count is the
//! guarantee that readings cannot pile up.
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

pub struct SharedReading<T> {
    thread_name: &'static str,
    in_flight: Mutex<Option<InFlight<T>>>,
}

struct InFlight<T> {
    started: Instant,
    done: watch::Receiver<Option<T>>,
}

impl<T: Clone + Send + Sync + 'static> SharedReading<T> {
    pub const fn new(thread_name: &'static str) -> Self {
        Self {
            thread_name,
            in_flight: Mutex::new(None),
        }
    }

    /// How long the reading in flight has run, or `None` when none is: no
    /// reading was started, or the last one finished or failed (#5029).
    pub fn running_for(&self) -> Option<Duration> {
        let slot = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slot.as_ref()
            .filter(|reading| reading.done.borrow().is_none() && reading.done.has_changed().is_ok())
            .map(|reading| reading.started.elapsed())
    }

    /// The clause a degraded reply appends for a reading that has not ended:
    /// `"; the reading in flight has run for N s"`, empty when none is (#5029).
    pub fn stalled_note(&self) -> String {
        self.running_for()
            .map(|age| format!("; the reading in flight has run for {} s", age.as_secs()))
            .unwrap_or_default()
    }

    /// Join the reading in flight, or start `read` on a thread of its own when
    /// none is, and wait for it until `wait` after it started. `None` when the
    /// reading is not done by then, has failed (`read` returned `None` or
    /// panicked) or no thread could be started.
    pub async fn read(
        &self,
        wait: Duration,
        read: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let (started, mut done) = {
            let mut slot = self
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match slot.as_ref().filter(|reading| {
                reading.done.borrow().is_none() && reading.done.has_changed().is_ok()
            }) {
                Some(reading) => (reading.started, reading.done.clone()),
                None => {
                    let (sender, done) = watch::channel(None);
                    std::thread::Builder::new()
                        .name(self.thread_name.to_string())
                        .spawn(move || {
                            if let Some(value) = read() {
                                let _ = sender.send(Some(value));
                            }
                        })
                        .ok()?;
                    let started = Instant::now();
                    *slot = Some(InFlight {
                        started,
                        done: done.clone(),
                    });
                    (started, done)
                }
            }
        };
        match tokio::time::timeout_at(started + wait, done.wait_for(Option::is_some)).await {
            Ok(Ok(value)) => value.clone(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A reading that blocks its thread does not block a current-thread
    /// runtime: the caller's wait still ends, a later caller joins the same
    /// reading and is answered at once, and no second reading starts.
    #[tokio::test]
    async fn a_blocked_reading_neither_stalls_the_runtime_nor_starts_twice() {
        let reading = SharedReading::<u32>::new("shared-reading-test");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let starts = Arc::new(AtomicUsize::new(0));
        let started = std::time::Instant::now();
        let first = reading
            .read(Duration::from_millis(200), {
                let starts = Arc::clone(&starts);
                move || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    released.recv().ok()?;
                    Some(7)
                }
            })
            .await;
        assert_eq!(first, None, "the blocked reading is not done in time");
        assert!(started.elapsed() < Duration::from_secs(2));
        let joined = std::time::Instant::now();
        let second = reading.read(Duration::from_millis(200), || Some(8)).await;
        assert_eq!(second, None, "the caller joins the reading in flight");
        assert!(
            joined.elapsed() < Duration::from_millis(150),
            "a reading past its wait answers a later caller at once"
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1, "one reading at a time");
        release.send(()).expect("release the reading");
        let mut fresh = None;
        for _ in 0..100 {
            fresh = reading.read(Duration::from_secs(1), || Some(9)).await;
            if fresh == Some(9) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            fresh,
            Some(9),
            "a new reading starts once the old one ended"
        );
    }

    /// #5029: a reading that never ends reports its age, however many callers
    /// ask, and only one thread ever exists; once it ends the age is gone.
    #[tokio::test]
    async fn a_reading_that_never_ends_reports_its_age_with_one_thread() {
        let reading = SharedReading::<u32>::new("shared-reading-age-test");
        assert_eq!(reading.running_for(), None, "no reading yet");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let starts = Arc::new(AtomicUsize::new(0));
        let first = reading
            .read(Duration::from_millis(50), {
                let starts = Arc::clone(&starts);
                move || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    released.recv().ok()?;
                    Some(1)
                }
            })
            .await;
        assert_eq!(first, None);
        tokio::time::sleep(Duration::from_millis(120)).await;
        for _ in 0..20 {
            let starts = Arc::clone(&starts);
            let second = reading
                .read(Duration::from_millis(50), move || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    Some(2)
                })
                .await;
            assert_eq!(second, None, "later callers join the stuck reading");
        }
        let age = reading.running_for().expect("the stuck reading has an age");
        assert!(age >= Duration::from_millis(150), "age {age:?}");
        assert_eq!(starts.load(Ordering::SeqCst), 1, "one thread, never more");
        assert!(
            reading
                .stalled_note()
                .starts_with("; the reading in flight has run for ")
        );
        release.send(()).expect("release the reading");
        for _ in 0..100 {
            if reading.running_for().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(reading.running_for(), None, "the age ends with the reading");
        assert_eq!(reading.stalled_note(), "", "no note once it ended");
    }
}
