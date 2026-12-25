//! Tokio mutex with a holder label for every acquire. Plain acquires capture
//! the caller in a synchronous entry point, before a future can be polled on
//! another thread. Explicit labels override the default caller location.

use std::panic::Location;
use std::sync::Arc;

/// A static label or the original acquire site; formatting allocates only at
/// the logging boundary, never on the acquire/release hot path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Label {
    Explicit(&'static str),
    Caller(&'static Location<'static>),
    Rpc(&'static str),
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Explicit(label) => f.write_str(label),
            Self::Caller(location) => write!(f, "{}:{}", location.file(), location.line()),
            Self::Rpc(method) => write!(f, "rpc:{method}"),
        }
    }
}

impl Label {
    pub(crate) fn stats_name(self) -> String {
        if let Self::Caller(location) = self {
            let file = location.file();
            let line = location.line();
            let column = location.column();
            return match file
                .rsplit_once("/crates/")
                .or_else(|| file.rsplit_once("\\crates\\"))
            {
                Some((_, source)) => format!("holder:crates/{source}:{line}:{column}"),
                None if file.starts_with("crates/") || file.starts_with("crates\\") => {
                    format!("holder:{file}:{line}:{column}")
                }
                None => {
                    let source = file.rsplit(['/', '\\']).next().unwrap_or(file);
                    format!("holder:{source}:{line}:{column}")
                }
            };
        }
        format!("holder:{self}")
    }
}

type BeforeUnlock<T> = Box<dyn Fn(&T) + Send + Sync>;

/// The shared Store's mutex. The raw mutex is private so no acquire bypasses
/// holder recording. This type deliberately does not dereference to Tokio's
/// mutex. The store and daemon share it through this leaf crate.
pub struct Mutex<T> {
    inner: Arc<tokio::sync::Mutex<T>>,
    /// Every acquire so far, through any path (#4716).
    acquisitions: AtomicU64,
    before_unlock: Option<BeforeUnlock<T>>,
}

