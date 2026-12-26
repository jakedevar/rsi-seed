//! Disk-pressure reclaim of sandbox `target/` directories no live session owns
//! (#2682).
//!
//! The terminal-sandbox sweep (#1575) only visits finished sessions that still
//! hold a live, verified custody root. On a hub at 98% disk, 40 GB of cargo
//! output sat in directories outside that set: sandboxes with no session row at
//! all (**orphans**) and sandboxes only finished sessions without live custody
//! name (**detached**: a failed or quarantined cleanup, or a purged row whose
//! directory survived). This module finds them and removes **only their
//! `target/`**: the source worktree, branch and rows are never touched.
//!
//! The rules follow the shared `debug/` reclaim (#1607):
//!
//! * **Ownership.** A directory any unfinished session, any live custody root or
//!   any `Live` session row names is not stray (`Store::stray_target_owner`);
//!   the ordinary sweep or the owner handles it.
//! * **Idle age.** The newest write seen in `target/` must be older than
//!   [`MIN_IDLE`]; pressure bypasses the longer target-cache TTL. Without
//!   pressure nothing is removed.
//! * **Live consumer.** A held cargo lock, or a same-user process whose cwd,
//!   executable or open file lies in the sandbox directory, keeps it. Platforms
//!   without procfs refuse, never guess.
//!
//! Removal first renames `target/` to a sibling stage, so `target/` is whole or
//! absent; the stage is removed within a time budget and a later pass finishes
//! any remainder.

use rsid_store_dag::prelude::SandboxStrayStore;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use rsi_common::cargo_build_dir::{
    BUILD_DIR, BuildEntry, DEPS_DIR, UNIT_OUT_DIR, classify_build_entry, is_unit_hash,
    read_per_unit_dirs,
};
use rsi_common::sandbox_storage::{
    SANDBOX_STRAY_TARGETS_SAMPLES_MAX, SandboxSharedTargetReclaimOutcome as Outcome,
    SandboxStrayTargetKind, SandboxStrayTargetV1, SandboxStrayTargetsV1,
};
use uuid::Uuid;

use crate::shared_target_prune::try_lock_exclusive;
#[cfg(not(target_os = "macos"))]
use crate::shared_target_reclaim::{ConsumerScanError, find_live_consumer};
use crate::shared_target_reclaim::{
    DEADLINE_CHECK_EVERY, MAX_REMOVE_DURATION, MAX_SCAN_ENTRIES, MIN_IDLE, PASS_DEADLINE_CHECK,
    remove_tree_budgeted,
};
use crate::store::Store;
use rsid_store_dag::runaway_process::RunawayNoticeRoute;
use rsid_store_dag::sandbox_stray::{RunawayDiskReport, StrayTargetOwner};

#[cfg(target_os = "macos")]
mod process_scan_macos;
#[cfg(all(test, not(target_os = "macos")))]
mod process_scan_macos {
    #[test]
    fn native_proof_remains_macos_only() {
        assert!(cfg!(not(target_os = "macos")));
    }
}

/// Sibling name prefix of a `target/` directory staged for deletion.
pub const STAGE_PREFIX: &str = "target.rsi-reclaim-";
/// Wall-clock ceiling for sizing strays in one dry run, inside the pass
/// deadline.
const MAX_MEASURE_DURATION: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug)]
pub struct StrayParams {
    pub now: SystemTime,
    /// The target-cache TTL; pressure bypasses it, [`MIN_IDLE`] always applies.
    pub min_idle: Duration,
    /// Disk-pressure hysteresis is active and reclaim is enabled.
    pub pressure: bool,
    pub dry_run: bool,
    pub max_remove_duration: Duration,
    pub max_scan_entries: u64,
}

impl StrayParams {
    pub fn new(min_idle: Duration, pressure: bool, dry_run: bool) -> Self {
        Self {
            now: SystemTime::now(),
            min_idle,
            pressure,
            dry_run,
            max_remove_duration: MAX_REMOVE_DURATION,
            max_scan_entries: MAX_SCAN_ENTRIES,
        }
    }

    fn effective_min_idle(&self) -> Duration {
        if self.pressure {
            MIN_IDLE
        } else {
            self.min_idle.max(MIN_IDLE)
        }
    }
}

/// A sandbox directory under the base that holds a `target/` (or an unfinished
/// stage of one) and the owner verdict the store gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrayCandidate {
    pub name: String,
    pub path: PathBuf,
    pub kind: SandboxStrayTargetKind,
    pub session_id: Option<Uuid>,
}

/// Sandbox directories (UUID-named, never a symlink) under `base` that hold a
/// `target/` or a staged remainder, sorted by name. Directories other things
/// own, such as job scratch, are not UUID-named and never listed.
pub fn directories_with_target(base: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if Uuid::parse_str(&name).is_err() {
            continue;
        }
        let path = entry.path();
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        if has_target_or_stage(&path) {
            found.push((name, path));
        }
    }
    found.sort();
    found
}

fn has_target_or_stage(sandbox: &Path) -> bool {
    if fs::symlink_metadata(sandbox.join("target")).is_ok() {
        return true;
    }
    staged_entries(sandbox).next().is_some()
}

fn staged_entries(sandbox: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(sandbox)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX)
        })
        .map(|entry| entry.path())
}

/// Turn the store's verdicts into candidates; claimed directories drop out.
pub fn classify(
    directories: Vec<(String, PathBuf)>,
    mut owner_of: impl FnMut(&Path) -> Option<StrayTargetOwner>,
) -> Vec<StrayCandidate> {
    directories
        .into_iter()
        .filter_map(|(name, path)| {
            let (kind, session_id) = match owner_of(&path)? {
                StrayTargetOwner::Claimed => return None,
                StrayTargetOwner::Orphan => (SandboxStrayTargetKind::Orphan, None),
                StrayTargetOwner::Detached { session_id } => {
                    (SandboxStrayTargetKind::Detached, session_id)
                }
            };
            Some(StrayCandidate {
                name,
                path,
                kind,
                session_id,
            })
        })
        .collect()
}

struct Verdict {
    outcome: Outcome,
    check: Option<String>,
    process_scan: Option<rsi_common::sandbox_storage::SandboxStrayProcessScanV1>,
    idle: Option<Duration>,
    measured_bytes: u64,
    measured_truncated: bool,
    reclaimed_bytes: u64,
    staged_pending: bool,
    /// The one target identity the layout proof and process census were bound
    /// to; the final sizing compares the directory entry with it (#1307).
    #[cfg(target_os = "macos")]
    pinned: Option<PinnedStray>,
}

#[cfg(target_os = "macos")]
struct PinnedStray {
    root: rsid_store::sandbox::target_reclaim::PinnedSandboxRoot,
    pin: rsid_store::sandbox::target_reclaim::StrayTargetPin,
}

impl Verdict {
    fn new(outcome: Outcome, check: Option<&str>, idle: Option<Duration>) -> Self {
        Self {
            #[cfg(target_os = "macos")]
            pinned: None,
            outcome,
            check: check.map(str::to_owned),
            process_scan: None,
            idle,
            measured_bytes: 0,
            measured_truncated: false,
            reclaimed_bytes: 0,
            staged_pending: false,
        }
    }
}

/// Inspect, and under pressure reclaim, `<sandbox>/target` of one stray
/// directory. `measure_until` bounds the dry-run sizing across the whole pass.
fn reclaim_one(
    sandbox: &Path,
    params: &StrayParams,
    deadline: Instant,
    measure_until: Instant,
    custody_proven: bool,
) -> Verdict {
    // Finish what an earlier pass staged, even when the target is gone.
    let (mut finished_bytes, mut pending) = (0u64, false);
    if params.dry_run {
        pending = staged_entries(sandbox).next().is_some();
    } else if !cfg!(target_os = "macos") {
        for stage in staged_entries(sandbox) {
            let (freed, complete) = remove_tree_budgeted(&stage, deadline);
            finished_bytes = finished_bytes.saturating_add(freed);
            pending |= !complete;
        }
    } else {
        // A name alone is not renewed custody/process proof for an old stage.
        pending = staged_entries(sandbox).next().is_some();
    }
    let mut verdict = inspect_and_reclaim(sandbox, params, deadline, measure_until, custody_proven);
    #[cfg(target_os = "macos")]
    if verdict.outcome != Outcome::Absent {
        size_pinned_target(sandbox, &mut verdict, measure_until);
    }
    verdict.reclaimed_bytes = verdict.reclaimed_bytes.saturating_add(finished_bytes);
    verdict.staged_pending |= pending;
    verdict
}

/// macOS final eligibility sizing (#1307). A verdict that passed the layout
/// proof and process census carries the one pinned target identity; the
/// directory entry must still be that directory, with its footprint unchanged
/// and its layout recognized, or the verdict loses eligibility. Refused and
/// replaced targets keep independent size evidence from a fresh measurement.
/// The descriptor walks charge the active ReclaimPassState, whose duration
/// `pass` caps the pass deadline with (#902); a cut walk is `None`, so the
/// size is reported truncated.
#[cfg(target_os = "macos")]
fn size_pinned_target(sandbox: &Path, verdict: &mut Verdict, measure_until: Instant) {
    use rsid_store::sandbox::target_reclaim::PinnedSandboxRoot;
    let pinned = verdict.pinned.take();
    if Instant::now() >= measure_until {
        verdict.measured_truncated = true;
    } else {
        let confirmed = pinned.map(|stray| {
            stray
                .root
                .confirm_stray_target_pin(&stray.pin)
                .map_err(|(_, check)| check.token())
        });
        let replaced = match &confirmed {
            Some(Err(check)) => Some(check.clone()),
            _ => None,
        };
        let measured = match confirmed {
            Some(Ok(bytes)) => Some(bytes),
            _ => sandbox
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| Uuid::parse_str(name).ok())
                .and_then(|id| PinnedSandboxRoot::open(sandbox.parent()?, sandbox, id).ok())
                .and_then(|root| root.measure_stray_target_checked().ok()),
        };
        verdict.measured_bytes = measured.unwrap_or(0);
        verdict.measured_truncated = measured.is_none();
        // A pin exists only when the proof passed, so a replaced pinned target
        // loses its eligibility whatever the pressure state.
        if let Some(check) = replaced {
            verdict.outcome = Outcome::Unreadable;
            verdict.check = Some(check);
        }
    }
    if verdict.outcome == Outcome::WouldReclaim && verdict.measured_truncated {
        verdict.outcome = Outcome::Unreadable;
        verdict.check = Some("target_measurement_incomplete".into());
    }
}

