//! Cheap per-loop observability for the hub daemon's periodic background loops
//! (#4057).
//!
//! #4053 took indirect evidence to find a loop that burned a core: no `perf`
//! on the hub, no per-loop counters. Each instrumented loop now counts its
//! passes, their wall time and the time its passes held the shared Store lock,
//! all in process atomics: bounded (one slot per loop of a closed set),
//! allocation-free on the hot path and secret-free (names and numbers only).
//! #9145: A bounded table names the busiest holders outside those passes.
//!
//! A pass is bracketed by [`pass`] (RAII) inside a task that was wrapped by
//! [`task_scope`], or by [`observe`], which does both for one future. The
//! store lock's guards report each hold on drop ([`note_lock_hold`]); the hold
//! is charged to the pass that is current in the dropping task (or thread, for
//! the sampler thread). Passes nest: the inner pass is charged its own lock
//! time and the outer pass's wall time still includes it.
//!
//! A single hold longer than [`SLOW_HOLD`] logs one `warn` line, at most one
//! per [`WARN_EVERY`]; the suppressed count rides on the next line.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::store_lock::Label;

/// A single Store-lock hold longer than this logs one warning.
pub const SLOW_HOLD: Duration = Duration::from_secs(1);
/// Minimum spacing of the slow-hold warning lines.
pub const WARN_EVERY: Duration = Duration::from_secs(60);

/// The instrumented loops: a closed set, so the table is a fixed array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loop {
    /// Bounded library-QA tick (`rolling_queue/bounded_qa.rs`, 5 s).
    BoundedQa,
    /// Predicate-wake evaluator fast lane (`scheduler::process_due_wake_when`, 5 s).
    WakeEvaluator,
    /// Scheduler due-job poll: delivers due wakes, manager notices and
    /// terminal watches (`scheduler::process_due_jobs`).
    NoticeDelivery,
    /// One `health_anomaly` predicate evaluation (the store-facts read).
    HealthAnomaly,
    /// Rolling-queue publication loop (`rolling_queue::run_rolling_queue_loop`, 5 s).
    RollingQueue,
    /// The `rsid-resource-sampler` thread (`governor.rs`, 500 ms).
    ResourceSampler,
    /// Prepared target-reclaim recovery (`main.rs`, 1 s).
    Reclaim,
    // #9145: auto-dispatch housekeeping tick (`main.rs`, 15 s).
    AutoDispatch,
    // #9145: manager coordinator reconciliation loop (`main.rs`).
    ManagerReconcile,
}

impl Loop {
    pub const ALL: [Loop; 9] = [
        Loop::BoundedQa,
        Loop::WakeEvaluator,
        Loop::NoticeDelivery,
        Loop::HealthAnomaly,
        Loop::RollingQueue,
        Loop::ResourceSampler,
        Loop::Reclaim,
        Loop::AutoDispatch,
        Loop::ManagerReconcile,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Loop::BoundedQa => "bounded_qa",
            Loop::WakeEvaluator => "wake_evaluator",
            Loop::NoticeDelivery => "notice_delivery",
            Loop::HealthAnomaly => "health_anomaly",
            Loop::RollingQueue => "rolling_queue",
            Loop::ResourceSampler => "resource_sampler",
            Loop::Reclaim => "reclaim",
            Loop::AutoDispatch => "auto_dispatch",
            Loop::ManagerReconcile => "manager_reconcile",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Default)]
struct Slot {
    passes: AtomicU64,
    wall_ns: AtomicU64,
    max_wall_ns: AtomicU64,
    lock_hold_ns: AtomicU64,
    slow_holds: AtomicU64,
    fallbacks: AtomicU64,
    cpu_ns: AtomicU64,
}