impl<T: std::fmt::Debug> std::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mutex")
            .field("inner", &self.inner)
            .field("acquisitions", &self.acquisitions)
            .finish_non_exhaustive()
    }
}

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(value)),
            acquisitions: AtomicU64::new(0),
            before_unlock: None,
        }
    }

    /// Observe the final state of each operation in store order, before any
    /// subsequent holder can overwrite it. Runs synchronously on guard drop,
    /// including unwinding. Never reacquire the lock or wait for a consumer.
    #[must_use]
    pub fn with_before_unlock(mut self, observe: impl Fn(&T) + Send + Sync + 'static) -> Self {
        self.before_unlock = Some(Box::new(observe));
        self
    }

    fn releasing(&self, value: &T) {
        // Keep the holder visible through observation, even if the observer
        // unwinds. Both guard types still own the inner lock at this point.
        let _cleanup = ForgetHolder(addr(self));
        if let Some(observe) = &self.before_unlock {
            observe(value);
        }
    }

    /// How many times the lock has been taken (#4716). The watchdog compares
    /// two readings: a lock that changed hands between them is slow, not
    /// wedged, however deep its queue. Wait-free, so the watchdog can read it
    /// while every executor thread is stuck.
    pub fn acquisitions(&self) -> u64 {
        self.acquisitions.load(Ordering::Relaxed)
    }

    fn note_acquired(&self) {
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
    }

    #[track_caller]
    pub fn lock(&self) -> impl std::future::Future<Output = LabeledGuard<'_, T>> {
        self.lock_at(Location::caller())
    }

    /// Preserve a synchronous wrapper's caller through its async retry loop.
    pub fn lock_at(
        &self,
        caller: &'static Location<'static>,
    ) -> impl std::future::Future<Output = LabeledGuard<'_, T>> {
        let label = Label::Caller(caller);
        async move {
            if let Ok(guard) = self.inner.try_lock() {
                return LabeledGuard::record(self, label, None, guard);
            }
            let holder = note_contention(addr(self));
            let guard = self.inner.lock().await;
            LabeledGuard::record(self, label, Some(holder), guard)
        }
    }

    #[track_caller]
    pub fn try_lock(&self) -> Result<LabeledGuard<'_, T>, tokio::sync::TryLockError> {
        let guard = self.inner.try_lock()?;
        Ok(LabeledGuard::record(
            self,
            Label::Caller(Location::caller()),
            None,
            guard,
        ))
    }

    #[track_caller]
    pub fn blocking_lock(&self) -> LabeledGuard<'_, T> {
        self.blocking_lock_at(Location::caller())
    }

    pub fn blocking_lock_at(&self, caller: &'static Location<'static>) -> LabeledGuard<'_, T> {
        blocking_lock_with_label(self, Label::Caller(caller))
    }

    #[track_caller]
    pub fn lock_owned(self: Arc<Self>) -> impl std::future::Future<Output = OwnedMutexGuard<T>> {
        let label = Label::Caller(Location::caller());
        async move {
            let key = addr(&self);
            let (guard, waited_behind) = match Arc::clone(&self.inner).try_lock_owned() {
                Ok(guard) => (guard, None),
                Err(_) => {
                    let holder = note_contention(key);
                    (Arc::clone(&self.inner).lock_owned().await, Some(holder))
                }
            };
            self.note_acquired();
            push_held(Held {
                mutex: key,
                label,
                since: Instant::now(),
                mark: crate::hold_usage::ThreadMark::now(),
            });
            OwnedMutexGuard {
                waited_behind,
                guard,
                owner: self,
            }
        }
    }

    #[track_caller]
    pub fn try_lock_owned(
        self: Arc<Self>,
    ) -> Result<OwnedMutexGuard<T>, tokio::sync::TryLockError> {
        let guard = Arc::clone(&self.inner).try_lock_owned()?;
        let key = addr(&self);
        self.note_acquired();
        push_held(Held {
            mutex: key,
            label: Label::Caller(Location::caller()),
            since: Instant::now(),
            mark: crate::hold_usage::ThreadMark::now(),
        });
        Ok(OwnedMutexGuard {
            waited_behind: None,
            guard,
            owner: self,
        })
    }

    pub fn into_inner(self) -> T {
        // The inner Arc is private; borrowed guards prevent moving self and
        // owned guards retain the outer Arc, so unwrap always succeeds here.
        Arc::try_unwrap(self.inner)
            .ok()
            .expect("mutex has no outstanding guard")
            .into_inner()
    }
}

/// Owned Store guard used by the Remote read budget.
pub struct OwnedMutexGuard<T> {
    waited_behind: Option<Holder>,
    guard: tokio::sync::OwnedMutexGuard<T>,
    owner: Arc<Mutex<T>>,
}

impl<T> OwnedMutexGuard<T> {
    pub fn waited_behind(&self) -> Option<Holder> {
        self.waited_behind
    }
}

impl<T> Deref for OwnedMutexGuard<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}
impl<T> DerefMut for OwnedMutexGuard<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}
impl<T> Drop for OwnedMutexGuard<T> {
    fn drop(&mut self) {
        self.owner.releasing(&self.guard);
    }
}

struct ForgetHolder(usize);

impl Drop for ForgetHolder {
    fn drop(&mut self) {
        forget_holder(self.0);
    }
}

fn forget_holder(mutex: usize) {
    let released = {
        let mut held = table();
        held.iter()
            .position(|entry| entry.mutex == mutex)
            .map(|index| held.swap_remove(index))
    };
    // Charged after the table lock is released: the hold report may log.
    if let Some(entry) = released {
        crate::loop_stats::note_lock_hold(
            entry.label,
            entry.since.elapsed(),
            crate::store_query::end_hold(),
            &entry.mark,
        );
    }
}

use std::ops::{Deref, DerefMut};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Lock-wait or operation time that earns a warning (matches the persistence
/// worker's slow-command threshold).
const WARN_AFTER_MS: u64 = 100;

struct Held {
    mutex: usize,
    label: Label,
    since: Instant,
    mark: crate::hold_usage::ThreadMark,
}

/// A contended acquire: who held the lock when this acquirer started waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holder {
    pub label: Label,
    pub held_ms: u64,
}

