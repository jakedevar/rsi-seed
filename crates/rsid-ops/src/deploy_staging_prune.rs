//! Staging-directory custody after a deploy (#2681).
//!
//! Every deploy is built into `~/.rsi-seed/staging/bin-<sha>` (about 180 MB), and
//! nothing used to remove the old ones: a hub held 4.3 GB of them. A verified
//! deploy now prunes the others itself, on the hub and on a satellite alike
//! (a satellite runs the same deploy flow when the hub sends it a `peer_id`
//! deploy).

use crate::store::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

pub mod retired;

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
use retired::seam;

/// A staging directory touched this recently is never pruned.
pub const STAGING_PRUNE_MIN_AGE: Duration = Duration::from_secs(60 * 60);

/// Succeeded deploys whose directories stay: the deployed one and the one
/// before it, for rollback.
const KEPT_SUCCEEDED_DEPLOYS: usize = 2;

/// Shortest `<hex>` after `bin-` that names a commit (a short sha).
const MIN_SHA_PREFIX: usize = 7;

const BUNDLE_SIDECARS: [&str; 2] = ["seed-repo-guard.identity.json", "MANIFEST.sha256"];

// #8699: GM ruling 55a122b7 keeps these rollback sets; only a GM GO removes an entry.
const OPERATOR_KEPT_BUNDLES: [&str; 2] = ["b49d84df", "9ebf8026"];

// #8699: success history misses a watchdog restore, so the replaced binary is recorded.
const ROLLBACK_RECORD: &str = "rollback-build";
const MAX_ROLLBACK_RECORD_BYTES: u64 = 40 + 1 + 40 + 1;

const TOMBSTONE_PREFIX: &str = ".pruned-";

// #8699: a request-time deploy copies a bundle before its row exists, so no Store check sees it.
static BUNDLES_BEING_READ: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn bundles_being_read() -> MutexGuard<'static, Vec<PathBuf>> {
    BUNDLES_BEING_READ
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[must_use]
pub struct BundleRead(Vec<PathBuf>);

pub fn hold_bundle(dir: &Path) -> BundleRead {
    let mut reading = bundles_being_read();
    let mut held = vec![dir.to_path_buf()];
    held.extend(fs::canonicalize(dir));
    reading.extend(held.iter().cloned());
    BundleRead(held)
}

impl Drop for BundleRead {
    fn drop(&mut self) {
        let mut reading = bundles_being_read();
        for held in &self.0 {
            if let Some(index) = reading.iter().position(|dir| dir == held) {
                reading.swap_remove(index);
            }
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static BEFORE_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(any(test, feature = "test-seam"))]
pub fn before_next_removal(hook: impl FnOnce() + 'static) {
    BEFORE_REMOVAL.set(Some(Box::new(hook)));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    OperatorKeep,
    DeployKeep,
    RollbackUnknown,
    StoreBusy,
    KeepSetUnreadable,
    Recent,
    UnexpectedContent,
    ProcessConsumer,
    DeployReading,
    Replaced,
}

impl Retention {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OperatorKeep => "operator_keep_list",
            Self::DeployKeep => "current_rollback_or_live_deploy",
            Self::StoreBusy => "store_contended",
            Self::KeepSetUnreadable => "keep_set_unreadable",
            Self::RollbackUnknown => "rollback_build_unknown",
            Self::Recent => "younger_than_age_floor",
            Self::UnexpectedContent => "unexpected_content",
            Self::ProcessConsumer => "held_by_process_or_unprovable",
            Self::DeployReading => "deploy_copying_bundle",
            Self::Replaced => "replaced_since_checked",
        }
    }
}

/// What one prune pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub dry_run: bool,
    /// Directories removed, with the bytes each held.
    pub removed: Vec<(PathBuf, Option<u64>)>,
    /// Directories that could not be removed, with the error.
    pub failed: Vec<(PathBuf, String)>,
    pub retained: Vec<(PathBuf, Option<u64>, Retention)>,
    pub retired: Vec<retired::RetiredVerdict>,
}

impl PruneReport {
    /// Bytes freed by the removed directories.
    #[must_use]
    pub fn bytes_freed(&self) -> Option<u64> {
        total_bytes(self.removed.iter().map(|(_, bytes)| *bytes))
    }
}

/// The commit a `bin-<hex>` directory name stands for, as the hex part.
fn bin_dir_sha_prefix(name: &str) -> Option<&str> {
    let hex = name.strip_prefix("bin-")?;
    let valid = hex.len() >= MIN_SHA_PREFIX && hex.len() <= 40 && is_lower_hex(hex);
    valid.then_some(hex)
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn recorded_rollback(root: &Path, deployed: &str) -> Option<String> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(root.join(ROLLBACK_RECORD)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut record = String::new();
    file.take(MAX_ROLLBACK_RECORD_BYTES + 1)
        .read_to_string(&mut record)
        .ok()?;
    if record.len() as u64 > MAX_ROLLBACK_RECORD_BYTES {
        return None;
    }
    let (current, replaced) = record.trim_end().split_once(' ')?;
    (current == deployed && replaced.len() == 40 && is_lower_hex(replaced))
        .then(|| replaced.to_string())
}

/// # Errors
/// The record could not be removed or written.
pub fn record_replaced_build(
    root: &Path,
    deployed: &str,
    replaced: Option<&str>,
) -> io::Result<()> {
    if replaced == Some(deployed) && recorded_rollback(root, deployed).is_some() {
        return Ok(());
    }
    let record = root.join(ROLLBACK_RECORD);
    match fs::remove_file(&record) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let Some(replaced) = replaced.filter(|replaced| *replaced != deployed) else {
        return Ok(());
    };
    let temp = record.with_extension("tmp");
    fs::write(&temp, format!("{deployed} {replaced}\n"))?;
    fs::rename(temp, record)
}

const MAX_CANDIDATES_PER_PASS: usize = 64;

static CURSORS: Mutex<BTreeMap<(PathBuf, bool), String>> = Mutex::new(BTreeMap::new());

fn candidate_page(root: &Path, base: &Path, dry_run: bool) -> io::Result<BTreeSet<String>> {
    let key = (root.to_path_buf(), dry_run);
    let after = CURSORS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    let mut page = BTreeSet::new();
    let mut has_more = false;
    for entry in fs::read_dir(base)?.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if after.as_ref().is_some_and(|after| name <= *after)
            || bin_dir_sha_prefix(name.strip_prefix(TOMBSTONE_PREFIX).unwrap_or(&name)).is_none()
        {
            continue;
        }
        page.insert(name);
        if page.len() > MAX_CANDIDATES_PER_PASS {
            page.pop_last();
            has_more = true;
        }
    }
    let mut cursors = CURSORS.lock().unwrap_or_else(PoisonError::into_inner);
    if has_more {
        cursors.insert(key, page.last().unwrap().clone());
    } else {
        cursors.remove(&key);
    }
    Ok(page)
}