#[derive(Default)]
struct CpuSlot {
    passes: AtomicU64,
    cpu_ns: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum PassKey {
    Static(&'static str),
    Rpc(&'static str),
}

impl PassKey {
    fn name(self) -> String {
        match self {
            Self::Static(name) => name.to_owned(),
            Self::Rpc(method) => format!("rpc:{method}"),
        }
    }
}

#[derive(Default)]
struct PassCpuTable {
    entries: HashMap<PassKey, CpuSlot>,
    overflow: CpuSlot,
}

struct Table {
    slots: [Slot; Loop::ALL.len()],
    holders: Mutex<Holders>,
    pass_cpu: RwLock<PassCpuTable>,
}

const MAX_HOLDERS: usize = 8192;
const REPORTED_HOLDERS: usize = 32;
const MAX_CPU_PASSES: usize = 8192;
const REPORTED_CPU_PASSES: usize = 32;

#[derive(Clone, Copy, Default)]
struct Holds {
    count: u64,
    total_ns: u64,
    max_ns: u64,
    slow: u64,
}

impl Holds {
    fn merge(&mut self, other: Self) {
        self.count += other.count;
        self.total_ns += other.total_ns;
        self.max_ns = self.max_ns.max(other.max_ns);
        self.slow += other.slow;
    }

    fn row(self, name: String) -> LoopSnapshot {
        LoopSnapshot {
            name,
            passes: self.count,
            wall_us_total: self.total_ns / 1_000,
            wall_us_max: self.max_ns / 1_000,
            store_lock_hold_us_total: self.total_ns / 1_000,
            slow_store_holds: self.slow,
            fallbacks: 0,
            cpu_ms: 0,
        }
    }
}

#[derive(Default)]
struct Holders {
    labels: HashMap<Label, Holds>,
    overflow: Holds,
}

impl Holders {
    fn record(&mut self, label: Label, held: Duration) {
        let room = self.labels.len() < MAX_HOLDERS;
        let counts = if room {
            self.labels.entry(label).or_default()
        } else {
            self.labels.get_mut(&label).unwrap_or(&mut self.overflow)
        };
        let held_ns = duration_ns(held);
        counts.merge(Holds {
            count: 1,
            total_ns: held_ns,
            max_ns: held_ns,
            slow: u64::from(held > SLOW_HOLD),
        });
    }
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| Table {
        slots: std::array::from_fn(|_| Slot::default()),
        holders: Mutex::new(Holders::default()),
        pass_cpu: RwLock::new(PassCpuTable::default()),
    })
}

/// Counters of one loop since the daemon started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopSnapshot {
    pub name: String,
    pub passes: u64,
    pub wall_us_total: u64,
    pub wall_us_max: u64,
    pub store_lock_hold_us_total: u64,
    pub slow_store_holds: u64,
    pub fallbacks: u64,
    pub cpu_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PassCpuSnapshot {
    pub name: String,
    pub cpu_ms: u64,
    pub passes: u64,
    pub cpu_ms_per_pass: f64,
}

pub fn note_fallback(looped: Loop) {
    table().slots[looped.index()]
        .fallbacks
        .fetch_add(1, Ordering::Relaxed);
}

// #9145: report the busiest holders, with the remaining time counted once in other.
#[must_use]
pub fn snapshot() -> Vec<LoopSnapshot> {
    let table = table();
    let row = |name: &'static str, slot: &Slot| LoopSnapshot {
        name: name.to_owned(),
        passes: slot.passes.load(Ordering::Relaxed),
        wall_us_total: slot.wall_ns.load(Ordering::Relaxed) / 1_000,
        wall_us_max: slot.max_wall_ns.load(Ordering::Relaxed) / 1_000,
        store_lock_hold_us_total: slot.lock_hold_ns.load(Ordering::Relaxed) / 1_000,
        slow_store_holds: slot.slow_holds.load(Ordering::Relaxed),
        fallbacks: slot.fallbacks.load(Ordering::Relaxed),
        cpu_ms: slot.cpu_ns.load(Ordering::Relaxed) / 1_000_000,
    };
    let mut rows: Vec<LoopSnapshot> = Loop::ALL
        .iter()
        .map(|looped| row(looped.name(), &table.slots[looped.index()]))
        .collect();
    let (holders, overflow) = {
        let holders = table
            .holders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (holders.labels.clone(), holders.overflow)
    };
    rows.extend(holder_rows(holders, overflow, REPORTED_HOLDERS));
    rows
}

fn record_pass_cpu(key: PassKey, passes: u64, cpu_ns: u64) {
    let lock = &table().pass_cpu;
    {
        let guard = lock.read().unwrap_or_else(|error| error.into_inner());
        if let Some(slot) = guard.entries.get(&key) {
            slot.passes.fetch_add(passes, Ordering::Relaxed);
            slot.cpu_ns.fetch_add(cpu_ns, Ordering::Relaxed);
            return;
        }
        if guard.entries.len() >= MAX_CPU_PASSES {
            guard.overflow.passes.fetch_add(passes, Ordering::Relaxed);
            guard.overflow.cpu_ns.fetch_add(cpu_ns, Ordering::Relaxed);
            return;
        }
    }
    let mut guard = lock.write().unwrap_or_else(|error| error.into_inner());
    let slot = if guard.entries.contains_key(&key) || guard.entries.len() < MAX_CPU_PASSES {
        guard.entries.entry(key).or_default()
    } else {
        &guard.overflow
    };
    slot.passes.fetch_add(passes, Ordering::Relaxed);
    slot.cpu_ns.fetch_add(cpu_ns, Ordering::Relaxed);
}

#[allow(clippy::cast_precision_loss)]
fn pass_cpu_row(name: String, passes: u64, cpu_ns: u64) -> PassCpuSnapshot {
    let cpu_ms = cpu_ns / 1_000_000;
    let cpu_ms_per_pass = if passes > 0 {
        (cpu_ns as f64 / 1_000_000.0) / passes as f64
    } else {
        0.0
    };
    PassCpuSnapshot {
        name,
        cpu_ms,
        passes,
        cpu_ms_per_pass,
    }
}

fn rank_cpu_rows(
    entries: HashMap<String, (u64, u64)>,
    mut other: (u64, u64),
    limit: usize,
) -> Vec<PassCpuSnapshot> {
    let mut ranked: Vec<(String, u64, u64)> = entries
        .into_iter()
        .filter(|(_, (passes, cpu_ns))| *passes > 0 || *cpu_ns > 0)
        .map(|(name, (passes, cpu_ns))| (name, passes, cpu_ns))
        .collect();
    ranked.sort_unstable_by(|left, right| {
        right
            .2
            .cmp(&left.2)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| left.0.cmp(&right.0))
    });
    let mut rows = Vec::with_capacity(ranked.len().min(limit) + 1);
    for (index, (name, passes, cpu_ns)) in ranked.into_iter().enumerate() {
        if index < limit {
            rows.push(pass_cpu_row(name, passes, cpu_ns));
        } else {
            other.0 = other.0.saturating_add(passes);
            other.1 = other.1.saturating_add(cpu_ns);
        }
    }
    if other.0 > 0 || other.1 > 0 {
        rows.push(pass_cpu_row("other".to_owned(), other.0, other.1));
    }
    rows
}

// #9457: a static pass named like a loop, rpc, summary or already-prefixed row keeps its own row.
fn merge_key(key: PassKey) -> String {
    match key {
        PassKey::Static(name)
            if name.starts_with("rpc:")
                || name.starts_with("pass:")
                || name == "other"
                || name == "unattributed"
                || Loop::ALL.iter().any(|looped| looped.name() == name) =>
        {
            format!("pass:{name}")
        }
        key => key.name(),
    }
}

// #9457: process CPU minus the attributed sum, so the info reader sees the share the table misses.
fn unattributed_cpu_row(process: Option<Duration>, attributed_ns: u64) -> Option<PassCpuSnapshot> {
    process.map(|process| {
        let cpu_ns = duration_ns(process).saturating_sub(attributed_ns);
        pass_cpu_row("unattributed".to_owned(), 0, cpu_ns)
    })
}