struct Contention {
    /// Read only by the test that waits for a specific mutex's contention.
    #[cfg(test)]
    mutex: usize,
    at: Instant,
    holder: Holder,
}

static HELD: StdMutex<Vec<Held>> = StdMutex::new(Vec::new());
static LAST_CONTENTION: StdMutex<Option<Contention>> = StdMutex::new(None);

fn table() -> std::sync::MutexGuard<'static, Vec<Held>> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Record a new hold; the statements of the previous hold are forgotten.
fn push_held(held: Held) {
    table().push(held);
    crate::store_query::begin_hold();
}

fn addr<T>(mutex: &Mutex<T>) -> usize {
    mutex as *const Mutex<T> as usize
}

fn holder_of(mutex: usize) -> Option<Holder> {
    let held = table();
    let entry = held.iter().find(|entry| entry.mutex == mutex)?;
    Some(Holder {
        label: entry.label,
        held_ms: entry.since.elapsed().as_millis() as u64,
    })
}

/// Current labelled holder and its live age for watchdog trip evidence, plus
/// the statement running now and its age when one reported itself (#5835).
/// Never waits for either the Store or the bookkeeping table: the watchdog
/// must still reach its restart when an executor thread is stuck.
pub fn holder_snapshot<T>(mutex: &Mutex<T>) -> String {
    snapshot_of(addr(mutex), &HELD, crate::store_query::active())
}

fn snapshot_of(
    mutex: usize,
    table: &StdMutex<Vec<Held>>,
    query: Option<crate::store_query::QueryTime>,
) -> String {
    let query = crate::store_query::describe(query);
    let held = match table.try_lock() {
        Ok(held) => held,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return format!("<holder table busy>{query}");
        }
    };
    match held.iter().find(|entry| entry.mutex == mutex) {
        Some(entry) => format!(
            "label={} held_ms={}{query}",
            entry.label,
            entry.since.elapsed().as_millis()
        ),
        None => format!("<no labelled holder: unlocked or unlabelled>{query}"),
    }
}

fn note_contention(mutex: usize) -> Holder {
    let holder = holder_of(mutex).unwrap_or(Holder {
        label: Label::Explicit("acquire/release transition"),
        held_ms: 0,
    });
    let record = Contention {
        #[cfg(test)]
        mutex,
        at: Instant::now(),
        holder,
    };
    *LAST_CONTENTION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(record);
    holder
}

/// The most recent contended acquire since `since`, for warnings that cover a
/// span with no lock handle of their own (the persistence worker's slow
/// command).
pub fn contention_since(since: Instant) -> Option<Holder> {
    let last = LAST_CONTENTION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let record = last.as_ref()?;
    (record.at >= since).then_some(record.holder)
}

/// A held lock that records its label for the guard's lifetime.
pub struct LabeledGuard<'a, T> {
    owner: &'a Mutex<T>,
    waited_behind: Option<Holder>,
    // Declared after the table entry is removed in `Drop`, so the label is
    // gone before the lock is released.
    guard: tokio::sync::MutexGuard<'a, T>,
}

impl<T> LabeledGuard<'_, T> {
    /// Who held the lock when this acquire started waiting; `None` when it was
    /// free.
    pub fn waited_behind(&self) -> Option<Holder> {
        self.waited_behind
    }
}

impl<'a, T> LabeledGuard<'a, T> {
    fn record(
        mutex: &'a Mutex<T>,
        label: Label,
        waited_behind: Option<Holder>,
        guard: tokio::sync::MutexGuard<'a, T>,
    ) -> Self {
        mutex.note_acquired();
        push_held(Held {
            mutex: addr(mutex),
            label,
            since: Instant::now(),
            mark: crate::hold_usage::ThreadMark::now(),
        });
        Self {
            owner: mutex,
            waited_behind,
            guard,
        }
    }
}

