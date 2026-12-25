//! The one persistent, daemon-owned Cargo target for manager release builds
//! (#1218).
//!
//! * **Who.** Only a `build` job with `release=true` owned by a manager
//!   ([`uses_release_target`]). Worker and dev builds keep their per-sandbox
//!   target (#1090). A guard-only verification member build also keeps its
//!   source sandbox's target (#922): sequential source builds must preserve
//!   each source's executable for no-build guards. Deploy member builds still
//!   share the release target and its registry dependencies.
//! * **Serialization.** The directory carries the same job admission lock
//!   (`.seed-job-admission.lock`) every Linux build unit holds exclusively for
//!   its whole run, so two builds never share the target at once. Cargo's own
//!   `release/.cargo-lock` is the fallback where no admission lock exists.
//! * **Bounded.** [`enforce_size_cap`] runs before each release build and
//!   reclaims the target's Cargo output when it exceeds
//!   [`RELEASE_TARGET_MAX_BYTES`] (#1894). It deletes only the known Cargo
//!   layout ([`CARGO_OUTPUT`]); any other entry (a manager state file, a
//!   fixture checkout), any known entry that holds a nested Git repository, and
//!   the whole target while a process has its cwd, root, exe or an open file
//!   there, are retained.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use rsi_common::agent_jobs::{BuildCommand, JobParams};

use crate::shared_target_prune::try_lock_exclusive;

#[cfg(unix)]
mod cleanup;
#[cfg(unix)]
use cleanup::reclaim_probe_incremental_with;
#[cfg(unix)]
mod queue;
#[cfg(unix)]
use queue::enforce_queue_size_cap_with;

#[cfg(not(unix))]
mod cleanup {
    use super::*;

    pub(super) type Root = PathBuf;

    pub(super) fn open(path: &Path) -> io::Result<Option<Root>> {
        Ok(path.is_dir().then(|| path.to_owned()))
    }

    pub(super) fn admit(
        path: &Path,
        _: &Root,
        profiles: &[&str],
    ) -> io::Result<Option<Vec<FileLock>>> {
        let Some(admission) = take_admission(path)? else {
            return Ok(None);
        };
        let mut locks = vec![admission];
        for profile in profiles {
            let Some(lock) = lock_probe(&path.join(profile).join(".cargo-lock"))? else {
                return Ok(None);
            };
            locks.extend(lock);
        }
        Ok(Some(locks))
    }

    pub(super) fn measure(root: &Root) -> io::Result<Option<u64>> {
        Ok(super::measure(root, MAX_SCAN_ENTRIES))
    }

    pub(super) fn process_held(root: &Root) -> bool {
        held_by_process(root)
    }

    pub(super) use super::{remove_build_dirs, remove_contents};
}

pub use rsid_core::build_volume::{
    check_release_target, prepare_release_target, release_target_dir_in,
};
/// Size above which the whole target is reclaimed before the next build. A
/// warm release target of this workspace is far below it.
pub const RELEASE_TARGET_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Directory entries one size measurement may visit; a larger tree is treated
/// as over the cap.
pub const MAX_SCAN_ENTRIES: u64 = 2_000_000;
/// Build admission lock: held exclusively by a Linux build unit for its run.
pub const ADMISSION_LOCK: &str = ".seed-job-admission.lock";
/// The shard runner's artifact lock, held shared by every job in the target.
pub const ARTIFACT_LOCK: &str = ".rsid-test-shards.lock";
/// #1267: a scoped_test run owns its sandbox target for its whole run.
pub const SCOPED_LOCK: &str = ".rsi-scoped-compiled";
/// Shared for a whole lander run; exclusive for outer queue-cache reclaim.
/// Separate from job admission: a landing job may already hold that lock.
pub const QUEUE_CACHE_LOCK: &str = ".rsi-tmp/.rsi-queue-cache.lock";
/// A queue guard cache (`repo-guard-checkouts/<cksum>`) with no write for this
/// long is emptied at a gate boundary even under the cap (#5636): each checkout
/// path keys its own cache, so those of retired private checkouts pile up.
pub const GUARD_TARGET_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Bound on the standalone Cargo targets nested in a queue target (the desktop
/// lane's `desktop-tauri/debug/`, #5636), counted apart from the main cap so a
/// legitimately large one cannot empty the lander's main cache every gate.
pub const STANDALONE_TARGET_MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// Entries a reclaim keeps: the lock files the build units flock on.
const KEPT: [&str; 3] = [ADMISSION_LOCK, ARTIFACT_LOCK, SCOPED_LOCK];
/// The only top-level entries a reclaim may delete: what Cargo itself writes
/// for a host build. Anything else is unknown content and is retained.
pub const CARGO_OUTPUT: [&str; 7] = [
    "release",
    "debug",
    "doc",
    "tmp",
    "package",
    ".rustc_info.json",
    "CACHEDIR.TAG",
];
/// Directory entries one nested-repository search may visit per entry.
const MAX_GIT_SCAN: u64 = 2_000_000;

/// A manager's release build shares the persistent target, except a single
/// guard verification member. That output belongs to its source sandbox and
/// follows the sandbox's existing build locks, custody and target reclaim.
#[must_use]
pub fn uses_release_target(params: &JobParams, owner_is_manager: bool) -> bool {
    owner_is_manager
        && matches!(params, JobParams::Build(build) if build.release
            && !matches!(build.release_members.as_slice(), [member]
                if member.package == "rsi-repo-guards"
                    && member.bins == ["seed-repo-guard"]))
}

/// # Errors
/// The refusal text (`field: fix`) when `params` is a manager's package-scoped
/// or workspace release build.
pub fn refuse_per_member_release(params: &JobParams, owner_is_manager: bool) -> Result<(), String> {
    let JobParams::Build(build) = params else {
        return Ok(());
    };
    if !owner_is_manager || !build.release || !build.release_members.is_empty() {
        return Ok(());
    }
    if build.package.is_some() {
        return Err(
            "params.package: a manager's per-package release build cannot stage a deploy: \
             the shared release target keeps only the last members' binaries. Submit one \
             build with command:\"build\", release:true, sha and \
             release_members:[{package,bins},...] (omit package, bins and workspace) \
             instead; see rsi-repo.md \"Deploys\""
                .into(),
        );
    }
    if build.workspace && build.command == BuildCommand::Build {
        return Err(
            "params.workspace: a manager's workspace release build cannot stage a deploy: \
             Cargo unifies rsi-repo-guards' serde_json/preserve_order into rsid. Submit one \
             build with command:\"build\", release:true, sha and \
             release_members:[{package,bins},...] (omit package, bins and workspace) \
             instead; see rsi-repo.md \"Deploys\""
                .into(),
        );
    }
    Ok(())
}

/// The target directory one job builds in: the shared release target for a
/// manager deploy build, else the `scoped` per-worktree directory (including
/// guard-only verification).
#[must_use]
pub fn select_job_target(
    params: &JobParams,
    owner_is_manager: bool,
    scoped: PathBuf,
    data_dir: &Path,
) -> PathBuf {
    if uses_release_target(params, owner_is_manager) {
        release_target_dir_in(data_dir)
    } else {
        scoped
    }
}

/// True while a build holds the target: its admission lock or Cargo's own
/// build lock cannot be taken. A target that does not exist is idle. The
/// sweep must keep a busy target.
///
/// # Errors
/// An I/O error other than a held lock.
pub fn is_busy(dir: &Path) -> io::Result<bool> {
    Ok(lock_probe(&dir.join(ADMISSION_LOCK))?.is_none()
        || lock_probe(&dir.join(SCOPED_LOCK))?.is_none()
        || lock_probe(&dir.join("release").join(".cargo-lock"))?.is_none())
}

/// #9294: unlocks the open file description on drop so a forked sibling cannot keep the flock held.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    pub(crate) fn new(file: File) -> Self {
        Self(file)
    }

    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self.0.metadata()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Try to take `path`'s lock without creating it. `Ok(None)` means another