// #9442: rank top CPU consumers across instrumented loops, blocking passes and RPCs.
#[must_use]
pub fn cpu_snapshot() -> Vec<PassCpuSnapshot> {
    let table = table();
    let mut merged: HashMap<String, (u64, u64)> = HashMap::new();
    let mut attributed_ns: u64 = 0;
    for looped in Loop::ALL {
        let slot = &table.slots[looped.index()];
        let passes = slot.passes.load(Ordering::Relaxed);
        let cpu_ns = slot.cpu_ns.load(Ordering::Relaxed);
        if passes > 0 || cpu_ns > 0 {
            attributed_ns = attributed_ns.saturating_add(cpu_ns);
            merged.insert(looped.name().to_owned(), (passes, cpu_ns));
        }
    }
    let overflow = {
        let guard = table
            .pass_cpu
            .read()
            .unwrap_or_else(|error| error.into_inner());
        for (key, slot) in &guard.entries {
            let passes = slot.passes.load(Ordering::Relaxed);
            let cpu_ns = slot.cpu_ns.load(Ordering::Relaxed);
            if passes > 0 || cpu_ns > 0 {
                attributed_ns = attributed_ns.saturating_add(cpu_ns);
                let entry = merged.entry(merge_key(*key)).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(passes);
                entry.1 = entry.1.saturating_add(cpu_ns);
            }
        }
        (
            guard.overflow.passes.load(Ordering::Relaxed),
            guard.overflow.cpu_ns.load(Ordering::Relaxed),
        )
    };
    attributed_ns = attributed_ns.saturating_add(overflow.1);
    let mut rows = rank_cpu_rows(merged, overflow, REPORTED_CPU_PASSES);
    if let Some(row) = unattributed_cpu_row(process_cpu_time(), attributed_ns) {
        rows.push(row);
    }
    rows
}

fn holder_rows(
    holders: HashMap<Label, Holds>,
    mut other: Holds,
    limit: usize,
) -> Vec<LoopSnapshot> {
    let mut ranked: Vec<_> = holders.into_iter().collect();
    ranked.sort_unstable_by(|(left_label, left), (right_label, right)| {
        right
            .total_ns
            .cmp(&left.total_ns)
            .then_with(|| left_label.cmp(right_label))
    });
    let mut rows = Vec::with_capacity(ranked.len().min(limit) + 1);
    for (i, (label, counts)) in ranked.into_iter().enumerate() {
        if i < limit {
            rows.push(counts.row(label.stats_name()));
        } else {
            other.merge(counts);
        }
    }
    rows.push(other.row("other".to_owned()));
    rows
}

struct TaskSlot {
    current: Cell<Option<Loop>>,
    // #9442: remembers a loop whose pass started and ended within one poll.
    seen_in_poll: Cell<Option<Loop>>,
}

tokio::task_local! {
    static TASK_CURRENT: TaskSlot;
    static RPC_HOLDER: Option<&'static str>;
}

pub fn rpc_scope<F: Future>(
    method: Option<&'static str>,
    future: F,
) -> impl Future<Output = F::Output> {
    RPC_HOLDER.scope(
        method,
        observe_key(PassKey::Rpc(method.unwrap_or("other")), future),
    )
}

thread_local! {
    static THREAD_CURRENT: Cell<Option<Loop>> = const { Cell::new(None) };
    // #9442: inner passes' CPU on this thread so nested outer passes do not double-count it.
    static NESTED_CPU_NS: Cell<u64> = const { Cell::new(0) };
}

struct ThreadCpuSpan {
    started: Option<Duration>,
    child_before: u64,
}

impl ThreadCpuSpan {
    fn start() -> Self {
        Self {
            started: thread_cpu_time(),
            child_before: NESTED_CPU_NS.with(Cell::get),
        }
    }

    fn finish(self) -> u64 {
        let (Some(before), Some(after)) = (self.started, thread_cpu_time()) else {
            return 0;
        };
        let total = duration_ns(after.saturating_sub(before));
        let child_after = NESTED_CPU_NS.with(Cell::get);
        let child_delta = child_after.wrapping_sub(self.child_before);
        let own = total.saturating_sub(child_delta);
        NESTED_CPU_NS.with(|cell| cell.set(child_after.wrapping_add(own)));
        own
    }
}

/// Where a pass's attribution lives. A task's cell follows it across worker
/// threads; the thread cell is only sound on a dedicated thread, never on a
/// Tokio worker where other tasks would inherit it across an await.
#[derive(Clone, Copy)]
enum Home {
    Task,
    Thread,
    /// A pass outside any [`task_scope`]: timed, but its lock holds are not
    /// attributed.
    Unscoped,
}

fn set_current(home: Home, value: Option<Loop>) -> Option<Loop> {
    match home {
        Home::Task => TASK_CURRENT
            .try_with(|slot| {
                if value.is_some() {
                    slot.seen_in_poll.set(value);
                }
                slot.current.replace(value)
            })
            .unwrap_or(None),
        Home::Thread => THREAD_CURRENT.with(|cell| cell.replace(value)),
        Home::Unscoped => None,
    }
}

fn current() -> Option<Loop> {
    match TASK_CURRENT.try_with(|slot| slot.current.get()) {
        Ok(current) => current,
        Err(_) => THREAD_CURRENT.with(Cell::get),
    }
}