impl<T> Drop for LabeledGuard<'_, T> {
    fn drop(&mut self) {
        self.owner.releasing(&self.guard);
    }
}

impl<T> Deref for LabeledGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for LabeledGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

/// `mutex.lock().await`, recording `label` as the holder.
#[track_caller]
pub fn lock<'a, T>(
    mutex: &'a Mutex<T>,
    label: &'static str,
) -> impl std::future::Future<Output = LabeledGuard<'a, T>> {
    async move {
        if let Ok(guard) = mutex.inner.try_lock() {
            return LabeledGuard::record(mutex, Label::Explicit(label), None, guard);
        }
        let waited_behind = note_contention(addr(mutex));
        let guard = mutex.inner.lock().await;
        LabeledGuard::record(mutex, Label::Explicit(label), Some(waited_behind), guard)
    }
}

/// `mutex.try_lock()`, recording `label` as the holder; `None` when the lock
/// is held (nothing waits, so no contention is noted).
#[track_caller]
pub fn try_lock<'a, T>(mutex: &'a Mutex<T>, label: &'static str) -> Option<LabeledGuard<'a, T>> {
    let guard = mutex.inner.try_lock().ok()?;
    Some(LabeledGuard::record(
        mutex,
        Label::Explicit(label),
        None,
        guard,
    ))
}

/// `mutex.blocking_lock()`, recording `label` as the holder. Call from a
/// blocking thread, as `blocking_lock` itself requires.
#[track_caller]
pub fn blocking_lock<'a, T>(mutex: &'a Mutex<T>, label: &'static str) -> LabeledGuard<'a, T> {
    blocking_lock_with_label(mutex, Label::Explicit(label))
}

fn blocking_lock_with_label<T>(mutex: &Mutex<T>, label: Label) -> LabeledGuard<'_, T> {
    if let Ok(guard) = mutex.inner.try_lock() {
        return LabeledGuard::record(mutex, label, None, guard);
    }
    let waited_behind = note_contention(addr(mutex));
    let guard = mutex.inner.blocking_lock();
    LabeledGuard::record(mutex, label, Some(waited_behind), guard)
}

/// Run `op` under the labelled lock and warn, keeping the persistence worker's
/// existing `store_lock_wait_ms` / `store_operation_ms` fields, when either
/// phase is slow. The warning adds the holder this call waited behind.
#[track_caller]
pub fn run_timed_blocking<T, R>(
    mutex: &Mutex<T>,
    label: &'static str,
    op: impl FnOnce(&mut T) -> R,
) -> R {
    run_timed_blocking_with_label(mutex, Label::Explicit(label), op)
}

pub fn run_timed_blocking_with_label<T, R>(
    mutex: &Mutex<T>,
    label: Label,
    op: impl FnOnce(&mut T) -> R,
) -> R {
    let lock_started = Instant::now();
    let mut guard = blocking_lock_with_label(mutex, label);
    let store_lock_wait_ms = lock_started.elapsed().as_millis() as u64;
    let operation_started = Instant::now();
    let result = op(&mut *guard);
    let store_operation_ms = operation_started.elapsed().as_millis() as u64;
    if store_lock_wait_ms >= WARN_AFTER_MS || store_operation_ms >= WARN_AFTER_MS {
        let holder = guard.waited_behind();
        tracing::warn!(
            store_lock_wait_ms,
            store_operation_ms,
            lock_holder = holder
                .map_or(Label::Explicit("none"), |holder| holder.label)
                .to_string()
                .as_str(),
            // The holder's hold so far when this call began waiting, plus the
            // wait: its whole hold when it was the one that released to us.
            lock_holder_held_ms = holder.map_or(0, |holder| holder.held_ms + store_lock_wait_ms),
            lock_label = label.to_string().as_str(),
            "Store operation timing"
        );
    }
    result
}

#[cfg(test)]
mod tests {

    use super::*;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<StdMutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn recorded_for(mutex: usize) -> Option<Holder> {
        let last = LAST_CONTENTION.lock().unwrap();
        let record = last.as_ref()?;
        (record.mutex == mutex).then_some(record.holder)
    }