/// holder has it; `Ok(Some(None))` means the file is absent (nothing holds
/// it); `Ok(Some(Some(file)))` holds the lock until the file drops.
pub fn lock_probe(path: &Path) -> io::Result<Option<Option<FileLock>>> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(None)),
        Err(error) => return Err(error),
    };
    Ok(try_lock_exclusive(&file)?.then_some(Some(FileLock::new(file))))
}

/// What [`enforce_size_cap`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapOutcome {
    /// The target does not exist yet.
    Absent,
    /// A build holds the target; nothing was measured or removed.
    Busy,
    /// Within the cap.
    WithinCap { bytes: u64 },
    /// Over the cap; the known Cargo output was removed. `retained` counts the
    /// top-level entries kept as unknown or as holding nested Git work.
    Reclaimed { bytes: u64, retained: usize },
    /// Over the cap, but a process holds the target by path; nothing removed.
    Held { bytes: u64 },
    /// Within the cap, but `pruned` queue guard caches idle for
    /// [`GUARD_TARGET_IDLE`] were emptied (#5636).
    IdleGuardsPruned { bytes: u64, pruned: usize },
    /// The cap held, but standalone nested Cargo targets (`desktop-tauri/debug/`)
    /// held more than [`STANDALONE_TARGET_MAX_BYTES`] (or the cap, if lower) and
    /// were emptied (#5636). `bytes` is what they held.
    StandalonePruned { bytes: u64 },
}

/// Reclaim the Cargo output of `dir` when it holds more than `cap` bytes,
/// while holding its admission lock so no build starts mid-removal. A busy or
/// process-held target is left alone and unknown or Git-bearing entries are
/// retained; the next release build retries.
///
/// # Errors
/// An I/O error measuring or removing.
pub fn enforce_size_cap(dir: &Path, cap: u64) -> io::Result<CapOutcome> {
    enforce_size_cap_with_probes(
        dir,
        cap,
        |root| cleanup::admit(dir, root, &["release"]),
        cleanup::process_held,
    )
}

/// Exercise the real cap measurement and removal with fixture-owned occupancy.
/// A parallel test's fork can inherit the admission descriptor, so even a
/// private target must not consult host locks or `/proc` in content tests.
///
/// # Errors
/// An I/O error measuring or removing.
#[cfg(any(test, feature = "test-seam"))]
pub fn enforce_size_cap_for_test(
    dir: &Path,
    cap: u64,
    busy: bool,
    process_held: bool,
) -> io::Result<CapOutcome> {
    enforce_size_cap_with_probes(dir, cap, |_| Ok((!busy).then_some(())), |_| process_held)
}

fn enforce_size_cap_with_probes<H>(
    dir: &Path,
    cap: u64,
    admit: impl FnOnce(&cleanup::Root) -> io::Result<Option<H>>,
    process_held: impl FnOnce(&cleanup::Root) -> bool,
) -> io::Result<CapOutcome> {
    let Some(root) = cleanup::open(dir)? else {
        return Ok(CapOutcome::Absent);
    };
    let Some(_admission) = admit(&root)? else {
        return Ok(CapOutcome::Busy);
    };
    let bytes = cleanup::measure(&root)?.unwrap_or(u64::MAX);
    if bytes <= cap {
        return Ok(CapOutcome::WithinCap { bytes });
    }
    if process_held(&root) {
        return Ok(CapOutcome::Held { bytes });
    }
    let retained = cleanup::remove_contents(&root)?;
    Ok(CapOutcome::Reclaimed { bytes, retained })
}

/// Bound the merge queue's outer Cargo cache and its checkout-specific guard
/// caches (#5636). Call only at a gate boundary, after deciding whether to
/// adopt an existing run. Every lander holds [`lease_queue_target`] across its
/// whole run, so a parallel lane between Cargo commands keeps the cache too.
///
/// Reuses the release target's known-output and nested-Git retain rules, and
/// also charges custom Cargo profile directories (`desktop-tauri/`: any real
/// directory holding a `.fingerprint`). A standalone Cargo target nested in the
/// queue target (`desktop-tauri/debug/`, the desktop lane's own
/// `CARGO_TARGET_DIR`) is bounded apart by [`STANDALONE_TARGET_MAX_BYTES`] (or
/// `cap`, if lower), so a large one never empties the main cache; over the
/// main cap it goes with it. Warm slots, private lander workspaces,
/// unknown files and source work are excluded from the budget and retained. A
/// guard cache with no write for [`GUARD_TARGET_IDLE`] is emptied even under
/// the cap: each private checkout path keys a new one, so dead ones pile up.
/// Admission and Cargo lock inodes survive; all
/// locks are held until removal finishes. A gate may exceed the cap while it
/// runs; the next boundary returns its unused cache, never live build output.
///
/// # Errors
/// An unsafe target path or an I/O error inspecting/removing its output.
pub fn enforce_queue_size_cap(dir: &Path, cap: u64) -> io::Result<CapOutcome> {
    enforce_queue_size_cap_with(
        dir,
        cap,
        cleanup::process_held,
        std::time::SystemTime::now(),
    )
}

/// Resolve the lander's configured target without reading the process environment.
///
/// # Errors
/// A missing, unavailable, non-directory or system-temporary target.
pub fn validate_lander_target(configured: Option<OsString>) -> Result<PathBuf, String> {
    let configured = configured.ok_or_else(|| {
        "CARGO_TARGET_DIR must point to the current session's existing sandbox target directory"
            .to_string()
    })?;
    let path = PathBuf::from(configured)
        .canonicalize()
        .map_err(|error| format!("CARGO_TARGET_DIR is unavailable: {error}"))?;
    if !path.is_dir() {
        return Err("CARGO_TARGET_DIR must be an existing directory".into());
    }
    let temp = std::env::temp_dir()
        .canonicalize()
        .map_err(|error| format!("cannot resolve the system temporary directory: {error}"))?;
    if path.starts_with(&temp) {
        return Err("CARGO_TARGET_DIR must not be inside the system temporary directory".into());
    }
    Ok(path)
}

