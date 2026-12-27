//! #677 (hub #4079): the daemon maintains the shared git repository.
//!
//! Every sandbox is a worktree of one repository, so one object store grows
//! with every agent commit. Nothing ever ran `gc --auto` on it (the scratch
//! clones the daemon makes turn it off, and agent shells rarely reach git's
//! threshold), so loose objects and packs piled up: the hub measured 166230
//! loose objects in 268 packs, the laptop 37665 in 187.
//!
//! This loop owns the maintenance. Each pass runs the `git maintenance` tasks
//! [`TASKS`] (`loose-objects`, `incremental-repack`, `commit-graph`,
//! `pack-refs`), one task at a time, in a transient scope of `seed-build.slice`
//! so the CPU and memory share the build budget. It never runs `gc`, `prune`
//! or `repack -d --prune=now`: none of the four tasks deletes an unreachable
//! object, so every object reachable from a sandbox branch, a reflog or the
//! stash stays, and git's own default expiry (two weeks) governs anything
//! else.
//!
//! Scheduling rule ([`decide`], pure): a repository is maintained when its
//! last pass is [`PASS_INTERVAL`] old (or [`RETRY_FLOOR`] old while it is over
//! a health threshold) and the daemon has been up [`FIRST_PASS_DELAY`].
//!
//! Busy-queue rule (#4220, option (a)): a due pass does NOT wait for the
//! merge-queue lander to be idle. A hub queue that gates back to back is
//! never idle for a whole tick, and gating on it starved the loop for hours
//! while 173k loose objects piled up. `git-maintenance(1)` documents the
//! three object-store tasks as built for concurrent git processes:
//! `loose-objects` deletes only loose objects already present in a pack and
//! then writes a new `loose-*` pack, `incremental-repack` expires only packs
//! the multi-pack-index no longer references and repacks into a new pack, and
//! `commit-graph` "is safe to run alongside concurrent Git processes since it
//! will not expire .graph files that were in the previous chain"; they share
//! only git's own `objects/maintenance.lock`, which excludes other
//! `git maintenance`, not commits, fetches or a lander push. (Observed on
//! git 2.56: 15 rounds of the three tasks beside 150 commits, 150 branch moves
//! and 40 worktree adds-with-commit ran with no failure and `fsck --full`
//! clean.) `pack-refs` rewrites `packed-refs` and prunes loose ref files the
//! lander moves, so it alone keeps the lander gate ([`needs_quiet_lander`]):
//! a pass under an active lander runs the three object tasks
//! ([`PassScope::ObjectsOnly`]) and `pack-refs` follows at the next quiet tick
//! ([`PassScope::RefsOnly`]).
//!
//! Lock rule ([`run_pass`]): each task takes the repository mutation guard
//! that serializes worktree adds and every other daemon git mutation, without
//! waiting; a busy guard ends the pass, and a pass in which no task ran does
//! not count as a pass (the next tick retries), so a hot guard cannot starve
//! the loop either. A task is bounded by [`TASK_TIMEOUT`].
//!
//! Stale-lock rule (#4235): `git maintenance run` takes
//! `objects/maintenance.lock`; when it exists git skips the run, and with
//! `--quiet` prints nothing and exits 0. A killed run leaves the file behind,
//! so the hub's ~/rsi passed `ok` for a month with 174k loose objects (40k of
//! them already in a pack) untouched. Each task now looks for the lock under
//! `git rev-parse --git-common-dir` first ([`run_maintenance_task`]): one older
//! than [`STALE_LOCK_AGE`] is removed and named in the pass line
//! (`ok(cleared_stale_maintenance_lock ...)`), a younger one skips the task
//! (`busy(maintenance.lock ...)`, retried at the next tick). The pass line
//! also carries `no_effect=loose-objects_removed_nothing` when `loose-objects`
//! exited 0 and the loose count did not fall ([`PassReport::no_effect`]). When
//! that no-op leaves the repository over a `repo_objects_high` threshold the
//! pass is not `complete` and is logged at WARN ([`PassReport::ineffective_over_threshold`]); below
//! the threshold it stays INFO and complete.
//!
//! Auto-maintenance rule (#4235): git's own detached `maintenance run --auto`
//! orphans the lock when a reaped session kills it, so each tick sets
//! `maintenance.auto=false` on every repository it measures
//! ([`ensure_auto_maintenance_off`], logged when it changes the key). The stale
//! lock rule above stays as the backstop.
//!
//! The loop also measures `git count-objects -v` every tick and publishes the
//! worst live repository, which `when.health_anomaly` reads as
//! `repo_objects_high` ([`worst_measurement`]), together with the last pass
//! age and the starvation age ([`maintenance_ages`]), so the health detail
//! needs no log grep. Each pass logs one line, a skipped decision at most once
//! per [`SKIP_LOG_INTERVAL`] with its reason and starvation age
//! (`grep repo_maintenance ~/.rsi-seed/daemon.log`: the hub rsid runs under
//! `rsid-supervisor.sh` and logs there, not to journald). `SEED_REPO_MAINTENANCE=0`
//! turns the loop off; there is no other knob, so no setting surface.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sandbox::git_worktree::{RepositoryHolder, RepositoryWait};
use crate::store::Store;

/// The `git maintenance` tasks one pass runs, in order. Deliberately without
/// `gc` and `prune-reflog`: nothing that can delete a reachable object.
pub const TASKS: [&str; 4] = [
    "loose-objects",
    "incremental-repack",
    "commit-graph",
    "pack-refs",
];

/// Whether `task` must wait for an idle merge-queue lander (#4220). Only
/// `pack-refs`: it rewrites `packed-refs` and prunes loose ref files the
/// lander moves. The three object-store tasks are safe beside concurrent git
/// processes (module docs) and never wait for the lander.
#[must_use]
pub fn needs_quiet_lander(task: &str) -> bool {
    task == "pack-refs"
}

/// Which of [`TASKS`] one pass runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassScope {
    /// Every task; `pack-refs` still checks the lander first.
    Full,
    /// The object-store tasks only, because the lander is busy.
    ObjectsOnly,
    /// `pack-refs` alone: the deferred rest of an earlier objects-only pass.
    RefsOnly,
}

impl PassScope {
    /// The tasks of this scope, in run order.
    #[must_use]
    pub fn tasks(self) -> Vec<&'static str> {
        TASKS
            .iter()
            .copied()
            .filter(|task| match self {
                Self::Full => true,
                Self::ObjectsOnly => !needs_quiet_lander(task),
                Self::RefsOnly => needs_quiet_lander(task),
            })
            .collect()
    }
}

