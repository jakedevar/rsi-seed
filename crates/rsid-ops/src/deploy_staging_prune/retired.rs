use crate::store::Store;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const RELEASE_TARGET: &str = "release-target";

pub type ReleasePin = Option<io::Result<(PathBuf, u64)>>;
pub type PinSource = Arc<dyn Fn() -> ReleasePin + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredKeep {
    ConfiguredFallback,
    PinnedHere,
    PinUnverified,
    SameFilesystem,
    LiveDeploy,
    DeployReading,
    StoreBusy,
    BuildLock,
    ProcessConsumer,
    TreeUnproven,
    MountBoundary,
    PlacementChanged,
    NotADirectory,
    Unreadable,
    NothingToReclaim,
    Stranded,
}

impl RetiredKeep {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfiguredFallback => "configured_fallback_release_target",
            Self::PinnedHere => "release_pin_points_here",
            Self::PinUnverified => "release_pin_unverified",
            Self::SameFilesystem => "release_pin_on_same_filesystem",
            Self::LiveDeploy => "live_deploy",
            Self::DeployReading => "deploy_copying_from_target",
            Self::StoreBusy => "store_contended",
            Self::BuildLock => "build_or_install_lock_held",
            Self::ProcessConsumer => "held_by_process_or_unprovable",
            Self::TreeUnproven => "tree_not_provably_contained",
            Self::MountBoundary => "crosses_a_mount_boundary",
            Self::PlacementChanged => "placement_changed_before_removal",
            Self::NotADirectory => "not_a_real_directory",
            Self::Unreadable => "unreadable",
            Self::NothingToReclaim => "no_cargo_output_left",
            Self::Stranded => "stranded_tombstone",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetiredOutcome {
    WouldReclaim,
    Reclaimed,
    Kept(RetiredKeep),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredVerdict {
    pub path: PathBuf,
    pub bytes: Option<u64>,
    pub outcome: RetiredOutcome,
    pub detail: Option<String>,
}

pub async fn settle(
    store: &rsid_core::store_lock::Mutex<Store>,
    root: &Path,
    live_deploy: bool,
    pin: PinSource,
    dry_run: bool,
    store_wait: Duration,
) -> Option<RetiredVerdict> {
    #[cfg(target_os = "linux")]
    {
        linux::settle(store, root, live_deploy, pin, dry_run, store_wait).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (store, pin, dry_run, store_wait);
        let path = root.join(RELEASE_TARGET);
        std::fs::symlink_metadata(&path).ok()?;
        let why = if live_deploy {
            RetiredKeep::LiveDeploy
        } else {
            RetiredKeep::ConfiguredFallback
        };
        Some(RetiredVerdict {
            path,
            bytes: None,
            outcome: RetiredOutcome::Kept(why),
            detail: None,
        })
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
pub mod seam {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;

    static HOOKS: Mutex<Vec<(PathBuf, &'static str, Hook)>> = Mutex::new(Vec::new());

    pub fn at(root: &Path, point: &'static str, hook: impl FnOnce() + Send + 'static) {
        HOOKS.lock().unwrap_or_else(PoisonError::into_inner).push((
            root.to_path_buf(),
            point,
            Box::new(hook),
        ));
    }

    pub fn run(root: &Path, point: &'static str) {
        let hook = {
            let mut hooks = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
            hooks
                .iter()
                .position(|(at, name, _)| at == root && *name == point)
                .map(|index| hooks.remove(index).2)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{PinSource, RELEASE_TARGET, RetiredKeep, RetiredOutcome, RetiredVerdict};
    use crate::release_target::{ADMISSION_LOCK, ARTIFACT_LOCK, CARGO_OUTPUT, FileLock};
    use crate::store::Store;
    use crate::target_directory as directory;
    use nix::sys::stat::{FileStat, SFlag};
    use rustix::fs::{AtFlags, Mode, RenameFlags, StatxFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    const TOMBSTONE: &str = ".rsi-retired-output";
    const DAEMON_LOCKS: [&str; 4] = [
        ADMISSION_LOCK,
        ARTIFACT_LOCK,
        ".rsi-release.lock",
        ".rsi-desktop.lock",
    ];
    const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
    const MAX_ENTRIES: u64 = 262_144;
    const MAX_DEPTH: usize = 1_024;

    pub(super) type Stop = (RetiredOutcome, Option<String>);

    const fn keep(why: RetiredKeep) -> Stop {
        (RetiredOutcome::Kept(why), None)
    }

    fn keep_because(why: RetiredKeep, error: impl std::fmt::Display) -> Stop {
        (RetiredOutcome::Kept(why), Some(error.to_string()))
    }

    fn fd_path(file: &File) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    fn identity_of(file: &File) -> io::Result<(u64, u64)> {
        let meta = file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    fn same(file: &File, stat: &FileStat) -> bool {
        identity_of(file).is_ok_and(|held| held == directory::identity(stat))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Mount {
        device: (u32, u32),
        id: u64,
    }

    impl Mount {
        pub(super) fn of(dir: &File) -> io::Result<Self> {
            let stat = rustix::fs::statx(
                dir,
                "",
                AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
                StatxFlags::MNT_ID,
            )?;
            if !StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) {
                return Err(io::Error::other("the kernel reports no mount id"));
            }
            Ok(Self {
                device: (stat.stx_dev_major, stat.stx_dev_minor),
                id: stat.stx_mnt_id,
            })
        }
    }

    pub(super) struct Walk {
        mount: Mount,
        remaining: u64,
    }

    impl Walk {
        pub(super) const fn within(mount: Mount) -> Self {
            Self {
                mount,
                remaining: MAX_ENTRIES,
            }
        }

        pub(super) fn bytes(&mut self, dir: &File, depth: usize) -> Option<u64> {
            if depth > MAX_DEPTH || Mount::of(dir).ok()? != self.mount {
                return None;
            }
            let names = directory::names(dir)
                .ok()?
                .collect::<io::Result<Vec<_>>>()
                .ok()?;
            let mut total = 0_u64;
            for name in names {
                self.remaining = self.remaining.checked_sub(1)?;
                if name == ".git" {
                    return None;
                }
                let stat = directory::stat(dir, &name).ok()??;
                let bytes = if directory::file_type(&stat) == SFlag::S_IFDIR {
                    let child = directory::child(dir, &name).ok()??;
                    if !same(&child, &stat) {
                        return None;
                    }
                    self.bytes(&child, depth + 1)?
                } else {
                    u64::try_from(stat.st_size).ok()?
                };
                total = total.checked_add(bytes)?;
            }
            Some(total)
        }
    }

    pub(super) fn clear(dir: &File, mount: Mount, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::other(
                "the tombstone is deeper than the walk bound",
            ));
        }
        if Mount::of(dir)? != mount {
            return Err(io::Error::other("the tombstone crosses a mount boundary"));
        }
        let names = directory::names(dir)?.collect::<io::Result<Vec<_>>>()?;
        for name in names {
            if name == ".git" {
                return Err(io::Error::other("the tombstone holds a Git entry"));
            }
            let Some(stat) = directory::stat(dir, &name)? else {
                continue;
            };
            if directory::file_type(&stat) == SFlag::S_IFDIR {
                let child = directory::child(dir, &name)?
                    .filter(|child| same(child, &stat))
                    .ok_or_else(|| io::Error::other("a tombstone entry changed"))?;
                clear(&child, mount, depth + 1)?;
                drop(child);
                rustix::fs::unlinkat(dir, name.as_os_str(), AtFlags::REMOVEDIR)?;
            } else {
                rustix::fs::unlinkat(dir, name.as_os_str(), AtFlags::empty())?;
            }
        }
        Ok(())
    }

    struct Entry {
        name: &'static str,
        identity: (u64, u64),
        directory: bool,
        bytes: u64,
    }

    fn output(target: &File, mount: Mount) -> Result<Vec<Entry>, Stop> {
        let mut walk = Walk::within(mount);
        let mut entries = Vec::new();
        for name in CARGO_OUTPUT {
            let stat = match directory::stat(target, name.as_ref()) {
                Ok(Some(stat)) => stat,
                Ok(None) => continue,
                Err(error) => return Err(keep_because(RetiredKeep::Unreadable, error)),
            };
            let kind = directory::file_type(&stat);
            let bytes = if kind == SFlag::S_IFDIR {
                match directory::child(target, name.as_ref()) {
                    Ok(Some(child)) if same(&child, &stat) => walk.bytes(&child, 1),
                    _ => None,
                }
            } else if kind == SFlag::S_IFREG {
                u64::try_from(stat.st_size).ok()
            } else {
                None
            };
            if let Some(bytes) = bytes {
                entries.push(Entry {
                    name,
                    identity: directory::identity(&stat),
                    directory: kind == SFlag::S_IFDIR,
                    bytes,
                });
            }
        }
        if entries.is_empty() {
            Err(keep(RetiredKeep::NothingToReclaim))
        } else {
            Ok(entries)
        }
    }

    fn placement(target: &File, pin: &PinSource) -> Result<PathBuf, Stop> {
        let (pinned, filesystem) = match pin() {
            None => return Err(keep(RetiredKeep::ConfiguredFallback)),
            Some(Err(error)) => return Err(keep_because(RetiredKeep::PinUnverified, error)),
            Some(Ok(pin)) => pin,
        };
        let here = std::fs::canonicalize(fd_path(target))
            .map_err(|error| keep_because(RetiredKeep::Unreadable, error))?;
        let there = std::fs::canonicalize(&pinned)
            .map_err(|error| keep_because(RetiredKeep::PinUnverified, error))?;
        if here.starts_with(&there) || there.starts_with(&here) {
            return Err(keep(RetiredKeep::PinnedHere));
        }
        let sample = rsi_common::disk_filesystem::sample_existing_directory(&here)
            .map_err(|error| keep_because(RetiredKeep::Unreadable, error))?;
        if sample.filesystem_id == filesystem {
            Err(keep(RetiredKeep::SameFilesystem))
        } else {
            Ok(here)
        }
    }

    struct Opened {
        staging: File,
        target: File,
        identity: (u64, u64),
        mount: Mount,
        here: PathBuf,
    }

    fn open(root: &Path, pin: &PinSource) -> Result<Option<Opened>, Stop> {
        let staging = match directory::open_target(root) {
            Ok(Some(staging)) => staging,
            Ok(None) => return Ok(None),
            Err(error) => return Err(keep_because(RetiredKeep::Unreadable, error)),
        };
        let identity = match directory::stat(&staging, RELEASE_TARGET.as_ref()) {
            Ok(Some(named)) => directory::identity(&named),
            Ok(None) => return Ok(None),
            Err(error) => return Err(keep_because(RetiredKeep::Unreadable, error)),
        };
        let target = reopen(&staging, identity)?;
        let mount = contained(&staging, &target)?;
        let here = placement(&target, pin)?;
        Ok(Some(Opened {
            staging,
            target,
            identity,
            mount,
            here,
        }))
    }

    fn reopen(staging: &File, identity: (u64, u64)) -> Result<File, Stop> {
        match directory::child(staging, RELEASE_TARGET.as_ref()) {
            Ok(Some(target)) => {
                let named = directory::stat(staging, RELEASE_TARGET.as_ref())
                    .ok()
                    .flatten();
                let held = identity_of(&target).is_ok_and(|held| held == identity);
                if held && named.is_some_and(|named| directory::identity(&named) == identity) {
                    Ok(target)
                } else {
                    Err(keep(RetiredKeep::PlacementChanged))
                }
            }
            Ok(None) => Err(keep(RetiredKeep::NotADirectory)),
            Err(error) => Err(keep_because(RetiredKeep::Unreadable, error)),
        }
    }

    fn contained(staging: &File, target: &File) -> Result<Mount, Stop> {
        let outer =
            Mount::of(staging).map_err(|error| keep_because(RetiredKeep::MountBoundary, error))?;
        let inner =
            Mount::of(target).map_err(|error| keep_because(RetiredKeep::MountBoundary, error))?;
        if outer == inner {
            Ok(inner)
        } else {
            Err(keep(RetiredKeep::MountBoundary))
        }
    }

    fn stranded(target: &File) -> Result<(), Stop> {
        match directory::stat(target, TOMBSTONE.as_ref()) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(keep(RetiredKeep::Stranded)),
            Err(error) => Err(keep_because(RetiredKeep::Unreadable, error)),
        }
    }

    fn reading(here: &Path, held: &[PathBuf]) -> bool {
        held.iter().any(|held| {
            let held = std::fs::canonicalize(held).unwrap_or_else(|_| held.clone());
            held.starts_with(here) || here.starts_with(&held)
        })
    }

    fn free(dir: &File, name: &str) -> bool {
        use nix::fcntl::{OFlag, openat};
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        match openat(dir, name, flags, nix::sys::stat::Mode::empty()) {
            Err(nix::errno::Errno::ENOENT) => true,
            Err(_) => false,
            Ok(fd) => {
                let file = File::from(fd);
                let locked = file.metadata().is_ok_and(|meta| meta.is_file())
                    && crate::shared_target_prune::try_lock_exclusive(&file).unwrap_or(false);
                if locked {
                    let _ = file.unlock();
                }
                locked
            }
        }
    }

    fn unlocked(target: &File) -> Result<(), Stop> {
        let mut idle = DAEMON_LOCKS
            .iter()
            .chain(&CARGO_LOCKS)
            .all(|name| free(target, name));
        for name in CARGO_OUTPUT {
            idle = idle
                && match directory::child(target, name.as_ref()) {
                    Ok(Some(profile)) => CARGO_LOCKS.iter().all(|lock| free(&profile, lock)),
                    Ok(None) => true,
                    Err(_) => false,
                };
        }
        if idle {
            Ok(())
        } else {
            Err(keep(RetiredKeep::BuildLock))
        }
    }

    fn hold(target: &File, entries: &[Entry]) -> Result<Vec<FileLock>, Stop> {
        let mut held = Vec::new();
        let mut take =
            |dir: &File, name: &str, create: bool| match directory::lock(dir, name, create) {
                Ok(Some(lock)) => {
                    held.extend(lock);
                    Ok(())
                }
                Ok(None) => Err(keep(RetiredKeep::BuildLock)),
                Err(error) => Err(keep_because(RetiredKeep::BuildLock, error)),
            };
        for name in DAEMON_LOCKS {
            take(target, name, true)?;
        }
        for name in CARGO_LOCKS {
            take(target, name, false)?;
        }
        for entry in entries.iter().filter(|entry| entry.directory) {
            let profile = match directory::child(target, entry.name.as_ref()) {
                Ok(Some(profile)) if identity_of(&profile).is_ok_and(|id| id == entry.identity) => {
                    profile
                }
                _ => return Err(keep(RetiredKeep::PlacementChanged)),
            };
            for name in CARGO_LOCKS {
                take(&profile, name, false)?;
            }
        }
        Ok(held)
    }

    fn prove(
        here: &Path,
        identity: (u64, u64),
        entries: &[Entry],
        budget: Option<Duration>,
    ) -> Result<(), Stop> {
        let tree = crate::sandbox::git_worktree::prove_quarantine_tree_safe(here)
            .map_err(|error| keep_because(RetiredKeep::TreeUnproven, error))?;
        let root = tree.root_identity();
        if (root.device, root.inode) != identity
            || entries
                .iter()
                .any(|entry| !tree.contains_identity(entry.identity.0, entry.identity.1))
        {
            return Err(keep(RetiredKeep::PlacementChanged));
        }
        let proof = match budget {
            None => crate::reaper::prove_quarantine_has_no_untrusted_same_uid_holders(&tree),
            Some(budget) => {
                crate::reaper::reprove_quarantine_has_no_untrusted_same_uid_holders_within(
                    here, &tree, budget,
                )
            }
        };
        proof
            .map(drop)
            .map_err(|error| keep_because(RetiredKeep::ProcessConsumer, error))
    }

    pub(super) fn survey(root: &Path, live: bool, pin: &PinSource) -> Option<Result<u64, Stop>> {
        let Opened {
            target,
            identity,
            mount,
            here,
            ..
        } = match open(root, pin) {
            Ok(Some(opened)) => opened,
            Ok(None) => return None,
            Err(stop) => return Some(Err(stop)),
        };
        if live {
            return Some(Err(keep(RetiredKeep::LiveDeploy)));
        }
        if reading(&here, &super::super::bundles_being_read()) {
            return Some(Err(keep(RetiredKeep::DeployReading)));
        }
        let surveyed = unlocked(&target)
            .and_then(|()| stranded(&target))
            .and_then(|()| output(&target, mount));
        drop(target);
        Some(surveyed.and_then(|entries| {
            prove(&here, identity, &entries, None)?;
            Ok(entries.iter().map(|entry| entry.bytes).sum())
        }))
    }

    pub(super) struct Doomed {
        target: File,
        tombstone: File,
        identity: (u64, u64),
        mount: Mount,
        bytes: u64,
        _locks: Vec<FileLock>,
    }

    // #5792: the store fence and BUNDLES_BEING_READ are held by the caller and here through the move aside.
    pub(super) fn commit(root: &Path, pin: &PinSource) -> Result<Doomed, Stop> {
        let Opened {
            staging,
            target,
            identity,
            mount,
            here,
        } = open(root, pin)?.ok_or(keep(RetiredKeep::PlacementChanged))?;
        stranded(&target)?;
        let entries = output(&target, mount)?;
        drop(target);
        prove(
            &here,
            identity,
            &entries,
            Some(crate::reaper::QUARANTINE_HOLDER_LOCKED_REPROOF_BUDGET),
        )?;
        #[cfg(any(test, feature = "test-seam"))]
        super::seam::run(root, "before_reopen");
        let held = super::super::bundles_being_read();
        if reading(&here, &held) {
            return Err(keep(RetiredKeep::DeployReading));
        }
        let target = reopen(&staging, identity)?;
        let locks = hold(&target, &entries)?;
        if placement(&target, pin)? != here {
            return Err(keep(RetiredKeep::PlacementChanged));
        }
        if contained(&staging, &target)? != mount {
            return Err(keep(RetiredKeep::MountBoundary));
        }
        stranded(&target)?;
        for entry in &entries {
            let named = directory::stat(&target, entry.name.as_ref()).ok().flatten();
            if !named.is_some_and(|named| directory::identity(&named) == entry.identity) {
                return Err(keep(RetiredKeep::PlacementChanged));
            }
        }
        let (tombstone, tombstone_identity) = dig(&target)?;
        bury(&target, &tombstone, &entries)?;
        drop(held);
        Ok(Doomed {
            target,
            tombstone,
            identity: tombstone_identity,
            mount,
            bytes: entries.iter().map(|entry| entry.bytes).sum(),
            _locks: locks,
        })
    }

    fn dig(target: &File) -> Result<(File, (u64, u64)), Stop> {
        match rustix::fs::mkdirat(target, TOMBSTONE, Mode::RWXU) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Err(keep(RetiredKeep::Stranded)),
            Err(error) => return Err(keep_because(RetiredKeep::Unreadable, error)),
        }
        let named = directory::stat(target, TOMBSTONE.as_ref()).ok().flatten();
        match (directory::child(target, TOMBSTONE.as_ref()), named) {
            (Ok(Some(tombstone)), Some(named)) if same(&tombstone, &named) => {
                Ok((tombstone, directory::identity(&named)))
            }
            _ => Err((
                RetiredOutcome::Failed("the tombstone changed as it was made".into()),
                None,
            )),
        }
    }

    fn bury(target: &File, tombstone: &File, entries: &[Entry]) -> Result<(), Stop> {
        for (index, entry) in entries.iter().enumerate() {
            let moved = rustix::fs::renameat_with(
                target,
                entry.name,
                tombstone,
                entry.name,
                RenameFlags::NOREPLACE,
            )
            .is_ok();
            let verified = moved
                && directory::stat(tombstone, entry.name.as_ref())
                    .ok()
                    .flatten()
                    .is_some_and(|named| directory::identity(&named) == entry.identity);
            if !verified {
                return Err(restore(target, tombstone, &entries[..=index]));
            }
        }
        Ok(())
    }

    fn restore(target: &File, tombstone: &File, entries: &[Entry]) -> Stop {
        let stuck = entries
            .iter()
            .filter(|entry| {
                !matches!(
                    rustix::fs::renameat_with(
                        tombstone,
                        entry.name,
                        target,
                        entry.name,
                        RenameFlags::NOREPLACE,
                    ),
                    Ok(()) | Err(Errno::NOENT)
                )
            })
            .count();
        if stuck == 0 && rustix::fs::unlinkat(target, TOMBSTONE, AtFlags::REMOVEDIR).is_ok() {
            keep(RetiredKeep::PlacementChanged)
        } else {
            (
                RetiredOutcome::Failed(
                    "output changed as it was moved aside and stays in the tombstone".into(),
                ),
                None,
            )
        }
    }

    pub(super) fn finish(doomed: Doomed) -> (Option<u64>, Stop) {
        let removed = clear(&doomed.tombstone, doomed.mount, 0).and_then(|()| {
            let named = directory::stat(&doomed.target, TOMBSTONE.as_ref())?;
            if !named.is_some_and(|named| directory::identity(&named) == doomed.identity) {
                return Err(io::Error::other("the tombstone was replaced"));
            }
            rustix::fs::unlinkat(&doomed.target, TOMBSTONE, AtFlags::REMOVEDIR)?;
            Ok(())
        });
        match removed {
            Ok(()) => (Some(doomed.bytes), (RetiredOutcome::Reclaimed, None)),
            Err(error) => (None, (RetiredOutcome::Failed(error.to_string()), None)),
        }
    }

    fn unjoined(error: &tokio::task::JoinError) -> Stop {
        tracing::warn!(%error, "retired release target pass did not finish");
        (RetiredOutcome::Failed(error.to_string()), None)
    }

    pub(super) async fn settle(
        store: &rsid_core::store_lock::Mutex<Store>,
        root: &Path,
        live: bool,
        pin: PinSource,
        dry_run: bool,
        store_wait: Duration,
    ) -> Option<RetiredVerdict> {
        let path = root.join(RELEASE_TARGET);
        let verdict = |bytes, (outcome, detail): Stop| {
            Some(RetiredVerdict {
                path: path.clone(),
                bytes,
                outcome,
                detail,
            })
        };
        let surveyed = {
            let (root, pin) = (root.to_path_buf(), Arc::clone(&pin));
            tokio::task::spawn_blocking(move || survey(&root, live, &pin)).await
        };
        let bytes = match surveyed {
            Ok(None) => return None,
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(stop))) => return verdict(None, stop),
            Err(error) => return verdict(None, unjoined(&error)),
        };
        if dry_run {
            return verdict(Some(bytes), (RetiredOutcome::WouldReclaim, None));
        }
        #[cfg(any(test, feature = "test-seam"))]
        super::seam::run(root, "after_survey");
        let Ok(guard) = tokio::time::timeout(store_wait, store.lock()).await else {
            return verdict(None, keep(RetiredKeep::StoreBusy));
        };
        let committed = match guard.live_agent_deploy() {
            Ok(None) => commit(root, &pin),
            Ok(Some(_)) => Err(keep(RetiredKeep::LiveDeploy)),
            Err(error) => Err(keep_because(RetiredKeep::Unreadable, error)),
        };
        drop(guard);
        let doomed = match committed {
            Ok(doomed) => doomed,
            Err(stop) => return verdict(None, stop),
        };
        #[cfg(any(test, feature = "test-seam"))]
        super::seam::run(root, "before_delete");
        match tokio::task::spawn_blocking(move || finish(doomed)).await {
            Ok((bytes, stop)) => verdict(bytes, stop),
            Err(error) => verdict(None, unjoined(&error)),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::deploy_staging_prune::{hold_bundle, prune_with_store_fence};
    use crate::reaper::{
        FixtureHolderTestProcGuard, SyntheticQuarantineHolderProc,
        register_fixture_holder_test_proc,
    };
    use crate::shared_target_prune::try_lock_exclusive;
    use rsi_common::agent_deploy::DeployState;
    use rsid_core::store_lock::Mutex;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use uuid::Uuid;

    const WAIT: Duration = Duration::from_secs(5);
    const OUTPUT_BYTES: u64 = 1000 + 10 + 3;
    const EPOCH: i64 = 1_700_000_000;

    type Shared<T> = Arc<std::sync::Mutex<T>>;

    struct Target {
        _dir: tempfile::TempDir,
        root: PathBuf,
        legacy: PathBuf,
        pinned: PathBuf,
        filesystem: u64,
        holders: SyntheticQuarantineHolderProc,
        _registered: FixtureHolderTestProcGuard,
    }

    fn retired_target() -> Target {
        let dir = crate::test_support::disk_backed_tempdir("retired-release-5792");
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("staging");
        let legacy = root.join(RELEASE_TARGET);
        fs::create_dir_all(legacy.join("release/deps")).unwrap();
        fs::create_dir_all(legacy.join("debug")).unwrap();
        fs::write(legacy.join("release/deps/librsid.rlib"), vec![0_u8; 1000]).unwrap();
        fs::write(legacy.join("debug/stale"), vec![0_u8; 10]).unwrap();
        fs::write(legacy.join("CACHEDIR.TAG"), b"tag").unwrap();
        fs::write(legacy.join("manager-note"), b"note").unwrap();
        for lock in [".seed-job-admission.lock", ".rsi-release.lock"] {
            fs::write(legacy.join(lock), b"").unwrap();
        }
        let pinned = base.join("volume").join(RELEASE_TARGET);
        fs::create_dir_all(&pinned).unwrap();
        let filesystem = rsi_common::disk_filesystem::sample_existing_directory(&legacy)
            .unwrap()
            .filesystem_id;
        let holders = SyntheticQuarantineHolderProc::new();
        let registered = register_fixture_holder_test_proc(&root, &holders);
        Target {
            _dir: dir,
            root,
            legacy,
            pinned,
            filesystem,
            holders,
            _registered: registered,
        }
    }

    fn pinned_at(path: PathBuf, filesystem: u64) -> PinSource {
        Arc::new(move || Some(Ok((path.clone(), filesystem))))
    }

    impl Target {
        fn off_volume(&self) -> PinSource {
            pinned_at(self.pinned.clone(), self.filesystem ^ 1)
        }

        async fn pass(
            &self,
            store: &Mutex<Store>,
            live: bool,
            pin: PinSource,
            dry_run: bool,
        ) -> RetiredVerdict {
            let verdict = settle(store, &self.root, live, pin, dry_run, WAIT)
                .await
                .unwrap();
            assert_eq!(verdict.path, self.legacy);
            verdict
        }

        fn intact(&self) -> bool {
            self.legacy.join("release/deps/librsid.rlib").is_file()
                && self.legacy.join("debug/stale").is_file()
                && self.legacy.join("CACHEDIR.TAG").is_file()
        }

        fn listing(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.legacy)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    fn store() -> Mutex<Store> {
        Mutex::new(Store::open_in_memory().unwrap())
    }

    const fn kept(why: RetiredKeep) -> RetiredOutcome {
        RetiredOutcome::Kept(why)
    }

    fn insert_owner(store: &Store) -> Uuid {
        let owner = Uuid::new_v4();
        let now = chrono::DateTime::from_timestamp(EPOCH, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO sessions (id, provider, query, working_dir, status, created_at, \
                 updated_at, session_kind) \
                 VALUES (?1, 'Codex', 'inert', '/inert', 'Completed', ?2, ?2, 'Task')",
                rusqlite::params![owner.to_string(), now],
            )
            .unwrap();
        owner
    }

    fn deploy(store: &Store, sha: &str, state: Option<DeployState>) -> Uuid {
        let owner = insert_owner(store);
        let id = Uuid::new_v4();
        let when = chrono::DateTime::from_timestamp(EPOCH, 0).unwrap();
        store
            .insert_agent_deploy(
                &crate::store::agent_deploys::NewDeploy {
                    id,
                    owner_session_id: owner,
                    idempotency_key: sha,
                    sha,
                    fingerprint: "f".repeat(64),
                    manifest: &[],
                    max_wait_secs: 60,
                    interrupt_workers: false,
                },
                when,
            )
            .unwrap();
        if let Some(state) = state {
            store
                .settle_agent_deploy(id, state, Some("fixture"), when)
                .unwrap();
        }
        id
    }

    #[tokio::test]
    async fn the_root_release_target_stays_while_it_is_the_fallback_the_pin_or_on_its_filesystem_5792()
     {
        let t = retired_target();
        let store = store();
        let cases: [(PinSource, bool, RetiredKeep); 5] = [
            (Arc::new(|| None), false, RetiredKeep::ConfiguredFallback),
            (
                Arc::new(|| Some(Err(io::Error::other("lost")))),
                false,
                RetiredKeep::PinUnverified,
            ),
            (
                pinned_at(t.legacy.clone(), t.filesystem ^ 1),
                false,
                RetiredKeep::PinnedHere,
            ),
            (
                pinned_at(t.pinned.clone(), t.filesystem),
                false,
                RetiredKeep::SameFilesystem,
            ),
            (t.off_volume(), true, RetiredKeep::LiveDeploy),
        ];
        for (pin, live, why) in cases {
            for dry_run in [true, false] {
                let verdict = t.pass(&store, live, Arc::clone(&pin), dry_run).await;
                assert_eq!(
                    (verdict.outcome, verdict.bytes),
                    (kept(why), None),
                    "{why:?}"
                );
                assert!(t.intact(), "{why:?}");
            }
        }
    }

    #[tokio::test]
    async fn only_cargo_output_of_a_retired_root_release_target_goes_and_its_dry_run_changes_nothing_5792()
     {
        let t = retired_target();
        let store = store();
        let original = t.listing();
        let modified = || fs::metadata(&t.legacy).unwrap().modified().unwrap();
        let before = modified();

        let preview = t.pass(&store, false, t.off_volume(), true).await;

        assert_eq!(
            (preview.outcome, preview.bytes),
            (RetiredOutcome::WouldReclaim, Some(OUTPUT_BYTES))
        );
        assert_eq!(t.listing(), original);
        assert_eq!(modified(), before);
        assert!(t.intact());

        let reclaimed = t.pass(&store, false, t.off_volume(), false).await;

        assert_eq!(
            (reclaimed.outcome, reclaimed.bytes),
            (RetiredOutcome::Reclaimed, Some(OUTPUT_BYTES))
        );
        // The listing is sorted by name, so the order follows the constant.
        let mut kept_names = [
            ".rsi-desktop.lock",
            crate::release_target::ADMISSION_LOCK,
            ".rsi-release.lock",
            ".rsid-test-shards.lock",
            "manager-note",
        ];
        kept_names.sort_unstable();
        assert_eq!(t.listing(), kept_names);
        for dry_run in [true, false] {
            let again = t.pass(&store, false, t.off_volume(), dry_run).await;
            assert_eq!(
                (again.outcome, again.bytes),
                (kept(RetiredKeep::NothingToReclaim), None)
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_or_holding_same_uid_process_keeps_the_root_release_target_5792() {
        let unreadable = retired_target();
        unreadable.holders.add_unreadable_process();
        let holding = retired_target();
        holding
            .holders
            .add_fd_holder(&holding.legacy.join("release/deps/librsid.rlib"));
        let store = store();
        for t in [&unreadable, &holding] {
            for dry_run in [true, false] {
                let verdict = t.pass(&store, false, t.off_volume(), dry_run).await;
                assert_eq!(verdict.outcome, kept(RetiredKeep::ProcessConsumer));
                assert!(verdict.detail.is_some());
                assert!(t.intact());
            }
        }
    }

    #[tokio::test]
    async fn any_build_or_install_lock_holder_keeps_the_root_release_target_5792() {
        let store = store();
        for lock in [
            ".seed-job-admission.lock",
            ".rsid-test-shards.lock",
            ".rsi-release.lock",
            ".rsi-desktop.lock",
            ".cargo-lock",
            ".cargo-build-lock",
            "release/.cargo-lock",
            "release/.cargo-build-lock",
            "release/.cargo-artifact-lock",
            "debug/.cargo-lock",
        ] {
            let t = retired_target();
            let path = t.legacy.join(lock);
            fs::write(&path, b"").unwrap();
            let holder = fs::File::open(&path).unwrap();
            assert!(try_lock_exclusive(&holder).unwrap());
            for dry_run in [true, false] {
                let verdict = t.pass(&store, false, t.off_volume(), dry_run).await;
                assert_eq!(verdict.outcome, kept(RetiredKeep::BuildLock), "{lock}");
                assert!(t.intact(), "{lock}");
            }
        }
    }

    #[tokio::test]
    async fn a_lock_taken_after_the_survey_keeps_the_target_and_every_lock_is_held_through_removal_5792()
     {
        let store = store();
        let t = retired_target();
        let installer: Shared<Option<fs::File>> = Arc::default();
        {
            let (installer, lock) = (Arc::clone(&installer), t.legacy.join(".rsi-desktop.lock"));
            seam::at(&t.root, "after_survey", move || {
                let file = fs::File::create(&lock).unwrap();
                assert!(try_lock_exclusive(&file).unwrap());
                *installer.lock().unwrap() = Some(file);
            });
        }
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::BuildLock));
        assert!(t.intact());

        let t = retired_target();
        let observed: Shared<Vec<(&str, bool)>> = Arc::default();
        {
            let observed = Arc::clone(&observed);
            let (root, legacy, pin) = (t.root.clone(), t.legacy.clone(), t.off_volume());
            seam::at(&t.root, "before_delete", move || {
                let mut seen = observed.lock().unwrap();
                for lock in [
                    ".seed-job-admission.lock",
                    ".rsid-test-shards.lock",
                    ".rsi-release.lock",
                    ".rsi-desktop.lock",
                ] {
                    let file = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(legacy.join(lock))
                        .unwrap();
                    seen.push((lock, try_lock_exclusive(&file).unwrap()));
                }
                let second = linux::survey(&root, false, &pin);
                let busy = matches!(
                    second,
                    Some(Err((RetiredOutcome::Kept(RetiredKeep::BuildLock), _)))
                );
                seen.push(("concurrent pass kept", busy));
            });
        }
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, RetiredOutcome::Reclaimed);
        assert_eq!(
            *observed.lock().unwrap(),
            [
                (".seed-job-admission.lock", false),
                (".rsid-test-shards.lock", false),
                (".rsi-release.lock", false),
                (".rsi-desktop.lock", false),
                ("concurrent pass kept", true),
            ]
        );
    }

    #[tokio::test]
    async fn a_deploy_copying_from_the_root_release_target_keeps_it_5792() {
        let t = retired_target();
        let store = store();
        let reading = hold_bundle(&t.legacy.join("release"));
        for dry_run in [true, false] {
            let verdict = t.pass(&store, false, t.off_volume(), dry_run).await;
            assert_eq!(verdict.outcome, kept(RetiredKeep::DeployReading));
        }
        drop(reading);
        let late: Shared<Option<crate::deploy_staging_prune::BundleRead>> = Arc::default();
        {
            let (late, release) = (Arc::clone(&late), t.legacy.join("release"));
            seam::at(&t.root, "before_reopen", move || {
                *late.lock().unwrap() = Some(hold_bundle(&release));
            });
        }
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::DeployReading));
        assert!(t.intact());
    }

    #[tokio::test]
    async fn a_deploy_that_starts_after_the_survey_keeps_the_root_release_target_5792() {
        let t = retired_target();
        let store = Arc::new(store());
        {
            let store = Arc::clone(&store);
            seam::at(&t.root, "after_survey", move || {
                let guard = store.try_lock().unwrap();
                deploy(&guard, &"f".repeat(40), None);
            });
        }
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::LiveDeploy));
        assert!(t.intact());
    }

    #[tokio::test]
    async fn a_target_swapped_or_repinned_after_its_proofs_is_never_removed_5792() {
        let store = store();
        let t = retired_target();
        let aside = t.root.join("aside");
        {
            let (legacy, aside) = (t.legacy.clone(), aside.clone());
            seam::at(&t.root, "before_reopen", move || {
                fs::rename(&legacy, &aside).unwrap();
                fs::create_dir_all(legacy.join("release")).unwrap();
                fs::write(legacy.join("release/operator-work"), b"keep").unwrap();
            });
        }
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::PlacementChanged));
        assert!(aside.join("release/deps/librsid.rlib").is_file());
        assert!(t.legacy.join("release/operator-work").is_file());

        let t = retired_target();
        let moved = Arc::new(AtomicBool::new(false));
        let pin: PinSource = {
            let moved = Arc::clone(&moved);
            let (pinned, here, filesystem) = (t.pinned.clone(), t.legacy.clone(), t.filesystem ^ 1);
            Arc::new(move || {
                let at = if moved.load(Ordering::SeqCst) {
                    &here
                } else {
                    &pinned
                };
                Some(Ok((at.clone(), filesystem)))
            })
        };
        {
            let moved = Arc::clone(&moved);
            seam::at(&t.root, "before_reopen", move || {
                moved.store(true, Ordering::SeqCst);
            });
        }
        let verdict = t.pass(&store, false, pin, false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::PinnedHere));
        assert!(t.intact());
    }

    #[test]
    fn measuring_and_removing_never_cross_into_another_mount_5792() {
        let t = retired_target();
        let release = fs::File::open(t.legacy.join("release")).unwrap();
        let here = linux::Mount::of(&release).unwrap();
        let elsewhere = linux::Mount::of(&fs::File::open("/proc").unwrap()).unwrap();
        assert_ne!(here, elsewhere);

        assert_eq!(linux::Walk::within(here).bytes(&release, 1), Some(1000));
        assert_eq!(linux::Walk::within(elsewhere).bytes(&release, 1), None);
        assert!(linux::clear(&release, elsewhere, 0).is_err());
        assert!(t.intact());
    }

    #[tokio::test]
    async fn git_work_a_stranded_tombstone_and_a_link_are_kept_5792() {
        let store = store();
        let t = retired_target();
        fs::create_dir_all(t.legacy.join("debug/checkout")).unwrap();
        fs::write(t.legacy.join("debug/checkout/.git"), b"gitdir: elsewhere").unwrap();
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(
            (verdict.outcome, verdict.bytes),
            (RetiredOutcome::Reclaimed, Some(1000 + 3))
        );
        assert!(t.legacy.join("debug/checkout/.git").is_file());
        assert!(t.legacy.join("debug/stale").is_file());
        assert!(!t.legacy.join("release").exists());

        let t = retired_target();
        let stranded = t.legacy.join(".rsi-retired-output/release/unproven");
        fs::create_dir_all(stranded.parent().unwrap()).unwrap();
        fs::write(&stranded, b"x").unwrap();
        for dry_run in [true, false] {
            let verdict = t.pass(&store, false, t.off_volume(), dry_run).await;
            assert_eq!(verdict.outcome, kept(RetiredKeep::Stranded));
        }
        assert!(stranded.is_file());
        assert!(t.intact());

        let t = retired_target();
        let outside = t.root.with_file_name("outside-target");
        fs::rename(&t.legacy, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &t.legacy).unwrap();
        let verdict = t.pass(&store, false, t.off_volume(), false).await;
        assert_eq!(verdict.outcome, kept(RetiredKeep::NotADirectory));
        assert!(outside.join("release/deps/librsid.rlib").is_file());
    }

    #[tokio::test]
    async fn deploy_source_trees_are_never_reclaimed_5792() {
        let t = retired_target();
        let store = store();
        let id = deploy(
            &store.try_lock().unwrap(),
            &"a".repeat(40),
            Some(DeployState::Failed),
        );
        let sources = [
            format!("deploy-source-{id}"),
            format!(".pruned-deploy-source-{id}"),
        ]
        .map(|name| t.root.join(name));
        for source in &sources {
            fs::create_dir_all(source.join("crates")).unwrap();
            let admin = format!("gitdir: /repo/.git/worktrees/deploy-source-{id}\n");
            fs::write(source.join(".git"), admin).unwrap();
            fs::write(source.join("crates/lib.rs"), b"x").unwrap();
        }
        for dry_run in [true, false] {
            let report = prune_with_store_fence(&store, &t.root, "b", dry_run, WAIT)
                .await
                .unwrap();
            let paths: Vec<_> = report.retired.iter().map(|v| v.path.clone()).collect();
            assert_eq!(paths, [t.legacy.clone()]);
        }
        for source in &sources {
            assert!(
                source.join("crates/lib.rs").is_file(),
                "{}",
                source.display()
            );
        }
    }
}