fn total_bytes(mut sizes: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    sizes.try_fold(0u64, |total, size| total.checked_add(size?))
}

#[cfg(target_os = "linux")]
mod pinned {
    use nix::libc;
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const F_SETSIG: libc::c_int = 10;

    pub(super) struct Dir(File);

    impl Dir {
        pub(super) fn open(path: &Path) -> io::Result<Self> {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)
                .map(Self)
        }

        pub(super) fn path(&self) -> PathBuf {
            PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
        }

        pub(super) fn metadata(&self) -> io::Result<Metadata> {
            self.0.metadata()
        }

        pub(super) fn is_at(&self, path: &Path) -> bool {
            let (Ok(held), Ok(there)) = (self.0.metadata(), fs::symlink_metadata(path)) else {
                return false;
            };
            (held.dev(), held.ino()) == (there.dev(), there.ino())
        }
    }

    // #8699: the kernel grants a write lease only if no process, readable or not, has the file open.
    pub(super) fn lease_unopened(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        // #8699: a lease break raises SIGIO, which would kill the daemon; SIGURG is ignored.
        // SAFETY: fcntl with integer arguments on a descriptor `file` owns.
        let leased = unsafe {
            libc::fcntl(file.as_raw_fd(), F_SETSIG, libc::SIGURG) == 0
                && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, i32::from(libc::F_WRLCK)) == 0
        };
        if leased {
            Ok(file)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod pinned {
    use std::fs::{self, File, Metadata};
    use std::io;
    use std::path::{Path, PathBuf};

    pub(super) struct Dir(PathBuf);

    impl Dir {
        pub(super) fn open(path: &Path) -> io::Result<Self> {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(Self(path.to_path_buf()))
            } else {
                Err(io::ErrorKind::Unsupported.into())
            }
        }

        pub(super) fn path(&self) -> PathBuf {
            self.0.clone()
        }

        pub(super) fn metadata(&self) -> io::Result<Metadata> {
            fs::symlink_metadata(&self.0)
        }

        pub(super) fn is_at(&self, _path: &Path) -> bool {
            false
        }
    }

    pub(super) fn lease_unopened(_path: &Path) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn rename_bundle(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (from, to);
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn same_commit(sha: &str, prefix: &str) -> bool {
    sha.starts_with(prefix) || (sha.len() >= MIN_SHA_PREFIX && prefix.starts_with(sha))
}

fn bundle_members(dir: &Path) -> Option<Vec<PathBuf>> {
    fs::read_dir(dir)
        .ok()?
        .map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let name = name.to_str()?;
            let member = rsi_common::agent_deploy::DEPLOY_BINARIES.contains(&name)
                || BUNDLE_SIDECARS.contains(&name);
            (member && entry.file_type().ok()?.is_file()).then(|| entry.path())
        })
        .collect()
}

fn lease_members(dir: &Path) -> Result<Vec<(PathBuf, File)>, Retention> {
    bundle_members(dir)
        .ok_or(Retention::UnexpectedContent)?
        .into_iter()
        .map(|member| match pinned::lease_unopened(&member) {
            Ok(lease) => Ok((member, lease)),
            Err(_) => Err(Retention::ProcessConsumer),
        })
        .collect()
}

struct KeepSet {
    shas: Vec<String>,
    rollback_known: bool,
}

impl KeepSet {
    fn read(store: &Store, root: &Path) -> Result<(Self, bool), Retention> {
        let (mut shas, live) = store
            .recent_succeeded_deploy_shas(KEPT_SUCCEEDED_DEPLOYS)
            .and_then(|shas| Ok((shas, store.live_agent_deploy()?)))
            .map_err(|error| {
                tracing::warn!(%error, "staging prune keep set unreadable");
                Retention::KeepSetUnreadable
            })?;
        let rollback = shas
            .first()
            .and_then(|deployed| recorded_rollback(root, deployed));
        let rollback_known = rollback.is_some();
        let live_deploy = live.is_some();
        shas.extend(rollback);
        shas.extend(live.map(|row| row.sha));
        Ok((
            Self {
                shas,
                rollback_known,
            },
            live_deploy,
        ))
    }

    fn retention(&self, prefix: &str) -> Option<Retention> {
        if self.shas.iter().any(|sha| same_commit(sha, prefix)) {
            Some(Retention::DeployKeep)
        } else if !self.rollback_known {
            Some(Retention::RollbackUnknown)
        } else {
            None
        }
    }
}

