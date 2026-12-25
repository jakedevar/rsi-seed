//! #6390: a small ordered worker pool. Jobs run on `window` workers in queue
//! order; each job's result is claimed later by its caller-chosen index, so a
//! consumer that walks its own sequence still sees results in its own order.
//! Dropping the pool aborts its workers (and with them whatever a worker's
//! future owns, such as a captured child process group).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A worker loop, boxed so the caller's `spawn` can wrap it.
pub type Worker = Pin<Box<dyn Future<Output = ()> + Send>>;

pub struct OverlappedPool<R> {
    started: bool,
    pending: BTreeMap<usize, oneshot::Receiver<R>>,
    workers: Vec<JoinHandle<()>>,
}

impl<R> Default for OverlappedPool<R> {
    fn default() -> Self {
        Self {
            started: false,
            pending: BTreeMap::new(),
            workers: Vec::new(),
        }
    }
}

impl<R: Send + 'static> OverlappedPool<R> {
    pub fn started(&self) -> bool {
        self.started
    }

    /// Queue `jobs` (index, input) in order on `window` workers started with
    /// `spawn`. Works once per pool; fewer than two jobs are left to the
    /// caller (returns false, nothing queued).
    pub fn start<J, Fut>(
        &mut self,
        window: usize,
        jobs: Vec<(usize, J)>,
        run: impl Fn(J) -> Fut + Clone + Send + 'static,
        spawn: impl Fn(Worker) -> JoinHandle<()>,
    ) -> bool
    where
        J: Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
    {
        if std::mem::replace(&mut self.started, true) || jobs.len() < 2 {
            return false;
        }
        let count = jobs.len();
        let mut queue = VecDeque::with_capacity(count);
        for (index, job) in jobs {
            let (done, receiver) = oneshot::channel();
            self.pending.insert(index, receiver);
            queue.push_back((job, done));
        }
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..window.min(count) {
            let (queue, run) = (Arc::clone(&queue), run.clone());
            self.workers.push(spawn(Box::pin(async move {
                loop {
                    // Take the job in its own statement: the guard must not
                    // live across the run's await.
                    let next = queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pop_front();
                    let Some((job, done)) = next else { break };
                    // The consumer stopped waiting: nothing reads this result.
                    let _ = done.send(run(job).await);
                }
            })));
        }
        true
    }

    /// The result of the job at `index`, waiting while it runs. `None`: not
    /// pooled. `Some(None)`: the worker ended without a result.
    pub async fn take(&mut self, index: usize) -> Option<Option<R>> {
        Some(self.pending.remove(&index)?.await.ok())
    }
}

impl<R> Drop for OverlappedPool<R> {
    fn drop(&mut self) {
        self.workers.iter().for_each(JoinHandle::abort);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn spawn(worker: Worker) -> JoinHandle<()> {
        tokio::spawn(worker)
    }

    #[tokio::test]
    async fn jobs_run_in_a_window_and_report_by_index() {
        let mut pool = OverlappedPool::default();
        let ran = pool.start(
            2,
            vec![(3, 1u64), (5, 2), (8, 3)],
            |n| async move {
                tokio::time::sleep(Duration::from_millis(10 * n)).await;
                n * 10
            },
            spawn,
        );
        assert!(ran && pool.started());
        assert_eq!(pool.take(8).await, Some(Some(30)));
        assert_eq!(pool.take(3).await, Some(Some(10)));
        assert_eq!(pool.take(5).await, Some(Some(20)));
        assert_eq!(pool.take(4).await, None);
        assert_eq!(pool.take(3).await, None);
    }

    #[tokio::test]
    async fn fewer_than_two_jobs_and_a_second_start_queue_nothing() {
        let mut pool = OverlappedPool::default();
        assert!(!pool.start(2, vec![(1, 1u8)], |n| async move { n }, spawn));
        assert!(pool.started());
        assert!(!pool.start(2, vec![(2, 1u8), (3, 2)], |n| async move { n }, spawn));
        assert_eq!(pool.take(1).await, None);
        assert_eq!(pool.take(2).await, None);
    }

    #[tokio::test]
    async fn a_worker_ended_without_a_result_is_reported() {
        let mut pool = OverlappedPool::default();
        pool.start(
            1,
            vec![(1, 0u8), (2, 1)],
            |n| async move {
                assert!(n != 0, "worker panics");
                n
            },
            spawn,
        );
        assert_eq!(pool.take(1).await, Some(None));
    }

    #[tokio::test]
    async fn dropping_the_pool_aborts_running_workers() {
        struct Marker(tokio::sync::mpsc::UnboundedSender<()>);
        impl Drop for Marker {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut pool = OverlappedPool::default();
        pool.start(
            2,
            vec![(1, ()), (2, ())],
            move |()| {
                let marker = Marker(tx.clone());
                async move {
                    let _marker = marker;
                    std::future::pending::<u8>().await
                }
            },
            spawn,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(pool);
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();
        }
    }
}