fn inspect_and_reclaim(
    sandbox: &Path,
    params: &StrayParams,
    deadline: Instant,
    measure_until: Instant,
    custody_proven: bool,
) -> Verdict {
    #[cfg(not(target_os = "macos"))]
    let _ = custody_proven;
    let target = sandbox.join("target");
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Verdict::new(Outcome::Unsafe, Some("target_symlink"), None);
        }
        Ok(meta) if !meta.is_dir() => {
            return Verdict::new(Outcome::Unsafe, Some("target_not_directory"), None);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Verdict::new(Outcome::Absent, None, None);
        }
        Err(_) => return Verdict::new(Outcome::Unreadable, Some("target_unreadable"), None),
    }

    let newest = match newest_write_until(&target, params.max_scan_entries, Some(deadline)) {
        Ok(newest) => newest,
        Err(check) => return Verdict::new(Outcome::Unreadable, Some(check), None),
    };
    let idle = params.now.duration_since(newest).unwrap_or(Duration::ZERO);
    if idle < params.effective_min_idle() {
        return Verdict::new(Outcome::Fresh, Some("idle_below_ttl"), Some(idle));
    }

    // Take every cargo build lock first: a cargo that starts after this point
    // waits for it, so the consumer scan cannot be raced by a new build.
    let mut locks = Vec::new();
    for lock in [
        target.join(".cargo-lock"),
        target.join("debug/.cargo-lock"),
        target.join("release/.cargo-lock"),
    ] {
        match File::open(&lock) {
            Ok(file) => match try_lock_exclusive(&file) {
                Ok(true) => locks.push(file),
                Ok(false) => {
                    return Verdict::new(Outcome::LockHeld, Some("cargo_lock_held"), Some(idle));
                }
                Err(_) => {
                    return Verdict::new(
                        Outcome::Unreadable,
                        Some("cargo_lock_unavailable"),
                        Some(idle),
                    );
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Verdict::new(
                    Outcome::Unreadable,
                    Some("cargo_lock_unavailable"),
                    Some(idle),
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    if !custody_proven {
        return Verdict::new(
            Outcome::Unreadable,
            Some("stray_custody_unproven"),
            Some(idle),
        );
    }

    // The whole sandbox directory: a shell or editor in the source worktree
    // means someone is still there.
    #[cfg(not(target_os = "macos"))]
    match find_live_consumer(sandbox) {
        Ok(None) => {}
        Ok(Some(pid)) => {
            return Verdict::new(
                Outcome::LiveConsumer,
                Some(&format!("process_uses_sandbox:{pid}")),
                Some(idle),
            );
        }
        #[cfg(not(target_os = "linux"))]
        Err(ConsumerScanError::Unsupported) => {
            return Verdict::new(
                Outcome::Unsupported,
                Some("process_scan_unsupported"),
                Some(idle),
            );
        }
        Err(ConsumerScanError::Unreadable(pid)) => {
            return Verdict::new(
                Outcome::Unreadable,
                Some(&format!("process_scan_unreadable:{pid}")),
                Some(idle),
            );
        }
    }

    #[cfg(target_os = "macos")]
    let pinned = {
        use rsid_store::sandbox::target_reclaim::PinnedSandboxRoot;
        use std::os::fd::AsFd;
        let mut process_scan = None;
        let mut proof = || {
            let refusal = || "stray_root_identity_unproven".to_string();
            let id = sandbox
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| Uuid::parse_str(name).ok())
                .ok_or_else(refusal)?;
            let root =
                PinnedSandboxRoot::open_checked(sandbox.parent().ok_or_else(refusal)?, sandbox, id)
                    .map_err(|(_, check)| check.token())?;
            // One pinned target identity for the layout proof, the census and
            // the final sizing (#1307).
            let pin = root
                .pin_stray_target_checked()
                .map_err(|reason| reason.as_str().to_string())?;
            let mut own_fds = root
                .prove_stray_target_layout_checked(&pin)
                .map_err(|(_, check)| check.token())?
                .to_vec();
            own_fds.extend(locks.iter().map(AsFd::as_fd));
            process_scan_macos::prove_no_stray_consumer(sandbox, &target, &own_fds, deadline)
                .map_err(|refusal| {
                    process_scan = Some(refusal.report);
                    refusal.check.token()
                })?;
            match newest_write_until(&target, params.max_scan_entries, Some(deadline)) {
                Ok(again) if again == newest => {}
                Err(PASS_DEADLINE_CHECK) => return Err(PASS_DEADLINE_CHECK.to_string()),
                _ => return Err("target_changed_during_proof".to_string()),
            }
            // The entry must still be the pinned directory after the census.
            root.confirm_stray_target_pin(&pin)
                .map_err(|(_, check)| check.token())?;
            Ok::<_, String>(PinnedStray { root, pin })
        };
        match proof() {
            Ok(stray) => Some(stray),
            Err(check) => {
                let mut verdict = Verdict::new(
                    if check.starts_with("process_uses_sandbox:") {
                        Outcome::LiveConsumer
                    } else {
                        Outcome::Unreadable
                    },
                    Some(&check),
                    Some(idle),
                );
                verdict.process_scan = process_scan;
                return verdict;
            }
        }
    };

    if params.dry_run {
        let mut verdict = Verdict::new(
            if params.pressure {
                Outcome::WouldReclaim
            } else {
                Outcome::PressureInactive
            },
            None,
            Some(idle),
        );
        // A walk cut by the deadline is a truncated lower bound.
        let (bytes, truncated) = crate::shared_target_reclaim::measure_until(
            &target,
            params.max_scan_entries,
            measure_until,
        );
        verdict.measured_bytes = bytes;
        verdict.measured_truncated = truncated;
        #[cfg(target_os = "macos")]
        {
            verdict.pinned = pinned;
        }
        return verdict;
    }
    if !params.pressure {
        let verdict = Verdict::new(Outcome::PressureInactive, None, Some(idle));
        #[cfg(target_os = "macos")]
        let verdict = {
            let mut verdict = verdict;
            verdict.pinned = pinned;
            verdict
        };
        return verdict;
    }

    #[cfg(target_os = "macos")]
    {
        let mut verdict = Verdict::new(
            Outcome::Unreadable,
            Some("stray_deletion_custody_unproven"),
            Some(idle),
        );
        verdict.pinned = pinned;
        return verdict;
    }

    // Atomic cut: `target/` is whole or absent, never half-deleted.
    #[cfg(not(target_os = "macos"))]
    {
        let stage = sandbox.join(format!(
            "{STAGE_PREFIX}{}",
            params
                .now
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        let staged = fs::rename(&target, &stage).is_ok();
        if !staged {
            return Verdict::new(Outcome::Unreadable, Some("stage_rename_failed"), Some(idle));
        }
        drop(locks);
        let (bytes, complete) = remove_tree_budgeted(&stage, deadline);
        let mut verdict = Verdict::new(
            if complete {
                Outcome::Reclaimed
            } else {
                Outcome::Partial
            },
            None,
            Some(idle),
        );
        verdict.reclaimed_bytes = bytes;
        verdict.staged_pending = !complete;
        verdict
    }
}

/// Newest mtime across `target/`, its profile directories and their cheap
/// listings; `deps/` contents are not listed (a rewrite there moves the
/// directory's own mtime), but the per-crate fingerprint, build-script and
/// incremental directories are.
pub fn newest_write(target: &Path, budget: u64) -> Result<SystemTime, &'static str> {
    newest_write_until(target, budget, None)
}

/// [`newest_write`] that also stops at the pass `deadline` (#902): the clock
/// is read on the first entry and every [`DEADLINE_CHECK_EVERY`] after, and a
/// cut walk is the [`PASS_DEADLINE_CHECK`] refusal, never an age.
fn newest_write_until(
    target: &Path,
    budget: u64,
    deadline: Option<Instant>,
) -> Result<SystemTime, &'static str> {
    let dir = cap_std::fs::Dir::open_ambient_dir(target, cap_std::ambient_authority())
        .map_err(|_| "target_unreadable")?;
    newest_write_in(&dir, budget, deadline)
}

pub(crate) fn newest_write_in(
    root: &cap_std::fs::Dir,
    budget: u64,
    deadline: Option<Instant>,
) -> Result<SystemTime, &'static str> {
    const UNREADABLE: &str = "target_unreadable";
    let modified = |path: &Path| -> Result<(SystemTime, bool), &'static str> {
        let meta = root.symlink_metadata(path).map_err(|_| UNREADABLE)?;
        Ok((
            meta.modified().map_err(|_| UNREADABLE)?.into_std(),
            meta.is_dir(),
        ))
    };
    let mut seen = 0u64;
    let mut visit = |path: &Path, newest: &mut SystemTime| -> Result<bool, &'static str> {
        seen += 1;
        if seen > budget {
            return Err("scan_budget");
        }
        if seen % DEADLINE_CHECK_EVERY == 1 && past(deadline) {
            return Err(PASS_DEADLINE_CHECK);
        }
        let (time, is_dir) = modified(path)?;
        *newest = (*newest).max(time);
        Ok(is_dir)
    };
    let mut newest = SystemTime::UNIX_EPOCH;
    visit(Path::new("."), &mut newest)?;
    for profile in root.entries().map_err(|_| UNREADABLE)? {
        let profile = profile.map_err(|_| UNREADABLE)?;
        let profile_path = PathBuf::from(profile.file_name());
        if !visit(&profile_path, &mut newest)? {
            continue;
        }
        for entry in root.read_dir(&profile_path).map_err(|_| UNREADABLE)? {
            let entry = entry.map_err(|_| UNREADABLE)?;
            let entry_path = profile_path.join(entry.file_name());
            let deep = matches!(
                entry.file_name().to_str(),
                Some(".fingerprint") | Some("build") | Some("incremental")
            );
            let is_dir = visit(&entry_path, &mut newest)?;
            if deep && is_dir {
                let per_unit_parent = entry.file_name().to_str() == Some(BUILD_DIR);
                for child in root.read_dir(&entry_path).map_err(|_| UNREADABLE)? {
                    let child = child.map_err(|_| UNREADABLE)?;
                    let child_path = entry_path.join(child.file_name());
                    let package = visit(&child_path, &mut newest)?
                        && per_unit_parent
                        && child.file_name().to_str().is_some_and(|name| {
                            matches!(classify_build_entry(name), Some(BuildEntry::PackageDir(_)))
                        });
                    if !package {
                        continue;
                    }
                    // #7839: a per-unit rebuild writes inside `build/<pkg>/<hash>/{fingerprint,out}`.
                    for unit in root.read_dir(&child_path).map_err(|_| UNREADABLE)? {
                        let unit = unit.map_err(|_| UNREADABLE)?;
                        let unit_path = child_path.join(unit.file_name());
                        if visit(&unit_path, &mut newest)?
                            && unit.file_name().to_str().is_some_and(is_unit_hash)
                        {
                            for part in root.read_dir(&unit_path).map_err(|_| UNREADABLE)? {
                                let part = part.map_err(|_| UNREADABLE)?;
                                let part_path = unit_path.join(part.file_name());
                                visit(&part_path, &mut newest)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(newest)
}

fn past(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Reclaim (or, in a dry run, size) every candidate and total the result.
/// Largest entries are listed first and the sample is bounded; the totals
/// count every stray.
pub fn reclaim_strays(
    candidates: &[StrayCandidate],
    params: &StrayParams,
) -> SandboxStrayTargetsV1 {
    // The public candidate list alone is not a live Store custody fence.
    reclaim_strays_with_custody(candidates, params, false)
}

fn reclaim_strays_with_custody(
    candidates: &[StrayCandidate],
    params: &StrayParams,
    custody_proven: bool,
) -> SandboxStrayTargetsV1 {
    reclaim_strays_rechecking_custody(candidates, params, custody_proven, |_| true)
}

fn reclaim_strays_rechecking_custody(
    candidates: &[StrayCandidate],
    params: &StrayParams,
    custody_proven: bool,
    recheck_custody: impl FnMut(&StrayCandidate) -> bool,
) -> SandboxStrayTargetsV1 {
    let deadline = Instant::now() + params.max_remove_duration;
    reclaim_strays_until(
        candidates,
        params,
        custody_proven,
        deadline,
        || Instant::now() >= deadline,
        recheck_custody,
    )
}

/// The verdict of a candidate the pass deadline left unwalked (#902): no age,
/// no size and no removal, reported incomplete and never as clean.
fn cut_by_pass_deadline(sandbox: &Path) -> Verdict {
    let mut verdict = Verdict::new(Outcome::Unreadable, Some(PASS_DEADLINE_CHECK), None);
    verdict.measured_truncated = true;
    verdict.staged_pending = staged_entries(sandbox).next().is_some();
    verdict
}

/// One pass over `candidates` under the single pass `deadline` (#902): every
/// walk takes it, and once `expired` (the between-candidate check of that
/// deadline) holds, no later candidate is walked.
fn reclaim_strays_until(
    candidates: &[StrayCandidate],
    params: &StrayParams,
    custody_proven: bool,
    deadline: Instant,
    mut expired: impl FnMut() -> bool,
    mut recheck_custody: impl FnMut(&StrayCandidate) -> bool,
) -> SandboxStrayTargetsV1 {
    let measure_until = (Instant::now() + MAX_MEASURE_DURATION).min(deadline);
    let mut entries = Vec::new();
    let mut result = SandboxStrayTargetsV1::default();
    for candidate in candidates {
        let cut = expired();
        let mut verdict = if cut {
            cut_by_pass_deadline(&candidate.path)
        } else {
            reclaim_one(
                &candidate.path,
                params,
                deadline,
                measure_until,
                custody_proven,
            )
        };
        // macOS only audits: release the Store during slow native/filesystem
        // proof, then fail closed if its custody snapshot changed. This never
        // authorizes deletion, which would need a continuous custody fence.
        if !cut && custody_proven && !recheck_custody(candidate) {
            verdict.outcome = Outcome::Unreadable;
            verdict.check = Some("stray_custody_unproven".into());
        }
        if verdict.outcome == Outcome::Absent && verdict.reclaimed_bytes == 0 {
            // A stage-only directory that finished, or nothing at all.
            if !verdict.staged_pending {
                continue;
            }
        }
        result.total_count += 1;
        result.total_measured_bytes = result
            .total_measured_bytes
            .saturating_add(verdict.measured_bytes);
        result.reclaimed_bytes = result
            .reclaimed_bytes
            .saturating_add(verdict.reclaimed_bytes);
        entries.push(SandboxStrayTargetV1 {
            name: candidate.name.clone(),
            kind: candidate.kind,
            session_id: candidate.session_id.map(|id| id.to_string()),
            outcome: verdict.outcome,
            check: verdict.check,
            process_scan: verdict.process_scan,
            idle_secs: verdict.idle.map(|idle| idle.as_secs()),
            measured_bytes: verdict.measured_bytes,
            measured_truncated: verdict.measured_truncated,
            reclaimed_bytes: verdict.reclaimed_bytes,
            staged_pending: verdict.staged_pending,
        });
    }
    result.incomplete_count = count_incomplete(&entries);
    result.entries = bounded_sample(entries);
    result
}

/// How incomplete an entry's evidence is (#904), lowest kept first: a walk
/// the pass deadline cut, then a size cut short by its entry budget, then a
/// complete entry.
fn incompleteness_rank(entry: &SandboxStrayTargetV1) -> u8 {
    if entry.check.as_deref() == Some(PASS_DEADLINE_CHECK) {
        return 0;
    }
    if entry.measured_truncated {
        return 1;
    }
    2
}

/// Whether an entry's evidence is incomplete (#908): every kind ranked below a
/// complete entry, so a macOS cut measurement (`target_measurement_incomplete`,
/// rank 1) counts like a Linux deadline cut (`duration_budget`, rank 0).
fn is_incomplete(entry: &SandboxStrayTargetV1) -> bool {
    incompleteness_rank(entry) < 2
}

/// Strays whose evidence is incomplete (#908), the count the report carries.
fn count_incomplete(entries: &[SandboxStrayTargetV1]) -> u32 {
    let count = entries.iter().filter(|entry| is_incomplete(entry)).count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The bounded sample, largest first. The cap never drops a deadline-cut or
/// otherwise incomplete entry while it keeps a complete one (#904): a cut
/// entry has no size, so ranking by size alone would drop it first. Only past
/// [`SANDBOX_STRAY_TARGETS_SAMPLES_MAX`] incomplete entries are any left out;
/// `incomplete_count` and the totals still count them (#908) and the pass logs
/// how many.
fn bounded_sample(mut entries: Vec<SandboxStrayTargetV1>) -> Vec<SandboxStrayTargetV1> {
    let largest_first = |left: &SandboxStrayTargetV1, right: &SandboxStrayTargetV1| {
        let size = |entry: &SandboxStrayTargetV1| entry.measured_bytes.max(entry.reclaimed_bytes);
        size(right)
            .cmp(&size(left))
            .then_with(|| left.name.cmp(&right.name))
    };
    let cut_total = entries.iter().filter(|entry| is_incomplete(entry)).count();
    entries.sort_by(|left, right| {
        incompleteness_rank(left)
            .cmp(&incompleteness_rank(right))
            .then_with(|| largest_first(left, right))
    });
    entries.truncate(SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
    let cut_omitted = cut_total.saturating_sub(entries.len());
    if cut_omitted > 0 {
        tracing::warn!(
            cut_total,
            cut_omitted,
            "Stray target pass: more incomplete strays than the sample holds; the report's incomplete_count counts every one"
        );
    }
    entries.sort_by(largest_first);
    entries
}

/// How long a pass waits for the Store before skipping the store-backed work.
const STORE_WAIT: Duration = Duration::from_secs(5);
/// Entries one runaway-size measurement may visit. A cut-short walk is a lower
/// bound, so a very large target can read low but never high.
const RUNAWAY_MEASURE_ENTRIES: u64 = 2_000_000;
/// Wall clock one runaway-size pass may spend; the rest waits for the next.
const RUNAWAY_PASS_BUDGET: Duration = Duration::from_secs(30);
/// Quiet period between two runaway-size passes.
pub const RUNAWAY_DISK_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// One daemon pass: list the sandbox directories holding a `target/`, ask the
/// Store who owns each, and reclaim (or in a dry run size) the stray ones.
/// `None` when no sandbox directory holds a `target/` or the Store is busy.
pub fn pass(
    runtime: &tokio::runtime::Runtime,
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    base: &Path,
    trigger: &'static str,
    params: &StrayParams,
) -> Option<SandboxStrayTargetsV1> {
    let directories = directories_with_target(base);
    if directories.is_empty() {
        return None;
    }
    // A store error fails closed: the directory is treated as owned.
    let candidates = runtime.block_on(async {
        let store = tokio::time::timeout(STORE_WAIT, store.lock()).await.ok()?;
        Some(classify(directories, |path| {
            store.stray_target_owner(&path.to_string_lossy()).ok()
        }))
    })?;
    if candidates.is_empty() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = trigger;
        use rsid_store::sandbox::target_reclaim::{ReclaimPassState, with_reclaim_pass_state};
        let state = ReclaimPassState::new();
        // #902: one deadline. The descriptor walks charge this pass state, so
        // the stray pass deadline never outlives its duration budget.
        let mut bounded = *params;
        bounded.max_remove_duration = params.max_remove_duration.min(state.remaining_duration());
        let report = with_reclaim_pass_state(&state, || {
            reclaim_strays_rechecking_custody(&candidates, &bounded, true, |candidate| {
                runtime.block_on(async {
                    let Ok(store) = tokio::time::timeout(STORE_WAIT, store.lock()).await else {
                        return false;
                    };
                    classify(
                        vec![(candidate.name.clone(), candidate.path.clone())],
                        |path| store.stray_target_owner(&path.to_string_lossy()).ok(),
                    ) == [candidate.clone()]
                })
            })
        });
        Some(report)
    }
    #[cfg(not(target_os = "macos"))]
    let report = reclaim_strays(&candidates, params);
    #[cfg(not(target_os = "macos"))]
    if !params.dry_run
        && (report.reclaimed_bytes > 0 || report.entries.iter().any(|e| e.staged_pending))
    {
        tracing::info!(
            trigger,
            strays = report.total_count,
            reclaimed_bytes = report.reclaimed_bytes,
            "Stray sandbox target reclaim pass completed"
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(report)
    }
}

/// The `target/` subdirectory `scripts/scoped-test` builds its baseline in
/// (#1963); removed when the run settles.
const SCOPED_BASELINES_DIR: &str = "scoped-baselines";

/// Sizes of one `target/`, the transient scoped-test baseline apart (#2782).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TargetSizes {
    /// Everything except `scoped-baselines`: what the threshold judges.
    own_bytes: u64,
    /// `scoped-baselines`: the worker's own `scoped_test` baseline build.
    baseline_bytes: u64,
    truncated: bool,
    /// The pass deadline cut the walk (#904): the sizes are a lower bound.
    deadline_cut: bool,
}

/// Allocated bytes of `target`, with `scoped-baselines` measured separately.
/// Every walk takes the pass `deadline` (#904): an expired one sizes nothing,
/// and a walk it cuts stops the rest, reported `deadline_cut` and truncated.
fn measure_target(target: &Path, budget: u64, deadline: Instant) -> TargetSizes {
    let mut sizes = TargetSizes {
        own_bytes: 0,
        baseline_bytes: 0,
        truncated: true,
        deadline_cut: true,
    };
    if Instant::now() >= deadline {
        return sizes;
    }
    (sizes.own_bytes, sizes.truncated) = measure_node(target);
    sizes.deadline_cut = false;
    let Ok(children) = fs::read_dir(target) else {
        return sizes;
    };
    for child in children.flatten() {
        let (bytes, cut) =
            crate::shared_target_reclaim::measure_until(&child.path(), budget, deadline);
        if child.file_name() == SCOPED_BASELINES_DIR {
            sizes.baseline_bytes += bytes;
        } else {
            sizes.own_bytes += bytes;
        }
        sizes.truncated |= cut;
        if cut && Instant::now() >= deadline {
            sizes.deadline_cut = true;
            return sizes;
        }
    }
    sizes
}

/// Allocated bytes of the directory entry itself, children excluded.
fn measure_node(path: &Path) -> (u64, bool) {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).map_or((0, true), |meta| (meta.blocks().saturating_mul(512), false))
}

/// How many distinct `rsid-<hash>` binaries `target/debug/deps` holds. Cargo
/// names each by a hash of its feature set, so more than one means the target
/// carries several builds of the daemon (a per-shard feature build).
fn rsid_test_binary_sets(target: &Path) -> usize {
    let binaries_in = |dir: &Path| {
        fs::read_dir(dir).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .and_then(|name| name.strip_prefix("rsid-"))
                        .is_some_and(is_unit_hash)
                })
                .count()
        })
    };
    let flat = binaries_in(&target.join("debug").join(DEPS_DIR));
    // #7839: in the per-unit layout each test binary is `debug/build/rsid/<hash>/out/rsid-<hash>`.
    let per_unit = read_per_unit_dirs(&target.join("debug").join(BUILD_DIR)).map_or(0, |units| {
        units
            .iter()
            .filter(|unit| unit.package == "rsid")
            .map(|unit| binaries_in(&unit.path.join(UNIT_OUT_DIR)))
            .sum()
    });
    flat + per_unit
}

/// Tell the owning manager about each running worker whose `target/` passed
/// `threshold_bytes` (#2682, #121). Measures only sandboxes an unfinished
/// session owns, rotates the starting directory so a slow measurement cannot
/// starve the rest, and runs at most once per `min_interval` (`last_run` holds
/// the previous start). Returns each session told and where the record went.
pub fn runaway_disk_pass(
    runtime: &tokio::runtime::Runtime,
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    base: &Path,
    last_run: &std::sync::Mutex<Option<Instant>>,
    min_interval: Duration,
    threshold_bytes: u64,
) -> Vec<(Uuid, RunawayNoticeRoute)> {
    static ROTATION: AtomicUsize = AtomicUsize::new(0);
    {
        let mut last = last_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|started| started.elapsed() < min_interval) {
            return Vec::new();
        }
        *last = Some(Instant::now());
    }
    let mut directories = directories_with_target(base);
    if directories.is_empty() {
        return Vec::new();
    }
    let offset = ROTATION.fetch_add(1, Ordering::Relaxed) % directories.len();
    directories.rotate_left(offset);
    let deadline = Instant::now() + RUNAWAY_PASS_BUDGET;
    runaway_disk_pass_until(
        runtime,
        store,
        directories,
        threshold_bytes,
        deadline,
        || Instant::now() >= deadline,
    )
    .told
}

/// What one runaway-size pass did: who was told, and the sandbox whose size
/// walk the pass deadline cut (#904), whose size is then only a lower bound.
#[derive(Debug, Default)]
struct RunawayPass {
    told: Vec<(Uuid, RunawayNoticeRoute)>,
    cut_short: Option<String>,
}

/// One runaway-size pass over `directories` under the single pass `deadline`
/// (#904): every size walk takes it, and once `expired` (the between-directory
/// check of that deadline) holds, or a walk was cut, no later one is measured.
/// A cut walk below the threshold proves nothing and tells nobody; it is
/// logged as incomplete, never read as a small target.
fn runaway_disk_pass_until(
    runtime: &tokio::runtime::Runtime,
    store: &Arc<rsid_core::store_lock::Mutex<Store>>,
    directories: Vec<(String, PathBuf)>,
    threshold_bytes: u64,
    deadline: Instant,
    mut expired: impl FnMut() -> bool,
) -> RunawayPass {
    let total = directories.len();
    let mut pass = RunawayPass::default();
    for (index, (name, path)) in directories.into_iter().enumerate() {
        if expired() {
            tracing::info!(
                unmeasured = total - index,
                "Disk andon: the runaway size pass reached its deadline; the rest waits for the next pass"
            );
            break;
        }
        let owner = runtime.block_on(async {
            let store = tokio::time::timeout(STORE_WAIT, store.lock()).await.ok()?;
            store
                .running_sandbox_owner(&path.to_string_lossy())
                .ok()
                .flatten()
        });
        let Some(session_id) = owner else {
            continue;
        };
        let target = path.join("target");
        let sizes = measure_target(&target, RUNAWAY_MEASURE_ENTRIES, deadline);
        let bytes = sizes.own_bytes;
        let truncated = sizes.truncated;
        let cut = sizes.deadline_cut;
        if cut {
            tracing::info!(
                %session_id,
                sandbox = %name,
                lower_bound_gib = bytes >> 30,
                check = PASS_DEADLINE_CHECK,
                unmeasured = total - index - 1,
                "Disk andon: the pass deadline cut a runaway size walk; its size is incomplete"
            );
            pass.cut_short = Some(name.clone());
        }
        if cut && bytes < threshold_bytes {
            break;
        }
        if bytes < threshold_bytes {
            continue;
        }
        let scoped_test_live = runtime
            .block_on(async {
                let store = tokio::time::timeout(STORE_WAIT, store.lock()).await.ok()?;
                store
                    .sandbox_has_live_scoped_test(&path.to_string_lossy())
                    .ok()
            })
            .unwrap_or(false);
        let report = RunawayDiskReport {
            session_id,
            sandbox: name.clone(),
            target_bytes: bytes,
            baseline_bytes: sizes.baseline_bytes,
            truncated,
            threshold_bytes,
            scoped_test_live,
            shard_copies: rsid_test_binary_sets(&target) > 1,
            observed_at: chrono::Utc::now(),
        };
        let route = runtime.block_on(async {
            let store = tokio::time::timeout(STORE_WAIT, store.lock()).await.ok()?;
            store
                .record_runaway_disk_notice(&report)
                .map_err(|error| {
                    tracing::warn!(%session_id, %error, "runaway disk notice deferred");
                })
                .ok()
        });
        tracing::warn!(
            %session_id,
            sandbox = %name,
            target_gib = bytes >> 30,
            scoped_baseline_gib = sizes.baseline_bytes >> 30,
            scoped_test_live,
            threshold_gib = threshold_bytes >> 30,
            lower_bound = truncated,
            route = ?route,
            "Disk andon: a running worker's target/ passed the per-sandbox threshold"
        );
        if let Some(route) = route {
            pass.told.push((session_id, route));
        }
        if cut {
            break;
        }
    }
    pass
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    // #1660: use canonical tempdir roots so macOS PinnedSandboxRoot never rejects symlinked TMPDIR ancestors.
    fn sandbox_with_target() -> (crate::test_support::CanonicalTempDir, PathBuf) {
        let base = crate::test_support::canonical_tempdir().unwrap();
        let sandbox = add_sandbox(base.path(), 7);
        (base, sandbox)
    }

    fn add_sandbox(base: &Path, id: u128) -> PathBuf {
        let sandbox = base.join(Uuid::from_u128(id).to_string());
        for sub in [
            "debug/deps",
            "debug/.fingerprint",
            "debug/build",
            "release/deps",
        ] {
            fs::create_dir_all(sandbox.join("target").join(sub)).unwrap();
        }
        fs::write(sandbox.join("target/debug/deps/rsid"), vec![1u8; 8192]).unwrap();
        fs::create_dir_all(sandbox.join("src")).unwrap();
        fs::write(sandbox.join("src/lib.rs"), b"fn main() {}").unwrap();
        sandbox
    }

    /// Three stray sandboxes under one base, as one pass would list them.
    fn three_strays() -> (crate::test_support::CanonicalTempDir, Vec<StrayCandidate>) {
        let base = crate::test_support::canonical_tempdir().unwrap();
        let candidates = [21, 22, 23]
            .map(|id| {
                candidate(
                    &add_sandbox(base.path(), id),
                    SandboxStrayTargetKind::Orphan,
                )
            })
            .to_vec();
        (base, candidates)
    }

    fn entry_named<'a>(
        report: &'a SandboxStrayTargetsV1,
        candidate: &StrayCandidate,
    ) -> &'a SandboxStrayTargetV1 {
        report
            .entries
            .iter()
            .find(|entry| entry.name == candidate.name)
            .unwrap_or_else(|| panic!("{} reported: {report:?}", candidate.name))
    }

    /// The incomplete shape a deadline-cut candidate is reported in: the
    /// 30-second ReclaimPassState's `duration_budget`, never a clean verdict.
    fn assert_cut_by_deadline(entry: &SandboxStrayTargetV1) {
        assert_eq!(entry.outcome, Outcome::Unreadable, "{entry:?}");
        assert_eq!(entry.check.as_deref(), Some("duration_budget"), "{entry:?}");
        assert!(entry.measured_truncated, "{entry:?}");
        assert_eq!(entry.measured_bytes, 0, "{entry:?}");
        assert_eq!(entry.idle_secs, None, "the age walk never ran: {entry:?}");
        assert_eq!(entry.reclaimed_bytes, 0, "{entry:?}");
    }

    /// #902: the age walk honours the pass deadline.
    #[test]
    fn the_age_walk_stops_at_an_expired_pass_deadline() {
        let (_base, sandbox) = sandbox_with_target();
        let target = sandbox.join("target");
        assert_eq!(
            newest_write_until(&target, MAX_SCAN_ENTRIES, Some(Instant::now())),
            Err("duration_budget")
        );
        let live = newest_write_until(
            &target,
            MAX_SCAN_ENTRIES,
            Some(Instant::now() + Duration::from_secs(60)),
        );
        assert!(live.is_ok(), "{live:?}");
        assert_eq!(live, newest_write(&target, MAX_SCAN_ENTRIES));
    }

    /// #902: a candidate whose age walk the deadline cut is never reclaimed,
    /// even under pressure.
    #[test]
    fn a_deadline_cut_age_walk_keeps_the_target_under_pressure() {
        let (_base, sandbox) = sandbox_with_target();
        let expired = Instant::now();
        let verdict = reclaim_one(&sandbox, &params(5, true, false), expired, expired, false);
        assert_eq!(verdict.outcome, Outcome::Unreadable);
        assert_eq!(verdict.check.as_deref(), Some("duration_budget"));
        assert_eq!(verdict.reclaimed_bytes, 0);
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
    }

    /// #902: an already-expired pass deadline walks no candidate; every one
    /// is reported incomplete and every target stays, dry run or not.
    #[test]
    fn an_expired_pass_deadline_reports_every_candidate_incomplete() {
        for dry_run in [true, false] {
            let (_base, candidates) = three_strays();
            let report = reclaim_strays_until(
                &candidates,
                &params(5, true, dry_run),
                false,
                Instant::now(),
                || true,
                |_| true,
            );
            assert_eq!(report.total_count, 3, "{report:?}");
            assert_eq!(report.reclaimed_bytes, 0, "{report:?}");
            for candidate in &candidates {
                assert_cut_by_deadline(entry_named(&report, candidate));
                assert!(candidate.path.join("target/debug/deps/rsid").is_file());
            }
            report.validate_wire().unwrap();
        }
    }

    /// #902: when the deadline passes between candidates, the walked one
    /// keeps its full result and no later one is walked.
    #[test]
    fn a_deadline_cut_between_candidates_keeps_earlier_results() {
        let (_base, candidates) = three_strays();
        let mut checks = 0;
        let report = reclaim_strays_until(
            &candidates,
            &params(5, true, true),
            false,
            Instant::now() + Duration::from_secs(60),
            || {
                checks += 1;
                checks > 1
            },
            |_| true,
        );
        assert_eq!(report.total_count, 3, "{report:?}");
        let walked = entry_named(&report, &candidates[0]);
        assert!(walked.idle_secs.is_some(), "{walked:?}");
        assert!(walked.measured_bytes >= 8192, "{walked:?}");
        assert!(!walked.measured_truncated, "{walked:?}");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(walked.outcome, Outcome::WouldReclaim, "{walked:?}");
        for later in &candidates[1..] {
            assert_cut_by_deadline(entry_named(&report, later));
        }
        report.validate_wire().unwrap();
    }

    /// #902 control: a live deadline walks and sizes every candidate.
    #[test]
    fn a_live_pass_deadline_walks_every_candidate() {
        let (_base, candidates) = three_strays();
        let report = reclaim_strays(&candidates, &params(5, true, true));
        assert_eq!(report.total_count, 3, "{report:?}");
        for candidate in &candidates {
            let entry = entry_named(&report, candidate);
            assert!(entry.idle_secs.is_some(), "{entry:?}");
            assert!(entry.measured_bytes >= 8192, "{entry:?}");
            assert!(!entry.measured_truncated, "{entry:?}");
            #[cfg(not(target_os = "macos"))]
            assert_eq!(entry.outcome, Outcome::WouldReclaim, "{entry:?}");
        }
    }

    fn params(hours_later: u32, pressure: bool, dry_run: bool) -> StrayParams {
        let mut params = StrayParams::new(Duration::from_secs(900), pressure, dry_run);
        params.now = SystemTime::now() + HOUR * hours_later;
        params
    }

    fn candidate(sandbox: &Path, kind: SandboxStrayTargetKind) -> StrayCandidate {
        StrayCandidate {
            name: sandbox.file_name().unwrap().to_string_lossy().into_owned(),
            path: sandbox.to_path_buf(),
            kind,
            session_id: None,
        }
    }

    // Linux-shaped by design (#1309): macOS refuses stray deletion outright
    // (`stray_custody_unproven`); `macos_unproven_custody_refuses_every_stray_shape`
    // and `macos_non_dry_pass_retains_targets_and_staged_remnants` assert that.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_idle_orphan_target_is_removed_under_pressure_and_its_source_is_kept() {
        let (_base, sandbox) = sandbox_with_target();
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, true, false),
        );
        assert_eq!(report.total_count, 1);
        assert_eq!(report.entries[0].outcome, Outcome::Reclaimed, "{report:?}");
        assert!(report.reclaimed_bytes >= 8192, "{report:?}");
        assert!(!sandbox.join("target").exists());
        assert!(
            sandbox.join("src/lib.rs").is_file(),
            "only build output is removed"
        );
    }

    // Linux-shaped by design (#1309): on macOS custody is unproven before the
    // dry run, so no `WouldReclaim` verdict exists there.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_dry_run_sizes_the_target_and_changes_nothing() {
        let (_base, sandbox) = sandbox_with_target();
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Detached)],
            &params(5, true, true),
        );
        assert_eq!(
            report.entries[0].outcome,
            Outcome::WouldReclaim,
            "{report:?}"
        );
        assert!(report.entries[0].measured_bytes >= 8192, "{report:?}");
        assert_eq!(report.reclaimed_bytes, 0);
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
    }

    // Linux-shaped by design (#1309): macOS checks custody before pressure, so
    // `PressureInactive` is unreachable there.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn without_pressure_nothing_is_removed() {
        let (_base, sandbox) = sandbox_with_target();
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, false, false),
        );
        assert_eq!(report.entries[0].outcome, Outcome::PressureInactive);
        assert!(sandbox.join("target").is_dir());
    }

    // The macOS counterpart of the three Linux-shaped tests above (#1309): the
    // same fixtures (idle orphan under pressure, detached dry run, no pressure)
    // all stop at `stray_custody_unproven` and change nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_unproven_custody_refuses_every_stray_shape() {
        for (kind, pressure, dry_run) in [
            (SandboxStrayTargetKind::Orphan, true, false),
            (SandboxStrayTargetKind::Detached, true, true),
            (SandboxStrayTargetKind::Orphan, false, false),
        ] {
            let (_base, sandbox) = sandbox_with_target();
            let report =
                reclaim_strays(&[candidate(&sandbox, kind)], &params(5, pressure, dry_run));
            assert_eq!(report.entries[0].outcome, Outcome::Unreadable, "{report:?}");
            assert_eq!(
                report.entries[0].check.as_deref(),
                Some("stray_custody_unproven"),
                "{report:?}"
            );
            assert_eq!(report.reclaimed_bytes, 0, "{report:?}");
            assert!(sandbox.join("target/debug/deps/rsid").is_file());
            assert!(sandbox.join("src/lib.rs").is_file());
        }
    }

    #[test]
    fn a_recently_written_target_is_kept() {
        let (_base, sandbox) = sandbox_with_target();
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Orphan)],
            &params(0, true, false),
        );
        assert_eq!(report.entries[0].outcome, Outcome::Fresh, "{report:?}");
        assert!(sandbox.join("target").is_dir());
    }

    #[test]
    fn a_held_cargo_lock_keeps_the_target() {
        let (_base, sandbox) = sandbox_with_target();
        let lock = sandbox.join("target/debug/.cargo-lock");
        fs::write(&lock, b"").unwrap();
        let held = File::open(&lock).unwrap();
        assert!(try_lock_exclusive(&held).unwrap());
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, true, false),
        );
        assert_eq!(report.entries[0].outcome, Outcome::LockHeld, "{report:?}");
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
    }

    #[test]
    fn a_symlinked_target_is_never_followed() {
        let base = crate::test_support::canonical_tempdir().unwrap();
        let sandbox = base.path().join(Uuid::from_u128(9).to_string());
        let elsewhere = base.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("keep"), b"x").unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        std::os::unix::fs::symlink(&elsewhere, sandbox.join("target")).unwrap();
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, true, false),
        );
        assert_eq!(report.entries[0].outcome, Outcome::Unsafe, "{report:?}");
        assert!(elsewhere.join("keep").is_file());
    }

    #[test]
    fn listing_skips_non_sandbox_names_and_claimed_directories() {
        let (base, sandbox) = sandbox_with_target();
        fs::create_dir_all(base.path().join("jobs/target")).unwrap();
        let claimed = base.path().join(Uuid::from_u128(8).to_string());
        fs::create_dir_all(claimed.join("target")).unwrap();
        let no_target = base.path().join(Uuid::from_u128(10).to_string());
        fs::create_dir_all(&no_target).unwrap();

        let directories = directories_with_target(base.path());
        assert_eq!(directories.len(), 2, "{directories:?}");
        let found = classify(directories, |path| {
            Some(if path == claimed {
                StrayTargetOwner::Claimed
            } else {
                StrayTargetOwner::Orphan
            })
        });
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, sandbox);
        assert_eq!(found[0].kind, SandboxStrayTargetKind::Orphan);
    }

    #[test]
    fn a_staged_remainder_is_finished_by_the_next_pass() {
        let (_base, sandbox) = sandbox_with_target();
        let stage = sandbox.join(format!("{STAGE_PREFIX}1"));
        fs::rename(sandbox.join("target"), &stage).unwrap();
        assert_eq!(directories_with_target(sandbox.parent().unwrap()).len(), 1);
        let report = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Detached)],
            &params(5, true, false),
        );
        #[cfg(not(target_os = "macos"))]
        {
            assert!(!stage.exists(), "{report:?}");
            assert!(report.reclaimed_bytes >= 8192, "{report:?}");
        }
        #[cfg(target_os = "macos")]
        {
            assert!(stage.join("debug/deps/rsid").is_file(), "{report:?}");
            assert!(report.entries[0].staged_pending, "{report:?}");
            assert_eq!(report.reclaimed_bytes, 0);
        }
        assert!(sandbox.join("src/lib.rs").is_file());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_owned_stray_audit_retains_active_unknown_and_unproven() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        use std::io::Write;
        let (base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let audit_base = fs::canonicalize(base.path()).unwrap();
        let (store, _) = store_with_session(
            &sandbox,
            SessionStatus::Completed,
            SandboxCleanupState::Failed,
            960,
        );
        let runtime = runtime();
        let params = params(5, true, true);
        let audit = || pass(&runtime, &store, &audit_base, "test960", &params).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(sandbox.join("target/debug"))
            .spawn()
            .unwrap();
        let held = process_scan_macos::with_test_inventory(vec![child.id() as i32], audit);
        // Always reap our disposable child before checking assertions.
        child.kill().expect("kill owned holder");
        child.wait().expect("reap owned holder");
        writeln!(
            std::io::stdout(),
            "960 active {}",
            serde_json::to_string(&held).unwrap()
        )
        .unwrap();
        assert_eq!(held.entries[0].outcome, Outcome::LiveConsumer, "{held:?}");
        assert!(held.entries[0].measured_bytes >= 8192, "{held:?}");
        assert_eq!(held.reclaimed_bytes, 0);
        let released = process_scan_macos::with_test_inventory(vec![], audit);
        writeln!(
            std::io::stdout(),
            "960 released {}",
            serde_json::to_string(&released).unwrap()
        )
        .unwrap();
        assert!(released.entries[0].measured_bytes >= 8192, "{released:?}");
        assert_eq!(
            released.entries[0].outcome,
            Outcome::WouldReclaim,
            "{released:?}"
        );
        assert!(!released.entries[0].measured_truncated);
        // The fixture suffix is only recognized for directories. Authored
        // regular data with that name must retain the whole target.
        fs::write(sandbox.join("target/unknown-fixtures"), vec![2u8; 8192]).unwrap();
        let unknown = process_scan_macos::with_test_inventory(vec![], audit);
        writeln!(
            std::io::stdout(),
            "960 unknown {}",
            serde_json::to_string(&unknown).unwrap()
        )
        .unwrap();
        assert_eq!(unknown.entries[0].outcome, Outcome::Unreadable);
        assert_eq!(
            unknown.entries[0].check.as_deref(),
            Some("target_entry_unrecognized:unknown-fixtures")
        );
        assert!(unknown.entries[0].measured_bytes >= 16384);
        let unproven = reclaim_strays(
            &[candidate(&sandbox, SandboxStrayTargetKind::Detached)],
            &params,
        );
        writeln!(
            std::io::stdout(),
            "960 unproven {}",
            serde_json::to_string(&unproven).unwrap()
        )
        .unwrap();
        assert_eq!(
            unproven.entries[0].check.as_deref(),
            Some("stray_custody_unproven")
        );
        assert!(unproven.entries[0].measured_bytes >= 16384);
        assert!(sandbox.join("target/unknown-fixtures").is_file());
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
        unknown.validate_wire().unwrap();
        released.validate_wire().unwrap();
        held.validate_wire().unwrap();
        let scan = held.entries[0].process_scan.as_ref().unwrap();
        assert_eq!(
            scan.refusal,
            rsi_common::sandbox_storage::SandboxStrayProcessRefusal::RefusedActiveConsumer
        );
        assert!(scan.blocker_count >= 1);
        let holder = scan
            .blockers
            .iter()
            .find(|blocker| {
                blocker.proof
                    == rsi_common::sandbox_storage::SandboxStrayProcessProof::ActiveConsumer
            })
            .expect("bounded report keeps known holder metadata");
        assert!(holder.name.as_ref().is_some_and(|name| !name.is_empty()));
        assert_eq!(holder.platform_binary, Some(true));
        assert!(holder.metadata_identity_verified);
        assert_eq!(scan.attempts, 1);
        assert!(!held.entries[0].measured_truncated);
        assert!(!unknown.entries[0].measured_truncated);
        assert!(!unproven.entries[0].measured_truncated);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_refused_measurement_is_independent_and_incomplete_is_explicit() {
        let (_base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut params = params(5, true, true);
        params.max_scan_entries = 0;
        let refused = reclaim_one(&sandbox, &params, deadline, deadline, true);
        assert_eq!(refused.outcome, Outcome::Unreadable);
        assert_eq!(refused.check.as_deref(), Some("scan_budget"));
        assert!(refused.measured_bytes >= 8192);
        assert!(!refused.measured_truncated);
        let incomplete = reclaim_one(&sandbox, &params, deadline, Instant::now(), true);
        assert_eq!(incomplete.outcome, Outcome::Unreadable);
        assert!(incomplete.measured_truncated);
        assert_eq!(incomplete.reclaimed_bytes, 0);
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
        use std::io::Write;
        writeln!(std::io::stdout(), "960 FIXTURE refused scan_budget: measured={} complete={}; expired measurement: measured={} incomplete={}", refused.measured_bytes, !refused.measured_truncated, incomplete.measured_bytes, incomplete.measured_truncated).unwrap();
    }

    /// Replace `<sandbox>/target` with a different directory (new inode) by
    /// moving the proven one aside; `extra` shapes the replacement tree.
    #[cfg(target_os = "macos")]
    fn replace_target(sandbox: &Path, extra: Option<&str>) {
        fs::rename(sandbox.join("target"), sandbox.join("old-target")).unwrap();
        for sub in ["debug/deps", "debug/.fingerprint", "debug/build"] {
            fs::create_dir_all(sandbox.join("target").join(sub)).unwrap();
        }
        fs::write(sandbox.join("target/debug/deps/rsid"), vec![1u8; 8192]).unwrap();
        if let Some(name) = extra {
            fs::write(sandbox.join("target").join(name), vec![2u8; 8192]).unwrap();
        }
    }
    /// A verdict as `inspect_and_reclaim` hands it to the final sizing once the
    /// layout proof and process census passed: eligible, with the pin the
    /// proof was bound to. Built directly so the process census of the host
    /// (#1302) cannot stand in for the identity check under test.
    #[cfg(target_os = "macos")]
    fn eligible_pinned_verdict(sandbox: &Path) -> Verdict {
        use rsid_store::sandbox::target_reclaim::PinnedSandboxRoot;
        let id = Uuid::parse_str(sandbox.file_name().unwrap().to_str().unwrap()).unwrap();
        let root = PinnedSandboxRoot::open(sandbox.parent().unwrap(), sandbox, id).unwrap();
        let pin = root.pin_stray_target_checked().unwrap();
        root.prove_stray_target_layout_checked(&pin).unwrap();
        let mut verdict = Verdict::new(Outcome::WouldReclaim, None, Some(HOUR * 5));
        verdict.pinned = Some(PinnedStray { root, pin });
        verdict
    }

    #[cfg(target_os = "macos")]
    fn final_sizing(sandbox: &Path, mut verdict: Verdict) -> Verdict {
        size_pinned_target(
            sandbox,
            &mut verdict,
            Instant::now() + Duration::from_secs(10),
        );
        verdict
    }

    /// #1307: the pinned, unchanged target stays eligible and is sized.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_pinned_unchanged_target_stays_eligible_with_its_size() {
        let (_base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let verdict = final_sizing(&sandbox, eligible_pinned_verdict(&sandbox));
        assert_eq!(
            verdict.outcome,
            Outcome::WouldReclaim,
            "{:?}",
            verdict.check
        );
        assert!(verdict.measured_bytes >= 8192);
        assert!(!verdict.measured_truncated);
    }

    /// #1307: a target replaced after the layout proof and before the final
    /// sizing is not eligible, whether the replacement is another recognized
    /// tree (new inode, same-looking contents) or carries unknown contents; the
    /// refused replacement keeps its own size evidence and source stays.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_replacement_between_proof_and_sizing_is_not_eligible() {
        for extra in [None, Some("unknown-fixtures")] {
            let (_base, sandbox) = sandbox_with_target();
            let sandbox = fs::canonicalize(sandbox).unwrap();
            let pinned = eligible_pinned_verdict(&sandbox);
            replace_target(&sandbox, extra);
            let verdict = final_sizing(&sandbox, pinned);
            assert_eq!(verdict.outcome, Outcome::Unreadable, "{extra:?}");
            assert_eq!(
                verdict.check.as_deref(),
                Some("target_identity_changed"),
                "{extra:?}"
            );
            assert!(verdict.measured_bytes >= 8192, "{extra:?}");
            assert!(!verdict.measured_truncated, "{extra:?}");
            assert_eq!(verdict.reclaimed_bytes, 0);
            assert!(sandbox.join("src/lib.rs").is_file());
            assert!(sandbox.join("old-target/debug/deps/rsid").is_file());
        }
    }

    /// #1307: the pinned directory keeping its inode but gaining an unknown
    /// entry or changing contents after the proof also fails closed.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_in_place_change_between_proof_and_sizing_is_not_eligible() {
        let (_base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let pinned = eligible_pinned_verdict(&sandbox);
        fs::write(sandbox.join("target/unknown-fixtures"), vec![2u8; 8192]).unwrap();
        let verdict = final_sizing(&sandbox, pinned);
        assert_eq!(verdict.outcome, Outcome::Unreadable);
        assert!(verdict.check.is_some());
        assert!(verdict.measured_bytes >= 16384);

        let (_base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let pinned = eligible_pinned_verdict(&sandbox);
        fs::write(sandbox.join("target/debug/deps/late"), vec![3u8; 8192]).unwrap();
        let verdict = final_sizing(&sandbox, pinned);
        assert_eq!(verdict.outcome, Outcome::Unreadable);
        assert_eq!(verdict.check.as_deref(), Some("target_footprint_changed"),);
    }

    fn store_with_session(
        root: &Path,
        status: rsi_common::types::SessionStatus,
        cleanup: rsi_common::types::SandboxCleanupState,
        id: u128,
    ) -> (Arc<rsid_core::store_lock::Mutex<Store>>, Uuid) {
        use rsi_common::types::SandboxKind;
        let store = Store::open_in_memory().unwrap();
        let mut session = rsid_store::test_support::make_test_session();
        session.id = Uuid::from_u128(id);
        session.status = status;
        session.sandbox_kind = Some(SandboxKind::GitWorktree);
        session.sandbox_root = Some(root.to_path_buf());
        session.sandbox_branch = Some("seed/stray-test".into());
        session.sandbox_cleanup_state = Some(cleanup);
        store.insert_session(&session).unwrap();
        (
            Arc::new(rsid_core::store_lock::Mutex::new(store)),
            session.id,
        )
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn audit_custody_recheck_refuses_a_new_owner_and_keeps_size_evidence() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (_base, sandbox) = sandbox_with_target();
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let (store, _) = store_with_session(
            &sandbox,
            SessionStatus::Completed,
            SandboxCleanupState::Failed,
            5691,
        );
        let candidates = {
            let guard = store.try_lock().unwrap();
            classify(vec![("candidate".into(), sandbox.clone())], |path| {
                guard.stray_target_owner(&path.to_string_lossy()).ok()
            })
        };
        assert_eq!(candidates.len(), 1);
        let mut rechecked = 0;
        let report = reclaim_strays_rechecking_custody(
            &candidates,
            &params(5, true, true),
            true,
            |candidate| {
                let guard = store
                    .try_lock()
                    .expect("audit releases Store before recheck");
                let mut owner = rsid_store::test_support::make_test_session();
                owner.sandbox_root = Some(candidate.path.clone());
                owner.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
                owner.status = SessionStatus::Running;
                guard.insert_session(&owner).unwrap();
                rechecked += 1;
                classify(
                    vec![(candidate.name.clone(), candidate.path.clone())],
                    |path| guard.stray_target_owner(&path.to_string_lossy()).ok(),
                ) == [candidate.clone()]
            },
        );
        assert_eq!(rechecked, 1);
        assert_eq!(report.total_count, 1);
        assert_eq!(report.entries[0].outcome, Outcome::Unreadable);
        assert_eq!(
            report.entries[0].check.as_deref(),
            Some("stray_custody_unproven")
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(report.entries[0].measured_bytes >= 8192);
        assert_eq!(report.reclaimed_bytes, 0);
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_non_dry_pass_retains_targets_and_staged_remnants() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, sandbox) = sandbox_with_target();
        let (store, _) = store_with_session(
            &sandbox,
            SessionStatus::Completed,
            SandboxCleanupState::Failed,
            5692,
        );
        let stage = sandbox.join(format!("{STAGE_PREFIX}old"));
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("kept"), b"build output").unwrap();
        let report = pass(
            &runtime(),
            &store,
            base.path(),
            "test",
            &params(5, true, false),
        )
        .unwrap();
        assert_eq!(report.reclaimed_bytes, 0);
        assert!(report.entries[0].staged_pending);
        assert!(stage.join("kept").is_file());
        assert!(sandbox.join("target/debug/deps/rsid").is_file());
    }

    // Linux-shaped by design (#1309): macOS never deletes a stray target
    // (`stray_deletion_custody_unproven`); see
    // `macos_non_dry_pass_retains_targets_and_staged_remnants`.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_pass_reclaims_a_target_only_finished_sessions_name_and_keeps_a_live_one() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, detached) = sandbox_with_target();
        let live = base.path().join(Uuid::from_u128(8).to_string());
        fs::create_dir_all(live.join("target/debug")).unwrap();
        fs::write(live.join("target/debug/keep"), b"x").unwrap();
        let orphan = base.path().join(Uuid::from_u128(10).to_string());
        fs::create_dir_all(orphan.join("target")).unwrap();

        let (store, _) = store_with_session(
            &detached,
            SessionStatus::Archived,
            SandboxCleanupState::Failed,
            1,
        );
        {
            let guard = store.try_lock().unwrap();
            let mut running = rsid_store::test_support::make_test_session();
            running.id = Uuid::from_u128(2);
            running.status = SessionStatus::Running;
            running.sandbox_kind = Some(rsi_common::types::SandboxKind::GitWorktree);
            running.sandbox_root = Some(live.clone());
            running.sandbox_branch = Some("seed/live".into());
            running.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
            guard.insert_session(&running).unwrap();
        }
        let report = pass(
            &runtime(),
            &store,
            base.path(),
            "test",
            &params(5, true, false),
        )
        .unwrap();
        assert_eq!(report.total_count, 2, "{report:?}");
        let kinds = report
            .entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.kind))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            kinds[&detached.file_name().unwrap().to_string_lossy().into_owned()],
            SandboxStrayTargetKind::Detached
        );
        assert_eq!(
            kinds[&orphan.file_name().unwrap().to_string_lossy().into_owned()],
            SandboxStrayTargetKind::Orphan
        );
        assert!(!detached.join("target").exists());
        assert!(!orphan.join("target").exists());
        assert!(
            live.join("target/debug/keep").is_file(),
            "a running session's target is its own"
        );
        assert!(detached.join("src/lib.rs").is_file());
    }

    #[test]
    fn the_disk_andon_tells_about_a_running_worker_over_the_threshold_once_per_interval() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, sandbox) = sandbox_with_target();
        let (store, session) = store_with_session(
            &sandbox,
            SessionStatus::Running,
            SandboxCleanupState::Live,
            3,
        );
        let last = std::sync::Mutex::new(None);
        let runtime = runtime();
        let told = runaway_disk_pass(
            &runtime,
            &store,
            base.path(),
            &last,
            Duration::from_secs(600),
            4096,
        );
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].0, session);
        // Within the interval nothing is measured again.
        assert!(
            runaway_disk_pass(
                &runtime,
                &store,
                base.path(),
                &last,
                Duration::from_secs(600),
                4096
            )
            .is_empty()
        );
        // Under the threshold, or for a finished session, nothing is said.
        let quiet = std::sync::Mutex::new(None);
        assert!(
            runaway_disk_pass(
                &runtime,
                &store,
                base.path(),
                &quiet,
                Duration::ZERO,
                1 << 40
            )
            .is_empty()
        );
    }

    #[test]
    fn the_disk_andon_ignores_a_finished_session() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, sandbox) = sandbox_with_target();
        let (store, _) = store_with_session(
            &sandbox,
            SessionStatus::Completed,
            SandboxCleanupState::Live,
            4,
        );
        let last = std::sync::Mutex::new(None);
        assert!(
            runaway_disk_pass(&runtime(), &store, base.path(), &last, Duration::ZERO, 1).is_empty()
        );
    }

    /// Fill `dir` with `blocks` 4 KiB blocks of real (non-sparse) data.
    fn fill(dir: &Path, name: &str, blocks: usize) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), vec![1u8; blocks * 4096]).unwrap();
    }

    fn start_scoped_test_job(store: &Arc<rsid_core::store_lock::Mutex<Store>>, owner: Uuid) {
        use crate::store::agent_jobs::NewAgentJob;
        use rsi_common::agent_jobs::JobWake;
        let id = Uuid::new_v4();
        let params = serde_json::from_value(
            serde_json::json!({"kind":"test","scoped_test":{"base":"origin/rolling"}}),
        )
        .unwrap();
        store
            .try_lock()
            .unwrap()
            .insert_agent_job(
                &NewAgentJob {
                    id,
                    owner_session_id: owner,
                    project_id: None,
                    name: None,
                    params,
                    cwd: "/x".into(),
                    unit_name: format!("seed-job-{id}"),
                    log_path: "/x/job.log".into(),
                    status_path: "/x/job.status".into(),
                    idempotency_key: None,
                    wake: JobWake::None,
                },
                chrono::Utc::now(),
            )
            .unwrap();
    }

    #[test]
    fn the_baseline_tree_is_measured_apart_from_the_target() {
        let (_base, sandbox) = sandbox_with_target();
        let target = sandbox.join("target");
        fill(&target.join("debug"), "big", 40);
        fill(&target.join("scoped-baselines/run-x"), "base", 30);
        let sizes = measure_target(&target, 1000, live_deadline());
        assert!(sizes.baseline_bytes >= 30 * 4096, "{sizes:?}");
        assert!(sizes.baseline_bytes < 40 * 4096, "{sizes:?}");
        assert!(sizes.own_bytes >= 40 * 4096, "{sizes:?}");
        assert!(sizes.own_bytes < 70 * 4096, "{sizes:?}");
        assert!(!sizes.truncated);
        assert_eq!(rsid_test_binary_sets(&target), 0);
        fill(&target.join("debug/deps"), "rsid-0123456789abcdef", 1);
        fill(&target.join("debug/deps"), "rsid-0123456789abcdef.d", 1);
        assert_eq!(rsid_test_binary_sets(&target), 1);
        fill(&target.join("debug/deps"), "rsid-fedcba9876543210", 1);
        assert_eq!(rsid_test_binary_sets(&target), 2);
    }

    #[test]
    fn rsid_test_binaries_are_counted_in_both_build_dir_layouts_7839() {
        let (_base, sandbox) = sandbox_with_target();
        let target = sandbox.join("target");
        let out =
            |package: &str, hash: &str| target.join(format!("debug/build/{package}/{hash}/out"));
        assert_eq!(rsid_test_binary_sets(&target), 0);
        fill(&out("rsid", "0123456789abcdef"), "rsid-0123456789abcdef", 1);
        fill(
            &out("rsid", "0123456789abcdef"),
            "rsid-0123456789abcdef.d",
            1,
        );
        fill(
            &out("rsid", "fedcba9876543210"),
            "librsid-fedcba9876543210.rlib",
            1,
        );
        fill(&out("rsid", "aaaaaaaaaaaaaaaa"), "rsid", 1);
        fill(
            &out("rsid-store", "1111111111111111"),
            "rsid_store-1111111111111111",
            1,
        );
        assert_eq!(rsid_test_binary_sets(&target), 1);
        fill(&out("rsid", "2222222222222222"), "rsid-2222222222222222", 1);
        assert_eq!(rsid_test_binary_sets(&target), 2);
        fill(&target.join("debug/deps"), "rsid-3333333333333333", 1);
        assert_eq!(
            rsid_test_binary_sets(&target),
            3,
            "a mixed target counts both"
        );
    }

    #[test]
    fn the_age_walk_reads_both_build_dir_layouts_7839() {
        let set = |path: &Path, at: SystemTime| {
            fs::File::open(path).unwrap().set_modified(at).unwrap();
        };
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let new = old + HOUR;
        let base = crate::test_support::canonical_tempdir().unwrap();
        let target = base.path().join("target");
        let unit = target.join("debug/build/rsid/0123456789abcdef");
        let flat = target.join("debug/.fingerprint/rsid-fedcba9876543210");
        for dir in [unit.join("fingerprint"), unit.join("out"), flat.clone()] {
            fs::create_dir_all(dir).unwrap();
        }
        let all = [
            unit.join("fingerprint"),
            unit.join("out"),
            unit.clone(),
            target.join("debug/build/rsid"),
            target.join("debug/build"),
            flat.clone(),
            target.join("debug/.fingerprint"),
            target.join("debug"),
            target.clone(),
        ];
        for path in &all {
            set(path, old);
        }
        assert_eq!(newest_write(&target, MAX_SCAN_ENTRIES), Ok(old));
        set(&flat, new);
        assert_eq!(newest_write(&target, MAX_SCAN_ENTRIES), Ok(new));
        set(&flat, old);
        set(&unit.join("out"), new);
        assert_eq!(newest_write(&target, MAX_SCAN_ENTRIES), Ok(new));
    }

    /// #2782: a worker's own `scoped_test` baseline build, on top of its debug
    /// output, tells nobody to halt it.
    #[test]
    fn the_disk_andon_does_not_count_a_live_scoped_test_baseline() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, sandbox) = sandbox_with_target();
        let target = sandbox.join("target");
        // Scaled from 37 GiB of debug output plus a 6 GiB baseline against 40 GiB.
        fill(&target.join("debug"), "big", 62);
        fill(&target.join("scoped-baselines/run-x"), "base", 12);
        let threshold = 80 * 4096;
        let (store, session) = store_with_session(
            &sandbox,
            SessionStatus::Completed,
            SandboxCleanupState::Live,
            5,
        );
        start_scoped_test_job(&store, session);
        let runtime = runtime();
        let last = std::sync::Mutex::new(None);
        let told = runaway_disk_pass(
            &runtime,
            &store,
            base.path(),
            &last,
            Duration::ZERO,
            threshold,
        );
        assert!(told.is_empty(), "{told:?}");

        // Debug output alone past the threshold is still told, and the record
        // carries no halt while the job is live.
        fill(&target.join("debug"), "more", 20);
        let told = runaway_disk_pass(
            &runtime,
            &store,
            base.path(),
            &last,
            Duration::ZERO,
            threshold,
        );
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].0, session);
    }

    fn live_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// #904: the runaway size walk honours the pass deadline. An expired one
    /// sizes nothing and says so; a live one sizes the whole target.
    #[test]
    fn the_runaway_size_walk_stops_at_an_expired_pass_deadline() {
        let (_base, sandbox) = sandbox_with_target();
        let target = sandbox.join("target");
        fill(&target.join("debug"), "big", 40);
        let cut = measure_target(&target, 1000, Instant::now());
        assert!(cut.deadline_cut, "{cut:?}");
        assert!(cut.truncated, "{cut:?}");
        assert_eq!((cut.own_bytes, cut.baseline_bytes), (0, 0), "{cut:?}");
        let live = measure_target(&target, 1000, live_deadline());
        assert!(live.own_bytes >= 40 * 4096 + 8192, "{live:?}");
        assert!(!live.truncated, "{live:?}");
        assert!(!live.deadline_cut, "{live:?}");
    }

    /// #904: a runaway size walk the pass deadline cut is reported incomplete
    /// and, being only a lower bound, tells nobody; a live deadline control
    /// measures the same target and tells its manager.
    #[test]
    fn a_deadline_cut_runaway_walk_is_reported_incomplete() {
        use rsi_common::types::{SandboxCleanupState, SessionStatus};
        let (base, sandbox) = sandbox_with_target();
        let (store, session) = store_with_session(
            &sandbox,
            SessionStatus::Running,
            SandboxCleanupState::Live,
            904,
        );
        let runtime = runtime();
        let name = sandbox.file_name().unwrap().to_string_lossy().into_owned();
        let cut = runaway_disk_pass_until(
            &runtime,
            &store,
            directories_with_target(base.path()),
            4096,
            Instant::now(),
            || false,
        );
        assert_eq!(cut.cut_short.as_deref(), Some(name.as_str()), "{cut:?}");
        assert!(cut.told.is_empty(), "{cut:?}");
        let live = runaway_disk_pass_until(
            &runtime,
            &store,
            directories_with_target(base.path()),
            4096,
            live_deadline(),
            || false,
        );
        assert_eq!(live.cut_short, None, "{live:?}");
        assert_eq!(live.told.len(), 1, "{live:?}");
        assert_eq!(live.told[0].0, session);
    }

    /// #904: the sample cap never drops a deadline-cut entry in favour of a
    /// complete one. With more strays than the cap and the deadline passing
    /// after the first `SANDBOX_STRAY_TARGETS_SAMPLES_MAX` walks, every cut
    /// stray stays named in the sample, and the totals count every stray.
    #[test]
    fn the_sample_cap_keeps_every_deadline_cut_entry() {
        // #1660: canonicalize the tempdir root so walked macOS candidates measure instead of failing closed on symlinked TMPDIR.
        let base = crate::test_support::canonical_tempdir().unwrap();
        let walked = SANDBOX_STRAY_TARGETS_SAMPLES_MAX;
        let candidates = (0..walked + 2)
            .map(|index| {
                candidate(
                    &add_sandbox(base.path(), 9040 + index as u128),
                    SandboxStrayTargetKind::Orphan,
                )
            })
            .collect::<Vec<_>>();
        let mut checks = 0;
        let report = reclaim_strays_until(
            &candidates,
            &params(5, true, true),
            false,
            live_deadline(),
            || {
                checks += 1;
                checks > walked
            },
            |_| true,
        );
        assert_eq!(report.total_count as usize, walked + 2, "{report:?}");
        assert_eq!(report.entries.len(), SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
        for later in &candidates[walked..] {
            assert_cut_by_deadline(entry_named(&report, later));
        }
        // #908: the report counts every incomplete stray.
        assert_eq!(report.incomplete_count, 2, "{report:?}");
        report.validate_wire().unwrap();
    }

    // #1660: verify macOS stray sizing fails closed through an explicit symlinked base while a canonical base sizes cleanly.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_symlinked_base_fails_closed_while_canonical_base_sizes_1660() {
        let root = crate::test_support::canonical_tempdir().unwrap();
        let real_base = root.path().join("real");
        fs::create_dir(&real_base).unwrap();
        let link_base = root.path().join("link");
        std::os::unix::fs::symlink(&real_base, &link_base).unwrap();

        let real_sandbox = add_sandbox(&real_base, 1660);
        let linked_sandbox = link_base.join(real_sandbox.file_name().unwrap());

        let via_link = reclaim_strays(
            &[candidate(&linked_sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, true, true),
        );
        assert_eq!(via_link.total_count, 1, "{via_link:?}");
        assert_eq!(via_link.incomplete_count, 1, "{via_link:?}");
        assert_eq!(via_link.entries[0].measured_bytes, 0, "{via_link:?}");
        assert!(via_link.entries[0].measured_truncated, "{via_link:?}");

        let via_real = reclaim_strays(
            &[candidate(&real_sandbox, SandboxStrayTargetKind::Orphan)],
            &params(5, true, true),
        );
        assert_eq!(via_real.total_count, 1, "{via_real:?}");
        assert_eq!(via_real.incomplete_count, 0, "{via_real:?}");
        assert!(via_real.entries[0].measured_bytes >= 8192, "{via_real:?}");
        assert!(!via_real.entries[0].measured_truncated, "{via_real:?}");
    }

    /// One sampled entry of each kind #908 counts: complete, cut by the pass
    /// deadline (Linux, and the age walk), and the macOS shared walker's cut
    /// measurement, `target_measurement_incomplete`.
    fn sampled(name: String, kind: &str) -> SandboxStrayTargetV1 {
        let (outcome, check, measured_truncated, measured_bytes) = match kind {
            "complete" => (Outcome::WouldReclaim, None, false, 4096),
            "deadline_cut" => (Outcome::Unreadable, Some(PASS_DEADLINE_CHECK), true, 0),
            "age_walk_cut" => (Outcome::Unreadable, Some(PASS_DEADLINE_CHECK), false, 0),
            "macos_measurement_cut" => (
                Outcome::Unreadable,
                Some("target_measurement_incomplete"),
                true,
                1024,
            ),
            other => panic!("unknown kind {other}"),
        };
        SandboxStrayTargetV1 {
            name,
            kind: SandboxStrayTargetKind::Orphan,
            session_id: None,
            outcome,
            check: check.map(str::to_string),
            process_scan: None,
            idle_secs: None,
            measured_bytes,
            measured_truncated,
            reclaimed_bytes: 0,
            staged_pending: false,
        }
    }

    fn sampled_many(kind: &str, count: usize) -> Vec<SandboxStrayTargetV1> {
        (0..count)
            .map(|index| sampled(format!("{kind}-{index:03}"), kind))
            .collect()
    }

    /// #908 item 3: every incomplete kind is counted the same way, so a macOS
    /// pass whose cuts are `target_measurement_incomplete` is counted like a
    /// Linux pass whose cuts are `duration_budget`, and the sample keeps each
    /// of them ahead of the complete entries.
    #[test]
    fn every_incomplete_kind_is_counted_and_kept_in_the_sample() {
        let mut entries = sampled_many("complete", SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
        entries.extend(sampled_many("deadline_cut", 2));
        entries.extend(sampled_many("age_walk_cut", 1));
        entries.extend(sampled_many("macos_measurement_cut", 2));
        assert_eq!(count_incomplete(&entries), 5);
        let sample = bounded_sample(entries);
        assert_eq!(sample.len(), SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
        for name in [
            "deadline_cut-000",
            "deadline_cut-001",
            "age_walk_cut-000",
            "macos_measurement_cut-000",
            "macos_measurement_cut-001",
        ] {
            assert!(
                sample.iter().any(|entry| entry.name == name),
                "{name} kept: {sample:?}"
            );
        }
    }

    /// #908 items 1 and 3: past the sample bound the names stop, the count
    /// does not. A macOS-only pass (every cut `target_measurement_incomplete`)
    /// counts all its cuts; so does a mixed one.
    #[test]
    fn incomplete_strays_past_the_sample_bound_are_counted() {
        let over = SANDBOX_STRAY_TARGETS_SAMPLES_MAX + 6;
        let macos = sampled_many("macos_measurement_cut", over);
        assert_eq!(count_incomplete(&macos), over as u32);
        let sample = bounded_sample(macos);
        assert_eq!(sample.len(), SANDBOX_STRAY_TARGETS_SAMPLES_MAX);

        let mut mixed = sampled_many("complete", 10);
        mixed.extend(sampled_many("deadline_cut", 40));
        mixed.extend(sampled_many("macos_measurement_cut", 40));
        assert_eq!(count_incomplete(&mixed), 80);
        let sample = bounded_sample(mixed);
        assert_eq!(sample.len(), SANDBOX_STRAY_TARGETS_SAMPLES_MAX);
        assert!(
            sample.iter().all(|entry| entry.check.is_some()),
            "only incomplete entries are named while more are cut: {sample:?}"
        );
    }
}
