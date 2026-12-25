//! Git-worktree-backed sandbox implementation.
//!
//! Allocation:
//! 1. Verify `origin` is inside a git working tree via
//!    `git -C origin rev-parse --is-inside-work-tree`.
//! 2. Pre-validate the proposed sandbox root with
//!    `path_safety::canonicalize_non_strict` so we reject nonsense paths
//!    (symlink cycles) before asking git to create them.
//! 3. `git -C origin worktree add -b <branch> --quiet <root> <commit>` — creates
//!    the directory and the branch atomically from an authenticated source
//!    commit. If the add fails for any reason
//!    (dirty index, name collision, disk full), git cleans up after itself
//!    and we surface the stderr to the caller.
//!
//! The raw force/prune/recursive destroy helpers are compiled only for isolated
//! tests. Production source-root deletion is owned by the branch-first cohort
//! settlement primitives below: they require repository locking, exact direct
//! ref proof, non-force removal, durable recovery authority, and final
//! postcondition checks. The one narrow exception is `retained_successor`:
//! a never-published master-successor allocation proven pristine and
//! unique-commit-free is removed without force under the repository lock.
//! In-band allocation rollback also removes its own never-published root after
//! a timeout, allowing only clean or missing tracked files and no foreign data.

use super::SandboxAllocation;
use crate::error::{DaemonError, Result};
use crate::path_safety::{canonicalize_non_strict, private_child_directory_is_authentic};
use crate::process_control::{
    EscapeSweep, ProcessContainment, configure_std_process_group, terminate_owned_group_cleanup,
};
use rsi_common::types::SandboxKind;
use rsid_config::sandbox_source::{
    decode_git_text, decode_worktree_field, same_path, valid_object_id,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::CString;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

mod git_state;
pub mod origin_pin;
pub mod pinned_remote;
pub mod pinned_sandbox;
pub mod private_layout;
use private_layout::{SandboxLayout, SandboxTreeScope};
use rsid_core::branch_prefix::branch_prefix_for;
use rsid_core::sandbox_git::index_tag_hides_edit;
mod retained_successor;
mod settlement_declaration;

pub use git_state::observe_sandbox_git_state;
pub use retained_successor::{
    RETAINED_SUCCESSOR_ROOT_FOREIGN, RetainedSuccessorRoot, freshest_successor_source,
    reclaim_retained_successor_root,
};
pub use rsid_config::settlement_declaration::SettlementDeclaration;
pub use rsid_core::package_store_links::{
    FilesystemIdentity, PackageStoreRoots, StoreAllowanceStats,
};
use settlement_declaration::read_committed_declaration;

const MAX_GIT_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_GIT_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_GIT_STREAM_RECORDS: usize = 1_000_000;
const MAX_GIT_RECORD_BYTES: usize = 16 * 1024;
const MAX_GIT_WORKTREE_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_GIT_WORKTREE_RECORDS: usize = 262_144;
const MAX_GIT_WORKTREE_RECORD_BYTES: usize = 16 * 1024;
pub const MAX_GIT_WORKTREE_ENTRIES: usize = 65_536;
const MAX_GIT_STDIN_BYTES: usize = 32 * 1024;
const GIT_EXECUTION_TIMEOUT: Duration = Duration::from_secs(30);
const ROLLING_FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// Hub #6687: the one fetch before an exact-commit launch source is refused.
const COMMIT_SOURCE_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const GIT_POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(1);
const QUARANTINE_DIRECTORY_MODE: u32 = 0o700;
const QUARANTINE_TREE_MAX_ENTRIES: usize = 262_144;
const QUARANTINE_TREE_MAX_RELATIVE_PATH_BYTES: usize = 64 * 1024 * 1024;
const QUARANTINE_TREE_MAX_DEPTH: usize = 1_024;
const QUARANTINE_TREE_DEADLINE: Duration = Duration::from_secs(10);
#[cfg(not(target_os = "macos"))]
const QUARANTINE_MOUNTINFO_MAX_BYTES: usize = 16 * 1024 * 1024;
const QUARANTINE_MOUNTINFO_MAX_RECORDS: usize = 131_072;
const WORKTREE_ADMIN_FILE_MAX_BYTES: usize = 16 * 1024;
const MAX_SETTLEMENT_CONFIG_LISTING_BYTES: usize = 1024 * 1024;
const MAX_SETTLEMENT_CONFIG_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECOVERY_STATE_DISPATCHES: usize = 2;

static REPOSITORY_MUTATION_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<RepositoryMutationEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Who holds one repository's mutation guard (#2663). Recorded by the guard
/// itself, so it reflects lock ownership and not journal chronology: a replayed
/// older settlement run holds the repository while a newer run is the latest
/// receipt, and an unrelated Git operation holds it while no run does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryHolder {
    /// A settlement run is mutating one of the repository's roots.
    SettlementRun(Uuid),
    /// Any other daemon operation (audit, purge, cleanup, ...), named by a
    /// static label; `with_repository_mutation` records `git_operation`.
    Operation(&'static str),
}

impl RepositoryHolder {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SettlementRun(_) => "settlement_run",
            Self::Operation(_) => "operation",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::SettlementRun(_) => "settlement_run",
            Self::Operation(label) => label,
        }
    }

    pub fn run_id(&self) -> Option<Uuid> {
        match self {
            Self::SettlementRun(run_id) => Some(*run_id),
            Self::Operation(_) => None,
        }
    }
}

// #1510: the session, job or daemon lane a repository holder acts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepositoryHolderOwner {
    Session(Uuid),
    Job(Uuid),
    Lane(&'static str),
}

impl RepositoryHolderOwner {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Session(_) => "session",
            Self::Job(_) => "job",
            Self::Lane(_) => "lane",
        }
    }
}

// #1510: the holder a bounded waiter observed, with what it needs to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedRepositoryHolder {
    pub holder: RepositoryHolder,
    pub owner: Option<RepositoryHolderOwner>,
    pub held_since: chrono::DateTime<chrono::Utc>,
    pub repository_path: PathBuf,
}

impl ObservedRepositoryHolder {
    // Format: {kind, label, run_id, owner_kind, owner_session_id, owner_job_id, owner_lane, held_since, held_secs, repository_path}
    pub fn to_wire(&self) -> serde_json::Value {
        let (session, job, lane) = match self.owner {
            Some(RepositoryHolderOwner::Session(id)) => (Some(id.to_string()), None, None),
            Some(RepositoryHolderOwner::Job(id)) => (None, Some(id.to_string()), None),
            Some(RepositoryHolderOwner::Lane(lane)) => (None, None, Some(lane)),
            None => (None, None, None),
        };
        let held_secs = chrono::Utc::now()
            .signed_duration_since(self.held_since)
            .num_seconds()
            .max(0);
        serde_json::json!({
            "kind": self.holder.kind(),
            "label": self.holder.label(),
            "run_id": self.holder.run_id().map(|id| id.to_string()),
            "owner_kind": self.owner.map(|owner| owner.kind()),
            "owner_session_id": session,
            "owner_job_id": job,
            "owner_lane": lane,
            "held_since": self
                .held_since
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            "held_secs": held_secs,
            "repository_path": self.repository_path.to_string_lossy(),
        })
    }
}

thread_local! {
    static REPOSITORY_HOLDER_OWNER: std::cell::Cell<Option<RepositoryHolderOwner>> =
        const { std::cell::Cell::new(None) };
}

#[must_use = "the owner is recorded only while the scope is alive"]
pub struct RepositoryHolderOwnerScope {
    previous: Option<RepositoryHolderOwner>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for RepositoryHolderOwnerScope {
    fn drop(&mut self) {
        REPOSITORY_HOLDER_OWNER.with(|cell| cell.set(self.previous));
    }
}

pub fn enter_repository_holder_owner(
    owner: Option<RepositoryHolderOwner>,
) -> RepositoryHolderOwnerScope {
    RepositoryHolderOwnerScope {
        previous: REPOSITORY_HOLDER_OWNER.with(|cell| cell.replace(owner)),
        _not_send: std::marker::PhantomData,
    }
}

pub fn with_repository_holder_owner<T>(
    owner: Option<RepositoryHolderOwner>,
    body: impl FnOnce() -> T,
) -> T {
    let _scope = enter_repository_holder_owner(owner);
    body()
}

fn current_repository_holder_owner() -> Option<RepositoryHolderOwner> {
    REPOSITORY_HOLDER_OWNER.with(std::cell::Cell::get)
}

/// The outcome of a bounded attempt to take the repository guard.
#[derive(Debug)]
pub enum RepositoryWait<T> {
    Ran(T),
    /// The guard stayed held for the whole wait; `holder` is the owner observed
    /// at that moment (`None` only inside the instant between a holder taking
    /// the guard and recording itself, or after it released).
    Busy {
        holder: Option<ObservedRepositoryHolder>,
    },
}

struct RepositoryMutationEntry {
    identity: PathBuf,
    lock: Mutex<()>,
    holder: Mutex<Option<ObservedRepositoryHolder>>,
}

impl RepositoryMutationEntry {
    fn observe_holder(&self) -> Option<ObservedRepositoryHolder> {
        self.holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record `holder` until the returned scope drops, which is before the
    /// caller's lock guard releases.
    fn record_holder(&self, holder: RepositoryHolder) -> RepositoryHolderScope<'_> {
        *self
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ObservedRepositoryHolder {
            holder,
            owner: current_repository_holder_owner(),
            held_since: chrono::Utc::now(),
            repository_path: self.identity.clone(),
        });
        #[cfg(any(test, feature = "test-seam"))]
        repository_hold_watch::entered(&self.identity);
        RepositoryHolderScope { entry: self }
    }
}

struct RepositoryHolderScope<'a> {
    entry: &'a RepositoryMutationEntry,
}

impl Drop for RepositoryHolderScope<'_> {
    fn drop(&mut self) {
        #[cfg(any(test, feature = "test-seam"))]
        repository_hold_watch::left(&self.entry.identity);
        *self
            .entry
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[cfg(any(test, feature = "test-seam"))]
pub mod repository_hold_watch {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    struct Watch {
        id: u64,
        prefix: PathBuf,
        current: usize,
        peak: usize,
        entered: usize,
    }

    static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    fn with_watches<T>(body: impl FnOnce(&mut Vec<Watch>) -> T) -> T {
        body(
            &mut WATCHES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(super) fn entered(identity: &Path) {
        with_watches(|watches| {
            for watch in watches
                .iter_mut()
                .filter(|w| identity.starts_with(&w.prefix))
            {
                watch.current += 1;
                watch.entered += 1;
                watch.peak = watch.peak.max(watch.current);
            }
        });
    }

    pub(super) fn left(identity: &Path) {
        with_watches(|watches| {
            for watch in watches
                .iter_mut()
                .filter(|w| identity.starts_with(&w.prefix))
            {
                watch.current = watch.current.saturating_sub(1);
            }
        });
    }

    pub struct RepositoryHoldWatch {
        id: u64,
    }

    pub fn watch(prefix: &Path) -> RepositoryHoldWatch {
        let prefix = std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        with_watches(|watches| {
            watches.push(Watch {
                id,
                prefix,
                current: 0,
                peak: 0,
                entered: 0,
            })
        });
        RepositoryHoldWatch { id }
    }

    impl RepositoryHoldWatch {
        fn read<T>(&self, field: impl Fn(&Watch) -> T) -> T {
            with_watches(|watches| {
                field(
                    watches
                        .iter()
                        .find(|watch| watch.id == self.id)
                        .expect("registered repository hold watch"),
                )
            })
        }

        pub fn peak(&self) -> usize {
            self.read(|watch| watch.peak)
        }

        pub fn current(&self) -> usize {
            self.read(|watch| watch.current)
        }

        pub fn entered(&self) -> usize {
            self.read(|watch| watch.entered)
        }
    }

    impl Drop for RepositoryHoldWatch {
        fn drop(&mut self) {
            with_watches(|watches| watches.retain(|watch| watch.id != self.id));
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static ATOMIC_REF_PRE_SPAWN_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static DIRECT_REF_EMPTY_LOOKUP_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        std::cell::RefCell::new(None);
    static WORKTREE_REMOVE_POST_EFFECT_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static WORKTREE_REMOVE_LOST_ACK_TEST: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
    static RESTORE_REATTACH_LOST_ACK_TEST: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryTargetObservation {
    pub repository_identity: String,
    pub canonical_repo_dir: PathBuf,
    pub target_ref: String,
    /// The commit that source ancestry is proved against: the local target
    /// branch tip for [`observe_repository_target_locked`], the fetched
    /// remote-tracking tip for [`observe_settlement_target_locked`] when the
    /// repository has an `origin`.
    pub target_oid: String,
    /// The local target branch tip, which a removal must leave untouched.
    pub local_target_oid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeObservation {
    pub root_exists: bool,
    pub root_is_symlink: bool,
    pub registered: bool,
    pub registered_head: Option<String>,
    pub registered_branch: Option<String>,
    pub head_oid: Option<String>,
    pub head_ref: Option<String>,
    pub clean: bool,
    pub clean_state_digest: String,
    /// Bounded, escaped status paths from this observation; never file contents.
    pub dirty_detail: Option<String>,
}

/// Whether the live quarantine root `live` is the directory a persisted proof
/// recorded as (`recorded_device`, `recorded_inode`) when a later daemon run
/// compares them (#7025). The inode must match. The device must match, or
/// (Linux) the recorded one is a number a remount renumbered: btrfs, overlay
/// and tmpfs report an anonymous `st_dev` assigned at mount time (#6861). With
/// `born_by` the directory must also have been born no later than that instant,
/// so a directory that reused the inode never binds; with no birth time or no
/// instant only the exact device binds. A caller that passes `None` here uses
/// [`recorded_root_binds_across_remount`] instead, because another persisted
/// proof (the device-free tree digest) already pins the tree.
pub fn recorded_root_binds(
    root: &Path,
    live: FilesystemIdentity,
    recorded_device: u64,
    recorded_inode: u64,
    born_by: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    if live.inode != recorded_inode {
        return false;
    }
    if live.device == recorded_device {
        return true;
    }
    cfg!(target_os = "linux")
        && born_by.is_some_and(|instant| {
            std::fs::symlink_metadata(root)
                .ok()
                .filter(|metadata| {
                    metadata.is_dir()
                        && metadata.dev() == live.device
                        && metadata.ino() == live.inode
                })
                .and_then(|metadata| metadata.created().ok())
                .is_some_and(|birth| chrono::DateTime::<chrono::Utc>::from(birth) <= instant)
        })
}

/// The inode and the device of a persisted root identity, tolerating a Linux
/// remount's device renumbering without a birth bound. Only for a comparison
/// whose caller also compares a persisted device-free tree digest, which binds
/// every entry's inode, size and timestamps (#7025).
pub const fn recorded_root_binds_across_remount(
    live: FilesystemIdentity,
    recorded_device: u64,
    recorded_inode: u64,
) -> bool {
    live.inode == recorded_inode && (live.device == recorded_device || cfg!(target_os = "linux"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantinePathProof {
    pub(crate) original_root: PathBuf,
    pub quarantine_root: PathBuf,
    pub(crate) root_identity: FilesystemIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeAdminIdentity {
    pub repository_identity: PathBuf,
    pub admin_directory: PathBuf,
    pub admin_id: String,
    pub root_identity: FilesystemIdentity,
}

#[derive(Debug, Clone)]
pub struct QuarantineTreeProof {
    root: PathBuf,
    root_identity: FilesystemIdentity,
    tree_digest: String,
    /// The digest earlier daemons recorded: the same walk with every entry's raw
    /// `st_dev` hashed in. A run persisted before the device-free digest still
    /// carries this form, so a comparison accepts either (#7025).
    legacy_tree_digest: String,
    identities: HashSet<FilesystemIdentity>,
    /// Superblock devices that can serve tree entries: the root's `st_dev`
    /// plus the `major:minor` of every mount whose mount point is the root or
    /// an ancestor of it in the daemon's mount namespace. On btrfs a
    /// subvolume's `st_dev` differs from the superblock device mountinfo
    /// reports, so the ancestor mounts are included too. `None` when an
    /// ancestor record's device could not be parsed: every mount then counts
    /// as possibly serving the tree.
    filesystem_devices: Option<HashSet<u64>>,
    /// The content stores this proof excused outside links into (#6549);
    /// every re-proof of the tree applies the same allowance.
    package_stores: PackageStoreRoots,
    /// #9149: sum of non-symlink entry sizes observed during the tree walk, avoiding a duplicate size walk.
    total_bytes: u64,
}

impl QuarantineTreeProof {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub const fn root_identity(&self) -> FilesystemIdentity {
        self.root_identity
    }

    /// #9149: sum of non-symlink entry sizes observed during this tree proof.
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// The tree digest persisted across daemon runs. It hashes no `st_dev`: every
    /// entry is on the root's device (a cross-device entry refuses the proof), so
    /// the device adds no identity, and a remount that renumbers an anonymous
    /// device (btrfs, overlay, tmpfs) must not change it (#7025).
    pub fn tree_digest(&self) -> &str {
        &self.tree_digest
    }

    /// The device-hashing digest of daemons before #7025, for comparing a run
    /// they recorded.
    pub fn legacy_tree_digest(&self) -> &str {
        &self.legacy_tree_digest
    }

    pub fn contains_identity(&self, device: u64, inode: u64) -> bool {
        self.identities
            .contains(&FilesystemIdentity::new(device, inode))
    }

    /// Whether any entry of the quarantined tree lives on `device`. A
    /// descriptor whose every observed identity is on another device (procfs,
    /// an anonymous inode, a dmabuf, a pipe) cannot reference a tree entry.
    pub const fn contains_device(&self, device: u64) -> bool {
        // #9149: cross-device entries are rejected during the walk, so every tree identity shares `root_identity.device`.
        self.root_identity.device == device
    }

    /// #9149: iterate all proved `(device, inode)` identities so a shared holder scan can index multiple trees once.
    pub fn identities_iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.identities
            .iter()
            .map(|identity| (identity.device, identity.inode))
    }

    /// Whether a mount whose mountinfo `major:minor` is given may expose a
    /// tree entry. A mount of another superblock cannot: a bind mount of any
    /// tree directory shares the tree's superblock and so its device (#1226).
    /// Callers use this only to excuse a mount whose path could not be
    /// resolved; it is never a reason to skip a resolvable identity check.
    pub fn mount_device_may_hold_tree(&self, major: u64, minor: u64) -> bool {
        let (Some(device), Some(devices)) = (
            mountinfo_device_number(major, minor),
            self.filesystem_devices.as_ref(),
        ) else {
            return true;
        };
        devices.contains(&device)
    }

    #[cfg(any(test, feature = "test-seam"))]
    #[cfg(test)]
    #[cfg(target_os = "linux")]
    fn entry_count(&self) -> usize {
        self.identities.len()
    }
}

#[derive(Debug, Clone)]
struct RegisteredWorktree {
    root: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    prunable: bool,
    /// Git's lock reason (`Some("")` when locked without one), if locked.
    locked: Option<String>,
}

struct QuarantineTreeDigestEntry {
    relative_path: Vec<u8>,
    identity: FilesystemIdentity,
    mode: u32,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
    /// Link count of a multiply-linked regular file; `None` for every other
    /// entry, so trees without such files keep their v1 digest bytes.
    multiple_links: Option<u64>,
}

impl QuarantineTreeDigestEntry {
    fn from_metadata(relative_path: Vec<u8>, metadata: &std::fs::Metadata) -> Self {
        Self {
            relative_path,
            identity: FilesystemIdentity::from_metadata(metadata),
            mode: metadata.mode(),
            size: metadata.size(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
            multiple_links: (metadata.file_type().is_file() && metadata.nlink() != 1)
                .then(|| metadata.nlink()),
        }
    }
}

/// Serialize every daemon Git mutation for one repository. Callers must not
/// await while inside `operation`; all Git work is synchronous and intended
/// for a bounded blocking task. The holder is recorded as an anonymous
/// `git_operation`; a caller that can name itself uses
/// [`with_repository_mutation_as`].
pub fn with_repository_mutation<T>(
    origin: &Path,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_repository_mutation_as(
        origin,
        RepositoryHolder::Operation("git_operation"),
        operation,
    )
}

/// [`with_repository_mutation`] that records `holder` for the time it holds the
/// repository, so a bounded waiter can name the real owner (#2663).
pub fn with_repository_mutation_as<T>(
    origin: &Path,
    holder: RepositoryHolder,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let entry = repository_mutation_entry(origin)?;
    let _guard = entry
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _holder = entry.record_holder(holder);
    // Marks this thread as holding the repository mutex so Store and stripe
    // waits beneath it are bounded (global lock order, Issue #606).
    let _held = crate::store::custody_lock_order::HeldScope::repository();
    operation()
}

pub fn with_repository_mutation_for<T>(
    origin: &Path,
    holder: RepositoryHolder,
    owner: RepositoryHolderOwner,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_repository_holder_owner(Some(owner), || {
        with_repository_mutation_as(origin, holder, operation)
    })
}

/// Like [`with_repository_mutation_as`], but gives up after `wait` and returns
/// [`RepositoryWait::Busy`] with the observed holder, without running
/// `operation`, when another holder still has the repository (#2622). A read
/// that must answer inside its transport deadline uses this so a long
/// settlement saga yields a typed busy answer instead of a timeout. The wait is
/// polled, never unbounded, and takes nothing the holder owns.
pub fn with_repository_mutation_within<T>(
    origin: &Path,
    wait: std::time::Duration,
    holder: RepositoryHolder,
    operation: impl FnOnce() -> Result<T>,
) -> Result<RepositoryWait<T>> {
    let entry = repository_mutation_entry(origin)?;
    let deadline = std::time::Instant::now() + wait;
    let _guard = loop {
        match entry.lock.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Ok(RepositoryWait::Busy {
                        holder: entry.observe_holder(),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    };
    let _holder = entry.record_holder(holder);
    let _held = crate::store::custody_lock_order::HeldScope::repository();
    operation().map(RepositoryWait::Ran)
}

/// Whether some thread holds the repository mutation lock of `origin` now. A
/// `_locked` entry point uses it as a sanity check that its caller took the
/// lock: `false` proves the caller did not; `true` cannot tell which thread
/// holds it.
pub(crate) fn repository_mutation_is_held(origin: &Path) -> Result<bool> {
    let entry = repository_mutation_entry(origin)?;
    Ok(matches!(
        entry.lock.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ))
}

fn repository_mutation_entry(origin: &Path) -> Result<Arc<RepositoryMutationEntry>> {
    let identity = repository_identity_path(origin)?;
    let mut registry = REPOSITORY_MUTATION_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(Arc::clone(registry.entry(identity.clone()).or_insert_with(
        || {
            Arc::new(RepositoryMutationEntry {
                identity,
                lock: Mutex::new(()),
                holder: Mutex::new(None),
            })
        },
    )))
}

pub fn observe_repository_target_locked(origin: &Path) -> Result<RepositoryTargetObservation> {
    let target_ref = run_git_text(
        origin,
        &["symbolic-ref", "-q", "HEAD"],
        "resolve target ref",
    )?;
    observe_repository_branch_locked(origin, &target_ref)
}

fn observe_repository_branch_locked(
    origin: &Path,
    target_ref: &str,
) -> Result<RepositoryTargetObservation> {
    let canonical_repo_dir = std::fs::canonicalize(origin).map_err(|_| {
        DaemonError::InvalidParam("settlement repository path is unavailable".into())
    })?;
    let repository_identity = repository_identity_path(origin)?
        .to_string_lossy()
        .to_string();
    if !target_ref.starts_with("refs/heads/") {
        return Err(DaemonError::InvalidParam(
            "settlement target is detached or not a local branch".into(),
        ));
    }
    let target_oid = resolve_ref_locked(origin, target_ref)?.ok_or_else(|| {
        DaemonError::InvalidParam("settlement target branch is unavailable".into())
    })?;
    Ok(RepositoryTargetObservation {
        repository_identity,
        canonical_repo_dir,
        target_ref: target_ref.to_string(),
        local_target_oid: target_oid.clone(),
        target_oid,
    })
}

fn repository_has_origin_remote_locked(origin: &Path) -> Result<bool> {
    let output = run_git_raw(
        origin,
        &["config", "--get", "remote.origin.url"],
        "observe origin remote",
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(DaemonError::Process(
            "Git origin remote observation failed".into(),
        )),
    }
}

/// A pinned-remote failure as settlement types it: an untrusted origin stays
/// the typed [`origin_pin::ORIGIN_URL_UNTRUSTED`] refusal, anything else is a
/// process error.
fn pinned_remote_error(why: String) -> DaemonError {
    match why.starts_with(origin_pin::ORIGIN_URL_UNTRUSTED) {
        true => DaemonError::InvalidParam(why),
        false => DaemonError::Process(why),
    }
}

/// Hub #6277: every settlement read of or fetch from `origin` runs in a
/// daemon-private git directory ([`pinned_remote::PinnedRemote`]) whose only
/// remote is the URL the daemon's pin verified, so no transport key a sandbox
/// writes into the shared `.git/config` (an ssh command, a proxy, a credential
/// helper, an upload-pack, an `insteadOf`) redirects it or runs a program.
/// The pin (#6208) is checked here and again in `settle`, so a worktree that
/// rewrote `remote.origin.url`, `pushurl` or `url.*.insteadOf` is refused,
/// typed [`origin_pin::ORIGIN_URL_UNTRUSTED`]. `label` names a repository
/// without `origin` in the error.
fn pinned_remote_locked(origin: &Path, label: &str) -> Result<pinned_remote::PinnedRemote> {
    pinned_remote::PinnedRemote::open(origin)
        .map_err(pinned_remote_error)?
        .ok_or_else(|| DaemonError::Process(format!("{label}: the repository has no origin")))
}

fn remote_tracking_ref_for(target_ref: &str) -> Result<String> {
    target_ref
        .strip_prefix("refs/heads/")
        .map(|branch| format!("refs/remotes/origin/{branch}"))
        .ok_or_else(|| DaemonError::InvalidParam("settlement target is not a local branch".into()))
}

/// The queue's tracking ref for the integration branch. A repository whose
/// checkout holds this ref has fetched the queue destination from `origin`.
fn queue_tracking_ref() -> Result<String> {
    remote_tracking_ref_for(rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF)
}

/// Fetch `refs/heads/<branch>` of `origin` into `refs/remotes/origin/<branch>`
/// with a bounded timeout, then require the tracking ref to resolve.
fn fetch_origin_branch_locked(origin: &Path, target_ref: &str) -> Result<()> {
    let tracking = remote_tracking_ref_for(target_ref)?;
    let refspec = format!("+{target_ref}:{tracking}");
    let remote = pinned_remote_locked(origin, "settlement target fetch")?;
    let mut fetch = git_command();
    fetch.args([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--no-auto-gc",
        "--refmap=",
        rsi_common::rolling_queue::ROLLING_QUEUE_REMOTE,
        refspec.as_str(),
    ]);
    remote.aim(&mut fetch);
    let limits = ProcessLimits {
        execution_timeout: ROLLING_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    let fetched =
        capture_bounded_with_limits(&mut fetch, "fetch settlement target tip", None, limits);
    match fetched {
        Ok(output) if output.status.success() => {}
        _ => {
            return Err(DaemonError::Process(
                "settlement target fetch did not succeed".into(),
            ));
        }
    }
    remote.settle(true).map_err(pinned_remote_error)?;
    resolve_ref_locked(origin, &tracking)?.ok_or_else(|| {
        DaemonError::Process("settlement target fetch left no tracking ref".into())
    })?;
    Ok(())
}

/// Hub #6687: a commit a satellite pushed to `origin` is not in the hub
/// repository until something fetches it, and an exact-commit launch source
/// used to be refused as unknown for that reason alone. One bounded fetch of
/// every origin branch into its `refs/remotes/origin/*` tracking ref (the
/// plain `git fetch origin`): no local branch, HEAD, index or worktree moves.
/// Blocking; the caller runs it outside the Store lock.
///
/// # Errors
/// The repository has no trusted `origin`, or the fetch failed or timed out.
pub fn fetch_origin_branches_bounded(repo: &Path) -> Result<()> {
    let remote = pinned_remote_locked(repo, "commit source fetch")?;
    let mut fetch = git_command();
    fetch.args([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--no-auto-gc",
        "--refmap=",
        rsi_common::rolling_queue::ROLLING_QUEUE_REMOTE,
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    remote.aim(&mut fetch);
    let limits = ProcessLimits {
        execution_timeout: COMMIT_SOURCE_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    match capture_bounded_with_limits(&mut fetch, "fetch origin for commit source", None, limits) {
        Ok(output) if output.status.success() => {}
        Ok(_) => {
            return Err(DaemonError::Process(
                "the fetch of origin did not succeed".into(),
            ));
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "the fetch of origin did not finish: {error}"
            )));
        }
    }
    remote.settle(true).map_err(pinned_remote_error)
}

/// Whether `oid` is a commit object of `repo` (never fetches).
#[must_use]
pub fn commit_object_present(repo: &Path, oid: &str) -> bool {
    require_commit_object_locked(repo, oid).is_ok()
}

/// Whether `origin` advertises the queue's integration branch.
fn origin_advertises_queue_branch_locked(origin: &Path) -> Result<bool> {
    origin_advertises_branch_locked(origin, rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF)
}

/// Whether `origin` advertises `target_ref` (`refs/heads/<branch>`). `Ok(false)`
/// only on a clean "no matching ref" answer; any other failure is an error, so
/// an unreachable origin never reads as "has no such branch".
fn origin_advertises_branch_locked(origin: &Path, target_ref: &str) -> Result<bool> {
    let remote = pinned_remote_locked(origin, "settlement target listing")?;
    let mut ls_remote = git_command();
    ls_remote.args([
        "ls-remote",
        "--exit-code",
        rsi_common::rolling_queue::ROLLING_QUEUE_REMOTE,
        target_ref,
    ]);
    remote.aim(&mut ls_remote);
    let limits = ProcessLimits {
        execution_timeout: ROLLING_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    let output =
        capture_bounded_with_limits(&mut ls_remote, "list settlement target", None, limits)
            .map_err(|_| {
                DaemonError::Process("settlement target listing did not succeed".into())
            })?;
    remote.settle(false).map_err(pinned_remote_error)?;
    match output.status.code() {
        Some(0) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let exact = stdout.lines().any(|line| {
                line.split_once('\t')
                    .is_some_and(|(_, name)| name == target_ref)
            });
            if exact {
                return Ok(true);
            }
            Err(DaemonError::Process(
                "settlement target listing was ambiguous".into(),
            ))
        }
        Some(2) => Ok(false),
        _ => Err(DaemonError::Process(
            "settlement target listing did not succeed".into(),
        )),
    }
}

/// Hub #6197: refusal code when `origin` does not name its default branch as
/// one branch (a detached or ambiguous remote HEAD), or that branch moved while
/// the audit fetched it, so settlement cannot read the `[integration]`
/// declaration at a commit `origin` vouches for.
pub const SETTLEMENT_DEFAULT_BRANCH_UNVERIFIED: &str = "integration_default_branch_unverified";

/// The shared ref the integration declaration is read through outside the
/// audit's fetch (apply rechecks, fence tips).
const ORIGIN_DEFAULT_HEAD: &str = "refs/remotes/origin/HEAD";

/// The default branch `origin` names in `git ls-remote --symref origin HEAD`
/// output: `Ok(Some((refs/heads/<branch>, tip)))`, or `Ok(None)` when origin
/// advertises no HEAD commit (an unborn default branch). Only lines named
/// exactly `HEAD` are read. A HEAD commit without a branch (detached), a
/// symref outside `refs/heads/`, a malformed id or a repeated line is the
/// refusal detail. The merge queue reads its publication branch through the
/// same parser (#891), with [`SETTLEMENT_DEFAULT_BRANCH_UNVERIFIED`] as its
/// refusal.
pub fn parse_origin_default_head(
    listing: &str,
) -> std::result::Result<Option<(String, String)>, &'static str> {
    let mut branch = None;
    let mut tip = None;
    for line in listing.lines() {
        let Some((value, name)) = line.split_once('\t') else {
            return Err("origin's HEAD listing is malformed");
        };
        if name != "HEAD" {
            continue;
        }
        match value.strip_prefix("ref: ") {
            Some(reference) => record_origin_head_branch(&mut branch, reference)?,
            None => record_origin_head_tip(&mut tip, value)?,
        }
    }
    match (branch, tip) {
        (Some(branch), Some(tip)) => Ok(Some((branch.to_string(), tip.to_string()))),
        (None, Some(_)) => Err("origin's HEAD is detached, not a branch"),
        (_, None) => Ok(None),
    }
}

/// One `ref: refs/heads/<branch>\tHEAD` line: a portable branch, once.
fn record_origin_head_branch<'a>(
    branch: &mut Option<&'a str>,
    reference: &'a str,
) -> std::result::Result<(), &'static str> {
    let named = reference
        .strip_prefix("refs/heads/")
        .is_some_and(|name| declared_target_ref(name).is_ok());
    if !named || branch.replace(reference).is_some() {
        return Err("origin's HEAD does not name exactly one branch");
    }
    Ok(())
}

/// One `<oid>\tHEAD` line: a full object id, once.
fn record_origin_head_tip<'a>(
    tip: &mut Option<&'a str>,
    value: &'a str,
) -> std::result::Result<(), &'static str> {
    if !valid_object_id(value) || tip.replace(value).is_some() {
        return Err("origin's HEAD commit is ambiguous");
    }
    Ok(())
}

/// `git ls-remote --symref origin HEAD`, bounded like the target listing. A
/// listing that does not complete is a process error (the audit's
/// `target_fetch_failed`), never an empty answer.
fn list_origin_default_head_locked(origin: &Path) -> Result<Option<(String, String)>> {
    let remote = pinned_remote_locked(origin, "origin default branch listing")?;
    let mut ls_remote = git_command();
    ls_remote.args([
        "ls-remote",
        "--symref",
        rsi_common::rolling_queue::ROLLING_QUEUE_REMOTE,
        "HEAD",
    ]);
    remote.aim(&mut ls_remote);
    let limits = ProcessLimits {
        execution_timeout: ROLLING_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    let output =
        capture_bounded_with_limits(&mut ls_remote, "list origin default branch", None, limits)
            .map_err(|_| {
                DaemonError::Process("origin default branch listing did not succeed".into())
            })?;
    remote.settle(false).map_err(pinned_remote_error)?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "origin default branch listing did not succeed".into(),
        ));
    }
    parse_origin_default_head(&String::from_utf8_lossy(&output.stdout)).map_err(|why| {
        DaemonError::InvalidParam(format!(
            "{SETTLEMENT_DEFAULT_BRANCH_UNVERIFIED}: {why}; set origin's default branch (git ls-remote --symref origin HEAD)"
        ))
    })
}

/// The branch the shared `refs/remotes/origin/HEAD` names, `""` when it is
/// absent or not symbolic.
fn origin_default_head_target_locked(origin: &Path) -> Result<String> {
    let current = run_git_raw(
        origin,
        &["symbolic-ref", "-q", ORIGIN_DEFAULT_HEAD],
        "read origin default head",
    )?;
    Ok(String::from_utf8_lossy(&current.stdout).trim().to_string())
}

/// Delete the shared `refs/remotes/origin/HEAD` when origin advertises no
/// default branch, so no recheck reads a declaration origin does not carry.
fn clear_origin_default_head_locked(origin: &Path) -> Result<()> {
    let present = run_git_text(
        origin,
        &["for-each-ref", "--format=%(refname)", ORIGIN_DEFAULT_HEAD],
        "observe origin default head",
    )?;
    if present.lines().all(|name| name != ORIGIN_DEFAULT_HEAD) {
        return Ok(());
    }
    run_git_text(
        origin,
        &["update-ref", "--no-deref", "-d", ORIGIN_DEFAULT_HEAD],
        "clear origin default head",
    )?;
    Ok(())
}

/// Point the shared `refs/remotes/origin/HEAD` at `tracking`, so the no-fetch
/// rechecks read what the audit verified (`git remote set-head origin`).
/// Writes only on a difference.
fn record_origin_default_head_locked(origin: &Path, tracking: &str) -> Result<()> {
    if origin_default_head_target_locked(origin)? == tracking {
        return Ok(());
    }
    run_git_text(
        origin,
        &[
            "symbolic-ref",
            "-m",
            "rsi settlement: origin default branch",
            ORIGIN_DEFAULT_HEAD,
            tracking,
        ],
        "record origin default head",
    )?;
    Ok(())
}

/// Hub #6197: the default branch tip settlement reads the `[integration]`
/// declaration at, verified against `origin` itself. Every worktree of a
/// repository shares `refs/remotes/origin/HEAD` (only `HEAD` is per worktree),
/// so a sandbox could repoint it at a branch it pushed and turn a "landed"
/// proof into "pushed". This asks `origin` (`git ls-remote --symref origin
/// HEAD`), fetches that branch into its tracking ref, records it as
/// `refs/remotes/origin/HEAD` for the no-fetch rechecks, and returns the tip
/// origin named, which must now be a local commit.
///
/// `Ok(None)`: the repository has no `origin`, or origin has no default branch
/// commit; neither carries a declaration. A listing or fetch that does not
/// complete fails closed (a process error); it never falls back to the local
/// `refs/remotes/origin/HEAD`.
///
/// # Errors
/// The listing or fetch failed, origin's HEAD is not one branch, or the tip
/// origin named is not local after the fetch (it moved; rerun the audit),
/// [`SETTLEMENT_DEFAULT_BRANCH_UNVERIFIED`].
pub fn fetch_origin_default_branch_locked(origin: &Path) -> Result<Option<String>> {
    Ok(fetch_origin_default_head_locked(origin)?.map(|(_, tip)| tip))
}

/// Hub #6207: [`fetch_origin_default_branch_locked`] that also names the
/// branch: `Ok(Some((branch, tip)))`, the default branch `origin` itself
/// advertises (without `refs/heads/`) and its fetched tip. The merge queue
/// resolves its integration target through this, never through the shared
/// `refs/remotes/origin/HEAD` a sandbox worktree can repoint.
///
/// # Errors
/// As [`fetch_origin_default_branch_locked`].
pub fn fetch_origin_default_head_locked(origin: &Path) -> Result<Option<(String, String)>> {
    if !repository_has_origin_remote_locked(origin)? {
        return Ok(None);
    }
    let Some((target_ref, tip)) = list_origin_default_head_locked(origin)? else {
        clear_origin_default_head_locked(origin)?;
        return Ok(None);
    };
    fetch_origin_branch_locked(origin, &target_ref)?;
    let tracking = remote_tracking_ref_for(&target_ref)?;
    record_origin_default_head_locked(origin, &tracking)?;
    let present = run_git_raw(
        origin,
        &["cat-file", "-e", &format!("{tip}^{{commit}}")],
        "verify origin default branch tip",
    )?;
    if !present.status.success() {
        return Err(DaemonError::InvalidParam(format!(
            "{SETTLEMENT_DEFAULT_BRANCH_UNVERIFIED}: origin's {target_ref} moved past {tip} while the audit fetched it; rerun the audit"
        )));
    }
    let branch = target_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&target_ref)
        .to_string();
    Ok(Some((branch, tip)))
}

/// Whether the repository has an `origin` remote. Settlement reads no
/// `[integration]` declaration without one (hub #6197): there is no remote
/// default branch, and a local `refs/remotes/origin/HEAD` is a ref any
/// worktree could have written.
///
/// # Errors
/// The configuration could not be read.
pub fn repository_has_origin_remote(origin: &Path) -> Result<bool> {
    repository_has_origin_remote_locked(origin)
}

/// Hub #6197 (Mac #1096): a declared integration branch that `origin` carries
/// but the canonical checkout has no local branch for is created at the tip
/// this audit just fetched, under the daemon's own fetch, so settlement makes
/// progress. Create-only (`update-ref` with an empty old value): an existing
/// local branch is never moved.
fn create_missing_declared_branch_locked(origin: &Path, target_ref: &str) -> Result<()> {
    if resolve_ref_locked(origin, target_ref)?.is_some() {
        return Ok(());
    }
    let tracking = remote_tracking_ref_for(target_ref)?;
    let tip = resolve_ref_locked(origin, &tracking)?.ok_or_else(|| {
        DaemonError::Process("settlement target fetch left no tracking ref".into())
    })?;
    run_git_text(
        origin,
        &[
            "update-ref",
            "-m",
            "rsi settlement: declared integration branch from origin",
            target_ref,
            &tip,
            "",
        ],
        "create declared integration branch",
    )?;
    Ok(())
}

/// The checkout's symbolic HEAD branch (`refs/heads/<name>`). A detached HEAD
/// is refused.
fn head_branch_ref_locked(origin: &Path) -> Result<String> {
    let head = run_git_text(
        origin,
        &["symbolic-ref", "-q", "HEAD"],
        "resolve settlement head branch",
    )?;
    if head.starts_with("refs/heads/") {
        return Ok(head);
    }
    Err(DaemonError::InvalidParam(
        "settlement target is detached or not a local branch".into(),
    ))
}

/// #6174: refusal code when the integration branch a project declares
/// (`[integration] branch` of `.rsi/project.toml` on the remote default branch
/// tip) is not on `origin`, or has no local branch in the canonical checkout.
/// The message names the setting to fix.
pub const SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE: &str = "integration_branch_unavailable";

/// The project setting a declared-branch refusal names.
const DECLARED_BRANCH_SETTING: &str =
    "[integration] branch of .rsi/project.toml on the remote default branch";

fn declared_target_ref(branch: &str) -> Result<String> {
    let target_ref = format!("refs/heads/{branch}");
    // The caller already holds a parsed portable name; this only refuses a
    // value that could address something other than one branch.
    let portable = !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.contains("..")
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
        && branch
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'));
    if !portable {
        return Err(DaemonError::InvalidParam(format!(
            "{SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE}: {branch:?} is not a branch name; fix the {DECLARED_BRANCH_SETTING}"
        )));
    }
    Ok(target_ref)
}

/// Settlement authority refresh, resolved per repository (hub #4143, #6174):
///
/// * the project declares an integration branch (`declared_branch`, read by
///   the caller from `[integration]` of `.rsi/project.toml` on the remote
///   default branch tip origin itself names, see
///   [`fetch_origin_default_branch_locked`], the lander's setting): fetch that
///   branch, and create its local branch at the fetched tip when the checkout
///   has none (hub #6197; never moves an existing one). An `origin` that does
///   not advertise it refuses [`SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE`],
///   naming the setting; it never falls back to `rolling` or HEAD.
/// * `origin` advertises the queue's `refs/heads/rolling`: fetch it into
///   `refs/remotes/origin/rolling` (the queue destination always wins over HEAD).
/// * `origin` exists but has no `rolling`: fetch the symbolic HEAD branch into
///   its tracking ref (pre-#4108 behaviour). A stale `origin/rolling` tracking
///   ref left over from a dropped branch refuses instead.
/// * no `origin`: nothing to fetch; settlement compares against the local
///   declared or HEAD branch, which [`observe_settlement_target_locked`]
///   resolves.
///
/// A fetch or listing that fails, times out or leaves no resolvable tracking
/// ref is an error; the audit reports it as a typed refusal and never falls
/// back to a local branch for a repository that has an `origin`.
///
/// # Errors
/// The listing or fetch did not succeed, or its ref is unreadable.
pub fn fetch_settlement_target_locked(origin: &Path, declared_branch: Option<&str>) -> Result<()> {
    let declared = declared_branch.map(declared_target_ref).transpose()?;
    if !repository_has_origin_remote_locked(origin)? {
        if declared.is_none() {
            head_branch_ref_locked(origin)?;
        }
        return Ok(());
    }
    if let Some(target_ref) = declared {
        if !origin_advertises_branch_locked(origin, &target_ref)? {
            return Err(DaemonError::InvalidParam(format!(
                "{SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE}: origin does not advertise {target_ref}; push the branch or fix the {DECLARED_BRANCH_SETTING}"
            )));
        }
        fetch_origin_branch_locked(origin, &target_ref)?;
        return create_missing_declared_branch_locked(origin, &target_ref);
    }
    if origin_advertises_queue_branch_locked(origin)? {
        return fetch_origin_branch_locked(
            origin,
            rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF,
        );
    }
    if resolve_ref_locked(origin, &queue_tracking_ref()?)?.is_some() {
        return Err(DaemonError::Process(
            "origin no longer advertises the queue branch but a tracking ref remains".into(),
        ));
    }
    fetch_origin_branch_locked(origin, &head_branch_ref_locked(origin)?)
}

/// Settlement target authority, resolved per repository (hub #4143, #6174);
/// never the HEAD of a repository whose `origin` carries the queue branch. The
/// chosen `target_ref` is part of the observation, the audit and its evidence.
///
/// * a declared integration branch (see [`fetch_settlement_target_locked`]):
///   its local `refs/heads/<branch>` with `target_oid` the fetched
///   `refs/remotes/origin/<branch>` tip (the local tip without an `origin`).
///   A missing local branch (the audit's fetch creates it) or tracking ref
///   refuses [`SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE`];
/// * the checkout holds `refs/remotes/origin/rolling` (the queue destination):
///   the local `refs/heads/rolling` branch with `target_oid` the last fetched
///   tracking tip (the local branch may be stale on a long-lived hub);
/// * else with an `origin`: the symbolic HEAD branch, `target_oid` its fetched
///   `refs/remotes/origin/<branch>` tip;
/// * else (no `origin`): the symbolic HEAD branch, `target_oid` its local tip.
///
/// `local_target_oid` keeps the local tip for unchanged-ref postconditions.
/// Never fetches; the audit calls [`fetch_settlement_target_locked`] first and
/// apply rechecks the same tip, refusing if the chosen ref drifted.
///
/// # Errors
/// HEAD is detached, or the local branch, or its fetched tracking ref, is
/// missing.
pub fn observe_settlement_target_locked(
    origin: &Path,
    declared_branch: Option<&str>,
) -> Result<RepositoryTargetObservation> {
    observe_settlement_target_with_failure_locked(origin, declared_branch)
        .map_err(|failure| failure.error)
}

pub struct SettlementTargetFailure {
    pub attempted_ref: Option<String>,
    pub error: DaemonError,
}

pub fn observe_settlement_target_with_failure_locked(
    origin: &Path,
    declared_branch: Option<&str>,
) -> std::result::Result<RepositoryTargetObservation, SettlementTargetFailure> {
    observe_settlement_target_after_selection_locked(origin, declared_branch, || {})
}

fn observe_settlement_target_after_selection_locked(
    origin: &Path,
    declared_branch: Option<&str>,
    after_selection: impl FnOnce(),
) -> std::result::Result<RepositoryTargetObservation, SettlementTargetFailure> {
    let (target_ref, has_origin) = select_settlement_target_locked(origin, declared_branch)
        .map_err(|error| SettlementTargetFailure {
            attempted_ref: None,
            error,
        })?;
    after_selection();
    observe_selected_settlement_target_locked(origin, declared_branch, &target_ref, has_origin)
        .map_err(|error| SettlementTargetFailure {
            attempted_ref: Some(target_ref),
            error,
        })
}

fn observe_selected_settlement_target_locked(
    origin: &Path,
    declared_branch: Option<&str>,
    target_ref: &str,
    has_origin: bool,
) -> Result<RepositoryTargetObservation> {
    let declared = declared_branch.map(declared_target_ref).transpose()?;
    if let Some(target_ref) = &declared {
        if resolve_ref_locked(origin, target_ref)?.is_none() {
            return Err(DaemonError::InvalidParam(format!(
                "{SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE}: the canonical checkout has no local {target_ref}; rerun the audit, which creates it from the fetched origin branch, or fix the {DECLARED_BRANCH_SETTING}"
            )));
        }
    }
    let mut observation = observe_repository_branch_locked(origin, target_ref)?;
    if !has_origin {
        return Ok(observation);
    }
    let tracking = remote_tracking_ref_for(&observation.target_ref)?;
    observation.target_oid = resolve_ref_locked(origin, &tracking)?.ok_or_else(|| {
        if declared_branch.is_some() {
            DaemonError::InvalidParam(format!(
                "{SETTLEMENT_INTEGRATION_BRANCH_UNAVAILABLE}: no fetched {tracking}; fetch origin or fix the {DECLARED_BRANCH_SETTING}"
            ))
        } else {
            DaemonError::InvalidParam("settlement fetched target tip is unavailable".into())
        }
    })?;
    Ok(observation)
}

fn select_settlement_target_locked(
    origin: &Path,
    declared_branch: Option<&str>,
) -> Result<(String, bool)> {
    let declared = declared_branch.map(declared_target_ref).transpose()?;
    let has_origin = repository_has_origin_remote_locked(origin)?;
    let target_ref = if let Some(target_ref) = declared {
        target_ref
    } else if has_origin && resolve_ref_locked(origin, &queue_tracking_ref()?)?.is_some() {
        rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF.to_string()
    } else {
        head_branch_ref_locked(origin)?
    };
    Ok((target_ref, has_origin))
}

/// How fresh the ref a settlement audit compared source ancestry against is
/// (#2731). A stale tracking ref reads as `nonancestor` for work that has in
/// fact landed, so the audit names the ref and its age instead of leaving the
/// operator to guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementTargetFreshness {
    /// The ref ancestry was proved against: `refs/remotes/origin/<branch>` when
    /// the repository has an `origin`, else the local target branch.
    pub compared_ref: String,
    /// Seconds since the ref file (or, for a packed ref, `packed-refs`) last
    /// changed. A fetch that moves nothing does not touch it, so on a branch
    /// that moves often a large value means no fetch has seen a new tip.
    pub ref_updated_secs_ago: Option<u64>,
    /// Seconds since the compared tip commit was committed.
    pub tip_committed_secs_ago: Option<u64>,
}

/// Best-effort freshness of the settlement comparison ref. Never fetches and
/// never fails: unreadable pieces are `None`.
pub fn observe_settlement_target_freshness_locked(
    origin: &Path,
    target_ref: &str,
) -> SettlementTargetFreshness {
    let compared_ref = if repository_has_origin_remote_locked(origin).unwrap_or(false) {
        remote_tracking_ref_for(target_ref).unwrap_or_else(|_| target_ref.to_string())
    } else {
        target_ref.to_string()
    };
    let now = std::time::SystemTime::now();
    let secs_since = |time: std::time::SystemTime| {
        now.duration_since(time)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    };
    let common_dir = run_git_text(
        origin,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "locate common git dir",
    )
    .ok()
    .map(PathBuf::from);
    let ref_updated_secs_ago = common_dir.as_ref().and_then(|dir| {
        let modified = |path: PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        modified(dir.join(&compared_ref))
            .or_else(|| modified(dir.join("packed-refs")))
            .map(secs_since)
    });
    let tip_committed_secs_ago = run_git_text(
        origin,
        &["log", "-1", "--format=%ct", compared_ref.as_str(), "--"],
        "read compared tip commit time",
    )
    .ok()
    .and_then(|text| text.trim().parse::<u64>().ok())
    .map(|committed| secs_since(std::time::UNIX_EPOCH + std::time::Duration::from_secs(committed)));
    SettlementTargetFreshness {
        compared_ref,
        ref_updated_secs_ago,
        tip_committed_secs_ago,
    }
}

pub fn observe_configured_upstream_ref_locked(origin: &Path) -> Result<Option<String>> {
    let output = run_git_raw(
        origin,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            "@{upstream}",
        ],
        "observe configured upstream",
    )?;
    match output.status.code() {
        Some(0) => {
            let reference = decode_git_text(&output.stdout, "observe configured upstream")?;
            if reference.starts_with("refs/remotes/") {
                Ok(Some(reference))
            } else {
                Err(DaemonError::Process(
                    "configured upstream is not a remote-tracking ref".into(),
                ))
            }
        }
        Some(1) if output.stdout.is_empty() && output.stderr.is_empty() => Ok(None),
        _ => Err(DaemonError::Process(
            "Git configured upstream observation failed".into(),
        )),
    }
}

pub fn prove_worktree_unregistered_locked(origin: &Path, root: &Path) -> Result<bool> {
    Ok(!list_worktrees_locked(origin)?
        .into_iter()
        .any(|entry| entry.root == root))
}

pub fn observe_worktree_locked(origin: &Path, root: &Path) -> Result<WorktreeObservation> {
    observe_worktree_inner_locked(origin, root, true)
}

pub fn observe_worktree_ignoring_ignored_locked(
    origin: &Path,
    root: &Path,
) -> Result<WorktreeObservation> {
    observe_worktree_inner_locked(origin, root, false)
}

/// Only Git-ignored Python caches and authenticated daemon scratch are disposable.
/// Scratch must be the exact collapsed `!! .rsi-tmp/` root record; separately
/// reported paths beneath it remain data, even if they resemble Python caches.
/// Keep byte paths (porcelain -z is unquoted), exact directory components,
/// and all tracked/untracked data.
/// Requiring every non-stamp record to be ignored also keeps rename source
/// records from being mistaken for status records. Cache directories are accepted only when
/// Git reports the collapsed directory itself; individual files below them
/// must have a `.pyc` final component. The one untracked record accepted is the
/// daemon's exact root-level build stamp (ignored or untracked), only after
/// [`daemon_build_stamp_is_authentic`] proves the file at `root` (#2610).
/// The desktop build output in [`DESKTOP_BUILD_OUTPUT_RECORDS`] is accepted
/// only as those exact repository-relative records (#6315).
/// The project's own [`SettlementDeclaration`] (hub #6663) adds records that are
/// accepted exactly like the built-in ones and never widen anything else.
fn only_regenerable_ignored_output_with(
    root: &Path,
    status: &[u8],
    declaration: &SettlementDeclaration,
) -> bool {
    status
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .all(|record| {
            if record
                .strip_prefix(b"?? ")
                .or_else(|| record.strip_prefix(b"!! "))
                == Some(super::execution_scratch::BUILD_ENV_RECORD.as_bytes())
            {
                return daemon_build_stamp_is_authentic(root);
            }
            let Some(path) = record.strip_prefix(b"!! ") else {
                return false;
            };
            if path == b".rsi-tmp/" {
                return private_child_directory_is_authentic(root, ".rsi-tmp");
            }
            if is_desktop_build_output(root, path, declaration) {
                return true;
            }
            let scratch_path = path
                .split(|byte| *byte == b'/')
                .any(|part| part == b".rsi-tmp");
            let cache_path = path.ends_with(b".pyc")
                || path
                    .strip_suffix(b"/")
                    .and_then(|directory| directory.rsplit(|byte| *byte == b'/').next())
                    .is_some_and(|component| {
                        matches!(component, b"__pycache__" | b".pytest_cache")
                    });
            !scratch_path && cache_path
        })
}

/// Ignored desktop build output that `npm run build`, `npm test` and
/// `desktop/src-tauri/build.rs` regenerate from tracked sources (rules in
/// `desktop/.gitignore`, #6315). Exact repository-relative `!!` records only:
/// the same name anywhere else (`crates/x/dist/`), any other ignored file
/// beside them and any separately reported path beneath a listed directory
/// stay data. The directory records are Git's collapsed form, so a file below
/// one is reported on its own only when a rule re-includes it.
/// `desktop/node_modules` is listed separately: it may be a symlink to a
/// sibling sandbox's install (no trailing slash).
const DESKTOP_BUILD_OUTPUT_RECORDS: &[&[u8]] = &[
    b"desktop/dist/",
    b"desktop/PARITY.md",
    b"desktop/src/actions/index.generated.ts",
    b"desktop/src/actions/runtime.generated.ts",
    b"desktop/src-tauri/src/handlers.generated.rs",
    b"desktop/src-tauri/src/modules.generated.rs",
    // Per-platform Tauri capability schemas (tauri-utils `Target` names, #798).
    // The tracked acl-manifests, capabilities and desktop-schema files beside
    // them are never `!!` records; a change to one is ` M` and stays dirty.
    b"desktop/src-tauri/gen/schemas/linux-schema.json",
    b"desktop/src-tauri/gen/schemas/macOS-schema.json",
    b"desktop/src-tauri/gen/schemas/windows-schema.json",
    b"desktop/src-tauri/gen/schemas/android-schema.json",
    b"desktop/src-tauri/gen/schemas/iOS-schema.json",
];

/// RSI's own collapsed ignored build-output directories in this repository's
/// layouts (hub #6659; hub #6663 moved every record that belongs to another
/// project into that project's `[settlement]` declaration, see
/// [`SettlementDeclaration`]): Cargo `target/` and the iOS remote's Xcode
/// output. Exact repository-relative directory records in Git's collapsed
/// form; the same name elsewhere, a symlink form (no trailing slash) and any
/// other ignored path stay data. A directory that holds a nested Git
/// repository is retained ([`SettlementDeclaration::accepts_record`]).
const PROJECT_BUILD_OUTPUT_DIRS: &[&[u8]] = &[
    b"target/",
    b"remote/ios/build/",
    b"remote/ios/RSIRemote.xcodeproj/",
];

/// RSI's own dependency installs: accepted as a real directory (`<path>/`) or
/// a symlink to a sibling's install (`<path>`) only when `lstat` agrees with
/// the record. Other projects declare theirs in `[settlement]`.
const INSTALL_DIRECTORIES: &[&str] = &["desktop/node_modules"];

/// `path` is one ignored `!!` record. `desktop/node_modules` is accepted as a
/// real directory (`desktop/node_modules/`) or a symlink (`desktop/node_modules`),
/// each only when a no-follow `lstat` agrees with the record's form; nothing
/// here opens, reads or follows the link, and non-forced removal unlinks only
/// the link itself. `desktop/PARITY.md.<pid>.tmp` is the in-flight atomic
/// write of `desktop/scripts/parity.mjs` (`writeAtomic`, decimal pid).
/// Every accepted directory record is retained instead when the directory
/// holds a nested Git repository ([`SettlementDeclaration::accepts_record`]): Git reports
/// the collapsed `!!` record without looking inside, from any exclude source.
fn is_desktop_build_output(root: &Path, path: &[u8], declaration: &SettlementDeclaration) -> bool {
    let builtin = DESKTOP_BUILD_OUTPUT_RECORDS
        .iter()
        .chain(PROJECT_BUILD_OUTPUT_DIRS)
        .copied();
    if let Some(verdict) = declaration.accepts_record(root, path, builtin, INSTALL_DIRECTORIES) {
        return verdict;
    }
    path.strip_prefix(b"desktop/PARITY.md.")
        .and_then(|rest| rest.strip_suffix(b".tmp"))
        .is_some_and(|pid| !pid.is_empty() && pid.iter().all(u8::is_ascii_digit))
}

/// Drop the one untracked record the daemon itself creates: the root-level
/// build stamp, and only after [`daemon_build_stamp_is_authentic`] proves the
/// file. Exact byte match on the root-level path; every other record (another
/// untracked file, a modification, a nested path of the same name) stays and
/// keeps the root dirty (#3759). Returns the input unchanged when nothing is
/// dropped so the clean-state digest of other roots does not move.
fn without_daemon_untracked_stamp(root: &Path, status: Vec<u8>) -> Vec<u8> {
    let mut expected = b"?? ".to_vec();
    expected.extend_from_slice(super::execution_scratch::BUILD_ENV_RECORD.as_bytes());
    if !status
        .split(|byte| *byte == 0)
        .any(|record| record == expected)
        || !daemon_build_stamp_is_authentic(root)
    {
        return status;
    }
    let mut kept = Vec::with_capacity(status.len());
    for record in status.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
        if record != expected {
            kept.extend_from_slice(record);
            kept.push(0);
        }
    }
    kept
}

/// Largest stamp the daemon writes is a few hundred bytes of env names; refuse
/// anything bigger rather than read an arbitrary ignored file.
#[cfg(unix)]
const BUILD_STAMP_MAX_BYTES: u64 = 64 * 1024;

/// Prove `<root>/.rsi-build-env.json` is the stamp the daemon wrote: a regular
/// file (opened without following a symlink), owned by the daemon user, with
/// a single link, bounded size and the exact `{version: 1, env: {str: str}}`
/// shape. The contents are parsed in memory only; they may carry transport or
/// configuration values and are never logged or returned (#2610).
///
/// The ownership and no-follow proof needs Unix `O_NOFOLLOW`, `uid` and
/// `nlink`; see the `cfg(not(unix))` twin for the other platforms (#2615).
#[cfg(unix)]
fn daemon_build_stamp_is_authentic(root: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    let path = root.join(super::execution_scratch::BUILD_ENV_RECORD);
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&path)
    else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    // SAFETY: `geteuid` has no preconditions.
    let daemon_uid = unsafe { nix::libc::geteuid() };
    if !metadata.file_type().is_file()
        || metadata.uid() != daemon_uid
        || metadata.nlink() != 1
        || metadata.len() > BUILD_STAMP_MAX_BYTES
    {
        return false;
    }
    let mut bytes = Vec::new();
    if file
        .take(BUILD_STAMP_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > BUILD_STAMP_MAX_BYTES
    {
        return false;
    }
    let Ok(serde_json::Value::Object(record)) = serde_json::from_slice::<serde_json::Value>(&bytes)
    else {
        return false;
    };
    record.len() == 2
        && record.get("version") == Some(&serde_json::Value::from(1))
        && record
            .get("env")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|env| env.values().all(serde_json::Value::is_string))
}

/// Platforms without Unix ownership metadata cannot prove the stamp is the
/// daemon's: there is no portable no-follow open, owner or link-count check
/// here, and a path-based check would follow a substituted symlink or accept a
/// file another user planted. An unproven stamp is never normalized away, so
/// the ignored record stays in the status, the root is not clean and it is
/// retained (#2615). Never replace this with a shape-only check.
#[cfg(not(unix))]
fn daemon_build_stamp_is_authentic(_root: &Path) -> bool {
    false
}

enum WorktreeGit<'a> {
    Discover(&'a Path),
    Pinned(&'a pinned_sandbox::PinnedSandbox),
}

impl WorktreeGit<'_> {
    fn command(&self) -> Command {
        match self {
            Self::Discover(cwd) => {
                let mut command = git_command();
                command.env("GIT_OPTIONAL_LOCKS", "0").current_dir(cwd);
                command
            }
            Self::Pinned(sandbox) => sandbox.command(),
        }
    }

    fn bytes(&self, args: &[&str], label: &str) -> Result<Vec<u8>> {
        let mut command = self.command();
        command.args(args);
        let output = match self {
            Self::Discover(_) => capture_bounded(command, label)?,
            Self::Pinned(sandbox) => {
                capture_command_bounded_for(command, label, sandbox.timeout())?
            }
        };
        if !output.status.success() {
            return Err(DaemonError::Process(format!("Git {label} failed")));
        }
        Ok(output.stdout)
    }

    fn text(&self, args: &[&str], label: &str) -> Result<String> {
        decode_git_text(&self.bytes(args, label)?, label)
    }
}

fn observe_worktree_inner_locked(
    origin: &Path,
    root: &Path,
    include_ignored: bool,
) -> Result<WorktreeObservation> {
    observe_worktree_inner_at(origin, root, include_ignored, &WorktreeGit::Discover(root))
}

fn observe_worktree_inner_at(
    origin: &Path,
    root: &Path,
    include_ignored: bool,
    git: &WorktreeGit<'_>,
) -> Result<WorktreeObservation> {
    let metadata = std::fs::symlink_metadata(root).ok();
    let root_exists = metadata.is_some();
    let root_is_symlink = metadata.is_some_and(|value| value.file_type().is_symlink());
    let registered = list_worktrees_locked(origin)?
        .into_iter()
        .find(|entry| same_path(&entry.root, root));
    let (head_oid, head_ref, clean, clean_state_digest, dirty_detail) = if root_exists
        && !root_is_symlink
    {
        let head_oid = git.text(
            &["rev-parse", "--verify", "HEAD^{commit}"],
            "resolve worktree head",
        );
        // #7793: a pinned deletion-safety read never judges a tree whose HEAD it cannot resolve.
        let head_oid = match git {
            WorktreeGit::Pinned(_) => Some(head_oid?),
            WorktreeGit::Discover(_) => head_oid.ok(),
        };
        let head_ref = git
            .text(&["symbolic-ref", "-q", "HEAD"], "resolve worktree branch")
            .ok();
        let mut status_args: Vec<String> = [
            "-c".to_string(),
            "core.fsmonitor=false".to_string(),
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-z".to_string(),
            "--untracked-files=all".to_string(),
        ]
        .to_vec();
        if include_ignored {
            status_args.push("--ignored=matching".to_string());
        }
        status_args.push("--ignore-submodules=none".to_string());
        let status = git.bytes(
            &status_args.iter().map(String::as_str).collect::<Vec<_>>(),
            "inspect worktree cleanliness",
        )?;
        let status = without_daemon_untracked_stamp(root, status);
        // Git's non-force worktree removal already discards ignored output.
        // Normalize only proven daemon output and the fixed cache allowlist
        // in audit and rechecks; audit itself performs no filesystem writes.
        // Built-in records first; the project's own declaration is read (from
        // the repository's committed profile, never this worktree) only for a
        // root those records leave dirty, so a clean cohort costs no extra Git.
        let status = if include_ignored
            && (only_regenerable_ignored_output_with(
                root,
                &status,
                &SettlementDeclaration::default(),
            ) || {
                let declaration = read_committed_declaration(origin);
                !declaration.is_empty()
                    && only_regenerable_ignored_output_with(root, &status, &declaration)
            }) {
            Vec::new()
        } else {
            status
        };
        let (visibility_safe, visibility_digest) = inspect_index_visibility_with(git.command())?;
        let clean = status.is_empty() && visibility_safe;
        let dirty_detail = (!clean).then(|| {
            // Even six-byte JSON escapes fit the wire's 16 KiB diagnostic cap.
            let records: Vec<String> = status
                .split(|byte| *byte == 0)
                .filter(|record| !record.is_empty())
                .take(16)
                .map(|record| String::from_utf8_lossy(record).chars().take(128).collect())
                .collect();
            format!(
                "fresh_git_status_v1 records(first 16, each at most 128 chars)={} index_visibility_safe={visibility_safe}",
                serde_json::to_string(&records).expect("status strings serialize")
            )
        });
        let mut digest = Sha256::new();
        digest.update(b"rsi-worktree-clean-state-v2\0");
        digest.update((status.len() as u64).to_be_bytes());
        digest.update(&status);
        digest.update((visibility_digest.len() as u64).to_be_bytes());
        digest.update(visibility_digest.as_bytes());
        let clean_state_digest = format!("sha256:{}", hex::encode(digest.finalize()));
        (head_oid, head_ref, clean, clean_state_digest, dirty_detail)
    } else {
        (
            None,
            None,
            false,
            format!("sha256:{}", hex::encode(Sha256::digest(b"missing"))),
            None,
        )
    };
    Ok(WorktreeObservation {
        root_exists,
        root_is_symlink,
        registered: registered.is_some(),
        registered_head: registered.as_ref().and_then(|entry| entry.head.clone()),
        registered_branch: registered.as_ref().and_then(|entry| entry.branch.clone()),
        head_oid,
        head_ref,
        clean,
        clean_state_digest,
        dirty_detail,
    })
}

pub fn prove_registered_worktree_exact_ignoring_ignored_locked(
    origin: &Path,
    root: &Path,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(expected_branch, expected_oid)?;
    let observation = observe_worktree_ignoring_ignored_locked(origin, root)?;
    if observation.root_is_symlink
        || !observation.root_exists
        || !observation.registered
        || !observation.clean
        || observation.registered_branch.as_deref() != Some(expected_branch)
        || observation.head_ref.as_deref() != Some(expected_branch)
        || observation.registered_head.as_deref() != Some(expected_oid)
        || observation.head_oid.as_deref() != Some(expected_oid)
        || resolve_ref_locked(origin, expected_branch)?.as_deref() != Some(expected_oid)
        || !source_ref_is_registered_only_at_locked(origin, expected_branch, root, expected_oid)?
        || source_ref_has_symref_dependents_locked(origin, expected_branch)?
    {
        return Err(DaemonError::Process(
            "registered worktree identity or disposable cleanliness did not match".into(),
        ));
    }
    prove_admin_identity(origin, root, &[root])
}

/// Authenticate one exact clean registered worktree without mutating Git.
/// This is the neutral pre-intent counterpart to the quarantine move proof.
pub fn prove_registered_worktree_exact_locked(
    origin: &Path,
    root: &Path,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(expected_branch, expected_oid)?;
    let observation = observe_worktree_locked(origin, root)?;
    if observation.root_is_symlink
        || !observation.root_exists
        || !observation.registered
        || !observation.clean
        || observation.registered_branch.as_deref() != Some(expected_branch)
        || observation.head_ref.as_deref() != Some(expected_branch)
        || observation.registered_head.as_deref() != Some(expected_oid)
        || observation.head_oid.as_deref() != Some(expected_oid)
        || resolve_ref_locked(origin, expected_branch)?.as_deref() != Some(expected_oid)
        || !source_ref_is_registered_only_at_locked(origin, expected_branch, root, expected_oid)?
        || source_ref_has_symref_dependents_locked(origin, expected_branch)?
    {
        return Err(DaemonError::Process(
            "registered worktree identity or cleanliness did not match".into(),
        ));
    }
    prove_admin_identity(origin, root, &[root])
}

/// Derive the only quarantine path authorized for one journaled settlement
/// item.  The durable sandbox root, run id, and Session id are sufficient to
/// reconstruct it after a crash; no mutable configuration path participates.
pub fn derive_settlement_quarantine_path(
    original_root: &Path,
    run_id: Uuid,
    session_id: Uuid,
) -> Result<PathBuf> {
    let session_name = session_id.to_string();
    if !original_root.is_absolute()
        || original_root.file_name().and_then(|name| name.to_str()) != Some(session_name.as_str())
    {
        return Err(DaemonError::InvalidParam(
            "settlement root is not the exact absolute Session path".into(),
        ));
    }
    let base = original_root
        .parent()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root has no sandbox parent".into()))?;
    Ok(base
        .join(".settlement-quarantine")
        .join(run_id.to_string())
        .join(session_name))
}

/// Create and authenticate the deterministic private quarantine parents before
/// `git worktree move`. The destination itself must remain absent, so a
/// collision can never be adopted as the candidate being settled.
pub fn prepare_settlement_quarantine_path(
    original_root: &Path,
    run_id: Uuid,
    session_id: Uuid,
) -> Result<QuarantinePathProof> {
    let quarantine_root = derive_settlement_quarantine_path(original_root, run_id, session_id)?;
    let base = original_root.parent().expect("derived path has a parent");
    let base_metadata = prove_private_sandbox_base(base)?;
    let original_metadata = exact_directory_metadata(original_root, "settlement root")?;
    if original_metadata.dev() != base_metadata.dev() {
        return Err(DaemonError::InvalidParam(
            "settlement root is a cross-device or nested mount".into(),
        ));
    }

    let quarantine_parent = base.join(".settlement-quarantine");
    let run_parent = quarantine_parent.join(run_id.to_string());
    create_or_prove_private_directory(&quarantine_parent, base_metadata.dev())?;
    create_or_prove_private_directory(&run_parent, base_metadata.dev())?;
    require_path_absent(&quarantine_root, "settlement quarantine destination")?;

    Ok(QuarantinePathProof {
        original_root: original_root.to_path_buf(),
        quarantine_root,
        root_identity: FilesystemIdentity::from_metadata(&original_metadata),
    })
}

/// Move an exact registered worktree by the bounded Git runner. No force flag
/// or fallback filesystem deletion is permitted. The postcondition binds the
/// same directory inode and Git administrative identity at the quarantine.
pub fn move_worktree_to_quarantine_non_force_locked(
    origin: &Path,
    path_proof: &QuarantinePathProof,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(expected_branch, expected_oid)?;
    require_path_absent(
        &path_proof.quarantine_root,
        "settlement quarantine destination",
    )?;
    let before = prove_admin_identity(
        origin,
        &path_proof.original_root,
        &[path_proof.original_root.as_path()],
    )?;
    if before.root_identity != path_proof.root_identity {
        return Err(DaemonError::Process(
            "settlement root inode drifted before quarantine move".into(),
        ));
    }
    prove_single_registration(
        origin,
        &path_proof.original_root,
        expected_branch,
        expected_oid,
    )?;
    if registration_for_path(origin, &path_proof.quarantine_root)?.is_some() {
        return Err(DaemonError::Process(
            "settlement quarantine path was already registered".into(),
        ));
    }

    let original = path_proof
        .original_root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root is not UTF-8".into()))?;
    let quarantine = path_proof.quarantine_root.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine path is not UTF-8".into())
    })?;
    let output = run_git_raw(
        origin,
        &["worktree", "move", original, quarantine],
        "move worktree to settlement quarantine",
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "non-force Git worktree quarantine move refused".into(),
        ));
    }

    let after = prove_moved_worktree_exact_locked(
        origin,
        &path_proof.original_root,
        &path_proof.quarantine_root,
        expected_branch,
        expected_oid,
    )?;
    if after.root_identity != path_proof.root_identity
        || after.admin_directory != before.admin_directory
        || after.admin_id != before.admin_id
        || after.repository_identity != before.repository_identity
    {
        return Err(DaemonError::Process(
            "quarantined worktree identity changed during move".into(),
        ));
    }
    Ok(after)
}

/// #9149: move a registered linked worktree between its live and purge-quarantine paths without force, proving exact inode preservation.
pub fn move_linked_worktree_non_force_locked(origin: &Path, from: &Path, to: &Path) -> Result<()> {
    require_path_absent(to, "purge worktree destination")?;
    let before = exact_directory_metadata(from, "purge worktree source")?;
    let expected_identity = FilesystemIdentity::from_metadata(&before);
    if registration_for_path(origin, from)?.is_none() {
        return Err(DaemonError::Process(
            "purge worktree source is not registered".into(),
        ));
    }
    if registration_for_path(origin, to)?.is_some() {
        return Err(DaemonError::Process(
            "purge worktree destination is already registered".into(),
        ));
    }
    let from_text = from
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("purge worktree source is not UTF-8".into()))?;
    let to_text = to.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("purge worktree destination is not UTF-8".into())
    })?;
    let output = run_git_raw(
        origin,
        &["worktree", "move", from_text, to_text],
        "move archived sandbox worktree",
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "non-force Git archived worktree move refused".into(),
        ));
    }
    require_path_absent(from, "moved purge worktree source")?;
    let after = exact_directory_metadata(to, "moved purge worktree destination")?;
    if FilesystemIdentity::from_metadata(&after) != expected_identity {
        return Err(DaemonError::Process(
            "archived worktree identity changed during move".into(),
        ));
    }
    if registration_for_path(origin, from)?.is_some()
        || registration_for_path(origin, to)?.is_none()
    {
        return Err(DaemonError::Process(
            "archived worktree registration drifted during move".into(),
        ));
    }
    Ok(())
}

/// Authenticate the complete post-move state: the old path is absent, the
/// deterministic destination is a real directory, Git registers only that
/// destination, and both sides of the linked-worktree admin pointer agree.
pub fn prove_moved_worktree_exact_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(expected_branch, expected_oid)?;
    require_path_absent(original_root, "original settlement root")?;
    prove_existing_quarantine_shape(original_root, quarantine_root)?;
    if registration_for_path(origin, original_root)?.is_some() {
        return Err(DaemonError::Process(
            "original settlement worktree registration remained after move".into(),
        ));
    }
    prove_single_registration(origin, quarantine_root, expected_branch, expected_oid)?;
    if !source_ref_is_registered_only_at_locked(
        origin,
        expected_branch,
        quarantine_root,
        expected_oid,
    )? {
        return Err(DaemonError::Process(
            "source ref is not registered only at the settlement quarantine".into(),
        ));
    }
    prove_worktree_head(quarantine_root, expected_branch, expected_oid)?;
    prove_admin_identity(origin, quarantine_root, &[quarantine_root])
}

/// Recover only Git's narrow crash window where the directory rename completed
/// but the administrative `gitdir` pointer still names the original path.
/// Generic or ambiguous `git worktree repair` is never attempted.
pub fn repair_moved_worktree_if_exact_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(expected_branch, expected_oid)?;
    require_path_absent(original_root, "original settlement root")?;
    prove_existing_quarantine_shape(original_root, quarantine_root)?;
    prove_worktree_head(quarantine_root, expected_branch, expected_oid)?;
    let original_registration = registration_for_path(origin, original_root)?;
    let quarantine_registration = registration_for_path(origin, quarantine_root)?;
    match (&original_registration, &quarantine_registration) {
        (None, Some(entry))
            if entry.branch.as_deref() == Some(expected_branch)
                && entry.head.as_deref() == Some(expected_oid) =>
        {
            return prove_moved_worktree_exact_locked(
                origin,
                original_root,
                quarantine_root,
                expected_branch,
                expected_oid,
            );
        }
        (Some(entry), None)
            if entry.branch.as_deref() == Some(expected_branch)
                && entry.head.as_deref() == Some(expected_oid) => {}
        _ => {
            return Err(DaemonError::Process(
                "settlement move repair precondition is ambiguous".into(),
            ));
        }
    }
    let before = prove_admin_identity(origin, quarantine_root, &[original_root])?;

    let quarantine = quarantine_root.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine path is not UTF-8".into())
    })?;
    let output = run_git_raw(
        origin,
        &["worktree", "repair", quarantine],
        "repair exact settlement worktree move",
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "exact Git worktree move repair refused".into(),
        ));
    }
    let after = prove_moved_worktree_exact_locked(
        origin,
        original_root,
        quarantine_root,
        expected_branch,
        expected_oid,
    )?;
    if before.root_identity != after.root_identity
        || before.admin_directory != after.admin_directory
        || before.admin_id != after.admin_id
        || before.repository_identity != after.repository_identity
    {
        return Err(DaemonError::Process(
            "worktree identity changed during exact move repair".into(),
        ));
    }
    Ok(after)
}

/// Walk a quarantined tree without following symlinks and produce the bounded
/// pathname/metadata snapshot consumed by the process-holder proof.
/// Cross-device and mounted subtrees, special files, and multiply-linked
/// regular files with any link outside the tree are retained rather than
/// handed to Git's recursive worktree removal. A regular file whose every
/// link is inside the tree (Cargo hard-links `target/` outputs) is accepted:
/// the walk must find exactly `nlink` names for the inode, so no pathname
/// outside the tree reaches it (#1226). This is not an atomic filesystem transaction: the caller must
/// re-prove the digest immediately before removal, and the single-user threat
/// boundary still excludes an adversarial same-UID pathname racer.
pub fn prove_quarantine_tree_safe(root: &Path) -> Result<QuarantineTreeProof> {
    prove_quarantine_tree_safe_allowing_package_stores(root, &PackageStoreRoots::none())
}

/// [`prove_quarantine_tree_safe`], except that a multiply-linked regular file
/// whose in-tree names all sit under `node_modules` and one of whose other
/// names is a file in one of `package_stores` (exact device and inode) does not
/// retain the tree (#6549). Unlinking the tree's names leaves that inode's data
/// to the store. Any other outside link still retains the tree. The returned
/// proof carries the stores, so its re-proofs apply the same allowance.
pub fn prove_quarantine_tree_safe_allowing_package_stores(
    root: &Path,
    package_stores: &PackageStoreRoots,
) -> Result<QuarantineTreeProof> {
    prove_quarantine_tree_safe_observing_package_stores(
        root,
        package_stores,
        &mut StoreAllowanceStats::default(),
    )
}

/// [`prove_quarantine_tree_safe_allowing_package_stores`], also adding the
/// store allowance's path-free counts to `stats` (#6573). The counts are
/// evidence only: the verdict is the same with or without them.
pub fn prove_quarantine_tree_safe_observing_package_stores(
    root: &Path,
    package_stores: &PackageStoreRoots,
    stats: &mut StoreAllowanceStats,
) -> Result<QuarantineTreeProof> {
    #[cfg(target_os = "macos")]
    return prove_quarantine_tree_safe_observed_with(
        root,
        || reject_mounts_at_or_below_native(root),
        package_stores,
        QUARANTINE_TREE_MAX_ENTRIES,
        QUARANTINE_TREE_MAX_RELATIVE_PATH_BYTES,
        QUARANTINE_TREE_MAX_DEPTH,
        QUARANTINE_TREE_DEADLINE,
        stats,
    );
    #[cfg(not(target_os = "macos"))]
    prove_quarantine_tree_safe_observed_with(
        root,
        || reject_mounts_at_or_below(root, Path::new("/proc/self/mountinfo")),
        package_stores,
        QUARANTINE_TREE_MAX_ENTRIES,
        QUARANTINE_TREE_MAX_RELATIVE_PATH_BYTES,
        QUARANTINE_TREE_MAX_DEPTH,
        QUARANTINE_TREE_DEADLINE,
        stats,
    )
}

/// The retain message of a multiply-linked regular file with a name outside
/// the tree. Every variant below keeps it as a prefix, so a reader matching it
/// sees every hard-link retain as before (#6573).
const MULTIPLY_LINKED_RETAIN: &str =
    "settlement quarantine contains a multiply-linked regular file";

/// Retain the tree when an outside link stays unexcused, and add the store
/// allowance's counts to `stats` (#6573). Exactly the #6549 decision: without
/// the allowance or with an in-tree name outside `node_modules`, any outside
/// link retains with no store search; otherwise only identities no store file
/// has retain. The message suffix is a path-free class of why, for the purge
/// lane's kept detail; the counts are evidence only.
fn retain_unexcused_outside_links(
    package_stores: &PackageStoreRoots,
    device: u64,
    mut under_node_modules: HashSet<FilesystemIdentity>,
    outside_node_modules: u64,
    deadline: Instant,
    stats: &mut StoreAllowanceStats,
) -> Result<()> {
    let outside = under_node_modules.len() as u64 + outside_node_modules;
    if outside == 0 {
        return Ok(());
    }
    if package_stores.is_empty() {
        return Err(DaemonError::Process(MULTIPLY_LINKED_RETAIN.into()));
    }
    stats.proofs += 1;
    stats.stores_listed += package_stores.len() as u64;
    if outside_node_modules != 0 {
        stats.inodes_unexcused += outside;
        return Err(DaemonError::Process(format!(
            "{MULTIPLY_LINKED_RETAIN} with a name outside node_modules"
        )));
    }
    let walk = package_stores.excuse_store_links(device, &mut under_node_modules, deadline);
    let unexcused = under_node_modules.len() as u64;
    stats.stores_consulted += walk.stores_consulted;
    stats.inodes_excused += outside - unexcused;
    stats.inodes_unexcused += unexcused;
    if unexcused == 0 {
        return Ok(());
    }
    let why = if walk.stores_consulted == 0 {
        "and no package store was found on its device"
    } else if walk.bounded {
        "and the package store search stopped at its bound"
    } else {
        "that no package store holds"
    };
    Err(DaemonError::Process(format!(
        "{MULTIPLY_LINKED_RETAIN} {why}"
    )))
}

#[allow(clippy::too_many_arguments)]
fn prove_quarantine_tree_safe_observed_with(
    root: &Path,
    read_mounts: impl FnOnce() -> Result<Option<HashSet<u64>>>,
    package_stores: &PackageStoreRoots,
    max_entries: usize,
    max_relative_path_bytes: usize,
    max_depth: usize,
    timeout: Duration,
    stats: &mut StoreAllowanceStats,
) -> Result<QuarantineTreeProof> {
    // Filesystem calls below are blocking. The deadline bounds cooperative
    // progress between calls; the platform must separately bound a wedged
    // filesystem syscall.
    let deadline = Instant::now() + timeout;
    let metadata = exact_directory_metadata(root, "settlement quarantine root")?;
    let canonical = std::fs::canonicalize(root).map_err(|error| {
        DaemonError::Process(format!("quarantine root canonicalization failed: {error}"))
    })?;
    if canonical != root {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine root is not an exact canonical path".into(),
        ));
    }
    ensure_quarantine_tree_deadline(deadline)?;
    let ancestor_mount_devices = read_mounts()?;
    ensure_quarantine_tree_deadline(deadline)?;
    reject_extended_attributes(root)?;
    ensure_quarantine_tree_deadline(deadline)?;

    let root_identity = FilesystemIdentity::from_metadata(&metadata);
    let root_device = metadata.dev();
    let filesystem_devices = ancestor_mount_devices.map(|mut devices| {
        devices.insert(root_device);
        devices
    });
    let mut identities = HashSet::from([root_identity]);
    // Multiply-linked regular files: identity -> (nlink, names found, every
    // name found is under `node_modules`).
    let mut multiply_linked: HashMap<FilesystemIdentity, (u64, u64, bool)> = HashMap::new();
    let mut digest_entries = vec![QuarantineTreeDigestEntry::from_metadata(
        Vec::new(),
        &metadata,
    )];
    let mut stack = vec![(root.to_path_buf(), 0_usize, Vec::<u8>::new())];
    let mut entries = 1_usize;
    let mut total_bytes = metadata.len();
    let mut relative_path_bytes = 0_usize;
    while let Some((directory, depth, relative_directory)) = stack.pop() {
        ensure_quarantine_tree_deadline(deadline)?;
        if depth >= max_depth {
            return Err(DaemonError::Process(format!(
                "settlement quarantine tree depth exceeded bound: cap {max_depth} levels, reached depth {depth}"
            )));
        }
        let children = std::fs::read_dir(&directory).map_err(|error| {
            DaemonError::Process(format!(
                "settlement quarantine directory enumeration failed: {error}"
            ))
        })?;
        for child in children {
            ensure_quarantine_tree_deadline(deadline)?;
            entries = entries.checked_add(1).ok_or_else(|| {
                DaemonError::Process("settlement quarantine entry count overflowed".into())
            })?;
            if entries > max_entries {
                return Err(DaemonError::Process(format!(
                    "settlement quarantine entry count exceeded bound: cap {max_entries} entries, observed {entries} (walk stopped)"
                )));
            }
            let child = child.map_err(|error| {
                DaemonError::Process(format!(
                    "settlement quarantine directory entry failed: {error}"
                ))
            })?;
            let child_path = child.path();
            let child_name = child.file_name();
            let child_name = child_name.as_bytes();
            let mut relative_path = Vec::with_capacity(
                relative_directory
                    .len()
                    .saturating_add(usize::from(!relative_directory.is_empty()))
                    .saturating_add(child_name.len()),
            );
            relative_path.extend_from_slice(&relative_directory);
            if !relative_path.is_empty() {
                relative_path.push(b'/');
            }
            relative_path.extend_from_slice(child_name);
            relative_path_bytes = relative_path_bytes
                .checked_add(relative_path.len())
                .ok_or_else(|| {
                    DaemonError::Process(
                        "settlement quarantine relative-path bytes overflowed".into(),
                    )
                })?;
            if relative_path_bytes > max_relative_path_bytes {
                return Err(DaemonError::Process(format!(
                    "settlement quarantine relative-path bytes exceeded bound: cap {max_relative_path_bytes} bytes, observed {relative_path_bytes}"
                )));
            }
            let child_metadata = std::fs::symlink_metadata(&child_path).map_err(|error| {
                DaemonError::Process(format!(
                    "settlement quarantine entry identity failed: {error}"
                ))
            })?;
            reject_extended_attributes(&child_path)?;
            ensure_quarantine_tree_deadline(deadline)?;
            if child_metadata.dev() != root_device {
                return Err(DaemonError::Process(
                    "settlement quarantine contains a cross-device entry".into(),
                ));
            }
            let file_type = child_metadata.file_type();
            if !file_type.is_symlink() {
                total_bytes = total_bytes.saturating_add(child_metadata.len());
            }
            if !(file_type.is_dir() || file_type.is_file() || file_type.is_symlink())
                || file_type.is_block_device()
                || file_type.is_char_device()
                || file_type.is_fifo()
                || file_type.is_socket()
            {
                return Err(DaemonError::Process(
                    "settlement quarantine contains a special file".into(),
                ));
            }
            let identity = FilesystemIdentity::from_metadata(&child_metadata);
            if file_type.is_file() && child_metadata.nlink() != 1 {
                // Only a regular file may repeat, and every repeat must agree
                // on the link count; the total is checked after the walk.
                let nlink = child_metadata.nlink();
                let (expected, found, in_node_modules) =
                    multiply_linked.entry(identity).or_insert((nlink, 0, true));
                *found += 1;
                *in_node_modules &=
                    rsid_core::package_store_links::under_node_modules(&relative_path);
                if *expected != nlink || *found > nlink {
                    return Err(DaemonError::Process(
                        "settlement quarantine multiply-linked regular file changed during proof"
                            .into(),
                    ));
                }
                if *found == 1 && !identities.insert(identity) {
                    return Err(DaemonError::Process(
                        "settlement quarantine contains a repeated filesystem identity".into(),
                    ));
                }
            } else if !identities.insert(identity) {
                return Err(DaemonError::Process(
                    "settlement quarantine contains a repeated filesystem identity".into(),
                ));
            }
            digest_entries.push(QuarantineTreeDigestEntry::from_metadata(
                relative_path.clone(),
                &child_metadata,
            ));
            if file_type.is_dir() {
                stack.push((child_path, depth + 1, relative_path));
            }
        }
    }

    // A link count above the names found means a link lives outside the
    // tree: removing the tree would leave that inode reachable, so retain,
    // unless the caller allowed package stores and the inode is a store file
    // installed under `node_modules` (#6549).
    let mut under_node_modules = HashSet::new();
    let mut outside_node_modules = 0_u64;
    for (identity, (nlink, found, in_node_modules)) in &multiply_linked {
        if found == nlink {
            continue;
        }
        if !in_node_modules {
            outside_node_modules += 1;
            continue;
        }
        under_node_modules.insert(*identity);
    }
    retain_unexcused_outside_links(
        package_stores,
        root_device,
        under_node_modules,
        outside_node_modules,
        deadline,
        stats,
    )?;

    digest_entries.sort_unstable_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let mut tree_digest = Sha256::new();
    tree_digest.update(b"rsi-quarantine-tree-proof-v2\0");
    let mut legacy_tree_digest = Sha256::new();
    legacy_tree_digest.update(b"rsi-quarantine-tree-proof-v1\0");
    for entry in digest_entries {
        for hasher in [&mut tree_digest, &mut legacy_tree_digest] {
            hasher.update((entry.relative_path.len() as u64).to_be_bytes());
            hasher.update(&entry.relative_path);
        }
        legacy_tree_digest.update(entry.identity.device.to_be_bytes());
        for hasher in [&mut tree_digest, &mut legacy_tree_digest] {
            hasher.update(entry.identity.inode.to_be_bytes());
            hasher.update(entry.mode.to_be_bytes());
            hasher.update(entry.size.to_be_bytes());
            hasher.update(entry.modified_seconds.to_be_bytes());
            hasher.update(entry.modified_nanoseconds.to_be_bytes());
            hasher.update(entry.changed_seconds.to_be_bytes());
            hasher.update(entry.changed_nanoseconds.to_be_bytes());
            if let Some(links) = entry.multiple_links {
                hasher.update(b"nlink\0");
                hasher.update(links.to_be_bytes());
            }
        }
    }

    Ok(QuarantineTreeProof {
        root: root.to_path_buf(),
        root_identity,
        tree_digest: format!("sha256:{}", hex::encode(tree_digest.finalize())),
        legacy_tree_digest: format!("sha256:{}", hex::encode(legacy_tree_digest.finalize())),
        identities,
        filesystem_devices,
        package_stores: package_stores.clone(),
        total_bytes,
    })
}

fn ensure_quarantine_tree_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(DaemonError::Process(
            "settlement quarantine tree proof exceeded its deadline".into(),
        ));
    }
    Ok(())
}

pub fn reprove_quarantine_tree_unchanged(
    expected: &QuarantineTreeProof,
) -> Result<QuarantineTreeProof> {
    match observe_quarantine_tree_against(expected)? {
        (current, true) => Ok(current),
        (_, false) => Err(DaemonError::Process(
            "settlement quarantine tree changed after its safety proof".into(),
        )),
    }
}

/// Whether the tree still has the identity and digest `expected` proved. A
/// tree that is unsafe now is an error; a tree that merely differs is
/// `Ok(false)`, so a caller can retain it for a later pass.
pub fn quarantine_tree_matches(expected: &QuarantineTreeProof) -> Result<bool> {
    Ok(observe_quarantine_tree_against(expected)?.1)
}

fn observe_quarantine_tree_against(
    expected: &QuarantineTreeProof,
) -> Result<(QuarantineTreeProof, bool)> {
    let current = prove_quarantine_tree_safe_allowing_package_stores(
        expected.root(),
        &expected.package_stores,
    )?;
    let unchanged = current.root_identity == expected.root_identity
        && current.tree_digest == expected.tree_digest;
    Ok((current, unchanged))
}

fn exact_directory_metadata(path: &Path, label: &str) -> Result<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| DaemonError::Process(format!("{label} is unavailable: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(DaemonError::InvalidParam(format!(
            "{label} is not an exact directory"
        )));
    }
    Ok(metadata)
}

fn prove_private_sandbox_base(base: &Path) -> Result<std::fs::Metadata> {
    // SAFETY: `geteuid` has no preconditions and cannot mutate process state.
    prove_private_sandbox_base_for_uid(base, unsafe { nix::libc::geteuid() })
}

fn prove_private_sandbox_base_for_uid(base: &Path, expected_uid: u32) -> Result<std::fs::Metadata> {
    let metadata = exact_directory_metadata(base, "sandbox base")?;
    let canonical_base = std::fs::canonicalize(base).map_err(|error| {
        DaemonError::Process(format!("sandbox base canonicalization failed: {error}"))
    })?;
    if canonical_base != base
        || metadata.uid() != expected_uid
        || metadata.mode() & 0o7777 != QUARANTINE_DIRECTORY_MODE
    {
        return Err(DaemonError::InvalidParam(
            "sandbox base is not an exact canonical private owned directory".into(),
        ));
    }
    reject_extended_attributes(base)?;
    Ok(metadata)
}

fn create_or_prove_private_directory(path: &Path, expected_device: u64) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(QUARANTINE_DIRECTORY_MODE);
            builder.create(path).map_err(|error| {
                DaemonError::Process(format!(
                    "failed to create private settlement quarantine directory: {error}"
                ))
            })?;
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "failed to inspect settlement quarantine parent: {error}"
            )));
        }
    }
    let metadata = exact_directory_metadata(path, "settlement quarantine parent")?;
    // SAFETY: `geteuid` has no preconditions and cannot mutate process state.
    let effective_uid = unsafe { nix::libc::geteuid() };
    if metadata.uid() != effective_uid
        || metadata.dev() != expected_device
        || metadata.mode() & 0o7777 != QUARANTINE_DIRECTORY_MODE
    {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine parent is not private, owned, and same-device".into(),
        ));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        DaemonError::Process(format!(
            "settlement quarantine parent canonicalization failed: {error}"
        ))
    })?;
    if canonical != path {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine parent traverses a symlink".into(),
        ));
    }
    reject_extended_attributes(path)?;
    Ok(())
}

fn prove_existing_quarantine_shape(original_root: &Path, quarantine_root: &Path) -> Result<()> {
    if !original_root.is_absolute() || !quarantine_root.is_absolute() {
        return Err(DaemonError::InvalidParam(
            "settlement worktree paths must be absolute".into(),
        ));
    }
    let base = original_root.parent().ok_or_else(|| {
        DaemonError::InvalidParam("original settlement root has no parent".into())
    })?;
    let run_parent = quarantine_root.parent().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine has no run parent".into())
    })?;
    let quarantine_parent = run_parent.parent().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine has no private parent".into())
    })?;
    let run_name = run_parent.file_name().and_then(|value| value.to_str());
    let session_name = original_root.file_name().and_then(|value| value.to_str());
    let canonical_run = run_name
        .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|value| value.to_string() == name));
    let canonical_session = session_name
        .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|value| value.to_string() == name));
    if quarantine_parent != base.join(".settlement-quarantine")
        || quarantine_root.file_name() != original_root.file_name()
        || !canonical_run
        || !canonical_session
    {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine path is not deterministic".into(),
        ));
    }
    let base_metadata = prove_private_sandbox_base(base)?;
    create_or_prove_private_directory(quarantine_parent, base_metadata.dev())?;
    create_or_prove_private_directory(run_parent, base_metadata.dev())?;
    let quarantine_metadata = exact_directory_metadata(quarantine_root, "settlement quarantine")?;
    if quarantine_metadata.dev() != base_metadata.dev() {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine is a cross-device or nested mount".into(),
        ));
    }
    let canonical_quarantine = std::fs::canonicalize(quarantine_root).map_err(|error| {
        DaemonError::Process(format!(
            "settlement quarantine canonicalization failed: {error}"
        ))
    })?;
    if canonical_quarantine != quarantine_root {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine traverses a symlink".into(),
        ));
    }
    Ok(())
}

fn original_root_from_settlement_quarantine_path(quarantine_root: &Path) -> Result<PathBuf> {
    if !quarantine_root.is_absolute() {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine path must be absolute".into(),
        ));
    }
    let run_parent = quarantine_root.parent().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine has no run parent".into())
    })?;
    let quarantine_parent = run_parent.parent().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine has no private parent".into())
    })?;
    let base = quarantine_parent.parent().ok_or_else(|| {
        DaemonError::InvalidParam("settlement quarantine has no sandbox base".into())
    })?;
    let run_name = run_parent.file_name().and_then(|value| value.to_str());
    let session_name = quarantine_root.file_name().and_then(|value| value.to_str());
    let canonical_run = run_name
        .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|value| value.to_string() == name));
    let canonical_session = session_name
        .is_some_and(|name| Uuid::parse_str(name).is_ok_and(|value| value.to_string() == name));
    if quarantine_parent.file_name() != Some(OsStr::new(".settlement-quarantine"))
        || !canonical_run
        || !canonical_session
    {
        return Err(DaemonError::InvalidParam(
            "settlement quarantine path is not deterministic".into(),
        ));
    }
    prove_private_sandbox_base(base)?;
    Ok(base.join(session_name.expect("canonical session name was proved")))
}

fn validate_expected_worktree_identity(expected_branch: &str, expected_oid: &str) -> Result<()> {
    if !expected_branch.starts_with("refs/heads/")
        || expected_branch.len() <= "refs/heads/".len()
        || expected_branch.len() > 4096
        || expected_branch
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || !valid_object_id(expected_oid)
    {
        return Err(DaemonError::InvalidParam(
            "expected worktree branch or object identity is invalid".into(),
        ));
    }
    Ok(())
}

fn require_commit_object_locked(origin: &Path, expected_oid: &str) -> Result<()> {
    if !valid_object_id(expected_oid) {
        return Err(DaemonError::InvalidParam(
            "settlement expected object id is invalid".into(),
        ));
    }
    let object_type = run_git_text(
        origin,
        &["cat-file", "-t", expected_oid],
        "authenticate expected settlement commit object",
    )?;
    if object_type != "commit" {
        return Err(DaemonError::Process(
            "settlement expected object is not an exact commit".into(),
        ));
    }
    Ok(())
}

fn prove_worktree_head(root: &Path, expected_branch: &str, expected_oid: &str) -> Result<()> {
    let head = run_git_text(
        root,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve quarantined worktree head",
    )?;
    let branch = run_git_text(
        root,
        &["symbolic-ref", "-q", "HEAD"],
        "resolve quarantined worktree branch",
    )?;
    if head != expected_oid || branch != expected_branch {
        return Err(DaemonError::Process(
            "quarantined worktree HEAD identity drifted".into(),
        ));
    }
    Ok(())
}

fn registration_for_path(origin: &Path, root: &Path) -> Result<Option<RegisteredWorktree>> {
    let mut matches = list_worktrees_locked(origin)?
        .into_iter()
        .filter(|entry| same_path(&entry.root, root));
    let found = matches.next();
    if matches.next().is_some() {
        return Err(DaemonError::Process(
            "Git returned duplicate worktree registrations".into(),
        ));
    }
    Ok(found)
}

fn prove_single_registration(
    origin: &Path,
    root: &Path,
    expected_branch: &str,
    expected_oid: &str,
) -> Result<()> {
    let registration = registration_for_path(origin, root)?
        .ok_or_else(|| DaemonError::Process("expected worktree registration is missing".into()))?;
    if registration.branch.as_deref() != Some(expected_branch)
        || registration.head.as_deref() != Some(expected_oid)
    {
        return Err(DaemonError::Process(
            "worktree registration branch or HEAD drifted".into(),
        ));
    }
    Ok(())
}

fn prove_admin_identity(
    origin: &Path,
    root: &Path,
    allowed_admin_gitdir_roots: &[&Path],
) -> Result<WorktreeAdminIdentity> {
    let root_metadata = exact_directory_metadata(root, "linked worktree root")?;
    let git_file = root.join(".git");
    let gitdir_text = read_bounded_regular_text(&git_file, "linked worktree .git pointer")?;
    let gitdir = gitdir_text
        .strip_prefix("gitdir: ")
        .ok_or_else(|| DaemonError::Process("linked worktree .git pointer is malformed".into()))?;
    let admin_directory = PathBuf::from(gitdir);
    if !admin_directory.is_absolute() {
        return Err(DaemonError::Process(
            "linked worktree admin pointer is not absolute".into(),
        ));
    }
    let admin_directory = std::fs::canonicalize(&admin_directory).map_err(|error| {
        DaemonError::Process(format!(
            "linked worktree admin directory is unavailable: {error}"
        ))
    })?;
    let repository_identity = repository_identity_path(origin)?;
    let worktrees_directory = std::fs::canonicalize(repository_identity.join("worktrees"))
        .map_err(|error| {
            DaemonError::Process(format!(
                "repository worktree registry is unavailable: {error}"
            ))
        })?;
    if admin_directory.parent() != Some(worktrees_directory.as_path()) {
        return Err(DaemonError::Process(
            "linked worktree admin directory escaped the repository registry".into(),
        ));
    }
    let admin_id = admin_directory
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && value.len() <= 255)
        .ok_or_else(|| DaemonError::Process("linked worktree admin id is invalid".into()))?
        .to_string();
    let commondir = read_bounded_regular_text(
        &admin_directory.join("commondir"),
        "linked worktree common-dir pointer",
    )?;
    let common_target =
        std::fs::canonicalize(admin_directory.join(commondir)).map_err(|error| {
            DaemonError::Process(format!("linked worktree common-dir target failed: {error}"))
        })?;
    if common_target != repository_identity {
        return Err(DaemonError::Process(
            "linked worktree common-dir identity drifted".into(),
        ));
    }
    let admin_gitdir = PathBuf::from(read_bounded_regular_text(
        &admin_directory.join("gitdir"),
        "linked worktree reverse gitdir pointer",
    )?);
    if !admin_gitdir.is_absolute()
        || !allowed_admin_gitdir_roots
            .iter()
            .any(|allowed| admin_gitdir == allowed.join(".git"))
    {
        return Err(DaemonError::Process(
            "linked worktree reverse gitdir pointer is not an authorized path".into(),
        ));
    }
    Ok(WorktreeAdminIdentity {
        repository_identity,
        admin_directory,
        admin_id,
        root_identity: FilesystemIdentity::from_metadata(&root_metadata),
    })
}

fn read_bounded_regular_text(path: &Path, label: &str) -> Result<String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| DaemonError::Process(format!("{label} is unavailable: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.nlink() != 1 {
        return Err(DaemonError::Process(format!(
            "{label} is not an exact single-link regular file"
        )));
    }
    let mut bytes = Vec::with_capacity(WORKTREE_ADMIN_FILE_MAX_BYTES.min(4096));
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(WORKTREE_ADMIN_FILE_MAX_BYTES.saturating_add(1) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| DaemonError::Process(format!("{label} read failed: {error}")))?;
    if bytes.len() > WORKTREE_ADMIN_FILE_MAX_BYTES || bytes.contains(&0) {
        return Err(DaemonError::Process(format!(
            "{label} exceeded its byte bound or contained NUL"
        )));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| DaemonError::Process(format!("{label} is not UTF-8")))?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.is_empty() || text.contains(['\n', '\r']) {
        return Err(DaemonError::Process(format!("{label} is ambiguous")));
    }
    Ok(text.to_string())
}

fn require_path_absent(path: &Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(DaemonError::Process(format!("{label} still exists"))),
        Err(error) => Err(DaemonError::Process(format!(
            "{label} absence proof failed: {error}"
        ))),
    }
}

/// Extended attributes a settlement quarantine may carry. `SELinux` hosts
/// (Fedora, RHEL, Amazon Linux 2023) label every file with the policy-managed
/// `security.selinux` MAC attribute, so refusing it made settlement
/// impossible there (#934). Every other name still refuses the quarantine,
/// including POSIX ACLs (`system.posix_acl_*`), file capabilities
/// (`security.capability`) and `user.*` or `trusted.*` attributes.
#[cfg(all(any(test, target_os = "linux"), not(target_os = "macos")))]
const PERMITTED_QUARANTINE_XATTRS: &[&[u8]] = &[b"security.selinux"];

/// Extended attributes macOS itself stamps on a file an ordinary process
/// creates, each system-managed metadata with no payload a recursive removal
/// could lose (the file's bytes are in its data fork). Darwin has no `SELinux`,
/// so `security.selinux` is not permitted here: a file carrying it was labelled
/// by something else and refuses like any other attribute.
/// - `com.apple.provenance`: the kernel's Gatekeeper provenance mark, set on
///   every file a process creates; a fixed flag, never user data.
/// - `com.apple.quarantine`: the Gatekeeper download flag; a flag and the
///   origin string of the download, never content.
/// - `com.apple.macl`: the kernel-maintained list of apps that may open the
///   file under TCC, rewritten whenever the file is opened through a sandboxed
///   app; an access grant derived from use, not data.
/// - `com.apple.lastuseddate#PS`: Finder/Spotlight's last-opened timestamp.
/// #1373: Name-only acceptance is a data-loss policy, not an integrity proof.
#[cfg(target_os = "macos")]
const PERMITTED_QUARANTINE_XATTRS: &[&[u8]] = &[
    b"com.apple.provenance",
    b"com.apple.quarantine",
    b"com.apple.macl",
    b"com.apple.lastuseddate#PS",
];

#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_NAME: &[u8] = b"com.apple.metadata:com_apple_backup_excludeItem";
#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_VALUE: &[u8] = b"bplist00\x5f\x10\x11com.apple.backupd\x08\x00\x00\x00\x00\x00\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x1c";

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn check_quarantine_xattr_names(names: &[u8]) -> Result<()> {
    let permitted = names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .all(|name| PERMITTED_QUARANTINE_XATTRS.contains(&name));
    if permitted {
        Ok(())
    } else {
        Err(DaemonError::Process(
            "settlement quarantine contains extended attributes or ACLs".into(),
        ))
    }
}

/// Reads the xattr name list in two calls (length, then names) and requires
/// both to agree. Any change between them refuses the quarantine: a list that
/// grew fails the read (ERANGE), and a list that shrank, for example a racer
/// removing `user.test` so only `security.selinux` remains, must not pass as
/// the shorter list (#934 review).
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn quarantine_xattr_inventory(
    length: isize,
    read_names: impl FnOnce(&mut [u8]) -> isize,
) -> Result<Vec<u8>> {
    let inventory_failed = || {
        DaemonError::Process(format!(
            "settlement quarantine xattr inventory failed: {}",
            std::io::Error::last_os_error()
        ))
    };
    let length = usize::try_from(length).map_err(|_| inventory_failed())?;
    if length == 0 {
        return Ok(Vec::new());
    }
    let mut names = vec![0_u8; length];
    let read = usize::try_from(read_names(&mut names)).map_err(|_| inventory_failed())?;
    if read != length {
        return Err(DaemonError::Process(
            "settlement quarantine xattr inventory changed during the proof".into(),
        ));
    }
    Ok(names)
}

#[cfg(target_os = "linux")]
fn reject_extended_attributes(path: &Path) -> Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| DaemonError::InvalidParam("settlement quarantine path contains NUL".into()))?;
    // SAFETY: `path` is NUL terminated and a null/zero buffer asks the kernel
    // only for the no-follow xattr-list length; no caller memory is written.
    let length = unsafe { nix::libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    let names = quarantine_xattr_inventory(length, |names| {
        // SAFETY: `names` is a writable buffer of exactly `names.len()` bytes
        // and `path` is NUL terminated.
        unsafe { nix::libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) }
    })?;
    check_quarantine_xattr_names(&names)
}

#[cfg(target_os = "macos")]
fn reject_extended_attributes(path: &Path) -> Result<()> {
    unsafe extern "C" {
        fn acl_get_link_np(
            path: *const nix::libc::c_char,
            acl_type: nix::libc::c_int,
        ) -> *mut nix::libc::c_void;
        fn acl_free(object: *mut nix::libc::c_void) -> nix::libc::c_int;
    }
    /// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`.
    const ACL_TYPE_EXTENDED: nix::libc::c_int = 0x0000_0100;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| DaemonError::InvalidParam("settlement quarantine path contains NUL".into()))?;
    // SAFETY: `c_path` is NUL terminated and a null/zero buffer asks the kernel
    // only for the no-follow xattr-list length; no caller memory is written.
    let length = unsafe {
        nix::libc::listxattr(
            c_path.as_ptr(),
            std::ptr::null_mut(),
            0,
            nix::libc::XATTR_NOFOLLOW,
        )
    };
    let names = quarantine_xattr_inventory(length, |names| {
        // SAFETY: `names` is a writable buffer of exactly `names.len()` bytes
        // and `c_path` is NUL terminated.
        unsafe {
            nix::libc::listxattr(
                c_path.as_ptr(),
                names.as_mut_ptr().cast(),
                names.len(),
                nix::libc::XATTR_NOFOLLOW,
            )
        }
    })?;
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if name == BACKUP_EXCLUDE_NAME {
            let is_directory = std::fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_dir())
                .unwrap_or(false);
            let mut value = [0_u8; 62];
            // SAFETY: The C strings and writable buffer remain valid for this no-follow call.
            let size = unsafe {
                nix::libc::getxattr(
                    c_path.as_ptr(),
                    c"com.apple.metadata:com_apple_backup_excludeItem".as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    nix::libc::XATTR_NOFOLLOW,
                )
            };
            if !is_directory
                || size != BACKUP_EXCLUDE_VALUE.len() as isize
                || &value[..BACKUP_EXCLUDE_VALUE.len()] != BACKUP_EXCLUDE_VALUE
            {
                return Err(DaemonError::Process(
                    "settlement quarantine contains extended attributes or ACLs".into(),
                ));
            }
        } else {
            check_quarantine_xattr_names(name)?;
        }
    }
    // SAFETY: `c_path` is NUL terminated; the call does not follow a final symlink.
    let acl = unsafe { acl_get_link_np(c_path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = std::io::Error::last_os_error();
        // ENOENT: the entry has no extended ACL.
        return if error.raw_os_error() == Some(nix::libc::ENOENT) {
            Ok(())
        } else {
            Err(DaemonError::Process(format!(
                "settlement quarantine ACL inventory failed: {error}"
            )))
        };
    }
    // SAFETY: `acl` came from `acl_get_link_np` and is freed once.
    unsafe { acl_free(acl) };
    Err(DaemonError::Process(
        "settlement quarantine contains extended attributes or ACLs".into(),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reject_extended_attributes(_path: &Path) -> Result<()> {
    Err(DaemonError::Process(
        "settlement quarantine xattr proof is unsupported on this platform".into(),
    ))
}

/// Refuse a mount at or below `root` and return the devices of the mounts at
/// or above it (see `QuarantineTreeProof::filesystem_devices`); `None` when an
/// ancestor record's device field cannot be parsed.
#[cfg(not(target_os = "macos"))]
fn reject_mounts_at_or_below(root: &Path, mountinfo_path: &Path) -> Result<Option<HashSet<u64>>> {
    let mut mountinfo = Vec::with_capacity(64 * 1024);
    std::fs::File::open(mountinfo_path)
        .and_then(|file| {
            file.take(QUARANTINE_MOUNTINFO_MAX_BYTES.saturating_add(1) as u64)
                .read_to_end(&mut mountinfo)
        })
        .map_err(|error| {
            DaemonError::Process(format!("settlement mount inventory read failed: {error}"))
        })?;
    if mountinfo.len() > QUARANTINE_MOUNTINFO_MAX_BYTES {
        return Err(DaemonError::Process(
            "settlement mount inventory exceeded byte bound".into(),
        ));
    }
    let mut records = 0_usize;
    let mut ancestor_devices = Some(HashSet::new());
    for line in mountinfo.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        records = records.checked_add(1).ok_or_else(|| {
            DaemonError::Process("settlement mount inventory count overflowed".into())
        })?;
        if records > QUARANTINE_MOUNTINFO_MAX_RECORDS {
            return Err(DaemonError::Process(
                "settlement mount inventory count exceeded bound".into(),
            ));
        }
        let mount_field = line.split(|byte| *byte == b' ').nth(4).ok_or_else(|| {
            DaemonError::Process("settlement mount inventory record is malformed".into())
        })?;
        let mount_point = PathBuf::from(OsString::from_vec(decode_mountinfo_path(mount_field)?));
        if mount_point == root || mount_point.starts_with(root) {
            return Err(DaemonError::Process(
                "settlement quarantine contains a mount point".into(),
            ));
        }
        if root.starts_with(&mount_point) {
            let device = line
                .split(|byte| *byte == b' ')
                .nth(2)
                .and_then(parse_mountinfo_device);
            match (device, ancestor_devices.as_mut()) {
                (Some(device), Some(devices)) => {
                    devices.insert(device);
                }
                _ => ancestor_devices = None,
            }
        }
    }
    Ok(ancestor_devices)
}

/// The macOS counterpart of [`reject_mounts_at_or_below`]: the mount table
/// from `getfsstat(2)` has no `major:minor` superblock numbers, so no ancestor
/// device is returned and every mount stays a possible tree holder.
#[cfg(target_os = "macos")]
fn reject_mounts_at_or_below_native(root: &Path) -> Result<Option<HashSet<u64>>> {
    let failed = |what: &str| {
        DaemonError::Process(format!(
            "settlement mount inventory {what}: {}",
            std::io::Error::last_os_error()
        ))
    };
    // SAFETY: a null buffer asks only for the current mount count.
    let count = unsafe { nix::libc::getfsstat(std::ptr::null_mut(), 0, nix::libc::MNT_NOWAIT) };
    let count = usize::try_from(count).map_err(|_| failed("count failed"))?;
    if count > QUARANTINE_MOUNTINFO_MAX_RECORDS {
        return Err(DaemonError::Process(
            "settlement mount inventory count exceeded bound".into(),
        ));
    }
    // Room for mounts added between the two calls; a full buffer fails closed.
    let mut mounts = vec![
        // SAFETY: `statfs` is plain data; all-zero is a valid value.
        unsafe { std::mem::zeroed::<nix::libc::statfs>() };
        count + 16
    ];
    let bytes = nix::libc::c_int::try_from(std::mem::size_of_val(mounts.as_slice()))
        .map_err(|_| DaemonError::Process("settlement mount inventory is too large".into()))?;
    // SAFETY: the buffer holds `bytes` bytes of `statfs` records.
    let filled = unsafe { nix::libc::getfsstat(mounts.as_mut_ptr(), bytes, nix::libc::MNT_NOWAIT) };
    let filled = usize::try_from(filled).map_err(|_| failed("read failed"))?;
    if filled >= mounts.len() {
        return Err(DaemonError::Process(
            "settlement mount inventory changed during the read".into(),
        ));
    }
    for mount in &mounts[..filled] {
        let name = &mount.f_mntonname;
        // SAFETY: the kernel NUL-terminates the fixed-size mount-point name.
        let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
        let mount_point = Path::new(OsStr::from_bytes(name.to_bytes()));
        if mount_point == root || mount_point.starts_with(root) {
            return Err(DaemonError::Process(
                "settlement quarantine contains a mount point".into(),
            ));
        }
    }
    Ok(None)
}

/// Parse a mountinfo `major:minor` field into the `st_dev` encoding.
#[cfg(not(target_os = "macos"))]
fn parse_mountinfo_device(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let (major, minor) = text.split_once(':')?;
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    if !digits(major) || !digits(minor) {
        return None;
    }
    mountinfo_device_number(major.parse().ok()?, minor.parse().ok()?)
}

/// The `st_dev` value of a mountinfo `major:minor` pair. Mountinfo exists
/// only on Linux; elsewhere no pair converts, so every mount stays a possible
/// tree holder.
fn mountinfo_device_number(major: u64, minor: u64) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        Some(nix::libc::makedev(
            u32::try_from(major).ok()?,
            u32::try_from(minor).ok()?,
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (major, minor);
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn decode_mountinfo_path(encoded: &[u8]) -> Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0_usize;
    while index < encoded.len() {
        if encoded[index] != b'\\' {
            decoded.push(encoded[index]);
            index += 1;
            continue;
        }
        let escape = encoded.get(index + 1..index + 4).ok_or_else(|| {
            DaemonError::Process("settlement mount path has a truncated escape".into())
        })?;
        let value = match escape {
            b"040" => b' ',
            b"011" => b'\t',
            b"012" => b'\n',
            b"134" => b'\\',
            _ => {
                return Err(DaemonError::Process(
                    "settlement mount path has an unsupported escape".into(),
                ));
            }
        };
        decoded.push(value);
        index += 4;
    }
    Ok(decoded)
}

/// The private ref a manager seat with no custody (no sandbox, so no tree of
/// its own to commit in) points at its committed handoff, in the repository of
/// its working directory (#172, hub #3315/#3328). Outside `refs/heads`, so no
/// branch listing, settlement or sandbox cleanup sees it.
pub fn manager_handoff_ref(session_id: uuid::Uuid) -> String {
    format!("refs/seed/manager-handoff/{session_id}")
}

/// #185: delete the private handoff refs of the given predecessors in the
/// repository of `cwd`, each only while it still names the commit the store
/// recorded for it. Touches nothing but `refs/seed/manager-handoff/<id>` for
/// exactly those ids: one `for-each-ref` lists them, and each delete is
/// `update-ref -d <ref> <recorded commit>`, so a ref moved since it was
/// recorded (or concurrently) is kept. Returns the ids whose ref was deleted.
pub fn prune_manager_handoff_refs(
    cwd: &Path,
    recorded: &[(uuid::Uuid, String)],
) -> Result<Vec<uuid::Uuid>> {
    let listing = run_git_text(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/seed/manager-handoff/",
        ],
        "manager handoff ref listing",
    )?;
    let present: HashMap<&str, &str> = listing
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut pruned = Vec::new();
    for (session_id, commit) in recorded {
        let commit_ok = matches!(commit.len(), 40 | 64)
            && commit
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let name = manager_handoff_ref(*session_id);
        if !commit_ok || present.get(name.as_str()) != Some(&commit.as_str()) {
            continue;
        }
        match run_git_text(
            cwd,
            &["update-ref", "-d", &name, commit],
            "manager handoff ref prune",
        ) {
            Ok(_) => pruned.push(*session_id),
            Err(error) => tracing::warn!(%session_id, %error, "manager handoff ref kept"),
        }
    }
    Ok(pruned)
}

/// Whether `commit`'s tree holds exactly the handoff's regular-file blob at
/// its path (`ls-tree` with literal pathspecs, so no glob or symlink widening).
fn handoff_tree_entry_matches(
    cwd: &Path,
    commit: &str,
    handoff: &rsi_common::harness_manager_v2::ManagerCommittedHandoffV2,
) -> Result<bool> {
    let entry = run_git_bytes(
        cwd,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            commit,
            "--",
            &handoff.relative_path,
        ],
        "manager handoff tree entry",
    )?;
    let Ok(entry) = std::str::from_utf8(&entry) else {
        return Ok(false);
    };
    let expected = format!("blob {}\t{}\0", handoff.blob_oid, handoff.relative_path);
    Ok(["100644 ", "100755 "]
        .iter()
        .any(|mode| entry == format!("{mode}{expected}")))
}

/// Read an exact committed handoff without consulting or changing dirty files.
/// All Git commands use the existing contained, deadline/output-bounded runner.
///
/// The commit is anchored at `HEAD` of `cwd` (hub #3778: `HEAD` may have moved to a
/// descendant that still holds the same handoff blob). A seat with no custody also
/// passes its [`manager_handoff_ref`]: when that ref names `source_commit`, the
/// ref is the anchor instead, so the seat never commits in a shared tree.
pub fn read_manager_handoff(
    cwd: &Path,
    handoff: &rsi_common::harness_manager_v2::ManagerCommittedHandoffV2,
    handoff_ref: Option<&str>,
) -> Result<String> {
    use crate::store::harness_manager_v2::refused;
    handoff.validate().map_err(refused)?;
    let resolve = |anchor: &str| {
        run_git_text(
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{anchor}^{{commit}}"),
            ],
            "manager handoff anchor",
        )
    };
    let anchor = handoff_ref
        .filter(|name| resolve(name).is_ok_and(|commit| commit == handoff.source_commit))
        .unwrap_or("HEAD");
    // The anchor must still carry the accepted handoff: it is `source_commit`
    // itself, or (hub #3778) a descendant of it at which `relative_path` still
    // resolves to `blob_oid`. A seat that commits one more line to its log after
    // `succeed_manager` is accepted therefore still settles, while a moved or
    // changed handoff blob and any HEAD not descending from `source_commit`
    // keep refusing `manager_succession_handoff_head_changed`. The bytes handed
    // to the successor never depend on the anchor: they are read below from the
    // exact `blob_oid` of `source_commit`.
    let check_head = || -> Result<()> {
        let current = resolve(anchor)?;
        if current == handoff.source_commit {
            return Ok(());
        }
        let descends = is_ancestor_locked(cwd, &handoff.source_commit, &current)?;
        if descends && handoff_tree_entry_matches(cwd, &current, handoff)? {
            return Ok(());
        }
        Err(refused("manager_succession_handoff_head_changed"))
    };
    check_head()?;
    if !handoff_tree_entry_matches(cwd, &handoff.source_commit, handoff)? {
        return Err(refused("manager_succession_handoff_blob_changed"));
    }
    let size = run_git_text(
        cwd,
        &["cat-file", "-s", &handoff.blob_oid],
        "manager handoff size",
    )?
    .parse::<usize>()
    .map_err(|_| refused("manager_succession_handoff_blob_invalid"))?;
    const MAX_HANDOFF_BYTES: usize = 256 * 1024;
    if size == 0 || size > MAX_HANDOFF_BYTES {
        return Err(refused("manager_succession_handoff_size"));
    }
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["cat-file", "blob", &handoff.blob_oid])
        .current_dir(cwd);
    let output = capture_bounded_with_limits(
        &mut command,
        "manager handoff blob",
        None,
        ProcessLimits {
            max_stdout_bytes: MAX_HANDOFF_BYTES,
            ..ProcessLimits::default()
        },
    )?;
    if !output.status.success() || output.stdout.len() != size || output.stdout.contains(&0) {
        return Err(refused("manager_succession_handoff_blob_invalid"));
    }
    let content = String::from_utf8(output.stdout)
        .map_err(|_| refused("manager_succession_handoff_blob_invalid"))?;
    check_head()?;
    Ok(content)
}

/// Observe the exact clean/HEAD tuple used by authenticated child forks.
///
/// This deliberately bypasses repository fsmonitor configuration and routes
/// both commands through the same hardened, byte-bounded Git runner used by
/// settlement. Ignored files remain outside this fork-read cleanliness check:
/// the child starts from the captured commit and does not delete its source.
pub fn observe_clean_head_bounded(cwd: &Path) -> Result<(bool, String)> {
    Ok((
        worktree_dirty_status_bounded(cwd)?.is_empty() && inspect_index_visibility_locked(cwd)?.0,
        observe_head_bounded(cwd)?,
    ))
}

fn worktree_dirty_status_bounded(cwd: &Path) -> Result<Vec<u8>> {
    run_git_bytes(
        cwd,
        &[
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        "inspect child-fork source cleanliness",
    )
}

/// Read tracked and non-ignored untracked dirty paths without changing the
/// index or reading file contents. Rename records name both source and target.
pub fn dirty_paths_bounded(cwd: &Path) -> Result<Vec<String>> {
    use crate::store::harness_manager_v2::refused;
    let status = worktree_dirty_status_bounded(cwd)?;
    let mut paths = std::collections::BTreeSet::new();
    let mut entries = status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            return Err(refused("sandbox_dirty_status_invalid"));
        }
        paths.insert(String::from_utf8_lossy(&entry[3..]).into_owned());
        if entry[..2].iter().any(|byte| matches!(byte, b'R' | b'C')) {
            let original = entries
                .next()
                .ok_or_else(|| refused("sandbox_dirty_status_invalid"))?;
            paths.insert(String::from_utf8_lossy(original).into_owned());
        }
    }
    // Index flags can hide tracked edits from status. Treat those paths as
    // unsafe even when their bytes happen to match; never clear source flags.
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.fsmonitor=false", "ls-files", "-v", "-z"])
        .current_dir(cwd);
    let root = cwd.to_path_buf();
    run_bounded_records(
        command,
        None,
        b'\0',
        true,
        "inspect continuation index visibility",
        &mut |record| {
            if record.len() < 4 || record[1] != b' ' || record.last() != Some(&b'\0') {
                return Err(refused("sandbox_dirty_status_invalid"));
            }
            if index_tag_hides_edit(record[0], Some(&root), &record[2..record.len() - 1]) {
                paths.insert(String::from_utf8_lossy(&record[2..record.len() - 1]).into_owned());
            }
            Ok(())
        },
    )?;
    Ok(paths.into_iter().collect())
}

/// #3181: the requested `paths` (files or directories, relative to `cwd`) that are
/// not committed and clean at HEAD, sorted: a path with no tracked file under it,
/// and every path Git reports modified, staged, deleted or untracked beneath one.
/// Empty means every requested path is tracked and unmodified. Same hardened,
/// byte-bounded Git runner as [`observe_clean_head_bounded`]; pathspecs are literal.
pub fn paths_not_committed_clean_bounded(cwd: &Path, paths: &[&str]) -> Result<Vec<String>> {
    let mut bad = std::collections::BTreeSet::new();
    let mut status_args = vec![
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "--",
    ];
    status_args.extend_from_slice(paths);
    let status = run_git_bytes(cwd, &status_args, "inspect run input cleanliness")?;
    for entry in status.split(|byte| *byte == 0) {
        // `XY <path>`; the second path of a rename is its own, shorter record.
        if entry.len() > 3 {
            bad.insert(String::from_utf8_lossy(&entry[3..]).into_owned());
        }
    }
    let mut tracked_args = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
    tracked_args.extend_from_slice(paths);
    let tracked = run_git_bytes(cwd, &tracked_args, "list run input files")?;
    let tracked: Vec<String> = tracked
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect();
    for path in paths {
        let directory = format!("{}/", path.trim_end_matches('/'));
        if !tracked
            .iter()
            .any(|file| file == path || file.starts_with(&directory))
        {
            bad.insert((*path).to_string());
        }
    }
    Ok(bad.into_iter().collect())
}

/// Logical archive may retain a live worktree only when tracked files are clean
/// and Git has no unfinished operation. The bounded runner disables optional
/// locks and fsmonitor; this observation never cleans or moves the worktree.
pub fn observe_tracked_clean_idle(cwd: &Path) -> Result<bool> {
    let top_level = run_git_text(
        cwd,
        &["rev-parse", "--show-toplevel"],
        "inspect archive worktree root",
    )?;
    if std::fs::canonicalize(cwd)? != std::fs::canonicalize(top_level)? {
        return Ok(false);
    }
    let git_dir = run_git_text(
        cwd,
        &["rev-parse", "--absolute-git-dir"],
        "inspect archive worktree Git directory",
    )?;
    let git_dir = Path::new(&git_dir);
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ] {
        if git_dir.join(marker).try_exists()? {
            return Ok(false);
        }
    }
    let status = run_git_bytes(
        cwd,
        &[
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
        ],
        "inspect archive tracked worktree status",
    )?;
    Ok(status.is_empty())
}

/// What the bounded branch restoration did (#2539, #2541, #2556, #2557).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchRestoreOutcome {
    /// `git switch` succeeded.
    Switched,
    /// Git refused (for example a path it would overwrite); nothing was lost.
    Refused(String),
    /// Git was killed (deadline) or died mid-switch and left an `index.lock`
    /// behind. `tree` says what the daemon found after cleaning up (#2557).
    Interrupted { error: String, tree: TreeAfterKill },
}

/// The state of the worktree after a switch that did not complete (#2557).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeAfterKill {
    /// Git left no `index.lock`; the worktree status matches the pre-switch one.
    Untouched,
    /// The `index.lock` our git left was removed and the touched tracked paths
    /// were put back; the worktree status matches the pre-switch one.
    Recovered,
    /// The worktree may be partially switched; `String` says what is left.
    MaybePartial(String),
}

/// Bound for each recovery command after a killed switch.
const RESTORE_RECOVERY_TIMEOUT: Duration = Duration::from_secs(20);

fn restore_git_command(cwd: &Path) -> Command {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .current_dir(cwd);
    command
}

fn run_restore_git(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    label: &str,
    timeout: Duration,
) -> Result<std::process::Output> {
    let mut command = restore_git_command(cwd);
    command.args(args);
    capture_bounded_with_limits(
        &mut command,
        label,
        input,
        ProcessLimits {
            execution_timeout: timeout,
            ..ProcessLimits::default()
        },
    )
}

fn worktree_status_snapshot(cwd: &Path) -> Option<Vec<u8>> {
    let output = run_restore_git(
        cwd,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        None,
        "snapshot worktree status",
        RESTORE_RECOVERY_TIMEOUT,
    )
    .ok()?;
    output.status.success().then_some(output.stdout)
}

/// One record of `git diff-tree -r -z --raw --no-renames`.
struct TreeChange<'a> {
    old_mode: String,
    new_mode: String,
    path: &'a [u8],
}

impl TreeChange<'_> {
    fn is_gitlink(&self) -> bool {
        self.old_mode == "160000" || self.new_mode == "160000"
    }
}

fn parse_raw_tree_changes(raw: &[u8]) -> Vec<TreeChange<'_>> {
    let mut fields = raw
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut changes = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        // ":<old mode> <new mode> <old sha> <new sha> <status>"
        let meta = String::from_utf8_lossy(meta);
        let mut parts = meta.trim_start_matches(':').split(' ');
        changes.push(TreeChange {
            old_mode: parts.next().unwrap_or("").to_owned(),
            new_mode: parts.next().unwrap_or("").to_owned(),
            path,
        });
    }
    changes
}

/// Switch the worktree at `cwd` to the existing local `branch` without ever
/// discarding local work, through the bounded Git runner.
///
/// `--no-overwrite-ignore` makes Git refuse a switch that would overwrite an
/// ignored file (its default overwrites it silently; untracked files are
/// always refused), so ignored and untracked paths are both protected and a
/// collision is a `Refused` result (#2539). `--no-recurse-submodules` overrides
/// a configured `submodule.recurse`, which would otherwise recurse through
/// `read-tree`, where `--no-overwrite-ignore` does not apply (#2556).
/// `--no-guess` keeps Git from creating the branch from a remote one when the
/// local branch is missing (#2556). fsmonitor and hooks are disabled for this
/// daemon operation. The runner drains both pipes and kills the whole process
/// group when `timeout` passes, so a stalled smudge/process filter becomes an
/// `Interrupted` result with no child left running (#2541). A killed Git cannot
/// run its lockfile cleanup and has already begun rewriting files, so the
/// daemon removes the `index.lock` it left (the lock was absent before) and puts
/// the touched tracked paths back from the unchanged HEAD (#2557).
pub fn restore_branch_bounded(
    cwd: &Path,
    branch: &str,
    timeout: Duration,
) -> Result<BranchRestoreOutcome> {
    let git_dir = PathBuf::from(run_git_text(
        cwd,
        &["rev-parse", "--absolute-git-dir"],
        "inspect restore Git directory",
    )?);
    let lock = git_dir.join("index.lock");
    if lock.try_exists()? {
        // Not ours: someone holds the index. Git would refuse; do not race it.
        return Ok(BranchRestoreOutcome::Refused(format!(
            "{} exists; another Git operation holds the index",
            lock.display()
        )));
    }
    // A moved submodule pointer would leave the submodule worktree behind the
    // superproject (it is never recursed into, #2556) and a later `commit -a`
    // would commit the stale pointer: leave that switch to the agent.
    let target = format!("refs/heads/{branch}");
    if let Ok(output) = run_restore_git(
        cwd,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "HEAD",
            &target,
        ],
        None,
        "compare submodule pointers",
        RESTORE_RECOVERY_TIMEOUT,
    ) && output.status.success()
        && let Some(moved) = parse_raw_tree_changes(&output.stdout)
            .iter()
            .find(|change| change.is_gitlink())
    {
        return Ok(BranchRestoreOutcome::Refused(format!(
            "submodule `{}` differs between the two branches and the daemon never updates \
             submodules",
            String::from_utf8_lossy(moved.path)
        )));
    }
    let before = worktree_status_snapshot(cwd);
    let mut command = restore_git_command(cwd);
    command.args([
        "switch",
        "--quiet",
        "--no-overwrite-ignore",
        "--no-recurse-submodules",
        "--no-guess",
        branch,
    ]);
    let result = capture_bounded_with_limits(
        &mut command,
        "restore sandbox branch",
        None,
        ProcessLimits {
            execution_timeout: timeout,
            ..ProcessLimits::default()
        },
    );
    let (error, refused) = match result {
        Ok(output) if output.status.success() => return Ok(BranchRestoreOutcome::Switched),
        Ok(output) => (
            None,
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ),
        Err(error) => (Some(error.to_string()), String::new()),
    };
    let lock_left = lock.try_exists().unwrap_or(true);
    if error.is_none() && !lock_left {
        // A clean refusal: Git removed its own lock and wrote nothing.
        return Ok(BranchRestoreOutcome::Refused(refused));
    }
    let error = error.unwrap_or(refused);
    let tree = if lock_left {
        recover_after_killed_switch(cwd, &lock, branch, before.as_deref())
    } else if before.is_some() && worktree_status_snapshot(cwd) == before {
        TreeAfterKill::Untouched
    } else {
        TreeAfterKill::MaybePartial(
            "its status could not be compared with the pre-switch one".into(),
        )
    };
    Ok(BranchRestoreOutcome::Interrupted { error, tree })
}

/// The group is dead (the runner confirmed it) and the lock was absent before
/// the switch, so the lock is ours. Index := HEAD (the pre-switch index, since
/// the worktree was tracked-clean), delete the files the target tree added,
/// and check out the other touched paths again from the index.
fn recover_after_killed_switch(
    cwd: &Path,
    lock: &Path,
    branch: &str,
    before: Option<&[u8]>,
) -> TreeAfterKill {
    let partial = |why: String| TreeAfterKill::MaybePartial(why);
    if let Err(error) = std::fs::remove_file(lock) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return partial(format!("{} could not be removed: {error}", lock.display()));
        }
    }
    let step = |args: &[&str], input: Option<&[u8]>, label: &str| {
        run_restore_git(cwd, args, input, label, RESTORE_RECOVERY_TIMEOUT)
            .map_err(|error| format!("{label}: {error}"))
            .and_then(|output| {
                if output.status.success() {
                    Ok(output.stdout)
                } else {
                    Err(format!(
                        "{label}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ))
                }
            })
    };
    let target = format!("refs/heads/{branch}");
    let touched = match step(
        &[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "HEAD",
            &target,
        ],
        None,
        "list paths the killed switch may have touched",
    ) {
        Ok(bytes) => bytes,
        Err(why) => return partial(why),
    };
    if let Err(why) = step(&["read-tree", "HEAD"], None, "reset the index to HEAD") {
        return partial(why);
    }
    let mut checkout = Vec::new();
    for change in parse_raw_tree_changes(&touched) {
        if change.is_gitlink() {
            continue; // submodules are never recursed into
        }
        let path = change.path;
        let Ok(relative) = std::str::from_utf8(path) else {
            return partial("a touched path is not UTF-8".into());
        };
        if Path::new(relative)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return partial(format!("unsafe touched path {relative:?}"));
        }
        if change.old_mode == "000000" {
            // Absent from HEAD: the switch wrote it (Git verified nothing
            // untracked or ignored was there), so it goes.
            match std::fs::remove_file(cwd.join(relative)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return partial(format!("{relative} could not be removed: {error}")),
            }
        } else {
            checkout.extend_from_slice(path);
            checkout.push(0);
        }
    }
    if !checkout.is_empty() {
        if let Err(why) = step(
            &["checkout-index", "--force", "--quiet", "-z", "--stdin"],
            Some(&checkout),
            "put touched tracked paths back from the index",
        ) {
            return partial(why);
        }
    }
    match before {
        Some(before) if worktree_status_snapshot(cwd).as_deref() == Some(before) => {
            TreeAfterKill::Recovered
        }
        Some(_) => partial("its status still differs from the pre-switch one".into()),
        None => partial("the pre-switch status was not captured".into()),
    }
}

/// Read HEAD through the bounded Git runner without inspecting dirty files.
pub fn observe_head_bounded(cwd: &Path) -> Result<String> {
    let head = run_git_text(
        cwd,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve child-fork source revision",
    )?;
    if !valid_object_id(&head) {
        return Err(DaemonError::Process(
            "Git child-fork source revision was not a canonical object id".into(),
        ));
    }
    Ok(head)
}

/// The full symbolic ref (`refs/heads/..`) HEAD is attached to, through the
/// bounded Git runner. `None` for a detached HEAD (#1144).
pub fn observe_head_branch_bounded(cwd: &Path) -> Result<Option<String>> {
    let output = run_git_raw(
        cwd,
        &["symbolic-ref", "-q", "HEAD"],
        "resolve child-fork source branch",
    )?;
    match output.status.code() {
        Some(0) => decode_git_text(&output.stdout, "resolve child-fork source branch").map(Some),
        Some(1) => Ok(None),
        _ => Err(DaemonError::Process(
            "Git child-fork source branch lookup failed".into(),
        )),
    }
}

/// The only branch whose published tip can vouch for a moved fork source.
const PUBLISHED_FAST_FORWARD_BRANCH: &str = "refs/heads/rolling";

/// One bracketed observation that HEAD is attached to `branch` and resolves to
/// `head`: the symbolic ref is read before and after the commit, and all three
/// must agree. A branch switch between the reads cannot pass (#1144).
fn head_attached_to_at(origin: &Path, branch: &str, head: &str) -> bool {
    let read_branch = || observe_head_branch_bounded(origin).ok().flatten();
    let before = read_branch();
    let commit = observe_head_bounded(origin).ok();
    let after = read_branch();
    before.as_deref() == Some(branch) && after == before && commit.as_deref() == Some(head)
}

/// Explicit publication proof: fetch origin's `rolling` into a private ref and
/// return the fetched tip. A fetch that fails, times out or writes nothing
/// resolvable is an error; there is no fallback to a local or remote-tracking
/// value (#1144). Hub #6277: the fetch and its private ref live in a
/// daemon-private git directory ([`pinned_remote_locked`]) over the
/// repository's object store, so the repository gets no ref to clean up and
/// no sandbox-written transport key reaches the fetch.
fn fetch_published_rolling_tip(origin: &Path) -> Result<String> {
    let private_ref = format!("refs/seed/ff-source/{}", Uuid::new_v4());
    let refspec = format!("+{PUBLISHED_FAST_FORWARD_BRANCH}:{private_ref}");
    // Hub #6208: a proof read from a URL the daemon did not pin proves nothing.
    let remote = pinned_remote_locked(origin, "published fast-forward fetch")?;
    let mut fetch = git_command();
    fetch.args([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--no-auto-gc",
        "--refmap=",
        "origin",
        refspec.as_str(),
    ]);
    remote.aim(&mut fetch);
    let limits = ProcessLimits {
        execution_timeout: ROLLING_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    let fetched = capture_bounded_with_limits(
        &mut fetch,
        "fetch published fast-forward proof",
        None,
        limits,
    );
    if !matches!(&fetched, Ok(output) if output.status.success()) {
        return Err(DaemonError::Process(
            "published fast-forward fetch did not succeed".into(),
        ));
    }
    let mut resolve = git_command();
    resolve.args([
        "rev-parse",
        "--verify",
        &format!("{private_ref}^{{commit}}"),
    ]);
    remote.aim(&mut resolve);
    let resolved = capture_bounded_with_limits(
        &mut resolve,
        "resolve published fast-forward proof",
        None,
        limits,
    )?;
    if !resolved.status.success() {
        return Err(DaemonError::Process(
            "Git resolve published fast-forward proof failed".into(),
        ));
    }
    let tip = decode_git_text(&resolved.stdout, "resolve published fast-forward proof");
    remote.settle(false).map_err(pinned_remote_error)?;
    let tip = tip?;
    if !valid_object_id(&tip) {
        return Err(DaemonError::Process(
            "published fast-forward proof was not a canonical object id".into(),
        ));
    }
    Ok(tip)
}

/// #1144: whether a manager-launch source whose clean `head` differs from the
/// commit `pinned` at prepare time is a *verified published fast-forward*: the
/// operator's `git pull` of `origin/rolling`. Every condition fails closed:
///
/// 1. the source recorded `frozen_branch` at prepare time and it is
///    `refs/heads/rolling`, and HEAD is attached to that same ref at `head`
///    (a detached HEAD or a switched branch never qualifies);
/// 2. `pinned` is an ancestor of `head` (a rewrite never qualifies);
/// 3. a fetch of origin's `rolling` explicitly succeeded and `head` is an
///    ancestor of the fetched tip, so the moved commit is published (another
///    writer's unpushed commit, an unreachable remote or a failed fetch never
///    qualifies);
/// 4. after the fetch, HEAD is still attached to the same ref at the same
///    commit (a branch switch or ref move during the proof refuses).
///
/// The caller still forks from `pinned`; this only decides whether the move
/// is acceptable.
pub(crate) fn is_verified_published_fast_forward(
    origin: &Path,
    frozen_branch: Option<&str>,
    pinned: &str,
    head: &str,
) -> bool {
    is_verified_published_fast_forward_with(origin, frozen_branch, pinned, head, &mut || {})
}

/// [`is_verified_published_fast_forward`] with a hook run between the fetch and
/// the re-observation, so a test can move the source during the proof.
fn is_verified_published_fast_forward_with(
    origin: &Path,
    frozen_branch: Option<&str>,
    pinned: &str,
    head: &str,
    after_fetch: &mut dyn FnMut(),
) -> bool {
    let Some(branch) = frozen_branch else {
        return false;
    };
    if branch != PUBLISHED_FAST_FORWARD_BRANCH || !head_attached_to_at(origin, branch, head) {
        return false;
    }
    if require_commit_object_bounded(origin, pinned).is_err()
        || !is_ancestor_locked(origin, pinned, head).unwrap_or(false)
    {
        return false;
    }
    let Ok(tip) = fetch_published_rolling_tip(origin) else {
        return false;
    };
    if !is_ancestor_locked(origin, head, &tip).unwrap_or(false) {
        return false;
    }
    after_fetch();
    head_attached_to_at(origin, branch, head)
}

/// Output cap for one review-seal Git command (the #599 S1 admission bound).
const REVIEW_SEAL_GIT_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
/// Deadline for one review-seal Git command (the #599 S1 admission bound).
const REVIEW_SEAL_GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Run one review-seal Git read with the #599 S1 evidence hardening: canonical
/// objects only (no replace objects or grafts), no system/global config, no
/// hooks or fsmonitor, and no inherited repository-redirecting environment.
fn run_review_seal_git(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut command = git_command();
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    let limits = ProcessLimits {
        max_stdout_bytes: REVIEW_SEAL_GIT_OUTPUT_BYTES,
        execution_timeout: REVIEW_SEAL_GIT_TIMEOUT,
        ..ProcessLimits::default()
    };
    capture_bounded_with_limits(&mut command, "inspect review seal", None, limits)
        .map_err(|_| DaemonError::InvalidParam("manager_v2_git_failed".into()))
}

/// A successful review-seal Git read; any other exit is a Git failure, never a
/// source change.
fn read_review_seal_git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = run_review_seal_git(root, args)?;
    if !output.status.success() {
        return Err(DaemonError::InvalidParam("manager_v2_git_failed".into()));
    }
    Ok(output.stdout)
}

// #8687: the Issue-review authorship proof reads through the same bounded, transport-free Git.
pub fn review_git_read_bounded(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    read_review_seal_git(root, args)
}

/// The commit-bound DB review seal (#599). Both initial admission and
/// infrastructure relaunch require the exact sealed commit to be an ancestor
/// of the holder's HEAD. Later commits cannot change the reviewed object.
/// A Git failure that proves nothing about ancestry is `manager_v2_git_failed`.
pub fn review_sealed_source_holds_bounded(root: &Path, commit: &str, head: &str) -> Result<()> {
    let changed = || DaemonError::InvalidParam("manager_review_source_changed".into());
    let resolved = read_review_seal_git(
        root,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok());
    if commit.len() != 40
        || !valid_object_id(commit)
        || resolved.as_deref().map(str::trim) != Some(commit)
    {
        return Err(changed());
    }
    let ancestor = run_review_seal_git(root, &["merge-base", "--is-ancestor", commit, head])?;
    match ancestor.status.code() {
        Some(0) => {}
        Some(1) => return Err(changed()),
        _ => return Err(DaemonError::InvalidParam("manager_v2_git_failed".into())),
    }
    Ok(())
}

/// An exact-source review may use the canonical repository after reclamation.
/// Prove the recorded repository identity and local ref reachability, without
/// fetching objects or using the canonical checkout's mutable HEAD as source.
pub fn review_repository_source_holds_bounded(
    root: &Path,
    repository_identity: &str,
    base: &str,
    commit: &str,
) -> Result<()> {
    let changed = || DaemonError::InvalidParam("manager_v2_custody_repository_changed".into());
    if std::fs::canonicalize(root).map_err(|_| changed())? != root {
        return Err(changed());
    }
    let common = read_review_seal_git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = String::from_utf8(common).map_err(|_| changed())?;
    let expected = repository_identity
        .strip_prefix("git-common-dir:")
        .unwrap_or(repository_identity);
    if std::fs::canonicalize(common.trim()).map_err(|_| changed())? != Path::new(expected) {
        return Err(changed());
    }
    if !valid_object_id(commit)
        || read_review_seal_git(root, &["cat-file", "-t", commit])? != b"commit\n"
    {
        return Err(DaemonError::InvalidParam(
            "manager_review_source_changed".into(),
        ));
    }
    let refs = read_review_seal_git(
        root,
        &[
            "for-each-ref",
            &format!("--contains={commit}"),
            "--format=%(refname)",
        ],
    )?;
    if refs.is_empty() {
        return Err(DaemonError::InvalidParam(
            "manager_review_source_changed".into(),
        ));
    }
    let ancestor = run_review_seal_git(root, &["merge-base", "--is-ancestor", commit, base])?;
    match ancestor.status.code() {
        Some(1) => Ok(()),
        Some(0) => Err(DaemonError::InvalidParam(
            "manager_review_source_not_authored".into(),
        )),
        _ => Err(DaemonError::InvalidParam("manager_v2_git_failed".into())),
    }
}

/// #9116: the pin a producing attempt recorded still reaches `commit` in the execution's repository.
pub(crate) fn review_execution_pin_holds_bounded(
    repository: &Path,
    pin_ref: &str,
    commit: &str,
) -> Result<()> {
    (execution_pin_ref(pin_ref)
        && review_sealed_source_holds_bounded(repository, commit, pin_ref).is_ok())
    .then_some(())
    .ok_or_else(|| DaemonError::InvalidParam("manager_review_source_changed".into()))
}

/// #9116: only a name in `refs/seed/topology/`, never one Git reads as an option or revision.
fn execution_pin_ref(name: &str) -> bool {
    name.starts_with("refs/seed/topology/")
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./%".contains(&byte))
}

/// Authenticate the custody root before a DB review relaunch inspects its seal.
pub fn review_source_custody_holds_bounded(
    root: &Path,
    branch: &str,
    repository_identity: &str,
) -> Result<()> {
    let unavailable = || DaemonError::InvalidParam("manager_review_infra_relaunch_refused".into());
    if std::fs::canonicalize(root).map_err(|_| unavailable())? != root {
        return Err(unavailable());
    }
    let actual_branch = read_review_seal_git(root, &["symbolic-ref", "--short", "HEAD"])
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(unavailable)?;
    if actual_branch.trim() != branch {
        return Err(unavailable());
    }
    let common = read_review_seal_git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok())
    .ok_or_else(unavailable)?;
    let actual = std::fs::canonicalize(common.trim()).map_err(|_| unavailable())?;
    let expected = repository_identity
        .strip_prefix("git-common-dir:")
        .unwrap_or(repository_identity);
    if actual != Path::new(expected) {
        return Err(unavailable());
    }
    Ok(())
}

/// Authenticate that an exact historical review source is still a commit in
/// the already-authorized repository object store. This does not move a ref or
/// inspect the caller's current HEAD.
pub(crate) fn require_commit_object_bounded(cwd: &Path, expected_oid: &str) -> Result<()> {
    require_commit_object_locked(cwd, expected_oid)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectRefObservation {
    Missing,
    Commit(String),
    Symbolic,
    NonCommit,
}

pub fn observe_direct_ref_locked(origin: &Path, reference: &str) -> Result<DirectRefObservation> {
    if probe_symbolic_ref_locked(origin, reference, "pre-probe raw direct ref")? {
        return Ok(DirectRefObservation::Symbolic);
    }
    let output = run_git_raw(
        origin,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(symref)%00%(objecttype)",
            reference,
        ],
        "observe raw direct ref",
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "Git raw direct-ref observation failed".into(),
        ));
    }
    let listed = std::str::from_utf8(&output.stdout)
        .map_err(|_| DaemonError::Process("Git raw ref observation was not UTF-8".into()))?;
    // #7792: for-each-ref also lists refs below `reference/`; only the exact name answers.
    let mut exact = listed
        .lines()
        .filter_map(|line| line.strip_prefix(reference)?.strip_prefix('\0'));
    let raw = match (exact.next(), exact.next()) {
        (None, _) => "",
        (Some(raw), None) => raw.trim_end_matches('\r'),
        (Some(_), Some(_)) => {
            return Err(DaemonError::Process(
                "Git raw direct-ref observation listed the ref twice".into(),
            ));
        }
    };
    if raw.is_empty() {
        #[cfg(any(test, feature = "test-seam"))]
        run_direct_ref_empty_lookup_test_hook();
        if probe_symbolic_ref_locked(origin, reference, "post-probe empty direct ref")? {
            return Ok(DirectRefObservation::Symbolic);
        }
        return Ok(DirectRefObservation::Missing);
    }
    let fields = raw.split('\0').collect::<Vec<_>>();
    if fields.len() != 3 {
        return Err(DaemonError::Process(
            "Git raw direct-ref observation was ambiguous".into(),
        ));
    }
    if !fields[1].is_empty() {
        return Ok(DirectRefObservation::Symbolic);
    }
    if fields[2] != "commit" {
        return Ok(DirectRefObservation::NonCommit);
    }
    if !valid_object_id(fields[0]) {
        return Err(DaemonError::Process(
            "Git raw direct-ref observation returned an invalid OID".into(),
        ));
    }
    Ok(DirectRefObservation::Commit(fields[0].to_string()))
}

fn probe_symbolic_ref_locked(origin: &Path, reference: &str, label: &str) -> Result<bool> {
    let output = run_git_raw(
        origin,
        &["symbolic-ref", "-q", "--no-recurse", reference],
        label,
    )?;
    match output.status.code() {
        Some(0) => {
            let target = decode_git_text(&output.stdout, label)?;
            if target.is_empty() {
                return Err(DaemonError::Process(format!(
                    "Git {label} returned an empty symbolic-ref target"
                )));
            }
            Ok(true)
        }
        Some(1) if output.stdout.is_empty() => Ok(false),
        _ => Err(DaemonError::Process(format!("Git {label} failed"))),
    }
}

pub fn source_ref_has_symref_dependents_locked(origin: &Path, source_ref: &str) -> Result<bool> {
    validate_transaction_ref(source_ref, "source worktree")?;
    let mut dependent = false;
    stream_git_lines(
        origin,
        &["for-each-ref", "--format=%(symref)"],
        "inspect symbolic ref dependencies",
        |line| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line == source_ref.as_bytes() {
                dependent = true;
            }
            Ok(())
        },
    )?;
    if dependent {
        return Ok(true);
    }
    // for-each-ref omits dangling symrefs. After deleting the source, inspect
    // loose refs as well so a dependent created during deletion remains visible.
    let storage = run_git_raw(
        origin,
        &["config", "--get", "extensions.refStorage"],
        "inspect symbolic dependency ref storage",
    )?;
    match storage.status.code() {
        Some(1) => {}
        Some(0) if storage.stdout == b"files\n" => {}
        _ => {
            return Err(DaemonError::Process(
                "settlement symbolic dependency inventory requires Git files ref storage".into(),
            ));
        }
    }
    let common = run_git_text(
        origin,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "locate symbolic dependency inventory",
    )?;
    let refs = Path::new(&common).join("refs");
    let mut pending = vec![refs];
    let deadline = Instant::now() + GIT_EXECUTION_TIMEOUT;
    let mut entries = 0;
    while let Some(path) = pending.pop() {
        entries += 1;
        if entries > MAX_GIT_STREAM_RECORDS || Instant::now() >= deadline {
            return Err(DaemonError::Process(
                "settlement symbolic dependency inventory exceeded its bound".into(),
            ));
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.is_dir() {
            #[cfg(any(test, feature = "test-seam"))]
            LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().as_mut() {
                    hook(&path);
                }
            });
            // Git removes emptied ref directories (last loose ref deleted,
            // `pack-refs --prune`), so a directory that vanishes before or
            // during the listing is treated like a vanished file. Any other
            // IO error still fails closed.
            let listing = match std::fs::read_dir(&path) {
                Ok(listing) => listing,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in listing {
                if Instant::now() >= deadline {
                    return Err(DaemonError::Process(
                        "settlement symbolic dependency inventory exceeded its bound".into(),
                    ));
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error.into()),
                };
                // Git lock files are in-flight writes, not published refs.
                if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                    continue;
                }
                if pending.len() + entries >= MAX_GIT_STREAM_RECORDS {
                    return Err(DaemonError::Process(
                        "settlement symbolic dependency inventory exceeded its bound".into(),
                    ));
                }
                pending.push(entry.path());
            }
        } else {
            match read_bounded_regular_text(&path, "loose symbolic dependency ref") {
                Ok(text) if text.strip_prefix("ref:").map(str::trim) == Some(source_ref) => {
                    return Ok(true);
                }
                Ok(_) => {}
                Err(error) => {
                    // Concurrent deletion/packing of unrelated loose refs is safe.
                    if !matches!(std::fs::symlink_metadata(&path), Err(ref io)
                        if io.kind() == std::io::ErrorKind::NotFound)
                    {
                        return Err(error);
                    }
                }
            }
        }
    }
    Ok(false)
}

fn stream_git_lines(
    cwd: &Path,
    args: &[&str],
    label: &str,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(cwd);
    run_bounded_records(command, None, b'\n', true, label, &mut consume)
}

/// Preserve a terminal session's source commit without replacing existing evidence.
/// The caller holds the repository mutation lock. A different prior pin is an
/// error; retain the session and ask its manager rather than discard history.
pub fn preserve_errored_session_locked(
    origin: &Path,
    session: uuid::Uuid,
    oid: &str,
) -> Result<String> {
    require_commit_object_locked(origin, oid)?;
    let reference = format!("refs/seed/preserved/{session}");
    match observe_direct_ref_locked(origin, &reference)? {
        DirectRefObservation::Commit(prior) if prior == oid => return Ok(reference),
        DirectRefObservation::Missing => {}
        _ => {
            return Err(DaemonError::Process(
                "error disposition preservation ref changed".into(),
            ));
        }
    }
    let output = run_git_raw(
        origin,
        &["update-ref", &reference, oid, ""],
        "preserve errored session",
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process("error disposition pin failed".into()));
    }
    require_direct_ref_at(origin, &reference, oid, "error disposition preservation")?;
    Ok(reference)
}

pub fn resolve_ref_locked(origin: &Path, reference: &str) -> Result<Option<String>> {
    match observe_direct_ref_locked(origin, reference)? {
        DirectRefObservation::Missing => Ok(None),
        DirectRefObservation::Commit(oid) => Ok(Some(oid)),
        DirectRefObservation::Symbolic => Err(DaemonError::InvalidParam(
            "settlement requires a direct local ref, not a symbolic ref".into(),
        )),
        DirectRefObservation::NonCommit => Err(DaemonError::InvalidParam(
            "settlement local ref does not point directly to a commit".into(),
        )),
    }
}

pub fn is_ancestor_locked(origin: &Path, source: &str, target: &str) -> Result<bool> {
    let output = run_git_raw(
        origin,
        &["merge-base", "--is-ancestor", source, target],
        "prove ancestry",
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        Some(code) => Err(DaemonError::Process(format!(
            "Git ancestry proof failed with exit status {code}: {}",
            bounded_git_failure(&output)
        ))),
        None => Err(DaemonError::Process(
            "Git ancestry proof failed: the git process was terminated".into(),
        )),
    }
}

/// #7315: one bounded line of a git failure's own words.
/// #7315: a disk-space error and a missing object must not read as one sentence.
fn bounded_git_failure(output: &std::process::Output) -> String {
    const MAX_BYTES: usize = 240;
    let mut text = String::new();
    for word in String::from_utf8_lossy(&output.stderr).split_whitespace() {
        if !text.is_empty() {
            text.push(' ');
        }
        if text.len() + word.len() > MAX_BYTES {
            text.push_str(" ...");
            break;
        }
        text.push_str(word);
    }
    if text.is_empty() {
        "no git diagnostic".to_string()
    } else {
        text
    }
}

// #8816: how many commits `head` holds that `base` does not.
pub fn count_commits_beyond_locked(repo: &Path, base: &str, head: &str) -> Result<u64> {
    run_git_text(
        repo,
        &["rev-list", "--count", &format!("{base}..{head}")],
        "count unlanded commits",
    )?
    .trim()
    .parse()
    .map_err(|_| DaemonError::Process("Git commit count was not a number".into()))
}

/// #6580: whether a retired manager seat's preserved `head` needs no
/// relaunch, with the evidence: it is already an ancestor of `origin/rolling`,
/// or everything it adds over `origin/rolling` is a seat's own notes file
/// (`thoughts/shared/notes/<name>-seat-notes.md`). `None` when neither is
/// proven, including any Git failure. Read-only, same bounded runner.
pub fn preserved_head_settlement_evidence_bounded(cwd: &Path, head: &str) -> Option<String> {
    if !valid_object_id(head) {
        return None;
    }
    if is_ancestor_locked(cwd, head, "origin/rolling").ok()? {
        return Some(format!(
            "preserved head {head} is an ancestor of origin/rolling"
        ));
    }
    let range = format!("origin/rolling...{head}");
    let names = run_git_bytes(
        cwd,
        &["diff", "--name-only", "-z", "--no-renames", &range],
        "list preserved head paths",
    )
    .ok()?;
    let paths: Vec<&[u8]> = names
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .collect();
    let seat_notes = |path: &[u8]| {
        std::str::from_utf8(path).is_ok_and(|path| {
            path.strip_prefix("thoughts/shared/notes/")
                .is_some_and(|name| !name.contains('/') && name.ends_with("-seat-notes.md"))
        })
    };
    (!paths.is_empty() && paths.iter().all(|path| seat_notes(path))).then(|| {
        format!(
            "preserved head {head} only adds seat notes file(s) over origin/rolling ({} path(s))",
            paths.len()
        )
    })
}

pub fn source_ref_is_registered_only_at_locked(
    origin: &Path,
    source_ref: &str,
    expected_root: &Path,
    expected_oid: &str,
) -> Result<bool> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    let mut registrations = list_worktrees_locked(origin)?
        .into_iter()
        .filter(|entry| entry.branch.as_deref() == Some(source_ref));
    let Some(registration) = registrations.next() else {
        return Ok(false);
    };
    Ok(registrations.next().is_none()
        && registration.root == expected_root
        && registration.head.as_deref() == Some(expected_oid))
}

/// Prove the branch-first settlement sentinel after the source ref has been
/// deleted. Git reports an all-zero worktree-list OID for the dangling
/// symbolic HEAD, so the expected commit is authenticated independently in
/// the object database while the worktree registration and administrative
/// HEAD remain bound to the source ref.
#[cfg(test)]
#[cfg(target_os = "linux")]
pub(crate) fn source_ref_is_registered_only_at_missing_ref_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<bool> {
    Ok(
        missing_source_ref_quarantine_identity_locked(origin, source_ref, root, expected_oid)?
            .is_some(),
    )
}

/// Identity-returning form of the missing-source-ref sentinel proof. The
/// caller uses this to compare the same administrative directory, id, and
/// filesystem inode recorded before the branch-first effect.
pub(crate) fn prove_missing_source_ref_quarantine_exact_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    missing_source_ref_quarantine_identity_locked(origin, source_ref, root, expected_oid)?
        .ok_or_else(|| {
            DaemonError::Process(
                "missing-source-ref settlement quarantine proof did not match".into(),
            )
        })
}

/// Prove the sole crash intermediate created by branch-first non-force
/// removal: the source ref is still missing, the exact quarantine remains,
/// and its administrative HEAD is detached at the recorded commit. The
/// session layer additionally compares the returned identity and current tree
/// proof with its retained durable marker before authorizing recovery.
pub(crate) fn prove_detached_missing_source_ref_quarantine_exact_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    require_commit_object_locked(origin, expected_oid)?;
    if observe_direct_ref_locked(origin, source_ref)? != DirectRefObservation::Missing {
        return Err(DaemonError::Process(
            "detached quarantine recovery requires a missing source ref".into(),
        ));
    }
    prove_detached_quarantine_identity_locked(origin, source_ref, root, expected_oid)
}

fn prove_detached_exact_source_ref_quarantine_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    require_commit_object_locked(origin, expected_oid)?;
    if observe_direct_ref_locked(origin, source_ref)?
        != DirectRefObservation::Commit(expected_oid.to_string())
    {
        return Err(DaemonError::Process(
            "detached quarantine recovery requires the exact source ref".into(),
        ));
    }
    prove_detached_quarantine_identity_locked(origin, source_ref, root, expected_oid)
}

fn prove_detached_quarantine_identity_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    let original_root = original_root_from_settlement_quarantine_path(root)?;
    prove_existing_quarantine_shape(&original_root, root)?;
    let registrations = list_worktrees_locked(origin)?;
    if registrations
        .iter()
        .any(|entry| same_path(&entry.root, &original_root))
    {
        return Err(DaemonError::Process(
            "detached quarantine recovery found an original-path registration".into(),
        ));
    }
    let mut root_registrations = registrations
        .iter()
        .filter(|entry| same_path(&entry.root, root));
    let root_registration = root_registrations.next().ok_or_else(|| {
        DaemonError::Process("detached quarantine registration is missing".into())
    })?;
    if root_registrations.next().is_some() {
        return Err(DaemonError::Process(
            "Git returned duplicate detached quarantine registrations".into(),
        ));
    }
    if root_registration.branch.is_some()
        || root_registration.head.as_deref() != Some(expected_oid)
        || registrations
            .iter()
            .any(|entry| entry.branch.as_deref() == Some(source_ref))
    {
        return Err(DaemonError::Process(
            "detached quarantine registration identity drifted".into(),
        ));
    }
    let admin = prove_admin_identity(origin, root, &[root])?;
    let admin_head = read_bounded_regular_text(
        &admin.admin_directory.join("HEAD"),
        "detached linked worktree administrative HEAD",
    )?;
    if admin_head != expected_oid {
        return Err(DaemonError::Process(
            "detached quarantine administrative HEAD drifted".into(),
        ));
    }
    let worktree_head = run_git_text(
        root,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "resolve detached quarantine head",
    )?;
    if worktree_head != expected_oid {
        return Err(DaemonError::Process(
            "detached quarantine worktree HEAD drifted".into(),
        ));
    }
    Ok(admin)
}

fn missing_source_ref_quarantine_identity_locked(
    origin: &Path,
    source_ref: &str,
    root: &Path,
    expected_oid: &str,
) -> Result<Option<WorktreeAdminIdentity>> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    require_commit_object_locked(origin, expected_oid)?;
    if observe_direct_ref_locked(origin, source_ref)? != DirectRefObservation::Missing {
        return Ok(None);
    }

    let original_root = original_root_from_settlement_quarantine_path(root)?;
    prove_existing_quarantine_shape(&original_root, root)?;
    let registrations = list_worktrees_locked(origin)?;
    if registrations
        .iter()
        .any(|entry| same_path(&entry.root, &original_root))
    {
        return Ok(None);
    }
    let mut root_registrations = registrations
        .iter()
        .filter(|entry| same_path(&entry.root, root));
    let Some(root_registration) = root_registrations.next() else {
        return Ok(None);
    };
    if root_registrations.next().is_some() {
        return Err(DaemonError::Process(
            "Git returned duplicate settlement quarantine registrations".into(),
        ));
    }
    let zero_oid = "0".repeat(expected_oid.len());
    if root_registration.branch.as_deref() != Some(source_ref)
        || root_registration.head.as_deref() != Some(zero_oid.as_str())
    {
        return Ok(None);
    }
    if registrations
        .iter()
        .filter(|entry| entry.branch.as_deref() == Some(source_ref))
        .any(|entry| !same_path(&entry.root, root))
    {
        return Ok(None);
    }

    let admin = prove_admin_identity(origin, root, &[root])?;
    let admin_head = read_bounded_regular_text(
        &admin.admin_directory.join("HEAD"),
        "linked worktree administrative HEAD",
    )?;
    if admin_head != format!("ref: {source_ref}") {
        return Ok(None);
    }
    Ok(Some(admin))
}

pub fn source_ref_has_zero_registrations_locked(origin: &Path, source_ref: &str) -> Result<bool> {
    validate_transaction_ref(source_ref, "source worktree")?;
    Ok(!list_worktrees_locked(origin)?
        .iter()
        .any(|entry| entry.branch.as_deref() == Some(source_ref)))
}

/// Git's non-force removal refuses untracked files, but the audit treats the
/// daemon's authentic untracked build stamp as disposable (#3759): delete
/// exactly that file first. Tracked or unproven stamps are left for Git to
/// refuse.
fn remove_daemon_untracked_stamp(root: &Path) -> Result<()> {
    let record = super::execution_scratch::BUILD_ENV_RECORD;
    if !daemon_build_stamp_is_authentic(root) {
        return Ok(());
    }
    let tracked = run_git_raw(
        root,
        &["ls-files", "--error-unmatch", "--", record],
        "check build stamp tracking",
    )?
    .status
    .success();
    if !tracked {
        std::fs::remove_file(root.join(record)).map_err(|error| {
            DaemonError::Process(format!("remove disposable build stamp failed: {error}"))
        })?;
    }
    Ok(())
}

pub fn remove_worktree_non_force_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    prove_existing_quarantine_shape(original_root, root)?;
    if registration_for_path(origin, original_root)?.is_some()
        || !source_ref_is_registered_only_at_locked(origin, source_ref, root, expected_oid)?
    {
        return Err(DaemonError::Process(
            "worktree removal precondition has ambiguous registrations".into(),
        ));
    }
    let root_text = root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root is not UTF-8".into()))?;
    remove_daemon_untracked_stamp(root)?;
    let output = run_linked_removal(origin, root, root_text, "remove worktree")?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "non-force Git worktree removal refused".into(),
        ));
    }
    #[cfg(any(test, feature = "test-seam"))]
    WORKTREE_REMOVE_POST_EFFECT_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(DaemonError::Process(
                "worktree removal left filesystem residue".into(),
            ));
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "worktree removal residue check failed: {error}"
            )));
        }
    }
    if registration_for_path(origin, original_root)?.is_some()
        || registration_for_path(origin, root)?.is_some()
        || !source_ref_has_zero_registrations_locked(origin, source_ref)?
    {
        return Err(DaemonError::Process(
            "worktree removal left original, quarantine, or source-ref registration residue".into(),
        ));
    }
    reclaim_session_temp(original_root);
    Ok(())
}

pub fn remove_live_worktree_non_force_locked(
    origin: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    prove_registered_worktree_exact_ignoring_ignored_locked(
        origin,
        root,
        source_ref,
        expected_oid,
    )?;
    let root_text = root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("sandbox root is not UTF-8".into()))?;
    let output = run_linked_removal(origin, root, root_text, "remove archived sandbox worktree")?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "non-force Git archived worktree removal refused".into(),
        ));
    }
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(DaemonError::Process(
                "archived worktree removal left filesystem residue".into(),
            ));
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "archived worktree removal residue check failed: {error}"
            )));
        }
    }
    if registration_for_path(origin, root)?.is_some()
        || resolve_ref_locked(origin, source_ref)?.as_deref() != Some(expected_oid)
    {
        return Err(DaemonError::Process(
            "archived worktree removal left Git residue".into(),
        ));
    }
    reclaim_session_temp(root);
    Ok(())
}

// #8750: a session temp directory outside its sandbox root is reclaimed with the root; a refusal is logged.
fn reclaim_session_temp(root: &Path) {
    if let Err(error) = crate::sandbox::execution_scratch::reclaim_session_temp(root) {
        tracing::warn!(root = %root.display(), %error, "cannot reclaim the session temp directory");
    }
}

/// Remove a clean quarantine after the source ref was deleted, without ever
/// exposing an unregistered live source branch. A verify-only `update-ref`
/// transaction holds the missing source ref lock while its daemon-authored
/// prepared hook temporarily detaches the dangling worktree HEAD and invokes
/// `git worktree remove` without force. Ordinary concurrent branch recreation
/// therefore either wins before the lock (and the transaction refuses before
/// removal) or loses to the lock; it cannot register a replacement worktree in
/// the removal window.
pub fn remove_worktree_after_source_ref_delete_non_force_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    require_commit_object_locked(origin, expected_oid)?;
    let derived_original = original_root_from_settlement_quarantine_path(root)?;
    if derived_original != original_root {
        return Err(DaemonError::InvalidParam(
            "settlement original root does not match the deterministic quarantine".into(),
        ));
    }

    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            prove_branch_first_worktree_removed_locked(
                origin,
                original_root,
                root,
                source_ref,
                expected_oid,
            )?;
            let zero_oid = "0".repeat(expected_oid.len());
            require_reacquirable_ref_lock_locked(origin, source_ref, &zero_oid)?;
            reclaim_session_temp(original_root);
            return prove_branch_first_worktree_removed_locked(
                origin,
                original_root,
                root,
                source_ref,
                expected_oid,
            );
        }
        Ok(_) => {}
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "settlement quarantine inspection failed: {error}"
            )));
        }
    }

    prove_existing_quarantine_shape(original_root, root)?;
    let admin =
        prove_missing_source_ref_quarantine_exact_locked(origin, source_ref, root, expected_oid)?;
    let root_text = root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root is not UTF-8".into()))?;
    let origin_text = origin
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement repository is not UTF-8".into()))?;
    let admin_text = admin.admin_directory.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("settlement worktree admin directory is not UTF-8".into())
    })?;
    let zero_oid = "0".repeat(expected_oid.len());
    let transaction = format!("start\nverify {source_ref} {zero_oid}\nprepare\ncommit\n");
    let steps = settlement_missing_ref_removal_hook_directory()?;
    let execution = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_linked_removal(&mut command, root)?;
        let section = ref_lock_section(
            &steps,
            &command,
            &[
                ("SEED_SETTLEMENT_ORIGIN", origin_text),
                ("SEED_SETTLEMENT_QUARANTINE_ROOT", root_text),
                ("SEED_SETTLEMENT_ADMIN_DIR", admin_text),
                ("SEED_SETTLEMENT_SOURCE_REF", source_ref),
                ("SEED_SETTLEMENT_SOURCE_OID", expected_oid),
            ],
        )?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let execution = capture_bounded_ref_lock_section(
            command,
            "remove dangling settlement worktree under source-ref lock",
            &transaction,
            section,
        );
        config_guard.verify_unchanged("during Git execution")?;
        execution
    };
    #[cfg(any(test, feature = "test-seam"))]
    let execution = WORKTREE_REMOVE_LOST_ACK_TEST.with(|slot| {
        if slot.replace(false) {
            Err(DaemonError::Process(
                "injected worktree removal acknowledgement loss".into(),
            ))
        } else {
            execution
        }
    });
    #[cfg(any(test, feature = "test-seam"))]
    WORKTREE_REMOVE_POST_EFFECT_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
    let postcondition = prove_branch_first_worktree_removed_locked(
        origin,
        original_root,
        root,
        source_ref,
        expected_oid,
    );
    if postcondition.is_ok() {
        // The exact postcondition is authoritative after a lost command ack.
        let zero_oid = "0".repeat(expected_oid.len());
        require_acknowledged_or_reacquirable_ref_lock_locked(
            origin, source_ref, &zero_oid, &execution,
        )?;
        prove_branch_first_worktree_removed_locked(
            origin,
            original_root,
            root,
            source_ref,
            expected_oid,
        )?;
        reclaim_session_temp(original_root);
        return Ok(());
    }
    match execution {
        Err(error) => Err(error),
        Ok(output) if !output.status.success() => Err(DaemonError::Process(
            "non-force dangling Git worktree removal refused".into(),
        )),
        Ok(_) => postcondition,
    }
}

fn prove_branch_first_worktree_removed_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    require_commit_object_locked(origin, expected_oid)?;
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(DaemonError::Process(
                "worktree removal left quarantine filesystem residue".into(),
            ));
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "worktree removal quarantine residue check failed: {error}"
            )));
        }
    }
    if observe_direct_ref_locked(origin, source_ref)? != DirectRefObservation::Missing
        || registration_for_path(origin, original_root)?.is_some()
        || registration_for_path(origin, root)?.is_some()
        || !source_ref_has_zero_registrations_locked(origin, source_ref)?
    {
        return Err(DaemonError::Process(
            "worktree removal left source ref or worktree registration residue".into(),
        ));
    }
    Ok(())
}

fn require_acknowledged_or_reacquirable_ref_lock_locked(
    origin: &Path,
    reference: &str,
    expected_old_oid: &str,
    execution: &Result<std::process::Output>,
) -> Result<()> {
    if matches!(execution, Ok(output) if output.status.success()) {
        return Ok(());
    }
    require_reacquirable_ref_lock_locked(origin, reference, expected_old_oid)
}

fn require_reacquirable_ref_lock_locked(
    origin: &Path,
    reference: &str,
    expected_old_oid: &str,
) -> Result<()> {
    validate_transaction_ref(reference, "source")?;
    if !valid_object_id(expected_old_oid) {
        return Err(DaemonError::InvalidParam(
            "settlement ref-lock proof requires a canonical object id".into(),
        ));
    }
    let transaction = format!("start\nverify {reference} {expected_old_oid}\nprepare\ncommit\n");
    // #1626: apply full checked hardening, fail-closed hook disarming and config pinning to settlement replay on Git 2.54-2.55.
    let output = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let output = capture_bounded_with_input(
            command,
            "prove exact settlement source ref lock",
            transaction.as_bytes(),
        )?;
        config_guard.verify_unchanged("during Git execution")?;
        output
    };
    if !output.status.success() {
        return Err(DaemonError::Process(
            "source ref lock was not reacquirable during exact settlement proof".into(),
        ));
    }
    if expected_old_oid.bytes().all(|byte| byte == b'0') {
        if observe_direct_ref_locked(origin, reference)? != DirectRefObservation::Missing {
            return Err(DaemonError::Process(
                "source ref changed after its missing-lock replay proof".into(),
            ));
        }
        Ok(())
    } else {
        require_direct_ref_at(origin, reference, expected_old_oid, "source lock replay")
    }
}

pub fn delete_ref_compare_locked(
    origin: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    require_direct_ref_at(origin, source_ref, expected_oid, "source")?;
    // #1626: disarm configured hooks fail-closed with config pinning before deleting the local ref on Git 2.54-2.55.
    let output = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["update-ref", "--no-deref", "-d", source_ref, expected_oid])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let output = capture_bounded(command, "delete exact local ref")?;
        config_guard.verify_unchanged("during Git execution")?;
        output
    };
    if !output.status.success() {
        return Err(DaemonError::Process(
            "exact local ref compare-delete refused".into(),
        ));
    }
    if resolve_ref_locked(origin, source_ref)?.is_some() {
        return Err(DaemonError::Process(
            "local ref remained after compare-delete".into(),
        ));
    }
    Ok(())
}

/// Atomically prove the target ref and delete the exact source ref.
///
/// `update-ref --stdin` gives the target verification and source deletion one
/// reference transaction. Git's OID verification can follow a symbolic ref
/// even with `--no-deref`, so a daemon-authored `reference-transaction` hook
/// re-observes both refs as direct exact commits in the `prepared` phase while
/// Git holds their locks. Repository hooks are replaced only for this mutation;
/// a configured hook cannot rewrite, reject, or delay the authorized operation.
pub fn delete_source_ref_atomically_locked(
    origin: &Path,
    target_ref: &str,
    expected_target_oid: &str,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<()> {
    delete_source_ref_transaction_locked(
        origin,
        target_ref,
        expected_target_oid,
        source_ref,
        expected_source_oid,
    )
}

/// Complete a retained quarantine in two bounded steps (#2131).
///
/// The exact quarantine is first removed with non-force `git worktree remove`
/// inside a verify-only transaction on the *source* ref alone, so removing a
/// large tree never holds the target ref lock (`refs/heads/rolling.lock`) and a
/// killed Git cannot strand it. The short target-verify/source-delete
/// transaction then runs with both locks held only for ref reads and writes. A
/// crash between the steps leaves the branch-only shape (source ref exact, no
/// path, no registration) that the audited completion retry already finishes.
/// Registration residue with the path gone is not repaired here; the caller
/// removes the exact stale registration first.
pub fn complete_quarantine_and_delete_source_ref_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    target_ref: &str,
    expected_target_oid: &str,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<()> {
    require_path_absent(original_root, "original settlement root")?;
    if quarantine_root.exists() {
        prove_moved_worktree_exact_locked(
            origin,
            original_root,
            quarantine_root,
            source_ref,
            expected_source_oid,
        )?;
        remove_quarantine_under_source_ref_lock_locked(
            origin,
            original_root,
            quarantine_root,
            source_ref,
            expected_source_oid,
        )?;
    } else {
        require_path_absent(quarantine_root, "settlement quarantine root")?;
        if registration_for_path(origin, original_root)?.is_some()
            || registration_for_path(origin, quarantine_root)?.is_some()
            || !source_ref_has_zero_registrations_locked(origin, source_ref)?
        {
            return Err(DaemonError::Process(
                "settlement completion has registration residue".into(),
            ));
        }
    }
    delete_source_ref_transaction_locked(
        origin,
        target_ref,
        expected_target_oid,
        source_ref,
        expected_source_oid,
    )?;
    prove_branch_first_worktree_removed_locked(
        origin,
        original_root,
        quarantine_root,
        source_ref,
        expected_source_oid,
    )
}

/// Remove the exact, already-proved quarantine while only the live source ref
/// is locked. A verify-only `update-ref` transaction holds the source ref lock;
/// its daemon-authored `prepared` hook re-observes the source as a direct exact
/// commit and runs non-force `git worktree remove`. The target ref is never
/// locked, so the 30 s Git execution bound can strand at most this retired
/// source ref's lock. Postconditions leave exactly the branch-only shape.
fn remove_quarantine_under_source_ref_lock_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<()> {
    validate_transaction_ref(source_ref, "source")?;
    if !valid_object_id(expected_source_oid) {
        return Err(DaemonError::InvalidParam(
            "settlement ref transaction requires canonical object ids".into(),
        ));
    }
    require_direct_ref_at(origin, source_ref, expected_source_oid, "source")?;
    let origin_text = origin
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement repository is not UTF-8".into()))?;
    let root_text = quarantine_root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root is not UTF-8".into()))?;
    let transaction =
        format!("start\nverify {source_ref} {expected_source_oid}\nprepare\ncommit\n");
    let steps = settlement_live_ref_removal_hook_directory()?;
    let execution = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_linked_removal(&mut command, quarantine_root)?;
        let section = ref_lock_section(
            &steps,
            &command,
            &[
                ("SEED_SETTLEMENT_ORIGIN", origin_text),
                ("SEED_SETTLEMENT_QUARANTINE_ROOT", root_text),
                ("SEED_SETTLEMENT_SOURCE_REF", source_ref),
                ("SEED_SETTLEMENT_SOURCE_OID", expected_source_oid),
            ],
        )?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let execution = capture_bounded_ref_lock_section(
            command,
            "remove settlement quarantine under source-ref lock",
            &transaction,
            section,
        );
        config_guard.verify_unchanged("during Git execution")?;
        execution
    };
    let postcondition = prove_branch_only_residue_locked(
        origin,
        original_root,
        quarantine_root,
        source_ref,
        expected_source_oid,
    );
    if postcondition.is_ok() {
        // The exact postcondition is authoritative after a lost command ack.
        require_acknowledged_or_reacquirable_ref_lock_locked(
            origin,
            source_ref,
            expected_source_oid,
            &execution,
        )?;
        return prove_branch_only_residue_locked(
            origin,
            original_root,
            quarantine_root,
            source_ref,
            expected_source_oid,
        );
    }
    match execution {
        Err(error) => Err(error),
        Ok(output) if !output.status.success() => Err(DaemonError::Process(
            "non-force live-source Git worktree removal refused".into(),
        )),
        Ok(_) => postcondition,
    }
}

/// The branch-only shape: the exact source ref is live and direct, the original
/// and quarantine paths are absent, and no worktree is registered at either
/// path or for the source ref.
fn prove_branch_only_residue_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<()> {
    require_commit_object_locked(origin, expected_oid)?;
    require_path_absent(root, "settlement quarantine root")?;
    if observe_direct_ref_locked(origin, source_ref)?
        != DirectRefObservation::Commit(expected_oid.to_string())
        || registration_for_path(origin, original_root)?.is_some()
        || registration_for_path(origin, root)?.is_some()
        || !source_ref_has_zero_registrations_locked(origin, source_ref)?
    {
        return Err(DaemonError::Process(
            "worktree removal left source ref drift or worktree registration residue".into(),
        ));
    }
    Ok(())
}

/// Exact Git administration of a quarantine whose directory is gone but whose
/// worktree registration remains (`git worktree remove` can delete the tree and
/// then fail to delete `<common>/worktrees/<id>`, or the quarantine can vanish
/// by other means) (#2132).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleQuarantineRegistration {
    pub admin_directory: PathBuf,
    pub admin_id: String,
}

/// Find the single registration that is exactly the absent quarantine: both
/// settlement paths are absent, nothing is registered at the original path, and
/// exactly one `<common>/worktrees/*` directory points at `<quarantine>/.git`
/// with a matching common dir, no lock, and a `HEAD` that is the source ref or
/// its exact commit. `Ok(None)` means no registration at the quarantine path.
pub fn observe_stale_quarantine_registration_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<Option<StaleQuarantineRegistration>> {
    validate_expected_worktree_identity(source_ref, expected_source_oid)?;
    require_path_absent(original_root, "original settlement root")?;
    require_path_absent(quarantine_root, "settlement quarantine root")?;
    if registration_for_path(origin, original_root)?.is_some() {
        return Err(DaemonError::Process(
            "original settlement worktree remained registered".into(),
        ));
    }
    let Some(registration) = registration_for_path(origin, quarantine_root)? else {
        return Ok(None);
    };
    if registration
        .branch
        .as_deref()
        .is_some_and(|branch| branch != source_ref)
        || registration
            .head
            .as_deref()
            .is_some_and(|head| head != expected_source_oid)
    {
        return Err(DaemonError::Process(
            "stale quarantine registration branch or HEAD drifted".into(),
        ));
    }
    let repository_identity = repository_identity_path(origin)?;
    let registry =
        std::fs::canonicalize(repository_identity.join("worktrees")).map_err(|error| {
            DaemonError::Process(format!(
                "repository worktree registry is unavailable: {error}"
            ))
        })?;
    let expected_pointer = quarantine_root.join(".git");
    let mut found: Option<PathBuf> = None;
    let mut examined = 0usize;
    let entries = std::fs::read_dir(&registry).map_err(|error| {
        DaemonError::Process(format!("repository worktree registry read failed: {error}"))
    })?;
    for entry in entries {
        examined += 1;
        if examined > MAX_GIT_WORKTREE_ENTRIES {
            return Err(DaemonError::Process(
                "repository worktree registry exceeds its inspection bound".into(),
            ));
        }
        let entry = entry.map_err(|error| {
            DaemonError::Process(format!("repository worktree registry read failed: {error}"))
        })?;
        let path = entry.path();
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => continue,
        }
        let Ok(pointer) = read_bounded_regular_text(&path.join("gitdir"), "stale gitdir pointer")
        else {
            continue;
        };
        if Path::new(&pointer) != expected_pointer {
            continue;
        }
        if found.replace(path).is_some() {
            return Err(DaemonError::Process(
                "stale quarantine registration is claimed by multiple admin directories".into(),
            ));
        }
    }
    let admin_directory = found.ok_or_else(|| {
        DaemonError::Process("stale quarantine registration has no exact admin directory".into())
    })?;
    let admin_id = admin_directory
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && value.len() <= 255)
        .ok_or_else(|| DaemonError::Process("stale worktree admin id is invalid".into()))?
        .to_string();
    let commondir = read_bounded_regular_text(
        &admin_directory.join("commondir"),
        "stale worktree common-dir pointer",
    )?;
    let common_target =
        std::fs::canonicalize(admin_directory.join(commondir)).map_err(|error| {
            DaemonError::Process(format!("stale worktree common-dir target failed: {error}"))
        })?;
    if common_target != repository_identity {
        return Err(DaemonError::Process(
            "stale worktree common-dir identity drifted".into(),
        ));
    }
    match std::fs::symlink_metadata(admin_directory.join("locked")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => {
            return Err(DaemonError::Process(
                "stale quarantine registration is locked or unreadable".into(),
            ));
        }
    }
    let head = read_bounded_regular_text(&admin_directory.join("HEAD"), "stale worktree HEAD")?;
    if head != format!("ref: {source_ref}") && head != expected_source_oid {
        return Err(DaemonError::Process(
            "stale quarantine worktree HEAD is not the exact source".into(),
        ));
    }
    Ok(Some(StaleQuarantineRegistration {
        admin_directory,
        admin_id,
    }))
}

/// Delete exactly the proved stale admin directory while the live source ref is
/// locked by a verify-only `update-ref` transaction (never a repository-wide
/// prune). The `prepared` hook repeats the complete observation (source ref,
/// both absent paths, admin identity, no lock, regular single-link private
/// files, exact `HEAD` and common dir, unique `gitdir` claimant) immediately
/// before removing that one directory, because the lock does not cover the
/// admin files (#2147). The caller supplies the registration the retained
/// marker authenticated; any drift from it refuses and preserves it.
pub fn remove_stale_quarantine_registration_locked(
    origin: &Path,
    original_root: &Path,
    quarantine_root: &Path,
    source_ref: &str,
    expected_source_oid: &str,
    expected: &StaleQuarantineRegistration,
) -> Result<()> {
    validate_expected_worktree_identity(source_ref, expected_source_oid)?;
    require_commit_object_locked(origin, expected_source_oid)?;
    require_direct_ref_at(origin, source_ref, expected_source_oid, "source")?;
    let fresh = observe_stale_quarantine_registration_locked(
        origin,
        original_root,
        quarantine_root,
        source_ref,
        expected_source_oid,
    )?;
    if fresh.as_ref() != Some(expected) {
        return Err(DaemonError::Process(
            "stale quarantine registration changed before removal".into(),
        ));
    }
    let registry = expected.admin_directory.parent().ok_or_else(|| {
        DaemonError::Process("stale worktree admin directory has no registry".into())
    })?;
    let admin_text = expected.admin_directory.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("stale worktree admin directory is not UTF-8".into())
    })?;
    let registry_text = registry
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("worktree registry is not UTF-8".into()))?;
    let root_text = quarantine_root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement root is not UTF-8".into()))?;
    let original_text = original_root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("settlement original root is not UTF-8".into()))?;
    let common_dir = repository_identity_path(origin)?;
    let common_text = common_dir
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("repository identity is not UTF-8".into()))?;
    let transaction =
        format!("start\nverify {source_ref} {expected_source_oid}\nprepare\ncommit\n");
    let steps = settlement_stale_registration_removal_hook_directory()?;
    let execution = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        let section = ref_lock_section(
            &steps,
            &command,
            &[
                ("SEED_SETTLEMENT_QUARANTINE_ROOT", root_text),
                ("SEED_SETTLEMENT_ORIGINAL_ROOT", original_text),
                ("SEED_SETTLEMENT_COMMON_DIR", common_text),
                ("SEED_SETTLEMENT_ADMIN_DIR", admin_text),
                ("SEED_SETTLEMENT_ADMIN_REGISTRY", registry_text),
                ("SEED_SETTLEMENT_ADMIN_ID", &expected.admin_id),
                ("SEED_SETTLEMENT_SOURCE_REF", source_ref),
                ("SEED_SETTLEMENT_SOURCE_OID", expected_source_oid),
            ],
        )?;
        // Test seam: the interval between the last Rust observation and the lock.
        #[cfg(any(test, feature = "test-seam"))]
        run_atomic_ref_pre_spawn_test_hook();
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let execution = capture_bounded_ref_lock_section(
            command,
            "remove exact stale settlement registration under source-ref lock",
            &transaction,
            section,
        );
        config_guard.verify_unchanged("during Git execution")?;
        execution
    };
    let postcondition = require_path_absent(&expected.admin_directory, "stale worktree admin")
        .and_then(|()| {
            prove_branch_only_residue_locked(
                origin,
                original_root,
                quarantine_root,
                source_ref,
                expected_source_oid,
            )
        });
    if postcondition.is_ok() {
        require_acknowledged_or_reacquirable_ref_lock_locked(
            origin,
            source_ref,
            expected_source_oid,
            &execution,
        )?;
        return Ok(());
    }
    match execution {
        Err(error) => Err(error),
        Ok(output) if !output.status.success() => Err(DaemonError::Process(
            "exact stale worktree registration removal refused".into(),
        )),
        Ok(_) => postcondition,
    }
}

fn delete_source_ref_transaction_locked(
    origin: &Path,
    target_ref: &str,
    expected_target_oid: &str,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<()> {
    if target_ref == source_ref {
        return Err(DaemonError::InvalidParam(
            "settlement source and target refs must be distinct".into(),
        ));
    }
    validate_transaction_ref(target_ref, "target")?;
    validate_transaction_ref(source_ref, "source")?;
    if !valid_object_id(expected_target_oid) || !valid_object_id(expected_source_oid) {
        return Err(DaemonError::InvalidParam(
            "settlement ref transaction requires canonical object ids".into(),
        ));
    }
    require_direct_ref_at(origin, target_ref, expected_target_oid, "target")?;
    require_direct_ref_at(origin, source_ref, expected_source_oid, "source")?;
    #[cfg(any(test, feature = "test-seam"))]
    run_atomic_ref_pre_spawn_test_hook();

    let transaction = format!(
        "start\nverify {target_ref} {expected_target_oid}\ndelete {source_ref} {expected_source_oid}\nprepare\ncommit\n"
    );
    let steps = settlement_reference_hook_directory()?;
    let output = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        let section = ref_lock_section(
            &steps,
            &command,
            &[
                ("SEED_SETTLEMENT_TARGET_REF", target_ref),
                ("SEED_SETTLEMENT_TARGET_OID", expected_target_oid),
                ("SEED_SETTLEMENT_SOURCE_REF", source_ref),
                ("SEED_SETTLEMENT_SOURCE_OID", expected_source_oid),
            ],
        )?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let output = capture_bounded_ref_lock_section(
            command,
            "verify target and delete exact source ref",
            &transaction,
            section,
        )?;
        config_guard.verify_unchanged("during Git execution")?;
        output
    };
    if !output.status.success() {
        return Err(DaemonError::Process(
            "atomic target verification/source deletion refused".into(),
        ));
    }

    require_direct_ref_at(origin, target_ref, expected_target_oid, "target")?;
    match observe_direct_ref_locked(origin, source_ref)? {
        DirectRefObservation::Missing => Ok(()),
        _ => Err(DaemonError::Process(
            "source ref remained after atomic target verification/deletion".into(),
        )),
    }
}

/// Restore only the recorded source branch when branch-first removal needs to
/// compensate. This deliberately does not depend on the target ref: target
/// drift is evaluated by the caller after the quarantine sentinel is made
/// non-dangling again. Exact replay is accepted, but any symbolic, non-commit,
/// or different-OID source state is retained without overwrite. When a
/// quarantine worktree still exists, the caller must first prove its exact
/// symbolic missing-source sentinel state; detached recovery must use
/// `restore_source_ref_and_reattach_detached_quarantine_atomically_locked`.
pub fn restore_source_ref_if_missing_atomically_locked(
    origin: &Path,
    source_ref: &str,
    expected_source_oid: &str,
) -> Result<()> {
    validate_transaction_ref(source_ref, "source")?;
    require_commit_object_locked(origin, expected_source_oid)?;
    match observe_direct_ref_locked(origin, source_ref)? {
        DirectRefObservation::Commit(actual) if actual == expected_source_oid => {
            require_reacquirable_ref_lock_locked(origin, source_ref, expected_source_oid)?;
            return require_direct_ref_at(
                origin,
                source_ref,
                expected_source_oid,
                "restored source replay",
            );
        }
        DirectRefObservation::Missing => {}
        DirectRefObservation::Commit(_) => {
            return Err(DaemonError::Process(
                "settlement source ref changed before exact restoration".into(),
            ));
        }
        DirectRefObservation::Symbolic => {
            return Err(DaemonError::InvalidParam(
                "settlement source ref became symbolic before restoration".into(),
            ));
        }
        DirectRefObservation::NonCommit => {
            return Err(DaemonError::InvalidParam(
                "settlement source ref became a non-commit before restoration".into(),
            ));
        }
    }

    #[cfg(any(test, feature = "test-seam"))]
    run_atomic_ref_pre_spawn_test_hook();
    let transaction =
        format!("start\ncreate {source_ref} {expected_source_oid}\nprepare\ncommit\n");
    // #1626: apply full checked hardening, fail-closed hook disarming and config pinning to settlement restoration on Git 2.54-2.55.
    let execution = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let execution = capture_bounded_with_input(
            command,
            "atomically restore exact missing source ref",
            transaction.as_bytes(),
        );
        config_guard.verify_unchanged("during Git execution")?;
        execution
    };
    match observe_direct_ref_locked(origin, source_ref)? {
        DirectRefObservation::Commit(actual) if actual == expected_source_oid => {
            require_acknowledged_or_reacquirable_ref_lock_locked(
                origin,
                source_ref,
                expected_source_oid,
                &execution,
            )?;
            require_direct_ref_at(origin, source_ref, expected_source_oid, "restored source")
        }
        _ => match execution {
            Err(error) => Err(error),
            Ok(output) if !output.status.success() => Err(DaemonError::Process(
                "atomic missing source-ref restoration refused".into(),
            )),
            Ok(_) => Err(DaemonError::Process(
                "source ref did not match after atomic restoration".into(),
            )),
        },
    }
}

/// Recover the exact detached+missing intermediate without exposing a live
/// source branch while the quarantine is detached. The source compare-create
/// transaction locks the missing ref first; its prepared hook reattaches the
/// quarantine while the ref is still missing, and only the subsequent commit
/// makes the source branch live. If an ordinary exact source recreation wins
/// that transaction, replay uses a verify-only transaction to reattach while
/// holding the exact source lock. A crash before either hook retains the exact
/// detached state; a crash after a hook leaves a replayable symbolic state.
pub fn restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    validate_expected_worktree_identity(source_ref, expected_oid)?;
    require_commit_object_locked(origin, expected_oid)?;
    let derived_original = original_root_from_settlement_quarantine_path(root)?;
    if derived_original != original_root {
        return Err(DaemonError::InvalidParam(
            "settlement original root does not match the detached quarantine".into(),
        ));
    }

    // A same-OID ordinary source recreation can land between the initial ref
    // observation and either missing-state proof. Redispatch that one stable
    // transition in this invocation; a second inconsistent classification is
    // retained rather than spun on indefinitely.
    for dispatch in 0..MAX_RECOVERY_STATE_DISPATCHES {
        match observe_direct_ref_locked(origin, source_ref)? {
            DirectRefObservation::Commit(actual) if actual == expected_oid => {
                return restore_exact_source_ref_quarantine_locked(
                    origin,
                    original_root,
                    root,
                    source_ref,
                    expected_oid,
                );
            }
            DirectRefObservation::Missing => {}
            DirectRefObservation::Commit(_) => {
                return Err(DaemonError::Process(
                    "settlement source ref changed before detached recovery".into(),
                ));
            }
            DirectRefObservation::Symbolic | DirectRefObservation::NonCommit => {
                return Err(DaemonError::InvalidParam(
                    "settlement source ref became non-direct before detached recovery".into(),
                ));
            }
        }

        let missing_identity = match missing_source_ref_quarantine_identity_locked(
            origin,
            source_ref,
            root,
            expected_oid,
        ) {
            Ok(identity) => identity,
            Err(error) => {
                if dispatch + 1 < MAX_RECOVERY_STATE_DISPATCHES {
                    continue;
                }
                return Err(error);
            }
        };
        if let Some(before) = missing_identity {
            restore_source_ref_if_missing_atomically_locked(origin, source_ref, expected_oid)?;
            let after = prove_moved_worktree_exact_locked(
                origin,
                original_root,
                root,
                source_ref,
                expected_oid,
            )?;
            require_same_worktree_admin_identity(&before, &after)?;
            return Ok(after);
        }

        let before = match prove_detached_missing_source_ref_quarantine_exact_locked(
            origin,
            source_ref,
            root,
            expected_oid,
        ) {
            Ok(identity) => identity,
            Err(error) => {
                if dispatch + 1 < MAX_RECOVERY_STATE_DISPATCHES {
                    continue;
                }
                return Err(error);
            }
        };
        #[cfg(any(test, feature = "test-seam"))]
        run_atomic_ref_pre_spawn_test_hook();
        let transaction = format!("start\ncreate {source_ref} {expected_oid}\nprepare\ncommit\n");
        let create_result = reattach_detached_quarantine_under_source_ref_lock_locked(
            origin,
            original_root,
            root,
            source_ref,
            expected_oid,
            &before,
            &transaction,
        );
        if create_result.is_ok() {
            return create_result;
        }

        // An ordinary exact source creation can win after the detached+missing
        // proof but before our compare-create acquires the ref lock. Recover
        // that exact collision without accepting any identity drift.
        let raced_before = match prove_detached_exact_source_ref_quarantine_locked(
            origin,
            source_ref,
            root,
            expected_oid,
        ) {
            Ok(identity) => identity,
            Err(_) => return create_result,
        };
        require_same_worktree_admin_identity(&before, &raced_before)?;
        let transaction = format!("start\nverify {source_ref} {expected_oid}\nprepare\ncommit\n");
        return reattach_detached_quarantine_under_source_ref_lock_locked(
            origin,
            original_root,
            root,
            source_ref,
            expected_oid,
            &raced_before,
            &transaction,
        );
    }

    Err(DaemonError::Process(
        "settlement quarantine recovery state was ambiguous".into(),
    ))
}

fn restore_exact_source_ref_quarantine_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
) -> Result<WorktreeAdminIdentity> {
    if let Ok(before) =
        prove_moved_worktree_exact_locked(origin, original_root, root, source_ref, expected_oid)
    {
        require_reacquirable_ref_lock_locked(origin, source_ref, expected_oid)?;
        let after = prove_moved_worktree_exact_locked(
            origin,
            original_root,
            root,
            source_ref,
            expected_oid,
        )?;
        require_same_worktree_admin_identity(&before, &after)?;
        return Ok(after);
    }

    let before =
        prove_detached_exact_source_ref_quarantine_locked(origin, source_ref, root, expected_oid)?;
    #[cfg(any(test, feature = "test-seam"))]
    run_atomic_ref_pre_spawn_test_hook();
    let transaction = format!("start\nverify {source_ref} {expected_oid}\nprepare\ncommit\n");
    reattach_detached_quarantine_under_source_ref_lock_locked(
        origin,
        original_root,
        root,
        source_ref,
        expected_oid,
        &before,
        &transaction,
    )
}

#[allow(clippy::too_many_arguments)]
fn reattach_detached_quarantine_under_source_ref_lock_locked(
    origin: &Path,
    original_root: &Path,
    root: &Path,
    source_ref: &str,
    expected_oid: &str,
    before: &WorktreeAdminIdentity,
    transaction: &str,
) -> Result<WorktreeAdminIdentity> {
    let steps = settlement_reattach_hook_directory()?;
    let admin_text = before.admin_directory.to_str().ok_or_else(|| {
        DaemonError::InvalidParam("settlement worktree admin directory is not UTF-8".into())
    })?;
    let execution = {
        let config_guard = SettlementConfigGuard::acquire(origin)?;
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(origin);
        harden_settlement_transaction(&mut command)?;
        let section = ref_lock_section(
            &steps,
            &command,
            &[
                ("SEED_SETTLEMENT_ADMIN_DIR", admin_text),
                ("SEED_SETTLEMENT_SOURCE_REF", source_ref),
                ("SEED_SETTLEMENT_SOURCE_OID", expected_oid),
            ],
        )?;
        #[cfg(test)]
        run_settlement_config_race_test_hook();
        config_guard.verify_unchanged("before Git execution")?;
        let execution = capture_bounded_ref_lock_section(
            command,
            "atomically restore source ref and reattach quarantine",
            transaction,
            section,
        );
        config_guard.verify_unchanged("during Git execution")?;
        execution
    };
    #[cfg(any(test, feature = "test-seam"))]
    let execution = RESTORE_REATTACH_LOST_ACK_TEST.with(|slot| {
        if slot.get() && matches!(&execution, Ok(output) if output.status.success()) {
            slot.set(false);
            Err(DaemonError::Process(
                "injected source restoration acknowledgement loss".into(),
            ))
        } else {
            execution
        }
    });
    let postcondition =
        prove_moved_worktree_exact_locked(origin, original_root, root, source_ref, expected_oid)
            .and_then(|after| {
                require_same_worktree_admin_identity(before, &after)?;
                Ok(after)
            });
    match postcondition {
        // The exact final state is authoritative after a lost transaction ack.
        Ok(_) => {
            require_acknowledged_or_reacquirable_ref_lock_locked(
                origin,
                source_ref,
                expected_oid,
                &execution,
            )?;
            let final_after = prove_moved_worktree_exact_locked(
                origin,
                original_root,
                root,
                source_ref,
                expected_oid,
            )?;
            require_same_worktree_admin_identity(before, &final_after)?;
            Ok(final_after)
        }
        Err(post_error) => match execution {
            Err(error) => Err(error),
            Ok(output) if !output.status.success() => Err(DaemonError::Process(
                "atomic source restoration/quarantine reattach refused".into(),
            )),
            Ok(_) => Err(post_error),
        },
    }
}

fn require_same_worktree_admin_identity(
    before: &WorktreeAdminIdentity,
    after: &WorktreeAdminIdentity,
) -> Result<()> {
    if before != after {
        return Err(DaemonError::Process(
            "settlement worktree identity changed during recovery".into(),
        ));
    }
    Ok(())
}

fn settlement_reference_hook_directory() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("rsi-settlement-ref-hooks-")
        .tempdir()
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to create settlement reference-hook directory: {error}"
            ))
        })?;
    let hook = directory.path().join("reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
while IFS= read -r ignored; do :; done
if [ "$#" -ne 1 ] || [ "$1" != prepared ]; then
    exit 0
fi
check_direct_exact_ref() {
    ref=$1
    expected=$2
    if git symbolic-ref -q "$ref" >/dev/null 2>&1; then
        return 1
    fi
    actual=$(git rev-parse --verify "${ref}^{commit}") || return 1
    [ "$actual" = "$expected" ]
}
check_direct_exact_ref "$SEED_SETTLEMENT_TARGET_REF" "$SEED_SETTLEMENT_TARGET_OID"
check_direct_exact_ref "$SEED_SETTLEMENT_SOURCE_REF" "$SEED_SETTLEMENT_SOURCE_OID"
"#,
    )
    .map_err(|error| {
        DaemonError::Process(format!(
            "failed to write settlement reference hook: {error}"
        ))
    })?;
    let mut permissions = std::fs::metadata(&hook)
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to inspect settlement reference hook: {error}"
            ))
        })?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook, permissions).map_err(|error| {
        DaemonError::Process(format!(
            "failed to make settlement reference hook executable: {error}"
        ))
    })?;
    Ok(directory)
}

fn settlement_live_ref_removal_hook_directory() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("rsi-settlement-live-remove-hooks-")
        .tempdir()
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to create settlement removal-hook directory: {error}"
            ))
        })?;
    let hook = directory.path().join("reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
while IFS= read -r ignored; do :; done
if [ "$#" -ne 1 ] || [ "$1" != prepared ]; then
    exit 0
fi
if git symbolic-ref -q "$SEED_SETTLEMENT_SOURCE_REF" >/dev/null 2>&1; then
    exit 1
fi
actual=$(git rev-parse --verify "${SEED_SETTLEMENT_SOURCE_REF}^{commit}") || exit 1
[ "$actual" = "$SEED_SETTLEMENT_SOURCE_OID" ]
git -c core.hooksPath=/dev/null -C "$SEED_SETTLEMENT_ORIGIN" \
    worktree remove "$SEED_SETTLEMENT_QUARANTINE_ROOT"
[ ! -e "$SEED_SETTLEMENT_QUARANTINE_ROOT" ]
[ ! -L "$SEED_SETTLEMENT_QUARANTINE_ROOT" ]
"#,
    )
    .map_err(|error| {
        DaemonError::Process(format!("failed to write settlement removal hook: {error}"))
    })?;
    let mut permissions = std::fs::metadata(&hook)
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to inspect settlement removal hook: {error}"
            ))
        })?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook, permissions).map_err(|error| {
        DaemonError::Process(format!(
            "failed to make settlement removal hook executable: {error}"
        ))
    })?;
    Ok(directory)
}

fn settlement_stale_registration_removal_hook_directory() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("rsi-settlement-stale-hooks-")
        .tempdir()
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to create settlement removal-hook directory: {error}"
            ))
        })?;
    let hook = directory.path().join("reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
while IFS= read -r ignored; do :; done
if [ "$#" -ne 1 ] || [ "$1" != prepared ]; then
    exit 0
fi
# The whole stale-registration proof is repeated here, with the source ref
# locked and immediately before the one deletion: nothing in the admin
# directory is covered by that lock, so every field the daemon observed before
# taking it (#2147) is re-proved. Any drift refuses and preserves the directory.
admin=$SEED_SETTLEMENT_ADMIN_DIR
registry=$SEED_SETTLEMENT_ADMIN_REGISTRY
root=$SEED_SETTLEMENT_QUARANTINE_ROOT
original=$SEED_SETTLEMENT_ORIGINAL_ROOT
if git symbolic-ref -q "$SEED_SETTLEMENT_SOURCE_REF" >/dev/null 2>&1; then
    exit 1
fi
actual=$(git rev-parse --verify "${SEED_SETTLEMENT_SOURCE_REF}^{commit}") || exit 1
[ "$actual" = "$SEED_SETTLEMENT_SOURCE_OID" ]
[ ! -e "$root" ]
[ ! -L "$root" ]
[ ! -e "$original" ]
[ ! -L "$original" ]
[ -d "$admin" ]
[ ! -L "$admin" ]
[ "$(dirname -- "$admin")" = "$registry" ]
[ "$(basename -- "$admin")" = "$SEED_SETTLEMENT_ADMIN_ID" ]
[ ! -e "$admin/locked" ]
[ ! -L "$admin/locked" ]
for name in gitdir HEAD commondir; do
    if [ -z "$(find "$admin/$name" -type f -links 1 -print 2>/dev/null)" ]; then
        exit 1
    fi
done
pointer=$(cat -- "$admin/gitdir")
[ "$pointer" = "$root/.git" ]
head=$(cat -- "$admin/HEAD")
if [ "$head" != "ref: $SEED_SETTLEMENT_SOURCE_REF" ] && [ "$head" != "$SEED_SETTLEMENT_SOURCE_OID" ]; then
    exit 1
fi
commondir=$(cat -- "$admin/commondir")
case "$commondir" in
    /*) common_target=$commondir ;;
    *) common_target=$admin/$commondir ;;
esac
resolved=$(cd -- "$common_target" 2>/dev/null && pwd -P) || exit 1
[ "$resolved" = "$SEED_SETTLEMENT_COMMON_DIR" ]
claims=0
for entry in "$registry"/* "$registry"/.[!.]* "$registry"/..?*; do
    [ -d "$entry" ] || continue
    [ ! -L "$entry" ] || continue
    [ -f "$entry/gitdir" ] || continue
    [ ! -L "$entry/gitdir" ] || continue
    claimed=$(cat -- "$entry/gitdir" 2>/dev/null) || continue
    if [ "$claimed" = "$original/.git" ]; then
        exit 1
    fi
    if [ "$claimed" = "$root/.git" ]; then
        claims=$((claims + 1))
        if [ "$entry" != "$admin" ]; then
            exit 1
        fi
    fi
done
[ "$claims" -eq 1 ]
rm -r -- "$admin"
"#,
    )
    .map_err(|error| {
        DaemonError::Process(format!("failed to write settlement removal hook: {error}"))
    })?;
    let mut permissions = std::fs::metadata(&hook)
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to inspect settlement removal hook: {error}"
            ))
        })?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook, permissions).map_err(|error| {
        DaemonError::Process(format!(
            "failed to make settlement removal hook executable: {error}"
        ))
    })?;
    Ok(directory)
}

fn settlement_missing_ref_removal_hook_directory() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("rsi-settlement-remove-hooks-")
        .tempdir()
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to create settlement removal-hook directory: {error}"
            ))
        })?;
    let hook = directory.path().join("reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
while IFS= read -r ignored; do :; done
if [ "$#" -ne 1 ] || [ "$1" != prepared ]; then
    exit 0
fi
restore_symbolic_head() {
    if [ -d "$SEED_SETTLEMENT_ADMIN_DIR" ]; then
        git -c core.hooksPath=/dev/null --git-dir="$SEED_SETTLEMENT_ADMIN_DIR" \
            symbolic-ref HEAD "$SEED_SETTLEMENT_SOURCE_REF" >/dev/null 2>&1 || :
    fi
}
trap restore_symbolic_head EXIT HUP INT TERM
git -c core.hooksPath=/dev/null --git-dir="$SEED_SETTLEMENT_ADMIN_DIR" \
    update-ref --no-deref HEAD "$SEED_SETTLEMENT_SOURCE_OID"
git -c core.hooksPath=/dev/null -C "$SEED_SETTLEMENT_ORIGIN" \
    worktree remove "$SEED_SETTLEMENT_QUARANTINE_ROOT"
trap - EXIT HUP INT TERM
"#,
    )
    .map_err(|error| {
        DaemonError::Process(format!("failed to write settlement removal hook: {error}"))
    })?;
    let mut permissions = std::fs::metadata(&hook)
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to inspect settlement removal hook: {error}"
            ))
        })?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook, permissions).map_err(|error| {
        DaemonError::Process(format!(
            "failed to make settlement removal hook executable: {error}"
        ))
    })?;
    Ok(directory)
}

fn settlement_reattach_hook_directory() -> Result<tempfile::TempDir> {
    let directory = tempfile::Builder::new()
        .prefix("rsi-settlement-reattach-hooks-")
        .tempdir()
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to create settlement reattach-hook directory: {error}"
            ))
        })?;
    let hook = directory.path().join("reference-transaction");
    std::fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
while IFS= read -r ignored; do :; done
if [ "$#" -ne 1 ] || [ "$1" != prepared ]; then
    exit 0
fi
if git -c core.hooksPath=/dev/null --git-dir="$SEED_SETTLEMENT_ADMIN_DIR" \
    symbolic-ref -q HEAD >/dev/null 2>&1; then
    exit 1
fi
actual=$(git -c core.hooksPath=/dev/null --git-dir="$SEED_SETTLEMENT_ADMIN_DIR" \
    rev-parse --verify 'HEAD^{commit}')
[ "$actual" = "$SEED_SETTLEMENT_SOURCE_OID" ]
git -c core.hooksPath=/dev/null --git-dir="$SEED_SETTLEMENT_ADMIN_DIR" \
    symbolic-ref HEAD "$SEED_SETTLEMENT_SOURCE_REF"
"#,
    )
    .map_err(|error| {
        DaemonError::Process(format!("failed to write settlement reattach hook: {error}"))
    })?;
    let mut permissions = std::fs::metadata(&hook)
        .map_err(|error| {
            DaemonError::Process(format!(
                "failed to inspect settlement reattach hook: {error}"
            ))
        })?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&hook, permissions).map_err(|error| {
        DaemonError::Process(format!(
            "failed to make settlement reattach hook executable: {error}"
        ))
    })?;
    Ok(directory)
}

#[cfg(any(test, feature = "test-seam"))]
pub fn set_atomic_ref_pre_spawn_test_hook(hook: impl FnOnce() + 'static) {
    ATOMIC_REF_PRE_SPAWN_TEST_HOOK.with(|slot| {
        assert!(
            slot.borrow_mut().replace(Box::new(hook)).is_none(),
            "atomic-ref test hook is already armed on this thread"
        );
    });
}

#[cfg(any(test, feature = "test-seam"))]
#[cfg(test)]
#[cfg(target_os = "linux")]
fn inject_worktree_remove_lost_ack() {
    WORKTREE_REMOVE_LOST_ACK_TEST.with(|slot| {
        assert!(
            !slot.replace(true),
            "worktree removal lost ack already armed"
        );
    });
}

#[cfg(any(test, feature = "test-seam"))]
#[cfg(test)]
#[cfg(target_os = "linux")]
fn inject_restore_reattach_lost_ack() {
    RESTORE_REATTACH_LOST_ACK_TEST.with(|slot| {
        assert!(
            !slot.replace(true),
            "restore/reattach lost ack already armed"
        );
    });
}

#[cfg(any(test, feature = "test-seam"))]
fn run_atomic_ref_pre_spawn_test_hook() {
    ATOMIC_REF_PRE_SPAWN_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(any(test, feature = "test-seam"))]
#[cfg(test)]
fn set_direct_ref_empty_lookup_test_hook(hook: impl FnOnce() + 'static) {
    DIRECT_REF_EMPTY_LOOKUP_TEST_HOOK.with(|slot| {
        assert!(
            slot.borrow_mut().replace(Box::new(hook)).is_none(),
            "direct-ref empty-lookup test hook is already armed on this thread"
        );
    });
}

#[cfg(any(test, feature = "test-seam"))]
fn run_direct_ref_empty_lookup_test_hook() {
    DIRECT_REF_EMPTY_LOOKUP_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

fn require_direct_ref_at(
    origin: &Path,
    reference: &str,
    expected_oid: &str,
    role: &str,
) -> Result<()> {
    match observe_direct_ref_locked(origin, reference)? {
        DirectRefObservation::Commit(actual) if actual == expected_oid => Ok(()),
        DirectRefObservation::Commit(_) => Err(DaemonError::Process(format!(
            "settlement {role} ref changed from its expected object id"
        ))),
        DirectRefObservation::Symbolic => Err(DaemonError::InvalidParam(format!(
            "settlement {role} ref is symbolic"
        ))),
        DirectRefObservation::Missing => Err(DaemonError::Process(format!(
            "settlement {role} ref is missing"
        ))),
        DirectRefObservation::NonCommit => Err(DaemonError::InvalidParam(format!(
            "settlement {role} ref is not a commit"
        ))),
    }
}

fn validate_transaction_ref(reference: &str, role: &str) -> Result<()> {
    if !reference.starts_with("refs/heads/")
        || reference.len() <= "refs/heads/".len()
        || reference.len() > 4096
        || reference
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(DaemonError::InvalidParam(format!(
            "settlement {role} ref is not a bounded local branch ref"
        )));
    }
    Ok(())
}

pub fn repository_identity_path(origin: &Path) -> Result<PathBuf> {
    let common = run_git_text(
        origin,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "resolve repository identity",
    )?;
    std::fs::canonicalize(common).map_err(|_| {
        DaemonError::InvalidParam("repository identity is unavailable or noncanonical".into())
    })
}

fn list_worktrees_locked(origin: &Path) -> Result<Vec<RegisteredWorktree>> {
    list_worktrees_with_limit_locked(origin, MAX_GIT_WORKTREE_ENTRIES)
}

/// Return only live, exact canonical Git registrations from this repository.
/// Call from a blocking lane: each path needs filesystem and Git verification.
pub fn discover_registered_worktree_roots(
    origin: &Path,
    max_entries: usize,
    excluded_roots: &HashSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let expected_common = repository_identity_path(origin)?;
    let entries = list_worktrees_with_limit_locked(origin, max_entries)?;
    let mut seen = HashSet::new();
    let mut roots = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.prunable || !entry.root.is_absolute() {
            continue;
        }
        let Ok(canonical) = std::fs::canonicalize(&entry.root) else {
            continue;
        };
        // A listed symlink (including a symlink in an ancestor) is not an
        // exact worktree root. Containment must never rely on its spelling.
        if canonical != entry.root || !canonical.is_dir() {
            continue;
        }
        if !seen.insert(canonical.clone()) {
            return Err(DaemonError::InvalidParam(
                "Git worktree list contains duplicate canonical roots".into(),
            ));
        }
        // An RSI custody root keeps its custody-derived Codegraph identity even
        // when its owning session is terminal. Skip it before the per-root Git
        // probe, which would otherwise repeat for every historical sandbox.
        if excluded_roots.contains(&canonical) {
            continue;
        }
        if repository_identity_path(&canonical).ok().as_ref() != Some(&expected_common) {
            continue;
        }
        roots.push(canonical);
    }
    Ok(roots)
}

fn list_worktrees_with_limit_locked(
    origin: &Path,
    max_entries: usize,
) -> Result<Vec<RegisteredWorktree>> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(origin);
    let mut parser = WorktreeListParser::new(max_entries.min(MAX_GIT_WORKTREE_ENTRIES));
    run_bounded_records_with_limits(
        &mut command,
        None,
        b'\0',
        true,
        "list worktrees",
        ProcessLimits::worktree_list(),
        &mut |record| parser.consume(record),
    )?;
    parser.finish()
}

struct WorktreeListParser {
    entries: Vec<RegisteredWorktree>,
    current: Option<RegisteredWorktree>,
    max_entries: usize,
}

impl WorktreeListParser {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            current: None,
            max_entries,
        }
    }

    fn consume(&mut self, record: &[u8]) -> Result<()> {
        let record = record.strip_suffix(b"\0").ok_or_else(|| {
            DaemonError::Process("Git worktree list returned an unterminated record".into())
        })?;
        if record.is_empty() {
            let entry = self.current.take().ok_or_else(|| {
                DaemonError::Process("Git worktree list returned an empty entry".into())
            })?;
            if self.entries.len() == self.max_entries {
                return Err(DaemonError::Process(
                    "Git worktree list entry count exceeded bound".into(),
                ));
            }
            self.entries.push(entry);
            return Ok(());
        }
        if let Some(path) = record.strip_prefix(b"worktree ") {
            if path.is_empty() || self.current.is_some() {
                return Err(DaemonError::Process(
                    "Git worktree list returned an ambiguous worktree entry".into(),
                ));
            }
            self.current = Some(RegisteredWorktree {
                root: PathBuf::from(OsString::from_vec(path.to_vec())),
                head: None,
                branch: None,
                prunable: false,
                locked: None,
            });
            return Ok(());
        }
        let entry = self.current.as_mut().ok_or_else(|| {
            DaemonError::Process("Git worktree list field preceded its worktree path".into())
        })?;
        if let Some(head) = record.strip_prefix(b"HEAD ") {
            if entry.head.is_some() {
                return Err(DaemonError::Process(
                    "Git worktree list returned duplicate HEAD fields".into(),
                ));
            }
            entry.head = Some(decode_worktree_field(head, "HEAD")?);
        } else if let Some(branch) = record.strip_prefix(b"branch ") {
            if entry.branch.is_some() {
                return Err(DaemonError::Process(
                    "Git worktree list returned duplicate branch fields".into(),
                ));
            }
            entry.branch = Some(decode_worktree_field(branch, "branch")?);
        } else if record == b"prunable" || record.starts_with(b"prunable ") {
            entry.prunable = true;
        } else if record == b"locked" {
            entry.locked = Some(String::new());
        } else if let Some(reason) = record.strip_prefix(b"locked ") {
            entry.locked = Some(String::from_utf8_lossy(reason).into_owned());
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<RegisteredWorktree>> {
        if self.current.is_some() {
            return Err(DaemonError::Process(
                "Git worktree list ended before its entry separator".into(),
            ));
        }
        Ok(self.entries)
    }
}

fn run_git_text(cwd: &Path, args: &[&str], label: &str) -> Result<String> {
    let output = run_git_raw(cwd, args, label)?;
    if !output.status.success() {
        return Err(DaemonError::Process(format!("Git {label} failed")));
    }
    decode_git_text(&output.stdout, label)
}

fn run_git_bytes(cwd: &Path, args: &[&str], label: &str) -> Result<Vec<u8>> {
    let output = run_git_raw(cwd, args, label)?;
    if !output.status.success() {
        return Err(DaemonError::Process(format!("Git {label} failed")));
    }
    Ok(output.stdout)
}

fn run_git_raw(cwd: &Path, args: &[&str], label: &str) -> Result<std::process::Output> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(cwd);
    capture_bounded(command, label)
}

pub(super) fn harden_linked_removal(command: &mut Command, root: &Path) -> Result<()> {
    rsid_core::sandbox_git::harden_linked_worktree_removal(command, root).map_err(|why| {
        DaemonError::Process(format!("worktree removal refused before Git ran: {why}"))
    })
}

#[cfg(test)]
thread_local! {
    static SETTLEMENT_CONFIG_RACE_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-other-04")
))]
fn set_settlement_config_race_test_hook(hook: impl FnOnce() + 'static) {
    SETTLEMENT_CONFIG_RACE_TEST_HOOK.with(|slot| {
        assert!(
            slot.borrow_mut().replace(Box::new(hook)).is_none(),
            "settlement-config race test hook is already armed on this thread"
        );
    });
}

#[cfg(test)]
fn run_settlement_config_race_test_hook() {
    SETTLEMENT_CONFIG_RACE_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

// #1624: Apple Git 2.54 lacks event-wide hook.<event>.enabled=false, so disarm repo-configured hooks by friendly name fail-closed too.
fn harden_settlement_transaction(command: &mut Command) -> Result<()> {
    rsid_core::sandbox_git::harden_command_checked(command).map_err(|why| {
        DaemonError::Process(format!(
            "settlement transaction refused before Git ran: {why}"
        ))
    })?;
    rsid_core::sandbox_git::disarm_worker_exec(command).map_err(|why| {
        DaemonError::Process(format!(
            "settlement transaction refused before Git ran: {why}"
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SettlementConfigFileStamp {
    Missing,
    Present {
        is_symlink: bool,
        link_dev: u64,
        link_ino: u64,
        dev: u64,
        ino: u64,
        len: u64,
        modified: Option<SystemTime>,
        content_sha256: [u8; 32],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettlementConfigSnapshot {
    listing_sha256: [u8; 32],
    files: BTreeMap<PathBuf, SettlementConfigFileStamp>,
}

struct SettlementConfigLocks {
    paths: Vec<PathBuf>,
}

impl SettlementConfigLocks {
    fn acquire(lock_paths: &[PathBuf]) -> Result<Self> {
        let mut guard = Self {
            paths: Vec::with_capacity(lock_paths.len()),
        };
        for path in lock_paths {
            if guard.paths.contains(path) {
                continue;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|error| {
                    DaemonError::Process(format!(
                        "settlement repository config lock refused before Git ran ({}): {error}",
                        path.display()
                    ))
                })?;
            guard.paths.push(path.clone());
        }
        Ok(guard)
    }
}

impl Drop for SettlementConfigLocks {
    fn drop(&mut self) {
        for path in self.paths.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

// #1626: hold Git's config lockfiles and pin the observed config snapshot so no hook.<name>.command can race between disarm_worker_exec and Git execution on Git 2.54-2.55.
struct SettlementConfigGuard {
    origin: PathBuf,
    common_dir: PathBuf,
    git_dir: PathBuf,
    _locks: SettlementConfigLocks,
    snapshot: SettlementConfigSnapshot,
}

impl SettlementConfigGuard {
    fn acquire(origin: &Path) -> Result<Self> {
        let (common_dir, git_dir) = resolve_settlement_git_dirs(origin)?;
        let lock_paths = [
            common_dir.join("config.lock"),
            git_dir.join("config.worktree.lock"),
        ];
        let locks = SettlementConfigLocks::acquire(&lock_paths)?;
        let snapshot = capture_settlement_config_snapshot(origin, &common_dir, &git_dir)?;
        Ok(Self {
            origin: origin.to_path_buf(),
            common_dir,
            git_dir,
            _locks: locks,
            snapshot,
        })
    }

    fn verify_unchanged(&self, stage: &str) -> Result<()> {
        let fresh =
            capture_settlement_config_snapshot(&self.origin, &self.common_dir, &self.git_dir)?;
        if fresh != self.snapshot {
            return Err(DaemonError::Process(format!(
                "settlement repository config changed {stage}"
            )));
        }
        Ok(())
    }
}

fn resolve_settlement_git_dirs(origin: &Path) -> Result<(PathBuf, PathBuf)> {
    let text = run_git_text(
        origin,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
        ],
        "resolve settlement config directories",
    )?;
    let mut lines = text.lines();
    let common = lines.next().ok_or_else(|| {
        DaemonError::InvalidParam("settlement repository common dir is missing".into())
    })?;
    let git_dir = lines.next().ok_or_else(|| {
        DaemonError::InvalidParam("settlement repository git dir is missing".into())
    })?;
    if lines.next().is_some() {
        return Err(DaemonError::InvalidParam(
            "settlement repository directory resolution was ambiguous".into(),
        ));
    }
    let common = std::fs::canonicalize(common).map_err(|_| {
        DaemonError::InvalidParam("settlement repository common dir is noncanonical".into())
    })?;
    let git_dir = std::fs::canonicalize(git_dir).map_err(|_| {
        DaemonError::InvalidParam("settlement repository git dir is noncanonical".into())
    })?;
    Ok((common, git_dir))
}

fn stamp_settlement_config_file(path: &Path) -> Result<SettlementConfigFileStamp> {
    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SettlementConfigFileStamp::Missing);
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "settlement config inspection failed ({}): {error}",
                path.display()
            )));
        }
    };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SettlementConfigFileStamp::Missing);
        }
        Err(error) => {
            return Err(DaemonError::Process(format!(
                "settlement config open failed ({}): {error}",
                path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|error| {
        DaemonError::Process(format!(
            "settlement config metadata failed ({}): {error}",
            path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(DaemonError::Process(format!(
            "settlement config is not a regular file ({})",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SETTLEMENT_CONFIG_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            DaemonError::Process(format!(
                "settlement config read failed ({}): {error}",
                path.display()
            ))
        })?;
    if bytes.len() > MAX_SETTLEMENT_CONFIG_FILE_BYTES {
        return Err(DaemonError::Process(format!(
            "settlement config exceeded size bound ({})",
            path.display()
        )));
    }
    let mut digest = Sha256::new();
    digest.update(&bytes);
    Ok(SettlementConfigFileStamp::Present {
        is_symlink: lmeta.file_type().is_symlink(),
        link_dev: lmeta.dev(),
        link_ino: lmeta.ino(),
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        modified: meta.modified().ok(),
        content_sha256: digest.finalize().into(),
    })
}

fn capture_settlement_config_snapshot(
    origin: &Path,
    common_dir: &Path,
    git_dir: &Path,
) -> Result<SettlementConfigSnapshot> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["config", "--list", "--show-scope", "--show-origin", "-z"])
        .current_dir(origin);
    let output = capture_bounded_with_limits(
        &mut command,
        "snapshot settlement repository config",
        None,
        ProcessLimits {
            max_stdout_bytes: MAX_SETTLEMENT_CONFIG_LISTING_BYTES,
            ..ProcessLimits::default()
        },
    )?;
    if !output.status.success() {
        return Err(DaemonError::Process(
            "Git snapshot settlement repository config failed".into(),
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| {
        DaemonError::Process("settlement repository config listing is not UTF-8".into())
    })?;
    let mut listing_digest = Sha256::new();
    listing_digest.update(b"rsi-settlement-config-v1\0");
    let mut tracked = BTreeSet::new();
    tracked.insert(common_dir.join("config"));
    tracked.insert(git_dir.join("config.worktree"));
    let mut fields = text.split('\0');
    loop {
        let Some(scope) = fields.next() else {
            break;
        };
        if scope.is_empty() {
            if fields.next().is_some() {
                return Err(DaemonError::Process(
                    "settlement repository config listing had an empty scope".into(),
                ));
            }
            break;
        }
        let (Some(origin_spec), Some(entry)) = (fields.next(), fields.next()) else {
            return Err(DaemonError::Process(
                "settlement repository config listing ended mid-entry".into(),
            ));
        };
        if scope == "command" {
            continue;
        }
        listing_digest.update(scope.as_bytes());
        listing_digest.update(b"\0");
        listing_digest.update(origin_spec.as_bytes());
        listing_digest.update(b"\0");
        listing_digest.update(entry.as_bytes());
        listing_digest.update(b"\0");
        if let Some(raw_path) = origin_spec.strip_prefix("file:") {
            let path = Path::new(raw_path);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                origin.join(path)
            };
            if resolved != Path::new("/dev/null") {
                tracked.insert(resolved);
            }
        }
    }
    let mut files = BTreeMap::new();
    for path in tracked {
        let stamp = stamp_settlement_config_file(&path)?;
        files.insert(path, stamp);
    }
    Ok(SettlementConfigSnapshot {
        listing_sha256: listing_digest.finalize().into(),
        files,
    })
}

fn run_linked_removal(
    origin: &Path,
    root: &Path,
    root_text: &str,
    label: &str,
) -> Result<std::process::Output> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["worktree", "remove", root_text])
        .current_dir(origin);
    harden_linked_removal(&mut command, root)?;
    capture_bounded(command, label)
}

fn inspect_index_visibility_locked(cwd: &Path) -> Result<(bool, String)> {
    inspect_index_visibility_with(WorktreeGit::Discover(cwd).command())
}

fn inspect_index_visibility_with(mut command: Command) -> Result<(bool, String)> {
    let root = command.get_current_dir().map(Path::to_path_buf);
    command.args(["-c", "core.fsmonitor=false", "ls-files", "-v", "-z"]);
    let mut digest = Sha256::new();
    digest.update(b"rsi-index-visibility-v1\0");
    let mut safe = true;
    run_bounded_records(
        command,
        None,
        b'\0',
        true,
        "inspect worktree index visibility",
        &mut |record| {
            if record.len() < 3 || record.last() != Some(&b'\0') {
                return Err(DaemonError::Process(
                    "Git index visibility returned a malformed record".into(),
                ));
            }
            let tag = record[0];
            safe &= !index_tag_hides_edit(tag, root.as_deref(), &record[2..record.len() - 1]);
            digest.update(record);
            Ok(())
        },
    )?;
    let digest = format!("sha256:{}", hex::encode(digest.finalize()));
    Ok((safe, digest))
}

fn capture_bounded(mut command: Command, label: &str) -> Result<std::process::Output> {
    capture_bounded_with_limits(&mut command, label, None, ProcessLimits::default())
}

/// Run one caller-built command (a networked Git call such as the archived
/// sandbox purge's preservation push) under the same process-group
/// containment and output bounds as every store Git call, with its own wall
/// deadline. Portable: it needs no GNU `timeout`, which macOS lacks (hub
/// #3055 part 2). A deadline or bound overrun is an error after the group is
/// killed and reaped.
///
/// # Errors
/// The command cannot start, overruns `timeout` or exceeds an output bound.
pub fn capture_command_bounded_for(
    mut command: Command,
    label: &str,
    timeout: Duration,
) -> Result<std::process::Output> {
    capture_bounded_with_limits(
        &mut command,
        label,
        None,
        ProcessLimits {
            execution_timeout: timeout,
            ..ProcessLimits::default()
        },
    )
}

/// Like [`capture_command_bounded_for`], but the child may call `setsid`/`setpgid`: it is put in its own
/// process group without the inherited seccomp filter that denies both. Use it for a tool that starts
/// helpers with their own session (Docker's `ssh://` connection helper does), never for a Git call.
/// The group is killed and reaped at the deadline (and whenever the leader exits or a bound trips) and the
/// drains stay bounded. On Linux a descendant that escaped the group with `setsid` is killed too (#3900):
/// the command's environment carries a unique marker, the leader is a child subreaper, and an
/// `EscapeSweep` SIGKILLs every live marked or descended process. On macOS the same marker is read
/// from each process's environment and a process is signalled only as the incarnation read (#7310).
/// Elsewhere the group kill is the only containment.
///
/// # Errors
/// The command cannot start, overruns `timeout` or exceeds an output bound.
pub fn capture_command_bounded_group_for(
    mut command: Command,
    label: &str,
    timeout: Duration,
) -> Result<std::process::Output> {
    capture_bounded_with_limits(
        &mut command,
        label,
        None,
        ProcessLimits {
            execution_timeout: timeout,
            containment: ProcessContainment::Group,
            ..ProcessLimits::default()
        },
    )
}

fn capture_bounded_with_input(
    mut command: Command,
    label: &str,
    input: &[u8],
) -> Result<std::process::Output> {
    capture_bounded_with_limits(&mut command, label, Some(input), ProcessLimits::default())
}

// #9488: the daemon runs its own `prepared` step between git's `prepare: ok` and its `commit`, so git itself runs no hook.
fn ref_lock_section(
    steps: &tempfile::TempDir,
    git: &Command,
    variables: &[(&str, &str)],
) -> Result<Command> {
    let mut section = Command::new(steps.path().join("reference-transaction"));
    section.arg("prepared");
    if let Some(dir) = git.get_current_dir() {
        section.current_dir(dir);
    }
    for (key, value) in
        rsid_core::sandbox_git::hook_environment(git).map_err(DaemonError::Process)?
    {
        match value {
            Some(value) => section.env(key, value),
            None => section.env_remove(key),
        };
    }
    for (key, value) in variables {
        section.env(key, value);
    }
    Ok(section)
}

struct RefLockSection<'a> {
    stdout: Vec<u8>,
    section: Option<Command>,
    outcome: Option<Result<std::process::Output>>,
    label: &'a str,
}

fn acknowledged(stdout: &[u8], line: &str) -> bool {
    stdout
        .split(|byte| *byte == b'\n')
        .any(|ack| ack == line.as_bytes())
}

impl OutputSink for RefLockSection<'_> {
    fn push(&mut self, bytes: &[u8], _label: &str) -> Result<()> {
        self.stdout.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self, _label: &str) -> Result<()> {
        Ok(())
    }

    fn reply(&mut self, stdin: std::os::fd::RawFd) -> Result<StdinReply> {
        if self.outcome.is_some() {
            return Ok(StdinReply::Close);
        }
        if !acknowledged(&self.stdout, "prepare: ok") {
            return Ok(StdinReply::Wait);
        }
        let Some(mut section) = self.section.take() else {
            return Ok(StdinReply::Close);
        };
        hold_open_across_exec(&mut section, stdin);
        let mut stdout = CaptureSink::default();
        let outcome = run_bounded_process(
            &mut section,
            None,
            self.label,
            ProcessLimits::default(),
            &mut stdout,
        )
        .map(|result| std::process::Output {
            status: result.status,
            stdout: stdout.bytes,
            stderr: result.stderr,
        });
        let verdict: &[u8] = if matches!(&outcome, Ok(output) if output.status.success()) {
            b"commit\n"
        } else {
            b"abort\n"
        };
        self.outcome = Some(outcome);
        Ok(StdinReply::Send(verdict.to_vec()))
    }
}

// #9488: the section holds git's stdin open, so git keeps its locks until the section ends even if the daemon dies.
fn hold_open_across_exec(command: &mut Command, descriptor: std::os::fd::RawFd) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: fcntl is async-signal-safe, and the parent keeps the descriptor open until the child has exec'd.
    unsafe {
        command.pre_exec(move || {
            if nix::libc::fcntl(descriptor, nix::libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

// #9488: `transaction` is `start`, its updates, `prepare`, `commit`; `section` runs while git holds the prepared locks.
fn capture_bounded_ref_lock_section(
    mut command: Command,
    label: &str,
    transaction: &str,
    section: Command,
) -> Result<std::process::Output> {
    let updates = transaction
        .strip_prefix("start\n")
        .and_then(|rest| rest.strip_suffix("prepare\ncommit\n"))
        .ok_or_else(|| {
            DaemonError::InvalidParam(format!("Git {label} is not one prepared transaction"))
        })?;
    let input = format!("start\n{updates}prepare\n");
    let mut sink = RefLockSection {
        stdout: Vec::new(),
        section: Some(section),
        outcome: None,
        label,
    };
    let result = run_bounded_process(
        &mut command,
        Some(input.as_bytes()),
        label,
        ProcessLimits::default(),
        &mut sink,
    )?;
    let git = std::process::Output {
        status: result.status,
        stdout: std::mem::take(&mut sink.stdout),
        stderr: result.stderr,
    };
    match sink.outcome.take() {
        None if git.status.success() => Err(DaemonError::Process(format!(
            "Git {label} ended its transaction unprepared"
        ))),
        None => Ok(git),
        Some(section) => {
            let section = section?;
            if !section.status.success() || !git.status.success() {
                return Ok(if section.status.success() {
                    git
                } else {
                    section
                });
            }
            if acknowledged(&git.stdout, "commit: ok") {
                Ok(git)
            } else {
                Err(DaemonError::Process(format!(
                    "Git {label} did not acknowledge its commit"
                )))
            }
        }
    }
}

fn capture_bounded_with_limits(
    command: &mut Command,
    label: &str,
    input: Option<&[u8]>,
    limits: ProcessLimits,
) -> Result<std::process::Output> {
    let mut stdout = CaptureSink::default();
    let result = run_bounded_process(command, input, label, limits, &mut stdout)?;
    Ok(std::process::Output {
        status: result.status,
        stdout: stdout.bytes,
        stderr: result.stderr,
    })
}

pub fn run_bounded_records(
    mut command: Command,
    input: Option<&[u8]>,
    delimiter: u8,
    require_terminator: bool,
    label: &str,
    consume: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    run_bounded_records_with_limits(
        &mut command,
        input,
        delimiter,
        require_terminator,
        label,
        ProcessLimits::record_stream(),
        consume,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_bounded_records_with_limits(
    command: &mut Command,
    input: Option<&[u8]>,
    delimiter: u8,
    require_terminator: bool,
    label: &str,
    limits: ProcessLimits,
    consume: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut stdout = RecordSink {
        delimiter,
        require_terminator,
        max_record_bytes: limits.max_record_bytes,
        max_records: limits.max_records,
        records: 0,
        current: Vec::new(),
        consume,
    };
    let result = run_bounded_process(command, input, label, limits, &mut stdout)?;
    if !result.status.success() {
        return Err(DaemonError::Process(format!("Git {label} failed")));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct ProcessLimits {
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    // Only operations that can emit a diagnostic per historical object.
    stderr_tail: bool,
    max_record_bytes: usize,
    max_records: usize,
    max_stdin_bytes: usize,
    execution_timeout: Duration,
    post_exit_drain_timeout: Duration,
    containment: ProcessContainment,
}

impl Default for ProcessLimits {
    fn default() -> Self {
        Self {
            max_stdout_bytes: MAX_GIT_OUTPUT_BYTES,
            max_stderr_bytes: MAX_GIT_OUTPUT_BYTES,
            stderr_tail: false,
            max_record_bytes: MAX_GIT_RECORD_BYTES,
            max_records: MAX_GIT_STREAM_RECORDS,
            max_stdin_bytes: MAX_GIT_STDIN_BYTES,
            execution_timeout: GIT_EXECUTION_TIMEOUT,
            post_exit_drain_timeout: GIT_POST_EXIT_DRAIN_TIMEOUT,
            containment: ProcessContainment::GroupNoEscape,
        }
    }
}

impl ProcessLimits {
    fn record_stream() -> Self {
        Self {
            max_stdout_bytes: MAX_GIT_STREAM_BYTES,
            ..Self::default()
        }
    }

    fn worktree_list() -> Self {
        Self {
            max_stdout_bytes: MAX_GIT_WORKTREE_OUTPUT_BYTES,
            max_record_bytes: MAX_GIT_WORKTREE_RECORD_BYTES,
            max_records: MAX_GIT_WORKTREE_RECORDS,
            ..Self::default()
        }
    }
}

struct BoundedProcessResult {
    status: std::process::ExitStatus,
    stderr: Vec<u8>,
}

enum StdinReply {
    Close,
    Wait,
    Send(Vec<u8>),
}

trait OutputSink {
    fn push(&mut self, bytes: &[u8], label: &str) -> Result<()>;
    fn finish(&mut self, label: &str) -> Result<()>;
    // #9488: asked once all stdin is written; a conversing sink holds stdin open, or answers the output so far with more.
    fn reply(&mut self, _stdin: std::os::fd::RawFd) -> Result<StdinReply> {
        Ok(StdinReply::Close)
    }
}

#[derive(Default)]
struct CaptureSink {
    bytes: Vec<u8>,
}

impl OutputSink for CaptureSink {
    fn push(&mut self, bytes: &[u8], _label: &str) -> Result<()> {
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self, _label: &str) -> Result<()> {
        Ok(())
    }
}

// Keep the end of diagnostics in a ring, including a fatal error after
// thousands of warnings. The normal runner still rejects excess output.
#[derive(Default)]
struct Diagnostics {
    bytes: std::collections::VecDeque<u8>,
    tail: Option<usize>,
}

impl OutputSink for Diagnostics {
    fn push(&mut self, mut bytes: &[u8], _: &str) -> Result<()> {
        if let Some(cap) = self.tail {
            bytes = &bytes[bytes.len().saturating_sub(cap)..];
            self.bytes
                .drain(..(self.bytes.len() + bytes.len()).saturating_sub(cap));
        }
        self.bytes.extend(bytes);
        Ok(())
    }

    fn finish(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
}

struct RecordSink<'a, F> {
    delimiter: u8,
    require_terminator: bool,
    max_record_bytes: usize,
    max_records: usize,
    records: usize,
    current: Vec<u8>,
    consume: &'a mut F,
}

impl<F> OutputSink for RecordSink<'_, F>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    fn push(&mut self, bytes: &[u8], label: &str) -> Result<()> {
        for byte in bytes {
            if self.current.len() == self.max_record_bytes {
                return Err(DaemonError::Process(format!(
                    "Git {label} stdout record exceeded bound"
                )));
            }
            self.current.push(*byte);
            if *byte == self.delimiter {
                if self.records == self.max_records {
                    return Err(DaemonError::Process(format!(
                        "Git {label} stdout record count exceeded bound"
                    )));
                }
                self.records += 1;
                (self.consume)(&self.current)?;
                self.current.clear();
            }
        }
        Ok(())
    }

    fn finish(&mut self, label: &str) -> Result<()> {
        if self.current.is_empty() {
            return Ok(());
        }
        if self.require_terminator {
            return Err(DaemonError::Process(format!(
                "Git {label} stdout ended with an unterminated record"
            )));
        }
        if self.records == self.max_records {
            return Err(DaemonError::Process(format!(
                "Git {label} stdout record count exceeded bound"
            )));
        }
        self.records += 1;
        (self.consume)(&self.current)?;
        self.current.clear();
        Ok(())
    }
}

/// Keep the synchronous child's ownership through unwinding too. A record
/// consumer can panic while the child is running or after it was reaped.
struct BoundedProcessChild {
    child: std::process::Child,
    pgid: nix::unistd::Pid,
    /// Reaping has started, or ownership can no longer be proved.
    leader_reaped: bool,
    /// Present under `ProcessContainment::Group`: also kills descendants that left the group (#3900).
    sweep: Option<EscapeSweep>,
}

impl BoundedProcessChild {
    /// SIGKILL the leader's group, then every descendant that escaped it.
    fn terminate(&self) {
        terminate_group_if_owned(self.pgid, self.leader_reaped);
        if let Some(sweep) = &self.sweep {
            sweep.sweep((!self.leader_reaped).then_some(self.pgid));
        }
    }

    fn reap(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.leader_reaped = true;
        wait_child(&mut self.child)
    }
}

impl Drop for BoundedProcessChild {
    fn drop(&mut self) {
        if !self.leader_reaped {
            self.terminate();
            let _ = self.reap();
        }
    }
}

fn run_bounded_process(
    command: &mut Command,
    input: Option<&[u8]>,
    label: &str,
    limits: ProcessLimits,
    stdout_sink: &mut dyn OutputSink,
) -> Result<BoundedProcessResult> {
    run_with_pack_pipe(command, input, label, limits, stdout_sink, None)
}

// Connect two separately confined Git builtins without buffering a repository
// in the daemon. Both children retain the normal process group, deadlines,
// stderr bounds, failure cleanup and exit checks.
enum PackPipe {
    Send(std::io::PipeWriter),
    Receive(std::io::PipeReader),
}

fn run_with_pack_pipe(
    command: &mut Command,
    input: Option<&[u8]>,
    label: &str,
    limits: ProcessLimits,
    stdout_sink: &mut dyn OutputSink,
    pipe: Option<PackPipe>,
) -> Result<BoundedProcessResult> {
    if input.is_some_and(|bytes| bytes.len() > limits.max_stdin_bytes) {
        return Err(DaemonError::Process(format!(
            "Git {label} stdin exceeded bound"
        )));
    }
    harden_if_sandbox_in_daemon_scope(command);
    configure_std_process_group(command, limits.containment)?;
    let sweep =
        (limits.containment == ProcessContainment::Group).then(|| EscapeSweep::arm(command));
    let sending = matches!(pipe, Some(PackPipe::Send(_)));
    if input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped());
    match pipe {
        Some(PackPipe::Send(writer)) => {
            command.stdout(writer);
        }
        Some(PackPipe::Receive(reader)) => {
            command.stdin(reader);
        }
        None => {}
    }
    let child = command
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| DaemonError::Process(format!("failed to invoke Git for {label}")))?;
    let pgid = nix::unistd::Pid::from_raw(child.id() as i32);
    let mut child = BoundedProcessChild {
        child,
        pgid,
        leader_reaped: false,
        sweep,
    };
    // Command retains explicit descriptors. Close this end in the parent
    // immediately, including when the other process exits early.
    if sending {
        command.stdout(Stdio::null());
    } else if input.is_none() {
        command.stdin(Stdio::null());
    }
    let mut stdout = child.child.stdout.take();
    let Some(mut stderr) = child
        .child
        .stderr
        .take()
        .filter(|_| sending || stdout.is_some())
    else {
        child.terminate();
        drop(child.child.stdin.take());
        let _ = child.reap();
        return Err(DaemonError::Process(format!(
            "Git {label} output pipes were unavailable"
        )));
    };
    let mut stdin = child.child.stdin.take();
    if let Err(error) = stdout
        .as_ref()
        .map_or(Ok(()), |out| set_nonblocking(out, label, "stdout"))
        .and_then(|()| set_nonblocking(&stderr, label, "stderr"))
        .and_then(|()| {
            stdin
                .as_ref()
                .map_or(Ok(()), |pipe| set_nonblocking(pipe, label, "stdin"))
        })
    {
        child.terminate();
        drop(stdin);
        drop(stdout);
        drop(stderr);
        let _ = child.reap();
        return Err(error);
    }
    let mut failure = None;
    let mut input = input.unwrap_or_default().to_vec();
    let mut input_written = 0_usize;
    if input.is_empty() {
        stdin = None;
    }

    let mut stderr_sink = Diagnostics {
        tail: limits.stderr_tail.then_some(limits.max_stderr_bytes),
        ..Diagnostics::default()
    };
    let mut stdout_eof = sending;
    let mut stderr_eof = false;
    let mut stdout_observed = 0_usize;
    let mut stderr_observed = 0_usize;
    let mut status = None;
    let started = Instant::now();
    let execution_deadline = started + limits.execution_timeout;
    let mut shutdown_deadline = None;
    let mut termination_started = false;

    if failure.is_some() {
        child.terminate();
        termination_started = true;
        shutdown_deadline = Some(Instant::now() + limits.post_exit_drain_timeout);
    }
    loop {
        if let Some(pipe) = stdin.as_mut()
            && input_written < input.len()
        {
            match pipe.write(&input[input_written..]) {
                Ok(0) => {
                    if failure.is_none() {
                        failure = Some(DaemonError::Process(format!(
                            "Git {label} stdin closed before accepting bounded input"
                        )));
                    }
                    stdin = None;
                }
                Ok(written) => {
                    input_written += written;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(DaemonError::Process(format!(
                            "Git {label} stdin write failed: {error}"
                        )));
                    }
                    stdin = None;
                }
            }
        }
        if !stdout_eof && let Some(stdout) = stdout.as_mut() {
            match drain_pipe(
                stdout,
                stdout_sink,
                &mut stdout_observed,
                limits.max_stdout_bytes,
                label,
                "stdout",
            ) {
                Ok(eof) => stdout_eof = eof,
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }
        }
        if !stderr_eof {
            match drain_pipe(
                &mut stderr,
                &mut stderr_sink,
                &mut stderr_observed,
                if limits.stderr_tail {
                    usize::MAX
                } else {
                    limits.max_stderr_bytes
                },
                label,
                "stderr",
            ) {
                Ok(eof) => stderr_eof = eof,
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            }
        }
        if input_written == input.len()
            && let Some(pipe) = stdin.as_ref()
        {
            let reply = if failure.is_some() {
                Ok(StdinReply::Close)
            } else {
                stdout_sink.reply(std::os::fd::AsRawFd::as_raw_fd(pipe))
            };
            match reply {
                Ok(StdinReply::Close) => stdin = None,
                Ok(StdinReply::Wait) => {}
                Ok(StdinReply::Send(more)) => input.extend_from_slice(&more),
                Err(error) => {
                    failure = Some(error);
                    stdin = None;
                }
            }
        }

        if failure.is_some() && !termination_started {
            child.terminate();
            termination_started = true;
            shutdown_deadline = Some(Instant::now() + limits.post_exit_drain_timeout);
        }

        if status.is_none() {
            #[cfg(any(
                target_os = "android",
                target_os = "freebsd",
                target_os = "haiku",
                all(target_os = "linux", not(target_env = "uclibc"))
            ))]
            {
                use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
                match waitid(
                    Id::Pid(pgid),
                    WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
                ) {
                    Ok(WaitStatus::StillAlive) => {}
                    Ok(_) => {
                        child.terminate();
                        termination_started = true;
                        match child.reap() {
                            Ok(observed) => status = Some(observed),
                            Err(error) if failure.is_none() => {
                                failure = Some(DaemonError::Process(format!(
                                    "Git {label} reap failed: {error}"
                                )));
                            }
                            Err(_) => {}
                        }
                        shutdown_deadline
                            .get_or_insert(Instant::now() + limits.post_exit_drain_timeout);
                    }
                    Err(error) => {
                        // ECHILD: something else reaped it.
                        child.leader_reaped = true;
                        if failure.is_none() {
                            failure = Some(DaemonError::Process(format!(
                                "Git {label} wait failed: {error}"
                            )));
                        }
                    }
                }
            }
            #[cfg(not(any(
                target_os = "android",
                target_os = "freebsd",
                target_os = "haiku",
                all(target_os = "linux", not(target_env = "uclibc"))
            )))]
            match child.child.try_wait() {
                Ok(None) => {}
                Ok(Some(observed)) => {
                    // `try_wait` reaped the leader: its group id is no longer
                    // provably ours, so the group is not signalled (#1259).
                    status = Some(observed);
                    child.leader_reaped = true;
                    termination_started = true;
                    shutdown_deadline
                        .get_or_insert(Instant::now() + limits.post_exit_drain_timeout);
                }
                Err(error) if failure.is_none() => {
                    child.leader_reaped = true;
                    failure = Some(DaemonError::Process(format!(
                        "Git {label} wait failed: {error}"
                    )));
                }
                Err(_) => child.leader_reaped = true,
            }
        }

        let now = Instant::now();
        if status.is_none() && failure.is_none() && now >= execution_deadline {
            failure = Some(DaemonError::Process(format!(
                "Git {label} execution timed out"
            )));
            child.terminate();
            termination_started = true;
            shutdown_deadline = Some(now + limits.post_exit_drain_timeout);
        }
        if status.is_some() && stdout_eof && stderr_eof {
            break;
        }
        if shutdown_deadline.is_some_and(|deadline| now >= deadline) {
            break;
        }
        std::thread::sleep(PROCESS_POLL_INTERVAL);
    }
    drop(stdin);
    drop(stdout);
    drop(stderr);
    if status.is_none() {
        child.terminate();
        status = Some(child.reap().map_err(|error| {
            DaemonError::Process(format!("Git {label} final reap failed: {error}"))
        })?);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let status =
        status.ok_or_else(|| DaemonError::Process(format!("Git {label} could not be reaped")))?;
    if !stdout_eof || !stderr_eof {
        return Err(DaemonError::Process(format!(
            "Git {label} output drain timed out"
        )));
    }
    stdout_sink.finish(label)?;
    stderr_sink.finish(label)?;
    Ok(BoundedProcessResult {
        status,
        stderr: stderr_sink.bytes.into(),
    })
}

/// Reason logged on the `rsid::signal` record of a git child's group cleanup.
const GIT_CHILD_GROUP_CLEANUP_REASON: &str = "git child group cleanup";

/// SIGKILL the leader's group unless the leader may already be reaped, when its
/// numeric id could name an unrelated group (#1259). The leader is a zombie
/// here (`waitid` + `WNOWAIT`), so the signal is sent either way and only a
/// surviving helper makes the record INFO (#293).
#[track_caller]
fn terminate_group_if_owned(pgid: nix::unistd::Pid, leader_reaped: bool) {
    if leader_reaped {
        tracing::warn!(
            target: "rsid::signal",
            pgid = pgid.as_raw(),
            caller = %std::panic::Location::caller(),
            "group signal skipped: the leader was already reaped",
        );
        return;
    }
    terminate_owned_group_cleanup(pgid, GIT_CHILD_GROUP_CLEANUP_REASON);
}

fn set_nonblocking(pipe: &impl std::os::fd::AsFd, label: &str, stream: &str) -> Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let flags = fcntl(pipe, FcntlArg::F_GETFL).map_err(|error| {
        DaemonError::Process(format!("Git {label} {stream} flags failed: {error}"))
    })?;
    fcntl(
        pipe,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(|error| {
        DaemonError::Process(format!("Git {label} {stream} nonblocking failed: {error}"))
    })?;
    Ok(())
}

fn drain_pipe(
    reader: &mut impl Read,
    sink: &mut dyn OutputSink,
    observed: &mut usize,
    max_output_bytes: usize,
    label: &str,
    stream: &str,
) -> Result<bool> {
    let mut buffer = [0_u8; 8192];
    // Yield to deadline and other pipe checks even on continuous output.
    for _ in 0..128 {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(read) => {
                *observed = observed.saturating_add(read);
                if *observed > max_output_bytes {
                    return Err(DaemonError::Process(format!(
                        "Git {label} {stream} output exceeded bound"
                    )));
                }
                sink.push(&buffer[..read], label)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => {
                return Err(DaemonError::Process(format!(
                    "Git {label} {stream} read failed: {error}"
                )));
            }
        }
    }
    Ok(false)
}

fn wait_child(child: &mut std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    loop {
        match child.wait() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// #9521 (review ed09d636): the one place a daemon prepares every git process
/// the sandbox code starts. The three constructors of this crate
/// ([`git_command`], [`advisory_git_command`] and custody's own) call
/// [`prepare_daemon_git`] last, which runs the hook the daemon installed
/// once at start-up, if it installed one. The seed's daemon uses it so that
/// its git reads neither the user's nor the system's configuration; it is
/// also the seam for a kernel domain around those processes (a hook can set
/// a `pre_exec` or wrap the command in the fence's exec helper).
///
/// No hook is installed by this crate, and none by any binary but the seed's
/// daemon: without one a command is returned as before.
static DAEMON_GIT_HOOK: std::sync::OnceLock<fn(&mut Command)> = std::sync::OnceLock::new();

/// Install the hook (once; a second call is ignored and answers `false`).
pub fn install_daemon_git_hook(hook: fn(&mut Command)) -> bool {
    DAEMON_GIT_HOOK.set(hook).is_ok()
}

/// Whether a daemon installed its hook: its health answer can say so.
#[must_use]
pub fn daemon_git_hook_installed() -> bool {
    DAEMON_GIT_HOOK.get().is_some()
}

/// Run the installed hook on a freshly built git command.
pub(crate) fn prepare_daemon_git(command: &mut Command) {
    if let Some(hook) = DAEMON_GIT_HOOK.get() {
        hook(command);
    }
}

/// #9525: how a daemon runs the hardening of a command that may target a
/// sandbox. [`rsid_core::sandbox_git::harden_if_sandbox_command`] starts git
/// processes of its own (it reads the sandbox's configuration to disarm what
/// that names, and asks git for its exec path); they are built inside
/// `rsid-core`, pass no constructor of this crate and inherit no `pre_exec`
/// of the command being hardened. A daemon that confines its git installs a
/// scope here: it is given the command and the hardening step, and runs the
/// step where the processes it starts are confined too (a thread that
/// carries the domain), or leaves the command unable to start.
type DaemonGitScope = fn(&mut Command, &mut (dyn FnMut(&mut Command) + Send));

static DAEMON_GIT_SCOPE: std::sync::OnceLock<DaemonGitScope> = std::sync::OnceLock::new();

/// Install the scope (once; a second call is ignored and answers `false`).
pub fn install_daemon_git_scope(scope: DaemonGitScope) -> bool {
    DAEMON_GIT_SCOPE.set(scope).is_ok()
}

/// The hardening of a command that may target a sandbox, in the daemon's
/// scope when it installed one; without one, as before.
pub(crate) fn harden_if_sandbox_in_daemon_scope(command: &mut Command) {
    let mut harden =
        |command: &mut Command| rsid_core::sandbox_git::harden_if_sandbox_command(command);
    match DAEMON_GIT_SCOPE.get() {
        Some(scope) => scope(command, &mut harden),
        None => harden(command),
    }
}

/// #9525 (review da6d4b66, `origin_refresh_unscoped_regression`): work on one
/// sandbox that the kept code starts where the daemon's own scope for that
/// sandbox has already ended (the provider launch refreshes the sandbox's
/// `origin/rolling` after the turn was opened). A daemon that confines its
/// git installs this: it is given the sandbox root and the work, and runs
/// the work inside the domain it keeps for that sandbox, so the git
/// commands the work builds are confined to it and not to the nothing a
/// command built outside any scope gets.
type DaemonGitSandboxScope = fn(&Path, &mut dyn FnMut(Option<&Path>));

static DAEMON_GIT_SANDBOX_SCOPE: std::sync::OnceLock<DaemonGitSandboxScope> =
    std::sync::OnceLock::new();

/// Install the sandbox scope (once; a second call is ignored and answers
/// `false`).
pub fn install_daemon_git_sandbox_scope(scope: DaemonGitSandboxScope) -> bool {
    DAEMON_GIT_SANDBOX_SCOPE.set(scope).is_ok()
}

/// Run `work` for the sandbox at `root` in the daemon's scope for that
/// sandbox when it installed one; without one, as before.
pub(crate) fn in_daemon_git_sandbox_scope<T>(
    root: &Path,
    work: impl FnOnce(Option<&Path>) -> T,
) -> Option<T> {
    let mut work = Some(work);
    let mut result = None;
    let mut run = |origin: Option<&Path>| {
        if let Some(work) = work.take() {
            result = Some(work(origin));
        }
    };
    match DAEMON_GIT_SANDBOX_SCOPE.get() {
        Some(scope) => scope(root, &mut run),
        None => run(None),
    }
    result
}

/// #9525: a daemon that confines its git makes the sandbox root itself,
/// empty, before it calls the allocator: the kernel domain of the
/// allocation's git is a set of Landlock rules, and a rule can only name a
/// directory that exists. Only a daemon that installed its git hook is
/// believed, and only for a real directory with nothing in it, which
/// `git clone` and `git worktree add` accept as a destination. For every
/// other caller an existing root is refused as before.
fn daemon_prepared_root(root: &Path) -> bool {
    daemon_git_hook_installed()
        && std::fs::symlink_metadata(root).is_ok_and(|meta| meta.file_type().is_dir())
        && std::fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_none())
}

/// The builder of every git call here whose answer can feed a cleanup,
/// settlement or custody decision: ancestry-hardened
/// ([`rsid_core::sandbox_git::harden_ancestry`]: no replace objects, no grafts,
/// no commit-graph, hub #7352). A display-only read uses
/// [`advisory_git_command`] instead (#7380).
pub fn git_command() -> Command {
    let mut command = Command::new("git");
    rsid_core::sandbox_git::harden_ancestry(&mut command);
    prepare_daemon_git(&mut command);
    command
}

/// The builder of a display-only read (the TUI's git-state badge polls every
/// live sandbox every 10 s): no replace objects or grafts, but the
/// commit-graph stays on, because switching it off costs ten times or more on
/// a deep walk (#7380). Never use it for an input to a decision.
fn advisory_git_command() -> Command {
    let mut command = Command::new("git");
    rsid_core::sandbox_git::harden_object_graph(&mut command);
    prepare_daemon_git(&mut command);
    command
}

pub use rsid_config::sandbox_source::{
    PublishedBaseKind, RollingBaseFallbackReason, RollingBasePolicy, local_origin_checkout,
};

// #9171: display-only and never fetches: the integration branch the cached default branch declares, else `None`.
#[must_use]
pub fn cached_declared_integration_branch(canonical_repo: &Path) -> Option<String> {
    rsid_config::sandbox_source::declared_branch_from_cached_head(
        canonical_repo,
        &mut |args, label| run_git_raw(canonical_repo, args, label),
    )
    .ok()
    .flatten()
}

// #8637: moves `refs/remotes/origin/rolling` to the published tip, so seat lag is counted against the real one.
/// # Errors
/// The repository has no trusted `origin`, or `rolling` could not be fetched from it.
pub fn refresh_published_rolling_tracking(canonical_repo: &Path) -> Result<()> {
    fetch_origin_branch_locked(
        canonical_repo,
        rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF,
    )
}

// #8637: display-only and never fetches: the tip is the repository's cached tracking ref.
pub fn commits_behind_published_rolling(canonical_repo: &Path, checkout: &Path) -> Option<u64> {
    let read = |cwd: &Path, args: &[&str]| -> Option<String> {
        let mut command = advisory_git_command();
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(args)
            .current_dir(cwd);
        let output = capture_bounded(command, "count commits behind rolling").ok()?;
        if !output.status.success() {
            return None;
        }
        decode_git_text(&output.stdout, "count commits behind rolling").ok()
    };
    let tip = read(
        canonical_repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/rolling^{commit}",
        ],
    )?;
    read(checkout, &["rev-list", "--count", &format!("HEAD..{tip}")])?
        .parse()
        .ok()
}

#[derive(Debug)]
pub struct RollingBaseSelection {
    pub commit: String,
    /// The published branch actually fetched for a manager launch and, set
    /// only when its fresh fetch failed and the cached tracking ref of that
    /// branch was used instead, the proof that the cache was current (#6119).
    pub published: Option<(String, Option<String>)>,
    pub published_kind: Option<PublishedBaseKind>,
    pub fallback_reason: Option<RollingBaseFallbackReason>,
    private_ref: Option<String>,
    origin: PathBuf,
}

impl RollingBaseSelection {
    #[must_use]
    pub const fn is_published_integration_tip(&self) -> bool {
        matches!(
            self.published_kind,
            Some(PublishedBaseKind::IntegrationBranch)
        )
    }

    /// Keep the fetched commit reachable until allocation finishes. Cleanup is
    /// attempted on both allocation outcomes; a failed deletion refuses launch.
    pub fn allocate_with_cleanup<T>(self, allocate: impl FnOnce(&str) -> Result<T>) -> Result<T> {
        if let Some(reason) = self.fallback_reason {
            tracing::warn!(
                ?reason,
                "Rolling sandbox base fetch fell back to local source"
            );
        }
        let result = allocate(&self.commit);
        if let Some(private_ref) = self.private_ref.as_deref() {
            let mut delete = git_command();
            delete
                .args(["update-ref", "-d", private_ref])
                .current_dir(&self.origin);
            let limits = ProcessLimits {
                execution_timeout: ROLLING_FETCH_TIMEOUT,
                ..ProcessLimits::default()
            };
            let deletion = capture_bounded_with_limits(
                &mut delete,
                "delete private rolling sandbox base",
                None,
                limits,
            )?;
            if !deletion.status.success() {
                return Err(DaemonError::Process(
                    "could not delete private rolling sandbox base ref".into(),
                ));
            }
        }
        result
    }
}

/// Observe origin's rolling tip through a private ref, without moving either
/// the local branch or the ordinary remote-tracking ref.
pub fn fresh_rolling_base(
    origin: &Path,
    allocation_id: Uuid,
    local_source: String,
    policy: RollingBasePolicy,
) -> Result<RollingBaseSelection> {
    if policy == RollingBasePolicy::PublishedTip {
        return fresh_published_base(origin, allocation_id);
    }
    // A default manager worker selects published rolling regardless of what
    // the operator has checked out (#1809). Interactive and successor policies
    // still apply only to a checkout on rolling.
    let branch = run_git_raw(
        origin,
        &["symbolic-ref", "--quiet", "HEAD"],
        "identify rolling checkout",
    )?;
    if !branch.status.success()
        || decode_git_text(&branch.stdout, "identify rolling checkout")? != "refs/heads/rolling"
    {
        return Ok(RollingBaseSelection {
            commit: local_source,
            published: None,
            published_kind: None,
            fallback_reason: None,
            private_ref: None,
            origin: origin.to_path_buf(),
        });
    }

    let private_ref = format!("refs/seed/sandbox-base/{allocation_id}");
    let refspec = format!("+refs/heads/rolling:{private_ref}");
    let mut fetch = git_command();
    fetch
        .args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
            "origin",
            refspec.as_str(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(origin);
    let limits = ProcessLimits {
        execution_timeout: ROLLING_FETCH_TIMEOUT,
        ..ProcessLimits::default()
    };
    let fetched =
        capture_bounded_with_limits(&mut fetch, "fetch rolling sandbox base", None, limits);
    let mut reason = match &fetched {
        Ok(output) if output.status.success() => None,
        Err(error) if error.to_string().contains("execution timed out") => {
            Some(RollingBaseFallbackReason::FetchTimedOut)
        }
        Ok(_) => Some(RollingBaseFallbackReason::RemoteUnavailable),
        _ => Some(RollingBaseFallbackReason::FetchFailed),
    };
    // A failed fetch can have written its ref before reporting failure, so
    // every rolling observation carries the cleanup obligation.
    let observed = if reason.is_none() {
        match run_git_text(
            origin,
            &[
                "rev-parse",
                "--verify",
                &format!("{private_ref}^{{commit}}"),
            ],
            "resolve fetched rolling sandbox base",
        ) {
            Ok(commit) => Some(commit),
            Err(_) => {
                reason = Some(RollingBaseFallbackReason::FetchFailed);
                None
            }
        }
    } else {
        None
    };
    let (commit, fallback_reason) = rsid_config::sandbox_source::select_rolling_commit(
        policy,
        local_source,
        observed,
        reason,
        &mut |args, label| run_git_raw(origin, args, label),
    );
    Ok(RollingBaseSelection {
        commit,
        published: None,
        published_kind: None,
        fallback_reason,
        private_ref: Some(private_ref),
        origin: origin.to_path_buf(),
    })
}

/// #6023: the container's HEAD is never publication evidence, and a cached
/// tracking ref only with a proof that it is current (#6119). Keep the private
/// ref alive until allocation, including cleanup after failed fetches (Git can
/// write a ref before returning an error).
fn fresh_published_base(origin: &Path, allocation_id: Uuid) -> Result<RollingBaseSelection> {
    let private_ref = format!("refs/seed/sandbox-base/{allocation_id}");
    let resolved = rsid_config::sandbox_source::resolve_published_base_now(
        origin,
        &private_ref,
        &mut |args, label| {
            let mut command = git_command();
            command
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(origin);
            capture_bounded_with_limits(
                &mut command,
                label,
                None,
                ProcessLimits {
                    execution_timeout: ROLLING_FETCH_TIMEOUT,
                    ..ProcessLimits::default()
                },
            )
        },
    );
    let selection = RollingBaseSelection {
        commit: String::new(),
        published: None,
        published_kind: None,
        fallback_reason: None,
        private_ref: Some(private_ref),
        origin: origin.into(),
    };
    match resolved {
        Ok(base) => Ok(RollingBaseSelection {
            commit: base.commit,
            published: Some((base.reference, base.cached_proof)),
            published_kind: Some(base.kind),
            ..selection
        }),
        Err(error) => selection.allocate_with_cleanup(|_| Err(error)),
    }
}

/// #1195: resolve a manager-named worktree to its committed `HEAD`.
///
/// `None` unless `requested` canonicalizes to a live registered worktree root
/// of `origin`'s repository (a symlink resolves to its target first; a path
/// inside a worktree, another repository or an unregistered directory is not
/// a root). Returns the commit and whether the worktree had uncommitted
/// changes, which are never used.
///
/// # Errors
/// The bounded Git worktree listing or the named worktree's `HEAD` cannot be
/// read.
pub fn resolve_registered_worktree_head(
    origin: &Path,
    requested: &Path,
) -> Result<Option<(String, bool)>> {
    if !requested.is_absolute() {
        return Ok(None);
    }
    let Ok(canonical) = std::fs::canonicalize(requested) else {
        return Ok(None);
    };
    // A private sandbox (it reads a hub through alternates; the hub's own `.git` is a
    // directory too) is no hub registration: its identity is its alternates (#7172).
    if private_layout::hub_of_private(&canonical).is_some() {
        let objects = repository_identity_path(origin)?.join("objects");
        if !private_layout::alternates_name_origin(&canonical, &objects) {
            return Ok(None);
        }
        let (clean, head) = observe_clean_head_bounded(&canonical)?;
        return Ok(Some((head, !clean)));
    }
    // Match the one listed root first, so only it pays the per-root Git
    // identity probe (a shared checkout can list hundreds of sandboxes).
    let registered = list_worktrees_locked(origin)?.into_iter().any(|entry| {
        !entry.prunable
            && entry.root == canonical
            && std::fs::canonicalize(&entry.root).is_ok_and(|root| root == entry.root)
    });
    if !registered
        || !canonical.is_dir()
        || repository_identity_path(&canonical).ok() != Some(repository_identity_path(origin)?)
    {
        return Ok(None);
    }
    let (clean, head) = observe_clean_head_bounded(&canonical)?;
    Ok(Some((head, !clean)))
}

/// Allocate a fresh git-worktree sandbox under `base_dir` for `session_id`.
///
/// `source_commit` is explicit so child and fresh allocation cannot silently
/// inherit whatever commit happens to be checked out in the canonical tree.
/// `requested_branch`, when present, is the caller's authenticated branch
/// policy; otherwise the session-derived branch remains the default.
pub fn allocate(
    base_dir: &Path,
    session_id: Uuid,
    origin: &Path,
    source_commit: &str,
    requested_branch: Option<&str>,
) -> Result<SandboxAllocation> {
    allocate_scoped(
        base_dir,
        session_id,
        origin,
        source_commit,
        requested_branch,
        SandboxTreeScope::Full,
    )
}

pub fn allocate_scoped(
    base_dir: &Path,
    session_id: Uuid,
    origin: &Path,
    source_commit: &str,
    requested_branch: Option<&str>,
    scope: SandboxTreeScope,
) -> Result<SandboxAllocation> {
    validate_allocation_origin(origin)?;
    with_repository_mutation_for(
        origin,
        RepositoryHolder::Operation("sandbox_allocate"),
        RepositoryHolderOwner::Session(session_id),
        || {
            allocate_locked(
                base_dir,
                session_id,
                session_id,
                origin,
                source_commit,
                requested_branch,
                scope,
            )
        },
    )
}

/// Allocate a new worktree generation for a session that previously owned a
/// sandbox. The path identity must differ from the former root so custody
/// history remains immutable. Its default branch uses the same fresh
/// allocation identity so a retained `rsi/<session_id>` source ref cannot
/// collide with ordinary unarchive.
pub(crate) fn allocate_replacement(
    base_dir: &Path,
    session_id: Uuid,
    origin: &Path,
    source_commit: &str,
    requested_branch: Option<&str>,
    scope: SandboxTreeScope,
) -> Result<SandboxAllocation> {
    validate_allocation_origin(origin)?;
    let root_id = Uuid::new_v4();
    with_repository_mutation_for(
        origin,
        RepositoryHolder::Operation("sandbox_allocate_replacement"),
        RepositoryHolderOwner::Session(session_id),
        || {
            allocate_locked(
                base_dir,
                root_id,
                root_id,
                origin,
                source_commit,
                requested_branch,
                scope,
            )
        },
    )
}

/// Only test builds can lose a worktree-add acknowledgement, keyed by the
/// allocation id so concurrent launches cannot consume another test's fault.
#[cfg(any(test, feature = "test-seam"))]
static WORKTREE_ADD_TIMEOUTS: LazyLock<Mutex<HashMap<Uuid, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(any(test, feature = "test-seam"))]
pub fn timeout_worktree_add_for_test(session: Uuid, attempts: usize) {
    WORKTREE_ADD_TIMEOUTS
        .lock()
        .unwrap()
        .insert(session, attempts);
}

fn sandbox_git_timeout(cleanup_required: bool) -> DaemonError {
    DaemonError::StructuredRpc {
        rpc_code: -32029,
        message: "Sandbox Git worktree allocation timed out".into(),
        data: serde_json::json!({
            "kind": "sandbox_allocation",
            "code": if cleanup_required { "sandbox_git_timeout_cleanup_required" } else { "sandbox_git_timeout" },
            "next_step": if cleanup_required { "Inspect and clean the retained allocation before relaunching." } else { "Retry the launch; if the retry limit is reached, relaunch under a new key." }
        }),
    }
}

/// Lock reason Git itself records on a worktree while `git worktree add` is
/// still populating it; a killed add leaves it behind.
const GIT_INITIALIZING_LOCK_REASON: &str = "initializing";
/// Wall floor for the allocation's `git worktree add` and the interrupted-add
/// inspect. A checkout of a large tree under build load took longer than the
/// general 30-second Git deadline (#626).
const ALLOCATION_GIT_TIMEOUT_FLOOR: Duration = Duration::from_secs(120);
/// The load-scaled allocation deadline never exceeds this many floors.
const ALLOCATION_GIT_TIMEOUT_MAX_SCALE: f64 = 4.0;

/// One-minute load average, where the host exposes it.
fn host_load_one_minute() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/loadavg").ok()?;
        return text.split_whitespace().next()?.parse().ok();
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Deadline for the allocation's Git work: the floor, stretched in proportion
/// to how far the one-minute load exceeds the CPU count, at most four floors.
fn allocation_git_timeout_for(load_one_minute: Option<f64>, cpus: usize) -> Duration {
    let cpus = cpus.max(1) as f64;
    let scale = match load_one_minute {
        Some(load) if load.is_finite() && load > cpus => {
            (load / cpus).min(ALLOCATION_GIT_TIMEOUT_MAX_SCALE)
        }
        _ => 1.0,
    };
    ALLOCATION_GIT_TIMEOUT_FLOOR.mul_f64(scale)
}

fn allocation_git_timeout() -> Duration {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    allocation_git_timeout_for(host_load_one_minute(), cpus)
}

/// Stream the interrupted checkout's status and prove every entry is a tracked
/// file that is still missing. Output is consumed record by record, so the
/// size of a large half-made checkout never fails the inspection; only an
/// entry that is not a plain missing tracked file marks it foreign.
fn interrupted_allocation_holds_only_missing_tracked_files(
    root: &Path,
    timeout: Duration,
) -> Result<bool> {
    let mut command = git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ])
        .current_dir(root);
    let mut only_missing = true;
    run_bounded_records_with_limits(
        &mut command,
        None,
        b'\0',
        true,
        "inspect interrupted sandbox allocation",
        ProcessLimits {
            execution_timeout: timeout,
            ..ProcessLimits::record_stream()
        },
        &mut |record| {
            let record = record.strip_suffix(b"\0").unwrap_or(record);
            if !record.starts_with(b" D ") && !record.starts_with(b"D  ") {
                only_missing = false;
            }
            Ok(())
        },
    )?;
    Ok(only_missing)
}

/// In-band rollback while the repository lock is still held, before this
/// allocation has ever been returned or published. The caller proved both the
/// root and branch absent before add. Never prune other roots or erase foreign
/// files: only a matching registered root, with clean or missing tracked files,
/// is removable. This covers an interrupted checkout without adopting it.
fn cleanup_timed_out_allocation(origin: &Path, root: &Path, branch: &str, oid: &str) -> Result<()> {
    cleanup_timed_out_allocation_within(origin, root, branch, oid, allocation_git_timeout())
}

fn cleanup_timed_out_allocation_within(
    origin: &Path,
    root: &Path,
    branch: &str,
    oid: &str,
    inspect_timeout: Duration,
) -> Result<()> {
    let reference = format!("refs/heads/{branch}");
    let registered = registration_for_path(origin, root)?;
    if let Some(entry) = registered {
        // Only Git's own mark of an add in progress may be released; any other
        // lock belongs to someone else and is preserved.
        let lock_is_ours = entry
            .locked
            .as_deref()
            .is_none_or(|reason| reason == GIT_INITIALIZING_LOCK_REASON);
        if !lock_is_ours
            || entry.branch.as_deref() != Some(reference.as_str())
            || entry.head.as_deref() != Some(oid)
            || resolve_ref_locked(origin, &reference)?.as_deref() != Some(oid)
            || !std::fs::symlink_metadata(root)?.is_dir()
            || repository_identity_path(root)? != repository_identity_path(origin)?
        {
            return Err(sandbox_git_timeout(true));
        }
        if !interrupted_allocation_holds_only_missing_tracked_files(root, inspect_timeout)
            .map_err(|_| sandbox_git_timeout(true))?
        {
            return Err(sandbox_git_timeout(true));
        }
        let root_text = root.to_str().ok_or_else(|| sandbox_git_timeout(true))?;
        // Force is confined to this never-published allocation and only permits
        // the missing tracked files proven above; no user edits can be dropped.
        // A second force releases Git's own `initializing` lock.
        let mut remove_args = vec!["worktree", "remove", "--force"];
        if entry.locked.is_some() {
            remove_args.push("--force");
        }
        remove_args.push(root_text);
        let removed = run_git_raw(
            origin,
            &remove_args,
            "rollback interrupted sandbox allocation",
        )?;
        if !removed.status.success() {
            return Err(sandbox_git_timeout(true));
        }
    }
    if std::fs::symlink_metadata(root).is_ok() || registration_for_path(origin, root)?.is_some() {
        return Err(sandbox_git_timeout(true));
    }
    if let Some(actual) = resolve_ref_locked(origin, &reference)? {
        if actual != oid {
            return Err(sandbox_git_timeout(true));
        }
        let removed = run_git_raw(
            origin,
            &["update-ref", "-d", &reference, oid],
            "rollback interrupted sandbox branch",
        )?;
        if !removed.status.success() {
            return Err(sandbox_git_timeout(true));
        }
    }
    if resolve_ref_locked(origin, &reference)?.is_some() {
        return Err(sandbox_git_timeout(true));
    }
    Ok(())
}

fn allocate_locked(
    base_dir: &Path,
    root_id: Uuid,
    session_id: Uuid,
    origin: &Path,
    source_commit: &str,
    requested_branch: Option<&str>,
    scope: SandboxTreeScope,
) -> Result<SandboxAllocation> {
    // The public allocation entry points validate the origin before the
    // repository-identity lock is resolved, preserving the documented typed
    // error for non-Git directories.

    // 1. Compute & pre-validate the proposed root. The dirname is an
    //    allocation UUID so `list_on_disk()` can round-trip by parsing it.
    let dir_name = root_id.to_string();
    let proposed_root = base_dir.join(&dir_name);
    let canonical_root = canonicalize_non_strict(&proposed_root).map_err(|e| {
        DaemonError::InvalidParam(format!("sandbox root path rejected by pre-flight: {}", e))
    })?;

    // Safety: never clobber an existing directory. If a prior allocation
    // left something on disk, let the orphan sweep handle it.
    if canonical_root.exists() && !daemon_prepared_root(&canonical_root) {
        return Err(DaemonError::InvalidParam(format!(
            "sandbox root already exists at '{}' (possible orphan)",
            canonical_root.display()
        )));
    }

    // Hub #7187, F2: the origin is pinned here, at the repository's first
    // sandbox allocation, before this sandbox (or any other worker of it) can
    // write the shared `.git/config`. `AgentPublishSource` never records a
    // first pin itself, so a repository whose first read is a publish fails
    // closed (`publish_source_no_pin`). A later allocation only verifies; a
    // pin that cannot be recorded or no longer matches does not stop the
    // allocation (the queue and publish refuse it, typed), it is logged.
    if let Err(error) = origin_pin::verify(origin) {
        tracing::warn!(%error, origin = %origin.display(), "origin pin not recorded at sandbox allocation");
    }

    // 2. Resolve the requested source to an immutable commit before creating
    // the new branch. `worktree add` otherwise defaults to the current HEAD.
    let mut source_command = git_command();
    source_command
        .args([
            "rev-parse",
            "--verify",
            &format!("{source_commit}^{{commit}}"),
        ])
        .current_dir(origin);
    let source = capture_bounded(source_command, "resolve sandbox source")?;
    if !source.status.success() {
        return Err(DaemonError::InvalidParam(format!(
            "sandbox source commit is unavailable: {source_commit}"
        )));
    }
    let source_commit = String::from_utf8_lossy(&source.stdout).trim().to_string();

    // 3. Honor explicit caller branch policy when supplied.
    let branch = requested_branch
        .filter(|branch| !branch.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_branch_in(origin, &session_id));

    // Establish exclusive ownership for timeout rollback before Git mutates.
    if resolve_ref_locked(origin, &format!("refs/heads/{branch}"))?.is_some() {
        return Err(DaemonError::InvalidParam(
            "sandbox branch already exists".into(),
        ));
    }

    // 4a. A confined daemon takes a snapshot. Only legacy clones need a source pin.
    if private_layout::default_layout() == SandboxLayout::Private {
        private_layout::allocate_private_locked(
            origin,
            &canonical_root,
            &branch,
            &source_commit,
            scope,
        )?;
        return Ok(SandboxAllocation {
            kind: SandboxKind::GitWorktree,
            root: canonical_root,
            branch: Some(branch),
            origin: origin.to_path_buf(),
        });
    }

    // 4. Add from the explicit source revision.
    let root_str = canonical_root
        .to_str()
        .ok_or_else(|| DaemonError::InvalidParam("sandbox root is not valid UTF-8".to_string()))?;
    let mut add_command = git_command();
    add_command
        .args([
            "worktree",
            "add",
            "-b",
            &branch,
            "--quiet",
            root_str,
            &source_commit,
        ])
        .current_dir(origin);
    let add = capture_bounded_with_limits(
        &mut add_command,
        "git worktree add",
        None,
        ProcessLimits {
            execution_timeout: allocation_git_timeout(),
            ..ProcessLimits::default()
        },
    );
    #[cfg(any(test, feature = "test-seam"))]
    let add = {
        let mut faults = WORKTREE_ADD_TIMEOUTS.lock().unwrap();
        if add.as_ref().is_ok_and(|output| output.status.success())
            && let Some(remaining) = faults.get_mut(&session_id)
            && *remaining > 0
        {
            *remaining -= 1;
            Err(DaemonError::Process(
                "Git git worktree add execution timed out".into(),
            ))
        } else {
            add
        }
    };
    let add = match add {
        Err(DaemonError::Process(ref message))
            if message == "Git git worktree add execution timed out" =>
        {
            let cleaned =
                cleanup_timed_out_allocation(origin, &canonical_root, &branch, &source_commit);
            if let Err(error) = &cleaned {
                tracing::warn!(%session_id, %error, "Timed-out sandbox allocation requires cleanup");
            }
            return Err(sandbox_git_timeout(cleaned.is_err()));
        }
        result => result?,
    };

    if !add.status.success() {
        // #8637: git keeps the branch it made when the checkout fails, which blocks a retry of this session.
        if branch == default_branch_in(origin, &session_id)
            && let Err(error) =
                cleanup_timed_out_allocation(origin, &canonical_root, &branch, &source_commit)
        {
            tracing::warn!(%session_id, %error, "Failed sandbox allocation requires cleanup");
        }
        let stderr = String::from_utf8_lossy(&add.stderr);
        return Err(DaemonError::Process(format!(
            "`git worktree add` failed (exit {}): {}",
            add.status.code().unwrap_or(-1),
            stderr.trim()
        )));
    }

    tracing::info!(
        session_id = %session_id,
        root = %canonical_root.display(),
        branch = %branch,
        "Allocated git-worktree sandbox"
    );

    Ok(SandboxAllocation {
        kind: SandboxKind::GitWorktree,
        root: canonical_root,
        branch: Some(branch),
        origin: origin.to_path_buf(),
    })
}

/// Whether the daemon would allocate a git-worktree sandbox from `origin`: the
/// one predicate every sandbox allocation passes. Every agent-spawned session
/// is given such a sandbox, so a registered project root that satisfies it is
/// a shared worktree agents reach only through sandboxes (hard rule 2).
#[must_use]
pub fn origin_admits_sandbox(origin: &Path) -> bool {
    validate_allocation_origin(origin).is_ok()
}

fn validate_allocation_origin(origin: &Path) -> Result<()> {
    let mut rev_parse_command = git_command();
    rev_parse_command
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(origin);
    let rev_parse = capture_bounded(rev_parse_command, "sandbox pre-flight")?;
    if !rev_parse.status.success() || String::from_utf8_lossy(&rev_parse.stdout).trim() != "true" {
        return Err(DaemonError::InvalidParam(format!(
            "sandbox requires a git repository at '{}'",
            origin.display()
        )));
    }
    Ok(())
}

/// Test-only force/prune/recursive destructor. Never production authority.
#[cfg(test)]
pub fn destroy(allocation: &SandboxAllocation) -> Result<()> {
    let root = &allocation.root;
    let origin = &allocation.origin;

    // 1. Remove the worktree. Use `--force` to blow through modified
    //    files; this is the whole point of a sandbox — the contents are
    //    disposable. A non-zero exit here is logged but doesn't abort:
    //    the belt-and-suspenders fs::remove_dir_all below handles it.
    if root.exists() {
        let mut command = git_command();
        command
            .args(["worktree", "remove", "--force"])
            .arg(root)
            .current_dir(origin);
        let out = capture_bounded(command, "test-only force worktree removal");
        match out {
            Ok(o) if o.status.success() => {
                tracing::debug!(root = %root.display(), "git worktree remove ok");
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                tracing::warn!(
                    root = %root.display(),
                    stderr = %stderr.trim(),
                    "git worktree remove non-zero (continuing)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    root = %root.display(),
                    error = %e,
                    "git worktree remove spawn failed (continuing)"
                );
            }
        }
    }

    // 2. Prune stale worktree metadata (idempotent).
    let mut command = git_command();
    command.args(["worktree", "prune"]).current_dir(origin);
    let _ = capture_bounded(command, "test-only worktree prune");

    // 3. Delete the branch. `-D` forces delete even if unmerged. Non-zero
    //    is ignored — branch may already be gone.
    if let Some(branch) = allocation.branch.as_deref() {
        let mut command = git_command();
        command.args(["branch", "-D", branch]).current_dir(origin);
        let _ = capture_bounded(command, "test-only branch removal");
    }

    // 4. Residual cleanup: if the root directory still exists (git left
    //    stragglers or worktree remove failed above), nuke it. Idempotent.
    if root.exists()
        && let Err(e) = std::fs::remove_dir_all(root)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(DaemonError::Process(format!(
            "failed to remove residual sandbox root '{}': {}",
            root.display(),
            e
        )));
    }

    tracing::info!(
        root = %root.display(),
        branch = ?allocation.branch,
        "Destroyed git-worktree sandbox"
    );

    Ok(())
}

/// Test-only path destructor. Best-effort:
/// recursively removes the directory. The parent allocator docs explain
/// why we can't run `git worktree remove` here.
#[cfg(test)]
pub fn destroy_by_path(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    match std::fs::remove_dir_all(root) {
        Ok(()) => {
            tracing::info!(
                root = %root.display(),
                "Destroyed orphan sandbox by path"
            );
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DaemonError::Process(format!(
            "failed to remove orphan sandbox '{}': {}",
            root.display(),
            e
        ))),
    }
}

fn default_branch_in(origin: &Path, session_id: &Uuid) -> String {
    format!("{}/{session_id}", branch_prefix_for(origin))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_config::settlement_declaration::{MAX_SETTLEMENT_PATH_BYTES, MAX_SETTLEMENT_PATHS};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    // #1605: macOS places the session temp outside the root (#8750), so the in-root `.rsi-tmp` record #6109 authenticates exists there only as this private directory.
    fn in_root_scratch_dir(
        repository: &Path,
        scratch: &super::super::execution_scratch::SandboxExecutionScratch,
    ) -> std::path::PathBuf {
        if !rsi_common::identity::SESSION_TEMP_IS_EXTERNAL {
            return scratch.temp().to_path_buf();
        }
        let dir = repository.join(rsi_common::identity::SESSION_TEMP_DIR_NAME);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn only_regenerable_ignored_output(root: &Path, status: &[u8]) -> bool {
        only_regenerable_ignored_output_with(root, status, &SettlementDeclaration::default())
    }

    /// The tree proof with lowered bounds, discarding the store-allowance
    /// counts (#6573).
    fn prove_quarantine_tree_safe_with(
        root: &Path,
        read_mounts: impl FnOnce() -> Result<Option<HashSet<u64>>>,
        package_stores: &PackageStoreRoots,
        max_entries: usize,
        max_relative_path_bytes: usize,
        max_depth: usize,
        timeout: Duration,
    ) -> Result<QuarantineTreeProof> {
        prove_quarantine_tree_safe_observed_with(
            root,
            read_mounts,
            package_stores,
            max_entries,
            max_relative_path_bytes,
            max_depth,
            timeout,
            &mut StoreAllowanceStats::default(),
        )
    }

    /// The #1226 tree proof (no package-store allowance) against a fixture
    /// mount inventory and lowered bounds.
    #[cfg(not(target_os = "macos"))]
    fn prove_quarantine_tree_safe_at(
        root: &Path,
        mountinfo_path: &Path,
        max_entries: usize,
        max_relative_path_bytes: usize,
        max_depth: usize,
        timeout: Duration,
    ) -> Result<QuarantineTreeProof> {
        prove_quarantine_tree_safe_with(
            root,
            || reject_mounts_at_or_below(root, mountinfo_path),
            &PackageStoreRoots::none(),
            max_entries,
            max_relative_path_bytes,
            max_depth,
            timeout,
        )
    }

    /// #1259: a leader that may already be reaped (the non-`waitid` fallback's
    /// `try_wait`) never has its saved group id signalled; an unreaped one does.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_git_skips_group_signals_once_the_leader_is_reaped() {
        use crate::process_control::recorded_group_signals::sent_to;
        let mut command = Command::new("sleep");
        command.arg("30");
        configure_std_process_group(&mut command, ProcessContainment::Group).expect("group");
        let mut child = command.spawn().expect("spawn sleep");
        let raw = i32::try_from(child.id()).expect("pid");
        let pgid = nix::unistd::Pid::from_raw(raw);

        terminate_group_if_owned(pgid, true);
        assert_eq!(sent_to(raw), 0, "signalled a possibly reused group id");
        assert!(child.try_wait().expect("try_wait").is_none());

        terminate_group_if_owned(pgid, false);
        assert_eq!(sent_to(raw), 1);
        child.wait().expect("reap");
    }

    /// Run `script` as a git-like child in its own group, wait until the leader
    /// has exited WITHOUT reaping it (the state `run_bounded_process` cleans up
    /// in), run the cleanup, and return what `rsid::signal` logged plus the pgid.
    #[cfg(target_os = "linux")]
    fn group_cleanup_log(script: &str) -> (String, i32) {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Capture;
            fn make_writer(&'a self) -> Capture {
                self.clone()
            }
        }

        let mut command = Command::new("sh");
        command.args(["-c", script]);
        configure_std_process_group(&mut command, ProcessContainment::Group).expect("group");
        let mut child = command.spawn().expect("spawn");
        let raw = i32::try_from(child.id()).expect("pid");
        let pgid = nix::unistd::Pid::from_raw(raw);
        nix::sys::wait::waitid(
            nix::sys::wait::Id::Pid(pgid),
            nix::sys::wait::WaitPidFlag::WEXITED | nix::sys::wait::WaitPidFlag::WNOWAIT,
        )
        .expect("leader exits, still unreaped");

        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        rsid_core::test_tracing::with_default(subscriber, || {
            terminate_group_if_owned(pgid, false);
        });
        child.wait().expect("reap");
        let logged = String::from_utf8(capture.0.lock().unwrap().clone()).expect("utf8");
        (logged, raw)
    }

    /// #293: a git child that left a helper in its group still logs the signal
    /// at INFO, with the real reason.
    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn git_child_group_cleanup_logs_info_when_a_helper_survived() {
        let (logged, raw) = group_cleanup_log("sleep 30 & exit 0");
        let line = logged
            .lines()
            .find(|line| line.contains("daemon signal") && line.contains(&format!("pgid={raw} ")))
            .unwrap_or_else(|| panic!("no signal record in {logged:?}"));
        assert!(line.contains(" INFO "), "{line}");
        assert!(
            line.contains("reason=\"git child group cleanup\""),
            "{line}"
        );
        assert!(line.contains("signal=\"SIGKILL\""), "{line}");
        assert!(line.contains("outcome=\"sent\""), "{line}");
    }

    /// #293: a git child whose group holds only its exited leader is routine:
    /// the record is DEBUG with the same reason, and no INFO record is written.
    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn git_child_group_cleanup_logs_debug_when_the_group_is_empty() {
        let (logged, raw) = group_cleanup_log("exit 0");
        let line = logged
            .lines()
            .find(|line| line.contains("daemon signal") && line.contains(&format!("pgid={raw} ")))
            .unwrap_or_else(|| panic!("no signal record in {logged:?}"));
        assert!(line.contains(" DEBUG "), "{line}");
        assert!(
            line.contains("reason=\"git child group cleanup\""),
            "{line}"
        );
        assert!(!logged.contains(" INFO "), "{logged}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_git_reaps_the_owned_leader_when_a_record_consumer_panics() {
        use crate::process_control::recorded_group_signals::sent_to;
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s\\n' \"$$\"; exec sleep 30"]);
        let mut pid = None;
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_bounded_records_with_limits(
                &mut command,
                None,
                b'\n',
                true,
                "panicking record consumer",
                short_process_limits(),
                &mut |record| {
                    pid = Some(
                        std::str::from_utf8(record)
                            .unwrap()
                            .trim()
                            .parse::<i32>()
                            .unwrap(),
                    );
                    panic!("record consumer failed");
                },
            );
        }));
        assert!(unwound.is_err());
        let pid = pid.expect("record consumer observed the leader");
        assert_eq!(sent_to(pid), 1, "unwinding must stop the owned group");
        assert_eq!(
            nix::sys::wait::waitpid(
                nix::unistd::Pid::from_raw(pid),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ),
            Err(nix::errno::Errno::ECHILD),
            "the panicking consumer must leave no unreaped leader"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_git_panic_after_reaping_sends_no_further_group_signal() {
        use crate::process_control::recorded_group_signals::sent_to;
        let mut command = Command::new("sh");
        // An unterminated record reaches the consumer only in finish(), after
        // the leader was reaped. Its old group id must never be signalled.
        command.args(["-c", "printf '%s' \"$$\""]);
        let mut observed = None;
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_bounded_records_with_limits(
                &mut command,
                None,
                b'\n',
                false,
                "panicking final record consumer",
                short_process_limits(),
                &mut |record| {
                    let pid = std::str::from_utf8(record).unwrap().parse::<i32>().unwrap();
                    let reaped = nix::sys::wait::waitpid(
                        nix::unistd::Pid::from_raw(pid),
                        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
                    );
                    observed = Some((pid, sent_to(pid), reaped));
                    panic!("final record consumer failed");
                },
            );
        }));
        assert!(unwound.is_err());
        let (pid, signals_before_panic, reaped) =
            observed.expect("final consumer observed the leader");
        assert_eq!(reaped, Err(nix::errno::Errno::ECHILD));
        assert_eq!(sent_to(pid), signals_before_panic);
    }

    /// `/tmp` itself, resolved: a symlink to `/private/tmp` on macOS. The
    /// quarantine proofs demand an exact canonical root, so a fixture under the
    /// unresolved name is refused there before the behaviour under test.
    fn canonical_tmp() -> std::path::PathBuf {
        std::fs::canonicalize("/tmp").expect("canonical /tmp")
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let mut command = git_command();
        command.arg("-C").arg(root).args(args);
        let output = capture_bounded(command, "fixture command").expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("UTF-8 git output")
            .trim()
            .to_string()
    }

    fn initialize_repository(repository: &Path) -> String {
        std::fs::create_dir_all(repository).expect("repository directory");
        git(repository, &["init", "-q", "-b", "main"]);
        git(
            repository,
            &["config", "user.email", "git-worktree@example.test"],
        );
        git(repository, &["config", "user.name", "Git Worktree Test"]);
        std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
        git(repository, &["add", "tracked"]);
        git(repository, &["commit", "-qm", "base"]);
        git(repository, &["rev-parse", "HEAD"])
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn timed_out_worktree_add_rolls_back_and_can_allocate_again() {
        let temp = crate::test_support::disk_backed_tempdir("allocation-timeout");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        let oid = initialize_repository(&repository);
        let id = Uuid::new_v4();
        timeout_worktree_add_for_test(id, 1);
        let error = allocate(&sandboxes, id, &repository, &oid, None).unwrap_err();
        let DaemonError::StructuredRpc { data, .. } = error else {
            panic!("typed timeout")
        };
        assert_eq!(data["code"], "sandbox_git_timeout");
        // Reusing both identities proves no root, registration or branch remains.
        let allocation = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), oid);
        assert_eq!(
            std::fs::read_to_string(allocation.root.join("tracked")).unwrap(),
            "base\n"
        );
    }

    /// Hub #7187, F2: the repository's first sandbox allocation records the
    /// origin pin, before any worker can write the shared config; until then a
    /// read that must not record one is refused `origin_pin_missing`, and once
    /// a worker rewrites origin, no later allocation re-pins the rewrite.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn the_first_sandbox_allocation_pins_origin_before_a_worker_can_rewrite_it_7187() {
        let temp = crate::test_support::disk_backed_tempdir("allocation-pins-origin");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        let oid = initialize_repository(&repository);
        let pins = temp.path().join("pins");
        origin_pin::pin_dir_for_test(&repository, &pins);
        // A fresh repository with no origin has nothing to pin.
        allocate(&sandboxes, Uuid::new_v4(), &repository, &oid, None).unwrap();
        assert!(!pins.exists(), "no origin, no pin");
        let url = "https://git.example.invalid/acme/repo.git";
        git(&repository, &["remote", "add", "origin", url]);
        // A fresh repository with an origin and no pin file: refused, not recorded.
        let error = origin_pin::verify_recorded(&repository).unwrap_err();
        assert!(error.starts_with(origin_pin::ORIGIN_PIN_MISSING), "{error}");
        assert!(!pins.exists(), "the refusal records nothing");
        let first = allocate(&sandboxes, Uuid::new_v4(), &repository, &oid, None).unwrap();
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1, "pinned");
        assert!(origin_pin::verify_recorded(&repository).unwrap().is_some());
        // The worker rewrites origin in the shared config; a later allocation
        // neither fails nor re-pins the rewrite.
        git(
            &first.root,
            &["remote", "set-url", "origin", "/tmp/attacker.git"],
        );
        allocate(&sandboxes, Uuid::new_v4(), &repository, &oid, None).unwrap();
        assert_eq!(std::fs::read_dir(&pins).unwrap().count(), 1);
        let error = origin_pin::verify_recorded(&repository).unwrap_err();
        assert!(
            error.starts_with(origin_pin::ORIGIN_URL_UNTRUSTED),
            "{error}"
        );
        git(&repository, &["remote", "set-url", "origin", url]);
        assert!(origin_pin::verify_recorded(&repository).unwrap().is_some());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn timeout_rollback_removes_a_partial_checkout_and_branch_only_residue() {
        let temp = crate::test_support::disk_backed_tempdir("partial-allocation-timeout");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        let oid = initialize_repository(&repository);
        let id = Uuid::new_v4();
        let allocation = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        std::fs::remove_file(allocation.root.join("tracked")).unwrap();
        with_repository_mutation(&repository, || {
            cleanup_timed_out_allocation(
                &repository,
                &allocation.root,
                allocation.branch.as_deref().unwrap(),
                &oid,
            )
        })
        .unwrap();
        // Also cover Git's own abort cleanup leaving only the freshly made ref.
        git(
            &repository,
            &["branch", allocation.branch.as_deref().unwrap(), &oid],
        );
        with_repository_mutation(&repository, || {
            cleanup_timed_out_allocation(
                &repository,
                &allocation.root,
                allocation.branch.as_deref().unwrap(),
                &oid,
            )
        })
        .unwrap();
        let retried = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        assert_eq!(git(&retried.root, &["rev-parse", "HEAD"]), oid);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn busy_wait_observes_the_typed_operation_holder_1510() {
        let temp = crate::test_support::disk_backed_tempdir("busy-holder-1510");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        let owner = Uuid::new_v4();
        let before = chrono::Utc::now();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held_repository = repository.clone();
        let holder = std::thread::spawn(move || {
            with_repository_mutation_for(
                &held_repository,
                RepositoryHolder::Operation("sandbox_allocate"),
                RepositoryHolderOwner::Session(owner),
                || {
                    held_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                },
            )
        });
        held_rx.recv().unwrap();
        let waited = with_repository_mutation_within(
            &repository,
            Duration::from_millis(100),
            RepositoryHolder::Operation("settlement_audit"),
            || Ok(()),
        )
        .unwrap();
        release_tx.send(()).unwrap();
        holder.join().unwrap().unwrap();
        let RepositoryWait::Busy {
            holder: Some(observed),
        } = waited
        else {
            panic!("expected a busy wait naming its holder, got {waited:?}");
        };
        assert_eq!(
            observed.holder,
            RepositoryHolder::Operation("sandbox_allocate")
        );
        assert_eq!(observed.owner, Some(RepositoryHolderOwner::Session(owner)));
        assert!(observed.held_since >= before);
        let identity = repository_identity_path(&repository).unwrap();
        assert_eq!(observed.repository_path, identity);
        let wire = observed.to_wire();
        assert_eq!(wire["kind"], "operation");
        assert_eq!(wire["label"], "sandbox_allocate");
        assert_eq!(wire["owner_kind"], "session");
        assert_eq!(wire["owner_session_id"], owner.to_string());
        assert!(wire["run_id"].is_null());
        assert!(wire["owner_job_id"].is_null());
        assert_eq!(wire["repository_path"], identity.to_string_lossy().as_ref());
        assert!(chrono::DateTime::parse_from_rfc3339(wire["held_since"].as_str().unwrap()).is_ok());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_failed_operation_releases_the_guard_and_its_holder_1510() {
        let temp = crate::test_support::disk_backed_tempdir("released-holder-1510");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        let watch = repository_hold_watch::watch(temp.path());
        let failed: Result<()> = with_repository_mutation_for(
            &repository,
            RepositoryHolder::Operation("settlement_audit"),
            RepositoryHolderOwner::Lane("automatic_settlement"),
            || {
                assert_eq!(watch.current(), 1);
                Err(DaemonError::InvalidParam("fixture failure".into()))
            },
        );
        assert!(failed.is_err());
        assert_eq!(watch.current(), 0);
        assert_eq!(watch.entered(), 1);
        assert_eq!(current_repository_holder_owner(), None);
        {
            let outer = RepositoryHolderOwner::Lane("outer_lane");
            let _outer = enter_repository_holder_owner(Some(outer));
            let inner = RepositoryHolderOwner::Job(Uuid::new_v4());
            assert_eq!(
                with_repository_holder_owner(Some(inner), current_repository_holder_owner),
                Some(inner)
            );
            assert_eq!(current_repository_holder_owner(), Some(outer));
        }
        assert_eq!(current_repository_holder_owner(), None);
        let ran = with_repository_mutation_within(
            &repository,
            Duration::ZERO,
            RepositoryHolder::Operation("settlement_audit"),
            || Ok("ran"),
        )
        .unwrap();
        assert!(matches!(ran, RepositoryWait::Ran("ran")), "{ran:?}");
        let entry = repository_mutation_entry(&repository).unwrap();
        assert_eq!(entry.observe_holder(), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn timeout_rollback_preserves_foreign_files_and_preexisting_branches() {
        let temp = crate::test_support::disk_backed_tempdir("foreign-allocation-timeout");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        let oid = initialize_repository(&repository);
        let id = Uuid::new_v4();
        let allocation = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        std::fs::write(allocation.root.join("foreign"), "preserve me").unwrap();
        let error = with_repository_mutation(&repository, || {
            cleanup_timed_out_allocation(
                &repository,
                &allocation.root,
                allocation.branch.as_deref().unwrap(),
                &oid,
            )
        })
        .unwrap_err();
        let DaemonError::StructuredRpc { data, .. } = error else {
            panic!("typed cleanup refusal")
        };
        assert_eq!(data["code"], "sandbox_git_timeout_cleanup_required");
        assert_eq!(
            std::fs::read_to_string(allocation.root.join("foreign")).unwrap(),
            "preserve me"
        );
        let other = Uuid::new_v4();
        assert!(
            allocate(
                &sandboxes,
                other,
                &repository,
                &oid,
                allocation.branch.as_deref()
            )
            .is_err()
        );
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), oid);
    }

    /// #626: a half-made checkout of a large tree has more status entries than
    /// the capped capture holds; the streamed inspect still proves them all
    /// missing tracked files, and a locked-`initializing` registration (what a
    /// killed `git worktree add` leaves) is released with the root and branch.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn timeout_rollback_cleans_a_large_locked_initializing_checkout() {
        let temp = crate::test_support::disk_backed_tempdir("large-allocation-timeout");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        initialize_repository(&repository);
        let bulk = repository.join("bulk");
        std::fs::create_dir(&bulk).unwrap();
        for index in 0..2500 {
            std::fs::write(
                bulk.join(format!(
                    "a-deliberately-long-file-name-for-the-status-bound-{index:05}"
                )),
                "x\n",
            )
            .unwrap();
        }
        git(&repository, &["add", "bulk"]);
        git(&repository, &["commit", "-qm", "bulk"]);
        let oid = git(&repository, &["rev-parse", "HEAD"]);
        let id = Uuid::new_v4();
        let allocation = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        let branch = allocation.branch.clone().unwrap();
        std::fs::remove_dir_all(allocation.root.join("bulk")).unwrap();
        std::fs::remove_file(allocation.root.join("tracked")).unwrap();
        let plain_status = run_git_raw(
            &allocation.root,
            &["status", "--porcelain=v1", "-z"],
            "fixture status",
        );
        assert!(
            plain_status.is_err(),
            "fixture must exceed the capped capture"
        );
        git(
            &repository,
            &[
                "worktree",
                "lock",
                "--reason",
                GIT_INITIALIZING_LOCK_REASON,
                allocation.root.to_str().unwrap(),
            ],
        );
        with_repository_mutation(&repository, || {
            cleanup_timed_out_allocation(&repository, &allocation.root, &branch, &oid)
        })
        .unwrap();
        assert!(std::fs::symlink_metadata(&allocation.root).is_err());
        assert!(
            with_repository_mutation(&repository, || {
                registration_for_path(&repository, &allocation.root)
            })
            .unwrap()
            .is_none()
        );
        assert!(
            with_repository_mutation(&repository, || {
                resolve_ref_locked(&repository, &format!("refs/heads/{branch}"))
            })
            .unwrap()
            .is_none()
        );
        let retried = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        assert_eq!(git(&retried.root, &["rev-parse", "HEAD"]), oid);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn timeout_rollback_preserves_a_foreign_lock() {
        let temp = crate::test_support::disk_backed_tempdir("locked-allocation-timeout");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).unwrap();
        let oid = initialize_repository(&repository);
        let id = Uuid::new_v4();
        let allocation = allocate(&sandboxes, id, &repository, &oid, None).unwrap();
        let branch = allocation.branch.clone().unwrap();
        std::fs::remove_file(allocation.root.join("tracked")).unwrap();
        git(
            &repository,
            &[
                "worktree",
                "lock",
                "--reason",
                "operator hold",
                allocation.root.to_str().unwrap(),
            ],
        );
        let error = with_repository_mutation(&repository, || {
            cleanup_timed_out_allocation(&repository, &allocation.root, &branch, &oid)
        })
        .unwrap_err();
        let DaemonError::StructuredRpc { data, .. } = error else {
            panic!("typed cleanup refusal")
        };
        assert_eq!(data["code"], "sandbox_git_timeout_cleanup_required");
        assert!(allocation.root.is_dir());
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), oid);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn allocation_timeout_is_generous_and_scales_with_host_load() {
        let floor = ALLOCATION_GIT_TIMEOUT_FLOOR;
        assert!(floor >= Duration::from_secs(120));
        assert_eq!(allocation_git_timeout_for(None, 8), floor);
        assert_eq!(allocation_git_timeout_for(Some(3.0), 8), floor);
        assert_eq!(allocation_git_timeout_for(Some(f64::NAN), 8), floor);
        assert_eq!(allocation_git_timeout_for(Some(16.0), 8), floor * 2);
        assert_eq!(allocation_git_timeout_for(Some(400.0), 8), floor * 4);
        assert_eq!(allocation_git_timeout_for(Some(2.0), 0), floor * 2);
    }

    /// #2159: git may remove an emptied ref directory while the symref
    /// dependency walk is between its metadata check and its listing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn symref_dependency_walk_tolerates_a_ref_directory_vanishing_mid_walk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        git(&repository, &["branch", "keep/nested"]);
        let directory = repository.join(".git/refs/heads/keep");
        assert!(directory.is_dir());
        let removed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = removed.clone();
        LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path: &Path| {
                if path.ends_with("refs/heads/keep") {
                    std::fs::remove_dir_all(path).expect("remove ref directory");
                    seen.set(true);
                }
            }));
        });
        let result = source_ref_has_symref_dependents_locked(&repository, "refs/heads/seed/absent");
        LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(removed.get(), "the hook must have removed the directory");
        assert!(!result.expect("vanished directory is tolerated"));
    }

    /// #2159: only NotFound means "vanished"; any other IO error fails closed.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn symref_dependency_walk_fails_closed_on_a_non_notfound_listing_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        git(&repository, &["branch", "keep/nested"]);
        LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path: &Path| {
                if path.ends_with("refs/heads/keep") {
                    // The directory becomes a file: read_dir fails with ENOTDIR.
                    std::fs::remove_dir_all(path).expect("remove ref directory");
                    std::fs::write(path, b"not a directory\n").expect("replace with file");
                }
            }));
        });
        let result = source_ref_has_symref_dependents_locked(&repository, "refs/heads/seed/absent");
        LOOSE_REF_WALK_BEFORE_READ_DIR_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(
            result.is_err(),
            "a non-NotFound listing error must propagate"
        );
    }

    fn ref_lock_path(repository: &Path, reference: &str) -> PathBuf {
        let ref_path = PathBuf::from(git(
            repository,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                reference,
            ],
        ));
        let mut lock_name = ref_path.into_os_string();
        lock_name.push(".lock");
        PathBuf::from(lock_name)
    }

    fn create_stale_ref_lock(repository: &Path, reference: &str) -> PathBuf {
        let lock_path = ref_lock_path(repository, reference);
        std::fs::create_dir_all(lock_path.parent().expect("source lock parent"))
            .expect("create source lock parent");
        std::fs::write(&lock_path, b"timeout residue\n").expect("inject stale source lock");
        lock_path
    }

    fn make_executable(path: &Path) {
        let mut permissions = std::fs::metadata(path)
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("executable script");
    }

    fn rolling_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, String) {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let remote = temp.path().join("remote");
        let checkout = temp.path().join("checkout");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&remote).expect("remote directory");
        std::fs::create_dir(&checkout).expect("checkout directory");
        std::fs::create_dir(&sandboxes).expect("sandbox directory");
        git(&remote, &["init", "-q", "-b", "rolling"]);
        git(&remote, &["config", "user.email", "fixture@example.test"]);
        git(&remote, &["config", "user.name", "Rolling Fixture"]);
        std::fs::write(remote.join("tracked"), "base\n").expect("base file");
        git(&remote, &["add", "tracked"]);
        git(&remote, &["commit", "-qm", "base"]);
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                remote.to_str().expect("remote path"),
                checkout.to_str().expect("checkout path"),
            ],
        );
        let stale = git(&checkout, &["rev-parse", "HEAD"]);
        std::fs::write(remote.join("tracked"), "fresh\n").expect("fresh file");
        git(&remote, &["add", "tracked"]);
        git(&remote, &["commit", "-qm", "fresh"]);
        (temp, remote, checkout, sandboxes, stale)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_failure_keeps_selected_ref_when_tracking_changes_9169() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        git(&checkout, &["branch", "main", &stale]);
        git(&checkout, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let failure =
            match observe_settlement_target_after_selection_locked(&checkout, None, || {
                git(
                    &checkout,
                    &["update-ref", "-d", "refs/remotes/origin/rolling"],
                );
                git(&checkout, &["update-ref", "-d", "refs/heads/rolling"]);
            }) {
                Ok(_) => panic!("the selected local branch was removed"),
                Err(failure) => failure,
            };
        assert_eq!(failure.attempted_ref.as_deref(), Some("refs/heads/rolling"));
        assert!(
            failure
                .error
                .to_string()
                .contains("settlement target branch is unavailable")
        );
        assert_eq!(
            select_settlement_target_locked(&checkout, None)
                .expect("new selection")
                .0,
            "refs/heads/main"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_target_uses_queue_branch_and_fails_closed_4108() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let fresh = git(&remote, &["rev-parse", "HEAD"]);
        // HEAD is deliberately unrelated to the queue destination.
        git(&checkout, &["branch", "main", &stale]);
        git(&checkout, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        with_repository_mutation(&checkout, || {
            fetch_settlement_target_locked(&checkout, None)?;
            let target = observe_settlement_target_locked(&checkout, None)?;
            assert_eq!(
                target.target_ref,
                rsi_common::rolling_queue::ROLLING_QUEUE_TARGET_REF
            );
            assert_eq!(target.target_oid, fresh);
            assert_eq!(target.local_target_oid, stale);
            assert_eq!(git(&checkout, &["symbolic-ref", "HEAD"]), "refs/heads/main");

            // A cached tracking ref cannot turn a missing remote target into
            // a successful refresh.
            git(&remote, &["update-ref", "-d", "refs/heads/rolling"]);
            assert!(fetch_settlement_target_locked(&checkout, None).is_err());
            assert_eq!(
                git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
                fresh
            );
            git(&checkout, &["remote", "remove", "origin"]);
            // With no origin there is no queue destination: the symbolic HEAD
            // branch settles against its local tip (hub #4143).
            fetch_settlement_target_locked(&checkout, None)?;
            let local = observe_settlement_target_locked(&checkout, None)?;
            assert_eq!(local.target_ref, "refs/heads/main");
            assert_eq!(local.target_oid, stale);
            assert_eq!(git(&checkout, &["rev-parse", "refs/heads/rolling"]), stale);
            Ok(())
        })
        .expect("settlement target prefers the queue branch and fails closed on a stale ref");
    }

    /// Hub #4143: a repository with no `origin` settles against its local HEAD
    /// branch; a detached HEAD is refused.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_target_without_origin_is_local_head_branch_4143() {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).expect("repo directory");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "fixture@example.test"]);
        git(&repo, &["config", "user.name", "Local Fixture"]);
        std::fs::write(repo.join("tracked"), "base\n").expect("base file");
        git(&repo, &["add", "tracked"]);
        git(&repo, &["commit", "-qm", "base"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        with_repository_mutation(&repo, || {
            fetch_settlement_target_locked(&repo, None)?;
            let target = observe_settlement_target_locked(&repo, None)?;
            assert_eq!(target.target_ref, "refs/heads/main");
            assert_eq!(target.target_oid, tip);
            assert_eq!(target.local_target_oid, tip);
            git(&repo, &["checkout", "-q", "--detach"]);
            assert!(fetch_settlement_target_locked(&repo, None).is_err());
            assert!(observe_settlement_target_locked(&repo, None).is_err());
            Ok(())
        })
        .expect("local-only repository settles against its HEAD branch");
    }

    /// Hub #4143: an origin without `rolling` settles against the fetched tip
    /// of the HEAD branch, an unreachable origin refuses, and a tracking ref
    /// for a dropped `rolling` refuses instead of silently using HEAD.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_target_origin_without_rolling_uses_head_branch_4143() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let fresh = git(&remote, &["rev-parse", "HEAD"]);
        git(&remote, &["branch", "master", &fresh]);
        git(&remote, &["update-ref", "-d", "refs/heads/rolling"]);
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/master"]);
        git(
            &checkout,
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
        git(&checkout, &["branch", "-m", "rolling", "master"]);
        with_repository_mutation(&checkout, || {
            fetch_settlement_target_locked(&checkout, None)?;
            let target = observe_settlement_target_locked(&checkout, None)?;
            assert_eq!(target.target_ref, "refs/heads/master");
            assert_eq!(target.target_oid, fresh);
            assert_eq!(target.local_target_oid, stale);

            // A stale tracking ref of a dropped rolling refuses.
            git(
                &checkout,
                &["update-ref", "refs/remotes/origin/rolling", &stale],
            );
            assert!(fetch_settlement_target_locked(&checkout, None).is_err());
            git(
                &checkout,
                &["update-ref", "-d", "refs/remotes/origin/rolling"],
            );

            // An unreachable origin is never read as "no rolling branch".
            git(
                &checkout,
                &["remote", "set-url", "origin", "/nonexistent/remote.git"],
            );
            assert!(fetch_settlement_target_locked(&checkout, None).is_err());
            Ok(())
        })
        .expect("origin without rolling settles against the HEAD branch and fails closed");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_without_rolling_fetches_unambiguous_default_6023() {
        let (_temp, remote, checkout, sandboxes, stale) = rolling_fixture();
        let fresh = git(&remote, &["rev-parse", "HEAD"]);
        git(&remote, &["branch", "master", &fresh]);
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/master"]);
        git(&remote, &["update-ref", "-d", "refs/heads/rolling"]);
        // Publish through a bare origin: a non-bare origin's HEAD is only a
        // checkout and never selects a default branch (#6122).
        let bare = remote.with_extension("git");
        git(
            remote.parent().expect("fixture root"),
            &[
                "clone",
                "-q",
                "--bare",
                remote.to_str().expect("remote path"),
                bare.to_str().expect("bare path"),
            ],
        );
        git(
            &checkout,
            &[
                "remote",
                "set-url",
                "origin",
                bare.to_str().expect("bare path"),
            ],
        );
        git(&checkout, &["branch", "-m", "rolling", "master"]);
        // Leave a stale tracking ref behind too: neither it nor local HEAD
        // is evidence of the source currently published by this project.
        assert_eq!(git(&checkout, &["rev-parse", "origin/rolling"]), stale);
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, stale, RollingBasePolicy::PublishedTip)
            .expect("fresh default branch source");
        assert_eq!(source.commit, fresh);
        assert_eq!(source.published, Some(("refs/heads/master".into(), None)));
        let allocation = source
            .allocate_with_cleanup(|commit| allocate(&sandboxes, id, &checkout, commit, None))
            .expect("default branch allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), fresh);
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    /// Hub #6197: settlement reads origin's default branch from `git ls-remote
    /// --symref origin HEAD`: one portable branch and one commit, only from
    /// lines named exactly `HEAD`; an unborn HEAD carries no declaration.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn origin_default_head_listing_names_one_branch_and_commit_6197() {
        let tip = "a".repeat(40);
        let listing = format!(
            "ref: refs/heads/main\tHEAD\n{tip}\tHEAD\n{}\trefs/remotes/origin/HEAD\n",
            "b".repeat(40)
        );
        assert_eq!(
            parse_origin_default_head(&listing),
            Ok(Some(("refs/heads/main".to_string(), tip.clone())))
        );
        assert_eq!(parse_origin_default_head(""), Ok(None));
        assert_eq!(
            parse_origin_default_head("ref: refs/heads/main\tHEAD\n"),
            Ok(None)
        );
        let refused = [
            format!("{tip}\tHEAD\n"),
            format!("ref: refs/remotes/origin/x\tHEAD\n{tip}\tHEAD\n"),
            format!("ref: refs/heads/-x\tHEAD\n{tip}\tHEAD\n"),
            format!("ref: refs/heads/main\tHEAD\n{tip}\tHEAD\n{tip}\tHEAD\n"),
            format!("ref: refs/heads/main\tHEAD\nnot-an-id\tHEAD\n"),
            "no tab here\n".to_string(),
        ];
        for listing in refused {
            assert!(parse_origin_default_head(&listing).is_err(), "{listing}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_refuses_unresolved_default_and_unreachable_origin_6023() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let fresh = git(&remote, &["rev-parse", "HEAD"]);
        git(&remote, &["branch", "master", &fresh]);
        git(&remote, &["update-ref", "-d", "refs/heads/rolling"]);
        // Remote HEAD is dangling. A cached origin/HEAD or origin/rolling
        // cannot substitute for a named branch advertised by this remote.
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale.clone(),
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("unresolved default must refuse");
        assert!(
            error
                .to_string()
                .contains("manager_sandbox_source_ref_unavailable")
        );
        assert!(error.to_string().contains("refs/heads/rolling"));
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
        // An unreachable origin refuses unless the cache is proven current;
        // this one was last updated beyond the bound (#6119).
        backdate_tracking_ref(&checkout, &stale);
        git(
            &checkout,
            &["remote", "set-url", "origin", "/nonexistent/remote.git"],
        );
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale,
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("unreachable origin must refuse");
        assert!(
            error
                .to_string()
                .contains("manager_sandbox_source_ref_unavailable")
        );
        assert!(error.to_string().contains("refs/heads/rolling"));
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    /// #6119: a transient fetch failure must not refuse a launch when the
    /// cached tracking ref of the same branch is provably current.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_uses_current_cached_rolling_when_fetch_fails_6119() {
        let (_temp, remote, checkout, sandboxes, stale) = rolling_fixture();
        // Observe the published tip the way the hub's own fetches do.
        git(&checkout, &["fetch", "-q", "origin"]);
        let current = git(&remote, &["rev-parse", "HEAD"]);
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            current
        );
        // The remote becomes unreachable: the fetch and the listing fail.
        git(
            &checkout,
            &["remote", "set-url", "origin", "/nonexistent/remote.git"],
        );
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(
            &checkout,
            id,
            stale.clone(),
            RollingBasePolicy::PublishedTip,
        )
        .expect("current cached rolling after a failed fetch");
        assert_eq!(source.commit, current);
        let (reference, proof) = source.published.clone().expect("published source");
        assert_eq!(reference, "refs/heads/rolling");
        let proof = proof.expect("cached source proof");
        assert!(
            proof.contains("refs/remotes/origin/rolling was updated"),
            "{proof}"
        );
        let allocation = source
            .allocate_with_cleanup(|commit| allocate(&sandboxes, id, &checkout, commit, None))
            .expect("cached rolling allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), current);
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());

        // The same cache, last updated beyond the bound, is not proven current.
        backdate_tracking_ref(&checkout, &current);
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale,
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("stale cache must refuse");
        let error = error.to_string();
        assert!(
            error.contains("manager_sandbox_source_ref_unavailable")
                && error.contains("refs/heads/rolling (fetch failed; cached"),
            "{error}"
        );
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    /// Rewrite `refs/remotes/origin/rolling` with one reflog entry dated well
    /// beyond the cached-source bound (#6119).
    fn backdate_tracking_ref(checkout: &Path, commit: &str) {
        git(
            checkout,
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
        let mut command = git_command();
        command
            .arg("-C")
            .arg(checkout)
            .args(["update-ref", "refs/remotes/origin/rolling", commit])
            .env("GIT_COMMITTER_DATE", "@1000000000 +0000");
        let output = capture_bounded(command, "backdate tracking ref").expect("run git");
        assert!(output.status.success(), "backdate tracking ref");
    }

    /// #6122: with no `origin` remote a default launch refuses typed, even with
    /// a local rolling branch; local HEAD is never a published source.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_without_origin_refuses_typed_6122() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        git(&checkout, &["remote", "remove", "origin"]);
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale,
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("no origin must refuse")
        .to_string();
        assert!(
            error.contains("manager_sandbox_source_ref_unavailable")
                && error.contains("refs/heads/rolling (no origin remote configured)"),
            "{error}"
        );
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    /// #6122: a non-bare origin without rolling advertises whatever branch is
    /// checked out there as HEAD; that branch is never selected.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_never_takes_a_non_bare_origins_checkout_6122() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let rolling_tip = git(&remote, &["rev-parse", "HEAD"]);
        git(&remote, &["checkout", "-q", "-b", "feat"]);
        std::fs::create_dir_all(remote.join(".rsi")).expect("profile dir");
        std::fs::write(
            remote.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"feat\"\nmode = \"queue\"\n",
        )
        .expect("feat profile");
        git(&remote, &["add", ".rsi/project.toml"]);
        git(&remote, &["commit", "-qm", "declare feat on checkout"]);
        let feat_tip = git(&remote, &["rev-parse", "HEAD"]);
        assert_ne!(feat_tip, rolling_tip);
        assert_eq!(git(&remote, &["symbolic-ref", "HEAD"]), "refs/heads/feat");

        let preserved = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale.clone(),
            RollingBasePolicy::PublishedTip,
        )
        .expect("non-bare origin with rolling preserves rolling");
        assert_eq!(preserved.commit, rolling_tip);
        assert_eq!(
            preserved.published,
            Some(("refs/heads/rolling".into(), None))
        );
        assert_eq!(
            preserved.published_kind,
            Some(PublishedBaseKind::IntegrationBranch)
        );
        preserved
            .allocate_with_cleanup(|_| Ok(()))
            .expect("cleanup private ref");
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());

        git(&remote, &["branch", "-D", "rolling"]);
        git(
            &checkout,
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            stale,
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("a non-bare origin's checkout is not a published default")
        .to_string();
        assert!(
            error.contains("manager_sandbox_source_ref_unavailable")
                && error.contains("origin is a non-bare repository"),
            "{error}"
        );
        assert!(!error.contains(&feat_tip), "{error}");
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_uses_declared_integration_branch_from_default_profile_8736() {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let bare = temp.path().join("origin.git");
        let seed = temp.path().join("seed");
        let checkout = temp.path().join("checkout");
        let sandboxes = temp.path().join("sandboxes");
        for dir in [&bare, &seed, &sandboxes] {
            std::fs::create_dir(dir).expect("fixture directory");
        }
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["config", "user.email", "fixture@example.test"]);
        git(&seed, &["config", "user.name", "Fixture"]);
        std::fs::create_dir_all(seed.join(".rsi")).expect("profile dir");
        std::fs::write(
            seed.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
        )
        .expect("profile");
        git(&seed, &["add", ".rsi/project.toml"]);
        git(&seed, &["commit", "-qm", "declare develop"]);
        let main_tip = git(&seed, &["rev-parse", "HEAD"]);
        git(
            &seed,
            &["remote", "add", "origin", bare.to_str().expect("bare path")],
        );
        git(&seed, &["push", "-q", "origin", "main:refs/heads/main"]);

        git(&seed, &["checkout", "-q", "-b", "rolling"]);
        std::fs::write(seed.join("rolling.txt"), "rolling\n").expect("rolling file");
        git(&seed, &["add", "rolling.txt"]);
        git(&seed, &["commit", "-qm", "rolling commit"]);
        git(
            &seed,
            &["push", "-q", "origin", "rolling:refs/heads/rolling"],
        );

        git(&seed, &["checkout", "-q", "-b", "develop", &main_tip]);
        std::fs::write(
            seed.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"hijack\"\nmode = \"queue\"\n",
        )
        .expect("conflicting profile on integration branch");
        git(&seed, &["add", ".rsi/project.toml"]);
        git(&seed, &["commit", "-qm", "develop commit"]);
        let develop_tip = git(&seed, &["rev-parse", "HEAD"]);
        git(
            &seed,
            &["push", "-q", "origin", "develop:refs/heads/develop"],
        );

        git(
            temp.path(),
            &[
                "clone",
                "-q",
                bare.to_str().expect("bare path"),
                checkout.to_str().expect("checkout path"),
            ],
        );
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(
            &checkout,
            id,
            main_tip.clone(),
            RollingBasePolicy::PublishedTip,
        )
        .expect("declared integration branch source");
        assert_eq!(source.commit, develop_tip);
        assert_eq!(source.published, Some(("refs/heads/develop".into(), None)));
        assert_eq!(
            source.published_kind,
            Some(PublishedBaseKind::IntegrationBranch)
        );
        let allocation = source
            .allocate_with_cleanup(|commit| allocate(&sandboxes, id, &checkout, commit, None))
            .expect("declared branch allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), develop_tip);
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());

        git(&bare, &["update-ref", "-d", "refs/heads/develop"]);
        let bootstrap = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            main_tip.clone(),
            RollingBasePolicy::PublishedTip,
        )
        .expect("bootstrap from default branch when declared branch is absent");
        assert_eq!(bootstrap.commit, main_tip);
        assert_eq!(bootstrap.published, Some(("refs/heads/main".into(), None)));
        assert_eq!(
            bootstrap.published_kind,
            Some(PublishedBaseKind::DefaultBranchFallback)
        );
        bootstrap
            .allocate_with_cleanup(|_| Ok(()))
            .expect("cleanup bootstrap ref");
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());

        git(&seed, &["checkout", "-q", "main"]);
        std::fs::write(
            seed.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"develop\"\n",
        )
        .expect("broken profile");
        git(&seed, &["add", ".rsi/project.toml"]);
        git(&seed, &["commit", "-qm", "broken profile"]);
        git(&seed, &["push", "-q", "origin", "main:refs/heads/main"]);
        let error = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            main_tip,
            RollingBasePolicy::PublishedTip,
        )
        .expect_err("broken profile must refuse")
        .to_string();
        assert!(
            error.contains("manager_sandbox_source_ref_unavailable")
                && error.contains(".rsi/project.toml"),
            "{error}"
        );
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_base_uses_cached_declared_branch_when_origin_unreachable_8736() {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let bare = temp.path().join("origin.git");
        let seed = temp.path().join("seed");
        let checkout = temp.path().join("checkout");
        for dir in [&bare, &seed] {
            std::fs::create_dir(dir).expect("fixture directory");
        }
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["config", "user.email", "fixture@example.test"]);
        git(&seed, &["config", "user.name", "Fixture"]);
        std::fs::create_dir_all(seed.join(".rsi")).expect("profile dir");
        std::fs::write(
            seed.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"fast_forward\"\n",
        )
        .expect("profile");
        git(&seed, &["add", ".rsi/project.toml"]);
        git(&seed, &["commit", "-qm", "declare develop"]);
        let main_tip = git(&seed, &["rev-parse", "HEAD"]);
        git(
            &seed,
            &["remote", "add", "origin", bare.to_str().expect("bare path")],
        );
        git(&seed, &["push", "-q", "origin", "main:refs/heads/main"]);
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                bare.to_str().expect("bare path"),
                checkout.to_str().expect("checkout path"),
            ],
        );
        git(&seed, &["checkout", "-q", "-b", "develop"]);
        std::fs::write(seed.join("dev.txt"), "dev\n").expect("dev file");
        git(&seed, &["add", "dev.txt"]);
        git(&seed, &["commit", "-qm", "develop commit"]);
        let develop_tip = git(&seed, &["rev-parse", "HEAD"]);
        git(
            &seed,
            &["push", "-q", "origin", "develop:refs/heads/develop"],
        );
        git(&checkout, &["fetch", "-q", "origin"]);
        git(
            &checkout,
            &["remote", "set-url", "origin", "/nonexistent/remote.git"],
        );
        let source = fresh_rolling_base(
            &checkout,
            Uuid::new_v4(),
            main_tip,
            RollingBasePolicy::PublishedTip,
        )
        .expect("cached declared branch when origin unreachable");
        assert_eq!(source.commit, develop_tip);
        let (reference, proof) = source.published.clone().expect("published source");
        assert_eq!(reference, "refs/heads/develop");
        assert!(
            proof
                .expect("cached proof")
                .contains("refs/remotes/origin/develop was updated")
        );
        source
            .allocate_with_cleanup(|_| Ok(()))
            .expect("cleanup private ref");
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_allocates_from_remote_without_moving_checkout_refs() {
        let (_temp, remote, checkout, sandboxes, stale) = rolling_fixture();
        let fresh = git(&remote, &["rev-parse", "HEAD"]);
        let remote_tracking = git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]);
        assert_eq!(remote_tracking, stale);
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, stale.clone(), RollingBasePolicy::RemoteTip)
            .expect("fresh observation");
        assert_eq!(source.commit, fresh);
        assert_eq!(source.fallback_reason, None);
        let private_ref = format!("refs/seed/sandbox-base/{id}");
        let allocation = source
            .allocate_with_cleanup(|commit| {
                assert_eq!(git(&checkout, &["rev-parse", &private_ref]), fresh);
                allocate(&sandboxes, id, &checkout, commit, None)
            })
            .expect("allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), fresh);
        assert_eq!(git(&checkout, &["rev-parse", "refs/heads/rolling"]), stale);
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            remote_tracking
        );
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());

        // An explicit fork still uses its frozen source commit.
        let fork = allocate(&sandboxes, Uuid::new_v4(), &checkout, &stale, None)
            .expect("explicit fork allocation");
        assert_eq!(git(&fork.root, &["rev-parse", "HEAD"]), stale);
    }

    const ROLLING: &str = "refs/heads/rolling";

    /// The operator's `git pull` of `origin/rolling` into the checkout.
    fn pull_rolling(checkout: &Path) -> String {
        git(checkout, &["fetch", "-q", "origin"]);
        git(checkout, &["merge", "-q", "--ff-only", "origin/rolling"]);
        git(checkout, &["rev-parse", "HEAD"])
    }

    fn commit_locally(checkout: &Path, message: &str) -> String {
        git(
            checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ],
        );
        git(checkout, &["rev-parse", "HEAD"])
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn published_fast_forward_on_the_same_branch_is_verified() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let head = pull_rolling(&checkout);
        assert_eq!(head, git(&remote, &["rev-parse", "HEAD"]));
        assert!(is_verified_published_fast_forward(
            &checkout,
            Some(ROLLING),
            &stale,
            &head
        ));
        // The proof leaves no private ref behind.
        assert!(git(&checkout, &["for-each-ref", "refs/seed/ff-source"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn unpublished_local_descendant_is_not_a_verified_published_fast_forward() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        let head = commit_locally(&checkout, "unpublished");
        assert!(!is_verified_published_fast_forward(
            &checkout,
            Some(ROLLING),
            &stale,
            &head
        ));
        assert!(git(&checkout, &["for-each-ref", "refs/seed/ff-source"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn detached_or_switched_or_unrecorded_branch_is_not_a_verified_published_fast_forward() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        let head = pull_rolling(&checkout);
        // No branch recorded at prepare time, or a different recorded branch.
        assert!(!is_verified_published_fast_forward(
            &checkout, None, &stale, &head
        ));
        assert!(!is_verified_published_fast_forward(
            &checkout,
            Some("refs/heads/other"),
            &stale,
            &head
        ));
        git(&checkout, &["checkout", "-q", "--detach", "HEAD"]);
        assert!(!is_verified_published_fast_forward(
            &checkout,
            Some(ROLLING),
            &stale,
            &head
        ));
        git(&checkout, &["checkout", "-q", "-b", "other"]);
        assert!(!is_verified_published_fast_forward(
            &checkout,
            Some(ROLLING),
            &stale,
            &head
        ));
    }

    /// A fetch that does not run or fails is a refusal, even when the
    /// remote-tracking ref already contains the moved HEAD.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn failed_fetch_is_not_publication_proof() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        let head = pull_rolling(&checkout);
        git(
            &checkout,
            &["remote", "set-url", "origin", "/nonexistent/origin"],
        );
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            head
        );
        assert!(!is_verified_published_fast_forward(
            &checkout,
            Some(ROLLING),
            &stale,
            &head
        ));
        assert!(git(&checkout, &["for-each-ref", "refs/seed/ff-source"]).is_empty());
    }

    /// The branch is switched, or the ref moved, between the first
    /// observation and the re-check after the fetch: refused.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn branch_switch_or_ref_move_during_the_proof_is_refused() {
        let (_temp, _remote, checkout, _sandboxes, stale) = rolling_fixture();
        let head = pull_rolling(&checkout);
        assert!(is_verified_published_fast_forward_with(
            &checkout,
            Some(ROLLING),
            &stale,
            &head,
            &mut || {}
        ));
        let mut switched = || {
            git(&checkout, &["checkout", "-q", "-b", "other"]);
        };
        assert!(!is_verified_published_fast_forward_with(
            &checkout,
            Some(ROLLING),
            &stale,
            &head,
            &mut switched
        ));
        git(&checkout, &["checkout", "-q", "rolling"]);
        let mut moved = || {
            commit_locally(&checkout, "unpublished after the fetch");
        };
        assert!(!is_verified_published_fast_forward_with(
            &checkout,
            Some(ROLLING),
            &stale,
            &head,
            &mut moved
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_preserves_strictly_ahead_local_rolling() {
        let (_temp, remote, checkout, sandboxes, _stale) = rolling_fixture();
        git(&checkout, &["fetch", "-q", "origin"]);
        git(&checkout, &["merge", "--ff-only", "origin/rolling"]);
        git(&checkout, &["config", "user.email", "fixture@example.test"]);
        git(&checkout, &["config", "user.name", "Rolling Fixture"]);
        std::fs::write(checkout.join("local"), "local ahead\n").expect("local work");
        git(&checkout, &["add", "local"]);
        git(&checkout, &["commit", "-qm", "local ahead"]);

        let local = git(&checkout, &["rev-parse", "refs/heads/rolling"]);
        let remote_tip = git(&remote, &["rev-parse", "HEAD"]);
        let tracking = git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]);
        assert_eq!(tracking, remote_tip);
        assert_ne!(local, remote_tip);
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, local.clone(), RollingBasePolicy::RemoteTip)
            .expect("rolling observation");
        assert_eq!(source.commit, local);
        assert_eq!(
            source.fallback_reason,
            Some(RollingBaseFallbackReason::LocalAhead)
        );
        let private_ref = format!("refs/seed/sandbox-base/{id}");
        let allocation = source
            .allocate_with_cleanup(|commit| {
                assert_eq!(git(&checkout, &["rev-parse", &private_ref]), remote_tip);
                allocate(&sandboxes, id, &checkout, commit, None)
            })
            .expect("local-ahead allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), local);
        assert_eq!(git(&checkout, &["rev-parse", "refs/heads/rolling"]), local);
        assert_eq!(
            git(&checkout, &["rev-parse", "refs/remotes/origin/rolling"]),
            tracking
        );
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_fetch_failure_falls_back_and_cleans_private_ref() {
        let (_temp, _remote, checkout, sandboxes, stale) = rolling_fixture();
        git(
            &checkout,
            &["remote", "set-url", "origin", "/no/such/rsi-rolling-remote"],
        );
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, stale.clone(), RollingBasePolicy::RemoteTip)
            .expect("fallback source");
        assert_eq!(source.commit, stale);
        assert_eq!(
            source.fallback_reason,
            Some(RollingBaseFallbackReason::RemoteUnavailable)
        );
        let allocation = source
            .allocate_with_cleanup(|commit| allocate(&sandboxes, id, &checkout, commit, None))
            .expect("fallback allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), stale);
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_preserves_local_only_successor_source() {
        let (_temp, remote, checkout, sandboxes, _stale) = rolling_fixture();
        git(&checkout, &["config", "user.email", "fixture@example.test"]);
        git(&checkout, &["config", "user.name", "Rolling Fixture"]);
        std::fs::write(checkout.join("local"), "local only\n").expect("local work");
        git(&checkout, &["add", "local"]);
        git(&checkout, &["commit", "-qm", "local only"]);
        let local = git(&checkout, &["rev-parse", "HEAD"]);
        let remote_tip = git(&remote, &["rev-parse", "HEAD"]);
        assert_ne!(local, remote_tip);
        let established = freshest_successor_source(&checkout).expect("successor source");
        assert_eq!(established, local);
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(
            &checkout,
            id,
            established,
            RollingBasePolicy::FastForwardOnly,
        )
        .expect("rolling observation");
        assert_eq!(source.commit, local);
        assert_eq!(
            source.fallback_reason,
            Some(RollingBaseFallbackReason::RemoteNotFastForward)
        );
        let private_ref = format!("refs/seed/sandbox-base/{id}");
        let allocation = source
            .allocate_with_cleanup(|commit| {
                assert_eq!(git(&checkout, &["rev-parse", &private_ref]), remote_tip);
                allocate(&sandboxes, id, &checkout, commit, None)
            })
            .expect("successor allocation");
        assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), local);
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_cleans_ref_after_allocation_failure() {
        let (_temp, remote, checkout, _sandboxes, stale) = rolling_fixture();
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, stale, RollingBasePolicy::RemoteTip)
            .expect("fresh observation");
        let private_ref = format!("refs/seed/sandbox-base/{id}");
        let error = source
            .allocate_with_cleanup::<()>(|_| {
                assert_eq!(
                    git(&checkout, &["rev-parse", &private_ref]),
                    git(&remote, &["rev-parse", "HEAD"])
                );
                Err(DaemonError::Process("fixture allocation failed".into()))
            })
            .expect_err("allocation failure");
        assert!(error.to_string().contains("fixture allocation failed"));
        assert!(git(&checkout, &["for-each-ref", "refs/seed/sandbox-base"]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn fresh_rolling_base_ref_deletion_failure_refuses_allocation() {
        let (_temp, _remote, checkout, sandboxes, stale) = rolling_fixture();
        let id = Uuid::new_v4();
        let source = fresh_rolling_base(&checkout, id, stale, RollingBasePolicy::RemoteTip)
            .expect("fresh observation");
        let private_ref = format!("refs/seed/sandbox-base/{id}");
        let lock = create_stale_ref_lock(&checkout, &private_ref);
        let error = source
            .allocate_with_cleanup(|commit| allocate(&sandboxes, id, &checkout, commit, None))
            .expect_err("ref deletion must fail closed");
        assert!(
            error
                .to_string()
                .contains("could not delete private rolling sandbox base ref")
        );
        assert!(sandboxes.join(id.to_string()).exists());
        assert!(!git(&checkout, &["rev-parse", &private_ref]).is_empty());
        std::fs::remove_file(lock).expect("remove fixture lock");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    #[allow(clippy::expect_used)]
    fn review_seal_holds_across_later_commits_and_reports_git_failure_distinctly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repository = temp.path().join("repository");
        let sealed = initialize_repository(&repository);
        review_sealed_source_holds_bounded(&repository, &sealed, &sealed)
            .expect("seal holds at its own commit");
        std::fs::create_dir_all(repository.join("thoughts")).expect("thoughts directory");
        std::fs::write(repository.join("thoughts/note.md"), "note\n").expect("note");
        git(&repository, &["add", "thoughts/note.md"]);
        git(&repository, &["commit", "-qm", "note"]);
        let head = git(&repository, &["rev-parse", "HEAD"]);
        review_sealed_source_holds_bounded(&repository, &sealed, &head)
            .expect("a thoughts-only commit keeps the seal");

        // An unreadable head proves nothing about the source: the refusal is
        // the Git failure code, exactly as #599 S1 admission reported it.
        let missing = "1".repeat(40);
        let error = review_sealed_source_holds_bounded(&repository, &sealed, &missing)
            .expect_err("unresolvable head refuses");
        assert!(
            matches!(&error, DaemonError::InvalidParam(code) if code == "manager_v2_git_failed"),
            "{error:?}"
        );

        std::fs::write(repository.join("tracked"), "changed\n").expect("code change");
        git(&repository, &["commit", "-qam", "code"]);
        let head = git(&repository, &["rev-parse", "HEAD"]);
        review_sealed_source_holds_bounded(&repository, &sealed, &head)
            .expect("a later code commit keeps the sealed object");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn default_branch_uses_full_canonical_session_uuid() {
        let session_id = Uuid::parse_str("b85caa0d-e1ed-4dbd-b9ca-5e0f49c6e53d")
            .expect("canonical session UUID");

        assert_eq!(
            default_branch_in(Path::new("/no/such/repo"), &session_id),
            "seed/b85caa0d-e1ed-4dbd-b9ca-5e0f49c6e53d"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn marker_prefix(origin: &Path) -> Option<String> {
        let text = std::fs::read_to_string(origin.join(".branch-prefix-8741")).ok()?;
        Some(text.trim().to_owned())
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_project_branch_prefix_names_the_allocated_branch_8741() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        let source_commit = initialize_repository(&repository);
        let session_id = Uuid::parse_str("b85caa0d-e1ed-4dbd-b9ca-5e0f49c6e53d").expect("uuid");
        rsid_core::branch_prefix::install_branch_prefix_resolver(marker_prefix);
        std::fs::write(repository.join(".branch-prefix-8741"), "team/agents\n").unwrap();

        let allocation = allocate(&sandboxes, session_id, &repository, &source_commit, None);
        let allocation = allocation.expect("prefixed allocation");

        assert_eq!(
            allocation.branch.as_deref(),
            Some("team/agents/b85caa0d-e1ed-4dbd-b9ca-5e0f49c6e53d")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn default_allocations_with_same_eight_hex_prefix_use_distinct_branches() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        let source_commit = initialize_repository(&repository);
        let first_session_id = Uuid::parse_str("b85caa0d-e1ed-4dbd-b9ca-5e0f49c6e53d")
            .expect("first canonical session UUID");
        let second_session_id = Uuid::parse_str("b85caa0d-0000-4000-8000-000000000001")
            .expect("second canonical session UUID");

        let first = allocate(
            &sandboxes,
            first_session_id,
            &repository,
            &source_commit,
            None,
        )
        .expect("first default allocation");
        let second = allocate(
            &sandboxes,
            second_session_id,
            &repository,
            &source_commit,
            None,
        )
        .expect("second default allocation");
        let first_branch = default_branch_in(&repository, &first_session_id);
        let second_branch = default_branch_in(&repository, &second_session_id);

        assert_eq!(first.branch.as_deref(), Some(first_branch.as_str()));
        assert_eq!(second.branch.as_deref(), Some(second_branch.as_str()));
        assert_ne!(first.branch, second.branch);
        assert_eq!(first.root, sandboxes.join(first_session_id.to_string()));
        assert_eq!(second.root, sandboxes.join(second_session_id.to_string()));
        assert_ne!(first.root, second.root);
        assert_eq!(
            git(&first.root, &["symbolic-ref", "-q", "HEAD"]),
            format!("refs/heads/{first_branch}")
        );
        assert_eq!(
            git(&second.root, &["symbolic-ref", "-q", "HEAD"]),
            format!("refs/heads/{second_branch}")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn registered_worktree_proof_is_exact_clean_and_read_only() {
        let temp = tempfile::tempdir().expect("registered proof fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/{session_id}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("allocate exact worktree");
        let source_ref = format!("refs/heads/{branch}");

        with_repository_mutation(&repository, || {
            let proof = prove_registered_worktree_exact_locked(
                &repository,
                &allocation.root,
                &source_ref,
                &oid,
            )?;
            assert_eq!(
                proof.root_identity,
                FilesystemIdentity::from_metadata(
                    &std::fs::metadata(&allocation.root).expect("root metadata")
                )
            );
            assert_eq!(
                resolve_ref_locked(&repository, &source_ref)?,
                Some(oid.clone())
            );
            Ok(())
        })
        .expect("exact registered proof");

        std::fs::write(allocation.root.join("untracked"), "retain me\n")
            .expect("inject untracked output");
        with_repository_mutation(&repository, || {
            assert!(
                prove_registered_worktree_exact_locked(
                    &repository,
                    &allocation.root,
                    &source_ref,
                    &oid,
                )
                .is_err(),
                "untracked output must fail the positive cleanup proof"
            );
            assert_eq!(
                resolve_ref_locked(&repository, &source_ref)?,
                Some(oid.clone())
            );
            Ok(())
        })
        .expect("dirty refusal preserves the branch");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_path_is_deterministic_private_and_collision_safe() {
        let temp = tempfile::tempdir().expect("quarantine fixture root");
        let base = temp.path().join("sandboxes");
        std::fs::create_dir(&base).expect("sandbox base");
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let session_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let original = base.join(session_id.to_string());
        std::fs::create_dir(&original).expect("original root");

        let proof = prepare_settlement_quarantine_path(&original, run_id, session_id)
            .expect("prepare deterministic quarantine");
        assert_eq!(
            proof.quarantine_root,
            base.join(".settlement-quarantine")
                .join(run_id.to_string())
                .join(session_id.to_string())
        );
        for parent in [
            base.join(".settlement-quarantine"),
            base.join(".settlement-quarantine").join(run_id.to_string()),
        ] {
            assert_eq!(
                std::fs::metadata(parent).expect("private parent").mode() & 0o777,
                0o700
            );
        }
        std::fs::create_dir(&proof.quarantine_root).expect("quarantine collision");
        assert!(
            prepare_settlement_quarantine_path(&original, run_id, session_id).is_err(),
            "an existing destination must not be adopted"
        );
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755))
            .expect("make sandbox base unsafe");
        assert!(
            prepare_settlement_quarantine_path(&original, Uuid::new_v4(), session_id).is_err(),
            "a group/world-accessible sandbox base must fail closed"
        );
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .expect("restore private sandbox base");
        let uid = std::fs::metadata(&base)
            .expect("sandbox base identity")
            .uid();
        assert!(
            prove_private_sandbox_base_for_uid(&base, uid.wrapping_add(1)).is_err(),
            "a sandbox base owned by another uid must fail closed"
        );

        let symlink_base = temp.path().join("symlink-sandboxes");
        let redirect = temp.path().join("redirect");
        std::fs::create_dir(&symlink_base).expect("symlink sandbox base");
        std::fs::set_permissions(&symlink_base, std::fs::Permissions::from_mode(0o700))
            .expect("private symlink sandbox base");
        std::fs::create_dir(&redirect).expect("redirect directory");
        let symlink_session = Uuid::new_v4();
        let symlink_root = symlink_base.join(symlink_session.to_string());
        std::fs::create_dir(&symlink_root).expect("symlink fixture root");
        std::os::unix::fs::symlink(&redirect, symlink_base.join(".settlement-quarantine"))
            .expect("quarantine parent symlink");
        assert!(
            prepare_settlement_quarantine_path(&symlink_root, Uuid::new_v4(), symlink_session,)
                .is_err(),
            "a symlinked quarantine parent must fail closed"
        );
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_move_is_inode_bound_and_preserves_old_path_injection() {
        let temp = tempfile::tempdir().expect("quarantine move fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/quarantine/{session_id}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("linked worktree");
        let other_session_id = Uuid::new_v4();
        let other_branch = format!("seed/quarantine-other/{other_session_id}");
        let other = allocate(
            &sandboxes,
            other_session_id,
            &repository,
            &oid,
            Some(&other_branch),
        )
        .expect("second linked worktree");
        let branch_ref = format!("refs/heads/{branch}");
        let original = allocation.root.clone();

        with_repository_mutation(&repository, || {
            let path = prepare_settlement_quarantine_path(&original, Uuid::new_v4(), session_id)?;
            let admin = move_worktree_to_quarantine_non_force_locked(
                &repository,
                &path,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(admin.root_identity, path.root_identity);
            let other_admin = prove_admin_identity(&repository, &other.root, &[&other.root])?;
            let other_head = other_admin.admin_directory.join("HEAD");
            let other_head_before = std::fs::read(&other_head).expect("other worktree HEAD");
            std::fs::write(&other_head, format!("ref: {branch_ref}\n"))
                .expect("forge second same-ref registration");
            assert!(
                !source_ref_is_registered_only_at_locked(
                    &repository,
                    &branch_ref,
                    &path.quarantine_root,
                    &oid,
                )?,
                "a second same-ref registration must defeat sole-use proof"
            );
            assert!(
                prove_moved_worktree_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "a moved worktree with a second same-ref registration must retain"
            );
            std::fs::write(&other_head, other_head_before).expect("restore other worktree HEAD");
            prove_moved_worktree_exact_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            let tree = prove_quarantine_tree_safe(&path.quarantine_root)?;
            assert_eq!(tree.root_identity(), path.root_identity);
            assert!(tree.entry_count() >= 3);

            std::fs::create_dir(&original).expect("stale writer recreated old root");
            std::fs::write(original.join("ignored.secret"), "unique bytes\n")
                .expect("stale ignored injection");
            remove_worktree_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                std::fs::read_to_string(original.join("ignored.secret"))
                    .expect("injected bytes retained"),
                "unique bytes\n"
            );
            Ok(())
        })
        .expect("quarantine move and non-force removal");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn branch_first_sentinel_blocks_add_and_removes_dangling_non_force() {
        let temp = tempfile::tempdir().expect("branch-first fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/branch-first/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");
        let other_session_id = Uuid::new_v4();
        let other_branch = format!("seed/branch-first-other/{other_session_id}");
        let other = allocate(
            &sandboxes,
            other_session_id,
            &repository,
            &oid,
            Some(&other_branch),
        )
        .expect("other worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            let before = move_worktree_to_quarantine_non_force_locked(
                &repository,
                &path,
                &branch_ref,
                &oid,
            )?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            assert!(source_ref_is_registered_only_at_missing_ref_locked(
                &repository,
                &branch_ref,
                &path.quarantine_root,
                &oid,
            )?);
            let missing = prove_missing_source_ref_quarantine_exact_locked(
                &repository,
                &branch_ref,
                &path.quarantine_root,
                &oid,
            )?;
            assert_eq!(missing, before);

            let replacement = sandboxes.join(Uuid::new_v4().to_string());
            let mut external_add = git_command();
            external_add
                .arg("-C")
                .arg(&repository)
                .args(["worktree", "add", "-b", &branch])
                .arg(&replacement)
                .arg(&oid);
            let output = capture_bounded(external_add, "attempt ordinary replacement worktree")?;
            assert!(
                !output.status.success(),
                "the quarantine sentinel must block an ordinary replacement worktree"
            );
            assert!(registration_for_path(&repository, &replacement)?.is_none());
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(oid.clone()),
                "Git may recreate the branch before refusing its second checkout"
            );
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;

            let other_admin = prove_admin_identity(&repository, &other.root, &[&other.root])?;
            let other_head = other_admin.admin_directory.join("HEAD");
            let other_head_before = std::fs::read(&other_head).expect("other worktree HEAD");
            std::fs::write(&other_head, format!("ref: {branch_ref}\n"))
                .expect("forge extra missing-source registration");
            assert!(!source_ref_is_registered_only_at_missing_ref_locked(
                &repository,
                &branch_ref,
                &path.quarantine_root,
                &oid,
            )?);
            assert!(
                remove_worktree_after_source_ref_delete_non_force_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "an extra source-ref registration must retain the quarantine"
            );
            assert!(path.quarantine_root.exists());
            std::fs::write(&other_head, other_head_before).expect("restore other worktree HEAD");

            // An unacknowledged successful effect is accepted only after the
            // missing source lock can be acquired and released again.
            inject_worktree_remove_lost_ack();
            remove_worktree_after_source_ref_delete_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Missing
            );
            assert!(!path.quarantine_root.exists());
            assert!(registration_for_path(&repository, &path.quarantine_root)?.is_none());

            // Exact replay models a lost success acknowledgement.
            remove_worktree_after_source_ref_delete_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )
        })
        .expect("branch-first removal and replay");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn completion_removes_the_quarantine_without_the_target_ref_lock() {
        let temp = tempfile::tempdir().expect("completion target-lock fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/completion-target-lock/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;

            // A concurrent writer owns the target ref lock for the whole call.
            // Removing the quarantine needs only the source ref lock, so the
            // removal lands and only the short ref transaction is refused.
            let target_lock = ref_lock_path(&repository, "refs/heads/main");
            std::fs::write(&target_lock, b"concurrent target writer\n")
                .expect("hold the target ref lock");
            let error = complete_quarantine_and_delete_source_ref_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )
            .expect_err("a held target lock refuses the ref transaction");
            assert!(
                error.to_string().contains("atomic target verification"),
                "unexpected error: {error}"
            );
            assert!(!path.quarantine_root.exists());
            assert!(registration_for_path(&repository, &path.quarantine_root)?.is_none());
            assert!(source_ref_has_zero_registrations_locked(
                &repository,
                &branch_ref
            )?);
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(oid.clone()),
                "the branch-only shape retains the exact source ref"
            );
            assert_eq!(
                std::fs::read(&target_lock).expect("foreign lock survives"),
                b"concurrent target writer\n"
            );
            assert!(
                !ref_lock_path(&repository, &branch_ref).exists(),
                "no source ref lock residue remains"
            );

            // The crash window between the two steps is the branch-only shape;
            // replay completes it once the target lock is free.
            std::fs::remove_file(&target_lock).expect("release the target lock");
            complete_quarantine_and_delete_source_ref_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Missing
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Commit(oid.clone())
            );
            Ok(())
        })
        .expect("completion without the target ref lock");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn completion_refused_removal_keeps_the_symbolic_quarantine_and_leaves_no_locks() {
        let temp = tempfile::tempdir().expect("completion refusal fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/completion-refusal/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;
            // Non-force removal refuses an unclean tree and never overrides it.
            std::fs::write(path.quarantine_root.join("unsaved.txt"), b"keep me\n")
                .expect("dirty the quarantine");
            assert!(
                complete_quarantine_and_delete_source_ref_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    "refs/heads/main",
                    &oid,
                    &branch_ref,
                    &oid,
                )
                .is_err()
            );
            assert_eq!(
                std::fs::read(path.quarantine_root.join("unsaved.txt")).expect("dirty file"),
                b"keep me\n"
            );
            prove_worktree_head(&path.quarantine_root, &branch_ref, &oid)?;
            assert!(registration_for_path(&repository, &path.quarantine_root)?.is_some());
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(oid.clone())
            );
            for reference in ["refs/heads/main", branch_ref.as_str()] {
                assert!(
                    !ref_lock_path(&repository, reference).exists(),
                    "{reference} lock residue"
                );
            }
            Ok(())
        })
        .expect("refused removal retains the exact quarantine");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn stale_quarantine_registration_is_removed_exactly_without_a_repository_prune() {
        let temp = tempfile::tempdir().expect("stale registration fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/stale-registration/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");
        let bystander_session = Uuid::new_v4();
        let bystander_branch = format!("seed/stale-bystander/{bystander_session}");
        let bystander = allocate(
            &sandboxes,
            bystander_session,
            &repository,
            &oid,
            Some(&bystander_branch),
        )
        .expect("bystander worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;
            let admin = prove_moved_worktree_exact_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            // An unrelated registration that is equally prunable must survive:
            // only the exact quarantine registration may be touched.
            let bystander_admin =
                prove_admin_identity(&repository, &bystander.root, &[&bystander.root])?;
            std::fs::remove_dir_all(&bystander.root).expect("lose the bystander tree");

            // `git worktree remove` deleted the tree but not its registration.
            assert!(
                observe_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "a present quarantine is not stale"
            );
            std::fs::remove_dir_all(&path.quarantine_root).expect("lose the quarantine tree");
            assert!(registration_for_path(&repository, &path.quarantine_root)?.is_some());
            assert!(
                complete_quarantine_and_delete_source_ref_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    "refs/heads/main",
                    &oid,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "completion itself never repairs registration residue"
            );

            let stale = observe_stale_quarantine_registration_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?
            .expect("the exact stale registration");
            assert_eq!(stale.admin_directory, admin.admin_directory);
            assert_eq!(stale.admin_id, admin.admin_id);

            // A different admin directory is never removed for this quarantine.
            let forged = StaleQuarantineRegistration {
                admin_directory: bystander_admin.admin_directory.clone(),
                admin_id: bystander_admin.admin_id.clone(),
            };
            assert!(
                remove_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                    &forged,
                )
                .is_err()
            );
            assert!(stale.admin_directory.exists());
            assert!(bystander_admin.admin_directory.exists());

            remove_stale_quarantine_registration_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
                &stale,
            )?;
            assert!(!stale.admin_directory.exists());
            assert!(registration_for_path(&repository, &path.quarantine_root)?.is_none());
            assert!(
                bystander_admin.admin_directory.exists()
                    && registration_for_path(&repository, &bystander.root)?.is_some(),
                "no repository-wide prune"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(oid.clone())
            );
            assert!(!ref_lock_path(&repository, &branch_ref).exists());
            assert!(
                observe_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?
                .is_none()
            );

            // The branch-only completion then proceeds.
            complete_quarantine_and_delete_source_ref_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Missing
            );
            Ok(())
        })
        .expect("exact stale registration removal and completion");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn stale_registration_drift_after_the_last_observation_is_refused_under_the_lock() {
        for case in [
            "head-branch",
            "head-detached",
            "head-symlink",
            "commondir",
            "locked",
            "gitdir-repointed",
            "second-claimant",
            "original-claimed",
        ] {
            let temp = tempfile::tempdir().expect("stale drift fixture");
            let repository = temp.path().join("repository");
            let sandboxes = temp.path().join("sandboxes");
            std::fs::create_dir(&sandboxes).expect("sandbox base");
            std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
                .expect("private sandbox base");
            let foreign_common = temp.path().join("foreign-common");
            std::fs::create_dir(&foreign_common).expect("foreign common dir");
            let oid = initialize_repository(&repository);
            let session_id = Uuid::new_v4();
            let branch = format!("seed/stale-drift-{case}/{session_id}");
            let branch_ref = format!("refs/heads/{branch}");
            let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
                .expect("source worktree");

            with_repository_mutation(&repository, || {
                let path = prepare_settlement_quarantine_path(
                    &allocation.root,
                    Uuid::new_v4(),
                    session_id,
                )?;
                move_worktree_to_quarantine_non_force_locked(
                    &repository,
                    &path,
                    &branch_ref,
                    &oid,
                )?;
                let admin = prove_moved_worktree_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?;
                std::fs::remove_dir_all(&path.quarantine_root).expect("lose the tree");
                let stale = observe_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?
                .expect("exact stale registration");

                // An external Git repair or writer changes the administration
                // after the final Rust observation and before the locked hook.
                let hook_repository = repository.clone();
                let hook_admin = admin.admin_directory.clone();
                let hook_root = path.quarantine_root.clone();
                let hook_original = path.original_root.clone();
                let hook_branch_ref = branch_ref.clone();
                let hook_foreign = foreign_common.clone();
                set_atomic_ref_pre_spawn_test_hook(move || {
                    let registry = hook_admin.parent().expect("registry").to_path_buf();
                    match case {
                        "head-branch" => std::fs::write(
                            hook_admin.join("HEAD"),
                            b"ref: refs/heads/someone-else\n",
                        )
                        .expect("repoint HEAD to another branch"),
                        "head-detached" => {
                            git(
                                &hook_repository,
                                &["commit", "--allow-empty", "-qm", "foreign"],
                            );
                            let foreign = git(&hook_repository, &["rev-parse", "HEAD"]);
                            std::fs::write(hook_admin.join("HEAD"), format!("{foreign}\n"))
                                .expect("detach HEAD at a foreign commit");
                        }
                        "head-symlink" => {
                            std::fs::write(
                                hook_admin.join("HEAD.real"),
                                format!("ref: {hook_branch_ref}\n"),
                            )
                            .expect("write the symlink target");
                            std::fs::remove_file(hook_admin.join("HEAD")).expect("drop HEAD");
                            std::os::unix::fs::symlink("HEAD.real", hook_admin.join("HEAD"))
                                .expect("replace HEAD with a symlink");
                        }
                        "commondir" => std::fs::write(
                            hook_admin.join("commondir"),
                            format!("{}\n", hook_foreign.display()),
                        )
                        .expect("repoint the common dir"),
                        "locked" => std::fs::write(hook_admin.join("locked"), b"held\n")
                            .expect("lock the registration"),
                        "gitdir-repointed" => std::fs::write(
                            hook_admin.join("gitdir"),
                            b"/nonexistent/elsewhere/.git\n",
                        )
                        .expect("repoint the gitdir pointer"),
                        "second-claimant" | "original-claimed" => {
                            let claimed = if case == "second-claimant" {
                                &hook_root
                            } else {
                                &hook_original
                            };
                            let duplicate = registry.join("late-claimant");
                            std::fs::create_dir(&duplicate).expect("late claimant");
                            std::fs::write(
                                duplicate.join("gitdir"),
                                format!("{}/.git\n", claimed.display()),
                            )
                            .expect("late claimant pointer");
                        }
                        other => unreachable!("{other}"),
                    }
                });
                let attempt = remove_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                    &stale,
                );
                assert!(attempt.is_err(), "{case}: drift must refuse the deletion");
                assert!(
                    admin.admin_directory.join("gitdir").exists(),
                    "{case}: the drifted administration is preserved"
                );
                assert_eq!(
                    observe_direct_ref_locked(&repository, &branch_ref)?,
                    DirectRefObservation::Commit(oid.clone()),
                    "{case}"
                );
                assert!(
                    !ref_lock_path(&repository, &branch_ref).exists(),
                    "{case}: no source lock residue"
                );
                Ok(())
            })
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        }
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn stale_quarantine_registration_refuses_ambiguous_locked_or_drifted_administration() {
        for case in ["locked", "head-drift", "duplicate-pointer", "source-moved"] {
            let temp = tempfile::tempdir().expect("stale refusal fixture");
            let repository = temp.path().join("repository");
            let sandboxes = temp.path().join("sandboxes");
            std::fs::create_dir(&sandboxes).expect("sandbox base");
            std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
                .expect("private sandbox base");
            let oid = initialize_repository(&repository);
            let session_id = Uuid::new_v4();
            let branch = format!("seed/stale-refusal-{case}/{session_id}");
            let branch_ref = format!("refs/heads/{branch}");
            let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
                .expect("source worktree");

            with_repository_mutation(&repository, || {
                let path = prepare_settlement_quarantine_path(
                    &allocation.root,
                    Uuid::new_v4(),
                    session_id,
                )?;
                move_worktree_to_quarantine_non_force_locked(
                    &repository,
                    &path,
                    &branch_ref,
                    &oid,
                )?;
                let admin = prove_moved_worktree_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?;
                std::fs::remove_dir_all(&path.quarantine_root).expect("lose the tree");
                let stale = observe_stale_quarantine_registration_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?
                .expect("exact stale registration");
                match case {
                    "locked" => std::fs::write(admin.admin_directory.join("locked"), b"held\n")
                        .expect("lock the stale worktree"),
                    "head-drift" => std::fs::write(
                        admin.admin_directory.join("HEAD"),
                        b"ref: refs/heads/someone-else\n",
                    )
                    .expect("drift the stale HEAD"),
                    "duplicate-pointer" => {
                        let duplicate = admin
                            .admin_directory
                            .parent()
                            .expect("registry")
                            .join("duplicate-claim");
                        std::fs::create_dir(&duplicate).expect("duplicate admin directory");
                        std::fs::copy(
                            admin.admin_directory.join("gitdir"),
                            duplicate.join("gitdir"),
                        )
                        .expect("duplicate gitdir pointer");
                    }
                    _ => {
                        git(&repository, &["commit", "--allow-empty", "-qm", "advance"]);
                        let moved = git(&repository, &["rev-parse", "HEAD"]);
                        git(&repository, &["update-ref", &branch_ref, &moved]);
                    }
                }
                let attempt = if case == "source-moved" {
                    remove_stale_quarantine_registration_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                        &stale,
                    )
                } else {
                    observe_stale_quarantine_registration_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )
                    .map(|_| ())
                };
                assert!(attempt.is_err(), "{case}");
                assert!(
                    admin.admin_directory.exists(),
                    "{case}: the administration is retained"
                );
                Ok(())
            })
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        }
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn branch_first_lost_ack_rejects_stale_missing_source_lock() {
        let temp = tempfile::tempdir().expect("stale source-lock fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/stale-source-lock/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;

            let lock_path = ref_lock_path(&repository, &branch_ref);
            let injected_lock = lock_path.clone();
            WORKTREE_REMOVE_POST_EFFECT_TEST_HOOK.with(|slot| {
                assert!(
                    slot.borrow_mut()
                        .replace(Box::new(move || {
                            std::fs::create_dir_all(
                                injected_lock.parent().expect("source lock parent"),
                            )
                            .expect("create source lock parent");
                            std::fs::write(&injected_lock, b"timeout residue\n")
                                .expect("inject stale source lock");
                        }))
                        .is_none(),
                    "post-effect test hook already armed"
                );
            });
            inject_worktree_remove_lost_ack();
            let error = remove_worktree_after_source_ref_delete_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )
            .expect_err("an unacknowledged effect with a stale ref lock must not be accepted");
            assert!(
                error.to_string().contains("not reacquirable"),
                "unexpected stale-lock error: {error}"
            );
            assert!(!path.quarantine_root.exists());
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Missing
            );
            assert!(lock_path.exists(), "the unknown lock residue is retained");
            std::fs::remove_file(lock_path).expect("remove stale source-lock fixture");
            Ok(())
        })
        .expect("stale source lock is rejected after an unacknowledged effect");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn branch_first_removed_replay_rejects_stale_source_lock() {
        let temp = tempfile::tempdir().expect("removed replay stale-lock fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/removed-replay-stale/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            remove_worktree_after_source_ref_delete_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;

            let lock_path = create_stale_ref_lock(&repository, &branch_ref);
            let error = remove_worktree_after_source_ref_delete_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )
            .expect_err("an exact removed replay must re-prove the missing source lock");
            assert!(
                error.to_string().contains("not reacquirable"),
                "unexpected stale-lock replay error: {error}"
            );
            assert!(lock_path.exists(), "the unknown lock residue is retained");
            assert!(!path.quarantine_root.exists());
            Ok(())
        })
        .expect("removed replay rejects a stale source lock");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn source_ref_restore_replay_rejects_stale_source_lock() {
        let temp = tempfile::tempdir().expect("source replay stale-lock fixture");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        let source_ref = "refs/heads/seed/restore-replay-stale";
        git(&repository, &["update-ref", source_ref, &oid]);
        let lock_path = create_stale_ref_lock(&repository, source_ref);

        with_repository_mutation(&repository, || {
            let error =
                restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &oid)
                    .expect_err("an exact source replay must re-prove its ref lock");
            assert!(
                error.to_string().contains("not reacquirable"),
                "unexpected stale-lock replay error: {error}"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Commit(oid.clone())
            );
            assert!(lock_path.exists(), "the unknown lock residue is retained");
            Ok(())
        })
        .expect("source replay rejects a stale ref lock");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn source_ref_restore_is_missing_only_and_target_independent() {
        let temp = tempfile::tempdir().expect("source restore fixture");
        let repository = temp.path().join("repository");
        let source_oid = initialize_repository(&repository);
        let source_ref = "refs/heads/seed/restore-source";
        git(&repository, &["update-ref", source_ref, &source_oid]);

        with_repository_mutation(&repository, || {
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &source_oid,
                source_ref,
                &source_oid,
            )?;
            std::fs::write(repository.join("tracked"), "target drift\n")
                .expect("advance target contents");
            git(&repository, &["commit", "-qam", "advance target"]);
            let drifted_target = git(&repository, &["rev-parse", "HEAD"]);

            restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &source_oid)?;
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Commit(source_oid.clone())
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Commit(drifted_target.clone()),
                "target drift must not block exact source compensation"
            );
            restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &source_oid)?;

            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &drifted_target,
                source_ref,
                &source_oid,
            )?;
            let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
            let other_oid = git(
                &repository,
                &["commit-tree", &tree, "-m", "source restoration race"],
            );
            let hook_repository = repository.clone();
            let hook_oid = other_oid.clone();
            set_atomic_ref_pre_spawn_test_hook(move || {
                git(&hook_repository, &["update-ref", source_ref, &hook_oid]);
            });
            assert!(
                restore_source_ref_if_missing_atomically_locked(
                    &repository,
                    source_ref,
                    &source_oid,
                )
                .is_err(),
                "a raced source ref must not be overwritten"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Commit(other_oid)
            );
            Ok(())
        })
        .expect("exact source restoration");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn detached_missing_quarantine_recovery_is_atomic_and_replayable() {
        for intermediate in ["symbolic-missing", "detached-missing"] {
            let temp = tempfile::tempdir().expect("detached recovery fixture");
            let repository = temp.path().join("repository");
            let sandboxes = temp.path().join("sandboxes");
            std::fs::create_dir(&sandboxes).expect("sandbox base");
            std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
                .expect("private sandbox base");
            let oid = initialize_repository(&repository);
            let session_id = Uuid::new_v4();
            let branch = format!("seed/detached-recovery/{session_id}");
            let branch_ref = format!("refs/heads/{branch}");
            let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
                .expect("source worktree");

            with_repository_mutation(&repository, || {
                let path = prepare_settlement_quarantine_path(
                    &allocation.root,
                    Uuid::new_v4(),
                    session_id,
                )?;
                let before = move_worktree_to_quarantine_non_force_locked(
                    &repository,
                    &path,
                    &branch_ref,
                    &oid,
                )?;
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &oid,
                    &branch_ref,
                    &oid,
                )?;
                if intermediate == "detached-missing" {
                    git(
                        &path.quarantine_root,
                        &["update-ref", "--no-deref", "HEAD", &oid],
                    );
                    assert_eq!(
                        prove_detached_missing_source_ref_quarantine_exact_locked(
                            &repository,
                            &branch_ref,
                            &path.quarantine_root,
                            &oid,
                        )?,
                        before
                    );
                    inject_restore_reattach_lost_ack();
                } else {
                    assert!(source_ref_is_registered_only_at_missing_ref_locked(
                        &repository,
                        &branch_ref,
                        &path.quarantine_root,
                        &oid,
                    )?);
                }

                let recovered =
                    restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )?;
                assert_eq!(recovered, before);
                assert_eq!(
                    observe_direct_ref_locked(&repository, &branch_ref)?,
                    DirectRefObservation::Commit(oid.clone())
                );
                assert_eq!(
                    prove_moved_worktree_exact_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )?,
                    before
                );
                assert_eq!(
                    restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )?,
                    before,
                    "exact final replay must model a lost commit acknowledgement"
                );
                Ok(())
            })
            .unwrap_or_else(|error| panic!("recover {intermediate}: {error}"));
        }
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn reattached_quarantine_replay_rejects_stale_source_lock() {
        let temp = tempfile::tempdir().expect("reattached replay stale-lock fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/reattached-replay-stale/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            let before = move_worktree_to_quarantine_non_force_locked(
                &repository,
                &path,
                &branch_ref,
                &oid,
            )?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?,
                before
            );

            let lock_path = create_stale_ref_lock(&repository, &branch_ref);
            let error = restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )
            .expect_err("an exact reattached replay must re-prove its ref lock");
            assert!(
                error.to_string().contains("not reacquirable"),
                "unexpected stale-lock replay error: {error}"
            );
            assert_eq!(
                prove_moved_worktree_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?,
                before
            );
            assert!(lock_path.exists(), "the unknown lock residue is retained");
            Ok(())
        })
        .expect("reattached replay rejects a stale ref lock");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn recovery_redispatches_same_oid_recreation_before_state_proof() {
        for intermediate in ["symbolic-missing", "detached-missing"] {
            let temp = tempfile::tempdir().expect("pre-proof source race fixture");
            let repository = temp.path().join("repository");
            let sandboxes = temp.path().join("sandboxes");
            std::fs::create_dir(&sandboxes).expect("sandbox base");
            std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
                .expect("private sandbox base");
            let oid = initialize_repository(&repository);
            let session_id = Uuid::new_v4();
            let branch = format!("seed/pre-proof-source-race/{session_id}");
            let branch_ref = format!("refs/heads/{branch}");
            let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
                .expect("source worktree");

            with_repository_mutation(&repository, || {
                let path = prepare_settlement_quarantine_path(
                    &allocation.root,
                    Uuid::new_v4(),
                    session_id,
                )?;
                let before = move_worktree_to_quarantine_non_force_locked(
                    &repository,
                    &path,
                    &branch_ref,
                    &oid,
                )?;
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &oid,
                    &branch_ref,
                    &oid,
                )?;
                if intermediate == "detached-missing" {
                    git(
                        &path.quarantine_root,
                        &["update-ref", "--no-deref", "HEAD", &oid],
                    );
                }

                let hook_repository = repository.clone();
                let hook_ref = branch_ref.clone();
                let hook_oid = oid.clone();
                set_direct_ref_empty_lookup_test_hook(move || {
                    git(&hook_repository, &["update-ref", &hook_ref, &hook_oid]);
                });
                assert_eq!(
                    restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )?,
                    before,
                    "same-call redispatch changed {intermediate} identity"
                );
                assert_eq!(
                    prove_moved_worktree_exact_locked(
                        &repository,
                        &path.original_root,
                        &path.quarantine_root,
                        &branch_ref,
                        &oid,
                    )?,
                    before
                );
                Ok(())
            })
            .unwrap_or_else(|error| panic!("redispatch {intermediate}: {error}"));
        }
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn detached_recovery_replays_same_oid_source_race_and_lost_ack() {
        let temp = tempfile::tempdir().expect("same-OID recovery race fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/detached-same-oid-race/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            let before = move_worktree_to_quarantine_non_force_locked(
                &repository,
                &path,
                &branch_ref,
                &oid,
            )?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            git(
                &path.quarantine_root,
                &["update-ref", "--no-deref", "HEAD", &oid],
            );

            let hook_repository = repository.clone();
            let hook_ref = branch_ref.clone();
            let hook_oid = oid.clone();
            set_atomic_ref_pre_spawn_test_hook(move || {
                git(&hook_repository, &["update-ref", &hook_ref, &hook_oid]);
            });
            // The create transaction loses to the exact ordinary Git race;
            // arm acknowledgement loss for the same call's successful
            // verify-only fallback reattach transaction.
            inject_restore_reattach_lost_ack();
            let raced = restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(
                raced, before,
                "the same-call race recovery changed identity"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(oid.clone())
            );
            assert_eq!(
                prove_moved_worktree_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )?,
                before
            );
            Ok(())
        })
        .expect("same-OID source race recovers under the exact ref lock");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn detached_missing_recovery_refuses_source_create_collision() {
        let temp = tempfile::tempdir().expect("detached collision fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/detached-collision/{session_id}");
        let branch_ref = format!("refs/heads/{branch}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("source worktree");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            move_worktree_to_quarantine_non_force_locked(&repository, &path, &branch_ref, &oid)?;
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                &branch_ref,
                &oid,
            )?;
            git(
                &path.quarantine_root,
                &["update-ref", "--no-deref", "HEAD", &oid],
            );
            let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
            let collision_oid = git(
                &repository,
                &["commit-tree", &tree, "-m", "source collision"],
            );
            let hook_repository = repository.clone();
            let hook_ref = branch_ref.clone();
            let hook_oid = collision_oid.clone();
            set_atomic_ref_pre_spawn_test_hook(move || {
                git(&hook_repository, &["update-ref", &hook_ref, &hook_oid]);
            });
            assert!(
                restore_source_ref_and_reattach_detached_quarantine_atomically_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "a source-create collision must retain the detached quarantine"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, &branch_ref)?,
                DirectRefObservation::Commit(collision_oid)
            );
            let admin =
                prove_admin_identity(&repository, &path.quarantine_root, &[&path.quarantine_root])?;
            assert_eq!(
                std::fs::read_to_string(admin.admin_directory.join("HEAD"))
                    .expect("detached admin HEAD")
                    .trim(),
                oid
            );
            Ok(())
        })
        .expect("collision retains exact external ref");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn non_force_remove_rejects_dangling_and_unreadable_residue() {
        for residue in ["dangling", "unreadable"] {
            let temp = tempfile::tempdir().expect("removal residue fixture");
            let repository = temp.path().join("repository");
            let sandboxes = temp.path().join("sandboxes");
            std::fs::create_dir(&sandboxes).expect("sandbox base");
            std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
                .expect("private sandbox base");
            let oid = initialize_repository(&repository);
            let session_id = Uuid::new_v4();
            let branch = format!("seed/remove-residue/{session_id}");
            let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
                .expect("linked worktree");
            let branch_ref = format!("refs/heads/{branch}");

            with_repository_mutation(&repository, || {
                let path = prepare_settlement_quarantine_path(
                    &allocation.root,
                    Uuid::new_v4(),
                    session_id,
                )?;
                move_worktree_to_quarantine_non_force_locked(
                    &repository,
                    &path,
                    &branch_ref,
                    &oid,
                )?;
                let quarantine_root = path.quarantine_root.clone();
                let run_parent = quarantine_root.parent().expect("run parent").to_path_buf();
                WORKTREE_REMOVE_POST_EFFECT_TEST_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(match residue {
                        "dangling" => Box::new(move || {
                            std::os::unix::fs::symlink("missing-target", quarantine_root)
                                .expect("dangling removal residue");
                        }),
                        "unreadable" => Box::new(move || {
                            std::fs::set_permissions(
                                run_parent,
                                std::fs::Permissions::from_mode(0o000),
                            )
                            .expect("unreadable removal residue parent");
                        }),
                        _ => unreachable!(),
                    });
                });
                let error = remove_worktree_non_force_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .expect_err("ambiguous filesystem residue must fail closed");
                if residue == "dangling" {
                    assert!(error.to_string().contains("filesystem residue"), "{error}");
                    std::fs::remove_file(&path.quarantine_root)
                        .expect("remove dangling residue fixture");
                } else {
                    std::fs::set_permissions(
                        path.quarantine_root.parent().expect("run parent"),
                        std::fs::Permissions::from_mode(0o700),
                    )
                    .expect("restore readable run parent");
                    assert!(
                        error.to_string().contains("residue check failed"),
                        "{error}"
                    );
                }
                Ok(())
            })
            .expect("strict non-force removal residue proof");
        }
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn exact_repair_recovers_only_the_renamed_worktree() {
        let temp = tempfile::tempdir().expect("quarantine repair fixture");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir(&sandboxes).expect("sandbox base");
        std::fs::set_permissions(&sandboxes, std::fs::Permissions::from_mode(0o700))
            .expect("private sandbox base");
        let oid = initialize_repository(&repository);
        let session_id = Uuid::new_v4();
        let branch = format!("seed/repair/{session_id}");
        let allocation = allocate(&sandboxes, session_id, &repository, &oid, Some(&branch))
            .expect("linked worktree");
        let branch_ref = format!("refs/heads/{branch}");

        with_repository_mutation(&repository, || {
            let path =
                prepare_settlement_quarantine_path(&allocation.root, Uuid::new_v4(), session_id)?;
            std::fs::rename(&path.original_root, &path.quarantine_root)
                .expect("simulate crash after directory rename");
            let repaired = repair_moved_worktree_if_exact_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            assert_eq!(repaired.root_identity, path.root_identity);
            prove_moved_worktree_exact_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )?;
            let gitdir_pointer = path.quarantine_root.join(".git");
            let exact_pointer = std::fs::read(&gitdir_pointer).expect("exact q gitdir pointer");
            let stale_pointer = "gitdir: /definitely/not/a/worktree/admin\n";
            std::fs::write(&gitdir_pointer, stale_pointer)
                .expect("corrupt already-quarantined admin pointer");
            assert!(
                repair_moved_worktree_if_exact_locked(
                    &repository,
                    &path.original_root,
                    &path.quarantine_root,
                    &branch_ref,
                    &oid,
                )
                .is_err(),
                "an already-quarantine registration with failed exact proof must not be repaired"
            );
            assert_eq!(
                std::fs::read(&gitdir_pointer).expect("unrepaired q gitdir pointer"),
                stale_pointer.as_bytes(),
                "the negative repair path must not invoke git worktree repair"
            );
            std::fs::write(&gitdir_pointer, exact_pointer).expect("restore exact q gitdir pointer");
            remove_worktree_non_force_locked(
                &repository,
                &path.original_root,
                &path.quarantine_root,
                &branch_ref,
                &oid,
            )
        })
        .expect("repair exact partial move");
    }

    /// #934: `SELinux` hosts label every file with `security.selinux`; that
    /// policy-managed MAC label alone passes, while ACLs, capabilities and
    /// caller-set attributes still refuse the quarantine.
    #[cfg(not(target_os = "macos"))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_xattr_names_admit_only_the_selinux_label() {
        check_quarantine_xattr_names(b"").expect("no attributes");
        check_quarantine_xattr_names(b"security.selinux\0").expect("SELinux label only");
        for names in [
            &b"security.selinux\0system.posix_acl_access\0"[..],
            b"system.posix_acl_default\0",
            b"security.capability\0",
            b"user.rsi-quarantine-test\0",
            b"trusted.overlay.opaque\0security.selinux\0",
            b"security.selinuxx\0",
            b"security.ima\0",
        ] {
            let error = check_quarantine_xattr_names(names)
                .expect_err("any other attribute refuses the quarantine");
            assert!(
                error
                    .to_string()
                    .contains("settlement quarantine contains extended attributes or ACLs"),
                "{error}"
            );
        }
    }

    /// #934 review: the name list must not change between the length query
    /// and the read. A same-UID racer removing `user.test` before the second
    /// read must not leave an accepted `security.selinux`-only list.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_xattr_inventory_refuses_a_list_that_changes_between_reads() {
        let full: &[u8] = b"user.test\0security.selinux\0";
        let shrunk: &[u8] = b"security.selinux\0";
        let length = isize::try_from(full.len()).unwrap();

        let error = quarantine_xattr_inventory(length, |names| {
            names[..shrunk.len()].copy_from_slice(shrunk);
            isize::try_from(shrunk.len()).unwrap()
        })
        .expect_err("a shrunk list refuses the quarantine");
        assert!(
            error
                .to_string()
                .contains("settlement quarantine xattr inventory changed during the proof"),
            "{error}"
        );

        // A list that grew makes the kernel read fail (ERANGE).
        let error = quarantine_xattr_inventory(length, |_| -1)
            .expect_err("a grown list refuses the quarantine");
        assert!(
            error
                .to_string()
                .contains("settlement quarantine xattr inventory failed"),
            "{error}"
        );

        // An unchanged list is returned whole and then judged by name.
        let names = quarantine_xattr_inventory(length, |names| {
            names.copy_from_slice(full);
            length
        })
        .expect("an unchanged list is read");
        assert_eq!(names, full);
        assert!(check_quarantine_xattr_names(&names).is_err());

        // The one name the platform permits alone: the SELinux label on Linux,
        // Gatekeeper provenance on macOS (which has no SELinux).
        #[cfg(target_os = "macos")]
        let alone: &[u8] = b"com.apple.provenance\0";
        #[cfg(not(target_os = "macos"))]
        let alone: &[u8] = shrunk;
        let alone_length = isize::try_from(alone.len()).unwrap();
        let names = quarantine_xattr_inventory(alone_length, |names| {
            names.copy_from_slice(alone);
            alone_length
        })
        .expect("an unchanged single-name list is read");
        check_quarantine_xattr_names(&names).expect("the permitted label alone passes");

        let empty = quarantine_xattr_inventory(0, |_| panic!("no second read for an empty list"))
            .expect("no attributes");
        assert!(empty.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_rejects_mounts_hardlinks_specials_and_bounds() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        let mountinfo = temp.path().join("mountinfo");
        std::fs::write(&mountinfo, "").expect("empty mount inventory");
        std::fs::write(root.join("file"), "bytes\n").expect("regular file");
        let proof =
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .expect("ordinary tree is safe");
        assert_eq!(proof.entry_count(), 2);
        assert!(proof.tree_digest().starts_with("sha256:"));
        assert_eq!(
            reprove_quarantine_tree_unchanged(&proof)
                .expect("stable tree reproof")
                .tree_digest(),
            proof.tree_digest()
        );
        assert!(
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1, 16, Duration::from_secs(1))
                .is_err(),
            "total relative-path bytes must be bounded"
        );
        std::fs::write(root.join("late-injection"), "unique bytes\n").expect("late tree injection");
        assert!(
            reprove_quarantine_tree_unchanged(&proof).is_err(),
            "a pathname/inode snapshot drift must fail before removal"
        );
        std::fs::remove_file(root.join("late-injection")).expect("remove late injection fixture");

        let outside_link = temp.path().join("outside-link");
        std::fs::hard_link(root.join("file"), &outside_link).expect("hardlink fixture");
        assert!(
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .is_err(),
            "multiply-linked regular files must retain the tree"
        );
        std::fs::remove_file(outside_link).expect("remove hardlink fixture");

        #[cfg(target_os = "linux")]
        {
            let xattr_path =
                CString::new(root.join("file").as_os_str().as_bytes()).expect("xattr fixture path");
            let xattr_name = CString::new("user.rsi-quarantine-test").expect("xattr fixture name");
            let xattr_value = b"retained metadata";
            // SAFETY: all pointers reference live bounded buffers for this call.
            let xattr_result = unsafe {
                nix::libc::lsetxattr(
                    xattr_path.as_ptr(),
                    xattr_name.as_ptr(),
                    xattr_value.as_ptr().cast(),
                    xattr_value.len(),
                    0,
                )
            };
            if xattr_result == 0 {
                assert!(
                    prove_quarantine_tree_safe_at(
                        &root,
                        &mountinfo,
                        16,
                        1_024,
                        16,
                        Duration::from_secs(1)
                    )
                    .is_err(),
                    "xattrs and ACL metadata must retain the tree"
                );
                // SAFETY: fixture path/name remain valid NUL-terminated strings.
                assert_eq!(
                    unsafe { nix::libc::lremovexattr(xattr_path.as_ptr(), xattr_name.as_ptr()) },
                    0
                );
            } else {
                let error = std::io::Error::last_os_error();
                let code = error.raw_os_error();
                assert!(
                    code == Some(nix::libc::ENOTSUP)
                        || code == Some(nix::libc::EOPNOTSUPP)
                        || code == Some(nix::libc::EPERM),
                    "unexpected xattr fixture failure: {error}"
                );
            }
        }

        let socket = root.join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket fixture");
        assert!(
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .is_err(),
            "special files must retain the tree"
        );
        drop(listener);
        std::fs::remove_file(socket).expect("remove socket fixture");

        std::fs::write(
            &mountinfo,
            format!("1 0 0:1 / {} rw - tmpfs tmpfs rw\n", root.display()),
        )
        .expect("mounted-root fixture");
        assert!(
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .is_err(),
            "a mount at the quarantine must be retained"
        );
        std::fs::write(&mountinfo, "").expect("restore empty mount inventory");
        assert!(
            prove_quarantine_tree_safe_at(&root, &mountinfo, 1, 1_024, 16, Duration::from_secs(1))
                .is_err(),
            "tree work bounds must fail closed"
        );
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_accepts_only_hard_links_wholly_inside_the_tree() {
        // #1226: Cargo hard-links `target/release/rsi` to
        // `target/release/deps/rsi-<hash>`; such a tree must be purgeable,
        // while any link reachable outside the tree still retains it.
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        let deps = root.join("target/release/deps");
        std::fs::create_dir_all(&deps).expect("cargo target fixture");
        let mountinfo = temp.path().join("mountinfo");
        std::fs::write(&mountinfo, "").expect("empty mount inventory");
        let prove = || {
            prove_quarantine_tree_safe_at(&root, &mountinfo, 64, 4_096, 16, Duration::from_secs(1))
        };
        let binary = root.join("target/release/rsi");
        let hashed = deps.join("rsi-0123456789abcdef");
        std::fs::write(&hashed, "binary bytes\n").expect("cargo deps output");
        std::fs::hard_link(&hashed, &binary).expect("cargo uplifted hard link");
        let inode = std::fs::metadata(&binary).expect("binary identity");
        assert_eq!(inode.nlink(), 2);

        let proof = prove().expect("hard links wholly inside the tree are safe");
        assert!(proof.contains_identity(inode.dev(), inode.ino()));
        // root, target, release, deps, the inode once: links share an identity.
        assert_eq!(proof.entry_count(), 5);
        assert_eq!(
            reprove_quarantine_tree_unchanged(&proof)
                .expect("stable hard-linked tree reproof")
                .tree_digest(),
            proof.tree_digest()
        );

        // A third in-tree link is still wholly inside.
        let third = root.join("target/release/rsi-copy");
        std::fs::hard_link(&hashed, &third).expect("third in-tree link");
        let three = prove().expect("three in-tree links are safe");
        assert_ne!(
            three.tree_digest(),
            proof.tree_digest(),
            "a new link changes the digest"
        );
        std::fs::remove_file(&third).expect("remove third link");

        // One link outside the tree keeps the inode reachable: retain.
        let outside = temp.path().join("outside-link");
        std::fs::hard_link(&hashed, &outside).expect("outside hard link");
        let error = prove().expect_err("a link outside the tree retains it");
        assert!(
            error.to_string().contains("multiply-linked regular file"),
            "{error}"
        );
        assert!(
            reprove_quarantine_tree_unchanged(&proof).is_err(),
            "a link added after the proof must fail the reproof"
        );
        // Outside link plus a single in-tree name also retains.
        std::fs::remove_file(&binary).expect("drop the second in-tree name");
        assert!(prove().is_err(), "one in-tree name of a two-link inode");
        std::fs::remove_file(&outside).expect("remove outside link");
        prove().expect("a single-link file is safe again");

        // Symlinks are not followed: a symlink to an outside multiply-linked
        // file and to an outside directory proves only the link itself.
        let outside_file = temp.path().join("outside-file");
        std::fs::write(&outside_file, "outside\n").expect("outside file");
        std::fs::hard_link(&outside_file, temp.path().join("outside-file-2"))
            .expect("outside multiply-linked file");
        let outside_dir = temp.path().join("outside-dir");
        std::fs::create_dir(&outside_dir).expect("outside directory");
        std::fs::write(outside_dir.join("kept"), "kept\n").expect("outside directory entry");
        std::os::unix::fs::symlink(&outside_file, root.join("file-link")).expect("file symlink");
        std::os::unix::fs::symlink(&outside_dir, root.join("dir-link")).expect("dir symlink");
        let linked = prove().expect("symlinks to outside entries are not followed");
        let outside_identity = std::fs::metadata(&outside_file).expect("outside identity");
        assert!(!linked.contains_identity(outside_identity.dev(), outside_identity.ino()));
        let outside_dir_identity = std::fs::metadata(outside_dir.join("kept")).expect("kept");
        assert!(!linked.contains_identity(outside_dir_identity.dev(), outside_dir_identity.ino()));
        assert_eq!(linked.entry_count(), 7);
    }

    /// #6549: pnpm and bun hard-link `node_modules` files from a global
    /// content store. With the store allowance such a tree is safe, because
    /// unlinking its names leaves the data to the store; a link into another
    /// sandbox or any other outside path, or a store link outside
    /// `node_modules`, still retains it, and without the allowance nothing
    /// changes from #1226.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_excuses_only_package_store_links_under_node_modules() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        let package = root.join("frontend/node_modules/.pnpm/a@1.0.0/node_modules/a");
        std::fs::create_dir_all(&package).expect("pnpm install fixture");
        let store = temp.path().join("pnpm-store");
        let store_files = store.join("v10/files/0a");
        std::fs::create_dir_all(&store_files).expect("pnpm store fixture");
        let stored = store_files.join("bcdef");
        std::fs::write(&stored, "module.exports = 1;\n").expect("store content");
        let installed = package.join("index.js");
        std::fs::hard_link(&stored, &installed).expect("pnpm install hard link");
        let pnpm = PackageStoreRoots::pnpm_store(store.clone());
        let prove = |stores: &PackageStoreRoots| {
            prove_quarantine_tree_safe_with(
                &root,
                || Ok(None),
                stores,
                64,
                4_096,
                32,
                Duration::from_secs(5),
            )
        };

        // Without the allowance the #1226 proof is unchanged.
        let error = prove(&PackageStoreRoots::none()).expect_err("no allowance retains");
        assert!(
            error.to_string().contains("multiply-linked regular file"),
            "{error}"
        );
        // A store file installed under node_modules is safe with it, and a
        // re-proof applies the same allowance.
        let proof = prove(&pnpm).expect("a pnpm store link is safe");
        assert_eq!(
            reprove_quarantine_tree_unchanged(&proof)
                .expect("store-link tree reproof")
                .tree_digest(),
            proof.tree_digest()
        );
        // Another checkout installed from the same store adds one more name of
        // the store file; the store still owns the data.
        let other_checkout = temp.path().join("other/node_modules/a");
        std::fs::create_dir_all(&other_checkout).expect("other checkout");
        std::fs::hard_link(&stored, other_checkout.join("index.js")).expect("other install");
        prove(&pnpm).expect("other installs of a store file are safe");
        assert!(
            reprove_quarantine_tree_unchanged(&proof).is_err(),
            "a new link changes nlink, so the earlier proof no longer matches"
        );
        // The bun cache layout is the whole cache directory.
        let bun = temp.path().join("bun-cache");
        std::fs::create_dir_all(bun.join("b@2.0.0@@@1")).expect("bun cache fixture");
        let bun_file = bun.join("b@2.0.0@@@1/index.js");
        std::fs::write(&bun_file, "export default 2;\n").expect("bun cache content");
        std::fs::create_dir_all(root.join("ui/node_modules/b")).expect("bun install fixture");
        std::fs::hard_link(&bun_file, root.join("ui/node_modules/b/index.js"))
            .expect("bun install hard link");
        prove(&pnpm).expect_err("a link into an unlisted store retains");
        prove(&PackageStoreRoots::bun_cache(bun.clone())).expect_err("each store excuses its own");
        let both = pnpm.clone().and(PackageStoreRoots::bun_cache(bun));
        let safe = prove(&both).expect("pnpm and bun store links are safe");
        assert!(safe.tree_digest().starts_with("sha256:"));

        // A node_modules file linked into another sandbox, not a store, retains.
        let sibling = temp.path().join("sibling-sandbox/node_modules/c");
        std::fs::create_dir_all(&sibling).expect("sibling sandbox");
        std::fs::write(sibling.join("index.js"), "sibling\n").expect("sibling file");
        let shared = root.join("frontend/node_modules/c.js");
        std::fs::hard_link(sibling.join("index.js"), &shared).expect("sibling hard link");
        let error = prove(&both).expect_err("a link into another sandbox retains");
        assert!(
            error.to_string().contains("multiply-linked regular file"),
            "{error}"
        );
        std::fs::remove_file(&shared).expect("remove sibling link");
        prove(&both).expect("safe again without the sibling link");

        // A store file linked outside node_modules (an arbitrary tree path)
        // retains even though the store holds it.
        let stray = root.join("frontend/index.js");
        std::fs::hard_link(&stored, &stray).expect("stray store link");
        prove(&both).expect_err("a store link outside node_modules retains");
        std::fs::remove_file(&stray).expect("remove stray link");

        // An arbitrary outside path holding a node_modules file retains.
        let outside = temp.path().join("operator-copy.js");
        std::fs::write(root.join("frontend/node_modules/d.js"), "d\n").expect("in-tree file");
        std::fs::hard_link(root.join("frontend/node_modules/d.js"), &outside)
            .expect("arbitrary outside link");
        prove(&both).expect_err("an arbitrary outside link retains");
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside file intact"),
            "d\n"
        );
    }

    /// #6573: every store-allowance retain keeps the #1226 message as its
    /// prefix and adds a path-free class, and the counts say whether a store
    /// was searched. The verdict is the #6549 one in every case.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn store_allowance_retains_name_why_and_count_the_search() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("store fixture");
        let store = temp.path().join("pnpm-store");
        let store_files = store.join("v10/files/0a");
        std::fs::create_dir_all(&store_files).expect("pnpm store fixture");
        let stored = store_files.join("bcdef");
        std::fs::write(&stored, "module.exports = 1;\n").expect("store content");
        let stray = temp.path().join("stray.js");
        std::fs::write(&stray, "stray\n").expect("stray content");
        let identity = |path: &Path| {
            FilesystemIdentity::from_metadata(&std::fs::symlink_metadata(path).expect("identity"))
        };
        let device = std::fs::symlink_metadata(&store).expect("store").dev();
        let later = Instant::now() + Duration::from_secs(5);
        let run = |stores: &PackageStoreRoots,
                   pending: &[&Path],
                   outside_node_modules: u64,
                   deadline: Instant| {
            let mut stats = StoreAllowanceStats::default();
            let result = retain_unexcused_outside_links(
                stores,
                device,
                pending.iter().map(|path| identity(path)).collect(),
                outside_node_modules,
                deadline,
                &mut stats,
            )
            .map_err(|error| match error {
                DaemonError::Process(message) => message,
                other => other.to_string(),
            });
            (result, stats)
        };
        let pnpm = PackageStoreRoots::pnpm_store(store.clone());
        let stats = |proofs, stores_listed, stores_consulted, inodes_excused, inodes_unexcused| {
            StoreAllowanceStats {
                proofs,
                stores_listed,
                stores_consulted,
                inodes_excused,
                inodes_unexcused,
            }
        };

        // Without the allowance the #1226 message is unchanged and nothing counts.
        assert_eq!(
            run(&PackageStoreRoots::none(), &[&stray], 0, later),
            (
                Err(MULTIPLY_LINKED_RETAIN.to_string()),
                stats(0, 0, 0, 0, 0)
            )
        );
        // No outside link: nothing to excuse, nothing counted.
        assert_eq!(run(&pnpm, &[], 0, later), (Ok(()), stats(0, 0, 0, 0, 0)));
        // A store file is excused.
        assert_eq!(
            run(&pnpm, &[&stored], 0, later),
            (Ok(()), stats(1, 1, 1, 1, 0))
        );
        // The listed store does not exist: no store was found.
        let missing = PackageStoreRoots::pnpm_store(temp.path().join("absent-store"));
        assert_eq!(
            run(&missing, &[&stored], 0, later),
            (
                Err(format!(
                    "{MULTIPLY_LINKED_RETAIN} and no package store was found on its device"
                )),
                stats(1, 1, 0, 0, 1)
            )
        );
        // The store was searched to the end and holds no such file.
        assert_eq!(
            run(&pnpm, &[&stray], 0, later),
            (
                Err(format!(
                    "{MULTIPLY_LINKED_RETAIN} that no package store holds"
                )),
                stats(1, 1, 1, 0, 1)
            )
        );
        // The deadline stopped the search.
        assert_eq!(
            run(&pnpm, &[&stored], 0, Instant::now()),
            (
                Err(format!(
                    "{MULTIPLY_LINKED_RETAIN} and the package store search stopped at its bound"
                )),
                stats(1, 1, 1, 0, 1)
            )
        );
        // An in-tree name outside node_modules retains with no store search.
        assert_eq!(
            run(&pnpm, &[&stored], 1, later),
            (
                Err(format!(
                    "{MULTIPLY_LINKED_RETAIN} with a name outside node_modules"
                )),
                stats(1, 1, 0, 0, 2)
            )
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn recorded_root_identity_survives_a_renumbered_device_only_for_the_same_born_directory_7025() {
        let temp = tempfile::tempdir().expect("root fixture");
        let root = temp.path().join("root");
        std::fs::create_dir(&root).expect("root");
        let metadata = std::fs::metadata(&root).expect("metadata");
        let live = FilesystemIdentity::from_metadata(&metadata);
        let later = chrono::DateTime::<chrono::Utc>::from_timestamp(4_000_000_000, 0).unwrap();
        let earlier = chrono::DateTime::<chrono::Utc>::from_timestamp(1, 0).unwrap();
        // The exact device binds, with or without a birth bound.
        assert!(recorded_root_binds(
            &root,
            live,
            live.device,
            live.inode,
            None
        ));
        // Another inode never binds.
        assert!(!recorded_root_binds(
            &root,
            live,
            live.device,
            live.inode + 1,
            Some(later)
        ));
        let renumbered = live.device ^ 0x5a5;
        // Without a birth bound only the exact device binds.
        assert!(!recorded_root_binds(
            &root, live, renumbered, live.inode, None
        ));
        // A directory born after the proof never binds.
        assert!(!recorded_root_binds(
            &root,
            live,
            renumbered,
            live.inode,
            Some(earlier)
        ));
        // Born before the proof: binds where the filesystem reports a birth time.
        let reports_birth = metadata.created().is_ok();
        assert_eq!(
            recorded_root_binds(&root, live, renumbered, live.inode, Some(later)),
            cfg!(target_os = "linux") && reports_birth
        );
        assert_eq!(
            recorded_root_binds_across_remount(live, renumbered, live.inode),
            cfg!(target_os = "linux")
        );
        assert!(!recorded_root_binds_across_remount(
            live,
            renumbered,
            live.inode + 1
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_digest_hashes_no_device_but_keeps_the_legacy_form_7025() {
        let temp = tempfile::tempdir().expect("tree fixture");
        let root = temp.path().join("root");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("file"), b"x").expect("file");
        let proof = prove_quarantine_tree_safe(&root).expect("proof");
        assert!(proof.tree_digest().starts_with("sha256:"));
        assert!(proof.legacy_tree_digest().starts_with("sha256:"));
        assert_ne!(proof.tree_digest(), proof.legacy_tree_digest());
        std::fs::write(root.join("file"), b"changed").expect("rewrite");
        let changed = prove_quarantine_tree_safe(&root).expect("proof");
        assert_ne!(changed.tree_digest(), proof.tree_digest());
    }

    // The mount-inventory proof (mountinfo, xattr) exists on Linux only.
    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_records_the_tree_superblock_devices() {
        // #1226: a mount of another superblock cannot expose the tree, so the
        // holder proof may excuse it when its path cannot be resolved.
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        let mountinfo = temp.path().join("mountinfo");
        let device = std::fs::metadata(&root).expect("root identity").dev();
        let (major, minor) = (
            // `dev_t` is `i32` on macOS and `u64` on Linux, so convert both ways.
            u64::try_from(nix::libc::major(device as _)).expect("major"),
            u64::try_from(nix::libc::minor(device as _)).expect("minor"),
        );
        // `/` is an ancestor mount; `/elsewhere` is not.
        std::fs::write(
            &mountinfo,
            "1 0 7:3 / / rw - btrfs /dev/x rw\n2 1 7:4 / /elsewhere rw - ext4 /dev/y rw\n",
        )
        .expect("mount inventory");
        let proof =
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .expect("tree proof");
        assert!(
            proof.mount_device_may_hold_tree(major, minor),
            "root st_dev"
        );
        assert!(
            proof.mount_device_may_hold_tree(7, 3),
            "ancestor superblock"
        );
        assert!(
            !proof.mount_device_may_hold_tree(7, 4)
                || device == u64::try_from(nix::libc::makedev(7, 4)).expect("makedev")
        );
        assert!(proof.mount_device_may_hold_tree(u64::MAX, 0), "unencodable");

        // An unparseable ancestor device makes every mount a possible holder.
        std::fs::write(&mountinfo, "1 0 bogus / / rw - ext4 /dev/x rw\n").expect("bad inventory");
        let proof =
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .expect("tree proof");
        assert!(proof.mount_device_may_hold_tree(7, 4));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_git_effects_have_no_force_prune_or_recursive_fallback() {
        let source = include_str!("git_worktree.rs");
        for (start, end) in [
            (
                "fn move_worktree_to_quarantine_non_force_locked",
                "/// Authenticate the complete post-move state",
            ),
            (
                "fn repair_moved_worktree_if_exact_locked",
                "/// Walk a quarantined tree without following symlinks",
            ),
            (
                "fn remove_worktree_non_force_locked",
                "fn delete_ref_compare_locked",
            ),
            (
                "fn complete_quarantine_and_delete_source_ref_locked",
                "fn delete_source_ref_transaction_locked",
            ),
            (
                "struct StaleQuarantineRegistration",
                "fn delete_source_ref_transaction_locked",
            ),
            (
                "fn settlement_live_ref_removal_hook_directory",
                "fn settlement_missing_ref_removal_hook_directory",
            ),
            (
                "fn settlement_missing_ref_removal_hook_directory",
                "fn settlement_reattach_hook_directory",
            ),
            (
                "fn settlement_reattach_hook_directory",
                "fn set_atomic_ref_pre_spawn_test_hook",
            ),
        ] {
            let body = source
                .split_once(start)
                .and_then(|(_, suffix)| suffix.split_once(end).map(|(body, _)| body))
                .expect("quarantine primitive source segment");
            assert!(!body.contains("--force"));
            assert!(!body.contains("worktree\", \"prune"));
            assert!(!body.contains("remove_dir_all"));
        }
    }

    fn short_process_limits() -> ProcessLimits {
        ProcessLimits {
            execution_timeout: Duration::from_secs(2),
            post_exit_drain_timeout: Duration::from_millis(150),
            ..ProcessLimits::default()
        }
    }

    #[cfg(target_os = "linux")]
    struct NoEscapeFixture {
        command: Command,
        attempted: PathBuf,
        survived: PathBuf,
    }

    #[cfg(target_os = "linux")]
    fn no_escape_fixture(root: &Path, mode: &str) -> NoEscapeFixture {
        std::fs::create_dir_all(root).expect("no-escape fixture directory");
        let attempted = root.join("attempted");
        let survived = root.join("survived");
        let mut command = Command::new("sh");
        command
            .env(
                "SEED_NO_ESCAPE_HELPER",
                std::env::current_exe().expect("current test executable"),
            )
            .env("SEED_NO_ESCAPE_ATTEMPTED", &attempted)
            .env("SEED_NO_ESCAPE_SURVIVED", &survived)
            .env("SEED_NO_ESCAPE_MODE", mode)
            .args([
                "-c",
                r#"
"$SEED_NO_ESCAPE_HELPER" --ignored --exact sandbox::git_worktree::tests::no_escape_syscall_helper --nocapture >/dev/null 2>&1 &
helper_pid=$!
while [ ! -e "$SEED_NO_ESCAPE_ATTEMPTED" ]; do
    if ! kill -0 "$helper_pid" 2>/dev/null; then
        exit 91
    fi
    sleep 0.01
done
case "$SEED_NO_ESCAPE_MODE" in
    success) exit 0 ;;
    error) exit 7 ;;
    timeout) while :; do sleep 1; done ;;
    *) exit 92 ;;
esac
"#,
            ]);
        NoEscapeFixture {
            command,
            attempted,
            survived,
        }
    }

    #[cfg(target_os = "linux")]
    fn process_state_and_start_time(pid: i32) -> Option<(u8, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let suffix = stat.get(stat.rfind(") ")? + 2..)?;
        let mut fields = suffix.split_ascii_whitespace();
        let state = *fields.next()?.as_bytes().first()?;
        let start_time = fields.nth(18)?.parse().ok()?;
        Some((state, start_time))
    }

    #[cfg(target_os = "linux")]
    fn assert_no_escape_helper_reaped(fixture: &NoEscapeFixture) {
        assert!(
            fixture.attempted.exists(),
            "helper never proved syscall denial"
        );
        assert!(
            !fixture.survived.exists(),
            "helper observed a syscall or process-group escape"
        );
        let identity = std::fs::read_to_string(&fixture.attempted).expect("helper identity marker");
        let mut identity = identity.split_ascii_whitespace();
        let pid = identity
            .next()
            .expect("helper PID")
            .parse::<i32>()
            .expect("numeric helper PID");
        let expected_start_time = identity
            .next()
            .expect("helper start time")
            .parse::<u64>()
            .expect("numeric helper start time");
        assert!(
            identity.next().is_none(),
            "ambiguous helper identity marker"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match process_state_and_start_time(pid) {
                None | Some((b'Z', _)) => return,
                Some((_, observed_start_time)) if observed_start_time != expected_start_time => {
                    return;
                }
                Some(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("exact no-escape helper remained live after bounded runner returned");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    #[ignore = "subprocess-only no-escape syscall fixture"]
    fn no_escape_syscall_helper() {
        let Some(attempted) = rsi_common::identity::env_var_os("SEED_NO_ESCAPE_ATTEMPTED") else {
            return;
        };
        let survived = PathBuf::from(
            rsi_common::identity::env_var_os("SEED_NO_ESCAPE_SURVIVED")
                .expect("survival marker path"),
        );
        // SAFETY: the helper operates only on itself and checks both syscall
        // results before publishing the containment marker.
        let (setsid_result, setsid_errno, setpgid_result, setpgid_errno) = unsafe {
            let setsid_result = nix::libc::setsid();
            let setsid_errno = std::io::Error::last_os_error().raw_os_error();
            let setpgid_result = nix::libc::setpgid(0, 0);
            let setpgid_errno = std::io::Error::last_os_error().raw_os_error();
            (setsid_result, setsid_errno, setpgid_result, setpgid_errno)
        };
        if setsid_result != -1
            || setsid_errno != Some(nix::libc::EPERM)
            || setpgid_result != -1
            || setpgid_errno != Some(nix::libc::EPERM)
        {
            std::fs::write(&survived, "syscall escape succeeded\n").expect("escape failure marker");
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
        let pid = std::process::id() as i32;
        let (_, start_time) = process_state_and_start_time(pid).expect("helper process identity");
        std::fs::write(attempted, format!("{pid} {start_time}\n")).expect("attempt marker");
        std::thread::sleep(Duration::from_secs(5));
        std::fs::write(survived, "survived process-group cleanup\n").expect("survival marker");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn worktree_allocation_keeps_repository_hooks_enabled() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir_all(&sandboxes).expect("sandbox directory");
        let head = initialize_repository(&repository);
        let hook_dir = temp.path().join("hooks");
        std::fs::create_dir_all(&hook_dir).expect("hook directory");
        let marker = temp.path().join("post-checkout-ran");
        let hook = hook_dir.join("post-checkout");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nprintf invoked > '{}'\n", marker.display()),
        )
        .expect("post-checkout hook");
        make_executable(&hook);
        git(
            &repository,
            &[
                "config",
                "core.hooksPath",
                hook_dir.to_str().expect("UTF-8 hook directory"),
            ],
        );

        let allocation = allocate(
            &sandboxes,
            Uuid::new_v4(),
            &repository,
            &head,
            Some("seed/hook-test"),
        )
        .expect("worktree allocation");
        assert!(allocation.root.exists());
        assert!(
            marker.exists(),
            "worktree-add post-checkout hook was disabled"
        );
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn worktree_allocation_hooks_run_but_cannot_create_new_sessions() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let sandboxes = temp.path().join("sandboxes");
        std::fs::create_dir_all(&sandboxes).expect("sandbox directory");
        let head = initialize_repository(&repository);
        let hook_dir = temp.path().join("hooks");
        std::fs::create_dir_all(&hook_dir).expect("hook directory");
        let marker = temp.path().join("post-checkout-ran");
        let escaped = temp.path().join("post-checkout-escaped");
        let hook = hook_dir.join("post-checkout");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nif setsid sh -c \"printf escaped > '{}'\" 2>/dev/null; then exit 97; fi\nprintf invoked > '{}'\n",
                escaped.display(),
                marker.display()
            ),
        )
        .expect("post-checkout hook");
        make_executable(&hook);
        git(
            &repository,
            &[
                "config",
                "core.hooksPath",
                hook_dir.to_str().expect("UTF-8 hook directory"),
            ],
        );

        let allocation = allocate(
            &sandboxes,
            Uuid::new_v4(),
            &repository,
            &head,
            Some("seed/no-escape-hook-test"),
        )
        .expect("worktree allocation with contained hook");
        assert!(allocation.root.exists());
        assert!(marker.exists(), "contained post-checkout hook did not run");
        assert!(!escaped.exists(), "post-checkout hook escaped its PGID");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn direct_ref_observation_distinguishes_valid_dangling_and_missing_symrefs() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        git(
            &repository,
            &[
                "symbolic-ref",
                "refs/heads/seed/valid-alias",
                "refs/heads/main",
            ],
        );
        git(
            &repository,
            &[
                "symbolic-ref",
                "refs/heads/seed/dangling-alias",
                "refs/heads/seed/missing-target",
            ],
        );

        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/valid-alias")
                .expect("valid symref observation"),
            DirectRefObservation::Symbolic
        );
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/dangling-alias")
                .expect("dangling symref observation"),
            DirectRefObservation::Symbolic
        );
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/absent")
                .expect("missing ref observation"),
            DirectRefObservation::Missing
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn direct_ref_empty_lookup_post_probe_catches_valid_and_dangling_symref_races() {
        for target in ["refs/heads/main", "refs/heads/seed/missing-target"] {
            let temp = tempfile::tempdir().expect("temporary repository");
            let repository = temp.path().join("repository");
            initialize_repository(&repository);
            let hook_repository = repository.clone();
            set_direct_ref_empty_lookup_test_hook(move || {
                git(
                    &hook_repository,
                    &["symbolic-ref", "refs/heads/seed/raced-alias", target],
                );
            });

            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/seed/raced-alias")
                    .expect("raced symref observation"),
                DirectRefObservation::Symbolic
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_ref_observation_rejects_symrefs_and_never_deletes_their_targets() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/direct", &oid]);
        git(&repository, &["branch", "seed/source", &oid]);
        git(
            &repository,
            &[
                "symbolic-ref",
                "refs/heads/seed/alias",
                "refs/heads/seed/direct",
            ],
        );

        with_repository_mutation(&repository, || {
            assert!(resolve_ref_locked(&repository, "refs/heads/seed/alias").is_err());
            assert!(
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &oid,
                    "refs/heads/seed/alias",
                    &oid,
                )
                .is_err(),
                "a symbolic source must be refused before mutation"
            );
            assert!(
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/seed/alias",
                    &oid,
                    "refs/heads/seed/source",
                    &oid,
                )
                .is_err(),
                "a symbolic target must be refused before mutation"
            );
            assert_eq!(
                resolve_ref_locked(&repository, "refs/heads/seed/direct")?.as_deref(),
                Some(oid.as_str())
            );
            assert_eq!(
                resolve_ref_locked(&repository, "refs/heads/seed/source")?.as_deref(),
                Some(oid.as_str())
            );
            Ok(())
        })
        .expect("symref checks remain local and closed");
        assert_eq!(
            git(&repository, &["symbolic-ref", "refs/heads/seed/alias"]),
            "refs/heads/seed/direct"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn atomic_ref_transaction_deletes_only_the_exact_source() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &oid]);

        with_repository_mutation(&repository, || {
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                "refs/heads/seed/source",
                &oid,
            )?;
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Commit(oid.clone())
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/seed/source")?,
                DirectRefObservation::Missing
            );
            Ok(())
        })
        .expect("atomic source deletion");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn atomic_ref_transaction_leaves_source_when_target_is_stale() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let stale_target = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &stale_target]);
        std::fs::write(repository.join("tracked"), "new target\n").expect("target change");
        git(&repository, &["commit", "-qam", "advance target"]);
        let current_target = git(&repository, &["rev-parse", "HEAD"]);

        with_repository_mutation(&repository, || {
            assert!(
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &stale_target,
                    "refs/heads/seed/source",
                    &stale_target,
                )
                .is_err()
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Commit(current_target.clone())
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/seed/source")?,
                DirectRefObservation::Commit(stale_target.clone())
            );
            Ok(())
        })
        .expect("stale target fails without source mutation");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn atomic_ref_transaction_closes_the_post_precheck_target_race() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let expected_target = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &expected_target]);
        let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
        let raced_target = git(
            &repository,
            &[
                "commit-tree",
                &tree,
                "-p",
                &expected_target,
                "-m",
                "raced target",
            ],
        );
        let hook_repository = repository.clone();
        let hook_target = raced_target.clone();
        set_atomic_ref_pre_spawn_test_hook(move || {
            git(
                &hook_repository,
                &["update-ref", "refs/heads/main", &hook_target],
            );
        });

        with_repository_mutation(&repository, || {
            assert!(
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &expected_target,
                    "refs/heads/seed/source",
                    &expected_target,
                )
                .is_err(),
                "transaction must re-verify the target after its direct-ref precheck"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Commit(raced_target.clone())
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/seed/source")?,
                DirectRefObservation::Commit(expected_target.clone())
            );
            Ok(())
        })
        .expect("raced target leaves source untouched");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn atomic_ref_transaction_refuses_equal_oid_target_to_source_symref_race() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &oid]);
        let hook_repository = repository.clone();
        set_atomic_ref_pre_spawn_test_hook(move || {
            git(
                &hook_repository,
                &["symbolic-ref", "refs/heads/main", "refs/heads/seed/source"],
            );
        });

        with_repository_mutation(&repository, || {
            assert!(
                delete_source_ref_atomically_locked(
                    &repository,
                    "refs/heads/main",
                    &oid,
                    "refs/heads/seed/source",
                    &oid,
                )
                .is_err(),
                "prepared-phase direct-ref proof must reject an equal-OID symref"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/main")?,
                DirectRefObservation::Symbolic,
                "the raced target symref must not be clobbered"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, "refs/heads/seed/source")?,
                DirectRefObservation::Commit(oid.clone()),
                "the source must remain reachable after transaction abort"
            );
            Ok(())
        })
        .expect("equal-OID symref race aborts without mutation");
        assert_eq!(
            git(&repository, &["symbolic-ref", "refs/heads/main"]),
            "refs/heads/seed/source"
        );
        assert_eq!(
            git(&repository, &["rev-parse", "refs/heads/main^{commit}"]),
            oid,
            "the preserved target symref must not dangle"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn atomic_ref_transaction_disables_reference_transaction_hooks() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &oid]);
        let hook_dir = temp.path().join("hooks");
        std::fs::create_dir_all(&hook_dir).expect("hook directory");
        let marker = temp.path().join("reference-transaction-ran");
        let hook = hook_dir.join("reference-transaction");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf invoked > '{}'\ngit -c core.hooksPath=/dev/null update-ref refs/heads/seed/hook-rewrite {}\nwhile :; do sleep 1; done\n",
                marker.display(),
                oid
            ),
        )
        .expect("reference transaction hook");
        make_executable(&hook);
        git(
            &repository,
            &[
                "config",
                "core.hooksPath",
                hook_dir.to_str().expect("UTF-8 hook directory"),
            ],
        );

        let started = Instant::now();
        with_repository_mutation(&repository, || {
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                "refs/heads/seed/source",
                &oid,
            )
        })
        .expect("hook-disabled reference transaction");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!marker.exists(), "reference-transaction hook executed");
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/hook-rewrite")
                .expect("observe forbidden hook rewrite"),
            DirectRefObservation::Missing
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_configured_reference_hook_in_the_repository_never_runs_in_a_settlement_transaction_9488() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &oid]);
        let marker = temp.path().join("configured-hook-ran");
        let hook = temp.path().join("configured-hook");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nprintf invoked > '{}'\n", marker.display()),
        )
        .expect("configured hook");
        make_executable(&hook);
        for (key, value) in [
            ("hook.worker.command", hook.to_str().expect("UTF-8 hook")),
            ("hook.worker.event", "reference-transaction"),
        ] {
            git(&repository, &["config", key, value]);
        }

        with_repository_mutation(&repository, || {
            delete_source_ref_atomically_locked(
                &repository,
                "refs/heads/main",
                &oid,
                "refs/heads/seed/source",
                &oid,
            )
        })
        .expect("settlement transaction");
        assert!(!marker.exists(), "a configured reference hook executed");
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/source")
                .expect("observe deleted source"),
            DirectRefObservation::Missing
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn configured_reference_hook_never_runs_during_settlement_replay_or_restoration_1626() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        let source_ref = "refs/heads/seed/replay-restore-1626";
        git(&repository, &["update-ref", source_ref, &oid]);

        let marker = temp.path().join("configured-hook-ran");
        let hook = temp.path().join("configured-hook");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nprintf invoked > '{}'\n", marker.display()),
        )
        .expect("configured hook");
        make_executable(&hook);
        for (key, value) in [
            ("hook.worker.command", hook.to_str().expect("UTF-8 hook")),
            ("hook.worker.event", "reference-transaction"),
            ("hook.worker.enabled", "true"),
        ] {
            git(&repository, &["config", key, value]);
        }

        with_repository_mutation(&repository, || {
            require_reacquirable_ref_lock_locked(&repository, source_ref, &oid)?;
            assert!(
                !marker.exists(),
                "configured hook executed during direct replay lock proof"
            );

            restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &oid)?;
            assert!(
                !marker.exists(),
                "configured hook executed during restoration replay path"
            );

            delete_ref_compare_locked(&repository, source_ref, &oid)?;
            assert!(
                !marker.exists(),
                "configured hook executed during compare-delete"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Missing
            );

            restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &oid)?;
            assert!(
                !marker.exists(),
                "configured hook executed during missing-ref restoration"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Commit(oid.clone())
            );
            Ok(())
        })
        .expect("settlement replay and restoration must disarm configured hooks");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn raced_config_hook_between_snapshot_and_git_fails_closed_for_replay_and_restoration_1626() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        let source_ref = "refs/heads/seed/config-race-1626";
        git(&repository, &["update-ref", source_ref, &oid]);

        let raced_marker = temp.path().join("raced-hook-ran");
        let raced_hook = temp.path().join("raced-hook");
        std::fs::write(
            &raced_hook,
            format!("#!/bin/sh\nprintf raced > '{}'\n", raced_marker.display()),
        )
        .expect("raced hook");
        make_executable(&raced_hook);
        let config_path = repository.join(".git/config");
        let raced_section = format!(
            "\n[hook \"raced\"]\n\tevent = reference-transaction\n\tcommand = {}\n",
            raced_hook.display()
        );

        with_repository_mutation(&repository, || {
            // #1626: prove Git's own config lock blocks concurrent `git config` while settlement runs, and a direct config rewrite bypassing the lock fails closed before Git spawns.
            let hook_repo = repository.clone();
            let hook_cfg = config_path.clone();
            let hook_section = raced_section.clone();
            let hook_cmd_path = raced_hook.to_str().expect("UTF-8 hook").to_owned();
            set_settlement_config_race_test_hook(move || {
                let locked = Command::new("git")
                    .current_dir(&hook_repo)
                    .args(["config", "hook.blocked.command", &hook_cmd_path])
                    .output()
                    .expect("run concurrent git config");
                assert!(
                    !locked.status.success(),
                    "concurrent git config must be blocked by settlement config.lock"
                );
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&hook_cfg)
                    .expect("open repo config");
                file.write_all(hook_section.as_bytes())
                    .expect("append raced hook");
            });
            let replay_err = require_reacquirable_ref_lock_locked(&repository, source_ref, &oid)
                .expect_err("raced config change during replay must fail closed");
            assert!(
                replay_err
                    .to_string()
                    .contains("settlement repository config changed"),
                "unexpected replay race error: {replay_err}"
            );
            assert!(
                !raced_marker.exists(),
                "raced hook must never execute during replay"
            );

            delete_ref_compare_locked(&repository, source_ref, &oid)?;
            assert!(
                !raced_marker.exists(),
                "previously appended hook must now be disarmed cleanly"
            );

            let raced_section_2 = format!(
                "\n[hook \"raced2\"]\n\tevent = reference-transaction\n\tcommand = {}\n",
                raced_hook.display()
            );
            let hook_cfg_2 = config_path.clone();
            set_settlement_config_race_test_hook(move || {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&hook_cfg_2)
                    .expect("open repo config");
                file.write_all(raced_section_2.as_bytes())
                    .expect("append second raced hook");
            });
            let restore_err =
                restore_source_ref_if_missing_atomically_locked(&repository, source_ref, &oid)
                    .expect_err("raced config change during restoration must fail closed");
            assert!(
                restore_err
                    .to_string()
                    .contains("settlement repository config changed"),
                "unexpected restoration race error: {restore_err}"
            );
            assert!(
                !raced_marker.exists(),
                "raced hook must never execute during restoration"
            );
            assert_eq!(
                observe_direct_ref_locked(&repository, source_ref)?,
                DirectRefObservation::Missing,
                "failed restoration must not have spawned git update-ref"
            );
            Ok(())
        })
        .expect("config race fail-closed proof");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn lock_section_fixture(temp: &Path, body: &str) -> (PathBuf, String, tempfile::TempDir) {
        let repository = temp.join("repository");
        let oid = initialize_repository(&repository);
        git(&repository, &["branch", "seed/source", &oid]);
        let steps = tempfile::tempdir().expect("section directory");
        let step = steps.path().join("reference-transaction");
        std::fs::write(&step, format!("#!/bin/sh\nset -eu\n{body}")).expect("section script");
        make_executable(&step);
        (repository, oid, steps)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn the_settlement_section_runs_while_git_holds_the_transaction_lock_9488() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let seen = temp.path().join("seen");
        let (repository, oid, steps) = lock_section_fixture(
            temp.path(),
            &format!(
                "[ \"$#\" -eq 1 ] && [ \"$1\" = prepared ]\nif git -c core.hooksPath=/dev/null update-ref refs/heads/seed/source \"$SEED_SETTLEMENT_SOURCE_OID\" 2>/dev/null; then\n    printf unlocked > '{seen}'\nelse\n    printf locked > '{seen}'\nfi\n",
                seen = seen.display()
            ),
        );
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(&repository);
        rsid_core::sandbox_git::harden_command(&mut command);
        let section =
            ref_lock_section(&steps, &command, &[("SEED_SETTLEMENT_SOURCE_OID", &oid)]).unwrap();
        let output = capture_bounded_ref_lock_section(
            command,
            "lock section fixture",
            &format!("start\ndelete refs/heads/seed/source {oid}\nprepare\ncommit\n"),
            section,
        )
        .expect("lock section");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(&seen).expect("section ran"),
            "locked"
        );
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/source")
                .expect("observe committed delete"),
            DirectRefObservation::Missing
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn a_refused_settlement_section_aborts_the_transaction_9488() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let (repository, oid, steps) = lock_section_fixture(temp.path(), "exit 7\n");
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(&repository);
        rsid_core::sandbox_git::harden_command(&mut command);
        let section = ref_lock_section(&steps, &command, &[]).unwrap();
        let output = capture_bounded_ref_lock_section(
            command,
            "refused lock section fixture",
            &format!("start\ndelete refs/heads/seed/source {oid}\nprepare\ncommit\n"),
            section,
        )
        .expect("lock section outcome");
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert_eq!(
            observe_direct_ref_locked(&repository, "refs/heads/seed/source")
                .expect("observe kept source"),
            DirectRefObservation::Commit(oid)
        );

        let (other, other_oid, never) =
            lock_section_fixture(&temp.path().join("other"), "exit 0\n");
        let mut command = git_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .current_dir(&other);
        rsid_core::sandbox_git::harden_command(&mut command);
        let section = ref_lock_section(&never, &command, &[]).unwrap();
        let output = capture_bounded_ref_lock_section(
            command,
            "unprepared lock section fixture",
            &format!(
                "start\nverify refs/heads/seed/source {}\nprepare\ncommit\n",
                "1".repeat(other_oid.len())
            ),
            section,
        )
        .expect("unprepared outcome");
        assert!(!output.status.success(), "{output:?}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_proofs_ignore_replace_refs() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(
            &repository,
            &["config", "user.email", "replace@example.test"],
        );
        git(&repository, &["config", "user.name", "Replace Test"]);
        std::fs::write(repository.join("tracked"), "base\n").expect("base file");
        git(&repository, &["add", "tracked"]);
        git(&repository, &["commit", "-qm", "source"]);
        let source = git(&repository, &["rev-parse", "HEAD"]);
        let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
        let unrelated = git(&repository, &["commit-tree", &tree, "-m", "unrelated"]);
        let forged_descendant = git(
            &repository,
            &["commit-tree", &tree, "-p", &source, "-m", "forged"],
        );
        git(&repository, &["update-ref", "refs/heads/main", &unrelated]);
        git(
            &repository,
            &["update-ref", "refs/heads/seed/source", &source],
        );
        git(&repository, &["replace", &unrelated, &forged_descendant]);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(["merge-base", "--is-ancestor", &source, &unrelated])
                .status()
                .expect("run forged replace-ref control")
                .success(),
            "control must prove the replace ref would forge ancestry without the hardening"
        );

        with_repository_mutation(&repository, || {
            let target = observe_repository_target_locked(&repository)?;
            assert_eq!(target.target_oid, unrelated);
            assert!(!is_ancestor_locked(
                &repository,
                &source,
                &target.target_oid
            )?);
            Ok(())
        })
        .expect("replace refs cannot manufacture settlement ancestry");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_proofs_ignore_legacy_grafts_with_a_positive_control() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let source = initialize_repository(&repository);
        let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
        let unrelated = git(&repository, &["commit-tree", &tree, "-m", "unrelated"]);
        git(&repository, &["update-ref", "refs/heads/main", &unrelated]);
        let grafts = repository.join(".git/info/grafts");
        std::fs::write(&grafts, format!("{unrelated} {source}\n")).expect("legacy graft");

        let positive_control = Command::new("git")
            .env_remove("GIT_NO_REPLACE_OBJECTS")
            .env_remove("GIT_GRAFT_FILE")
            .arg("-C")
            .arg(&repository)
            .args(["merge-base", "--is-ancestor", &source, &unrelated])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run legacy graft control");
        assert!(
            positive_control.success(),
            "control must prove the graft would forge ancestry without hardening"
        );

        with_repository_mutation(&repository, || {
            assert!(!is_ancestor_locked(&repository, &source, &unrelated)?);
            Ok(())
        })
        .expect("legacy grafts cannot manufacture settlement ancestry");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_proofs_ignore_a_planted_commit_graph_with_a_positive_control() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let source = initialize_repository(&repository);
        let tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);
        let unrelated = git(&repository, &["commit-tree", &tree, "-m", "unrelated"]);
        git(&repository, &["update-ref", "refs/heads/main", &unrelated]);
        assert!(!is_ancestor_locked(&repository, &source, &unrelated).expect("before the plant"));
        rsid_core::sandbox_git::forged_commit_graph::plant(
            &repository.join(".git"),
            &source,
            &unrelated,
            &tree,
        );

        // Hermetic positive control (hub #7386): demonstrated where the host's
        // git loads the graph, recorded as not demonstrable elsewhere; the
        // hardened proof is asserted either way.
        let fooled = rsid_core::sandbox_git::forged_commit_graph::plain_git_is_fooled(
            &repository,
            &source,
            &unrelated,
        );

        with_repository_mutation(&repository, || {
            assert!(
                !is_ancestor_locked(&repository, &source, &unrelated)?,
                "plain git fooled: {fooled}; {}",
                rsid_core::sandbox_git::forged_commit_graph::git_version()
            );
            Ok(())
        })
        .expect("a planted commit-graph cannot manufacture settlement ancestry");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_cache_allowlist_preserves_other_status_records() {
        for status in [
            b"!! scripts/__pycache__/\0".as_slice(),
            b"!! .pytest_cache/\0!! nested/cache.pyc\0".as_slice(),
            b"!! odd\nname/__pycache__/\0".as_slice(),
            b"!! scripts/__pycache__/generated.pyc\0".as_slice(),
        ] {
            assert!(only_regenerable_ignored_output(
                Path::new("/nonexistent"),
                status
            ));
        }
        for status in [
            b"!! ignored.secret\0".as_slice(),
            b"!! ignored-parent/\0".as_slice(),
            b"?? scripts/__pycache__/new.pyc\0".as_slice(),
            b" M tracked.pyc\0".as_slice(),
            b"!! __pycache__\0".as_slice(),
            b"!! scripts/__pycache__/keep.secret\0".as_slice(),
            b"!! .pytest_cache/x.secret\0".as_slice(),
            b"!! prefix__pycache__/\0".as_slice(),
            b"!! .pytest_cache_backup/\0".as_slice(),
            b"!! __pycache__/\0!! ignored.secret\0".as_slice(),
            b"R  renamed\0!! __pycache__/\0".as_slice(),
        ] {
            assert!(!only_regenerable_ignored_output(
                Path::new("/nonexistent"),
                status
            ));
        }
    }

    /// Every record the desktop build leaves (#6315) plus the script caches
    /// the Mac evidence showed beside them.
    const DESKTOP_BUILD_STATUS_6315: &[u8] = b"!! desktop/dist/\0\
        !! desktop/node_modules/\0\
        !! desktop/PARITY.md\0\
        !! desktop/PARITY.md.48213.tmp\0\
        !! desktop/src/actions/index.generated.ts\0\
        !! desktop/src/actions/runtime.generated.ts\0\
        !! desktop/src-tauri/src/handlers.generated.rs\0\
        !! desktop/src-tauri/src/modules.generated.rs\0\
        !! desktop/src-tauri/gen/schemas/linux-schema.json\0\
        !! desktop/src-tauri/gen/schemas/macOS-schema.json\0\
        !! desktop/src-tauri/gen/schemas/windows-schema.json\0\
        !! desktop/src-tauri/gen/schemas/android-schema.json\0\
        !! desktop/src-tauri/gen/schemas/iOS-schema.json\0\
        !! scripts/__pycache__/\0\
        !! tools/__pycache__/\0";

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_desktop_build_output_accepts_only_exact_records_6315() {
        let temp = tempfile::tempdir().expect("temporary roots");
        let with_directory = temp.path().join("directory");
        std::fs::create_dir_all(with_directory.join("desktop/node_modules/pkg")).unwrap();
        let sibling = temp.path().join("sibling/desktop/node_modules");
        std::fs::create_dir_all(&sibling).unwrap();
        let with_link = temp.path().join("link");
        std::fs::create_dir_all(with_link.join("desktop")).unwrap();
        std::os::unix::fs::symlink(&sibling, with_link.join("desktop/node_modules")).unwrap();
        let with_file = temp.path().join("file");
        std::fs::create_dir_all(with_file.join("desktop")).unwrap();
        std::fs::write(with_file.join("desktop/node_modules"), "not an install").unwrap();

        assert!(only_regenerable_ignored_output(
            &with_directory,
            DESKTOP_BUILD_STATUS_6315
        ));
        for record in DESKTOP_BUILD_STATUS_6315
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let mut status = record.to_vec();
            status.push(0);
            assert!(
                only_regenerable_ignored_output(&with_directory, &status),
                "{}",
                String::from_utf8_lossy(record)
            );
        }
        // A symlinked install is reported without the slash and accepted from
        // `lstat` alone; its target is never opened.
        assert!(only_regenerable_ignored_output(
            &with_link,
            b"!! desktop/node_modules\0!! desktop/dist/\0"
        ));
        for (root, record) in [
            (&with_link, b"!! desktop/node_modules/\0".as_slice()),
            (&with_directory, b"!! desktop/node_modules\0".as_slice()),
            (&with_file, b"!! desktop/node_modules\0".as_slice()),
            (&with_file, b"!! desktop/node_modules/\0".as_slice()),
            (
                &temp.path().join("absent"),
                b"!! desktop/node_modules/\0".as_slice(),
            ),
        ] {
            assert!(
                !only_regenerable_ignored_output(root, record),
                "{} at {}",
                String::from_utf8_lossy(record),
                root.display()
            );
        }

        for record in [
            b"!! crates/x/dist/\0".as_slice(),
            b"!! dist/\0".as_slice(),
            b"!! x/desktop/dist/\0".as_slice(),
            b"!! desktop/dist\0".as_slice(),
            b"!! desktop/dist/keep.secret\0".as_slice(),
            b"!! desktop/node_modules/pkg/index.js\0".as_slice(),
            b"!! crates/x/node_modules/\0".as_slice(),
            b"!! node_modules/\0".as_slice(),
            b"!! PARITY.md\0".as_slice(),
            b"!! crates/x/PARITY.md\0".as_slice(),
            b"!! desktop/PARITY.mdx\0".as_slice(),
            b"!! desktop/PARITY.md.tmp\0".as_slice(),
            b"!! desktop/PARITY.md..tmp\0".as_slice(),
            b"!! desktop/PARITY.md.12a.tmp\0".as_slice(),
            b"!! desktop/PARITY.md.1/2.tmp\0".as_slice(),
            b"!! desktop/PARITY.md.1.tmp/\0".as_slice(),
            b"!! desktop/src/actions/other.generated.ts\0".as_slice(),
            b"!! crates/x/src/actions/index.generated.ts\0".as_slice(),
            b"!! desktop/src-tauri/gen/foo.txt\0".as_slice(),
            b"!! desktop/src-tauri/gen/android/\0".as_slice(),
            b"!! desktop/src-tauri/gen/schemas/\0".as_slice(),
            b"!! desktop/src-tauri/gen/schemas/plan9-schema.json\0".as_slice(),
            b"!! desktop/keep.secret\0".as_slice(),
            b"?? desktop/PARITY.md\0".as_slice(),
            b"?? desktop/dist/new.js\0".as_slice(),
            b" M desktop/src-tauri/gen/schemas/capabilities.json\0".as_slice(),
            b" M desktop/PARITY.md\0".as_slice(),
        ] {
            assert!(
                !only_regenerable_ignored_output(&with_directory, record),
                "{}",
                String::from_utf8_lossy(record)
            );
            let mut mixed = DESKTOP_BUILD_STATUS_6315.to_vec();
            mixed.extend_from_slice(record);
            assert!(
                !only_regenerable_ignored_output(&with_directory, &mixed),
                "beside build output: {}",
                String::from_utf8_lossy(record)
            );
        }
    }

    /// The real `desktop/.gitignore` rules, a full desktop build's output and a
    /// symlinked `desktop/node_modules`: the root settles with the digest of a
    /// root that never built, the link target is untouched, and every extra
    /// path keeps it (#6315).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_desktop_build_output_is_regenerable_under_real_rules_6315() {
        let temp = crate::test_support::disk_backed_tempdir("desktop-output-6315");
        let repository = stamped_repository(&temp);
        let ignore_rules =
            std::fs::read(Path::new(rsi_common::manifest_dir!()).join("../../desktop/.gitignore"))
                .expect("repository desktop/.gitignore");
        let schemas = repository.join("desktop/src-tauri/gen/schemas");
        std::fs::create_dir_all(&schemas).unwrap();
        std::fs::write(repository.join("desktop/.gitignore"), ignore_rules).unwrap();
        for tracked in ["acl-manifests", "capabilities", "desktop-schema"] {
            std::fs::write(schemas.join(format!("{tracked}.json")), "{}\n").unwrap();
        }
        git(&repository, &["add", "desktop"]);
        git(&repository, &["commit", "-qm", "desktop sources"]);
        let observe = |repository: &Path| {
            with_repository_mutation(repository, || {
                observe_worktree_locked(repository, repository)
            })
            .expect("observe worktree")
        };
        let before = observe(&repository);
        assert!(before.clean, "{before:?}");

        let sibling = temp.path().join("sibling-sandbox/desktop/node_modules");
        std::fs::create_dir_all(sibling.join("pkg")).unwrap();
        std::fs::write(sibling.join("pkg/index.js"), "sibling install").unwrap();
        std::os::unix::fs::symlink(&sibling, repository.join("desktop/node_modules")).unwrap();
        for (path, body) in [
            ("desktop/dist/assets/index.js", "bundle"),
            ("desktop/PARITY.md", "parity"),
            ("desktop/PARITY.md.48213.tmp", "parity in flight"),
            ("desktop/src/actions/index.generated.ts", "generated"),
            ("desktop/src/actions/runtime.generated.ts", "generated"),
            ("desktop/src-tauri/src/handlers.generated.rs", "generated"),
            ("desktop/src-tauri/src/modules.generated.rs", "generated"),
            ("desktop/src-tauri/gen/schemas/linux-schema.json", "{}"),
            ("desktop/src-tauri/gen/schemas/macOS-schema.json", "{}"),
            ("scripts/__pycache__/helper.cpython-313.pyc", "bytecode"),
            ("tools/__pycache__/helper.cpython-313.pyc", "bytecode"),
        ] {
            let path = repository.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let linked = observe(&repository);
        assert!(linked.clean, "{linked:?}");
        assert_eq!(linked.clean_state_digest, before.clean_state_digest);
        assert_eq!(
            std::fs::read_to_string(sibling.join("pkg/index.js")).unwrap(),
            "sibling install"
        );

        std::fs::remove_file(repository.join("desktop/node_modules")).unwrap();
        std::fs::create_dir_all(repository.join("desktop/node_modules/pkg")).unwrap();
        std::fs::write(
            repository.join("desktop/node_modules/pkg/index.js"),
            "install",
        )
        .unwrap();
        let installed = observe(&repository);
        assert!(installed.clean, "{installed:?}");
        assert_eq!(installed.clean_state_digest, before.clean_state_digest);

        for case in [
            "gen_other",
            "gen_mobile",
            "ignored_beside",
            "tracked_schema",
            "untracked_beside",
        ] {
            let path = match case {
                "gen_other" => "desktop/src-tauri/gen/notes.txt",
                "gen_mobile" => "desktop/src-tauri/gen/android/app/build.gradle.kts",
                "ignored_beside" => "desktop/dist-notes.secret",
                "tracked_schema" => "desktop/src-tauri/gen/schemas/capabilities.json",
                _ => "desktop/src/actions/authored.ts",
            };
            let path = repository.join(path);
            let original = std::fs::read(&path).ok();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "retain data").unwrap();
            let observation = observe(&repository);
            assert!(!observation.clean, "{case}: {observation:?}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "retain data",
                "observation preserves data: {case}"
            );
            match original {
                Some(original) => std::fs::write(&path, original).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
            if case == "gen_mobile" {
                // Git reports an empty ignored directory too.
                std::fs::remove_dir_all(repository.join("desktop/src-tauri/gen/android")).unwrap();
            }
        }
        assert!(observe(&repository).clean, "every case restored");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_scratch_accepts_only_exact_collapsed_record_6109() {
        let temp = crate::test_support::disk_backed_tempdir("scratch-record-6109");
        let repository = stamped_repository(&temp);
        let scratch =
            super::super::execution_scratch::SandboxExecutionScratch::prepare_for_test(&repository)
                .unwrap();
        let scratch_dir = in_root_scratch_dir(&repository, &scratch);
        let tasks = scratch_dir.join("claude-uid/project/tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        std::fs::write(tasks.join("task.output"), "provider scratch").unwrap();
        assert!(settlement_clean(&repository));
        assert!(only_regenerable_ignored_output(
            &repository,
            b"!! .rsi-tmp/\0"
        ));
        for record in [
            b"?? .rsi-tmp/\0".as_slice(),
            b"!! .rsi-tmp\0".as_slice(),
            b"!! x/.rsi-tmp/\0".as_slice(),
            b"!! .rsi-tmp-foo/\0".as_slice(),
            b"!! .rsi-tmp/task.output\0".as_slice(),
            b"!! .rsi-tmp/generated.pyc\0".as_slice(),
            b"!! .rsi-tmp/__pycache__/\0".as_slice(),
            b"!! x/.rsi-tmp/generated.pyc\0".as_slice(),
            b" M .rsi-tmp/tracked\0".as_slice(),
            b"?? .rsi-tmp/authored\0".as_slice(),
            b" M tracked\0".as_slice(),
            b"?? authored\0".as_slice(),
            b"!! unexpected.secret\0".as_slice(),
        ] {
            assert!(
                !only_regenerable_ignored_output(&repository, record),
                "{record:?}"
            );
            let mut mixed = b"!! .rsi-tmp/\0".to_vec();
            mixed.extend_from_slice(record);
            assert!(
                !only_regenerable_ignored_output(&repository, &mixed),
                "{mixed:?}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_scratch_impostors_and_separate_git_records_stay_dirty_6109() {
        for case in [
            "file",
            "symlink",
            "mode",
            "nested",
            "prefix",
            "tracked_outside",
            "tracked_inside",
            "untracked_outside",
            "untracked_inside",
            "ignored_outside",
            "ignored_inside",
            "ignored_bytecode_inside",
            "ignored_cache_inside",
        ] {
            let temp = crate::test_support::disk_backed_tempdir("scratch-impostor-6109");
            let repository = stamped_repository(&temp);
            let scratch =
                super::super::execution_scratch::SandboxExecutionScratch::prepare_for_test(
                    &repository,
                )
                .unwrap();
            let scratch_dir = in_root_scratch_dir(&repository, &scratch);
            assert!(settlement_clean(&repository), "positive control: {case}");
            let excluded = repository.join(".git/info/exclude");
            match case {
                "file" | "symlink" => {
                    std::fs::remove_dir(&scratch_dir).unwrap();
                    if case == "file" {
                        std::fs::write(&scratch_dir, "retain data").unwrap();
                    } else {
                        std::os::unix::fs::symlink(repository.join("target"), &scratch_dir)
                            .unwrap();
                    }
                    assert!(!only_regenerable_ignored_output(
                        &repository,
                        b"!! .rsi-tmp/\0"
                    ));
                }
                "mode" => {
                    std::fs::set_permissions(&scratch_dir, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                "nested" | "prefix" => {
                    let path = if case == "nested" {
                        "x/.rsi-tmp"
                    } else {
                        ".rsi-tmp-foo"
                    };
                    std::fs::create_dir_all(repository.join(path)).unwrap();
                    std::fs::write(repository.join(path).join("task.output"), "retain data")
                        .unwrap();
                    std::fs::write(&excluded, ".rsi-tmp/\n.rsi-tmp-foo/\n").unwrap();
                }
                "tracked_outside" => {
                    std::fs::write(repository.join("tracked"), "changed").unwrap();
                }
                "tracked_inside" => {
                    std::fs::write(scratch_dir.join("tracked"), "base").unwrap();
                    git(&repository, &["add", "-f", ".rsi-tmp/tracked"]);
                    git(
                        &repository,
                        &["commit", "-qm", "tracked scratch path is source"],
                    );
                    std::fs::write(scratch_dir.join("tracked"), "changed").unwrap();
                }
                "untracked_outside" => {
                    std::fs::write(repository.join("authored"), "retain data").unwrap();
                }
                "untracked_inside" => {
                    std::fs::write(&excluded, "").unwrap();
                    std::fs::write(scratch_dir.join("authored"), "retain data").unwrap();
                }
                "ignored_outside" => {
                    std::fs::write(repository.join("unexpected.secret"), "retain data").unwrap();
                }
                "ignored_inside" | "ignored_bytecode_inside" | "ignored_cache_inside" => {
                    std::fs::write(&excluded, "").unwrap();
                    let path = match case {
                        "ignored_inside" => "keep.secret",
                        "ignored_bytecode_inside" => "generated.pyc",
                        _ => "__pycache__/generated.pyc",
                    };
                    let path = scratch_dir.join(path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, "retain separately reported data").unwrap();
                }
                _ => unreachable!(),
            }
            let observation = with_repository_mutation(&repository, || {
                observe_worktree_locked(&repository, &repository)
            })
            .unwrap();
            assert!(!observation.clean, "{case}: {observation:?}");
            assert!(
                repository.join("tracked").exists(),
                "observation preserves data: {case}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_cleanliness_includes_ignored_content() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(
            &repository,
            &["config", "user.email", "ignored@example.test"],
        );
        git(&repository, &["config", "user.name", "Ignored Test"]);
        std::fs::write(repository.join(".gitignore"), "ignored.bin\n").expect("ignore file");
        git(&repository, &["add", ".gitignore"]);
        git(&repository, &["commit", "-qm", "base"]);
        std::fs::write(repository.join("ignored.bin"), "retained data\n").expect("ignored data");

        with_repository_mutation(&repository, || {
            let observation = observe_worktree_locked(&repository, &repository)?;
            assert!(!observation.clean, "ignored files are settlement data");
            Ok(())
        })
        .expect("observe ignored content");
    }

    /// Hub #6659: the Mac audit counted roots dirty that `git status --short`
    /// reports clean, for ignored build output outside the desktop records.
    /// Real `.gitignore` rules, real observer: the output alone is clean, and
    /// each real change beside it (tracked edit, untracked file, unknown
    /// ignored data, the same directory name elsewhere) is still dirty.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_project_build_output_is_clean_but_real_work_is_dirty_6659() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["config", "user.email", "audit@example.test"]);
        git(&repository, &["config", "user.name", "Audit Test"]);
        std::fs::write(
            repository.join(".gitignore"),
            "target\nbuild/\n*.xcodeproj/\nsrc-tauri/gen/\n/frontend-mobile/node_modules\n\
             /frontend-mobile/dist/\nremote/ios/build/\ndist/\n*.secret\n",
        )
        .expect("ignore rules");
        std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
        // The records that belong to other projects come from this project's
        // own committed declaration (hub #6663), not from RSI's built-ins.
        std::fs::create_dir_all(repository.join(".rsi")).expect("profile directory");
        std::fs::write(repository.join(".rsi/project.toml"), OTHER_PROJECT_PROFILE)
            .expect("profile");
        git(
            &repository,
            &["add", ".gitignore", "tracked", ".rsi/project.toml"],
        );
        git(&repository, &["commit", "-qm", "base"]);
        for directory in [
            "target/debug",
            "build/out",
            "PsychicSquare.xcodeproj/x",
            "remote/ios/RSIRemote.xcodeproj/x",
            "src-tauri/gen/schemas",
            "frontend-mobile/node_modules/pkg",
            "frontend-mobile/dist",
            "remote/ios/build/DerivedData",
        ] {
            std::fs::create_dir_all(repository.join(directory)).expect("output directory");
            std::fs::write(repository.join(directory).join("out"), "generated\n")
                .expect("generated file");
        }
        let clean = |repository: &Path| -> bool {
            with_repository_mutation(repository, || {
                Ok(observe_worktree_locked(repository, repository)?.clean)
            })
            .expect("observe worktree")
        };
        assert!(clean(&repository), "build output alone is git-clean");

        std::fs::create_dir_all(repository.join("crates/x/dist")).expect("nested dist");
        std::fs::write(repository.join("crates/x/dist/out"), "x\n").expect("nested output");
        assert!(!clean(&repository), "the same name elsewhere stays data");
        std::fs::remove_dir_all(repository.join("crates")).expect("remove nested dist");
        assert!(clean(&repository));

        // Unknown ignored data beside a listed directory stays data: the
        // root-level file is its own `!!` record.
        std::fs::write(repository.join("keep.secret"), "unique\n").expect("secret");
        assert!(!clean(&repository), "unknown ignored data stays data");
        std::fs::remove_file(repository.join("keep.secret")).expect("remove secret");
        assert!(clean(&repository));
        // Everything below a listed directory is declared regenerable: the
        // same kind of file there is covered by the collapsed `!! build/`
        // record, so it does not make the root dirty (documented rule).
        std::fs::write(repository.join("build/keep.secret"), "generated\n").expect("secret");
        assert!(
            clean(&repository),
            "content below a listed directory is covered by its collapsed record"
        );
        std::fs::remove_file(repository.join("build/keep.secret")).expect("remove secret");
        assert!(clean(&repository));

        std::fs::write(repository.join("remote/ios/untracked.swift"), "x\n").expect("untracked");
        assert!(!clean(&repository), "an untracked file is real work");
        std::fs::remove_file(repository.join("remote/ios/untracked.swift")).expect("remove");
        assert!(clean(&repository));

        std::fs::write(repository.join("tracked"), "edited\n").expect("tracked edit");
        assert!(!clean(&repository), "a tracked edit is real work");
        git(&repository, &["checkout", "--", "tracked"]);
        assert!(clean(&repository));

        // A symlinked install is accepted only in its symlink form.
        let sibling = temp.path().join("sibling/node_modules");
        std::fs::create_dir_all(&sibling).expect("sibling install");
        std::fs::remove_dir_all(repository.join("frontend-mobile/node_modules"))
            .expect("remove install");
        std::os::unix::fs::symlink(&sibling, repository.join("frontend-mobile/node_modules"))
            .expect("link install");
        assert!(clean(&repository), "a symlinked install is build output");
    }

    /// The `[settlement]` declaration of the project the #6659 fixture models.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    const OTHER_PROJECT_PROFILE: &str = "version = 1\n[settlement]\n\
        build_output = [\"build\", \"PsychicSquare.xcodeproj\", \"src-tauri/gen\", \"frontend-mobile/dist\"]\n\
        install_directories = [\"frontend-mobile/node_modules\", \"frontend/node_modules\"]\n";

    /// A repository with `.gitignore` rules for `build/` and `target`, one
    /// commit, and `profile` (when given) committed as `.rsi/project.toml`.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn settlement_fixture(temp: &Path, name: &str, profile: Option<&str>) -> PathBuf {
        let repository = temp.join(name);
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["config", "user.email", "audit@example.test"]);
        git(&repository, &["config", "user.name", "Audit Test"]);
        std::fs::write(repository.join(".gitignore"), "target\nbuild/\n").expect("ignore rules");
        let mut paths = vec![".gitignore"];
        if let Some(profile) = profile {
            std::fs::create_dir_all(repository.join(".rsi")).expect("profile directory");
            std::fs::write(repository.join(".rsi/project.toml"), profile).expect("profile");
            paths.push(".rsi/project.toml");
        }
        let mut add = vec!["add"];
        add.extend(paths);
        git(&repository, &add);
        git(&repository, &["commit", "-qm", "base"]);
        repository
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    fn declared_clean(origin: &Path, root: &Path) -> bool {
        with_repository_mutation(origin, || Ok(observe_worktree_locked(origin, root)?.clean))
            .expect("observe worktree")
    }

    /// Hub #6663: a record declared for project A does not make a project B
    /// root clean, and RSI's own `target/` stays the only built-in directory.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_build_output_declaration_is_per_project_6663() {
        let temp = tempfile::tempdir().expect("temporary directories");
        let declaring = settlement_fixture(
            temp.path(),
            "project-a",
            Some("version = 1\n[settlement]\nbuild_output = [\"build\"]\n"),
        );
        let undeclared = settlement_fixture(temp.path(), "project-b", None);
        let other_profile = settlement_fixture(
            temp.path(),
            "project-c",
            Some("version = 1\n[settlement]\nbuild_output = [\"dist\"]\n"),
        );
        for repository in [&declaring, &undeclared, &other_profile] {
            std::fs::create_dir_all(repository.join("build")).expect("build output");
            std::fs::write(repository.join("build/out"), "generated\n").expect("output");
        }
        assert!(declared_clean(&declaring, &declaring), "A declared build");
        assert!(
            !declared_clean(&undeclared, &undeclared),
            "an undeclared project's build/ stays data"
        );
        assert!(
            !declared_clean(&other_profile, &other_profile),
            "a declaration for another directory does not cover build/"
        );
        // RSI's own record needs no declaration.
        std::fs::remove_dir_all(undeclared.join("build")).expect("remove build");
        std::fs::create_dir_all(undeclared.join("target/debug")).expect("target");
        std::fs::write(undeclared.join("target/debug/out"), "generated\n").expect("output");
        assert!(declared_clean(&undeclared, &undeclared), "RSI target/");
    }

    /// Hub #6663: the declaration is read from the repository's committed
    /// profile, never from the worktree under observation. A linked worktree
    /// whose own commit declares `build` is still dirty when the repository
    /// does not.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_declaration_comes_from_the_repository_not_the_worktree_6663() {
        let temp = tempfile::tempdir().expect("temporary directories");
        let origin = settlement_fixture(temp.path(), "origin", None);
        let linked = temp.path().join("linked");
        git(
            &origin,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "declares",
                linked.to_str().expect("utf-8 path"),
            ],
        );
        std::fs::create_dir_all(linked.join(".rsi")).expect("profile directory");
        std::fs::write(
            linked.join(".rsi/project.toml"),
            "version = 1\n[settlement]\nbuild_output = [\"build\"]\n",
        )
        .expect("profile");
        git(&linked, &["add", ".rsi/project.toml"]);
        git(&linked, &["commit", "-qm", "declare"]);
        std::fs::create_dir_all(linked.join("build")).expect("build output");
        std::fs::write(linked.join("build/out"), "generated\n").expect("output");
        assert!(
            !declared_clean(&origin, &linked),
            "a worktree cannot declare its own output regenerable"
        );
    }

    /// Hub #6663: a nested Git repository below a listed directory keeps the
    /// root, whether the directory is declared or one of RSI's built-ins,
    /// and whether the ignore rule is in `.gitignore` or only in
    /// `.git/info/exclude`.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_listed_directory_with_a_nested_repository_is_retained_6663() {
        let temp = tempfile::tempdir().expect("temporary directories");
        let repository = settlement_fixture(
            temp.path(),
            "repository",
            Some("version = 1\n[settlement]\nbuild_output = [\"build\", \"gen\"]\n"),
        );
        // `gen` is ignored only through `.git/info/exclude`.
        std::fs::write(repository.join(".git/info/exclude"), "gen/\n").expect("exclude");
        for directory in ["build", "gen", "remote/ios/build"] {
            std::fs::create_dir_all(repository.join(directory)).expect("output directory");
            std::fs::write(repository.join(directory).join("out"), "generated\n").expect("out");
        }
        assert!(
            declared_clean(&repository, &repository),
            "plain output is regenerable"
        );
        for (directory, nested) in [
            ("build", "build/clone"),
            ("gen", "gen"),
            ("remote/ios/build", "remote/ios/build/clone"),
        ] {
            let nested = repository.join(nested);
            std::fs::create_dir_all(&nested).expect("nested directory");
            git(&nested, &["init", "-q", "-b", "main"]);
            git(&nested, &["config", "user.email", "nested@example.test"]);
            git(&nested, &["config", "user.name", "Nested Test"]);
            std::fs::write(nested.join("work"), "unpushed\n").expect("work");
            git(&nested, &["add", "work"]);
            git(&nested, &["commit", "-qm", "unpushed work"]);
            assert!(
                !declared_clean(&repository, &repository),
                "{directory} holds a nested repository and must be retained"
            );
            std::fs::remove_dir_all(nested.join(".git")).expect("remove nested repository");
            assert!(declared_clean(&repository, &repository));
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_declaration_parses_bounded_and_fails_closed_6663() {
        use rsid_config::settlement_declaration::parse_declaration;

        let parsed = parse_declaration(
            "version = 1\n[recipes]\n[settlement]\nbuild_output = [\"a/b\"]\n\
             install_directories = [\"c\"]\n",
        )
        .expect("declaration");
        assert_eq!(parsed.build_output, ["a/b"]);
        assert_eq!(parsed.install_directories, ["c"]);
        assert!(!parsed.is_empty());

        let too_many = (0..=MAX_SETTLEMENT_PATHS)
            .map(|index| format!("\"d{index}\""))
            .collect::<Vec<_>>()
            .join(",");
        let too_long = "x".repeat(MAX_SETTLEMENT_PATH_BYTES + 1);
        for text in [
            "build_output = [\"a\"]\n".to_string(),
            "version = 1\n".to_string(),
            "version = 2\n[settlement]\nbuild_output = [\"a\"]\n".to_string(),
            "version = 1\n[settlement]\nunknown = [\"a\"]\n".to_string(),
            "version = 1\n[settlement]\nbuild_output = \"a\"\n".to_string(),
            format!("version = 1\n[settlement]\nbuild_output = [{too_many}]\n"),
            format!("version = 1\n[settlement]\nbuild_output = [\"{too_long}\"]\n"),
            "not toml [".to_string(),
        ] {
            assert!(parse_declaration(&text).is_none(), "{text}");
        }
        for path in [
            "",
            "/abs",
            "dir/",
            "a//b",
            "../up",
            "a/../b",
            ".",
            ".git",
            "a/.git",
            ".rsi",
            ".rsi-tmp",
            "a/.rsi-tmp/b",
            "glob*",
            "a\\b",
            "bang!",
            "nul\0byte",
        ] {
            let declaration = SettlementDeclaration {
                build_output: vec![path.to_string()],
                install_directories: Vec::new(),
            };
            assert!(declaration.validate().is_err(), "{path:?}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_keeps_individually_ignored_files_under_cache_directories_dirty() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(
            &repository,
            &["config", "user.email", "settlement@example.test"],
        );
        git(&repository, &["config", "user.name", "Settlement Test"]);
        std::fs::write(repository.join(".gitignore"), "*.pyc\n*.secret\n").expect("ignore rules");
        git(&repository, &["add", ".gitignore"]);
        git(&repository, &["commit", "-qm", "base"]);
        let cache = repository.join("scripts/__pycache__");
        std::fs::create_dir_all(&cache).expect("cache directory");
        std::fs::write(cache.join("generated.pyc"), "regenerable\n").expect("ignored bytecode");
        std::fs::write(cache.join("keep.secret"), "unique ignored data\n").expect("ignored secret");

        with_repository_mutation(&repository, || {
            let observation = observe_worktree_locked(&repository, &repository)?;
            assert!(
                !observation.clean,
                "an individually ignored non-cache file under __pycache__ is settlement data"
            );
            Ok(())
        })
        .expect("observe ignored cache contents");
    }

    fn stamped_repository(temp: &tempfile::TempDir) -> PathBuf {
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["config", "user.email", "stamp@example.test"]);
        git(&repository, &["config", "user.name", "Stamp Test"]);
        std::fs::write(
            repository.join(".gitignore"),
            ".rsi-build-env.json\n*.pyc\n__pycache__/\n*.secret\n",
        )
        .expect("ignore rules");
        std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
        git(&repository, &["add", ".gitignore", "tracked"]);
        git(&repository, &["commit", "-qm", "base"]);
        repository
    }

    fn write_daemon_stamp(repository: &Path) {
        std::fs::write(
            repository.join(super::super::execution_scratch::BUILD_ENV_RECORD),
            br#"{"version":1,"env":{"CARGO_TARGET_DIR":"/x"}}"#,
        )
        .expect("daemon stamp");
    }

    fn settlement_clean(repository: &Path) -> bool {
        with_repository_mutation(repository, || {
            Ok(observe_worktree_locked(repository, repository)?.clean)
        })
        .expect("observe worktree")
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_observes_untracked_stamp_in_makefile_project_401() {
        let temp = crate::test_support::disk_backed_tempdir("makefile-stamp-401");
        let repository = stamped_repository(&temp);
        git(&repository, &["rm", ".gitignore", "tracked"]);
        std::fs::write(repository.join("Makefile"), "test:\n\t@true\n").unwrap();
        git(&repository, &["add", "Makefile"]);
        git(&repository, &["commit", "-qm", "Makefile only"]);
        write_daemon_stamp(&repository);
        // Empty daemon scratch directories do not authorize ignoring target data.
        std::fs::create_dir_all(repository.join("target/.rsi-tmp")).unwrap();
        let observe = || {
            with_repository_mutation(&repository, || {
                observe_worktree_locked(&repository, &repository)
            })
            .unwrap()
        };
        let baseline = observe();
        assert_eq!(baseline.clean, cfg!(unix), "ownership proof is Unix-only");
        std::fs::write(repository.join("target/authored.txt"), "retain me").unwrap();
        let dirty = observe();
        assert!(!dirty.clean);
        assert_ne!(dirty.clean_state_digest, baseline.clean_state_digest);
        assert!(dirty.dirty_detail.unwrap().contains("target/authored.txt"));
        std::fs::remove_file(repository.join("target/authored.txt")).unwrap();
        assert_eq!(observe().clean_state_digest, baseline.clean_state_digest);
        // A tracked marker is source, even if it has the daemon's JSON shape.
        git(&repository, &["add", ".rsi-build-env.json"]);
        git(&repository, &["commit", "-qm", "tracked marker"]);
        std::fs::write(
            repository.join(".rsi-build-env.json"),
            br#"{"version":1,"env":{}}"#,
        )
        .unwrap();
        assert!(!observe().clean);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_unproven_untracked_stamps_401() {
        let temp = crate::test_support::disk_backed_tempdir("unproven-stamp-401");
        let repository = stamped_repository(&temp);
        git(&repository, &["rm", ".gitignore"]);
        git(&repository, &["commit", "-qm", "no ignores"]);
        let stamp = repository.join(super::super::execution_scratch::BUILD_ENV_RECORD);
        for body in [
            "not json",
            r#"{"version":2,"env":{}}"#,
            r#"{"version":1,"env":{},"authored":true}"#,
        ] {
            std::fs::write(&stamp, body).unwrap();
            assert!(!settlement_clean(&repository));
        }
        std::fs::remove_file(&stamp).unwrap();
        let elsewhere = temp.path().join("authored-marker");
        std::fs::write(&elsewhere, br#"{"version":1,"env":{}}"#).unwrap();
        std::fs::hard_link(&elsewhere, &stamp).unwrap();
        assert!(!settlement_clean(&repository));
        std::fs::remove_file(&stamp).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&elsewhere, &stamp).unwrap();
            assert!(!settlement_clean(&repository));
        }
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_accepts_the_daemon_stamp_with_python_caches_2610() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        write_daemon_stamp(&repository);
        let cache = repository.join("scripts/__pycache__");
        std::fs::create_dir_all(&cache).expect("cache directory");
        std::fs::write(cache.join("generated.pyc"), "regenerable\n").expect("bytecode");
        assert!(settlement_clean(&repository));
    }

    /// Without Unix ownership proof even a well-formed daemon stamp is
    /// unproven, so the root is retained (#2615).
    #[cfg(not(unix))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_the_stamp_without_ownership_proof_2615() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        write_daemon_stamp(&repository);
        assert!(!settlement_clean(&repository));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_unknown_ignored_data_beside_the_stamp_2610() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        write_daemon_stamp(&repository);
        std::fs::write(repository.join("operator.secret"), "unique data\n").expect("data");
        assert!(!settlement_clean(&repository));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_a_substituted_stamp_2610() {
        let stamp = super::super::execution_scratch::BUILD_ENV_RECORD;
        // A symlink, even to a well-formed stamp.
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        #[cfg(unix)]
        {
            let elsewhere = temp.path().join("elsewhere.json");
            std::fs::write(&elsewhere, br#"{"version":1,"env":{}}"#).expect("target");
            std::os::unix::fs::symlink(&elsewhere, repository.join(stamp)).expect("symlink");
            assert!(!settlement_clean(&repository));
        }
        // A regular file of the wrong shape.
        for body in [
            r#"{"version":2,"env":{}}"#,
            r#"{"version":1,"env":{"A":1}}"#,
            r#"{"version":1,"env":{},"extra":true}"#,
            "not json",
        ] {
            let temp = tempfile::tempdir().expect("temporary repository");
            let repository = stamped_repository(&temp);
            std::fs::write(repository.join(stamp), body).expect("stamp");
            assert!(!settlement_clean(&repository), "{body}");
        }
        // A directory in the stamp's place.
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        std::fs::create_dir(repository.join(stamp)).expect("directory");
        std::fs::write(repository.join(stamp).join("x.secret"), "x").expect("file");
        assert!(!settlement_clean(&repository));
    }

    /// A stamp over the size bound is retained even when it parses as the
    /// exact shape (#2610, #2615).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_an_oversize_stamp_2615() {
        let stamp = super::super::execution_scratch::BUILD_ENV_RECORD;
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        let padding = "x".repeat(70 * 1024);
        std::fs::write(
            repository.join(stamp),
            format!(r#"{{"version":1,"env":{{"PAD":"{padding}"}}}}"#),
        )
        .expect("oversize stamp");
        assert!(!settlement_clean(&repository));
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_a_hardlinked_stamp_2615() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        write_daemon_stamp(&repository);
        assert!(settlement_clean(&repository), "positive control");
        std::fs::hard_link(
            repository.join(super::super::execution_scratch::BUILD_ENV_RECORD),
            temp.path().join("second-link.json"),
        )
        .expect("second link");
        assert!(!settlement_clean(&repository));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_changed_source_beside_the_stamp_2610() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = stamped_repository(&temp);
        write_daemon_stamp(&repository);
        std::fs::write(repository.join("tracked"), "changed\n").expect("change");
        assert!(!settlement_clean(&repository));
        std::fs::write(repository.join("tracked"), "base\n").expect("restore");
        std::fs::write(repository.join("new-source.rs"), "fn main() {}\n").expect("untracked");
        assert!(!settlement_clean(&repository));
    }

    /// A repository whose `.gitignore` lacks the stamp entry, so the stamp
    /// shows as `?? .rsi-build-env.json` (#3759).
    fn unignored_stamp_repository(temp: &tempfile::TempDir) -> PathBuf {
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["config", "user.email", "stamp@example.test"]);
        git(&repository, &["config", "user.name", "Stamp Test"]);
        std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
        git(&repository, &["add", "tracked"]);
        git(&repository, &["commit", "-qm", "base"]);
        repository
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_accepts_an_untracked_daemon_stamp_3759() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = unignored_stamp_repository(&temp);
        write_daemon_stamp(&repository);
        let status = git(&repository, &["status", "--porcelain"]);
        assert!(status.contains("?? .rsi-build-env.json"), "{status}");
        assert!(settlement_clean(&repository));
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_other_untracked_files_beside_the_untracked_stamp_3759() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = unignored_stamp_repository(&temp);
        write_daemon_stamp(&repository);
        assert!(settlement_clean(&repository), "positive control");
        std::fs::write(repository.join("other.txt"), "data\n").expect("other file");
        assert!(!settlement_clean(&repository));
        std::fs::remove_file(repository.join("other.txt")).expect("remove other");
        // Same name below the root is not the stamp.
        std::fs::create_dir(repository.join("sub")).expect("subdirectory");
        std::fs::write(repository.join("sub/.rsi-build-env.json"), "x").expect("nested");
        assert!(!settlement_clean(&repository));
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_retains_an_unauthentic_untracked_stamp_3759() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = unignored_stamp_repository(&temp);
        std::fs::write(
            repository.join(super::super::execution_scratch::BUILD_ENV_RECORD),
            "operator notes\n",
        )
        .expect("foreign stamp");
        assert!(!settlement_clean(&repository));
    }

    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn removal_clears_only_the_untracked_authentic_stamp_3759() {
        let stamp = super::super::execution_scratch::BUILD_ENV_RECORD;
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = unignored_stamp_repository(&temp);
        write_daemon_stamp(&repository);
        remove_daemon_untracked_stamp(&repository).expect("clear stamp");
        assert!(!repository.join(stamp).exists());
        assert!(settlement_clean(&repository));

        // A tracked stamp is source, never cleared.
        write_daemon_stamp(&repository);
        git(&repository, &["add", stamp]);
        remove_daemon_untracked_stamp(&repository).expect("keep tracked");
        assert!(repository.join(stamp).exists());

        // An unproven file is left for Git to refuse.
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = unignored_stamp_repository(&temp);
        std::fs::write(repository.join(stamp), "operator notes\n").expect("foreign");
        remove_daemon_untracked_stamp(&repository).expect("keep foreign");
        assert!(repository.join(stamp).exists());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn settlement_cleanliness_rejects_assume_unchanged_content() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(
            &repository,
            &["config", "user.email", "visibility@example.test"],
        );
        git(&repository, &["config", "user.name", "Visibility Test"]);
        std::fs::write(repository.join("tracked"), "base\n").expect("tracked file");
        git(&repository, &["add", "tracked"]);
        git(&repository, &["commit", "-qm", "base"]);
        git(
            &repository,
            &["update-index", "--assume-unchanged", "tracked"],
        );
        std::fs::write(repository.join("tracked"), "unique retained bytes\n")
            .expect("hidden tracked modification");

        with_repository_mutation(&repository, || {
            let observation = observe_worktree_locked(&repository, &repository)?;
            assert!(!observation.clean, "index visibility flags retain the root");
            Ok(())
        })
        .expect("observe assume-unchanged content");
        assert!(repository.join("tracked").exists());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn cleanliness_observation_bypasses_a_lying_fsmonitor() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let head = initialize_repository(&repository);
        let monitor = temp.path().join("lying-fsmonitor");
        std::fs::write(&monitor, "#!/bin/sh\nprintf 'rsi-token\\0'\n").expect("lying fsmonitor");
        make_executable(&monitor);
        git(
            &repository,
            &[
                "config",
                "core.fsmonitor",
                monitor.to_str().expect("UTF-8 fsmonitor path"),
            ],
        );
        git(&repository, &["config", "core.fsmonitorHookVersion", "2"]);
        assert!(
            git(
                &repository,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )
            .is_empty(),
            "clean baseline"
        );
        git(
            &repository,
            &["update-index", "--fsmonitor-valid", "tracked"],
        );
        std::fs::write(repository.join("tracked"), "bytes hidden by fsmonitor\n")
            .expect("hidden modification");
        assert!(
            git(
                &repository,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )
            .is_empty(),
            "positive control must prove configured fsmonitor can lie"
        );

        let (clean, observed_head) =
            observe_clean_head_bounded(&repository).expect("bounded fork observation");
        assert!(!clean, "child-fork observation must bypass fsmonitor");
        assert_eq!(observed_head, head);
        with_repository_mutation(&repository, || {
            let observation = observe_worktree_locked(&repository, &repository)?;
            assert!(!observation.clean, "settlement must bypass fsmonitor");
            Ok(())
        })
        .expect("fsmonitor-independent settlement observation");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn dirty_paths_include_staged_renamed_deleted_and_untracked_work() {
        let repo = tempfile::tempdir().unwrap();
        initialize_repository(repo.path());
        std::fs::write(repo.path().join("deleted"), "base").unwrap();
        std::fs::write(repo.path().join(".gitignore"), "secret.local\n").unwrap();
        git(repo.path(), &["add", "deleted", ".gitignore"]);
        git(repo.path(), &["commit", "-qm", "fixtures"]);
        git(repo.path(), &["mv", "tracked", "renamed work"]);
        std::fs::remove_file(repo.path().join("deleted")).unwrap();
        std::fs::write(repo.path().join("new\nwork"), "untracked").unwrap();
        std::fs::write(repo.path().join("secret.local"), "private fixture bytes").unwrap();
        assert_eq!(
            dirty_paths_bounded(repo.path()).unwrap(),
            vec!["deleted", "new\nwork", "renamed work", "tracked",]
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("secret.local")).unwrap(),
            "private fixture bytes"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn dirty_paths_reports_index_flags_that_hide_tracked_work() {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let repo = tempfile::tempdir().unwrap();
            initialize_repository(repo.path());
            git(repo.path(), &["update-index", flag, "tracked"]);
            std::fs::write(repo.path().join("tracked"), "hidden work\n").unwrap();
            assert_eq!(dirty_paths_bounded(repo.path()).unwrap(), vec!["tracked"]);
            assert!(!observe_clean_head_bounded(repo.path()).unwrap().0);
            assert_eq!(
                std::fs::read_to_string(repo.path().join("tracked")).unwrap(),
                "hidden work\n"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn worktree_observation_accepts_a_repo_scale_index_stream() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        initialize_repository(&repository);
        let bulk = repository.join("bulk");
        std::fs::create_dir_all(&bulk).expect("bulk index directory");
        let mut minimum_index_stream_bytes = 0_usize;
        for index in 0..1_200 {
            let name = format!("entry-{index:04}-{}.txt", "x".repeat(72));
            minimum_index_stream_bytes += 2 + "bulk/".len() + name.len() + 1;
            std::fs::write(bulk.join(name), "indexed\n").expect("bulk indexed file");
        }
        assert!(minimum_index_stream_bytes > MAX_GIT_OUTPUT_BYTES);
        git(&repository, &["add", "bulk"]);
        git(&repository, &["commit", "-qm", "large index"]);

        with_repository_mutation(&repository, || {
            let observation = observe_worktree_locked(&repository, &repository)?;
            assert!(observation.clean);
            assert!(observation.clean_state_digest.starts_with("sha256:"));
            Ok(())
        })
        .expect("repo-scale index stream stays within the record work budget");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn worktree_list_stream_accepts_repository_output_above_capture_limit() {
        let temp = tempfile::tempdir().expect("temporary repository");
        let repository = temp.path().join("repository");
        let oid = initialize_repository(&repository);
        let metadata_root = repository.join(".git/worktrees");
        std::fs::create_dir_all(&metadata_root).expect("worktree metadata root");
        let mut minimum_stream_bytes = 0_usize;
        let mut expected_root = None;
        for index in 0..512 {
            let metadata = metadata_root.join(format!("bulk-{index:04}"));
            std::fs::create_dir_all(&metadata).expect("worktree metadata directory");
            let root = temp
                .path()
                .join(format!("virtual-worktree-{index:04}-{}", "x".repeat(120)));
            std::fs::write(
                metadata.join("gitdir"),
                format!("{}/.git\n", root.display()),
            )
            .expect("worktree gitdir");
            std::fs::write(metadata.join("commondir"), "../..\n").expect("worktree commondir");
            std::fs::write(metadata.join("HEAD"), format!("{oid}\n")).expect("worktree HEAD");
            minimum_stream_bytes += b"worktree ".len()
                + root.as_os_str().as_bytes().len()
                + 1
                + b"HEAD ".len()
                + oid.len()
                + 1
                + b"detached\0\0".len();
            expected_root = Some(root);
        }
        assert!(minimum_stream_bytes > MAX_GIT_OUTPUT_BYTES);

        let entries = list_worktrees_locked(&repository)
            .expect("large worktree registry must stream above capture limit");
        assert_eq!(entries.len(), 513);
        assert!(entries.iter().any(|entry| {
            entry.root.as_path()
                == expected_root
                    .as_ref()
                    .expect("expected final worktree root")
                    .as_path()
        }));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn worktree_list_parser_enforces_its_entry_cap() {
        let mut parser = WorktreeListParser::new(1);
        parser
            .consume(b"worktree /first\0")
            .expect("first worktree path");
        parser.consume(b"\0").expect("first worktree separator");
        parser
            .consume(b"worktree /second\0")
            .expect("second worktree path");
        let error = parser
            .consume(b"\0")
            .expect_err("second worktree exceeds configured entry cap");
        assert!(error.to_string().contains("entry count exceeded bound"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_keeps_diagnostic_tail_on_error() {
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 130000 /dev/zero >&2; echo fatal >&2; exit 1"]);
        let output = capture_bounded_with_limits(
            &mut command,
            "diagnostics",
            None,
            ProcessLimits {
                stderr_tail: true,
                ..short_process_limits()
            },
        )
        .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stderr.len(), MAX_GIT_OUTPUT_BYTES);
        assert!(output.stderr.ends_with(b"fatal\n"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_accepts_each_stream_at_the_exact_cap() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "(head -c 65536 /dev/zero) & (head -c 65536 /dev/zero >&2) & wait",
        ]);
        let output = capture_bounded(command, "exact bounded output").expect("exact cap accepted");
        assert_eq!(output.stdout.len(), MAX_GIT_OUTPUT_BYTES);
        assert_eq!(output.stderr.len(), MAX_GIT_OUTPUT_BYTES);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_rejects_either_stream_above_the_cap() {
        for script in ["head -c 65537 /dev/zero", "head -c 65537 /dev/zero >&2"] {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            let error = capture_bounded(command, "above bounded output")
                .expect_err("one extra byte must be rejected");
            assert!(error.to_string().contains("output exceeded bound"));
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_record_stream_accepts_many_small_records_above_capture_limit() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "i=0; while [ $i -lt 10000 ]; do printf 'record\\n'; i=$((i+1)); done",
        ]);
        let mut records = 0_usize;
        let mut bytes = 0_usize;
        run_bounded_records(
            command,
            None,
            b'\n',
            true,
            "large small-record stream",
            &mut |record| {
                records += 1;
                bytes += record.len();
                Ok(())
            },
        )
        .expect("record streaming has a separate bounded work budget");
        assert_eq!(records, 10_000);
        assert!(bytes > MAX_GIT_OUTPUT_BYTES);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_record_stream_refuses_byte_and_record_work_budget_overruns() {
        let mut byte_command = Command::new("sh");
        byte_command.args([
            "-c",
            "i=0; while [ $i -lt 200 ]; do printf '0123456789\\n'; i=$((i+1)); done",
        ]);
        let byte_error = run_bounded_records_with_limits(
            &mut byte_command,
            None,
            b'\n',
            true,
            "over-budget record bytes",
            ProcessLimits {
                max_stdout_bytes: 1_024,
                ..short_process_limits()
            },
            &mut |_| Ok(()),
        )
        .expect_err("record stream byte budget must be enforced");
        assert!(byte_error.to_string().contains("output exceeded bound"));

        let mut record_command = Command::new("sh");
        record_command.args([
            "-c",
            "i=0; while [ $i -lt 11 ]; do printf 'x\\n'; i=$((i+1)); done",
        ]);
        let record_error = run_bounded_records_with_limits(
            &mut record_command,
            None,
            b'\n',
            true,
            "over-budget record count",
            ProcessLimits {
                max_records: 10,
                ..short_process_limits()
            },
            &mut |_| Ok(()),
        )
        .expect_err("record stream count budget must be enforced");
        assert!(
            record_error
                .to_string()
                .contains("record count exceeded bound")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_record_modes_reject_newline_and_nul_free_overbound_records() {
        for (label, delimiter) in [("newline record", b'\n'), ("NUL record", b'\0')] {
            let mut command = Command::new("sh");
            command.args(["-c", "printf '%065d' 0"]);
            let limits = ProcessLimits {
                max_stdout_bytes: 1024,
                max_record_bytes: 64,
                ..short_process_limits()
            };
            let error = run_bounded_records_with_limits(
                &mut command,
                None,
                delimiter,
                true,
                label,
                limits,
                &mut |_| Ok(()),
            )
            .expect_err("an unterminated overbound record must be rejected while streaming");
            assert!(error.to_string().contains("record exceeded bound"));
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_kills_a_hung_direct_child_at_the_execution_deadline() {
        let temp = tempfile::tempdir().expect("PID marker directory");
        let pid_marker = temp.path().join("direct-child-pid");
        let mut command = Command::new("sh");
        command.env("PID_MARKER", &pid_marker).args([
            "-c",
            "printf '%s\\n' \"$$\" > \"$PID_MARKER\"; while :; do sleep 1; done",
        ]);
        let limits = ProcessLimits {
            execution_timeout: Duration::from_millis(150),
            post_exit_drain_timeout: Duration::from_millis(150),
            ..ProcessLimits::default()
        };
        let started = Instant::now();
        let error = capture_bounded_with_limits(&mut command, "hung direct child", None, limits)
            .expect_err("hung child must hit the overall execution deadline");
        assert!(error.to_string().contains("execution timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid = std::fs::read_to_string(&pid_marker)
            .expect("direct child PID marker")
            .trim()
            .parse::<i32>()
            .expect("numeric direct child PID");
        assert_eq!(
            nix::sys::wait::waitpid(
                nix::unistd::Pid::from_raw(pid),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ),
            Err(nix::errno::Errno::ECHILD),
            "bounded runner must reap its killed direct child before returning"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_kills_descendants_that_inherit_both_pipes() {
        let temp = tempfile::tempdir().expect("marker directory");
        let marker = temp.path().join("descendant-finished");
        let mut command = Command::new("sh");
        command.env("MARKER", &marker).args([
            "-c",
            "(i=0; while [ $i -lt 200000 ]; do printf 0123456789abcdef; printf 0123456789abcdef >&2; i=$((i+1)); done; printf done > \"$MARKER\") & wait",
        ]);
        let error = capture_bounded(command, "descendant bounded output")
            .expect_err("process group must stop at the cap");
        assert!(error.to_string().contains("output exceeded bound"));
        assert!(!marker.exists(), "descendant survived process-group kill");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_kills_quiet_descendant_pipe_holders_after_parent_exit() {
        let temp = tempfile::tempdir().expect("marker directory");
        let marker = temp.path().join("quiet-descendant-finished");
        let mut command = Command::new("sh");
        command
            .env("MARKER", &marker)
            .args(["-c", "(sleep 5; printf done > \"$MARKER\") & exit 0"]);
        let started = Instant::now();
        let output = capture_bounded(command, "quiet descendant output")
            .expect("quiet descendant group is closed after direct exit");
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!marker.exists(), "quiet descendant survived group closure");
    }

    /// #3890: the bench runner's Docker `ssh://` helper starts ssh with `setsid`, which the Git
    /// no-escape filter turns into EPERM (reported as "permission denied ... docker.example.com").
    /// The group-contained capture the bench runner uses lets a descendant call `setsid`, and still
    /// bounds the run; the Git capture keeps denying it.
    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn group_capture_lets_a_descendant_call_setsid_while_the_git_capture_denies_it() {
        let script = "setsid --wait sh -c 'printf escaped'";
        let mut group = Command::new("sh");
        group.args(["-c", script]);
        let output =
            capture_command_bounded_group_for(group, "bench runner", Duration::from_secs(10))
                .expect("group capture runs");
        assert!(
            output.status.success(),
            "setsid failed under Group containment"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "escaped");

        let mut no_escape = Command::new("sh");
        no_escape.args(["-c", script]);
        let denied = capture_command_bounded_for(no_escape, "git call", Duration::from_secs(10))
            .expect("no-escape capture runs");
        assert!(
            !denied.status.success(),
            "the Git capture must keep denying setsid"
        );
        assert_ne!(String::from_utf8_lossy(&denied.stdout), "escaped");
    }

    /// #3900: a command whose child calls `setsid` and outlives the deadline must not survive the
    /// bounded call; the group kill alone cannot reach it.
    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn group_capture_kills_a_setsid_descendant_at_the_deadline() {
        let temp = tempfile::tempdir().expect("pid file directory");
        let pid_file = temp.path().join("escaped.pid");
        let mut command = Command::new("sh");
        command.env("PID_FILE", &pid_file).args([
            "-c",
            "setsid sh -c 'echo $$ > \"$PID_FILE\"; exec sleep 30' & wait",
        ]);
        let error =
            capture_command_bounded_group_for(command, "bench runner", Duration::from_millis(1500))
                .expect_err("the deadline must fire");
        assert!(error.to_string().contains("timed out"), "{error}");
        let escaped: u32 = std::fs::read_to_string(&pid_file)
            .expect("the escaped child published its pid")
            .trim()
            .parse()
            .expect("pid");
        let gone = |pid: u32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|stat| {
                    stat.rsplit(')')
                        .next()
                        .unwrap_or("")
                        .trim_start()
                        .starts_with('Z')
                })
                .unwrap_or(true)
        };
        let dead = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            gone(escaped)
        });
        assert!(dead, "setsid descendant {escaped} survived the deadline");
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_runner_contains_setsids_across_success_error_and_timeout() {
        let temp = tempfile::tempdir().expect("no-escape fixture directory");

        let mut success = no_escape_fixture(&temp.path().join("success"), "success");
        let started = Instant::now();
        let output = capture_bounded_with_limits(
            &mut success.command,
            "successful no-escape command",
            None,
            short_process_limits(),
        )
        .expect("successful command stays bounded");
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_no_escape_helper_reaped(&success);

        let mut error = no_escape_fixture(&temp.path().join("error"), "error");
        let error_result = run_bounded_records_with_limits(
            &mut error.command,
            None,
            b'\n',
            true,
            "failed no-escape command",
            short_process_limits(),
            &mut |_| Ok(()),
        )
        .expect_err("nonzero command status remains an error");
        assert!(
            error_result
                .to_string()
                .contains("Git failed no-escape command failed")
        );
        assert_no_escape_helper_reaped(&error);

        let mut timeout = no_escape_fixture(&temp.path().join("timeout"), "timeout");
        let timeout_result = capture_bounded_with_limits(
            &mut timeout.command,
            "timed-out no-escape command",
            None,
            ProcessLimits {
                execution_timeout: Duration::from_millis(250),
                post_exit_drain_timeout: Duration::from_millis(250),
                ..ProcessLimits::default()
            },
        )
        .expect_err("hung command reaches its execution deadline");
        assert!(timeout_result.to_string().contains("execution timed out"));
        assert_no_escape_helper_reaped(&timeout);
    }

    /// An over-bound quarantine tree is retained with a reason that names the
    /// bound that stopped it, its cap and the observed value, so an operator can
    /// tell a cap from drift (#1205). Lowered test-only bounds; the production
    /// entry cap stays `QUARANTINE_TREE_MAX_ENTRIES`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_names_the_bound_that_stopped_it_1205() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        for index in 0..4 {
            std::fs::write(root.join(format!("file-{index}")), "bytes\n").expect("file");
        }
        let prove = |entries: usize, path_bytes: usize, depth: usize| {
            prove_quarantine_tree_safe_with(
                &root,
                || Ok(None),
                &PackageStoreRoots::none(),
                entries,
                path_bytes,
                depth,
                Duration::from_secs(5),
            )
        };
        // The root plus four files is five entries.
        prove(5, 1_024, 16).expect("a tree at its entry cap is safe");
        let error = prove(3, 1_024, 16).expect_err("over the entry cap is retained");
        let message = error.to_string();
        assert!(
            message.contains("entry count exceeded bound: cap 3 entries, observed 4"),
            "{message}"
        );
        let error = prove(16, 4, 16).expect_err("over the path-byte cap is retained");
        let message = error.to_string();
        assert!(
            message.contains("relative-path bytes exceeded bound: cap 4 bytes, observed "),
            "{message}"
        );
        std::fs::create_dir(root.join("nested")).expect("nested directory");
        let error = prove(16, 1_024, 1).expect_err("over the depth cap is retained");
        let message = error.to_string();
        assert!(
            message.contains("depth exceeded bound: cap 1 levels, reached depth 1"),
            "{message}"
        );
    }

    /// Off Linux and macOS the quarantine tree proof has no xattr inventory, so
    /// it refuses a canonical, mount-free tree instead of vouching for it.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn quarantine_tree_proof_is_refused_where_xattrs_cannot_be_inventoried() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("quarantine tree fixture");
        let root = temp.path().join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        let mountinfo = temp.path().join("mountinfo");
        std::fs::write(&mountinfo, "").expect("empty mount inventory");
        let error =
            prove_quarantine_tree_safe_at(&root, &mountinfo, 16, 1_024, 16, Duration::from_secs(1))
                .expect_err("no xattr inventory, no proof");
        assert!(
            error.to_string().contains("xattr proof is unsupported"),
            "{error}"
        );
    }

    /// Off Linux a leader reaped by `try_wait` has its group left alone (#1259),
    /// so a quiet descendant that holds the pipes ends in the bounded drain
    /// timeout rather than a group kill.
    #[cfg(not(target_os = "linux"))]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn bounded_capture_reports_quiet_descendant_pipe_holders_as_a_drain_timeout() {
        let mut command = Command::new("sh");
        command.args(["-c", "(sleep 1) & exit 0"]);
        let limits = ProcessLimits {
            post_exit_drain_timeout: Duration::from_millis(150),
            ..ProcessLimits::default()
        };
        let started = Instant::now();
        let error = capture_bounded_with_limits(&mut command, "quiet descendant", None, limits)
            .expect_err("an unreaped descendant keeps the pipes open past the drain deadline");
        assert!(error.to_string().contains("drain timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// macOS (#102): the tree proof reads the mount table with `getfsstat`, not
    /// `/proc/self/mountinfo`, and refuses a root that is a mount point.
    #[cfg(target_os = "macos")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn macos_mount_inventory_refuses_a_mount_point_root_and_admits_a_plain_directory() {
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("mount fixture");
        reject_mounts_at_or_below_native(temp.path()).expect("a plain directory has no mount");
        let error = reject_mounts_at_or_below_native(Path::new("/"))
            .expect_err("the root of the file system is a mount point");
        assert!(
            error.to_string().contains("contains a mount point"),
            "{error}"
        );
    }

    /// macOS (#102, hub #3091): each of the four permitted names passes alone
    /// and together, `security.selinux` (no `SELinux` on Darwin) and every near
    /// miss refuses.
    #[cfg(target_os = "macos")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn macos_quarantine_xattr_names_admit_exactly_the_four_platform_attributes() {
        for name in [
            &b"com.apple.provenance\0"[..],
            b"com.apple.quarantine\0",
            b"com.apple.macl\0",
            b"com.apple.lastuseddate#PS\0",
            b"com.apple.provenance\0com.apple.macl\0",
            b"",
        ] {
            check_quarantine_xattr_names(name).expect("a platform attribute passes");
        }
        for name in [
            &b"security.selinux\0"[..],
            b"com.apple.provenancex\0",
            b"com.apple.lastuseddate\0",
            b"com.apple.FinderInfo\0",
            b"com.apple.metadata:kMDItemWhereFroms\0",
            b"user.test\0",
            b"com.apple.provenance\0security.selinux\0",
        ] {
            let error = check_quarantine_xattr_names(name).expect_err("anything else refuses");
            assert!(
                error.to_string().contains("extended attributes or ACLs"),
                "{error}"
            );
        }
    }

    /// macOS (#102): the platform's own provenance attributes pass, any other
    /// extended attribute or an ACL refuses the tree.
    #[cfg(target_os = "macos")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn macos_tree_proof_allows_apple_provenance_and_refuses_other_attributes_and_acls() {
        fn set_xattr(path: &Path, name: &str) {
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            let name = CString::new(name).unwrap();
            // SAFETY: both strings are NUL terminated and the value is 1 byte.
            let rc = unsafe {
                nix::libc::setxattr(path.as_ptr(), name.as_ptr(), b"x".as_ptr().cast(), 1, 0, 0)
            };
            assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        }
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .expect("xattr fixture");
        let file = temp.path().join("file");
        std::fs::write(&file, "x").expect("file");
        reject_extended_attributes(&file).expect("a plain file passes");
        set_xattr(&file, "com.apple.provenance");
        reject_extended_attributes(&file).expect("provenance is the platform's own");
        set_xattr(&file, "user.test");
        let error = reject_extended_attributes(&file).expect_err("a foreign attribute refuses");
        assert!(
            error.to_string().contains("extended attributes or ACLs"),
            "{error}"
        );

        let acl_file = temp.path().join("acl");
        std::fs::write(&acl_file, "x").expect("file");
        let status = Command::new("/bin/chmod")
            .args(["+a", "everyone deny delete"])
            .arg(&acl_file)
            .status()
            .expect("chmod +a");
        assert!(status.success());
        let error = reject_extended_attributes(&acl_file).expect_err("an ACL refuses");
        assert!(
            error.to_string().contains("extended attributes or ACLs"),
            "{error}"
        );
    }

    #[cfg(target_os = "macos")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn macos_backup_exclusion_requires_exact_value_and_directory() {
        fn set(path: &Path, name: &str, value: &[u8]) {
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            let name = CString::new(name).unwrap();
            // SAFETY: Both strings and the value buffer are valid for this call.
            let rc = unsafe {
                nix::libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            };
            assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        }
        let temp = tempfile::Builder::new()
            .prefix("q")
            .tempdir_in(canonical_tmp())
            .unwrap();
        let directory = temp.path().join("dir");
        let file = temp.path().join("file");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let name = "com.apple.metadata:com_apple_backup_excludeItem";
        set(&directory, name, BACKUP_EXCLUDE_VALUE);
        reject_extended_attributes(&directory).expect("exact exclusion on a directory passes");
        set(&file, name, BACKUP_EXCLUDE_VALUE);
        assert!(reject_extended_attributes(&file).is_err());
        set(&directory, name, b"other");
        assert!(reject_extended_attributes(&directory).is_err());
        let mut changed = BACKUP_EXCLUDE_VALUE.to_vec();
        changed[0] ^= 1;
        set(&directory, name, &changed);
        assert!(reject_extended_attributes(&directory).is_err());
        let mut longer = BACKUP_EXCLUDE_VALUE.to_vec();
        longer.extend_from_slice(&[0, 0]);
        set(&directory, name, &longer);
        assert!(reject_extended_attributes(&directory).is_err());
        set(&directory, name, BACKUP_EXCLUDE_VALUE);
        set(&directory, "user.rsi-test", b"x");
        assert!(reject_extended_attributes(&directory).is_err());
        let acl_dir = temp.path().join("acl");
        std::fs::create_dir(&acl_dir).unwrap();
        set(&acl_dir, name, BACKUP_EXCLUDE_VALUE);
        let status = Command::new("/bin/chmod")
            .args(["+a", "everyone deny delete"])
            .arg(&acl_dir)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(reject_extended_attributes(&acl_dir).is_err());
    }

    /// #185: the handoff-ref prune deletes exactly the listed predecessors'
    /// refs that still name their recorded commit; a ref moved since it was
    /// recorded, another seat's ref, `refs/heads` and the tree stay as they were.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-04"))]
    #[test]
    fn prune_manager_handoff_refs_deletes_only_recorded_unmoved_refs_185() {
        let temp = tempfile::tempdir().expect("fixture");
        let repo = temp.path().join("repo");
        let base = initialize_repository(&repo);
        std::fs::write(repo.join("tracked"), "second\n").expect("tracked file");
        git(&repo, &["commit", "-qam", "second"]);
        let second = git(&repo, &["rev-parse", "HEAD"]);
        let (aged, moved, absent, other) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        git(&repo, &["update-ref", &manager_handoff_ref(aged), &base]);
        // Recorded at `base`, since moved to `second`.
        git(&repo, &["update-ref", &manager_handoff_ref(moved), &second]);
        git(&repo, &["update-ref", &manager_handoff_ref(other), &base]);
        let heads = git(&repo, &["for-each-ref", "refs/heads"]);
        let status = git(&repo, &["status", "--porcelain"]);

        let pruned = prune_manager_handoff_refs(
            &repo,
            &[
                (aged, base.clone()),
                (moved, base.clone()),
                (absent, base.clone()),
            ],
        )
        .expect("prune");
        assert_eq!(pruned, vec![aged]);
        let refs = git(
            &repo,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/seed/",
            ],
        );
        let mut expected = vec![
            format!("{} {second}", manager_handoff_ref(moved)),
            format!("{} {base}", manager_handoff_ref(other)),
        ];
        expected.sort();
        let mut listed: Vec<String> = refs.lines().map(str::to_owned).collect();
        listed.sort();
        assert_eq!(listed, expected);
        assert_eq!(git(&repo, &["for-each-ref", "refs/heads"]), heads);
        assert_eq!(git(&repo, &["status", "--porcelain"]), status);
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), second);
        // Idempotent: a second pass finds nothing left to prune.
        assert!(
            prune_manager_handoff_refs(&repo, &[(aged, base.clone()), (moved, base)])
                .expect("second prune")
                .is_empty()
        );
    }
}
