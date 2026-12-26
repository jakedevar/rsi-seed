//! #1552: macOS peer classification by resource coalition, which only launchd assigns and fork, setsid and reparenting keep.

use super::{PeerClass, PeerScope};
use nix::libc;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;
const PROC_PIDCOALITIONINFO: libc::c_int = 20;
const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
const SOCKINFO_UN: i32 = 3;
const SOCKET_FDINFO_SIZE: usize = 792;
const SOI_SO: usize = 160;
const SOI_KIND: usize = 256;
const UNSI_CONN_SO: usize = 264;
const FD_LIST_INITIAL: usize = 256;
const FD_LIST_GROWTH: usize = 4;
const MAX_LISTED_FDS: usize = 1 << 20;
const SSTOP: u32 = 4;
const SZOMB: u8 = 5;
const KINFO_PROC_SIZE: usize = 648;
const KINFO_PROC_STAT: usize = 36;
const PID_LIST_SLACK: usize = 256;
const PID_LIST_ATTEMPTS: usize = 4;
const PROCARGS_ATTEMPTS: usize = 2;
// #1636: bound full-table rescans when coalition tasks spawn or exit mid-scan.
const COALITION_SCAN_ATTEMPTS: usize = 5;
const COALITION_SCAN_BACKOFF: Duration = Duration::from_millis(2);
// #1652: cap progressive backoff on the first churned scan so JOBS lock wait stays bounded.
const COALITION_SCAN_MAX_BACKOFF: Duration = Duration::from_millis(16);
const LAUNCHD: i32 = 1;
const LAUNCHD_UNIQUE_ID: u64 = 1;
const MAX_ANCESTRY_DEPTH: usize = 64;
const JOB_CACHE_LIMIT: usize = 1024;
pub const LAUNCHD_JOB_ARG0: &str = "rsi-job";
const LAUNCHD_JOB_LABEL_PREFIX: &str = rsi_common::identity::JOB_UNIT_PREFIX;
pub const JOB_MARKER_ENV: &str = "SEED_JOB_UNIT";
pub const JOB_RECOVERY_HOLD: Duration = Duration::from_secs(600);

static JOBS: LazyLock<Mutex<JobCoalitions>> = LazyLock::new(Mutex::default);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incarnation {
    pub pid: i32,
    pub version: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub parent: i32,
    pub uid: u32,
    pub unique_id: u64,
    pub spawner_unique_id: u64,
    pub stopped: bool,
}

impl Member {
    fn spawned_by_launchd(&self) -> bool {
        self.parent == LAUNCHD && self.spawner_unique_id == LAUNCHD_UNIQUE_ID
    }
}