struct Pass<M> {
    member_metadata: M,
    keep: KeepSet,
    now: SystemTime,
    min_age: Duration,
    dry_run: bool,
}

impl<M: Fn(&File) -> io::Result<fs::Metadata>> Pass<M> {
    fn recent(&self, dir: &pinned::Dir) -> bool {
        dir.metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| self.now.duration_since(modified).ok())
            .is_none_or(|age| age < self.min_age)
    }

    fn retention(&self, prefix: &str, dir: &pinned::Dir) -> Option<Retention> {
        if OPERATOR_KEPT_BUNDLES
            .iter()
            .any(|kept| same_commit(kept, prefix))
        {
            Some(Retention::OperatorKeep)
        } else if let Some(reason) = self.keep.retention(prefix) {
            Some(reason)
        } else if self.recent(dir) {
            Some(Retention::Recent)
        } else if bundle_members(&dir.path()).is_none() {
            Some(Retention::UnexpectedContent)
        } else if staging_has_consumer(&dir.path()) {
            Some(Retention::ProcessConsumer)
        } else {
            None
        }
    }

    // #8699: only the directory behind `dir` is unlinked from, whatever now holds its old name.
    fn remove<G>(
        &self,
        source: &Path,
        tombstone: &Path,
        dir: &pinned::Dir,
        fence: impl FnOnce() -> Result<G, Retention>,
    ) -> Result<io::Result<Option<u64>>, Retention> {
        let reading = bundles_being_read();
        let bundle = fs::canonicalize(dir.path()).map_err(|_| Retention::Replaced)?;
        if reading.iter().any(|held| {
            held.starts_with(&bundle)
                || fs::canonicalize(held).is_ok_and(|held| held.starts_with(&bundle))
        }) {
            return Err(Retention::DeployReading);
        }
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(hook) = BEFORE_REMOVAL.take() {
            hook();
        }
        {
            let _guard = fence()?;
            if !dir.is_at(source) {
                return Err(Retention::Replaced);
            }
            if self.recent(dir) {
                return Err(Retention::Recent);
            }
            if !self.dry_run && source != tombstone {
                rename_bundle(source, tombstone).map_err(|_| Retention::Replaced)?;
            }
        }
        let claimed = if self.dry_run { source } else { tombstone };
        let leased = if dir.is_at(claimed) {
            lease_members(&dir.path())
        } else {
            Err(Retention::Replaced)
        };
        match leased {
            Ok(members) => {
                let bytes = total_bytes(
                    members
                        .iter()
                        .map(|(_, file)| (self.member_metadata)(file).ok().map(|meta| meta.len())),
                );
                if self.dry_run {
                    return Ok(Ok(bytes));
                }
                Ok(members
                    .iter()
                    .try_for_each(|(member, _lease)| {
                        #[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
                        seam::run(&bundle, "unlink_member");
                        fs::remove_file(member)
                    })
                    .and_then(|()| fs::remove_dir(tombstone))
                    .map(|()| bytes))
            }
            Err(why) if self.dry_run || source == tombstone => Err(why),
            Err(why) => match rename_bundle(tombstone, source) {
                Ok(()) => Err(why),
                Err(error) => Ok(Err(error)),
            },
        }
    }

    fn run<G>(
        &self,
        root: &Path,
        fence: impl Fn(&pinned::Dir, &str) -> Result<G, Retention>,
    ) -> PruneReport {
        let mut report = PruneReport {
            dry_run: self.dry_run,
            ..PruneReport::default()
        };
        let Ok(pinned_root) = pinned::Dir::open(root) else {
            return report;
        };
        let base = pinned_root.path();
        let Ok(names) = candidate_page(root, &base, self.dry_run) else {
            return report;
        };
        for name in &names {
            let name = name.as_str();
            let bundle = name.strip_prefix(TOMBSTONE_PREFIX).unwrap_or(name);
            let Some(prefix) = bin_dir_sha_prefix(bundle) else {
                continue;
            };
            let source = base.join(name);
            let Ok(dir) = pinned::Dir::open(&source) else {
                continue;
            };
            let path = root.join(name);
            let outcome = match self.retention(prefix, &dir) {
                Some(why) => Err(why),
                None => {
                    let tombstone = base.join(format!("{TOMBSTONE_PREFIX}{bundle}"));
                    self.remove(&source, &tombstone, &dir, || fence(&pinned_root, prefix))
                }
            };
            match outcome {
                Ok(Ok(bytes)) => report.removed.push((path, bytes)),
                Ok(Err(error)) => report.failed.push((path, error.to_string())),
                Err(why) => report.retained.push((path, None, why)),
            }
        }
        report.removed.sort();
        report.retained.sort_by(|a, b| a.0.cmp(&b.0));
        report
    }
}

/// Remove the `bin-<hex>` directories of `root` that `keep` does not name and
/// that were not touched within `min_age` of `now`.
#[cfg(any(test, feature = "test-seam"))]
#[must_use]
pub fn prune_staging_bins(
    root: &Path,
    keep: &[String],
    now: SystemTime,
    min_age: Duration,
) -> PruneReport {
    Pass {
        member_metadata: File::metadata,
        keep: KeepSet {
            shas: keep.to_vec(),
            rollback_known: true,
        },
        now,
        min_age,
        dry_run: false,
    }
    .run(root, |_, _| Ok(()))
}

fn staging_has_consumer(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        #[cfg(any(test, feature = "test-seam"))]
        if let Ok(bundle) = fs::canonicalize(path) {
            seam::run(&bundle, "consumer_scan");
        }
        crate::release_target::held_by_process(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        true // No portable process-consumer proof: retain staging output.
    }
}