async fn meter_loop_scope<F: Future>(future: F) -> F::Output {
    tokio::pin!(future);
    std::future::poll_fn(|cx| {
        struct PollGuard {
            span: Option<ThreadCpuSpan>,
            before_loop: Option<Loop>,
        }
        impl Drop for PollGuard {
            fn drop(&mut self) {
                let target = TASK_CURRENT
                    .try_with(|slot| slot.current.get().or_else(|| slot.seen_in_poll.get()))
                    .ok()
                    .flatten()
                    .or(self.before_loop);
                if let Some(looped) = target
                    && let Some(span) = self.span.take()
                {
                    let cpu_ns = span.finish();
                    if cpu_ns > 0 {
                        table().slots[looped.index()]
                            .cpu_ns
                            .fetch_add(cpu_ns, Ordering::Relaxed);
                    }
                }
            }
        }
        let before_loop = TASK_CURRENT
            .try_with(|slot| {
                let current = slot.current.get();
                slot.seen_in_poll.set(current);
                current
            })
            .ok()
            .flatten();
        let _guard = PollGuard {
            span: Some(ThreadCpuSpan::start()),
            before_loop,
        };
        future.as_mut().poll(cx)
    })
    .await
}

async fn observe_key<F: Future>(key: PassKey, future: F) -> F::Output {
    tokio::pin!(future);
    struct Finish {
        key: PassKey,
        cpu_ns: u64,
    }
    impl Drop for Finish {
        fn drop(&mut self) {
            record_pass_cpu(self.key, 1, self.cpu_ns);
        }
    }
    let mut finish = Finish { key, cpu_ns: 0 };
    std::future::poll_fn(|cx| {
        struct PollGuard<'a> {
            span: Option<ThreadCpuSpan>,
            cpu_ns: &'a mut u64,
        }
        impl Drop for PollGuard<'_> {
            fn drop(&mut self) {
                if let Some(span) = self.span.take() {
                    *self.cpu_ns = self.cpu_ns.saturating_add(span.finish());
                }
            }
        }
        let _poll = PollGuard {
            span: Some(ThreadCpuSpan::start()),
            cpu_ns: &mut finish.cpu_ns,
        };
        future.as_mut().poll(cx)
    })
    .await
}

pub async fn observe_pass<F: Future>(name: &'static str, future: F) -> F::Output {
    observe_key(PassKey::Static(name), future).await
}

pub fn blocking_pass<R>(name: &'static str, work: impl FnOnce() -> R) -> R {
    struct Guard {
        name: &'static str,
        span: Option<ThreadCpuSpan>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let cpu_ns = self.span.take().map_or(0, ThreadCpuSpan::finish);
            record_pass_cpu(PassKey::Static(self.name), 1, cpu_ns);
        }
    }
    let _guard = Guard {
        name,
        span: Some(ThreadCpuSpan::start()),
    };
    work()
}

pub fn spawn_blocking<F, R>(name: &'static str, work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(move || blocking_pass(name, work))
}

/// Give `future` its own "current pass" cell so [`pass`] guards held across its
/// awaits keep their attribution when the task moves between worker threads.
pub fn task_scope<F: Future>(future: F) -> impl Future<Output = F::Output> {
    TASK_CURRENT.scope(
        TaskSlot {
            current: Cell::new(None),
            seen_in_poll: Cell::new(None),
        },
        meter_loop_scope(future),
    )
}

// #9213: the loop this task's lock holds are charged to, to carry into a task it spawns.
#[must_use]
pub fn current_loop() -> Option<Loop> {
    current()
}

// #9213: a spawned task's own cell, already attributed to its parent's loop and counted as no pass.
pub fn inherit_scope<F: Future>(
    looped: Option<Loop>,
    future: F,
) -> impl Future<Output = F::Output> {
    TASK_CURRENT.scope(
        TaskSlot {
            current: Cell::new(looped),
            seen_in_poll: Cell::new(looped),
        },
        meter_loop_scope(future),
    )
}

/// Run one pass of `looped` as `future`: [`task_scope`] plus a [`pass`].
pub async fn observe<F: Future>(looped: Loop, future: F) -> F::Output {
    task_scope(async move {
        let _pass = pass(looped);
        future.await
    })
    .await
}

/// One pass of a loop, recorded when dropped. Inside a [`task_scope`] (or on a
/// dedicated thread, via [`thread_pass`]) the Store-lock holds made while it
/// lives are charged to it.
#[must_use = "a pass is recorded when the guard drops"]
pub struct Pass {
    looped: Loop,
    started: Instant,
    home: Home,
    previous: Option<Loop>,
    cpu_span: Option<ThreadCpuSpan>,
}

fn begin(looped: Loop, home: Home) -> Pass {
    let cpu_span = matches!(home, Home::Thread).then(ThreadCpuSpan::start);
    Pass {
        looped,
        started: Instant::now(),
        home,
        previous: set_current(home, Some(looped)),
        cpu_span,
    }
}

/// Begin a pass of `looped` in an async task; it ends when the guard drops.
/// Without an enclosing [`task_scope`] the pass is timed but its lock holds
/// are not attributed.
pub fn pass(looped: Loop) -> Pass {
    let home = if TASK_CURRENT.try_with(|_| ()).is_ok() {
        Home::Task
    } else {
        Home::Unscoped
    };
    begin(looped, home)
}

/// Begin a pass on a dedicated (non-Tokio) thread, such as the resource
/// sampler. Never call it on a Tokio worker: the thread cell would leak into
/// other tasks across an await.
pub fn thread_pass(looped: Loop) -> Pass {
    begin(looped, Home::Thread)
}

impl Drop for Pass {
    fn drop(&mut self) {
        set_current(self.home, self.previous);
        let wall = duration_ns(self.started.elapsed());
        let slot = &table().slots[self.looped.index()];
        slot.passes.fetch_add(1, Ordering::Relaxed);
        slot.wall_ns.fetch_add(wall, Ordering::Relaxed);
        slot.max_wall_ns.fetch_max(wall, Ordering::Relaxed);
        if let Some(span) = self.cpu_span.take() {
            let cpu_ns = span.finish();
            if cpu_ns > 0 {
                slot.cpu_ns.fetch_add(cpu_ns, Ordering::Relaxed);
            }
        }
    }
}

fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// At most one admitted event per `every`; counts the ones it suppressed.
pub struct RateLimit {
    /// Milliseconds on the caller's clock at the last admit; `u64::MAX` = never.
    last_ms: AtomicU64,
    suppressed: AtomicU64,
}

impl RateLimit {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_ms: AtomicU64::new(u64::MAX),
            suppressed: AtomicU64::new(0),
        }
    }

    /// `Some(suppressed since the last admit)` when an event at `now_ms` may be
    /// reported, `None` when it is suppressed (and counted).
    pub fn admit(&self, now_ms: u64, every: Duration) -> Option<u64> {
        let every_ms = u64::try_from(every.as_millis()).unwrap_or(u64::MAX);
        let last = self.last_ms.load(Ordering::Relaxed);
        let due = last == u64::MAX || now_ms.saturating_sub(last) >= every_ms;
        if due
            && self
                .last_ms
                .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            return Some(self.suppressed.swap(0, Ordering::Relaxed));
        }
        self.suppressed.fetch_add(1, Ordering::Relaxed);
        None
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::new()
    }
}

fn process_clock_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

static WARN_LIMIT: RateLimit = RateLimit::new();

/// Charge a Store-lock hold of `held` taken at `label` to the current pass and
/// warn when it was slow. Called by the lock's guards on drop.
pub(crate) fn note_lock_hold(
    label: Label,
    held: Duration,
    slowest_query: Option<crate::store_query::QueryTime>,
    mark: &crate::hold_usage::ThreadMark,
) {
    let usage = (held > DETAIL_HOLD).then(|| mark.usage_since());
    report_hold(
        &WARN_LIMIT,
        process_clock_ms(),
        label,
        held,
        slowest_query,
        usage,
    );
}

pub const DETAIL_HOLD: Duration = Duration::from_secs(2);

pub const UNSUPPRESSED_HOLD: Duration = Duration::from_secs(8);