/// A skipped decision is logged at most this often per repository.
pub const SKIP_LOG_INTERVAL: Duration = Duration::from_secs(3600);
/// Time between passes on one repository.
pub const PASS_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// Quiet period after daemon start before the first pass (startup is busy).
pub const FIRST_PASS_DELAY: Duration = Duration::from_secs(15 * 60);
/// Earliest repeat pass while the repository is over a health threshold.
pub const RETRY_FLOOR: Duration = Duration::from_secs(3600);
/// How often the loop measures and considers a pass.
pub const TICK: Duration = Duration::from_secs(5 * 60);
/// Longest one git invocation may run before it is killed.
pub const TASK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Longest a measurement (`count-objects -v`) may run.
const MEASURE_TIMEOUT: Duration = Duration::from_secs(60);

/// What `git count-objects -v` reports, in the units that matter here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Loose objects (`count`).
    pub loose: u64,
    /// Pack files (`packs`).
    pub packs: u64,
    /// KiB held by loose objects plus packs (`size` + `size-pack`).
    pub size_kib: u64,
}

impl Counts {
    /// Whether this crosses a `repo_objects_high` health threshold.
    #[must_use]
    pub fn over_threshold(self) -> bool {
        use rsi_common::health_anomaly::{REPO_LOOSE_OBJECTS_HIGH, REPO_PACKS_HIGH};
        self.loose >= REPO_LOOSE_OBJECTS_HIGH || self.packs >= REPO_PACKS_HIGH
    }
}

/// Parse `git count-objects -v`; `None` unless `count` and `packs` are there.
#[must_use]
pub fn parse_count_objects(text: &str) -> Option<Counts> {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name)
                .then(|| value.trim().parse::<u64>().ok())
                .flatten()
        })
    };
    Some(Counts {
        loose: field("count")?,
        packs: field("packs")?,
        size_kib: field("size").unwrap_or(0) + field("size-pack").unwrap_or(0),
    })
}

/// What the scheduler knows about one repository now.
#[derive(Debug, Clone, Copy)]
pub struct Facts {
    /// How long the daemon has been up.
    pub uptime: Duration,
    /// Time since this repository's last pass; `None` = none since start.
    pub since_last_pass: Option<Duration>,
    /// The last measurement crosses a health threshold.
    pub over_threshold: bool,
    /// A merge-queue entry is `admitted` or `gating`.
    pub lander_active: bool,
    /// `pack-refs` was deferred by an earlier pass and has not run yet.
    pub refs_pending: bool,
}

/// The scheduler's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A pass is due and the lander is idle: every task.
    Run,
    /// A pass is due and the lander is busy: the object tasks only (#4220).
    RunObjects,
    /// No pass is due, but `pack-refs` was deferred and the lander is idle.
    RunRefs,
    NotDue,
}

impl Decision {
    /// The scope of the pass this verdict starts; `None` for [`Self::NotDue`].
    #[must_use]
    pub fn scope(self) -> Option<PassScope> {
        match self {
            Self::Run => Some(PassScope::Full),
            Self::RunObjects => Some(PassScope::ObjectsOnly),
            Self::RunRefs => Some(PassScope::RefsOnly),
            Self::NotDue => None,
        }
    }
}

/// Whether a pass is due: the repository's pass interval has run out. Pure.
#[must_use]
pub fn is_due(facts: &Facts) -> bool {
    match facts.since_last_pass {
        None => facts.uptime >= FIRST_PASS_DELAY,
        Some(elapsed) => {
            elapsed >= PASS_INTERVAL || (facts.over_threshold && elapsed >= RETRY_FLOOR)
        }
    }
}

/// The scheduling rule (see the module docs). Pure. A busy lander never
/// defers a due pass: it only drops `pack-refs` from it.
#[must_use]
pub fn decide(facts: &Facts) -> Decision {
    if is_due(facts) {
        return if facts.lander_active {
            Decision::RunObjects
        } else {
            Decision::Run
        };
    }
    if facts.refs_pending && !facts.lander_active {
        return Decision::RunRefs;
    }
    Decision::NotDue
}

/// How one task ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatus {
    Ok,
    Failed(String),
    TimedOut,
    /// The repository guard was held by another daemon git operation.
    Busy(Option<String>),
    /// A lander became active before a task that waits for it started.
    LanderActive,
    /// The task ran after the daemon removed a stale `objects/maintenance.lock`
    /// (#4235) of this age.
    ClearedStaleLock(Duration),
}

impl TaskStatus {
    fn label(&self) -> String {
        match self {
            Self::Ok => "ok".to_owned(),
            Self::Failed(detail) => format!("failed({detail})"),
            Self::TimedOut => "timed_out".to_owned(),
            Self::Busy(holder) => format!("busy({})", holder.as_deref().unwrap_or("unknown")),
            Self::LanderActive => "lander_active".to_owned(),
            Self::ClearedStaleLock(age) => {
                format!(
                    "ok(cleared_stale_maintenance_lock age_secs={})",
                    age.as_secs()
                )
            }
        }
    }

    /// The task ran and git exited 0.
    fn succeeded(&self) -> bool {
        matches!(self, Self::Ok | Self::ClearedStaleLock(_))
    }

    /// The task did not start (a skip, not a result).
    fn skipped(&self) -> bool {
        matches!(self, Self::Busy(_) | Self::LanderActive)
    }
}

/// One finished (or cut short) pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub scope: PassScope,
    pub before: Option<Counts>,
    pub after: Option<Counts>,
    /// Each task that was tried, with its status.
    pub tasks: Vec<(&'static str, TaskStatus)>,
}

impl PassReport {
    /// Whether every task of the scope ran and succeeded, and a no-op
    /// `loose-objects` did not leave the repository over a health threshold
    /// (#4235: a pass that changed nothing while the repository stays unhealthy
    /// did not finish its job).
    #[must_use]
    pub fn complete(&self) -> bool {
        self.tasks.len() == self.scope.tasks().len()
            && self.tasks.iter().all(|(_, s)| s.succeeded())
            && !self.ineffective_over_threshold()
    }

    /// `loose-objects` removed nothing and the repository is still over a
    /// `repo_objects_high` threshold afterwards.
    #[must_use]
    pub fn ineffective_over_threshold(&self) -> bool {
        self.no_effect().is_some() && self.after.is_some_and(Counts::over_threshold)
    }

    /// Why a pass whose `loose-objects` task exited 0 still left every loose
    /// object in place (#4235), for the pass line. Git exits 0 for many
    /// things it did not do, so exit status alone never proves progress.
    #[must_use]
    pub fn no_effect(&self) -> Option<&'static str> {
        let ran_ok = self
            .tasks
            .iter()
            .any(|(task, s)| *task == "loose-objects" && s.succeeded());
        match (ran_ok, self.before, self.after) {
            (true, Some(before), Some(after))
                if before.loose > 0 && after.loose >= before.loose =>
            {
                Some("loose-objects_removed_nothing")
            }
            _ => None,
        }
    }

    /// At least one task actually ran (so the pass counts as a pass).
    #[must_use]
    pub fn ran_any(&self) -> bool {
        self.tasks.iter().any(|(_, s)| !s.skipped())
    }

    /// `pack-refs` ran in this pass.
    #[must_use]
    pub fn refs_ran(&self) -> bool {
        self.tasks
            .iter()
            .any(|(task, s)| needs_quiet_lander(task) && !s.skipped())
    }

    /// The reason the pass skipped a task, when it did.
    #[must_use]
    pub fn skip_reason(&self) -> Option<String> {
        self.tasks
            .iter()
            .find(|(_, s)| s.skipped())
            .map(|(task, s)| format!("{task}={}", s.label()))
    }
}