fn log_report(report: &PruneReport) {
    if report.dry_run {
        for (path, bytes) in &report.removed {
            tracing::info!(
                path = %path.display(),
                bytes,
                bytes_known = bytes.is_some(),
                reason = "stale_completed_bundle",
                "deploy staging dry run: would prune"
            );
        }
        for (path, bytes, why) in &report.retained {
            tracing::info!(
                path = %path.display(),
                bytes,
                bytes_known = bytes.is_some(),
                reason = why.as_str(),
                "deploy staging dry run: would retain"
            );
        }
        return;
    }
    for (path, bytes) in &report.removed {
        tracing::info!(path = %path.display(), bytes, bytes_known = bytes.is_some(), "pruned stale deploy staging directory");
    }
    for (path, error) in &report.failed {
        tracing::warn!(path = %path.display(), %error, "stale deploy staging directory not removed");
    }
    if !report.removed.is_empty() {
        let bytes_freed = report.bytes_freed();
        tracing::info!(
            removed = report.removed.len(),
            kept = report.retained.len(),
            bytes_freed,
            bytes_known = bytes_freed.is_some(),
            "deploy staging prune finished"
        );
    }
}

// #8818: scanning processes and unlinking bundles must not stall an async worker.
fn run_off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    let multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_thread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// An unreadable keep set or a contended Store retains staging output.
pub async fn prune_with_store_fence(
    store: &rsid_core::store_lock::Mutex<Store>,
    root: &Path,
    running_sha: &str,
    dry_run: bool,
    store_wait: Duration,
) -> Option<PruneReport> {
    let guard = tokio::time::timeout(store_wait, store.lock()).await.ok()?;
    let (mut keep, live_deploy) = KeepSet::read(&guard, root).ok()?;
    drop(guard);
    keep.shas.push(running_sha.to_string());
    let pass = Pass {
        member_metadata: File::metadata,
        keep,
        now: SystemTime::now(),
        min_age: STAGING_PRUNE_MIN_AGE,
        dry_run,
    };
    let mut report = run_off_the_worker(|| {
        pass.run(root, |pinned_root, prefix| {
            let guard = store.try_lock().map_err(|_| Retention::StoreBusy)?;
            if !pinned_root.is_at(root) {
                return Err(Retention::Replaced);
            }
            let (keep, _) = KeepSet::read(&guard, &pinned_root.path())?;
            match keep.retention(prefix) {
                Some(reason) => Err(reason),
                None => Ok(guard),
            }
        })
    });
    report.retired.extend(
        retired::settle(
            store,
            root,
            live_deploy,
            std::sync::Arc::new(rsid_core::build_volume::dedicated_release_target),
            dry_run,
            store_wait,
        )
        .await,
    );
    log_report(&report);
    log_retired(&report);
    Some(report)
}