/// Lease only the daemon-owned queue target, using the lander's explicit marker.
/// A manual sandbox landing must not create new files in its source checkout.
///
/// # Errors
/// An I/O error acquiring a requested whole-gate cache lease.
pub fn lease_lander_queue_target(
    dir: &Path,
    queue_cache_marker: Option<OsString>,
) -> Result<Option<FileLock>, String> {
    if queue_cache_marker.is_some_and(|value| value == "1") {
        lease_queue_target(dir)
            .map(Some)
            .map_err(|error| format!("cannot lease the lander Cargo cache: {error}"))
    } else {
        Ok(None)
    }
}

/// Hold the outer queue cache across all commands of a lander, including idle
/// gaps and daemon restarts. Shared leases let independent lanes gate together;
/// reclaim's exclusive cache lock waits for all of them to finish.
///
/// # Errors
/// An I/O error opening or locking the target's cache lease file.
pub fn lease_queue_target(dir: &Path) -> io::Result<FileLock> {
    let lease = open_queue_cache_lock(dir)?;
    lease.lock_shared()?;
    Ok(FileLock::new(lease))
}

fn open_queue_cache_lock(dir: &Path) -> io::Result<File> {
    let scratch = dir.join(".rsi-tmp");
    match fs::create_dir(&scratch) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !fs::symlink_metadata(scratch)?.is_dir() {
        return Err(io::Error::other("queue scratch is not a real directory"));
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(QUEUE_CACHE_LOCK))
}

#[cfg(not(unix))]
fn enforce_queue_size_cap_with(
    _: &Path,
    _: u64,
    _: impl FnOnce(&cleanup::Root) -> bool,
    _: std::time::SystemTime,
) -> io::Result<CapOutcome> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "queue cleanup requires directory handles",
    ))
}

/// Empty the target for the stray-target sweep, refusing while a build holds
/// it. Returns false when it was busy or absent.
///
/// # Errors
/// An I/O error removing.
pub fn reclaim_contents(dir: &Path) -> io::Result<bool> {
    let Some(root) = cleanup::open(dir)? else {
        return Ok(false);
    };
    let Some(_admission) = cleanup::admit(dir, &root, &["release"])? else {
        return Ok(false);
    };
    if cleanup::process_held(&root) {
        return Ok(false);
    }
    cleanup::remove_contents(&root)?;
    Ok(true)
}

/// What [`reclaim_build_output`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputReclaim {
    /// The target does not exist.
    Absent,
    /// A build or another process holds the target; nothing was removed.
    Busy,
    /// Its build output was removed. `bytes` is what the target held before
    /// (`None` when it was too large to measure).
    Reclaimed { bytes: Option<u64> },
}

/// #2176: empty a daemon-owned registered Cargo target after a run, so its
/// disk returns: every directory in it (profiles, `tmp`, tool subtargets) is
/// removed while its admission lock is held, and its regular files (the
/// allocation record, `CACHEDIR.TAG`, `.rustc_info.json`, the lock files) are
/// kept so the registered allocation stays valid for the next run. A busy or
/// process-held target is left alone.
///
/// # Errors
/// An I/O error removing.
pub fn reclaim_build_output(dir: &Path) -> io::Result<OutputReclaim> {
    let Some(root) = cleanup::open(dir)? else {
        return Ok(OutputReclaim::Absent);
    };
    let Some(_admission) = cleanup::admit(dir, &root, &["debug", "release"])? else {
        return Ok(OutputReclaim::Busy);
    };
    if cleanup::process_held(&root) {
        return Ok(OutputReclaim::Busy);
    }
    let bytes = cleanup::measure(&root)?;
    cleanup::remove_build_dirs(&root)?;
    Ok(OutputReclaim::Reclaimed { bytes })
}

#[cfg(not(unix))]
fn remove_build_dirs(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // `.rsi-tmp` is a sandbox's harness TMPDIR (scripts/clean-target keeps
        // it); removing it would fail the running call's output file.
        if entry.file_type()?.is_dir() && entry.file_name() != ".rsi-tmp" {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// #5636: remove the Cargo `incremental/` sessions of a compile-probe target.
/// The probe builds with `CARGO_INCREMENTAL=0`, so nothing reads them; the ones
/// left from before that setting pile up (8.3 GiB in a day) and a busy probe
/// target never goes idle long enough for the whole-target reclaim. Only the
/// children of `debug/incremental` and `release/incremental` go, never the
/// compiled output the probe still reuses. Live-use proof is the one
/// [`reclaim_build_output`] uses: the admission lock, both profiles' Cargo
/// locks and no process holding the target; any of them keeps everything.
/// `Absent` when there is nothing to remove (no lock file is created then).
///
/// # Errors
/// An I/O error measuring or removing.
pub fn reclaim_probe_incremental(dir: &Path) -> io::Result<OutputReclaim> {
    reclaim_probe_incremental_with(dir, cleanup::process_held)
}

#[cfg(not(unix))]
fn reclaim_probe_incremental_with(
    _: &Path,
    _: impl FnOnce(&cleanup::Root) -> bool,
) -> io::Result<OutputReclaim> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "probe cleanup requires directory handles",
    ))
}

/// Take (creating if needed) the exclusive admission lock; `None` if held.
pub fn take_admission(dir: &Path) -> io::Result<Option<FileLock>> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(ADMISSION_LOCK))?;
    Ok(try_lock_exclusive(&file)?.then_some(FileLock::new(file)))
}

/// Remove the known Cargo output of `dir`, keeping the lock files, unknown
/// entries and any entry that contains a nested Git repository. Returns how
/// many top-level entries were retained for those reasons.
#[cfg(not(unix))]
fn remove_contents(dir: &Path) -> io::Result<usize> {
    let mut retained = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if KEPT.iter().any(|kept| name == *kept) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        let known = CARGO_OUTPUT.iter().any(|known| name == *known);
        if !known || (kind.is_dir() && contains_git(&path)) {
            retained += 1;
            continue;
        }
        if kind.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(retained)
}

/// True when a Git repository (a `.git` entry) sits anywhere under `dir`, or
/// the search cannot finish; symlinks are not followed.
#[cfg(not(unix))]
fn contains_git(dir: &Path) -> bool {
    let mut seen = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            seen += 1;
            if seen > MAX_GIT_SCAN || entry.file_name() == ".git" {
                return true;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }
    false
}

/// True when some process has its cwd, root, exe or an open descriptor under
/// `dir`, other than this daemon itself (which holds only the admission lock).
/// Linux only; elsewhere the build locks are the only proof. A process that
/// exited mid-scan or belongs to another user cannot be one of ours.
#[cfg(target_os = "linux")]
pub fn held_by_process(dir: &Path) -> bool {
    let Ok(dir) = fs::canonicalize(dir) else {
        return true;
    };
    let Ok(procs) = fs::read_dir("/proc") else {
        return true;
    };
    let under = |link: PathBuf| fs::read_link(link).is_ok_and(|target| target.starts_with(&dir));
    let own = std::process::id().to_string();
    procs.flatten().any(|proc| {
        let name = proc.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name != own && name.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        let base = proc.path();
        ["cwd", "root", "exe"]
            .iter()
            .any(|name| under(base.join(name)))
            || fs::read_dir(base.join("fd"))
                .is_ok_and(|fds| fds.flatten().any(|fd| under(fd.path())))
    })
}