/// The side effects of a pass, so the lock and ordering rules run under test
/// without git.
pub trait PassHost {
    fn lander_active(&self) -> bool;
    fn measure(&self, repo: &Path) -> Option<Counts>;
    fn run_task(&self, repo: &Path, task: &'static str) -> TaskStatus;
}

/// Run the tasks of `scope` on `repo` in order. Only a task that
/// [`needs_quiet_lander`] checks the lander first (outside the guard); each
/// task runs under the repository mutation guard taken without waiting. A
/// busy guard or a busy lander ends the pass, since a later tick retries; a
/// failed task does not stop the others.
pub fn run_pass(repo: &Path, scope: PassScope, host: &dyn PassHost) -> PassReport {
    let before = host.measure(repo);
    let mut tasks = Vec::new();
    for task in scope.tasks() {
        if needs_quiet_lander(task) && host.lander_active() {
            tasks.push((task, TaskStatus::LanderActive));
            break;
        }
        let guarded = crate::sandbox::git_worktree::with_repository_mutation_within(
            repo,
            Duration::ZERO,
            RepositoryHolder::Operation("git_maintenance"),
            || Ok(host.run_task(repo, task)),
        );
        match guarded {
            Ok(RepositoryWait::Ran(status)) => tasks.push((task, status)),
            Ok(RepositoryWait::Busy { holder }) => {
                tasks.push((
                    task,
                    TaskStatus::Busy(holder.map(|observed| format!("{:?}", observed.holder))),
                ));
                break;
            }
            Err(error) => {
                tasks.push((task, TaskStatus::Failed(error.to_string())));
                break;
            }
        }
    }
    let after = host.measure(repo);
    PassReport {
        scope,
        before,
        after,
        tasks,
    }
}

/// What the loop remembers about one repository between ticks (pure, so the
/// starvation path and the skip-log rate limit run under test).
#[derive(Debug, Clone, Default)]
pub struct RepoState {
    /// When the last pass that ran at least one task started.
    last_pass: Option<Instant>,
    /// Since when a pass has been due and not run.
    due_since: Option<Instant>,
    /// Since when `pack-refs` has been deferred.
    refs_pending: Option<Instant>,
    /// When a skipped decision was last logged.
    last_skip_log: Option<Instant>,
}

impl RepoState {
    /// The verdict for this tick; also starts the starvation clock when a
    /// pass is due.
    pub fn plan(
        &mut self,
        now: Instant,
        uptime: Duration,
        over_threshold: bool,
        lander_active: bool,
    ) -> Decision {
        let facts = Facts {
            uptime,
            since_last_pass: self.last_pass.map(|at| now.saturating_duration_since(at)),
            over_threshold,
            lander_active,
            refs_pending: self.refs_pending.is_some(),
        };
        if is_due(&facts) {
            self.due_since.get_or_insert(now);
        }
        decide(&facts)
    }

    /// Record a finished pass. A pass in which no task ran changes nothing but
    /// the pending marks, so the next tick retries it.
    pub fn finish(&mut self, now: Instant, began: Instant, report: &PassReport) {
        if report.ran_any() && report.scope != PassScope::RefsOnly {
            self.last_pass = Some(began);
            self.due_since = None;
        }
        if report.refs_ran() {
            self.refs_pending = None;
        } else if report.scope != PassScope::RefsOnly {
            self.refs_pending.get_or_insert(now);
        }
    }

    /// How long a pass or `pack-refs` has been waiting; zero when nothing is.
    #[must_use]
    pub fn starved_for(&self, now: Instant) -> Duration {
        [self.due_since, self.refs_pending]
            .into_iter()
            .flatten()
            .map(|since| now.saturating_duration_since(since))
            .max()
            .unwrap_or(Duration::ZERO)
    }

    /// Whether a skipped decision may be logged now (at most once per
    /// [`SKIP_LOG_INTERVAL`]); records the log when it may.
    pub fn may_log_skip(&mut self, now: Instant) -> bool {
        let allowed = self
            .last_skip_log
            .is_none_or(|at| now.saturating_duration_since(at) >= SKIP_LOG_INTERVAL);
        if allowed {
            self.last_skip_log = Some(now);
        }
        allowed
    }
}

/// Last measurement of each live repository, replaced as a whole each tick so
/// a repository that is no longer live stops counting.
static MEASUREMENTS: Mutex<Vec<Counts>> = Mutex::new(Vec::new());

fn publish_measurements(counts: Vec<Counts>) {
    *MEASUREMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = counts;
}

/// The highest loose count and the highest pack count over the live
/// repositories (what `repo_objects_high` reads); `None` before the first
/// measurement.
#[must_use]
pub fn worst_measurement() -> Option<Counts> {
    let all = MEASUREMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.iter().copied().reduce(|a, b| Counts {
        loose: a.loose.max(b.loose),
        packs: a.packs.max(b.packs),
        size_kib: a.size_kib.max(b.size_kib),
    })
}

/// What the loop knows about maintenance progress, for the health detail
/// (#4218): no log grep needed to tell "not firing" from "not deployed".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceAges {
    /// Seconds since the most recent pass that ran a task, over the live
    /// repositories; `None` = none since the daemon started.
    pub last_pass_secs: Option<u64>,
    /// Longest seconds a due pass (or a deferred `pack-refs`) has waited.
    pub starved_secs: u64,
}

/// One repository's instants, published each tick; the ages are computed when
/// read so they do not go stale between ticks.
#[derive(Debug, Clone, Copy)]
struct Progress {
    last_pass: Option<Instant>,
    waiting_since: Option<Instant>,
}

static PROGRESS: Mutex<Vec<Progress>> = Mutex::new(Vec::new());

impl RepoState {
    fn progress(&self) -> Progress {
        Progress {
            last_pass: self.last_pass,
            waiting_since: [self.due_since, self.refs_pending]
                .into_iter()
                .flatten()
                .min(),
        }
    }
}

fn publish_progress(all: Vec<Progress>) {
    *PROGRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = all;
}