pub trait CoalitionView {
    fn coalition(&self, pid: i32) -> Option<u64>;
    fn coalition_name(&self, coalition: u64) -> Option<String>;
    fn version(&self, pid: i32) -> Option<i32>;
    fn member(&self, pid: i32) -> Option<Member>;
    fn exe_dir(&self, pid: i32) -> Option<PathBuf>;
    fn procargs(&self, pid: i32) -> Option<Procargs>;
    fn pids(&self) -> Option<Vec<i32>>;
    fn exited(&self, pid: i32) -> bool;
    fn tasks(&self, coalition: u64) -> Option<Tasks>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Procargs {
    pub argv: Vec<String>,
    pub environment: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tasks {
    Reaped,
    Counted { started: u64, exited: u64 },
}

impl Tasks {
    #[must_use]
    pub fn live(self) -> Option<u64> {
        match self {
            Self::Reaped => Some(0),
            Self::Counted { started, exited } => started.checked_sub(exited),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonCoalition {
    pub id: u64,
    pub pid: i32,
    pub uid: u32,
    pub owned: bool,
}

impl DaemonCoalition {
    #[must_use]
    pub fn read(view: &impl CoalitionView, pid: i32, exe_dir: Option<&Path>) -> Option<Self> {
        let id = view.coalition(pid)?;
        let uid = view.member(pid)?.uid;
        let owned = owns_coalition(view, pid, id, exe_dir);
        Some(Self {
            id,
            pid,
            uid,
            owned,
        })
    }
}

fn owns_coalition(view: &impl CoalitionView, pid: i32, id: u64, exe_dir: Option<&Path>) -> bool {
    let Some(exe_dir) = exe_dir else {
        return true;
    };
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let Some(member) = view.member(current) else {
            return true;
        };
        let top = member.parent == LAUNCHD
            || match view.coalition(member.parent) {
                Some(parent) => parent != id,
                None => return true,
            };
        if top {
            return view.exe_dir(current).is_none_or(|dir| dir == exe_dir);
        }
        if member.parent <= LAUNCHD {
            return true;
        }
        current = member.parent;
    }
    true
}

#[must_use]
pub fn classify(
    peer: Option<Incarnation>,
    own: Option<&DaemonCoalition>,
    view: &impl CoalitionView,
    jobs: &mut JobCoalitions,
) -> PeerClass {
    let worker = PeerClass::Scope(PeerScope::Worker);
    let Some(own) = own else {
        return worker;
    };
    let Some(peer) = peer.filter(|peer| peer.pid > 0) else {
        return worker;
    };
    let Some(coalition) = view.coalition(peer.pid) else {
        return worker;
    };
    let class = if peer.pid == own.pid {
        PeerClass::Scope(PeerScope::Unrestricted)
    } else if coalition == own.id {
        if own.owned || !outside_daemon_tree(view, coalition, peer.pid, own.pid, jobs) {
            worker
        } else {
            PeerClass::Scope(PeerScope::Unrestricted)
        }
    } else {
        jobs.of(coalition, own.uid, peer.pid, view).map_or(
            PeerClass::Scope(PeerScope::Unrestricted),
            PeerClass::JobUnit,
        )
    };
    if view.version(peer.pid) != Some(peer.version) {
        return worker;
    }
    class
}

fn outside_daemon_tree(
    view: &impl CoalitionView,
    coalition: u64,
    pid: i32,
    daemon: i32,
    jobs: &mut JobCoalitions,
) -> bool {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if current == daemon {
            return false;
        }
        let Some(member) = view.member(current) else {
            return false;
        };
        if member.parent == LAUNCHD {
            return jobs.founder(view, coalition, pid).is_some_and(
                |(founder_pid, founder_member)| {
                    founder_pid == current && founder_member.unique_id == member.unique_id
                },
            );
        }
        if member.parent < LAUNCHD {
            return false;
        }
        current = member.parent;
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Founder {
    NotJob(Option<Procargs>),
    Job(Option<Uuid>),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerifiedFounder {
    pid: i32,
    unique_id: u64,
    uid: u32,
    parent: i32,
}

// #1652: XNU pbi_uniqueid is strictly monotonic since boot, so a live verified launchd founder stays the coalition's minimum.
fn verify_cached_founder(
    view: &impl CoalitionView,
    coalition: u64,
    cached: VerifiedFounder,
) -> Option<(i32, Member)> {
    if view.coalition(cached.pid) != Some(coalition) {
        return None;
    }
    let member = view.member(cached.pid)?;
    (member.unique_id == cached.unique_id
        && member.uid == cached.uid
        && member.parent == cached.parent
        && member.spawned_by_launchd())
    .then_some((cached.pid, member))
}

#[derive(Debug, Default)]
pub struct JobCoalitions {
    launched: HashMap<u64, Option<Uuid>>,
    scanned: HashMap<u64, Option<Option<Uuid>>>,
    founders: HashMap<u64, VerifiedFounder>,
    held: HashMap<String, Instant>,
}

impl JobCoalitions {
    fn record_founder(
        &mut self,
        view: &impl CoalitionView,
        coalition: u64,
        pid: i32,
        member: Member,
    ) {
        if !member.spawned_by_launchd() {
            return;
        }
        if self.founders.len() >= JOB_CACHE_LIMIT && !self.founders.contains_key(&coalition) {
            self.founders
                .retain(|&id, cached| verify_cached_founder(view, id, *cached).is_some());
            if self.founders.len() >= JOB_CACHE_LIMIT {
                self.founders.clear();
            }
        }
        self.founders.insert(
            coalition,
            VerifiedFounder {
                pid,
                unique_id: member.unique_id,
                uid: member.uid,
                parent: member.parent,
            },
        );
    }

    fn cached_founder(
        &mut self,
        view: &impl CoalitionView,
        coalition: u64,
    ) -> Option<(i32, Member)> {
        let cached = *self.founders.get(&coalition)?;
        if let Some(verified) = verify_cached_founder(view, coalition, cached) {
            return Some(verified);
        }
        self.founders.remove(&coalition);
        None
    }

    fn founder(
        &mut self,
        view: &impl CoalitionView,
        coalition: u64,
        peer: i32,
    ) -> Option<(i32, Member)> {
        if let Some(verified) = self.cached_founder(view, coalition) {
            return Some(verified);
        }
        let founded = coalition_members(view, coalition, peer)?;
        self.record_founder(view, coalition, founded.pid, founded.member);
        Some((founded.pid, founded.member))
    }

    fn has_active_hold(&self) -> bool {
        let now = Instant::now();
        self.held.values().any(|until| *until > now)
    }

    pub fn of(
        &mut self,
        coalition: u64,
        uid: u32,
        peer: i32,
        view: &impl CoalitionView,
    ) -> Option<Option<Uuid>> {
        if let Some(job) = self.launched.get(&coalition) {
            return Some(*job);
        }
        if let Some(known) = self.scanned.get(&coalition) {
            return *known;
        }
        // #1652: never bypass full member scanning while a job recovery hold is active.
        let cached = (!self.has_active_hold())
            .then(|| self.cached_founder(view, coalition))
            .flatten();
        let known = if let Some((founder_pid, founder_member)) = cached {
            match founder_of(founder_pid, founder_member, uid, view) {
                Founder::NotJob(_) => None,
                Founder::Job(job) => Some(job),
                Founder::Unknown => return Some(None),
            }
        } else {
            let Some(founded) = coalition_members(view, coalition, peer) else {
                return Some(None);
            };
            let known = match founder_of(founded.pid, founded.member, uid, view) {
                Founder::NotJob(procargs)
                    if self.may_be_held(coalition, uid, view, &founded, procargs.as_ref()) =>
                {
                    return Some(None);
                }
                Founder::NotJob(_) => None,
                Founder::Job(job) => Some(job),
                Founder::Unknown => return Some(None),
            };
            self.record_founder(view, coalition, founded.pid, founded.member);
            known
        };
        if self.scanned.len() >= JOB_CACHE_LIMIT {
            self.scanned.retain(|_, job| job.is_some());
            if self.scanned.len() >= JOB_CACHE_LIMIT {
                self.scanned.clear();
            }
        }
        self.scanned.insert(coalition, known);
        known
    }

    /// # Errors
    /// `target` is not an RSI job service.
    pub fn launched(
        &mut self,
        view: &impl CoalitionView,
        coalition: u64,
        target: &str,
    ) -> Result<(), String> {
        let job = job_of_target(target).ok_or_else(|| format!("{target} is not a job service"))?;
        self.prune(view);
        self.scanned.remove(&coalition);
        self.founders.remove(&coalition);
        self.launched.insert(coalition, job);
        self.held.remove(target);
        Ok(())
    }

    // #1568: launchd's resource coalition label survives wrapper exit and does not depend on visibility of a descendant's environment.
    // #1564: during a hold only a complete snapshot whose same-user members all read without naming a held job, and whose kernel task counts are unchanged after those reads, proves no member names one.
    fn may_be_held(
        &self,
        coalition: u64,
        uid: u32,
        view: &impl CoalitionView,
        founded: &Founded,
        founder_procargs: Option<&Procargs>,
    ) -> bool {
        let now = Instant::now();
        let held: Vec<&str> = self
            .held
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(target, _)| target.as_str())
            .collect();
        if held.is_empty() {
            return false;
        }
        if !founded.every_member_read {
            return true;
        }
        let names_held = |pid: i32| {
            if pid == founded.pid {
                names_held_job(founder_procargs, &held)
            } else {
                names_held_job(view.procargs(pid).as_ref(), &held)
            }
        };
        founded
            .members
            .iter()
            .any(|(pid, member)| member.uid == uid && names_held(*pid))
            || view.coalition_name(coalition).is_none_or(|name| {
                held.iter()
                    .any(|target| target.rsplit('/').next() == Some(name.as_str()))
            })
            || view.tasks(coalition) != founded.before
    }

    // #1557: a hold is never renewed; it ends at its first expiry.
    pub fn hold_until(&mut self, target: &str, until: Instant) {
        if !self.held.contains_key(target) {
            self.scanned.retain(|_, job| job.is_some());
            self.held.insert(target.to_owned(), until);
        }
    }

    pub fn release(&mut self, target: &str) {
        self.held.remove(target);
    }

    #[must_use]
    pub fn held(&self) -> Vec<String> {
        let now = Instant::now();
        let mut held: Vec<String> = self
            .held
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(target, _)| target.clone())
            .collect();
        held.sort();
        held
    }

    pub fn expire(&mut self, now: Instant) -> Vec<String> {
        let mut expired: Vec<String> = self
            .held
            .iter()
            .filter(|(_, until)| **until <= now)
            .map(|(target, _)| target.clone())
            .collect();
        for target in &expired {
            self.held.remove(target);
        }
        expired.sort();
        expired
    }

    // #1557: only the kernel's own task count proves every member exited; a process scan or a failed read never prunes.
    fn prune(&mut self, view: &impl CoalitionView) {
        self.launched
            .retain(|coalition, _| view.tasks(*coalition).and_then(Tasks::live) != Some(0));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrapperRefusal {
    Pending(String),
    Foreign(String),
}

impl std::fmt::Display for WrapperRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending(reason) | Self::Foreign(reason) => f.write_str(reason),
        }
    }
}

/// # Errors
/// `Foreign` once `job` has execed into `target`'s wrapper as `uid` outside launchd's `service_coalition`; `Pending` while it is not readable as that wrapper.
pub fn verify_wrapper(
    view: &impl CoalitionView,
    job: Incarnation,
    target: &str,
    uid: u32,
    service_coalition: u64,
) -> Result<bool, WrapperRefusal> {
    let pid = job.pid;
    let pending = |reason: String| Err(WrapperRefusal::Pending(reason));
    if view.version(pid) != Some(job.version) {
        return pending(format!(
            "job process {pid} is not the incarnation its audit token names"
        ));
    }
    let Some(member) = view.member(pid) else {
        return pending(format!("job process {pid} is unreadable"));
    };
    if member.uid != uid {
        return pending(format!(
            "job process {pid} runs as uid {}, not {uid}",
            member.uid
        ));
    }
    if !member.spawned_by_launchd() {
        return pending(format!(
            "job process {pid} is not a process launchd started"
        ));
    }
    let Some(Procargs { argv, .. }) = view.procargs(pid) else {
        return pending(format!("job process {pid} argv is unreadable"));
    };
    if launchd_target_of_argv(&argv) != Some(target) || job_of_target(target).is_none() {
        return pending(format!("job process {pid} does not run {target}"));
    }
    let Some(coalition) = view.coalition(pid) else {
        return pending(format!("job process {pid} coalition is unreadable"));
    };
    if view.version(pid) != Some(job.version) {
        return pending(format!("job process {pid} changed while it was read"));
    }
    if coalition != service_coalition {
        return Err(WrapperRefusal::Foreign(format!(
            "job process {pid} is in coalition {coalition}, launchd names {service_coalition}"
        )));
    }
    Ok(member.stopped)
}

// #1564: a member whose procargs cannot be read may name a held job, even once it has exited, so its coalition is never cached as unnamed.
fn names_held_job(procargs: Option<&Procargs>, held: &[&str]) -> bool {
    procargs.is_none_or(|Procargs { argv, environment }| {
        launchd_target_of_argv(argv).is_some_and(|target| held.contains(&target))
            || held
                .iter()
                .any(|target| environment.contains(&job_marker(target)))
    })
}

fn job_marker(target: &str) -> String {
    format!(
        "{JOB_MARKER_ENV}={}",
        target.rsplit('/').next().unwrap_or(target)
    )
}

fn job_of_target(target: &str) -> Option<Option<Uuid>> {
    target
        .rsplit('/')
        .next()?
        .strip_prefix(LAUNCHD_JOB_LABEL_PREFIX)
        .map(|id| Uuid::parse_str(id).ok())
}

struct Founded {
    pid: i32,
    member: Member,
    members: Vec<(i32, Member)>,
    before: Option<Tasks>,
    every_member_read: bool,
}

enum ScanAttempt {
    Found(Founded),
    SnapshotMismatch,
    Closed,
}

// #1636: retry bounded full rescans on transient coalition task-count churn before failing closed.
fn coalition_members(view: &impl CoalitionView, coalition: u64, peer: i32) -> Option<Founded> {
    let mut backoff = COALITION_SCAN_BACKOFF;
    coalition_members_with_retry(view, coalition, peer, COALITION_SCAN_ATTEMPTS, || {
        std::thread::sleep(backoff);
        backoff = backoff.saturating_mul(2).min(COALITION_SCAN_MAX_BACKOFF);
    })
}

fn coalition_members_with_retry(
    view: &impl CoalitionView,
    coalition: u64,
    peer: i32,
    max_attempts: usize,
    mut on_retry: impl FnMut(),
) -> Option<Founded> {
    for attempt in 0..max_attempts {
        match scan_coalition_members(view, coalition, peer) {
            ScanAttempt::Found(founded) => return Some(founded),
            ScanAttempt::Closed => return None,
            ScanAttempt::SnapshotMismatch if attempt + 1 < max_attempts => on_retry(),
            ScanAttempt::SnapshotMismatch => return None,
        }
    }
    None
}

// #1557: a live member of this coalition that cannot be read fails closed; an unplaced process matters only if it may be an older member the kernel count does not rule out.
fn scan_coalition_members(view: &impl CoalitionView, coalition: u64, peer: i32) -> ScanAttempt {
    let before = view.tasks(coalition);
    let Some(pids) = view.pids().filter(|pids| pids.contains(&peer)) else {
        return ScanAttempt::Closed;
    };
    let mut members = Vec::new();
    let mut unplaced = Vec::new();
    for pid in pids {
        match view.coalition(pid) {
            Some(id) if id == coalition => match view.member(pid) {
                Some(member) => members.push((pid, member)),
                None if view.exited(pid) => {}
                None => return ScanAttempt::Closed,
            },
            Some(_) => {}
            None if view.exited(pid) => {}
            None => unplaced.push(view.member(pid).map(|member| member.unique_id)),
        }
    }
    let after = view.tasks(coalition);
    let Some(&(pid, member)) = members
        .iter()
        .min_by_key(|(_, member)| member.unique_id)
        .filter(|(_, member)| member.spawned_by_launchd())
    else {
        return ScanAttempt::Closed;
    };
    let member_count = u64::try_from(members.len()).ok();
    let every_member_read =
        before.is_some() && before == after && before.and_then(Tasks::live) == member_count;
    let may_be_older = |unique_id: &Option<u64>| unique_id.is_none_or(|id| id < member.unique_id);
    if every_member_read || !unplaced.iter().any(may_be_older) {
        return ScanAttempt::Found(Founded {
            pid,
            member,
            members,
            before,
            every_member_read,
        });
    }
    // #1639: retry when both task-count reads succeed and either changed or disagree with scanned members (unreaped exit window); fail closed on any missing read.
    match (before, after) {
        (Some(b), Some(a)) if b != a || b.live() != member_count => ScanAttempt::SnapshotMismatch,
        _ => ScanAttempt::Closed,
    }
}

fn founder_of(pid: i32, member: Member, uid: u32, view: &impl CoalitionView) -> Founder {
    if member.uid != uid {
        return Founder::NotJob(None);
    }
    view.procargs(pid).map_or(Founder::Unknown, |procargs| {
        launchd_job_of_argv(&procargs.argv)
            .map_or_else(|| Founder::NotJob(Some(procargs)), Founder::Job)
    })
}

fn launchd_target_of_argv(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|pair| pair[0] == LAUNCHD_JOB_ARG0)
        .map(|pair| pair[1].as_str())
}

#[must_use]
pub fn launchd_job_of_argv(argv: &[String]) -> Option<Option<Uuid>> {
    launchd_target_of_argv(argv).map(|target| job_of_target(target).flatten())
}

/// # Errors
/// See [`verify_wrapper`].
pub fn verify_job_wrapper(
    job: Incarnation,
    target: &str,
    uid: u32,
    service_coalition: u64,
) -> Result<bool, WrapperRefusal> {
    verify_wrapper(&LiveView, job, target, uid, service_coalition)
}

/// # Errors
/// See [`JobCoalitions::launched`]; the caller boots the service out.
pub fn record_launched_job(coalition: u64, target: &str) -> Result<(), String> {
    JOBS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .launched(&LiveView, coalition, target)
}

pub fn hold_job_recovery(target: &str) {
    JOBS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .hold_until(target, Instant::now() + JOB_RECOVERY_HOLD);
}

#[must_use]
pub fn expire_job_recoveries() -> Vec<String> {
    JOBS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .expire(Instant::now())
}

pub fn release_job_recovery(target: &str) {
    JOBS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .release(target);
}

#[must_use]
pub fn held_job_recoveries() -> Vec<String> {
    JOBS.lock().unwrap_or_else(PoisonError::into_inner).held()
}

#[must_use]
fn peer_incarnation(socket: BorrowedFd<'_>) -> Option<Incarnation> {
    let mut token = [0_u32; 8];
    let expected = libc::socklen_t::try_from(std::mem::size_of_val(&token)).ok()?;
    let mut len = expected;
    // SAFETY: getsockopt writes at most `len` bytes into `token`, which holds that many.
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if status != 0 || len != expected {
        return None;
    }
    Some(Incarnation {
        pid: i32::from_ne_bytes(token[5].to_ne_bytes()),
        version: i32::from_ne_bytes(token[7].to_ne_bytes()),
    })
}

#[repr(C, align(8))]
struct SocketFdInfo([u8; SOCKET_FDINFO_SIZE]);

impl SocketFdInfo {
    fn read(pid: i32, fd: i32) -> Option<Self> {
        let mut info = Self([0; SOCKET_FDINFO_SIZE]);
        let size = libc::c_int::try_from(SOCKET_FDINFO_SIZE).ok()?;
        // SAFETY: proc_pidfdinfo writes at most `size` bytes into `info`, which holds that many.
        let written = unsafe {
            libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size)
        };
        (written == size).then_some(info)
    }

    fn word(&self, at: usize) -> Option<u64> {
        Some(u64::from_ne_bytes(self.0.get(at..at + 8)?.try_into().ok()?))
    }

    fn unix_word(&self, at: usize) -> Option<u64> {
        let kind = i32::from_ne_bytes(self.0.get(SOI_KIND..SOI_KIND + 4)?.try_into().ok()?);
        (kind == SOCKINFO_UN)
            .then(|| self.word(at))
            .flatten()
            .filter(|id| *id != 0)
    }

    fn socket(&self) -> Option<u64> {
        self.unix_word(SOI_SO)
    }

    fn connected_to(&self) -> Option<u64> {
        self.unix_word(UNSI_CONN_SO)
    }
}

fn listed_fds(
    mut read: impl FnMut(&mut [libc::proc_fdinfo]) -> libc::c_int,
) -> Option<Vec<libc::proc_fdinfo>> {
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    let mut capacity = FD_LIST_INITIAL;
    loop {
        let mut fds = vec![
            libc::proc_fdinfo {
                proc_fd: -1,
                proc_fdtype: 0,
            };
            capacity
        ];
        let found = usize::try_from(read(&mut fds))
            .ok()
            .filter(|bytes| *bytes > 0)?
            / entry;
        if found < capacity {
            fds.truncate(found);
            return Some(fds);
        }
        if capacity >= MAX_LISTED_FDS {
            return None;
        }
        capacity = capacity.checked_mul(FD_LIST_GROWTH)?;
    }
}

fn descriptors(pid: i32) -> Option<Vec<libc::proc_fdinfo>> {
    listed_fds(|fds| {
        let Ok(bytes) = libc::c_int::try_from(std::mem::size_of_val(fds)) else {
            return -1;
        };
        // SAFETY: proc_pidinfo writes at most `bytes` bytes into `fds`, which holds that many.
        unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                bytes,
            )
        }
    })
}