    #[test]
    fn lock_wait_warning_names_the_holder_label() {
        let mutex = Arc::new(Mutex::new(0u32));
        let key = addr(&mutex);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let holder_mutex = Arc::clone(&mutex);
        let holder = std::thread::spawn(move || {
            let mut guard = blocking_lock(&holder_mutex, "test::manager_intent_pass");
            *guard += 1;
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();

        let logs = LogBuffer::default();
        let writer = logs.clone();
        let waiter_mutex = Arc::clone(&mutex);
        let waiter = std::thread::spawn(move || {
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            crate::test_tracing::with_default(subscriber, || {
                run_timed_blocking(&waiter_mutex, "test::waiter", |value| {
                    *value += 1;
                    *value
                })
            })
        });

        // The waiter records its contention before it blocks; release the
        // holder only once it has, and only after the wait outlasts the
        // warning threshold.
        let deadline = Instant::now() + Duration::from_secs(10);
        while recorded_for(key).is_none() {
            assert!(Instant::now() < deadline, "waiter never contended");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(WARN_AFTER_MS + 40));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(waiter.join().unwrap(), 2);

        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(captured.contains("Store operation timing"), "{captured}");
        assert!(captured.contains("store_lock_wait_ms="), "{captured}");
        assert!(captured.contains("store_operation_ms="), "{captured}");
        assert!(
            captured.contains("lock_holder=\"test::manager_intent_pass\""),
            "{captured}"
        );
        let held_ms: u64 = captured
            .split("lock_holder_held_ms=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no lock_holder_held_ms in {captured}"));
        assert!(held_ms >= WARN_AFTER_MS, "{captured}");
    }

    fn push_long_hold(key: usize, label: &'static str) {
        push_held(Held {
            mutex: key,
            label: Label::Explicit(label),
            since: Instant::now()
                .checked_sub(Duration::from_secs(9))
                .expect("monotonic clock is older than 9 s"),
            mark: crate::hold_usage::ThreadMark::now(),
        });
    }

    #[test]
    fn a_slow_hold_released_on_its_own_thread_logs_the_thread_usage_fields() {
        let marker = 0u8;
        let key = std::ptr::addr_of!(marker) as usize;
        let logs = LogBuffer::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        crate::test_tracing::with_default(subscriber, || {
            push_long_hold(key, "test::own_thread_hold");
            forget_holder(key);
        });
        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            captured.contains("holder=test::own_thread_hold"),
            "{captured}"
        );
        if cfg!(target_os = "linux") {
            for field in [
                "thread_usage=\"same_thread\"",
                "major_faults=",
                "blocks_read=",
                "cpu_ms=",
            ] {
                assert!(captured.contains(field), "{field} in {captured}");
            }
        } else {
            assert!(
                captured.contains("thread_usage=\"unavailable\""),
                "{captured}"
            );
        }
    }