/// The last-pass and starvation ages over the live repositories; `None`
/// before the loop has measured anything.
#[must_use]
pub fn maintenance_ages() -> Option<MaintenanceAges> {
    let all = PROGRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if all.is_empty() {
        return None;
    }
    let now = Instant::now();
    let secs = |at: Instant| now.saturating_duration_since(at).as_secs();
    Some(MaintenanceAges {
        last_pass_secs: all.iter().filter_map(|p| p.last_pass).map(secs).min(),
        starved_secs: all
            .iter()
            .filter_map(|p| p.waiting_since)
            .map(secs)
            .max()
            .unwrap_or(0),
    })
}

/// The one place the daemon spawns git for this loop. `scoped` puts the
/// process in a transient scope of `seed-build.slice`. Returns the exit
/// status and, when `capture`, stdout. A run past `timeout` is killed.
fn run_git(
    repo: &Path,
    args: &[&str],
    scoped: bool,
    capture: bool,
    timeout: Duration,
) -> Result<(bool, String), TaskStatus> {
    let mut inner = std::process::Command::new("git");
    inner
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    #[cfg(target_os = "linux")]
    let mut command = if scoped {
        crate::build_budget::scope_std_command(&inner).0
    } else {
        inner
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = {
        let _ = scoped;
        inner
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(if capture {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stderr(std::process::Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|error| TaskStatus::Failed(format!("spawn: {error}")))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stdout);
                }
                return Ok((status.success(), stdout));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(TaskStatus::TimedOut);
            }
            Err(error) => return Err(TaskStatus::Failed(format!("wait: {error}"))),
        }
    }
}

/// The production [`PassHost`]: real git, the real queue.
struct LiveHost {
    store: Arc<rsid_core::store_lock::Mutex<Store>>,
    runtime: tokio::runtime::Handle,
    scoped: bool,
}

impl PassHost for LiveHost {
    fn lander_active(&self) -> bool {
        // An unreadable queue counts as active: skip rather than collide.
        self.runtime
            .block_on(async { self.store.lock().await.rolling_queue_lander_active() })
            .unwrap_or(true)
    }

    fn measure(&self, repo: &Path) -> Option<Counts> {
        let (ok, stdout) =
            run_git(repo, &["count-objects", "-v"], false, true, MEASURE_TIMEOUT).ok()?;
        ok.then(|| parse_count_objects(&stdout)).flatten()
    }

    fn run_task(&self, repo: &Path, task: &'static str) -> TaskStatus {
        run_maintenance_task(repo, task, self.scoped)
    }
}

/// A `objects/maintenance.lock` older than this is a leftover of a killed
/// run. A task the daemon starts is killed after [`TASK_TIMEOUT`], so a lock
/// an hour old cannot belong to a live daemon task; the margin covers a
/// `git maintenance run --auto` that git itself backgrounds.
pub const STALE_LOCK_AGE: Duration = Duration::from_secs(3600);

/// What the lock check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceLock {
    Absent,
    /// A stale lock was removed; the task may run.
    Cleared(Duration),
    /// A younger lock: another `git maintenance` may be running.
    Held(Duration),
}

/// The shared object directory of `repo` (a main checkout or a linked
/// worktree): `git rev-parse --git-common-dir` plus `/objects`.
fn common_objects_dir(repo: &Path) -> Option<std::path::PathBuf> {
    let (ok, out) = run_git(
        repo,
        &["rev-parse", "--git-common-dir"],
        false,
        true,
        MEASURE_TIMEOUT,
    )
    .ok()?;
    let line = out.lines().next()?.trim();
    if !ok || line.is_empty() {
        return None;
    }
    Some(repo.join(line).join("objects"))
}

/// Remove a stale `maintenance.lock` under `objects`, or report a live one.
///
/// Cause of #4235: a killed `git maintenance` leaves the 0-byte lock file
/// behind (the hub's ~/rsi had one from 2026-09-26). `git maintenance run`
/// then finds the lock, skips the whole run, and with `--quiet` prints
/// nothing and exits 0, so every pass reported `ok` and changed nothing for
/// a month while the loose-object count grew.
pub fn clear_stale_maintenance_lock(objects: &Path, stale_after: Duration) -> MaintenanceLock {
    let lock = objects.join("maintenance.lock");
    let Ok(meta) = std::fs::symlink_metadata(&lock) else {
        return MaintenanceLock::Absent;
    };
    let age = meta
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .unwrap_or(Duration::ZERO);
    if age < stale_after {
        return MaintenanceLock::Held(age);
    }
    match std::fs::remove_file(&lock) {
        Ok(()) => MaintenanceLock::Cleared(age),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MaintenanceLock::Absent,
        Err(_) => MaintenanceLock::Held(age),
    }
}

/// Make sure `maintenance.auto` is false for `repo`; true when this call
/// changed it (#4235).
///
/// git runs `git maintenance run --auto` detached after commit, fetch and
/// merge. When the daemon reaps a worker session's process tree mid-run, that
/// run leaves `objects/maintenance.lock` behind and every later pass is a
/// silent no-op. The daemon's own passes are the only maintenance a
/// repository needs, so the auto trigger is turned off. Only this one key is
/// written; the effective value is read first, so a repository that already
/// has it false (locally or globally) is left untouched.
pub fn ensure_auto_maintenance_off(repo: &Path) -> bool {
    let read = run_git(
        repo,
        &["config", "--type=bool", "--get", "maintenance.auto"],
        false,
        true,
        MEASURE_TIMEOUT,
    );
    if matches!(&read, Ok((true, value)) if value.trim() == "false") {
        return false;
    }
    matches!(
        run_git(
            repo,
            &["config", "maintenance.auto", "false"],
            false,
            false,
            MEASURE_TIMEOUT,
        ),
        Ok((true, _))
    )
}

/// Run one `git maintenance` task. A live or unremovable lock ends the task
/// as a skip with its age (retried at the next tick); a stale one is removed
/// first and named in the status.
fn run_maintenance_task(repo: &Path, task: &'static str, scoped: bool) -> TaskStatus {
    let lock = common_objects_dir(repo).map_or(MaintenanceLock::Absent, |objects| {
        clear_stale_maintenance_lock(&objects, STALE_LOCK_AGE)
    });
    if let MaintenanceLock::Held(age) = lock {
        return TaskStatus::Busy(Some(format!("maintenance.lock age_secs={}", age.as_secs())));
    }
    let task_arg = format!("--task={task}");
    match run_git(
        repo,
        &["maintenance", "run", &task_arg, "--quiet"],
        scoped,
        false,
        TASK_TIMEOUT,
    ) {
        Ok((true, _)) => match lock {
            MaintenanceLock::Cleared(age) => TaskStatus::ClearedStaleLock(age),
            _ => TaskStatus::Ok,
        },
        Ok((false, _)) => TaskStatus::Failed("non-zero exit".to_owned()),
        Err(status) => status,
    }
}

fn enabled() -> bool {
    !matches!(
        rsi_common::identity::env_var("SEED_REPO_MAINTENANCE").as_deref(),
        Ok("0" | "off" | "false")
    )
}