fn holds_socket(pid: i32, peer_end: u64, own_end: u64) -> bool {
    let Ok(socket) = u32::try_from(libc::PROX_FDTYPE_SOCKET) else {
        return false;
    };
    descriptors(pid).is_some_and(|fds| {
        fds.iter().filter(|fd| fd.proc_fdtype == socket).any(|fd| {
            SocketFdInfo::read(pid, fd.proc_fd).is_some_and(|info| {
                info.socket() == Some(peer_end) && info.connected_to() == Some(own_end)
            })
        })
    })
}

// #1556: LOCAL_PEERTOKEN names whichever process has the peer's last pid when it is read, so only a process holding a socket still paired with ours is the peer.
#[must_use]
fn peer_holder(socket: BorrowedFd<'_>) -> Option<Incarnation> {
    let own = i32::try_from(std::process::id()).ok()?;
    let accepted = SocketFdInfo::read(own, socket.as_raw_fd())?;
    let (own_end, peer_end) = (accepted.socket()?, accepted.connected_to()?);
    let peer = peer_incarnation(socket)?;
    holds_socket(peer.pid, peer_end, own_end).then_some(peer)
}

pub(super) fn of_stream(stream: &tokio::net::UnixStream) -> PeerClass {
    use std::os::fd::AsFd;
    let peer = peer_holder(stream.as_fd());
    let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    classify(peer, own_coalition(), &LiveView, &mut jobs)
}