/// [`note_lock_hold`] against an explicit limiter and clock. Returns whether a
/// warning line was logged.
fn report_hold(
    limit: &RateLimit,
    now_ms: u64,
    label: Label,
    held: Duration,
    slowest_query: Option<crate::store_query::QueryTime>,
    usage: Option<crate::hold_usage::HoldUsage>,
) -> bool {
    let looped = current();
    if let Some(looped) = looped {
        let slot = &table().slots[looped.index()];
        slot.lock_hold_ns
            .fetch_add(duration_ns(held), Ordering::Relaxed);
        if held > SLOW_HOLD {
            slot.slow_holds.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        let holder = RPC_HOLDER
            .try_with(|method| *method)
            .ok()
            .flatten()
            .map_or(label, Label::Rpc);
        table()
            .holders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(holder, held);
    }
    if held <= SLOW_HOLD {
        return false;
    }
    // #9190: a hold over 8 s is always logged and never spends the limiter
    let suppressed = if held > UNSUPPRESSED_HOLD {
        0
    } else {
        let Some(suppressed) = limit.admit(now_ms, WARN_EVERY) else {
            return false;
        };
        suppressed
    };
    tracing::warn!(
        holder = %label,
        held_ms = u64::try_from(held.as_millis()).unwrap_or(u64::MAX),
        pass_loop = looped.map_or("other", Loop::name),
        suppressed_since_last = suppressed,
        query = slowest_query.map_or("none", |query| query.id.name()),
        query_ms = slowest_query.map_or(0, |query| query.ms),
        thread_usage = usage.map(crate::hold_usage::HoldUsage::name),
        major_faults = usage.and_then(crate::hold_usage::HoldUsage::major_faults),
        blocks_read = usage.and_then(crate::hold_usage::HoldUsage::blocks_read),
        cpu_ms = usage.and_then(crate::hold_usage::HoldUsage::cpu_ms),
        run_delay_ms = usage.and_then(crate::hold_usage::HoldUsage::run_delay_ms),
        "store lock held over 1 s by one pass"
    );
    true
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn thread_cpu_time() -> Option<Duration> {
    let spec = nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).ok()?;
    let seconds = u64::try_from(spec.tv_sec()).ok()?;
    let nanos = u32::try_from(spec.tv_nsec()).ok()?;
    Some(Duration::new(seconds, nanos))
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn thread_cpu_time() -> Option<Duration> {
    None
}

/// CPU time (user + system) the whole process has used, when the platform can
/// say. Linux only today.
#[cfg(target_os = "linux")]
#[must_use]
pub fn process_cpu_time() -> Option<Duration> {
    let spec = nix::time::clock_gettime(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID).ok()?;
    let seconds = u64::try_from(spec.tv_sec()).ok()?;
    let nanos = u32::try_from(spec.tv_nsec()).ok()?;
    Some(Duration::new(seconds, nanos))
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn process_cpu_time() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn counters(looped: Loop) -> LoopSnapshot {
        snapshot()
            .into_iter()
            .find(|row| row.name == looped.name())
            .expect("every loop has a row")
    }

    #[test]
    fn snapshot_has_all_loops_and_bounded_holder_rows() {
        let rows = snapshot();
        for (row, looped) in rows.iter().zip(Loop::ALL) {
            assert_eq!(row.name, looped.name());
        }
        assert!(
            (Loop::ALL.len() + 1..=Loop::ALL.len() + REPORTED_HOLDERS + 1).contains(&rows.len())
        );
        assert_eq!(rows.last().map(|row| row.name.as_str()), Some("other"));
    }

    #[test]
    fn recurring_holds_rank_by_total_and_remaining_time_is_counted_once() {
        let mut holders = Holders::default();
        for _ in 0..3 {
            holders.record(Label::Explicit("frequent"), Duration::from_millis(800));
        }
        holders.record(Label::Explicit("slow"), Duration::from_secs(2));
        let rows = holder_rows(holders.labels, holders.overflow, 1);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "holder:frequent");
        assert_eq!(rows[0].passes, 3);
        assert_eq!(rows[0].store_lock_hold_us_total, 2_400_000);
        assert_eq!(rows[0].wall_us_max, 800_000);
        assert_eq!(rows[1].name, "other");
        assert_eq!(rows[1].passes, 1);
        assert_eq!(rows[1].store_lock_hold_us_total, 2_000_000);
        assert_eq!(rows[1].slow_store_holds, 1);
    }

    #[tokio::test]
    async fn drops_charge_explicit_caller_and_rpc_holders_and_preserve_loop_attribution() {
        let store = Arc::new(crate::store_lock::Mutex::new(0));
        let explicit = Label::Explicit("test::9145");
        drop(crate::store_lock::lock(&store, "test::9145").await);
        let caller = std::panic::Location::caller();
        drop(store.lock_at(caller).await);
        rpc_scope(Some("TestStoreStats9145"), async {
            drop(Arc::clone(&store).lock_owned().await);
            observe(Loop::HealthAnomaly, async {
                drop(store.lock().await);
            })
            .await;
        })
        .await;
        let holders = table().holders.lock().unwrap();
        for label in [
            explicit,
            Label::Caller(caller),
            Label::Rpc("TestStoreStats9145"),
        ] {
            assert_eq!(
                holders.labels.get(&label).map(|counts| counts.count),
                Some(1)
            );
        }
    }

    #[tokio::test]
    async fn passes_and_wall_time_advance_and_the_max_is_kept() {
        let before = counters(Loop::Reclaim);
        for _ in 0..3 {
            observe(Loop::Reclaim, async {
                tokio::time::sleep(Duration::from_millis(2)).await;
            })
            .await;
        }
        let after = counters(Loop::Reclaim);
        assert!(after.passes >= before.passes + 3);
        assert!(after.wall_us_total >= before.wall_us_total + 3 * 2_000);
        assert!(after.wall_us_max >= 2_000);
    }

    #[tokio::test]
    async fn lock_holds_are_charged_to_the_pass_that_made_them() {
        let mutex = Arc::new(crate::store_lock::Mutex::new(0u32));
        let before = counters(Loop::HealthAnomaly);
        let inside = Arc::clone(&mutex);
        observe(Loop::HealthAnomaly, async move {
            let mut guard = inside.lock().await;
            *guard += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        })
        .await;
        let after = counters(Loop::HealthAnomaly);
        assert!(after.store_lock_hold_us_total >= before.store_lock_hold_us_total + 5_000);
        assert_eq!(*mutex.lock().await, 1);
    }

    // #9213: a task spawned from a pass keeps charging its holds to that pass's loop, and counts no pass of its own.
    #[tokio::test]
    async fn a_spawned_task_inherits_the_loop_its_holds_are_charged_to() {
        let mutex = Arc::new(crate::store_lock::Mutex::new(0u32));
        let before = counters(Loop::BoundedQa);
        let inside = Arc::clone(&mutex);
        let seen = observe(Loop::BoundedQa, async move {
            let parent = current_loop();
            let child = tokio::spawn(inherit_scope(parent, async move {
                let mut guard = inside.lock().await;
                *guard += 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
                current_loop()
            }));
            (parent, child.await.unwrap())
        })
        .await;
        assert_eq!(seen, (Some(Loop::BoundedQa), Some(Loop::BoundedQa)));
        let after = counters(Loop::BoundedQa);
        assert!(after.store_lock_hold_us_total >= before.store_lock_hold_us_total + 5_000);
        assert_eq!(current_loop(), None);
    }

    #[test]
    fn a_plain_thread_pass_counts_without_a_task_scope() {
        let before = counters(Loop::ResourceSampler);
        std::thread::spawn(|| {
            let _pass = thread_pass(Loop::ResourceSampler);
            std::thread::sleep(Duration::from_millis(2));
        })
        .join()
        .unwrap();
        let after = counters(Loop::ResourceSampler);
        assert!(after.passes > before.passes);
        assert!(after.wall_us_total >= before.wall_us_total + 2_000);
    }

    #[test]
    fn rate_limit_admits_one_per_window_and_counts_the_rest() {
        let limit = RateLimit::new();
        let every = Duration::from_secs(60);
        assert_eq!(limit.admit(1_000, every), Some(0));
        assert_eq!(limit.admit(2_000, every), None);
        assert_eq!(limit.admit(59_999, every), None);
        // The next window reports how many lines were suppressed.
        assert_eq!(limit.admit(61_000, every), Some(2));
        assert_eq!(limit.admit(61_001, every), None);
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn slow_holds_warn_once_per_window_and_fast_holds_never() {
        let logs = LogBuffer::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let limit = RateLimit::new();
        let slow = Duration::from_millis(1_500);
        let query = Some(crate::store_query::QueryTime {
            id: crate::store_query::QueryId::Q02TicketBudgetAncestry,
            ms: 1_400,
        });
        let (first, fast, second, later) = crate::test_tracing::with_default(subscriber, || {
            (
                report_hold(
                    &limit,
                    10,
                    Label::Explicit("test::slow_holder"),
                    slow,
                    query,
                    None,
                ),
                report_hold(
                    &limit,
                    20,
                    Label::Explicit("test::fast_holder"),
                    Duration::from_millis(900),
                    None,
                    None,
                ),
                report_hold(
                    &limit,
                    30,
                    Label::Explicit("test::slow_holder"),
                    slow,
                    None,
                    None,
                ),
                report_hold(
                    &limit,
                    60_100,
                    Label::Explicit("test::slow_holder"),
                    slow,
                    None,
                    None,
                ),
            )
        });
        assert!(first, "the first slow hold warns");
        assert!(!fast, "a hold under the threshold never warns");
        assert!(!second, "a second slow hold in the window is suppressed");
        assert!(later, "the next window warns again");
        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(captured.matches("store lock held over 1 s").count(), 2);
        assert!(captured.contains("holder=test::slow_holder"));
        assert!(captured.contains("suppressed_since_last=1"));
        // The statement that dominated the hold is named by id and time only.
        assert!(captured.contains("query=\"Q02\""), "{captured}");
        assert!(captured.contains("query_ms=1400"), "{captured}");
        assert!(captured.contains("query=\"none\""), "{captured}");
    }

    fn capture<R>(run: impl FnOnce() -> R) -> (R, String) {
        let logs = LogBuffer::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let result = crate::test_tracing::with_default(subscriber, run);
        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        (result, captured)
    }

    #[test]
    fn a_slow_hold_line_carries_the_holding_threads_usage() {
        use crate::hold_usage::HoldUsage;
        let usage = HoldUsage::SameThread {
            major_faults: 12,
            blocks_read: 345,
            cpu_ms: 67,
            run_delay_ms: Some(890),
        };
        let (logged, captured) = capture(|| {
            report_hold(
                &RateLimit::new(),
                10,
                Label::Explicit("test::slow_holder"),
                Duration::from_millis(3_000),
                None,
                Some(usage),
            )
        });
        assert!(logged, "{captured}");
        assert!(
            captured.contains("thread_usage=\"same_thread\""),
            "{captured}"
        );
        assert!(captured.contains("major_faults=12"), "{captured}");
        assert!(captured.contains("blocks_read=345"), "{captured}");
        assert!(captured.contains("cpu_ms=67"), "{captured}");
        assert!(captured.contains("run_delay_ms=890"), "{captured}");
    }

    #[test]
    fn a_hold_over_8_s_is_logged_when_the_limit_was_just_used() {
        let limit = RateLimit::new();
        let (lines, captured) = capture(|| {
            let first = report_hold(
                &limit,
                10,
                Label::Explicit("test::first"),
                Duration::from_millis(1_500),
                None,
                None,
            );
            let short = report_hold(
                &limit,
                20,
                Label::Explicit("test::short"),
                Duration::from_millis(1_500),
                None,
                None,
            );
            let long = report_hold(
                &limit,
                30,
                Label::Explicit("test::very_slow"),
                Duration::from_millis(8_100),
                None,
                None,
            );
            (first, short, long)
        });
        assert_eq!(lines, (true, false, true), "{captured}");
        assert!(captured.contains("holder=test::very_slow"), "{captured}");
        assert_eq!(
            limit.admit(60_100, WARN_EVERY),
            Some(1),
            "only the short hold was suppressed"
        );
    }

    fn burn_thread_cpu(target: Duration) {
        let wall = Instant::now();
        if let Some(begin) = thread_cpu_time() {
            while thread_cpu_time().unwrap_or(begin).saturating_sub(begin) < target
                && wall.elapsed() < Duration::from_secs(10)
            {
                std::hint::black_box(0_u64);
            }
        } else {
            while wall.elapsed() < target {
                std::hint::black_box(0_u64);
            }
        }
    }

    #[tokio::test]
    async fn blocking_pass_attributes_cpu_and_totals_are_monotonic_9442() {
        let name = "test_blocking_pass_9442";
        let find = || cpu_snapshot().into_iter().find(|row| row.name == name);
        assert!(find().is_none());

        spawn_blocking(name, || burn_thread_cpu(Duration::from_millis(3)))
            .await
            .unwrap();
        let first = find().expect("blocking pass attributed");
        assert_eq!(first.passes, 1);
        if cfg!(target_os = "linux") {
            assert!(first.cpu_ms > 0, "expected cpu_ms > 0: {first:?}");
            assert!(first.cpu_ms_per_pass > 0.0, "{first:?}");
        }

        spawn_blocking(name, || burn_thread_cpu(Duration::from_millis(3)))
            .await
            .unwrap();
        let second = find().expect("blocking pass updated");
        assert_eq!(second.passes, 2);
        assert!(second.cpu_ms >= first.cpu_ms, "{first:?} -> {second:?}");
        if cfg!(target_os = "linux") {
            assert!(second.cpu_ms > first.cpu_ms, "{first:?} -> {second:?}");
            assert!(second.cpu_ms_per_pass > 0.0, "{second:?}");
        }
    }

    #[tokio::test]
    async fn async_and_nested_passes_attribute_cpu_without_double_counting_9442() {
        fn assert_send<T: Send>(value: T) -> T {
            value
        }

        let outer = "test_nested_outer_9442";
        let inner = "test_nested_inner_9442";
        assert_send(observe_pass(outer, async move {
            burn_thread_cpu(Duration::from_millis(2));
            observe_pass(inner, async move {
                burn_thread_cpu(Duration::from_millis(4));
            })
            .await;
            tokio::task::yield_now().await;
            burn_thread_cpu(Duration::from_millis(2));
        }))
        .await;

        let snap = cpu_snapshot();
        let outer_row = snap
            .iter()
            .find(|row| row.name == outer)
            .expect("outer row");
        let inner_row = snap
            .iter()
            .find(|row| row.name == inner)
            .expect("inner row");
        assert_eq!(outer_row.passes, 1);
        assert_eq!(inner_row.passes, 1);
        if cfg!(target_os = "linux") {
            assert!(outer_row.cpu_ms >= 3, "{outer_row:?}");
            assert!(inner_row.cpu_ms >= 3, "{inner_row:?}");
        }

        let before = counters(Loop::Reclaim);
        assert_send(observe(Loop::Reclaim, async {
            burn_thread_cpu(Duration::from_millis(3));
        }))
        .await;
        let after = counters(Loop::Reclaim);
        assert!(after.passes >= before.passes + 1);
        if cfg!(target_os = "linux") {
            assert!(after.cpu_ms >= before.cpu_ms + 2, "{before:?} -> {after:?}");
        }
    }

    #[test]
    fn unattributed_row_is_the_process_cpu_minus_the_attributed_sum_9457() {
        let row = unattributed_cpu_row(Some(Duration::from_secs(10)), 3_000_000_000).unwrap();
        assert_eq!(row.name, "unattributed");
        assert_eq!(row.cpu_ms, 7_000);
        assert_eq!(row.passes, 0);
        assert_eq!(row.cpu_ms_per_pass, 0.0);
        let capped = unattributed_cpu_row(Some(Duration::from_secs(1)), 2_000_000_000).unwrap();
        assert_eq!(capped.cpu_ms, 0);
        assert!(unattributed_cpu_row(None, 1).is_none(), "no clock, no row");
    }

    #[tokio::test]
    async fn cpu_snapshot_reports_cpu_burned_outside_any_pass_9457() {
        let row = || {
            cpu_snapshot()
                .into_iter()
                .find(|row| row.name == "unattributed")
        };
        if !cfg!(target_os = "linux") {
            assert!(row().is_none(), "no process clock, no unattributed row");
            return;
        }
        let before = row().expect("the process clock gives an unattributed row");
        // #9457: a raw spawn_blocking burn, recorded by no pass, must widen the gap.
        tokio::task::spawn_blocking(|| burn_thread_cpu(Duration::from_millis(150)))
            .await
            .unwrap();
        let after = row().expect("the unattributed row stays");
        assert!(
            after.cpu_ms > before.cpu_ms,
            "unscoped burn must raise the unattributed share: {before:?} -> {after:?}"
        );
    }

    #[tokio::test]
    async fn a_static_pass_named_like_a_loop_keeps_its_own_row_9457() {
        let name = Loop::Reclaim.name();
        observe(Loop::Reclaim, async {
            burn_thread_cpu(Duration::from_millis(1))
        })
        .await;
        let before = counters(Loop::Reclaim);
        observe_pass(name, async { burn_thread_cpu(Duration::from_millis(2)) }).await;
        let rows = cpu_snapshot();
        let pass_row = rows
            .iter()
            .find(|row| row.name == format!("pass:{name}"))
            .expect("the pass row is prefixed instead of merged into the loop row");
        assert!(pass_row.passes >= 1, "{pass_row:?}");
        if cfg!(target_os = "linux") {
            assert!(pass_row.cpu_ms >= 1, "{pass_row:?}");
        }
        let loop_row = rows
            .iter()
            .find(|row| row.name == name)
            .expect("the loop keeps its own row");
        assert!(loop_row.passes >= before.passes);
    }

    #[test]
    fn cpu_ranking_orders_busiest_first_and_folds_remainder_into_other_9442() {
        let mut entries = HashMap::new();
        entries.insert("quiet".to_owned(), (10, 5_000_000));
        entries.insert("busiest".to_owned(), (4, 80_000_000));
        entries.insert("middle".to_owned(), (2, 20_000_000));
        let rows = rank_cpu_rows(entries, (1, 1_000_000), 2);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "busiest");
        assert_eq!(rows[0].cpu_ms, 80);
        assert_eq!(rows[0].passes, 4);
        assert!((rows[0].cpu_ms_per_pass - 20.0).abs() < 1e-6);
        assert_eq!(rows[1].name, "middle");
        assert_eq!(rows[1].cpu_ms, 20);
        assert_eq!(rows[2].name, "other");
        assert_eq!(rows[2].passes, 11);
        assert_eq!(rows[2].cpu_ms, 6);
    }

    // #9467: no name class can merge with another row, however a static pass is called.
    #[test]
    fn merge_key_gives_every_pass_name_its_own_row_9467() {
        let mut reserved: Vec<&'static str> =
            Loop::ALL.iter().map(|looped| looped.name()).collect();
        reserved.extend(["other", "unattributed"]);
        let mut names: Vec<&'static str> = reserved.clone();
        names.extend([
            "worker",
            "rpc:x",
            "pass:reclaim",
            "pass:other",
            "pass:unattributed",
            "pass:rpc:x",
            "pass:worker",
            "pass:pass:reclaim",
            "pass:pass:pass:reclaim",
        ]);
        names.sort_unstable();
        names.dedup();
        let mut rows: Vec<String> = Vec::new();
        for name in names {
            let row = merge_key(PassKey::Static(name));
            assert!(
                reserved.iter().all(|reserved| *reserved != row),
                "a static pass named {name} must keep its own row, not {row}"
            );
            assert!(
                rows.iter().all(|seen| *seen != row),
                "static {name} collides with an earlier row: {row}"
            );
            rows.push(row);
            let rpc = PassKey::Rpc(name).name();
            assert!(
                reserved.iter().all(|reserved| *reserved != rpc),
                "an rpc named {name} must keep its own row, not {rpc}"
            );
            assert!(
                rows.iter().all(|seen| *seen != rpc),
                "rpc {name} collides with an earlier row: {rpc}"
            );
            rows.push(rpc);
        }
    }

    // #9467: measure the accounting's own cost, not the work it brackets.
    #[test]
    fn the_accountings_own_overhead_is_measured_and_small_9467() {
        let Some(begin) = thread_cpu_time() else {
            return;
        };
        const READS: u128 = 10_000;
        for _ in 0..READS {
            std::hint::black_box(thread_cpu_time());
        }
        let per_read = thread_cpu_time()
            .unwrap_or(begin)
            .saturating_sub(begin)
            .as_nanos()
            / READS;
        assert!(
            per_read < 10_000,
            "one clock read cost {per_read} ns of CPU"
        );

        const PASSES: u128 = 1_000;
        let begin = thread_cpu_time().expect("the clock still reads");
        for _ in 0..PASSES {
            blocking_pass("test_accounting_overhead_9467", || {});
        }
        let per_pass = thread_cpu_time()
            .expect("the clock still reads")
            .saturating_sub(begin)
            .as_nanos()
            / PASSES;
        assert!(
            per_pass < 10_000,
            "one bracketed empty pass cost {per_pass} ns of CPU \
             (clock reads alone were {per_read} ns each)"
        );
    }
}