fn log_pass(repo: &Path, report: &PassReport, elapsed: Duration) {
    let tasks = report
        .tasks
        .iter()
        .map(|(task, status)| format!("{task}={}", status.label()))
        .collect::<Vec<_>>()
        .join(",");
    let side = |counts: Option<Counts>| {
        counts.map_or_else(
            || "unknown".to_owned(),
            |c| {
                format!(
                    "loose={} packs={} size_kib={}",
                    c.loose, c.packs, c.size_kib
                )
            },
        )
    };
    // One macro call per level (the level is a compile-time constant).
    macro_rules! pass_line {
        ($level:ident) => {
            tracing::$level!(
                repo = %repo.display(),
                scope = ?report.scope,
                complete = report.complete(),
                no_effect = report.no_effect().unwrap_or("none"),
                elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                before = %side(report.before),
                after = %side(report.after),
                tasks = %tasks,
                "repo_maintenance pass"
            )
        };
    }
    if report.ineffective_over_threshold() {
        pass_line!(warn);
    } else {
        pass_line!(info);
    }
}

/// Start the loop. Returns a handle the daemon aborts at shutdown.
pub fn start(store: Arc<rsid_core::store_lock::Mutex<Store>>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if !enabled() {
            tracing::info!("repo_maintenance disabled by SEED_REPO_MAINTENANCE");
            return;
        }
        let started = Instant::now();
        let mut states: HashMap<String, RepoState> = HashMap::new();
        loop {
            tick(&store, started, &mut states).await;
            tokio::time::sleep(TICK).await;
        }
    })
}

async fn tick(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    started: Instant,
    states: &mut HashMap<String, RepoState>,
) {
    let listed = store.lock().await.live_sandbox_repository_dirs();
    let repos = match listed {
        Ok(repos) => repos,
        Err(error) => {
            tracing::warn!(%error, "repo_maintenance cannot list repositories");
            return;
        }
    };
    let mut measured = Vec::new();
    let mut progress = Vec::new();
    for repo in repos {
        let state = states.entry(repo.clone()).or_default();
        let latest = maintain_one(store, started, state, &repo).await;
        progress.push(state.progress());
        measured.extend(latest);
    }
    publish_measurements(measured);
    publish_progress(progress);
}

/// Why `pack-refs` is waiting while the lander is busy.
const REFS_DEFERRED: &str = "pack-refs=deferred(lander_active)";

/// Log a skipped decision (a task that did not start) at most once per
/// [`SKIP_LOG_INTERVAL`] per repository, with the reason and the starvation
/// age. Returns whether it logged.
fn log_skip(path: &Path, state: &mut RepoState, now: Instant, reason: &str) -> bool {
    if !state.may_log_skip(now) {
        return false;
    }
    tracing::info!(
        repo = %path.display(),
        reason = %reason,
        starved_secs = state.starved_for(now).as_secs(),
        "repo_maintenance skipped"
    );
    true
}

