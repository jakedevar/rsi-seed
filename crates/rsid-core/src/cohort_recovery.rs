//! The decision core of provider-cohort recovery admission (#1142, hub #6224).
//! It is platform independent so every host runs its tests; macOS feeds it
//! through `libproc_macos::recovery`. Nothing here signals a process.
//!
//! # Why the environment cannot be the only evidence
//!
//! Only a readable environment carries the cohort stamp, but the Darwin kernel
//! withholds the environment of a platform or hardened binary from other
//! processes (`ps -wwE` shows none either): on a developer Mac about 95% of
//! same-user processes (system agents, `/bin/*`, browsers, Xcode) answer
//! `KERN_PROCARGS2` with arguments and an empty environment, persistently.
//! Holding recovery on every such process would hold it on every pass.
//!
//! # The exclusion rule
//!
//! A same-user process is judged in this order, and the first rule that
//! applies decides:
//!
//! 1. **Gone**: it exited or is a zombie on identity read or re-read. Proven
//!    absent.
//! 2. **Predates the cohort**: it started before the earliest launch of the
//!    cohort being recovered (minus a clock slack). A process cannot be a
//!    member of a launch that happened after it started. Excluded without its
//!    environment being read. Needs [`CohortScope::earliest_launch_micros`];
//!    without it nothing is excluded here.
//! 3. **Readable with an environment**: the environment is returned to the
//!    caller, which authenticates the stamp. A stamped process holds,
//!    whatever its lineage; this is the fail-closed path for real members.
//! 4. **Unreadable (denied, or shown but empty)**: it holds only if it is
//!    linked to the cohort, by (a) being, descending from or sharing a process
//!    group with a recorded provider launch (`anchors`), or (b) running
//!    inside a root of an in-scope session (`roots`). A process with no such
//!    link is unrelated and excluded. A linked one is re-proved a bounded
//!    number of times, cheaply (a process that exits during the re-reads is
//!    proven absent); one that persists holds. Before a process is excluded as
//!    unlinked, its identity and lineage are read once more; a lineage that
//!    changed since the link was judged is judged again, never excluded on the
//!    stale reading.
//!
//! # Anchors name an incarnation
//!
//! An anchor is a pid and, when the custody row recorded it, the kernel start
//! time of that process ([`Anchor::started_micros`]). A pid is reused and a
//! new process group can take a dead anchor's pid as its pgid, so a bare pid
//! is not the provider process: a process is the anchor, or its parent, only
//! if that pid's start time matches the record, and a group is the anchor's
//! only if its leader is that incarnation (a leader that has exited is judged
//! by the member starting no earlier than the anchor, since a member cannot
//! predate the leader that created its group). A pid read that fails, a leader
//! that is gone while the member cannot be dated against the anchor, and an
//! anchor with no recorded start (an older row) keep holding: only proof of
//! another incarnation releases.
//!
//! # Residual: unbound anchors from older rows (hub #6326)
//!
//! A custody row with no recorded start time becomes [`Anchor::unbound`], and
//! an unbound anchor matches every incarnation of its pid (`is_incarnation`),
//! exactly as before #1178. The rows are the macOS rows written before #1178
//! recorded `pbi_start`, and any later row whose start read failed at insert.
//! A reused pid, or a new group whose pgid is that pid, can therefore be
//! judged linked to the cohort for such a row.
//!
//! This is accepted, not backfilled, and the stamp is never written after the
//! fact: the only proof that a *live* pid is the row's incarnation is that it
//! holds the row's spool `alive.lock`, and no portable call names the holder
//! of an `flock` (a macOS scan of every process's open files would be a new
//! mechanism in shared custody code). Stamping on a weaker proof could write a
//! foreign incarnation's start time, which would then wrongly release a real
//! member (the unsafe direction). The invariant is that no path stamps a start time
//! that was not read from the process that recorded the row.
//!
//! Why the exposure is small and only shrinks:
//! - It is the hold direction only: a link makes recovery wait and re-prove.
//!   Killing or adopting a process still needs its environment stamp, so the
//!   worst case is a hold, never a signal at a stranger.
//! - Rows are only `live` or `adopted` ones. A prior-boot row is abandoned
//!   when the session next registers custody, unless its `alive.lock` is still
//!   held (`abandon_unlocked_provider_turns_from_prior_boot`), and a reused pid
//!   across a reboot is the case that fence already closes.
//! - A row written since #1178 is bound unless its start read failed, so the
//!   unbound set only grows by that rare failure and each turn that ends, or is
//!   abandoned, removes one.
//!
//! Residual [inferred]: an unreadable orphan of the cohort that is neither
//! reparented under a recorded launch's group nor inside a session root is not
//! detected. A stamped member is still found through its environment. A group
//! whose leader has exited and whose members started after the recorded
//! anchor still holds, because the exited leader's incarnation is unknowable.