fn own_coalition() -> Option<&'static DaemonCoalition> {
    static OWN: OnceLock<Option<DaemonCoalition>> = OnceLock::new();
    OWN.get_or_init(|| {
        let exe_dir = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let own = i32::try_from(std::process::id())
            .ok()
            .and_then(|pid| DaemonCoalition::read(&LiveView, pid, exe_dir.as_deref()));
        match &own {
            None => tracing::warn!(
                "rpc peer scope: the daemon's own coalition is unreadable; every socket peer is restricted (#1552)"
            ),
            Some(own) if !own.owned => tracing::info!(
                coalition = own.id,
                "rpc peer scope: the daemon was not started as its own launchd job; only peers outside its process tree in its coalition keep the full surface (#1552)"
            ),
            Some(_) => {}
        }
        own
    })
    .as_ref()
}

pub struct LiveView;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UniqueIdentifierInfo {
    _uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    id_version: i32,
    _reserved2: u32,
    _reserved3: u64,
    _reserved4: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CoalitionInfo {
    ids: [u64; 2],
    _reserved: [u64; 3],
}

fn pidinfo<T: Copy>(pid: i32, flavor: libc::c_int, mut info: T) -> Option<T> {
    let size = libc::c_int::try_from(std::mem::size_of::<T>()).ok()?;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, a plain C struct of that size.
    let written = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size) };
    (written == size).then_some(info)
}