/// Measure one repository, run a pass when [`RepoState::plan`] says so, and
/// return the newest counts.
async fn maintain_one(
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    started: Instant,
    state: &mut RepoState,
    repo: &str,
) -> Option<Counts> {
    let path = std::path::PathBuf::from(repo);
    let live_host = |scoped: bool| LiveHost {
        store: Arc::clone(store),
        runtime: tokio::runtime::Handle::current(),
        scoped,
    };
    let host = live_host(false);
    let probe_path = path.clone();
    let counts = rsid_core::loop_stats::spawn_blocking("repo_maintenance_probe", move || {
        if ensure_auto_maintenance_off(&probe_path) {
            tracing::info!(
                repo = %probe_path.display(),
                "repo_maintenance set maintenance.auto=false (#4235)"
            );
        }
        host.measure(&probe_path)
    })
    .await
    .ok()
    .flatten();
    let lander_active = store
        .lock()
        .await
        .rolling_queue_lander_active()
        .unwrap_or(true);
    let now = Instant::now();
    let decision = state.plan(
        now,
        started.elapsed(),
        counts.is_some_and(Counts::over_threshold),
        lander_active,
    );
    let Some(scope) = decision.scope() else {
        if lander_active && state.refs_pending.is_some() {
            log_skip(&path, state, now, REFS_DEFERRED);
        }
        return counts;
    };
    // Configure the slice off the async threads; without it the tasks still
    // run, unscoped, rather than not at all.
    #[cfg(target_os = "linux")]
    let scoped = !crate::build_budget::apply("git_maintenance")
        .await
        .is_unavailable();
    #[cfg(not(target_os = "linux"))]
    let scoped = false;
    let host = live_host(scoped);
    let began = Instant::now();
    let pass_path = path.clone();
    let Ok(report) = rsid_core::loop_stats::spawn_blocking("repo_maintenance_pass", move || {
        run_pass(&pass_path, scope, &host)
    })
    .await
    else {
        tracing::warn!(repo = %repo, "repo_maintenance pass task failed");
        return counts;
    };
    let finished = Instant::now();
    state.finish(finished, began, &report);
    if report.ran_any() {
        log_pass(&path, &report, began.elapsed());
    }
    let reason = report.skip_reason().or_else(|| {
        (state.refs_pending.is_some() && !report.refs_ran()).then(|| REFS_DEFERRED.to_owned())
    });
    if let Some(reason) = reason {
        log_skip(&path, state, finished, &reason);
    }
    // The pass changed the numbers: publish them now, not next tick.
    report.after.or(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const COUNT_OBJECTS: &str = "count: 166230\nsize: 1234\nin-pack: 237627\npacks: 268\n\
        size-pack: 2000\nprune-packable: 14\ngarbage: 0\nsize-garbage: 0\n";

    #[test]
    fn count_objects_output_parses_loose_packs_and_size() {
        assert_eq!(
            parse_count_objects(COUNT_OBJECTS),
            Some(Counts {
                loose: 166_230,
                packs: 268,
                size_kib: 3234
            })
        );
        assert_eq!(parse_count_objects("garbage: 0\n"), None);
        assert_eq!(parse_count_objects(""), None);
    }

    fn facts() -> Facts {
        Facts {
            uptime: FIRST_PASS_DELAY,
            since_last_pass: None,
            over_threshold: false,
            lander_active: false,
            refs_pending: false,
        }
    }

    #[test]
    fn the_first_pass_waits_for_the_startup_quiet_period() {
        let young = Facts {
            uptime: FIRST_PASS_DELAY - Duration::from_secs(1),
            ..facts()
        };
        assert_eq!(decide(&young), Decision::NotDue);
        assert_eq!(decide(&facts()), Decision::Run);
    }

    #[test]
    fn a_repeat_pass_waits_for_the_interval_or_the_retry_floor_when_over_threshold() {
        let after = |elapsed: Duration, over: bool| Facts {
            since_last_pass: Some(elapsed),
            over_threshold: over,
            ..facts()
        };
        assert_eq!(decide(&after(RETRY_FLOOR, false)), Decision::NotDue);
        assert_eq!(decide(&after(PASS_INTERVAL, false)), Decision::Run);
        assert_eq!(
            decide(&after(RETRY_FLOOR - Duration::from_secs(1), true)),
            Decision::NotDue
        );
        assert_eq!(decide(&after(RETRY_FLOOR, true)), Decision::Run);
    }

    #[test]
    fn a_busy_lander_never_defers_a_due_pass_it_only_drops_pack_refs() {
        let busy = Facts {
            lander_active: true,
            ..facts()
        };
        assert_eq!(decide(&busy), Decision::RunObjects);
        assert_eq!(
            Decision::RunObjects.scope().unwrap().tasks(),
            ["loose-objects", "incremental-repack", "commit-graph"]
        );
        let not_due = Facts {
            since_last_pass: Some(Duration::ZERO),
            lander_active: true,
            ..facts()
        };
        assert_eq!(decide(&not_due), Decision::NotDue);
        // A deferred pack-refs runs at the next quiet tick, never under the lander.
        let deferred = Facts {
            refs_pending: true,
            ..not_due
        };
        assert_eq!(decide(&deferred), Decision::NotDue);
        let quiet = Facts {
            lander_active: false,
            ..deferred
        };
        assert_eq!(decide(&quiet), Decision::RunRefs);
        assert_eq!(Decision::RunRefs.scope().unwrap().tasks(), ["pack-refs"]);
    }

    #[test]
    fn counts_over_the_health_thresholds_are_flagged() {
        use rsi_common::health_anomaly::{REPO_LOOSE_OBJECTS_HIGH, REPO_PACKS_HIGH};
        let at = |loose, packs| Counts {
            loose,
            packs,
            size_kib: 0,
        };
        assert!(!at(REPO_LOOSE_OBJECTS_HIGH - 1, REPO_PACKS_HIGH - 1).over_threshold());
        assert!(at(REPO_LOOSE_OBJECTS_HIGH, 0).over_threshold());
        assert!(at(0, REPO_PACKS_HIGH).over_threshold());
    }

    /// Records what the pass did; `active_after` flips the lander on after
    /// that many tasks.
    struct Fake {
        ran: RefCell<Vec<&'static str>>,
        active_after: Option<usize>,
        failing: Option<&'static str>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                ran: RefCell::new(Vec::new()),
                active_after: None,
                failing: None,
            }
        }
    }

    impl PassHost for Fake {
        fn lander_active(&self) -> bool {
            self.active_after
                .is_some_and(|after| self.ran.borrow().len() >= after)
        }
        fn measure(&self, _repo: &Path) -> Option<Counts> {
            Some(Counts {
                loose: 1,
                packs: 1,
                size_kib: 1,
            })
        }
        fn run_task(&self, _repo: &Path, task: &'static str) -> TaskStatus {
            self.ran.borrow_mut().push(task);
            if self.failing == Some(task) {
                return TaskStatus::Failed("boom".to_owned());
            }
            TaskStatus::Ok
        }
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        dir
    }

    #[test]
    fn a_quiet_pass_runs_every_task_in_order() {
        let dir = repo();
        let host = Fake::new();
        let report = run_pass(dir.path(), PassScope::Full, &host);
        assert_eq!(*host.ran.borrow(), TASKS);
        assert!(report.complete());
        assert!(report.before.is_some() && report.after.is_some());
    }

    #[test]
    fn an_active_lander_stops_only_pack_refs_never_the_object_tasks() {
        let dir = repo();
        let host = Fake {
            active_after: Some(0),
            ..Fake::new()
        };
        let report = run_pass(dir.path(), PassScope::Full, &host);
        assert_eq!(*host.ran.borrow(), &TASKS[..3]);
        assert_eq!(report.tasks.last().unwrap().1, TaskStatus::LanderActive);
        assert!(report.ran_any() && !report.refs_ran() && !report.complete());
        let objects = run_pass(dir.path(), PassScope::ObjectsOnly, &host);
        assert!(objects.complete() && !objects.refs_ran());
    }

    #[test]
    fn a_failed_task_does_not_stop_the_others() {
        let dir = repo();
        let host = Fake {
            failing: Some("loose-objects"),
            ..Fake::new()
        };
        let report = run_pass(dir.path(), PassScope::Full, &host);
        assert_eq!(*host.ran.borrow(), TASKS);
        assert!(!report.complete());
        assert_eq!(report.tasks[0].1, TaskStatus::Failed("boom".to_owned()));
    }

    /// The lock rule: while another daemon git operation (a worktree add, a
    /// settlement) holds the repository guard, no task starts and the pass
    /// ends at once instead of waiting.
    #[test]
    fn a_held_repository_guard_stops_the_pass_without_running_a_task() {
        let dir = repo();
        let host = Fake::new();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let path = dir.path().to_path_buf();
        let holder = std::thread::spawn(move || {
            crate::sandbox::git_worktree::with_repository_mutation(&path, || {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        held_rx.recv().unwrap();
        let started = Instant::now();
        let report = run_pass(dir.path(), PassScope::Full, &host);
        assert!(started.elapsed() < Duration::from_secs(5), "must not wait");
        assert!(host.ran.borrow().is_empty());
        assert_eq!(report.tasks.len(), 1);
        assert!(matches!(report.tasks[0].1, TaskStatus::Busy(_)));
        assert!(!report.complete());
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // Released: the next pass runs everything.
        let report = run_pass(dir.path(), PassScope::Full, &host);
        assert!(report.complete());
    }

    /// Real git, real repository: the four tasks run clean, and an
    /// unreachable object and every reachable one survive (no prune).
    #[test]
    fn real_git_maintenance_keeps_every_object_it_did_not_prove_unreachable() {
        struct Real;
        impl PassHost for Real {
            fn lander_active(&self) -> bool {
                false
            }
            fn measure(&self, repo: &Path) -> Option<Counts> {
                let (ok, out) =
                    run_git(repo, &["count-objects", "-v"], false, true, MEASURE_TIMEOUT).ok()?;
                ok.then(|| parse_count_objects(&out)).flatten()
            }
            fn run_task(&self, repo: &Path, task: &'static str) -> TaskStatus {
                run_maintenance_task(repo, task, false)
            }
        }
        let dir = repo();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        for n in 0..5 {
            std::fs::write(dir.path().join("f.txt"), format!("v{n}")).unwrap();
            git(&["add", "f.txt"]);
            git(&["commit", "-q", "-m", &format!("c{n}")]);
        }
        let head = git(&["rev-parse", "HEAD"]);
        let stray = {
            std::fs::write(dir.path().join("stray.txt"), "unreferenced").unwrap();
            git(&["hash-object", "-w", "stray.txt"])
        };
        let report = run_pass(dir.path(), PassScope::Full, &Real);
        assert!(report.complete(), "{report:?}");
        git(&["cat-file", "-e", &head]);
        git(&["fsck", "--connectivity-only", "--no-dangling"]);
        // Fresh unreachable objects are younger than git's default expiry:
        // maintenance without gc never drops them.
        git(&["cat-file", "-e", &stray]);
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
    }

    /// A shared repository shaped like ~/rsi (#4235): linked worktrees, and
    /// loose objects that a pack already holds (`count-objects` reports them
    /// as `prune-packable`). Returns the main checkout and the worktrees.
    fn shared_repo_with_prune_packable_objects() -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
        let dir = repo();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        for n in 0..6 {
            std::fs::write(dir.path().join("f.txt"), format!("v{n}")).unwrap();
            git(dir.path(), &["add", "f.txt"]);
            git(dir.path(), &["commit", "-q", "-m", &format!("c{n}")]);
        }
        let mut trees = Vec::new();
        for n in 0..3 {
            let tree = dir.path().join(format!("wt{n}"));
            git(
                dir.path(),
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("wt{n}"),
                    tree.to_str().unwrap(),
                ],
            );
            std::fs::write(tree.join("g.txt"), format!("w{n}")).unwrap();
            git(&tree, &["add", "g.txt"]);
            git(&tree, &["commit", "-q", "-m", &format!("w{n}")]);
            trees.push(tree);
        }
        // `repack -a` without `-d` packs everything and keeps the loose copies.
        git(dir.path(), &["repack", "-a", "-q"]);
        (dir, trees)
    }

    fn real_counts(repo: &Path) -> (Counts, u64) {
        let (ok, out) =
            run_git(repo, &["count-objects", "-v"], false, true, MEASURE_TIMEOUT).unwrap();
        assert!(ok);
        let packable = out
            .lines()
            .find_map(|l| l.strip_prefix("prune-packable: "))
            .and_then(|v| v.trim().parse().ok())
            .unwrap();
        (parse_count_objects(&out).unwrap(), packable)
    }

    fn age_the_lock(objects: &Path, age: Duration) {
        let lock = objects.join("maintenance.lock");
        std::fs::File::create(&lock).unwrap();
        let file = std::fs::File::options().write(true).open(&lock).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    /// The reproduction: with a `maintenance.lock` left behind, git's own
    /// `maintenance run --quiet` exits 0 and removes nothing, which is what
    /// the pass logged as `ok` on ~/rsi for a month.
    #[test]
    fn git_maintenance_exits_zero_and_does_nothing_while_a_lock_file_exists() {
        let (dir, trees) = shared_repo_with_prune_packable_objects();
        let (before, packable) = real_counts(dir.path());
        assert!(packable > 0, "fixture needs prune-packable objects");
        age_the_lock(
            &dir.path().join(".git/objects"),
            Duration::from_secs(86_400),
        );
        let (ok, _) = run_git(
            &trees[0],
            &["maintenance", "run", "--task=loose-objects", "--quiet"],
            false,
            false,
            TASK_TIMEOUT,
        )
        .unwrap();
        assert!(ok, "git exits 0 although it skipped the run");
        assert_eq!(real_counts(dir.path()).0.loose, before.loose);
    }

    /// The fix: a stale lock is removed and the pass measurably shrinks the
    /// loose objects, from the main checkout and from a linked worktree.
    #[test]
    fn a_stale_maintenance_lock_is_cleared_and_the_pass_prunes_packed_objects() {
        struct Real;
        impl PassHost for Real {
            fn lander_active(&self) -> bool {
                false
            }
            fn measure(&self, repo: &Path) -> Option<Counts> {
                Some(real_counts(repo).0)
            }
            fn run_task(&self, repo: &Path, task: &'static str) -> TaskStatus {
                run_maintenance_task(repo, task, false)
            }
        }
        for from_worktree in [false, true] {
            let (dir, trees) = shared_repo_with_prune_packable_objects();
            let objects = dir.path().join(".git/objects");
            let repo_path = if from_worktree { &trees[1] } else { dir.path() };
            age_the_lock(&objects, STALE_LOCK_AGE + Duration::from_secs(60));
            let report = run_pass(repo_path, PassScope::Full, &Real);
            assert!(report.complete(), "{report:?}");
            assert!(matches!(
                report.tasks[0].1,
                TaskStatus::ClearedStaleLock(age) if age >= STALE_LOCK_AGE
            ));
            assert!(report.tasks[1..].iter().all(|(_, s)| *s == TaskStatus::Ok));
            assert!(!objects.join("maintenance.lock").exists());
            let (before, after) = (report.before.unwrap(), report.after.unwrap());
            assert!(after.loose < before.loose, "{report:?}");
            assert_eq!(real_counts(repo_path).1, 0, "prune-packable objects remain");
            assert_eq!(report.no_effect(), None);
        }
    }

    /// A young lock may be a live `git maintenance`: leave it, skip, retry.
    #[test]
    fn auto_maintenance_is_turned_off_once_and_other_config_is_left_alone() {
        const CHILD: &str = "SEED_TEST_MAINTENANCE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let global_config = tempfile::NamedTempFile::new().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "repo_maintenance::tests::auto_maintenance_is_turned_off_once_and_other_config_is_left_alone",
                ])
                .env(CHILD, "1")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", global_config.path())
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        let (dir, worktrees) = shared_repo_with_prune_packable_objects();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["config", "--unset-all", "maintenance.auto"]);
        git(&["config", "rsi.canary", "kept"]);
        let before = git(&["config", "--local", "--list"]);
        assert!(ensure_auto_maintenance_off(dir.path()));
        assert_eq!(git(&["config", "--type=bool", "maintenance.auto"]), "false");
        assert!(!ensure_auto_maintenance_off(dir.path()), "idempotent");
        assert_eq!(git(&["config", "rsi.canary"]), "kept");
        let after = git(&["config", "--local", "--list"]);
        let added: Vec<&str> = after
            .lines()
            .filter(|l| !before.lines().any(|b| b == *l))
            .collect();
        assert_eq!(added, ["maintenance.auto=false"]);
        // A linked worktree resolves to the same repository config.
        let linked = worktrees.first().expect("fixture has linked worktrees");
        assert!(!ensure_auto_maintenance_off(linked));
    }

    #[test]
    fn a_young_maintenance_lock_is_left_alone_and_the_task_is_skipped() {
        let (dir, _trees) = shared_repo_with_prune_packable_objects();
        let objects = dir.path().join(".git/objects");
        age_the_lock(&objects, Duration::from_secs(60));
        let (before, _) = real_counts(dir.path());
        let status = run_maintenance_task(dir.path(), "loose-objects", false);
        assert!(
            matches!(&status, TaskStatus::Busy(Some(why)) if why.contains("maintenance.lock")),
            "{status:?}"
        );
        assert!(status.skipped());
        assert!(objects.join("maintenance.lock").exists());
        assert_eq!(real_counts(dir.path()).0.loose, before.loose);
    }

    #[test]
    fn a_loose_objects_task_that_removed_nothing_is_named_in_the_pass_line() {
        use rsi_common::health_anomaly::REPO_LOOSE_OBJECTS_HIGH as HIGH;
        let counts = |loose| Counts {
            loose,
            packs: 1,
            size_kib: 1,
        };
        let report = |before, after| PassReport {
            scope: PassScope::Full,
            before: Some(counts(before)),
            after: Some(counts(after)),
            tasks: PassScope::Full
                .tasks()
                .into_iter()
                .map(|task| (task, TaskStatus::Ok))
                .collect(),
        };
        // Below the threshold a no-op is tagged but stays INFO and complete.
        let low = report(100, 100);
        assert_eq!(low.no_effect(), Some("loose-objects_removed_nothing"));
        assert!(!low.ineffective_over_threshold());
        assert!(low.complete());
        // At or above it the same no-op logs WARN and is not complete.
        let high = report(HIGH + 10, HIGH + 10);
        assert_eq!(high.no_effect(), Some("loose-objects_removed_nothing"));
        assert!(high.ineffective_over_threshold());
        assert!(!high.complete());
        // Progress, even while still over the threshold, is not a no-op.
        let progress = report(HIGH + 10, HIGH + 5);
        assert_eq!(progress.no_effect(), None);
        assert!(!progress.ineffective_over_threshold());
        assert_eq!(report(100, 40).no_effect(), None);
        assert_eq!(report(0, 0).no_effect(), None);
    }

    #[test]
    fn the_published_worst_measurement_is_the_per_field_maximum_and_replaced_whole() {
        let at = |loose, packs| Counts {
            loose,
            packs,
            size_kib: 0,
        };
        publish_measurements(vec![at(10, 500), at(900, 2)]);
        let worst = worst_measurement().unwrap();
        assert_eq!((worst.loose, worst.packs), (900, 500));
        publish_measurements(vec![at(3, 4)]);
        let worst = worst_measurement().unwrap();
        assert_eq!((worst.loose, worst.packs), (3, 4));
        publish_measurements(Vec::new());
        assert!(worst_measurement().is_none());
    }

    /// #4220: a hub whose lander is active at every tick still gets a pass
    /// within the retry floor once over the threshold, and `pack-refs` runs at
    /// the first quiet tick.
    #[test]
    fn a_continuously_busy_lander_cannot_starve_the_object_passes() {
        let dir = repo();
        let host = Fake {
            active_after: Some(0),
            ..Fake::new()
        };
        let base = Instant::now();
        let mut state = RepoState::default();
        let mut pass_ticks = Vec::new();
        let ticks = (12 * 3600) / TICK.as_secs();
        for n in 0..=ticks {
            let at = Duration::from_secs(n * TICK.as_secs());
            let now = base + at;
            let decision = state.plan(now, at, true, true);
            if let Some(scope) = decision.scope() {
                assert_eq!(scope, PassScope::ObjectsOnly, "lander never idle");
                let report = run_pass(dir.path(), scope, &host);
                state.finish(now, now, &report);
                pass_ticks.push(at);
            }
        }
        // The first pass is the first tick past the startup quiet period.
        assert_eq!(pass_ticks[0], FIRST_PASS_DELAY);
        // Then one per retry floor, never a longer gap.
        for pair in pass_ticks.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(gap >= RETRY_FLOOR && gap <= RETRY_FLOOR + TICK, "{gap:?}");
        }
        assert!(pass_ticks.len() >= 11, "{pass_ticks:?}");
        // The pass cleared the starvation clock; pack-refs has waited since the first.
        let late = base + Duration::from_secs(12 * 3600);
        assert!(state.starved_for(late) >= Duration::from_secs(11 * 3600));
        // The first quiet tick runs pack-refs alone, then nothing is waiting.
        let decision = state.plan(late, Duration::from_secs(12 * 3600), true, false);
        assert_eq!(decision, Decision::RunRefs);
        let report = run_pass(dir.path(), PassScope::RefsOnly, &Fake::new());
        state.finish(late, late, &report);
        assert!(report.refs_ran());
        assert_eq!(state.starved_for(late), Duration::ZERO);
    }

    /// A pass in which no task started (the guard was held) is not a pass: the
    /// next tick retries instead of waiting out the interval.
    #[test]
    fn a_pass_that_ran_no_task_is_retried_at_the_next_tick() {
        let base = Instant::now();
        let mut state = RepoState::default();
        let now = base + FIRST_PASS_DELAY;
        assert_eq!(
            state.plan(now, FIRST_PASS_DELAY, false, false),
            Decision::Run
        );
        let blocked = PassReport {
            scope: PassScope::Full,
            before: None,
            after: None,
            tasks: vec![("loose-objects", TaskStatus::Busy(Some("w".to_owned())))],
        };
        assert!(!blocked.ran_any());
        assert_eq!(
            blocked.skip_reason().as_deref(),
            Some("loose-objects=busy(w)")
        );
        state.finish(now, now, &blocked);
        let next = now + TICK;
        assert_eq!(
            state.plan(next, FIRST_PASS_DELAY + TICK, false, false),
            Decision::Run
        );
        assert_eq!(state.starved_for(next), TICK);
    }

    /// The skip log is rate-limited to one line per hour per repository.
    #[test]
    fn a_skipped_decision_is_logged_at_most_once_per_hour() {
        let base = Instant::now();
        let mut state = RepoState::default();
        assert!(state.may_log_skip(base));
        assert!(!state.may_log_skip(base + TICK));
        assert!(!state.may_log_skip(base + SKIP_LOG_INTERVAL - Duration::from_secs(1)));
        assert!(state.may_log_skip(base + SKIP_LOG_INTERVAL));
        assert!(!state.may_log_skip(base + SKIP_LOG_INTERVAL + TICK));
        assert!(state.may_log_skip(base + SKIP_LOG_INTERVAL * 2));
    }

    #[test]
    fn the_published_progress_reports_the_last_pass_and_the_starvation_age() {
        publish_progress(Vec::new());
        assert!(maintenance_ages().is_none());
        let now = Instant::now();
        let ago = |secs| now.checked_sub(Duration::from_secs(secs)).unwrap();
        publish_progress(vec![
            Progress {
                last_pass: Some(ago(100)),
                waiting_since: None,
            },
            Progress {
                last_pass: None,
                waiting_since: Some(ago(900)),
            },
        ]);
        let ages = maintenance_ages().unwrap();
        assert!((100..110).contains(&ages.last_pass_secs.unwrap()));
        assert!((900..910).contains(&ages.starved_secs));
        publish_progress(Vec::new());
    }
}