use crate::error::{DaemonError, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A process starts after the launch record that created it; the recorded
/// time and the kernel's start time come from different clocks, so a process
/// is excluded for age only when it predates the launch by more than this.
pub const START_SLACK_MICROS: u64 = 5_000_000;
/// How many ancestors are followed when looking for a recorded launch.
const ANCESTRY_DEPTH: usize = 32;
/// How often one linked process is re-inspected before it is declared
/// unproven.
const REPROOF_ATTEMPTS: usize = 5;
/// The pause between two inspection attempts of one process.
const REPROOF_BACKOFF: Duration = Duration::from_millis(20);
const PROCESS_MAX: usize = 131_072;

/// What the caller knows about the cohort being recovered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CohortScope {
    /// Microseconds since the epoch of the earliest launch of the cohort, or
    /// `None` when it cannot be established (nothing is excluded by age).
    pub earliest_launch_micros: Option<u64>,
    /// The cohort's recorded provider launches, by pid and incarnation.
    pub anchors: Vec<Anchor>,
    /// #1538: exclusive roots only (sandbox and custody roots), never a shared working_dir.
    pub roots: Vec<PathBuf>,
}

/// A recorded provider launch: its pid and, when the custody row holds it, the
/// kernel start time (microseconds since the epoch) of that process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub pid: i32,
    /// `None` for a row written without a kernel identity: the pid alone
    /// anchors, as before.
    pub started_micros: Option<u64>,
}

impl Anchor {
    /// An anchor that cannot tell incarnations of its pid apart.
    pub fn unbound(pid: i32) -> Self {
        Self {
            pid,
            started_micros: None,
        }
    }

    /// The anchor a custody row records. Its `start_time` column holds the
    /// kernel start time in microseconds only where the writer captured it that
    /// way (macOS, `pbi_start`); Linux ticks and a null are not comparable with a
    /// recovery table read, so those rows anchor by pid alone.
    pub fn from_custody(pid: i64, start_time: Option<u64>) -> Option<Self> {
        let pid = i32::try_from(pid).ok()?;
        let started_micros = if cfg!(target_os = "macos") {
            start_time
        } else {
            None
        };
        Some(Self {
            pid,
            started_micros,
        })
    }

    /// True unless the record proves `started_micros` is another process.
    fn is_incarnation(&self, started_micros: u64) -> bool {
        self.started_micros.is_none_or(|own| own == started_micros)
    }
}

impl CohortScope {
    fn predates(&self, started_micros: u64) -> bool {
        self.earliest_launch_micros
            .is_some_and(|earliest| started_micros.saturating_add(START_SLACK_MICROS) < earliest)
    }

    fn named(&self, pid: i32) -> impl Iterator<Item = &Anchor> {
        self.anchors.iter().filter(move |anchor| anchor.pid == pid)
    }

    /// `pid`, whose incarnation started at `started_micros`, is a recorded
    /// provider launch.
    fn is_anchor(&self, pid: i32, started_micros: u64) -> bool {
        self.named(pid)
            .any(|anchor| anchor.is_incarnation(started_micros))
    }