    #[test]
    fn a_guard_released_on_another_thread_says_so_and_logs_no_numbers() {
        let marker = 0u8;
        let key = std::ptr::addr_of!(marker) as usize;
        push_long_hold(key, "test::migrating_hold");
        let logs = LogBuffer::default();
        let writer = logs.clone();
        std::thread::spawn(move || {
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            crate::test_tracing::with_default(subscriber, || forget_holder(key));
        })
        .join()
        .unwrap();
        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            captured.contains("holder=test::migrating_hold"),
            "{captured}"
        );
        assert!(
            captured.contains("thread_usage=\"released_on_other_thread\""),
            "{captured}"
        );
        for field in ["major_faults=", "blocks_read=", "cpu_ms=", "run_delay_ms="] {
            assert!(!captured.contains(field), "{field} in {captured}");
        }
    }
    #[test]
    fn before_unlock_sees_borrowed_and_owned_operations_in_order() {
        let (tx, rx) = mpsc::channel();
        let mutex = Arc::new(Mutex::new(0).with_before_unlock(move |value| {
            tx.send(*value).unwrap();
        }));
        *mutex.blocking_lock() = 1;
        *Arc::clone(&mutex).try_lock_owned().unwrap() = 2;
        *try_lock(&mutex, "test::observer").unwrap() = 3;
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn panicking_observer_releases_borrowed_and_owned_holders() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mutex = Arc::new(Mutex::new(()).with_before_unlock(|_| panic!("observer")));
        let key = addr(&mutex);

        let borrowed = mutex.try_lock().unwrap();
        assert!(holder_of(key).is_some());
        assert!(catch_unwind(AssertUnwindSafe(|| drop(borrowed))).is_err());
        assert_eq!(holder_of(key), None);

        let owned = Arc::clone(&mutex).try_lock_owned().unwrap();
        assert!(holder_of(key).is_some());
        assert!(catch_unwind(AssertUnwindSafe(|| drop(owned))).is_err());
        assert_eq!(holder_of(key), None);
    }

    #[test]
    fn released_lock_leaves_no_holder_entry() {
        let mutex = Mutex::new(());
        let key = addr(&mutex);
        {
            let _guard = blocking_lock(&mutex, "test::scoped");
            assert_eq!(
                holder_of(key).map(|holder| holder.label),
                Some(Label::Explicit("test::scoped"))
            );
        }
        assert_eq!(holder_of(key), None);
    }
    /// #4716: the watchdog tells a slow Store from a wedged one by whether the
    /// lock changed hands, so every acquire path counts and a refused
    /// `try_lock` does not.
    #[test]
    fn every_acquire_path_counts_and_a_refused_try_lock_does_not() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mutex = Arc::new(Mutex::new(0_u8));
        assert_eq!(mutex.acquisitions(), 0);
        drop(runtime.block_on(mutex.lock()));
        drop(mutex.try_lock().expect("free lock"));
        drop(mutex.blocking_lock());
        drop(runtime.block_on(lock(&mutex, "test::lock")));
        drop(try_lock(&mutex, "test::try_lock").expect("free lock"));
        drop(blocking_lock(&mutex, "test::blocking_lock"));
        drop(runtime.block_on(Arc::clone(&mutex).lock_owned()));
        drop(Arc::clone(&mutex).try_lock_owned().expect("free lock"));
        assert_eq!(mutex.acquisitions(), 8);

        let held = mutex.try_lock().expect("free lock");
        assert!(mutex.try_lock().is_err());
        assert!(try_lock(&mutex, "test::refused").is_none());
        assert!(Arc::clone(&mutex).try_lock_owned().is_err());
        assert_eq!(mutex.acquisitions(), 9, "refused attempts are not acquires");
        drop(held);
    }

    #[test]
    fn try_lock_records_the_holder_label_and_refuses_a_held_lock() {
        let mutex = Mutex::new(());
        let key = addr(&mutex);
        let guard = try_lock(&mutex, "test::try_holder").expect("free lock");
        assert_eq!(
            holder_of(key).map(|holder| holder.label),
            Some(Label::Explicit("test::try_holder"))
        );
        assert!(try_lock(&mutex, "test::second").is_none());
        drop(guard);
        assert_eq!(holder_of(key), None);
    }

    #[test]
    fn watchdog_snapshot_names_current_holder_and_live_age() {
        // A private table keeps concurrent lock users from making this test
        // observe the intentionally nonblocking "table busy" fallback.
        let held = StdMutex::new(vec![Held {
            mutex: 1,
            label: Label::Explicit("test::watchdog_holder"),
            since: Instant::now() - Duration::from_secs(104),
            mark: crate::hold_usage::ThreadMark::now(),
        }]);
        let snapshot = snapshot_of(1, &held, None);
        assert!(
            snapshot.starts_with("label=test::watchdog_holder held_ms="),
            "{snapshot}"
        );
        let age: u64 = snapshot.split("held_ms=").nth(1).unwrap().parse().unwrap();
        assert!(age >= 104_000, "{snapshot}");
        held.lock().unwrap().clear();
        assert_eq!(
            snapshot_of(1, &held, None),
            "<no labelled holder: unlocked or unlabelled>"
        );
    }

    /// #5835: a query killed mid-run is still named, with its age, by the
    /// holder snapshot; only the fixed id name and numbers appear.
    #[test]
    fn watchdog_snapshot_names_the_active_query_and_its_age() {
        use crate::store_query::{QueryId, QueryTime};
        let held = StdMutex::new(vec![Held {
            mutex: 1,
            label: Label::Explicit("test::watchdog_holder"),
            since: Instant::now(),
            mark: crate::hold_usage::ThreadMark::now(),
        }]);
        let query = Some(QueryTime {
            id: QueryId::Q02TicketBudgetAncestry,
            ms: 91_000,
        });
        let snapshot = snapshot_of(1, &held, query);
        assert!(
            snapshot.ends_with(" query=Q02 query_age_ms=91000"),
            "{snapshot}"
        );
        assert!(
            snapshot.starts_with("label=test::watchdog_holder held_ms="),
            "{snapshot}"
        );
        // Named even when the label is gone or the table is busy.
        held.lock().unwrap().clear();
        assert_eq!(
            snapshot_of(1, &held, query),
            "<no labelled holder: unlocked or unlabelled> query=Q02 query_age_ms=91000"
        );
        let _locked = held.lock().unwrap();
        assert_eq!(
            snapshot_of(1, &held, query),
            "<holder table busy> query=Q02 query_age_ms=91000"
        );
    }

    #[test]
    fn watchdog_snapshot_does_not_wait_for_holder_table() {
        let held = StdMutex::new(Vec::new());
        let _locked = held.lock().unwrap();
        assert_eq!(snapshot_of(1, &held, None), "<holder table busy>");
    }
}