fn log_retired(report: &PruneReport) {
    use retired::RetiredOutcome;
    for verdict in &report.retired {
        let path = verdict.path.display();
        let bytes = verdict.bytes;
        let detail = verdict.detail.as_deref().unwrap_or("");
        match &verdict.outcome {
            RetiredOutcome::WouldReclaim => tracing::info!(
                %path,
                bytes,
                reason = "retired_staging_output",
                "deploy staging dry run: would reclaim"
            ),
            RetiredOutcome::Kept(why) if report.dry_run => tracing::info!(
                %path,
                reason = why.as_str(),
                detail,
                "deploy staging dry run: would retain"
            ),
            RetiredOutcome::Kept(retired::RetiredKeep::Stranded) => tracing::warn!(
                %path,
                reason = retired::RetiredKeep::Stranded.as_str(),
                "retired deploy staging output kept: a tombstone from an earlier pass remains"
            ),
            RetiredOutcome::Kept(why) => tracing::debug!(
                %path,
                reason = why.as_str(),
                detail,
                "retired deploy staging output kept"
            ),
            RetiredOutcome::Reclaimed => {
                tracing::info!(%path, bytes, "reclaimed retired deploy staging output");
            }
            RetiredOutcome::Failed(error) => {
                tracing::warn!(%path, %error, detail, "retired deploy staging output not removed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use rsi_common::identity::CLI_BINARY;
    use rsi_common::identity::DAEMON_BINARY;

    const CURRENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    #[cfg(target_os = "linux")]
    const PREVIOUS: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    #[cfg(target_os = "linux")]
    const PENDING: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const OLD: &str = "dddddddddddddddddddddddddddddddddddddddd";

    fn stage_dir(root: &Path, sha: &str, bytes: usize) -> PathBuf {
        let dir = root.join(format!("bin-{}", &sha[..9]));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(DAEMON_BINARY), vec![0_u8; bytes]).unwrap();
        dir
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_keep_set_stays_and_every_other_old_bin_directory_goes() {
        let root = tempfile::tempdir().unwrap();
        let current = stage_dir(root.path(), CURRENT, 10);
        let previous = stage_dir(root.path(), PREVIOUS, 10);
        let pending = stage_dir(root.path(), PENDING, 10);
        let old = stage_dir(root.path(), OLD, 100);
        let other = root.path().join("release-target");
        fs::create_dir_all(&other).unwrap();
        let keep = vec![
            CURRENT.to_string(),
            PREVIOUS.to_string(),
            PENDING.to_string(),
        ];
        for dir in [&current, &previous, &pending, &old] {
            age(dir);
        }

        let now = fixture_now();
        let report = prune_staging_bins(root.path(), &keep, now, STAGING_PRUNE_MIN_AGE);

        assert!(current.is_dir() && previous.is_dir() && pending.is_dir());
        assert!(!old.exists());
        assert!(other.is_dir(), "a directory that is not bin-<sha> stays");
        assert_eq!(report.removed, vec![(old, Some(100))]);
        assert_eq!(report.bytes_freed(), Some(100));
        assert_eq!(report.retained.len(), 3);
        assert!(report.failed.is_empty());
    }

    #[test]
    fn a_directory_touched_within_the_age_floor_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let fresh = stage_dir(root.path(), OLD, 10);
        let report = prune_staging_bins(root.path(), &[], SystemTime::now(), STAGING_PRUNE_MIN_AGE);
        assert!(fresh.is_dir());
        assert_eq!(report.retained.len(), 1);
        assert!(report.removed.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_named_like_a_staging_directory_is_not_followed_or_removed() {
        let root = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        fs::write(target.path().join("keep"), b"x").unwrap();
        let link = root.path().join(format!("bin-{}", &OLD[..9]));
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let now = SystemTime::now() + Duration::from_secs(2 * 60 * 60);
        let report = prune_staging_bins(root.path(), &[], now, STAGING_PRUNE_MIN_AGE);
        assert!(report.removed.is_empty());
        assert!(target.path().join("keep").is_file());
    }

    #[test]
    fn only_bin_hex_names_are_staging_directories() {
        assert_eq!(bin_dir_sha_prefix("bin-0123abcd9"), Some("0123abcd9"));
        for name in [
            "bin-",
            "bin-xyz1234",
            "bin-abc",
            "binary-0123abcd",
            "release-target",
        ] {
            assert_eq!(bin_dir_sha_prefix(name), None, "{name}");
        }
    }

    #[test]
    fn staging_retains_source_work_and_unexpected_files_even_under_pressure() {
        let root = tempfile::tempdir().unwrap();
        let source = stage_dir(root.path(), OLD, 10);
        fs::create_dir(source.join(".git")).unwrap();
        fs::write(source.join("uncommitted.txt"), b"source work").unwrap();
        let unknown = stage_dir(root.path(), CURRENT, 10);
        fs::write(unknown.join("work.rs"), b"source work").unwrap();
        let now = SystemTime::now() + Duration::from_secs(2 * 60 * 60);
        let report = prune_staging_bins(root.path(), &[], now, STAGING_PRUNE_MIN_AGE);
        assert!(report.removed.is_empty());
        assert!(source.join(".git").is_dir());
        assert_eq!(
            fs::read(source.join("uncommitted.txt")).unwrap(),
            b"source work"
        );
        assert_eq!(fs::read(unknown.join("work.rs")).unwrap(), b"source work");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unexpected_tree_is_retained_without_measurement() {
        let root = tempfile::tempdir().unwrap();
        let checkout = stage_dir(root.path(), OLD, 10);
        let nested = checkout.join("target").join("release");
        fs::create_dir_all(&nested).unwrap();
        let sentinel = nested.join("source");
        fs::write(&sentinel, b"work in progress").unwrap();
        age(&checkout);
        let report = pass_with_metadata(|_| panic!("unexpected tree measured"))
            .run(root.path(), |_, _| Ok(()));
        assert_eq!(
            report.retained,
            vec![(checkout, None, Retention::UnexpectedContent)]
        );
        assert_eq!(fs::read(sentinel).unwrap(), b"work in progress");
    }

    #[cfg(target_os = "linux")]
    fn pass_with_metadata<M: Fn(&File) -> io::Result<fs::Metadata>>(member_metadata: M) -> Pass<M> {
        Pass {
            member_metadata,
            keep: KeepSet {
                shas: Vec::new(),
                rollback_known: true,
            },
            now: fixture_now(),
            min_age: STAGING_PRUNE_MIN_AGE,
            dry_run: false,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn partial_member_measurement_reports_unknown_for_bundle_and_total() {
        let root = tempfile::tempdir().unwrap();
        let old = stage_dir(root.path(), OLD, 10);
        fs::write(old.join(CLI_BINARY), b"other binary").unwrap();
        age(&old);
        let measured_one = std::cell::Cell::new(false);
        let pass = pass_with_metadata(|file| {
            if measured_one.replace(true) {
                Err(io::Error::other("member metadata unavailable"))
            } else {
                file.metadata()
            }
        });
        let report = pass.run(root.path(), |_, _| Ok(()));
        assert_eq!(report.removed, vec![(old, None)]);
        assert_eq!(report.bytes_freed(), None);
        assert!(measured_one.get());
    }

    #[test]
    fn byte_totals_distinguish_empty_complete_and_overflowing_sizes() {
        assert_eq!(PruneReport::default().bytes_freed(), Some(0));
        assert_eq!(total_bytes([Some(10), Some(20)].into_iter()), Some(30));
        assert_eq!(total_bytes([Some(u64::MAX), Some(1)].into_iter()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_later_pass_reaches_bundles_beyond_the_retained_page() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..MAX_CANDIDATES_PER_PASS {
            let dir = root.path().join(format!("bin-{index:09x}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("work.rs"), b"x").unwrap();
            age(&dir);
        }
        let stale = stage_dir(root.path(), OLD, 10);
        age(&stale);
        let pass = || prune_staging_bins(root.path(), &[], fixture_now(), STAGING_PRUNE_MIN_AGE);
        let first = pass();
        assert_eq!(first.retained.len(), MAX_CANDIDATES_PER_PASS);
        assert!(first.removed.is_empty());
        assert_eq!(pass().removed, vec![(stale, Some(10))]);
        assert_eq!(pass().retained.len(), MAX_CANDIDATES_PER_PASS);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_retains_an_old_bin_while_a_process_uses_it() {
        let root = tempfile::tempdir().unwrap();
        let stage = stage_dir(root.path(), OLD, 10);
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(&stage)
            .spawn()
            .unwrap();
        let now = SystemTime::now() + Duration::from_secs(2 * 60 * 60);
        let report = prune_staging_bins(root.path(), &[], now, STAGING_PRUNE_MIN_AGE);
        let _ = child.kill();
        let _ = child.wait();
        assert!(report.removed.is_empty());
        assert!(stage.join(DAEMON_BINARY).is_file());
    }

    #[cfg(target_os = "linux")]
    fn written_bundle(root: &Path, name: &str, sidecars: &[&str]) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for member in rsi_common::agent_deploy::DEPLOY_BINARIES {
            fs::write(dir.join(member), b"x").unwrap();
        }
        for sidecar in sidecars {
            fs::write(dir.join(sidecar), b"x").unwrap();
        }
        dir
    }

    #[cfg(target_os = "linux")]
    const FIXTURE_EPOCH_SECS: u64 = 1_700_000_000;

    #[cfg(target_os = "linux")]
    fn fixture_now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(FIXTURE_EPOCH_SECS + 2 * 60 * 60)
    }

    #[cfg(target_os = "linux")]
    fn fixture_time(minute: i64) -> chrono::DateTime<chrono::Utc> {
        let base = i64::try_from(FIXTURE_EPOCH_SECS).unwrap();
        chrono::DateTime::from_timestamp(base + minute * 60, 0).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn age(dir: &Path) {
        let written = SystemTime::UNIX_EPOCH + Duration::from_secs(FIXTURE_EPOCH_SECS);
        fs::File::open(dir).unwrap().set_modified(written).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn record_deploy(store: &Store, owner: uuid::Uuid, sha: &str, succeeded: bool, minute: i64) {
        let at = fixture_time(minute);
        let row = store
            .insert_agent_deploy(
                &crate::store::agent_deploys::NewDeploy {
                    id: uuid::Uuid::new_v4(),
                    owner_session_id: owner,
                    idempotency_key: sha,
                    sha,
                    fingerprint: "f".repeat(64),
                    manifest: &[],
                    max_wait_secs: 60,
                    interrupt_workers: false,
                },
                at,
            )
            .unwrap();
        if succeeded {
            store
                .settle_agent_deploy(
                    row.id,
                    rsi_common::agent_deploy::DeployState::Succeeded,
                    None,
                    at,
                )
                .unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    fn store_with_deploys(
        older: &str,
        previous: &str,
        current: &str,
        live: &str,
    ) -> rsid_core::store_lock::Mutex<Store> {
        let store = Store::open_in_memory().unwrap();
        let owner = uuid::Uuid::new_v4();
        let now = fixture_time(0).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO sessions (id, provider, query, working_dir, status, created_at, \
                 updated_at, session_kind) \
                 VALUES (?1, 'Codex', 'inert', '/inert', 'Completed', ?2, ?2, 'Task')",
                rusqlite::params![owner.to_string(), now],
            )
            .unwrap();
        record_deploy(&store, owner, older, true, 0);
        record_deploy(&store, owner, previous, true, 1);
        record_deploy(&store, owner, current, true, 2);
        record_deploy(&store, owner, live, false, 3);
        rsid_core::store_lock::Mutex::new(store)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_is_available_during_the_consumer_scan_and_unlink() {
        use std::sync::{Arc, Mutex};
        let store = Arc::new(store_with_deploys(OLD, PREVIOUS, CURRENT, PENDING));
        let root = tempfile::tempdir().unwrap();
        record_replaced_build(root.path(), CURRENT, Some(PREVIOUS)).unwrap();
        let stale = stage_dir(root.path(), OLD, 10);
        age(&stale);
        let observed = Arc::new(Mutex::new(Vec::new()));
        for point in ["consumer_scan", "unlink_member"] {
            let store = Arc::clone(&store);
            let observed = Arc::clone(&observed);
            seam::at(&stale, point, move || {
                let _guard = store
                    .try_lock()
                    .expect("store available during filesystem work");
                observed.lock().unwrap().push(point);
            });
        }

        let report =
            prune_with_store_fence(&store, root.path(), CURRENT, false, Duration::from_secs(5))
                .await
                .unwrap();
        assert_eq!(report.removed, vec![(stale, Some(10))]);
        assert_eq!(
            *observed.lock().unwrap(),
            ["consumer_scan", "unlink_member"]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deploy_started_after_survey_protects_the_candidate_at_claim() {
        use std::sync::Arc;
        let store = Arc::new(store_with_deploys(OLD, PREVIOUS, CURRENT, PENDING));
        let root = tempfile::tempdir().unwrap();
        record_replaced_build(root.path(), CURRENT, Some(PREVIOUS)).unwrap();
        let new_sha = "e".repeat(40);
        let candidate = stage_dir(root.path(), &new_sha, 10);
        age(&candidate);
        let writer = Arc::clone(&store);
        before_next_removal(move || {
            let guard = writer.try_lock().unwrap();
            let live = guard.live_agent_deploy().unwrap().unwrap();
            guard
                .settle_agent_deploy(
                    live.id,
                    rsi_common::agent_deploy::DeployState::Failed,
                    None,
                    fixture_time(4),
                )
                .unwrap();
            record_deploy(&guard, live.owner_session_id.unwrap(), &new_sha, false, 5);
        });

        let report =
            prune_with_store_fence(&store, root.path(), CURRENT, false, Duration::from_secs(5))
                .await
                .unwrap();
        assert_eq!(
            report.retained,
            vec![(candidate.clone(), None, Retention::DeployKeep)]
        );
        assert_eq!(
            fs::read(candidate.join(DAEMON_BINARY)).unwrap(),
            vec![0; 10]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn both_writers_bundles_are_pruned_and_every_protected_bundle_stays_8699() {
        use crate::repo_guard_call::{GUARD_BIN, identity_path};
        let identity = identity_path(Path::new(GUARD_BIN));
        let identity = identity.to_str().unwrap();
        let manifest = "MANIFEST.sha256";
        let [older, previous, current, live, running] =
            ["d", "b", "a", "c", "f"].map(|digit| digit.repeat(40));
        let store = store_with_deploys(&older, &previous, &current, &live);
        let root = tempfile::tempdir().unwrap();
        record_replaced_build(root.path(), &current, Some(&previous)).unwrap();
        let daemon_written = written_bundle(root.path(), &format!("bin-{older}"), &[identity]);
        let script_written = written_bundle(root.path(), "bin-eeeeeeeee", &[identity, manifest]);
        let script = |name: &str| written_bundle(root.path(), name, &[identity, manifest]);
        let reading = script("bin-555555555");
        let consumed = script("bin-444444444");
        let degraded = script("bin-111111111");
        fs::write(degraded.join("PROVENANCE_DEGRADED"), b"x").unwrap();
        let linked = written_bundle(root.path(), "bin-222222222", &[identity]);
        std::os::unix::fs::symlink(linked.join(DAEMON_BINARY), linked.join(manifest)).unwrap();
        let nested = written_bundle(root.path(), "bin-333333333", &[manifest]);
        fs::create_dir(nested.join(identity)).unwrap();
        let protected = [
            (script(&format!("bin-{current}")), Retention::DeployKeep),
            (
                script(&format!("bin-{}", &previous[..9])),
                Retention::DeployKeep,
            ),
            (script(&format!("bin-{live}")), Retention::DeployKeep),
            (
                script(&format!("bin-{}", &running[..9])),
                Retention::DeployKeep,
            ),
            (script("bin-b49d84df"), Retention::OperatorKeep),
            (script("bin-9ebf8026"), Retention::OperatorKeep),
            (degraded, Retention::UnexpectedContent),
            (linked, Retention::UnexpectedContent),
            (nested, Retention::UnexpectedContent),
            (consumed.clone(), Retention::ProcessConsumer),
            (reading.clone(), Retention::DeployReading),
        ];
        let operator_dir = script("keep-rollback");
        for entry in fs::read_dir(root.path()).unwrap() {
            age(&entry.unwrap().path());
        }
        let recent = script("bin-666666666");
        let held = hold_bundle(&reading);
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(&consumed)
            .spawn()
            .unwrap();
        let pass = |dry_run| {
            prune_with_store_fence(
                &store,
                root.path(),
                &running,
                dry_run,
                Duration::from_secs(5),
            )
        };

        let preview = pass(true).await.unwrap();
        let untouched = daemon_written.is_dir() && script_written.is_dir();
        let report = pass(false).await.unwrap();
        let _ = child.kill();
        let _ = child.wait();

        let mut expected_removed = vec![daemon_written.clone(), script_written.clone()];
        expected_removed.sort();
        let paths = |report: &PruneReport| {
            report
                .removed
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        };
        let mut expected_retained = protected.to_vec();
        expected_retained.push((recent, Retention::Recent));
        expected_retained.sort_by(|a, b| a.0.cmp(&b.0));
        for report in [&preview, &report] {
            assert_eq!(paths(report), expected_removed);
            assert!(
                report
                    .removed
                    .iter()
                    .all(|(_, bytes)| bytes.is_some_and(|n| n > 0))
            );
            let retained: Vec<_> = report
                .retained
                .iter()
                .map(|(path, _, why)| (path.clone(), *why))
                .collect();
            assert_eq!(retained, expected_retained);
            assert!(report.retained.iter().all(|(_, bytes, _)| bytes.is_none()));
        }
        assert!(preview.dry_run && untouched);
        assert!(!daemon_written.exists() && !script_written.exists());
        assert!(expected_retained.iter().all(|(path, _)| path.is_dir()));
        assert!(operator_dir.is_dir());

        drop(held);
        assert_eq!(paths(&pass(false).await.unwrap()), vec![consumed, reading]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_store_with_no_deploy_row_retains_every_bundle() {
        let store = rsid_core::store_lock::Mutex::new(Store::open_in_memory().unwrap());
        let root = tempfile::tempdir().unwrap();
        let old = written_bundle(root.path(), "bin-eeeeeeeee", &["MANIFEST.sha256"]);
        age(&old);
        let pass = prune_with_store_fence(
            &store,
            root.path(),
            "unknown",
            false,
            Duration::from_secs(5),
        );
        let report = pass.await.unwrap();
        assert_eq!(report.retained[0].2, Retention::RollbackUnknown);
        assert!(old.join(DAEMON_BINARY).is_file());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_replaced_build_stays_after_a_watchdog_restore_8699() {
        let [restored, failed, current, other] = ["a", "b", "c", "d"].map(|digit| digit.repeat(40));
        let older = "e".repeat(40);
        let store = store_with_deploys(&older, &restored, &failed, &current);
        {
            let store = store.lock().await;
            let live = store.live_agent_deploy().unwrap().unwrap();
            let succeeded = rsi_common::agent_deploy::DeployState::Succeeded;
            store
                .settle_agent_deploy(live.id, succeeded, None, fixture_time(4))
                .unwrap();
        }
        let root = tempfile::tempdir().unwrap();
        let rollback = written_bundle(root.path(), &format!("bin-{restored}"), &[]);
        let stale = written_bundle(root.path(), &format!("bin-{other}"), &[]);
        age(&rollback);
        age(&stale);
        let pass =
            || prune_with_store_fence(&store, root.path(), &current, false, Duration::from_secs(5));

        record_replaced_build(root.path(), &failed, Some(&restored)).unwrap();
        assert!(pass().await.unwrap().removed.is_empty());
        record_replaced_build(root.path(), &current, Some(&restored)).unwrap();
        record_replaced_build(root.path(), &current, Some(&current)).unwrap();
        let report = pass().await.unwrap();

        assert_eq!(report.removed.len(), 1);
        assert!(rollback.is_dir() && !stale.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_bundle_republished_after_its_checks_is_not_removed_8699() {
        let root = tempfile::tempdir().unwrap();
        let bundle = written_bundle(root.path(), "bin-eeeeeeeee", &[]);
        age(&bundle);
        let (path, parent) = (bundle.clone(), root.path().to_path_buf());
        before_next_removal(move || {
            fs::remove_dir_all(&path).unwrap();
            written_bundle(&parent, "bin-eeeeeeeee", &["MANIFEST.sha256"]);
        });
        let now = fixture_now();

        let report = prune_staging_bins(root.path(), &[], now, STAGING_PRUNE_MIN_AGE);

        assert_eq!(report.retained[0].2, Retention::Replaced);
        for member in rsi_common::agent_deploy::DEPLOY_BINARIES {
            assert!(bundle.join(member).is_file(), "{member}");
        }
        assert!(bundle.join("MANIFEST.sha256").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_swapped_for_a_link_never_reaches_outside_it_8699() {
        let dir = tempfile::tempdir().unwrap();
        let (root, moved, outside) = (
            dir.path().join("staging"),
            dir.path().join("moved"),
            dir.path().join("outside"),
        );
        let checked = written_bundle(&root, "bin-eeeeeeeee", &[]);
        let foreign = written_bundle(&outside, "bin-eeeeeeeee", &[]);
        age(&checked);
        age(&foreign);
        let (from, to, target) = (root.clone(), moved, outside);
        before_next_removal(move || {
            fs::rename(&from, &to).unwrap();
            std::os::unix::fs::symlink(&target, &from).unwrap();
        });
        let now = fixture_now();

        let _ = prune_staging_bins(&root, &[], now, STAGING_PRUNE_MIN_AGE);
        let linked = prune_staging_bins(&root, &[], now, STAGING_PRUNE_MIN_AGE);

        assert_eq!(linked, PruneReport::default());
        assert!(foreign.join(DAEMON_BINARY).is_file());
    }

    #[cfg(target_os = "linux")]
    fn close_other_fds(keep_a: std::os::fd::RawFd, keep_b: std::os::fd::RawFd) {
        let lo = keep_a.min(keep_b) as u32;
        let hi = keep_a.max(keep_b) as u32;
        let close_gap = |first: u32, last: u32| -> bool {
            // SAFETY: SYS_close_range is an async-signal-safe Linux syscall on fd ranges.
            unsafe {
                nix::libc::syscall(
                    nix::libc::SYS_close_range,
                    first as nix::libc::c_uint,
                    last as nix::libc::c_uint,
                    0 as nix::libc::c_uint,
                ) == 0
            }
        };
        let mut ok = true;
        if lo > 0 {
            ok &= close_gap(0, lo - 1);
        }
        if lo + 1 < hi {
            ok &= close_gap(lo + 1, hi - 1);
        }
        if hi < u32::MAX {
            ok &= close_gap(hi + 1, u32::MAX);
        }
        if !ok {
            // SAFETY: sysconf(_SC_OPEN_MAX) is async-signal-safe.
            let limit = unsafe { nix::libc::sysconf(nix::libc::_SC_OPEN_MAX) };
            let limit = if limit > 0 {
                limit.min(65_536) as i32
            } else {
                4096
            };
            for fd in 0..limit {
                if fd != keep_a && fd != keep_b {
                    // SAFETY: closing inherited descriptors other than the two kept by the child.
                    unsafe { nix::libc::close(fd) };
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_held_by_a_non_dumpable_process_retains_the_bundle_8699() {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::{ForkResult, fork, pipe, write};
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;
        let root = tempfile::tempdir().unwrap();
        let bundle = written_bundle(root.path(), "bin-eeeeeeeee", &[]);
        age(&bundle);
        let (ready, announce) = pipe().unwrap();
        let member = fs::File::open(bundle.join(CLI_BINARY)).unwrap();
        let member_fd = member.as_raw_fd();
        let announce_fd = announce.as_raw_fd();
        // SAFETY: the child makes only async-signal-safe system calls until it is killed.
        let child = match unsafe { fork() }.unwrap() {
            ForkResult::Child => {
                // #9294: close sibling tests' inherited descriptors because this child never execs.
                close_other_fds(member_fd, announce_fd);
                // SAFETY: prctl with integer arguments.
                unsafe { nix::libc::prctl(nix::libc::PR_SET_DUMPABLE, 0) };
                let _ = write(&announce, b"1");
                // SAFETY: closing the child's announce pipe after signaling readiness.
                unsafe { nix::libc::close(announce_fd) };
                loop {
                    // SAFETY: pause takes no arguments.
                    unsafe { nix::libc::pause() };
                }
            }
            ForkResult::Parent { child } => child,
        };
        drop((member, announce));
        fs::File::from(ready).read_exact(&mut [0]).unwrap();
        let now = fixture_now();

        let report = prune_staging_bins(root.path(), &[], now, STAGING_PRUNE_MIN_AGE);
        let _ = kill(child, Signal::SIGKILL);
        let _ = nix::sys::wait::waitpid(child, None);

        assert_eq!(report.retained[0].2, Retention::ProcessConsumer);
        assert!(bundle.join(CLI_BINARY).is_file() && bundle.join(DAEMON_BINARY).is_file());
    }
}