fn short_bsd_info(pid: i32) -> Option<libc::proc_bsdshortinfo> {
    // SAFETY: proc_bsdshortinfo holds only integers and byte arrays, valid when zeroed.
    let zeroed = unsafe { std::mem::zeroed::<libc::proc_bsdshortinfo>() };
    pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO, zeroed)
}

fn unique_identifier(pid: i32) -> Option<UniqueIdentifierInfo> {
    pidinfo(
        pid,
        PROC_PIDUNIQIDENTIFIERINFO,
        UniqueIdentifierInfo::default(),
    )
}

fn procargs_strings(raw: &[u8]) -> Option<(usize, Vec<String>)> {
    let argc = usize::try_from(i32::from_ne_bytes(raw.get(..4)?.try_into().ok()?)).ok()?;
    let rest = raw.get(4..)?;
    let rest = rest.get(rest.iter().position(|byte| *byte == 0)?..)?;
    let rest = rest.get(rest.iter().position(|byte| *byte != 0)?..)?;
    let strings = rest
        .split(|byte| *byte == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    Some((argc, strings))
}

fn parse_procargs(raw: &[u8]) -> Option<Procargs> {
    let (argc, mut argv) = procargs_strings(raw)?;
    let environment = argv
        .get(argc..)?
        .iter()
        .take_while(|variable| !variable.is_empty())
        .cloned()
        .collect();
    argv.truncate(argc);
    Some(Procargs { argv, environment })
}

impl CoalitionView for LiveView {
    fn coalition(&self, pid: i32) -> Option<u64> {
        pidinfo(pid, PROC_PIDCOALITIONINFO, CoalitionInfo::default())
            .map(|info| info.ids[0])
            .filter(|id| *id != 0)
    }

    fn coalition_name(&self, coalition: u64) -> Option<String> {
        // SAFETY: the copy returns an owned XPC object or null for a coalition ID.
        let info = std::ptr::NonNull::new(unsafe { xpc_coalition_copy_info(coalition) })?;
        let info = info.as_ptr();
        // SAFETY: inspect the live object's type before reading dictionary fields and copy its borrowed string before release.
        let name = unsafe {
            if xpc_get_type(info) == &raw const XPC_TYPE_DICTIONARY
                && xpc_dictionary_get_uint64(info, XPC_COALITION_INFO_KEY_CID) == coalition
            {
                let name = xpc_dictionary_get_string(info, XPC_COALITION_INFO_KEY_NAME);
                std::ptr::NonNull::new(name.cast_mut()).and_then(|name| {
                    std::ffi::CStr::from_ptr(name.as_ptr())
                        .to_str()
                        .ok()
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
            } else {
                None
            }
        };
        // SAFETY: release the reference obtained by xpc_coalition_copy_info once, after copying the name.
        unsafe { xpc_release(info) };
        name
    }

    fn version(&self, pid: i32) -> Option<i32> {
        unique_identifier(pid).map(|info| info.id_version)
    }

    fn member(&self, pid: i32) -> Option<Member> {
        let bsd = short_bsd_info(pid)?;
        let unique = unique_identifier(pid)?;
        Some(Member {
            parent: i32::try_from(bsd.pbsi_ppid).ok()?,
            uid: bsd.pbsi_uid,
            unique_id: unique.unique_id,
            spawner_unique_id: unique.parent_unique_id,
            stopped: bsd.pbsi_status == SSTOP,
        })
    }

    fn exe_dir(&self, pid: i32) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let mut buffer = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
        let size = u32::try_from(buffer.len()).ok()?;
        // SAFETY: proc_pidpath writes at most `size` bytes into `buffer`.
        let written = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
        let path = Path::new(std::ffi::OsStr::from_bytes(
            buffer.get(..usize::try_from(written).ok().filter(|len| *len > 0)?)?,
        ));
        path.parent()?.canonicalize().ok()
    }

    fn procargs(&self, pid: i32) -> Option<Procargs> {
        parse_procargs(&procargs_buffer(pid)?)
    }

    fn pids(&self) -> Option<Vec<i32>> {
        // SAFETY: a null buffer asks proc_listallpids only for the current count.
        let estimate = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        complete_list(usize::try_from(estimate).ok()?, |pids| {
            let Ok(bytes) = libc::c_int::try_from(std::mem::size_of_val(pids)) else {
                return -1;
            };
            // SAFETY: proc_listallpids writes at most `bytes` bytes into `pids`.
            unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) }
        })
    }

    fn exited(&self, pid: i32) -> bool {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut record = KinfoProc([0; KINFO_PROC_SIZE]);
        let mut size = KINFO_PROC_SIZE;
        // SAFETY: sysctl writes at most `size` bytes into `record` and stores the length it wrote.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                (&raw mut record).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        status == 0
            && match size {
                0 => true,
                KINFO_PROC_SIZE => record.0[KINFO_PROC_STAT] == SZOMB,
                _ => false,
            }
    }

    fn tasks(&self, coalition: u64) -> Option<Tasks> {
        let mut usage = CoalitionUsage([0; 64]);
        // SAFETY: the kernel copies at most `size_of::<CoalitionUsage>()` bytes into `usage`.
        let status = unsafe {
            coalition_info_resource_usage(
                coalition,
                &raw mut usage,
                std::mem::size_of::<CoalitionUsage>(),
            )
        };
        if status == 0 {
            return Some(Tasks::Counted {
                started: usage.0[0],
                exited: usage.0[1],
            });
        }
        (std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(Tasks::Reaped)
    }
}

#[repr(C, align(8))]
struct KinfoProc([u8; KINFO_PROC_SIZE]);

#[repr(C)]
struct CoalitionUsage([u64; 64]);

unsafe extern "C" {
    #[link_name = "_xpc_type_dictionary"]
    static XPC_TYPE_DICTIONARY: libc::c_void;
    static XPC_COALITION_INFO_KEY_CID: *const libc::c_char;
    static XPC_COALITION_INFO_KEY_NAME: *const libc::c_char;
    fn xpc_coalition_copy_info(id: u64) -> *mut libc::c_void;
    fn xpc_get_type(object: *mut libc::c_void) -> *const libc::c_void;
    fn xpc_dictionary_get_uint64(object: *mut libc::c_void, key: *const libc::c_char) -> u64;
    fn xpc_dictionary_get_string(
        object: *mut libc::c_void,
        key: *const libc::c_char,
    ) -> *const libc::c_char;
    fn xpc_release(object: *mut libc::c_void);

    fn coalition_info_resource_usage(
        coalition: u64,
        usage: *mut CoalitionUsage,
        size: libc::size_t,
    ) -> libc::c_int;
}

// #1557: a list that fits its buffer is the kernel's whole table at one instant; only a full buffer may be truncated.
fn complete_list(
    estimate: usize,
    mut read: impl FnMut(&mut [i32]) -> libc::c_int,
) -> Option<Vec<i32>> {
    let mut capacity = estimate.checked_add(PID_LIST_SLACK)?;
    for _ in 0..PID_LIST_ATTEMPTS {
        let mut pids = vec![0_i32; capacity];
        let found = usize::try_from(read(&mut pids)).ok()?;
        if found < capacity {
            pids.truncate(found);
            return pids.contains(&LAUNCHD).then_some(pids);
        }
        capacity = capacity.checked_mul(2)?;
    }
    None
}

fn procargs_buffer(pid: i32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    sized_read(|buffer| {
        let (old, mut size) = match buffer {
            Some(buffer) => (buffer.as_mut_ptr().cast(), buffer.len()),
            None => (std::ptr::null_mut(), 0),
        };
        // SAFETY: sysctl writes at most `size` bytes into `old` (a null `old` only asks for the size) and stores the length.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                old,
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status == 0 {
            Ok(size)
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO))
        }
    })
}