    /// The process group `member` belongs to is a recorded launch's group: its
    /// leader is that launch, or, when the leader has exited, `member` cannot
    /// predate the launch. A leader that cannot be read holds.
    fn is_anchor_group(&self, table: &mut impl ProcessTable, member: &ProcessIdentity) -> bool {
        if self.named(member.pgid).next().is_none() {
            return false;
        }
        match table.identity(member.pgid) {
            Seen::Live(leader) => self.is_anchor(member.pgid, leader.started_micros),
            Seen::Gone => self.named(member.pgid).any(|anchor| {
                anchor
                    .started_micros
                    .is_none_or(|own| member.started_micros >= own)
            }),
            Seen::Failed(_) => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentRead {
    Shown(Vec<u8>),
    Gone,
    Withheld,
}

impl EnvironmentRead {
    pub fn shown(self) -> Option<Vec<u8>> {
        match self {
            Self::Shown(environment) => Some(environment),
            Self::Gone | Self::Withheld => None,
        }
    }
}

/// One read of the process table: it saw the process, it was gone, or the
/// read failed for a reason that proves nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen<T> {
    Gone,
    Failed(i32),
    Live(T),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub zombie: bool,
}

/// One incarnation of a process and its lineage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub uid: u32,
    pub started_micros: u64,
    pub zombie: bool,
    pub ppid: i32,
    pub pgid: i32,
}

impl ProcessIdentity {
    /// What names one incarnation. The parent changes legitimately when it
    /// exits, so lineage is not part of it.
    fn incarnation(&self) -> (u32, u64, bool) {
        (self.uid, self.started_micros, self.zombie)
    }
}

/// The reads the decision needs. macOS implements it with libproc; tests
/// stub it.
pub trait ProcessTable {
    fn inventory(&mut self) -> Result<Vec<i32>>;
    fn owner(&mut self, pid: i32) -> Seen<Owner>;
    fn identity(&mut self, pid: i32) -> Seen<ProcessIdentity>;
    fn environment(&mut self, pid: i32) -> Result<EnvironmentRead>;
    fn working_directory(&mut self, pid: i32) -> Option<PathBuf>;
    /// The executable path for a refusal text; "executable unreadable" if not
    /// known.
    fn executable(&mut self, pid: i32) -> String;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclusion {
    /// Started before the cohort's earliest launch.
    PredatesCohort,
    /// Unreadable and linked to nothing of the cohort.
    Unlinked,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Inspection {
    /// Exited, or a zombie.
    Absent,
    Excluded(Exclusion),
    /// A non-empty environment for the caller to authenticate.
    Environment(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Anchor,
    Ancestor,
    ProcessGroup,
    WorkingDirectory,
}

impl std::fmt::Display for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Anchor => "a recorded provider launch",
            Self::Ancestor => "a descendant of a recorded provider launch",
            Self::ProcessGroup => "a process group of a recorded provider launch",
            Self::WorkingDirectory => "a working directory inside a cohort session root",
        })
    }
}

pub fn held(detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::Process(format!("provider_cohort_recovery_held: {detail}"))
}

/// How an unreadable process is tied to the cohort, if it is.
pub fn cohort_link(
    table: &mut impl ProcessTable,
    scope: &CohortScope,
    pid: i32,
    identity: &ProcessIdentity,
) -> Option<Link> {
    if scope.is_anchor(pid, identity.started_micros) {
        return Some(Link::Anchor);
    }
    if scope.is_anchor_group(table, identity) {
        return Some(Link::ProcessGroup);
    }
    let mut parent = identity.ppid;
    for _ in 0..ANCESTRY_DEPTH {
        if parent <= 1 {
            break;
        }
        match table.identity(parent) {
            Seen::Live(ancestor) => {
                if scope.is_anchor(parent, ancestor.started_micros) {
                    return Some(Link::Ancestor);
                }
                if scope.is_anchor_group(table, &ancestor) {
                    return Some(Link::ProcessGroup);
                }
                parent = ancestor.ppid;
            }
            // The parent could not be dated against its record: an anchor pid
            // that exited or is unreadable still holds.
            Seen::Gone | Seen::Failed(_) => {
                if scope.named(parent).next().is_some() {
                    return Some(Link::Ancestor);
                }
                break;
            }
        }
    }
    if !scope.roots.is_empty()
        && let Some(cwd) = table.working_directory(pid)
        && scope.roots.iter().any(|root| within(&cwd, root))
    {
        return Some(Link::WorkingDirectory);
    }
    None
}

fn within(path: &Path, root: &Path) -> bool {
    !root.as_os_str().is_empty() && path.starts_with(root)
}

pub fn is_shared_root(root: &Path, shared_parents: &[PathBuf]) -> bool {
    let normal = root
        .components()
        .filter(|part| matches!(part, std::path::Component::Normal(_)))
        .count();
    !root.is_absolute()
        || normal < 2
        || root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || shared_parents
            .iter()
            .any(|shared| !shared.as_os_str().is_empty() && shared.starts_with(root))
}

fn live_identity(
    table: &mut impl ProcessTable,
    pid: i32,
    what: &str,
) -> Result<Option<ProcessIdentity>> {
    match table.identity(pid) {
        Seen::Live(identity) if identity.zombie => Ok(None),
        Seen::Live(identity) => Ok(Some(identity)),
        Seen::Gone => Ok(None),
        Seen::Failed(code) => Err(held(format!("{what} pid {pid}: errno {code}"))),
    }
}