#[cfg(test)]
mod caller_tests {
    use super::*;

    #[track_caller]
    fn wrapper<T>(mutex: &Mutex<T>) -> impl std::future::Future<Output = LabeledGuard<'_, T>> {
        mutex.lock()
    }

    fn assert_site<T>(mutex: &Mutex<T>, line: u32) {
        let label = holder_of(addr(mutex))
            .expect("acquire records holder")
            .label;
        assert_eq!(label.to_string(), format!("{}:{line}", file!()));
    }

    #[tokio::test]
    async fn plain_async_acquire_preserves_caller_through_wrapper_and_deferred_poll() {
        let mutex = Mutex::new(());
        let line = line!() + 1;
        let future = wrapper(&mutex);
        tokio::task::yield_now().await;
        let guard = future.await;
        assert_site(&mutex, line);
        assert!(mutex.try_lock().is_err());
        drop(guard);
        assert_eq!(holder_of(addr(&mutex)), None);
    }

    #[test]
    fn plain_try_and_blocking_acquires_report_original_caller() {
        let mutex = Mutex::new(());
        let line = line!() + 1;
        let guard = mutex.try_lock().unwrap();
        assert_site(&mutex, line);
        drop(guard);
        let line = line!() + 1;
        let guard = mutex.blocking_lock();
        assert_site(&mutex, line);
        drop(guard);
        assert_eq!(holder_of(addr(&mutex)), None);
    }

    #[tokio::test]
    async fn owned_acquire_keeps_holder_alive_until_release() {
        let mutex = Arc::new(Mutex::new(1));
        let line = line!() + 1;
        let guard = Arc::clone(&mutex).lock_owned().await;
        assert_site(&mutex, line);
        assert!(Arc::try_unwrap(Arc::clone(&mutex)).is_err());
        drop(guard);
        assert_eq!(holder_of(addr(&mutex)), None);
        let line = line!() + 1;
        let guard = Arc::clone(&mutex).try_lock_owned().unwrap();
        assert_site(&mutex, line);
        assert!(Arc::clone(&mutex).try_lock_owned().is_err());
        drop(guard);
        assert_eq!(Arc::try_unwrap(mutex).unwrap().into_inner(), 1);
    }
}