// #1564: KERN_PROCARGS2 fails with ENOMEM when the process execs a longer argv between the sizing and the reading call.
fn sized_read(
    mut sysctl: impl FnMut(Option<&mut [u8]>) -> Result<usize, libc::c_int>,
) -> Option<Vec<u8>> {
    for _ in 0..PROCARGS_ATTEMPTS {
        let size = sysctl(None).ok().filter(|size| *size > 0)?;
        let mut buffer = vec![0_u8; size];
        match sysctl(Some(&mut buffer)) {
            Ok(written) => {
                buffer.truncate(written);
                return Some(buffer);
            }
            Err(libc::ENOMEM) => {}
            Err(_) => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    const SHARED_COALITION: u64 = 1272;
    const FOUNDER_PID: i32 = 200;
    const PEER_PID: i32 = 202;
    const DAEMON_PID: i32 = 500;
    const TEST_UID: u32 = 501;
    const PEER_VERSION: i32 = 7;

    enum TaskSchedule {
        Scripted(VecDeque<Option<Tasks>>, Option<Tasks>),
        AlwaysChurning(u64),
    }

    struct ChurnView {
        tasks: RefCell<TaskSchedule>,
        scans: Cell<usize>,
        task_reads: Cell<usize>,
        unreadable_member: Option<i32>,
    }

    impl ChurnView {
        fn scripted(sequence: &[Option<Tasks>], fallback: Option<Tasks>) -> Self {
            Self {
                tasks: RefCell::new(TaskSchedule::Scripted(
                    sequence.iter().copied().collect(),
                    fallback,
                )),
                scans: Cell::new(0),
                task_reads: Cell::new(0),
                unreadable_member: None,
            }
        }

        const fn always_churning() -> Self {
            Self {
                tasks: RefCell::new(TaskSchedule::AlwaysChurning(0)),
                scans: Cell::new(0),
                task_reads: Cell::new(0),
                unreadable_member: None,
            }
        }

        const fn own_unowned() -> DaemonCoalition {
            DaemonCoalition {
                id: SHARED_COALITION,
                pid: DAEMON_PID,
                uid: TEST_UID,
                owned: false,
            }
        }

        const fn peer() -> Incarnation {
            Incarnation {
                pid: PEER_PID,
                version: PEER_VERSION,
            }
        }
    }

    impl CoalitionView for ChurnView {
        fn coalition(&self, pid: i32) -> Option<u64> {
            match pid {
                FOUNDER_PID | PEER_PID | DAEMON_PID => Some(SHARED_COALITION),
                _ => None,
            }
        }

        fn coalition_name(&self, _coalition: u64) -> Option<String> {
            None
        }

        fn version(&self, pid: i32) -> Option<i32> {
            (pid == PEER_PID).then_some(PEER_VERSION)
        }

        fn member(&self, pid: i32) -> Option<Member> {
            if self.unreadable_member == Some(pid) {
                return None;
            }
            match pid {
                FOUNDER_PID => Some(Member {
                    parent: LAUNCHD,
                    uid: TEST_UID,
                    unique_id: 200,
                    spawner_unique_id: LAUNCHD_UNIQUE_ID,
                    stopped: false,
                }),
                PEER_PID => Some(Member {
                    parent: FOUNDER_PID,
                    uid: TEST_UID,
                    unique_id: 202,
                    spawner_unique_id: 200,
                    stopped: false,
                }),
                DAEMON_PID => Some(Member {
                    parent: PEER_PID,
                    uid: TEST_UID,
                    unique_id: 500,
                    spawner_unique_id: 202,
                    stopped: false,
                }),
                _ => None,
            }
        }

        fn exe_dir(&self, _pid: i32) -> Option<PathBuf> {
            None
        }

        fn procargs(&self, _pid: i32) -> Option<Procargs> {
            None
        }

        fn pids(&self) -> Option<Vec<i32>> {
            self.scans.set(self.scans.get() + 1);
            // #1636: include opaque root pid 1 so unplaced contains None, matching real macOS.
            Some(vec![LAUNCHD, FOUNDER_PID, PEER_PID, DAEMON_PID])
        }

        fn exited(&self, _pid: i32) -> bool {
            false
        }

        fn tasks(&self, _coalition: u64) -> Option<Tasks> {
            self.task_reads.set(self.task_reads.get() + 1);
            match &mut *self.tasks.borrow_mut() {
                TaskSchedule::Scripted(queue, fallback) => queue.pop_front().unwrap_or(*fallback),
                TaskSchedule::AlwaysChurning(tick) => {
                    let next = *tick;
                    *tick += 1;
                    Some(Tasks::Counted {
                        started: 3 + next,
                        exited: 0,
                    })
                }
            }
        }
    }

    #[test]
    fn coalition_members_returns_members_after_first_attempt_churn_1636() {
        let stable = Some(Tasks::Counted {
            started: 5,
            exited: 2,
        });
        let view = ChurnView::scripted(
            &[
                Some(Tasks::Counted {
                    started: 4,
                    exited: 1,
                }),
                Some(Tasks::Counted {
                    started: 5,
                    exited: 1,
                }),
                stable,
                stable,
            ],
            None,
        );
        let mut retries = 0;
        let Some(founded) = coalition_members_with_retry(
            &view,
            SHARED_COALITION,
            PEER_PID,
            COALITION_SCAN_ATTEMPTS,
            || retries += 1,
        ) else {
            panic!("expected coalition members after retry stabilized");
        };
        assert_eq!(founded.pid, FOUNDER_PID);
        assert_eq!(founded.members.len(), 3);
        assert_eq!(founded.before, stable);
        assert!(founded.every_member_read);
        assert_eq!(view.scans.get(), 2);
        assert_eq!(view.task_reads.get(), 4);
        assert_eq!(retries, 1);

        // #1636: classify recovers to Unrestricted once two-sided task churn settles on retry.
        let classify_view = ChurnView::scripted(
            &[
                Some(Tasks::Counted {
                    started: 4,
                    exited: 1,
                }),
                Some(Tasks::Counted {
                    started: 5,
                    exited: 1,
                }),
                stable,
                stable,
            ],
            None,
        );
        let own = ChurnView::own_unowned();
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &classify_view,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Unrestricted));
        assert_eq!(classify_view.scans.get(), 2);
        assert_eq!(classify_view.task_reads.get(), 4);
    }

    #[test]
    fn coalition_members_fails_closed_after_exact_retry_cap_on_persistent_churn_1636() {
        let view = ChurnView::always_churning();
        let mut retries = 0;
        let result = coalition_members_with_retry(
            &view,
            SHARED_COALITION,
            PEER_PID,
            COALITION_SCAN_ATTEMPTS,
            || retries += 1,
        );
        assert!(result.is_none());
        assert_eq!(view.scans.get(), COALITION_SCAN_ATTEMPTS);
        assert_eq!(view.task_reads.get(), COALITION_SCAN_ATTEMPTS * 2);
        assert_eq!(retries, COALITION_SCAN_ATTEMPTS - 1);

        let classify_view = ChurnView::always_churning();
        let own = ChurnView::own_unowned();
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &classify_view,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Worker));
        assert_eq!(classify_view.scans.get(), COALITION_SCAN_ATTEMPTS);

        // #1639: a both-Some equal-snapshot count mismatch retries, recovers once the count settles, and fails closed at COALITION_SCAN_ATTEMPTS when persistent.
        let count_mismatch = Some(Tasks::Counted {
            started: 4,
            exited: 0,
        });
        let resolved = Some(Tasks::Counted {
            started: 4,
            exited: 1,
        });
        let recover_view =
            ChurnView::scripted(&[count_mismatch, count_mismatch, resolved, resolved], None);
        let mut recover_retries = 0;
        let Some(founded) = coalition_members_with_retry(
            &recover_view,
            SHARED_COALITION,
            PEER_PID,
            COALITION_SCAN_ATTEMPTS,
            || recover_retries += 1,
        ) else {
            panic!("expected equal-snapshot count mismatch to recover after retry");
        };
        assert_eq!(founded.pid, FOUNDER_PID);
        assert_eq!(founded.members.len(), 3);
        assert_eq!(founded.before, resolved);
        assert!(founded.every_member_read);
        assert_eq!(recover_view.scans.get(), 2);
        assert_eq!(recover_view.task_reads.get(), 4);
        assert_eq!(recover_retries, 1);

        let recover_classify =
            ChurnView::scripted(&[count_mismatch, count_mismatch, resolved, resolved], None);
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &recover_classify,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Unrestricted));
        assert_eq!(recover_classify.scans.get(), 2);
        assert_eq!(recover_classify.task_reads.get(), 4);

        let persistent_view = ChurnView::scripted(&[], count_mismatch);
        let mut persistent_retries = 0;
        assert!(
            coalition_members_with_retry(
                &persistent_view,
                SHARED_COALITION,
                PEER_PID,
                COALITION_SCAN_ATTEMPTS,
                || persistent_retries += 1,
            )
            .is_none()
        );
        assert_eq!(persistent_view.scans.get(), COALITION_SCAN_ATTEMPTS);
        assert_eq!(
            persistent_view.task_reads.get(),
            COALITION_SCAN_ATTEMPTS * 2
        );
        assert_eq!(persistent_retries, COALITION_SCAN_ATTEMPTS - 1);

        let persistent_classify = ChurnView::scripted(&[], count_mismatch);
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &persistent_classify,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Worker));
        assert_eq!(persistent_classify.scans.get(), COALITION_SCAN_ATTEMPTS);
        assert_eq!(
            persistent_classify.task_reads.get(),
            COALITION_SCAN_ATTEMPTS * 2
        );
    }

    #[test]
    fn coalition_members_stable_first_attempt_returns_immediately_1636() {
        let steady = Some(Tasks::Counted {
            started: 3,
            exited: 0,
        });
        let view = ChurnView::scripted(&[], steady);
        let mut retries = 0;
        let Some(founded) = coalition_members_with_retry(
            &view,
            SHARED_COALITION,
            PEER_PID,
            COALITION_SCAN_ATTEMPTS,
            || retries += 1,
        ) else {
            panic!("expected coalition members on steady first attempt");
        };
        assert_eq!(founded.pid, FOUNDER_PID);
        assert_eq!(founded.members.len(), 3);
        assert_eq!(founded.before, steady);
        assert!(founded.every_member_read);
        assert_eq!(view.scans.get(), 1);
        assert_eq!(view.task_reads.get(), 2);
        assert_eq!(retries, 0);

        let classify_view = ChurnView::scripted(&[], steady);
        let own = ChurnView::own_unowned();
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &classify_view,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Unrestricted));
        assert_eq!(classify_view.scans.get(), 1);
    }

    #[test]
    fn coalition_members_does_not_retry_eperm_or_missing_counts_1636() {
        let steady = Some(Tasks::Counted {
            started: 3,
            exited: 0,
        });
        let mut eperm_view = ChurnView::scripted(&[], steady);
        eperm_view.unreadable_member = Some(DAEMON_PID);
        assert!(coalition_members(&eperm_view, SHARED_COALITION, PEER_PID).is_none());
        assert_eq!(eperm_view.scans.get(), 1);

        let uncounted_view = ChurnView::scripted(&[], None);
        assert!(coalition_members(&uncounted_view, SHARED_COALITION, PEER_PID).is_none());
        assert_eq!(uncounted_view.scans.get(), 1);
    }

    #[test]
    fn coalition_members_does_not_retry_some_then_none_task_read_1639() {
        let steady = Some(Tasks::Counted {
            started: 3,
            exited: 0,
        });
        // #1639: a failed second task-count read must fail closed immediately instead of retrying into Unrestricted.
        let view = ChurnView::scripted(&[steady, None, steady, steady], steady);
        let mut retries = 0;
        assert!(
            coalition_members_with_retry(
                &view,
                SHARED_COALITION,
                PEER_PID,
                COALITION_SCAN_ATTEMPTS,
                || retries += 1,
            )
            .is_none()
        );
        assert_eq!(view.scans.get(), 1);
        assert_eq!(view.task_reads.get(), 2);
        assert_eq!(retries, 0);

        let classify_view = ChurnView::scripted(&[steady, None, steady, steady], steady);
        let own = ChurnView::own_unowned();
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &classify_view,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Worker));
        assert_eq!(classify_view.scans.get(), 1);
        assert_eq!(classify_view.task_reads.get(), 2);
    }

    #[test]
    fn coalition_members_does_not_retry_none_then_some_task_read_1639() {
        let steady = Some(Tasks::Counted {
            started: 3,
            exited: 0,
        });
        // #1639: a failed first task-count read must fail closed immediately instead of retrying into Unrestricted.
        let view = ChurnView::scripted(&[None, steady, steady, steady], steady);
        let mut retries = 0;
        assert!(
            coalition_members_with_retry(
                &view,
                SHARED_COALITION,
                PEER_PID,
                COALITION_SCAN_ATTEMPTS,
                || retries += 1,
            )
            .is_none()
        );
        assert_eq!(view.scans.get(), 1);
        assert_eq!(view.task_reads.get(), 2);
        assert_eq!(retries, 0);

        let classify_view = ChurnView::scripted(&[None, steady, steady, steady], steady);
        let own = ChurnView::own_unowned();
        let class = classify(
            Some(ChurnView::peer()),
            Some(&own),
            &classify_view,
            &mut JobCoalitions::default(),
        );
        assert_eq!(class, PeerClass::Scope(PeerScope::Worker));
        assert_eq!(classify_view.scans.get(), 1);
        assert_eq!(classify_view.task_reads.get(), 2);
    }
}