/// Inspect one process under the exclusion rule in the module documentation.
pub fn inspect_process(
    table: &mut impl ProcessTable,
    pid: i32,
    deadline: Instant,
    scope: &CohortScope,
) -> Result<Inspection> {
    let Some(before) = live_identity(table, pid, "identity")? else {
        return Ok(Inspection::Absent);
    };
    if scope.predates(before.started_micros) {
        return Ok(Inspection::Excluded(Exclusion::PredatesCohort));
    }
    let mut reproofs = 0;
    loop {
        let Some(after) = live_identity(table, pid, "identity reproof")? else {
            return Ok(Inspection::Absent);
        };
        if before.incarnation() != after.incarnation() {
            return Err(held(format!("identity changed for pid {pid}")));
        }
        match table.environment(pid)? {
            EnvironmentRead::Shown(environment) if !environment.is_empty() => {
                return Ok(Inspection::Environment(environment));
            }
            // A contradictory 'gone' environment with a live identity is
            // uncertainty; only the identity read proves an exit.
            _ => {}
        }
        let Some(link) = cohort_link(table, scope, pid, &after) else {
            // The lineage was read before the link was judged, and judging it
            // reads ancestors and the working directory. Exclude only if one
            // more read shows the same incarnation in the same place; a moved
            // process is judged again on its new lineage (hub #6305).
            let Some(confirm) = live_identity(table, pid, "identity before exclusion")? else {
                return Ok(Inspection::Absent);
            };
            if after.incarnation() != confirm.incarnation() {
                return Err(held(format!("identity changed for pid {pid}")));
            }
            if (after.ppid, after.pgid) == (confirm.ppid, confirm.pgid) {
                return Ok(Inspection::Excluded(Exclusion::Unlinked));
            }
            if reproofs >= REPROOF_ATTEMPTS {
                return Err(held(format!(
                    "lineage unstable for pid {pid} ({}); retrying can help only if it exits",
                    table.executable(pid)
                )));
            }
            reproofs += 1;
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if reproofs >= REPROOF_ATTEMPTS || remaining.is_zero() {
            return Err(held(format!(
                "environment unproven for pid {pid} ({}), {link}; retrying can help only if it exits",
                table.executable(pid)
            )));
        }
        reproofs += 1;
        std::thread::sleep(REPROOF_BACKOFF.min(remaining));
    }
}

/// Two complete empty inventories before `deadline`. `owned` authenticates a
/// readable environment against the caller's exact scope. Identity changes and
/// permission failures hold rather than skip a pid.
pub fn prove_absent_in(
    table: &mut impl ProcessTable,
    uid: u32,
    self_pid: i32,
    deadline: Instant,
    scope: &CohortScope,
    mut owned: impl FnMut(i32, &[u8], Instant) -> Result<bool>,
) -> Result<usize> {
    for passes_left in [2u32, 1] {
        let now = Instant::now();
        let pass_deadline = now + deadline.saturating_duration_since(now) / passes_left;
        let pids = table.inventory()?;
        if pids.len() > PROCESS_MAX {
            return Err(held("process inventory exceeded its bound"));
        }
        let mut uncertainty: Option<DaemonError> = None;
        for pid in pids {
            if Instant::now() >= deadline {
                return Err(deadline_exceeded(uncertainty.as_ref()));
            }
            if pid <= 0 || pid == self_pid {
                continue;
            }
            match table.owner(pid) {
                Seen::Gone => continue,
                Seen::Failed(code) => {
                    uncertainty.get_or_insert(held(format!("credentials pid {pid}: errno {code}")));
                    continue;
                }
                Seen::Live(owner) if owner.uid != uid || owner.zombie => continue,
                Seen::Live(_) => {}
            }
            let reproof_deadline = if uncertainty.is_some() {
                Instant::now()
            } else {
                pass_deadline
            };
            match inspect_process(table, pid, reproof_deadline, scope) {
                Ok(Inspection::Environment(environment)) => {
                    if owned(pid, &environment, deadline)? {
                        return Err(held(format!("owned process {pid} is still live")));
                    }
                }
                Ok(Inspection::Absent | Inspection::Excluded(_)) => {}
                Err(error) => {
                    uncertainty.get_or_insert(error);
                }
            }
        }
        if let Some(error) = uncertainty {
            return Err(error);
        }
    }
    if Instant::now() >= deadline {
        return Err(deadline_exceeded(None));
    }
    Ok(0)
}

fn deadline_exceeded(first_uncertainty: Option<&DaemonError>) -> DaemonError {
    let Some(first) = first_uncertainty else {
        return held("process inventory exceeded its deadline");
    };
    let text = match first {
        DaemonError::Process(text) => text.clone(),
        other => other.to_string(),
    };
    let detail = text
        .strip_prefix("provider_cohort_recovery_held: ")
        .unwrap_or(&text);
    held(format!(
        "process inventory exceeded its deadline; first uncertainty: {detail}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    const UID: u32 = 501;
    const SELF_PID: i32 = 9;

    fn identity(started_micros: u64, ppid: i32, pgid: i32) -> ProcessIdentity {
        ProcessIdentity {
            uid: UID,
            started_micros,
            zombie: false,
            ppid,
            pgid,
        }
    }

    /// A stubbed process table. Identity reads of a pid replay their script
    /// and then repeat the last entry.
    #[derive(Default)]
    struct Stub {
        pids: Vec<i32>,
        owners: HashMap<i32, Seen<Owner>>,
        identities: HashMap<i32, VecDeque<Seen<ProcessIdentity>>>,
        environments: HashMap<i32, EnvironmentRead>,
        cwds: HashMap<i32, PathBuf>,
        environment_reads: HashMap<i32, usize>,
        owner_delays: HashMap<i32, Duration>,
    }

    impl Stub {
        fn process(&mut self, pid: i32, identity: ProcessIdentity, env: EnvironmentRead) {
            self.pids.push(pid);
            self.owners.insert(
                pid,
                Seen::Live(Owner {
                    uid: identity.uid,
                    zombie: false,
                }),
            );
            self.identities
                .insert(pid, VecDeque::from([Seen::Live(identity)]));
            self.environments.insert(pid, env);
        }
    }

    impl ProcessTable for Stub {
        fn inventory(&mut self) -> Result<Vec<i32>> {
            Ok(self.pids.clone())
        }
        fn owner(&mut self, pid: i32) -> Seen<Owner> {
            if let Some(delay) = self.owner_delays.get(&pid) {
                std::thread::sleep(*delay);
            }
            self.owners.get(&pid).cloned().unwrap_or(Seen::Gone)
        }
        fn identity(&mut self, pid: i32) -> Seen<ProcessIdentity> {
            match self.identities.get_mut(&pid) {
                Some(script) if script.len() > 1 => script.pop_front().unwrap(),
                Some(script) => script.front().cloned().unwrap_or(Seen::Gone),
                None => Seen::Gone,
            }
        }
        fn environment(&mut self, pid: i32) -> Result<EnvironmentRead> {
            *self.environment_reads.entry(pid).or_default() += 1;
            Ok(self
                .environments
                .get(&pid)
                .cloned()
                .unwrap_or(EnvironmentRead::Gone))
        }
        fn working_directory(&mut self, pid: i32) -> Option<PathBuf> {
            self.cwds.get(&pid).cloned()
        }
        fn executable(&mut self, pid: i32) -> String {
            format!("/stub/exe-{pid}")
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn run(table: &mut Stub, scope: &CohortScope) -> Result<usize> {
        prove_absent_in(table, UID, SELF_PID, deadline(), scope, |_, env, _| {
            Ok(env.windows(5).any(|w| w == b"STAMP"))
        })
    }

    #[test]
    fn a_denied_or_empty_environment_process_unlinked_to_the_cohort_is_excluded() {
        let mut table = Stub::default();
        // Hundreds of platform processes answer with no environment: none
        // holds, none is retried.
        for pid in 100..400 {
            let env = if pid % 2 == 0 {
                EnvironmentRead::Shown(Vec::new())
            } else {
                EnvironmentRead::Withheld
            };
            table.process(pid, identity(1_000, 1, pid), env);
        }
        let started = Instant::now();
        assert_eq!(run(&mut table, &CohortScope::default()).unwrap(), 0);
        // No retry loop ran: far below the 20 ms backoff of even one re-proof.
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(table.environment_reads.values().all(|reads| *reads == 2));
    }

    #[test]
    fn a_process_that_predates_the_cohort_is_excluded_without_reading_its_environment() {
        let scope = CohortScope {
            earliest_launch_micros: Some(100_000_000),
            anchors: vec![Anchor::unbound(5000)],
            ..CohortScope::default()
        };
        let mut table = Stub::default();
        // Linked to the cohort by process group, but started long before it.
        table.process(
            200,
            identity(10_000_000, 1, 5000),
            EnvironmentRead::Withheld,
        );
        assert_eq!(run(&mut table, &scope).unwrap(), 0);
        assert!(table.environment_reads.is_empty());
        // Inside the clock slack it is not excluded by age.
        let mut table = Stub::default();
        table.process(
            200,
            identity(100_000_000 - START_SLACK_MICROS, 1, 5000),
            EnvironmentRead::Shown(b"STAMP\0".to_vec()),
        );
        assert!(run(&mut table, &scope).is_err());
    }

    #[test]
    fn a_vanished_pid_is_proven_absent_not_unproven() {
        let scope = CohortScope {
            anchors: vec![Anchor::unbound(300)],
            ..CohortScope::default()
        };
        let mut table = Stub::default();
        // Listed in the inventory, gone before its identity is read.
        table.pids.push(300);
        table.owners.insert(
            300,
            Seen::Live(Owner {
                uid: UID,
                zombie: false,
            }),
        );
        assert_eq!(run(&mut table, &scope).unwrap(), 0);
    }

    #[test]
    fn an_unreadable_process_linked_to_the_cohort_holds_and_names_pid_and_executable() {
        let scope = CohortScope {
            anchors: vec![Anchor::unbound(5000)],
            roots: vec![PathBuf::from("/sandbox/root")],
            ..CohortScope::default()
        };
        for (pid, ppid, pgid, cwd, link) in [
            (5000, 1, 5000, None, "a recorded provider launch"),
            (
                501,
                1,
                5000,
                None,
                "a process group of a recorded provider launch",
            ),
            (
                502,
                503,
                502,
                None,
                "a descendant of a recorded provider launch",
            ),
            (
                504,
                1,
                504,
                Some("/sandbox/root/target"),
                "a working directory inside a cohort session root",
            ),
        ] {
            let mut table = Stub::default();
            table.process(pid, identity(1_000, ppid, pgid), EnvironmentRead::Withheld);
            if ppid == 503 {
                table.process(503, identity(900, 5000, 503), EnvironmentRead::Withheld);
            }
            if let Some(cwd) = cwd {
                table.cwds.insert(pid, PathBuf::from(cwd));
            }
            let text = inspect_process(&mut table, pid, deadline(), &scope)
                .expect_err("a linked unreadable process holds")
                .to_string();
            assert!(
                text.contains(&format!("environment unproven for pid {pid}")),
                "{text}"
            );
            assert!(text.contains(&format!("/stub/exe-{pid}")), "{text}");
            assert!(text.contains(link), "{text}");
            assert!(
                text.contains("retrying can help only if it exits"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_linked_unreadable_process_that_exits_during_the_reproof_is_absent() {
        let scope = CohortScope {
            anchors: vec![Anchor::unbound(700)],
            ..CohortScope::default()
        };
        let mut table = Stub::default();
        table.process(700, identity(1_000, 1, 700), EnvironmentRead::Withheld);
        table.identities.insert(
            700,
            VecDeque::from([
                Seen::Live(identity(1_000, 1, 700)),
                Seen::Live(identity(1_000, 1, 700)),
                Seen::Gone,
            ]),
        );
        assert_eq!(
            inspect_process(&mut table, 700, deadline(), &scope).unwrap(),
            Inspection::Absent
        );
    }

    #[test]
    fn a_stamped_process_holds_whatever_its_lineage() {
        let mut table = Stub::default();
        // Unlinked and not predating: only its environment says it is ours.
        table.process(
            800,
            identity(1_000, 1, 800),
            EnvironmentRead::Shown(b"A=b\0STAMP=1\0".to_vec()),
        );
        let error = run(&mut table, &CohortScope::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("owned process 800 is still live"),
            "{error}"
        );
        // A readable environment that is not ours is simply not ours.
        let mut table = Stub::default();
        table.process(
            801,
            identity(1_000, 1, 801),
            EnvironmentRead::Shown(b"A=b\0".to_vec()),
        );
        assert_eq!(run(&mut table, &CohortScope::default()).unwrap(), 0);
    }

    #[test]
    fn other_users_zombies_and_inventory_failures_never_authorize_by_accident() {
        let mut table = Stub::default();
        table.process(
            900,
            ProcessIdentity {
                uid: UID + 1,
                ..identity(1_000, 1, 900)
            },
            EnvironmentRead::Shown(b"STAMP\0".to_vec()),
        );
        assert_eq!(run(&mut table, &CohortScope::default()).unwrap(), 0);
        // A credential read that fails for a reason that proves nothing holds.
        let mut table = Stub::default();
        table.pids.push(901);
        table.owners.insert(901, Seen::Failed(13));
        let error = run(&mut table, &CohortScope::default()).unwrap_err();
        assert!(
            error.to_string().contains("credentials pid 901: errno 13"),
            "{error}"
        );
        // An identity that changes between reads holds.
        let mut table = Stub::default();
        table.process(902, identity(1_000, 1, 902), EnvironmentRead::Withheld);
        table.identities.insert(
            902,
            VecDeque::from([
                Seen::Live(identity(1_000, 1, 902)),
                Seen::Live(identity(2_000, 1, 902)),
            ]),
        );
        let error = run(&mut table, &CohortScope::default()).unwrap_err();
        assert!(
            error.to_string().contains("identity changed for pid 902"),
            "{error}"
        );
        // An expired deadline holds.
        let mut table = Stub::default();
        assert!(
            prove_absent_in(
                &mut table,
                UID,
                SELF_PID,
                Instant::now(),
                &CohortScope::default(),
                |_, _, _| Ok(false)
            )
            .is_err()
        );
    }

    fn bound(pid: i32, started_micros: u64) -> CohortScope {
        CohortScope {
            anchors: vec![Anchor {
                pid,
                started_micros: Some(started_micros),
            }],
            ..CohortScope::default()
        }
    }

    fn link(table: &mut Stub, scope: &CohortScope, pid: i32) -> Option<Link> {
        let Seen::Live(me) = table.identity(pid) else {
            panic!("process {pid} is not in the stub");
        };
        cohort_link(table, scope, pid, &me)
    }

    #[test]
    fn a_reused_pid_is_not_the_recorded_provider_but_the_same_incarnation_still_holds() {
        let scope = bound(5000, 1_000);
        let mut table = Stub::default();
        // The anchor pid, reused by a later process.
        table.process(5000, identity(9_000, 1, 5000), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 5000), None);
        assert_eq!(
            inspect_process(&mut table, 5000, deadline(), &scope).unwrap(),
            Inspection::Excluded(Exclusion::Unlinked)
        );
        // The recorded incarnation keeps holding.
        let mut table = Stub::default();
        table.process(5000, identity(1_000, 1, 5000), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 5000), Some(Link::Anchor));
        assert!(inspect_process(&mut table, 5000, deadline(), &scope).is_err());
        // An older row with no recorded start still anchors by pid alone.
        let mut table = Stub::default();
        table.process(5000, identity(9_000, 1, 5000), EnvironmentRead::Withheld);
        let unbound = CohortScope {
            anchors: vec![Anchor::unbound(5000)],
            ..CohortScope::default()
        };
        assert_eq!(link(&mut table, &unbound, 5000), Some(Link::Anchor));
    }

    #[test]
    fn a_child_of_a_reused_anchor_pid_is_not_a_descendant_of_the_provider() {
        let scope = bound(5000, 1_000);
        let mut table = Stub::default();
        table.process(5000, identity(9_000, 1, 5000), EnvironmentRead::Withheld);
        table.process(600, identity(9_500, 5000, 5000), EnvironmentRead::Withheld);
        // Parent 5000 is another incarnation, and so is its group.
        assert_eq!(link(&mut table, &scope, 600), None);
        let mut table = Stub::default();
        table.process(5000, identity(1_000, 1, 5000), EnvironmentRead::Withheld);
        table.process(600, identity(9_500, 5000, 600), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 600), Some(Link::Ancestor));
    }

    #[test]
    fn a_new_process_group_that_took_a_dead_anchors_pid_is_not_the_providers_group() {
        let scope = bound(5000, 1_000);
        // A live leader of another incarnation: its members are not ours.
        let mut table = Stub::default();
        table.process(5000, identity(9_000, 1, 5000), EnvironmentRead::Withheld);
        table.process(601, identity(9_100, 5000, 5000), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 601), None);
        // A live leader that is the recorded incarnation: they are.
        let mut table = Stub::default();
        table.process(5000, identity(1_000, 1, 5000), EnvironmentRead::Withheld);
        table.process(601, identity(1_100, 1, 5000), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 601), Some(Link::ProcessGroup));
        // An exited leader: a member that predates the record cannot be in its
        // group, a later one is held because the leader cannot be dated.
        let mut table = Stub::default();
        table.process(602, identity(500, 1, 5000), EnvironmentRead::Withheld);
        table.process(603, identity(1_100, 1, 5000), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 602), None);
        assert_eq!(link(&mut table, &scope, 603), Some(Link::ProcessGroup));
    }

    #[test]
    fn an_unreadable_anchor_pid_keeps_holding() {
        let scope = bound(5000, 1_000);
        let mut table = Stub::default();
        table.process(604, identity(1_100, 1, 5000), EnvironmentRead::Withheld);
        table
            .identities
            .insert(5000, VecDeque::from([Seen::Failed(13)]));
        assert_eq!(link(&mut table, &scope, 604), Some(Link::ProcessGroup));
        table.process(605, identity(1_100, 5000, 605), EnvironmentRead::Withheld);
        assert_eq!(link(&mut table, &scope, 605), Some(Link::Ancestor));
    }

    #[test]
    fn a_custody_start_time_binds_an_anchor_only_where_it_is_microseconds() {
        let anchor = Anchor::from_custody(4321, Some(77)).unwrap();
        assert_eq!(anchor.pid, 4321);
        assert_eq!(
            anchor.started_micros,
            if cfg!(target_os = "macos") {
                Some(77)
            } else {
                None
            }
        );
        assert_eq!(
            Anchor::from_custody(4321, None).unwrap().started_micros,
            None
        );
        assert!(Anchor::from_custody(i64::MAX, Some(1)).is_none());
    }

    #[test]
    fn a_process_that_moves_during_the_judgement_is_judged_again_before_exclusion() {
        let scope = bound(5000, 1_000);
        let mut table = Stub::default();
        table.process(700, identity(1_100, 1, 700), EnvironmentRead::Withheld);
        // before, reproof, then the lineage read after the link is judged: the
        // process has joined the recorded launch's group by then.
        let moved = identity(1_100, 1, 5000);
        table.process(5000, identity(1_000, 1, 5000), EnvironmentRead::Withheld);
        table.identities.insert(
            700,
            VecDeque::from([
                Seen::Live(identity(1_100, 1, 700)),
                Seen::Live(identity(1_100, 1, 700)),
                Seen::Live(moved),
            ]),
        );
        let error = inspect_process(&mut table, 700, deadline(), &scope).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("environment unproven for pid 700"),
            "{error}"
        );
        // A stable unlinked process is excluded after one extra read.
        let mut table = Stub::default();
        table.process(701, identity(1_100, 1, 701), EnvironmentRead::Withheld);
        assert_eq!(
            inspect_process(&mut table, 701, deadline(), &scope).unwrap(),
            Inspection::Excluded(Exclusion::Unlinked)
        );
        // A different incarnation at the confirming read holds.
        let mut table = Stub::default();
        table.process(702, identity(1_100, 1, 702), EnvironmentRead::Withheld);
        table.identities.insert(
            702,
            VecDeque::from([
                Seen::Live(identity(1_100, 1, 702)),
                Seen::Live(identity(1_100, 1, 702)),
                Seen::Live(identity(2_000, 1, 702)),
            ]),
        );
        let error = inspect_process(&mut table, 702, deadline(), &scope).unwrap_err();
        assert!(
            error.to_string().contains("identity changed for pid 702"),
            "{error}"
        );
    }

    #[test]
    fn a_deadline_after_an_earlier_uncertainty_names_that_pid_executable_and_link() {
        let scope = CohortScope {
            anchors: vec![Anchor::unbound(5000), Anchor::unbound(5001)],
            ..CohortScope::default()
        };
        let mut table = Stub::default();
        table.process(5000, identity(1_000, 1, 5000), EnvironmentRead::Withheld);
        table.process(5001, identity(1_000, 1, 5001), EnvironmentRead::Withheld);
        table.process(600, identity(1_000, 1, 600), EnvironmentRead::Withheld);
        table.process(601, identity(1_000, 1, 601), EnvironmentRead::Withheld);
        table.owner_delays.insert(600, Duration::from_millis(400));
        let started = Instant::now();
        let error = prove_absent_in(
            &mut table,
            UID,
            SELF_PID,
            started + Duration::from_millis(300),
            &scope,
            |_, _, _| Ok(false),
        )
        .unwrap_err()
        .to_string();
        for part in [
            "process inventory exceeded its deadline; first uncertainty: ",
            "environment unproven for pid 5000",
            "/stub/exe-5000",
            "a recorded provider launch",
        ] {
            assert!(error.contains(part), "{part}: {error}");
        }
        assert!(!error.contains("pid 5001"), "{error}");
        assert_eq!(table.environment_reads.get(&5001), Some(&1));
        assert!(!table.environment_reads.contains_key(&601));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_home_directory_its_ancestors_and_shallow_paths_are_never_exclusive_roots() {
        let shared = [
            PathBuf::from("/Users/operator"),
            PathBuf::from("/private/var/folders/xy/T"),
        ];
        for root in [
            "/Users/operator",
            "/Users",
            "/",
            "/tmp",
            "relative/root",
            "/Users/operator/../other",
            "/private/var/folders",
        ] {
            assert!(is_shared_root(Path::new(root), &shared), "{root}");
        }
        for root in [
            "/Users/operator/.rsi/sandboxes/6b7fea2d",
            "/Users/operator/code/project",
            "/private/var/folders/xy/T/scratch",
        ] {
            assert!(!is_shared_root(Path::new(root), &shared), "{root}");
        }
    }
}