#[cfg(not(target_os = "linux"))]
pub fn held_by_process(_dir: &Path) -> bool {
    false
}

/// Total file bytes under `dir` (symlinks not followed); `None` once more than
/// `max_entries` entries were visited.
pub fn measure(dir: &Path, max_entries: u64) -> Option<u64> {
    let mut seen = 0u64;
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > max_entries {
                return None;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::agent_jobs::{BuildCommand, BuildJobParams};

    fn build(release: bool) -> JobParams {
        JobParams::Build(BuildJobParams {
            release_members: Vec::new(),
            command: BuildCommand::Build,
            package: None,
            workspace: true,
            all_targets: false,
            release,
            no_default_features: false,
            features: Vec::new(),
            shards: Vec::new(),
            bins: Vec::new(),
            cpu_quota_percent: None,
            sha: None,
        })
    }

    #[test]
    fn a_managers_per_package_release_build_is_refused_and_points_to_release_members() {
        let with = |release: bool, package: Option<&str>, members: bool| {
            let JobParams::Build(mut p) = build(release) else {
                unreachable!()
            };
            p.workspace = package.is_none();
            p.package = package.map(str::to_string);
            if members {
                p.release_members = vec![rsi_common::agent_jobs::ReleaseBuildMember {
                    package: "rsid".into(),
                    bins: vec!["rsid".into()],
                }];
                p.package = None;
            }
            JobParams::Build(p)
        };
        let refused = refuse_per_member_release(&with(true, Some("rsid"), false), true)
            .expect_err("a manager's package release build is refused");
        assert!(refused.contains("release_members"), "{refused}");
        // The aggregate request, a dev build and a worker's own release build
        // are unaffected.
        assert!(refuse_per_member_release(&with(true, None, true), true).is_ok());
        assert!(refuse_per_member_release(&with(false, Some("rsid"), false), true).is_ok());
        assert!(refuse_per_member_release(&with(true, Some("rsid"), false), false).is_ok());
    }

    #[test]
    fn a_managers_workspace_release_build_is_refused_and_points_to_release_members() {
        let workspace = |release: bool, command: BuildCommand| {
            let JobParams::Build(mut p) = build(release) else {
                unreachable!()
            };
            p.command = command;
            JobParams::Build(p)
        };
        let refused = refuse_per_member_release(&workspace(true, BuildCommand::Build), true)
            .expect_err("a manager's workspace release build is refused");
        assert!(refused.contains("release_members"), "{refused}");
        assert!(refused.contains("params.workspace"), "{refused}");
        // Dev builds, check builds and a worker's workspace release build stay
        // allowed.
        assert!(refuse_per_member_release(&workspace(false, BuildCommand::Build), true).is_ok());
        assert!(refuse_per_member_release(&workspace(true, BuildCommand::Check), true).is_ok());
        assert!(refuse_per_member_release(&workspace(true, BuildCommand::Build), false).is_ok());
    }

    #[test]
    fn manager_release_builds_use_the_shared_target_and_everything_else_its_own() {
        let data = Path::new("/home/op/.rsi");
        let scoped = PathBuf::from("/sandbox/a/target");
        let shared = data.join("staging/release-target");
        let pick =
            |params: &JobParams, manager| select_job_target(params, manager, scoped.clone(), data);
        let (release, dev) = (build(true), build(false));
        assert_eq!(pick(&release, true), shared);
        // A worker's release build and any dev build stay in the sandbox.
        assert_eq!(pick(&release, false), scoped);
        assert_eq!(pick(&dev, true), scoped);
        assert_eq!(pick(&dev, false), scoped);
        // Only builds: a manager's landing job is never redirected.
        let landing = JobParams::Landing(rsi_common::agent_jobs::LandingJobParams {
            accepted: "a".repeat(40),
            test_filters: Vec::new(),
        });
        assert_eq!(pick(&landing, true), scoped);
    }

    #[test]
    fn the_release_target_sits_under_the_deploy_staging_root() {
        let data = Path::new("/home/op/.rsi");
        assert!(release_target_dir_in(data).starts_with(data.join("staging")));
    }

    fn fill(dir: &Path, bytes: usize) {
        fs::create_dir_all(dir.join("release/deps")).unwrap();
        fs::write(dir.join("release/deps/libbig.rlib"), vec![7u8; bytes]).unwrap();
        fs::write(dir.join(ADMISSION_LOCK), b"").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cap_cleans_only_the_admitted_root() {
        let fixture = tempfile::tempdir().unwrap();
        let alias = fixture.path().join("alias");
        std::os::unix::fs::symlink(fixture.path(), &alias).unwrap();
        assert_eq!(
            enforce_size_cap(&alias, u64::MAX).unwrap(),
            CapOutcome::Absent
        );
        check_relocated_target(Path::new(""), |target| {
            assert_eq!(cleanup::remove_contents(target).unwrap(), 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn build_output_cleans_only_the_admitted_target() {
        let fixture = tempfile::tempdir().unwrap();
        let alias = fixture.path().join("alias");
        std::os::unix::fs::symlink(fixture.path(), &alias).unwrap();
        assert_eq!(reclaim_build_output(&alias).unwrap(), OutputReclaim::Absent);
        check_relocated_target(Path::new("target"), |target| {
            cleanup::remove_build_dirs(target).unwrap();
        });
    }

    #[cfg(unix)]
    fn check_relocated_target(relative: &Path, remove: impl FnOnce(&File)) {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().join("current");
        let original = fixture.path().join("original");
        let neighbour = fixture.path().join("neighbour");
        let target = parent.join(relative);
        fill(&target, 8);
        fill(&neighbour.join(relative), 13);
        let root = crate::target_directory::open_target(&target)
            .unwrap()
            .unwrap();
        let _hold = cleanup::admit(&target, &root, &["release"])
            .unwrap()
            .unwrap();
        fs::rename(&parent, &original).unwrap();
        fs::rename(&neighbour, &parent).unwrap();
        remove(&root);
        assert_eq!(
            fs::read(target.join("release/deps/libbig.rlib")).unwrap(),
            [7; 13]
        );
        let original = original.join(relative);
        assert!(original.join(ADMISSION_LOCK).is_file());
        assert!(!original.join("release").exists());
    }

    #[cfg(unix)]
    #[test]
    fn queue_removal_uses_the_admitted_root_8547() {
        check_cleanup_identity(Path::new(""), false);
        check_cleanup_identity(Path::new("target"), false);
    }

    #[cfg(unix)]
    #[test]
    fn probe_removal_uses_the_admitted_ancestor_8547() {
        check_cleanup_identity(Path::new("target"), true);
        check_cleanup_identity(Path::new(""), true);
    }

    #[cfg(unix)]
    fn check_cleanup_identity(relative: &Path, probe: bool) {
        use std::os::unix::fs::MetadataExt;

        let fixture = tempfile::tempdir().unwrap();
        let current = fixture.path().join("current");
        let neighbour = fixture.path().join("neighbour");
        let moved = fixture.path().join("moved");
        let entry = "debug/incremental/session";
        for (parent, byte) in [(&current, 1), (&neighbour, 2)] {
            let profile = parent.join(relative).join("debug");
            fs::create_dir_all(profile.join("incremental")).unwrap();
            fs::write(profile.join("incremental/session"), [byte]).unwrap();
            fs::write(profile.join(".cargo-lock"), []).unwrap();
            if !probe {
                fill(&parent.join(relative).join("repo-guard-checkouts/321"), 3);
                standalone(&parent.join(relative), 5);
            }
        }
        let target = current.join(relative);
        let identity = target.metadata().unwrap();
        let cargo = target.join("debug/.cargo-lock").metadata().unwrap();
        let relocate = || {
            fs::rename(&current, &moved).unwrap();
            fs::rename(&neighbour, &current).unwrap();
        };
        let changed =
            |seen: std::fs::Metadata| (seen.dev(), seen.ino()) != (identity.dev(), identity.ino());
        if probe {
            let result = reclaim_probe_incremental_with(&target, |root| {
                relocate();
                changed(root.metadata().unwrap())
            })
            .unwrap();
            assert_eq!(result, OutputReclaim::Reclaimed { bytes: Some(1) });
        } else {
            let result = enforce_queue_size_cap_with(
                &target,
                0,
                |root| {
                    relocate();
                    changed(root.metadata().unwrap())
                },
                std::time::SystemTime::now(),
            )
            .unwrap();
            assert_eq!(
                result,
                CapOutcome::Reclaimed {
                    bytes: 9,
                    retained: 0
                }
            );
        }
        assert_eq!(fs::read(target.join(entry)).unwrap(), [2]);
        let original = moved.join(relative);
        if !probe {
            for (name, bytes) in [
                ("repo-guard-checkouts/321/release/deps/libbig.rlib", 3),
                ("desktop-tauri/debug/deps/libapp.rlib", 5),
            ] {
                assert_eq!(fs::read(target.join(name)).unwrap(), vec![7; bytes]);
                assert_eq!(
                    fs::read(original.join(name)).unwrap_err().kind(),
                    io::ErrorKind::NotFound
                );
            }
        }
        assert_eq!(
            original.join("debug/.cargo-lock").metadata().unwrap().ino(),
            cargo.ino()
        );
        assert_eq!(
            fs::read(original.join(entry)).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    fn hold_exclusive(file: File) -> FileLock {
        assert!(try_lock_exclusive(&file).unwrap());
        FileLock::new(file)
    }

    fn queue_cap(dir: &Path, cap: u64) -> CapOutcome {
        // This fixture owns its target. Host process probes are exercised by
        // the live-consumer test, not by parallel filesystem policy tests.
        queue_cap_at(dir, cap, std::time::SystemTime::now())
    }

    fn queue_cap_at(dir: &Path, cap: u64, now: std::time::SystemTime) -> CapOutcome {
        enforce_queue_size_cap_with(dir, cap, |_| false, now).unwrap()
    }

    #[test]
    fn queue_cap_charges_and_empties_custom_profile_output_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fill(&dir, 64);
        // `[profile.desktop-tauri]` output sat outside the counted names.
        let profile = dir.join("desktop-tauri");
        fs::create_dir_all(profile.join(".fingerprint/app-1")).unwrap();
        fs::create_dir_all(profile.join("deps")).unwrap();
        fs::write(profile.join("deps/libapp.rlib"), [0; 100]).unwrap();
        fs::write(profile.join(".cargo-lock"), b"").unwrap();
        // Not profiles: no `.fingerprint` at their top.
        for kept in ["warm/slot-0/test-target/debug/deps/x", "notes/plan"] {
            let path = dir.join(kept);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"keep").unwrap();
        }
        assert_eq!(queue_cap(&dir, 164), CapOutcome::WithinCap { bytes: 164 });
        // A build in the custom profile holds its Cargo lock: nothing goes.
        let lock = hold_exclusive(
            OpenOptions::new()
                .append(true)
                .open(profile.join(".cargo-lock"))
                .unwrap(),
        );
        assert_eq!(queue_cap(&dir, 100), CapOutcome::Busy);
        assert_eq!(
            fs::read(profile.join("deps/libapp.rlib")).unwrap().len(),
            100
        );
        drop(lock);
        assert_eq!(
            queue_cap(&dir, 100),
            CapOutcome::Reclaimed {
                bytes: 164,
                retained: 0
            }
        );
        assert!(!profile.join("deps").exists());
        assert!(profile.join(".cargo-lock").is_file());
        for kept in ["warm/slot-0/test-target/debug/deps/x", "notes/plan"] {
            assert_eq!(fs::read(dir.join(kept)).unwrap(), b"keep");
        }
    }

    /// The desktop lane's own target: `<queue target>/desktop-tauri/debug/...`.
    fn standalone(dir: &Path, bytes: usize) -> PathBuf {
        let lane = dir.join("desktop-tauri");
        fs::create_dir_all(lane.join("debug/.fingerprint/app-1")).unwrap();
        fs::create_dir_all(lane.join("debug/deps")).unwrap();
        fs::write(lane.join("debug/deps/libapp.rlib"), vec![7u8; bytes]).unwrap();
        fs::write(lane.join("debug/.cargo-lock"), b"").unwrap();
        fs::write(lane.join("CACHEDIR.TAG"), b"Signature: x").unwrap();
        lane
    }

    #[test]
    fn queue_cap_bounds_a_standalone_nested_target_apart_from_the_main_cache_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fill(&dir, 64);
        let lane = standalone(&dir, 2000);
        // Not standalone targets: no root tag, or no profile with a fingerprint.
        for kept in [
            "warm/slot-0/test-target/debug/.fingerprint/x",
            "scratch/debug/.fingerprint/x",
        ] {
            let path = dir.join(kept);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("keep"), b"keep").unwrap();
        }
        fs::create_dir_all(dir.join("tagonly")).unwrap();
        fs::write(dir.join("tagonly/CACHEDIR.TAG"), b"x").unwrap();
        // The standalone lane's 2000 bytes do not count against a 1000-byte
        // main cache that holds 64, but exceed the bound on their own.
        #[cfg(unix)]
        {
            let root = cleanup::open(&dir).unwrap().unwrap();
            let profiles = queue::Profiles::discover(&root).unwrap();
            assert_eq!(
                profiles.standalone.into_keys().collect::<Vec<_>>(),
                [PathBuf::from("desktop-tauri/debug")]
            );
        }
        // A build in the lane holds its Cargo lock: nothing goes.
        let lock = hold_exclusive(
            OpenOptions::new()
                .append(true)
                .open(lane.join("debug/.cargo-lock"))
                .unwrap(),
        );
        assert_eq!(queue_cap(&dir, 1000), CapOutcome::Busy);
        assert!(lane.join("debug/deps/libapp.rlib").is_file());
        drop(lock);
        assert_eq!(
            queue_cap(&dir, 1000),
            CapOutcome::StandalonePruned { bytes: 2000 }
        );
        assert!(!lane.join("debug/deps").exists());
        assert!(lane.join("debug/.cargo-lock").is_file());
        assert!(lane.join("CACHEDIR.TAG").is_file());
        assert!(dir.join("release/deps/libbig.rlib").is_file(), "main kept");
        for kept in [
            "warm/slot-0/test-target/debug/.fingerprint/x/keep",
            "scratch/debug/.fingerprint/x/keep",
        ] {
            assert_eq!(fs::read(dir.join(kept)).unwrap(), b"keep");
        }
        // Within both bounds afterwards.
        assert_eq!(queue_cap(&dir, 1000), CapOutcome::WithinCap { bytes: 64 });
    }

    #[cfg(unix)]
    #[test]
    fn queue_cap_zero_drains_even_when_a_fork_inherits_the_first_passes_locks_9294() {
        use nix::sys::signal::{Signal, kill};
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        use nix::unistd::{ForkResult, fork, pipe};
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;

        struct ChildGuard(Option<nix::unistd::Pid>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    let _ = kill(pid, Signal::SIGKILL);
                    let _ = waitpid(pid, None);
                }
            }
        }

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fs::create_dir_all(dir.join("debug")).unwrap();
        let lane = standalone(&dir, 3000);
        let (ready_r, ready_w) = pipe().unwrap();
        let (release_r, release_w) = pipe().unwrap();
        let mut child = ChildGuard(None);

        let first = enforce_queue_size_cap_with(
            &dir,
            0,
            |_| {
                let ready_r_fd = ready_r.as_raw_fd();
                let ready_w_fd = ready_w.as_raw_fd();
                let release_r_fd = release_r.as_raw_fd();
                let release_w_fd = release_w.as_raw_fd();
                // SAFETY: the child makes only async-signal-safe syscalls before _exit.
                let pid = match unsafe { fork() }.unwrap() {
                    ForkResult::Child => unsafe {
                        nix::libc::close(ready_r_fd);
                        nix::libc::close(release_w_fd);
                        let byte = 1u8;
                        let _ = nix::libc::write(ready_w_fd, (&raw const byte).cast(), 1);
                        nix::libc::close(ready_w_fd);
                        let mut buf = 0u8;
                        let _ = nix::libc::read(release_r_fd, (&raw mut buf).cast(), 1);
                        nix::libc::_exit(0);
                    },
                    ForkResult::Parent { child } => child,
                };
                child.0 = Some(pid);
                false
            },
            std::time::SystemTime::now(),
        )
        .unwrap();
        drop((ready_w, release_r));
        fs::File::from(ready_r).read_exact(&mut [0]).unwrap();
        assert_eq!(first, CapOutcome::StandalonePruned { bytes: 3000 });
        assert!(!lane.join("debug/deps").exists());
        assert_eq!(queue_cap(&dir, 0), CapOutcome::WithinCap { bytes: 0 });
        let pid = child.0.unwrap();
        assert_eq!(
            waitpid(pid, Some(WaitPidFlag::WNOHANG)).unwrap(),
            WaitStatus::StillAlive
        );
        drop(release_w);
        let _ = waitpid(child.0.take().unwrap(), None);
    }

    #[test]
    fn queue_cap_zero_drains_a_standalone_target_left_on_a_retired_volume_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fs::create_dir_all(dir.join("debug")).unwrap();
        let lane = standalone(&dir, 3000);
        assert_eq!(
            queue_cap(&dir, 0),
            CapOutcome::StandalonePruned { bytes: 3000 }
        );
        assert!(!lane.join("debug/deps").exists());
        // Drained: quiet, as the legacy drain expects.
        assert_eq!(queue_cap(&dir, 0), CapOutcome::WithinCap { bytes: 0 });
        // Over the main cap too: the lane goes with the cache and counts in
        // the reported bytes.
        let lane = standalone(&dir, 3000);
        fill(&dir, 64);
        assert_eq!(
            queue_cap(&dir, 10),
            CapOutcome::Reclaimed {
                bytes: 3064,
                retained: 0
            }
        );
        assert!(!lane.join("debug/deps").exists());
        assert!(!dir.join("release/deps").exists());
    }

    #[test]
    fn a_standalone_target_with_a_nested_repository_is_retained_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fs::create_dir_all(dir.join("debug")).unwrap();
        let lane = standalone(&dir, 3000);
        fs::create_dir_all(lane.join("debug/deps/vendored/.git")).unwrap();
        assert!(matches!(
            queue_cap(&dir, 0),
            CapOutcome::StandalonePruned { .. }
        ));
        assert!(lane.join("debug/deps/vendored/.git").is_dir());
    }

    #[test]
    fn probe_incremental_sessions_go_under_the_probe_locks_only_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("probe/target");
        assert_eq!(
            reclaim_probe_incremental(&dir).unwrap(),
            OutputReclaim::Absent
        );
        fs::create_dir_all(dir.join("debug/incremental")).unwrap();
        fs::create_dir_all(dir.join("debug/deps")).unwrap();
        fs::write(dir.join("debug/deps/libx.rlib"), [1u8; 100]).unwrap();
        fs::write(dir.join("debug/.cargo-lock"), b"").unwrap();
        // Nothing to remove: no admission lock file appears either.
        assert_eq!(
            reclaim_probe_incremental(&dir).unwrap(),
            OutputReclaim::Absent
        );
        assert!(!dir.join(ADMISSION_LOCK).exists());
        let session = dir.join("debug/incremental/rsid-1/s-1");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("dep-graph.bin"), [2u8; 50]).unwrap();
        let lock = hold_exclusive(
            OpenOptions::new()
                .append(true)
                .open(dir.join("debug/.cargo-lock"))
                .unwrap(),
        );
        assert_eq!(
            reclaim_probe_incremental(&dir).unwrap(),
            OutputReclaim::Busy
        );
        assert!(session.is_dir());
        drop(lock);
        assert!(matches!(
            reclaim_probe_incremental(&dir).unwrap(),
            OutputReclaim::Reclaimed { bytes: Some(50..) }
        ));
        assert!(!session.exists());
        assert!(dir.join("debug/incremental").is_dir());
        assert!(dir.join("debug/deps/libx.rlib").is_file());
    }

    #[test]
    fn queue_cap_empties_a_guard_cache_idle_for_a_day_even_under_the_cap_5636() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fill(&dir, 64);
        let guard = dir.join("repo-guard-checkouts/123");
        fill(&guard, 64);
        // The lock files a pass creates exist before the age is read.
        assert_eq!(queue_cap(&dir, 1024), CapOutcome::WithinCap { bytes: 128 });
        let written = crate::stray_target_reclaim::newest_write(&guard, MAX_SCAN_ENTRIES).unwrap();
        let fresh = written + GUARD_TARGET_IDLE - std::time::Duration::from_secs(1);
        assert_eq!(
            queue_cap_at(&dir, 1024, fresh),
            CapOutcome::WithinCap { bytes: 128 }
        );
        assert_eq!(
            queue_cap_at(&dir, 1024, written + GUARD_TARGET_IDLE),
            CapOutcome::IdleGuardsPruned {
                bytes: 128,
                pruned: 1
            }
        );
        assert!(!guard.join("release/deps").exists());
        assert!(guard.join(ADMISSION_LOCK).is_file());
        // An emptied guard cache is not pruned (or reported) again.
        assert_eq!(
            queue_cap_at(&dir, 1024, written + GUARD_TARGET_IDLE),
            CapOutcome::WithinCap { bytes: 64 }
        );
        // The outer cache is never pruned for age.
        assert_eq!(
            fs::read(dir.join("release/deps/libbig.rlib"))
                .unwrap()
                .len(),
            64
        );
    }

    #[test]
    fn queue_cap_bounds_cargo_and_guard_generations_and_preserves_other_work() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        assert_eq!(queue_cap(&dir, 100), CapOutcome::Absent);
        fill(&dir, 64);
        for guard in ["123", "456"] {
            fill(&dir.join("repo-guard-checkouts").join(guard), 64);
        }
        fs::create_dir_all(dir.join("debug/incremental/old")).unwrap();
        fs::write(dir.join("debug/incremental/old/cache"), [0; 64]).unwrap();
        for kept in [
            "warm/slot-0/test-target/deps/warm",
            "rsi-rolling-land-private/repo/.git/HEAD",
            ".rsi-tmp/output",
            "operator-note",
            "repo-guard-checkouts/unknown/source",
        ] {
            let path = dir.join(kept);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"keep").unwrap();
        }
        assert_eq!(queue_cap(&dir, 256), CapOutcome::WithinCap { bytes: 256 });
        // Slot/private/source bytes are not charged to the outer cache.
        assert_eq!(
            queue_cap(&dir, 255),
            CapOutcome::Reclaimed {
                bytes: 256,
                retained: 0
            }
        );
        assert_eq!(queue_cap(&dir, 255), CapOutcome::WithinCap { bytes: 0 });
        for kept in [
            "warm/slot-0/test-target/deps/warm",
            "rsi-rolling-land-private/repo/.git/HEAD",
            ".rsi-tmp/output",
            "operator-note",
            "repo-guard-checkouts/unknown/source",
        ] {
            assert_eq!(fs::read(dir.join(kept)).unwrap(), b"keep");
        }
    }

    #[test]
    fn queue_cap_keeps_all_output_while_any_build_lock_is_held() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("target");
        fill(&dir, 64);
        fs::create_dir_all(dir.join(".rsi-tmp")).unwrap();
        let guard = dir.join("repo-guard-checkouts/123");
        fill(&guard, 64);
        fs::create_dir_all(dir.join("debug")).unwrap();
        for relative in [
            QUEUE_CACHE_LOCK,
            ADMISSION_LOCK,
            ARTIFACT_LOCK,
            "debug/.cargo-lock",
            "release/.cargo-lock",
            "repo-guard-checkouts/123/.seed-job-admission.lock",
            "repo-guard-checkouts/123/release/.cargo-lock",
        ] {
            let lock = hold_exclusive(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(relative))
                    .unwrap(),
            );
            assert_eq!(queue_cap(&dir, 1), CapOutcome::Busy, "{relative}");
            assert_eq!(
                fs::read(dir.join("release/deps/libbig.rlib"))
                    .unwrap()
                    .len(),
                64
            );
            assert_eq!(
                fs::read(guard.join("release/deps/libbig.rlib"))
                    .unwrap()
                    .len(),
                64
            );
            drop(lock);
        }
        let lock = dir.join("release/.cargo-lock");
        #[cfg(unix)]
        let before = fs::metadata(&lock).unwrap();
        assert!(matches!(queue_cap(&dir, 1), CapOutcome::Reclaimed { .. }));
        // A subsequent build can still lock the same surviving inode.
        assert!(lock_probe(&lock).unwrap().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(before.ino(), fs::metadata(lock).unwrap().ino());
        }
    }

    #[test]
    fn queue_cap_retains_nested_repositories_even_inside_known_output() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("target");
        fill(&dir, 64);
        let source = dir.join("repo-guard-checkouts/123/release/fixture");
        fs::create_dir_all(source.join(".git")).unwrap();
        fs::write(source.join("work"), b"uncommitted").unwrap();
        assert_eq!(
            queue_cap(&dir, 1),
            CapOutcome::Reclaimed {
                bytes: 75,
                retained: 1
            }
        );
        assert_eq!(fs::read(source.join("work")).unwrap(), b"uncommitted");
    }

    #[test]
    fn queue_cap_retains_unlanded_sources_of_a_paused_project() {
        // Pause/status cannot broaden this pass: it accepts only the queue
        // target, never a project, sandbox root or source-settlement handle.
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join(".rsi");
        let source = data.join("sandboxes/paused-project-worker");
        fs::create_dir_all(&source).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&source)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "worker"]);
        fs::write(source.join("work"), b"unlanded source").unwrap();
        git(&["add", "work"]);
        git(&["-c", "core.hooksPath=", "commit", "-qm", "unlanded"]);
        let head = git(&["rev-parse", "HEAD"]);
        fs::write(source.join("work"), b"uncommitted changes").unwrap();
        let target = data.join("queue/target");
        fill(&target, 64);
        assert!(matches!(
            queue_cap(&target, 1),
            CapOutcome::Reclaimed { .. }
        ));
        assert_eq!(queue_cap(&target, 1), CapOutcome::WithinCap { bytes: 0 });
        assert_eq!(git(&["rev-parse", "refs/heads/worker"]), head);
        assert_eq!(git(&["show", "HEAD:work"]), "unlanded source");
        assert_eq!(
            fs::read(source.join("work")).unwrap(),
            b"uncommitted changes"
        );
        assert!(source.join(".git").is_dir());
    }

    #[test]
    fn parallel_gate_leases_keep_the_cache_until_the_last_lane_settles() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("target");
        fill(&dir, 64);
        let first = lease_lander_queue_target(&dir, Some("1".into()))
            .unwrap()
            .unwrap();
        let second = lease_queue_target(&dir).unwrap();
        assert_eq!(queue_cap(&dir, 1), CapOutcome::Busy);
        drop(first);
        assert_eq!(queue_cap(&dir, 1), CapOutcome::Busy);
        drop(second);
        assert_eq!(
            queue_cap(&dir, 1),
            CapOutcome::Reclaimed {
                bytes: 64,
                retained: 0
            }
        );
    }

    #[test]
    fn manual_lander_target_keeps_its_original_contents_without_a_queue_marker() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("manual-target");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("existing-output"), b"keep").unwrap();
        for marker in [None, Some("0".into()), Some("true".into())] {
            assert!(lease_lander_queue_target(&dir, marker).unwrap().is_none());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(fs::read(dir.join("existing-output")).unwrap(), b"keep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn queue_cap_refuses_symlinked_roots_and_keeps_link_destinations() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let elsewhere = root.path().join("elsewhere");
        fill(&elsewhere, 64);
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        assert!(
            enforce_queue_size_cap_with(&target, 1, |_| false, std::time::SystemTime::now())
                .is_err()
        );
        fs::remove_file(&target).unwrap();
        fill(&target, 64);
        std::os::unix::fs::symlink(&elsewhere, target.join("repo-guard-checkouts")).unwrap();
        assert!(
            enforce_queue_size_cap_with(&target, 1, |_| false, std::time::SystemTime::now())
                .is_err()
        );
        assert_eq!(
            fs::read(elsewhere.join("release/deps/libbig.rlib"))
                .unwrap()
                .len(),
            64
        );
    }

    #[test]
    fn a_target_within_the_cap_is_kept_and_an_oversized_one_is_emptied_but_keeps_its_locks() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("release-target");
        assert_eq!(
            enforce_size_cap(&dir, 1024).unwrap(),
            CapOutcome::Absent,
            "a target never built is not created by the cap"
        );
        fill(&dir, 4096);
        assert_eq!(
            enforce_size_cap(&dir, 1 << 20).unwrap(),
            CapOutcome::WithinCap { bytes: 4096 }
        );
        assert!(dir.join("release/deps/libbig.rlib").exists());
        assert_eq!(
            enforce_size_cap(&dir, 1024).unwrap(),
            CapOutcome::Reclaimed {
                bytes: 4096,
                retained: 0
            }
        );
        assert!(!dir.join("release").exists());
        assert!(dir.join(ADMISSION_LOCK).exists(), "the lock file survives");
    }

    #[test]
    fn an_oversized_target_keeps_unknown_contents_and_nested_git_work() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("release-target");
        fill(&dir, 4096);
        fs::write(dir.join("manager-state.json"), b"{}").unwrap();
        fs::create_dir_all(dir.join("fixture/src")).unwrap();
        fs::write(dir.join("fixture/src/lib.rs"), b"dirty").unwrap();
        // A known Cargo directory that nevertheless holds a repository.
        fs::create_dir_all(dir.join("doc/checkout/.git")).unwrap();
        fs::write(dir.join("doc/checkout/work.txt"), b"uncommitted").unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), b"Signature").unwrap();
        assert_eq!(
            enforce_size_cap(&dir, 1024).unwrap(),
            CapOutcome::Reclaimed {
                bytes: 4096 + 2 + 5 + 11 + 9,
                retained: 3
            }
        );
        assert!(!dir.join("release").exists(), "known output is removed");
        assert!(!dir.join("CACHEDIR.TAG").exists());
        assert_eq!(fs::read(dir.join("manager-state.json")).unwrap(), b"{}");
        assert!(dir.join("fixture/src/lib.rs").exists());
        assert!(dir.join("doc/checkout/work.txt").exists());
        assert!(dir.join(ADMISSION_LOCK).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_working_inside_an_oversized_target_keeps_it_whole() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("release-target");
        fill(&dir, 4096);
        let mut consumer = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(dir.join("release/deps"))
            .spawn()
            .unwrap();
        let outcome = enforce_size_cap(&dir, 1024);
        let _ = consumer.kill();
        let _ = consumer.wait();
        assert_eq!(outcome.unwrap(), CapOutcome::Held { bytes: 4096 });
        assert!(dir.join("release/deps/libbig.rlib").exists());
    }

    #[test]
    fn a_tree_too_large_to_scan_counts_as_over_the_cap() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..5 {
            fs::write(root.path().join(format!("f{n}")), b"x").unwrap();
        }
        assert_eq!(measure(root.path(), 100), Some(5));
        assert_eq!(measure(root.path(), 3), None);
    }

    #[test]
    fn a_build_holding_the_admission_lock_blocks_the_cap_and_the_sweep() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("release-target");
        fill(&dir, 4096);
        assert!(!is_busy(&dir).unwrap());
        let holder = take_admission(&dir).unwrap().expect("lock is free");
        assert!(is_busy(&dir).unwrap());
        assert_eq!(enforce_size_cap(&dir, 1).unwrap(), CapOutcome::Busy);
        assert!(!reclaim_contents(&dir).unwrap());
        assert!(
            dir.join("release/deps/libbig.rlib").exists(),
            "a busy target is never touched"
        );
        drop(holder);
        assert!(!is_busy(&dir).unwrap());
        assert!(reclaim_contents(&dir).unwrap());
        assert!(!dir.join("release").exists());
    }

    #[test]
    fn cargos_own_build_lock_also_marks_the_target_busy() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("release-target");
        fill(&dir, 16);
        let cargo_lock = dir.join("release/.cargo-lock");
        fs::write(&cargo_lock, b"").unwrap();
        let held = hold_exclusive(OpenOptions::new().write(true).open(&cargo_lock).unwrap());
        assert!(is_busy(&dir).unwrap());
        assert_eq!(enforce_size_cap(&dir, 1).unwrap(), CapOutcome::Busy);
        drop(held);
    }

    /// #2176: a run's target returns its disk. Every build-output directory
    /// goes; the regular files a registered allocation needs stay; a build
    /// holding the target (its admission lock or Cargo's own) keeps it whole.
    #[test]
    fn a_reclaimed_build_output_keeps_the_allocations_files_and_waits_for_a_build() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("rsi-build-qa");
        assert_eq!(reclaim_build_output(&dir).unwrap(), OutputReclaim::Absent);
        fill(&dir, 4096);
        fs::create_dir_all(dir.join("debug/incremental/x")).unwrap();
        fs::write(dir.join("debug/incremental/x/big"), vec![1u8; 1000]).unwrap();
        fs::create_dir_all(dir.join("tmp/fixture/.git")).unwrap();
        for kept in ["CACHEDIR.TAG", ".rustc_info.json", ".rsi-scratch-record"] {
            fs::write(dir.join(kept), b"k").unwrap();
        }
        let holder = take_admission(&dir).unwrap().expect("lock is free");
        assert_eq!(reclaim_build_output(&dir).unwrap(), OutputReclaim::Busy);
        drop(holder);
        let cargo_lock = dir.join("debug/.cargo-lock");
        fs::write(&cargo_lock, b"").unwrap();
        let held = hold_exclusive(OpenOptions::new().write(true).open(&cargo_lock).unwrap());
        assert_eq!(reclaim_build_output(&dir).unwrap(), OutputReclaim::Busy);
        assert!(dir.join("release/deps/libbig.rlib").exists());
        drop(held);
        assert_eq!(
            reclaim_build_output(&dir).unwrap(),
            OutputReclaim::Reclaimed {
                bytes: Some(4096 + 1000 + 3)
            }
        );
        for gone in ["release", "debug", "tmp"] {
            assert!(!dir.join(gone).exists(), "{gone}");
        }
        for kept in [
            "CACHEDIR.TAG",
            ".rustc_info.json",
            ".rsi-scratch-record",
            ADMISSION_LOCK,
        ] {
            assert!(dir.join(kept).is_file(), "{kept}");
        }
    }
}
