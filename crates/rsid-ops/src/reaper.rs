use sha2::{Digest, Sha256};
#[cfg(any(test, feature = "test-seam"))]
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
#[cfg(any(test, feature = "test-seam"))]
use std::path::PathBuf;
use std::time::{Duration, Instant as StdInstant};
use uuid::Uuid;

use crate::sandbox::git_worktree::QuarantineTreeProof;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_PROC_ENTRY_MAX: usize = 131_072;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_STAMP_TUPLE_MAX: usize = crate::store::STARTUP_PROVIDER_CANDIDATE_MAX;
#[cfg(target_os = "linux")]
const STARTUP_ORPHAN_ENV_MAX_BYTES: usize = 2 * 1024 * 1024;
const STARTUP_ORPHAN_STAT_MAX_BYTES: usize = 16 * 1024;
const STARTUP_ORPHAN_CGROUP_MAX_BYTES: usize = 16 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_POST_KILL_GRACE: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_POST_KILL_POLL: Duration = Duration::from_millis(10);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_FIXED_POINT_MAX_PASSES: usize = 8;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTUP_ORPHAN_TOTAL_DEADLINE: Duration = Duration::from_secs(10);
const QUARANTINE_HOLDER_FIXED_POINT_PASSES: usize = 2;
#[cfg(target_os = "linux")]
mod fuse_mount_helper;
#[cfg(target_os = "macos")]
mod holders_macos;
#[cfg(target_os = "macos")]
mod orphans_macos;

/// Offline operator command; deliberately absent from all RPC/agent catalogs.
pub fn attest_recovery_absent(
    receipt: &std::path::Path,
    confirm: Option<&str>,
    attest_churn: bool,
    legacy_session: Option<Uuid>,
) -> crate::error::Result<()> {
    #[cfg(target_os = "macos")]
    return crate::recovery_attestation::run(receipt, confirm, attest_churn, legacy_session);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (receipt, confirm, attest_churn, legacy_session);
        Err(crate::error::DaemonError::Process(
            "unsupported_on_platform".into(),
        ))
    }
}

// Allow a large /proc to complete its first measured pass, but bound the whole
// attempt even when inventory growth or host contention makes later passes slow.
const QUARANTINE_HOLDER_TOTAL_DEADLINE: Duration = Duration::from_secs(60);
// #9198: how long a task that is still tearing down (past exit_fs or exit_files, not yet a zombie) may take to finish before its half-readable /proc entry counts as a live unreadable holder.
const QUARANTINE_HOLDER_EXIT_SETTLE_BUDGET: Duration = Duration::from_millis(500);
const QUARANTINE_HOLDER_MIN_DEADLINE: Duration = Duration::from_secs(10);
/// Wall-clock budget of the final holder re-proof taken under the repository
/// lock (#1141): short, so the locked section stays a bounded critical section.
pub const QUARANTINE_HOLDER_LOCKED_REPROOF_BUDGET: Duration = Duration::from_secs(3);
const QUARANTINE_HOLDER_INVENTORY_ATTEMPTS: usize = 6;
const QUARANTINE_HOLDER_INVENTORY_BACKOFF: Duration = Duration::from_millis(50);
const QUARANTINE_HOLDER_INVENTORY_INCOMPLETE: &str = "quarantine holder inventory is incomplete:";
const QUARANTINE_HOLDER_PROC_ENTRY_MAX: usize = 131_072;
const QUARANTINE_HOLDER_TASK_ENTRY_MAX: usize = 1_000_000;
const QUARANTINE_HOLDER_STATUS_MAX_BYTES: usize = 64 * 1024;
const QUARANTINE_HOLDER_FD_ENTRY_MAX: usize = 1_000_000;
const QUARANTINE_HOLDER_FDINFO_MAX_BYTES: usize = 16 * 1024 * 1024;
const QUARANTINE_HOLDER_IO_URING_USER_FILES_MAX: usize = 1_000_000;
const QUARANTINE_HOLDER_MAPS_MAX_BYTES: usize = 16 * 1024 * 1024;
const QUARANTINE_HOLDER_MAPS_MAX_RECORDS: usize = 1_000_000;
const QUARANTINE_HOLDER_MOUNTINFO_MAX_BYTES: usize = 16 * 1024 * 1024;
const QUARANTINE_HOLDER_MOUNTINFO_MAX_RECORDS: usize = 131_072;
const QUARANTINE_PLATFORM_CMDLINE_MAX_BYTES: usize = 4 * 1024;
const PORTAL_EXECUTABLE: &str = "/usr/lib/xdg-document-portal";

#[derive(Clone, Copy)]
struct QuarantineHolderScanLimits {
    fixed_point_passes: usize,
    total_deadline: Duration,
    max_proc_entries: usize,
    max_task_entries: usize,
    max_status_bytes: usize,
    max_fd_entries: usize,
    max_fdinfo_bytes: usize,
    max_io_uring_user_files: usize,
    max_maps_bytes: usize,
    max_maps_records: usize,
    max_mountinfo_bytes: usize,
    max_mountinfo_records: usize,
    task_drift_reread_attempts: usize,
    exit_settle_budget: Duration,
}

impl QuarantineHolderScanLimits {
    // #9149: production scans re-read one drifting fd or task by itself instead of restarting /proc.
    fn for_busy_host() -> Self {
        Self {
            task_drift_reread_attempts: 8,
            exit_settle_budget: QUARANTINE_HOLDER_EXIT_SETTLE_BUDGET,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineHolderProof {
    fixed_point_passes: u32,
    trusted_platform_exemptions: u32,
    trusted_platform_exemptions_digest: String,
    foreign_credential_skips: u32,
    /// Unreadable setuid FUSE mount helpers exempted by their mount proof
    /// (#4551), sorted; the digest also binds their start times.
    exempted_unreadable_pids: Vec<i32>,
    evidence_digest: String,
    /// The digest earlier daemons recorded (it hashed the root's raw `st_dev`),
    /// for comparing a run they persisted (#7025).
    legacy_evidence_digest: String,
}

impl QuarantineHolderProof {
    pub const fn fixed_point_passes(&self) -> u32 {
        self.fixed_point_passes
    }

    pub const fn trusted_platform_exemptions(&self) -> u32 {
        self.trusted_platform_exemptions
    }

    pub fn trusted_platform_exemptions_digest(&self) -> &str {
        &self.trusted_platform_exemptions_digest
    }

    /// Persisted across daemon runs, so it binds the root's inode but not its
    /// `st_dev`: a remount renumbers an anonymous device (#7025).
    pub fn evidence_digest(&self) -> &str {
        &self.evidence_digest
    }

    pub fn legacy_evidence_digest(&self) -> &str {
        &self.legacy_evidence_digest
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcTaskCredentials {
    real: u32,
    effective: u32,
    saved: u32,
    filesystem: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcTaskStatus {
    pid: i32,
    tgid: i32,
    credentials: ProcTaskCredentials,
}

impl ProcTaskCredentials {
    const fn contains(self, uid: u32) -> bool {
        self.real == uid || self.effective == uid || self.saved == uid || self.filesystem == uid
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrustedPlatformProcessClass {
    SystemdUserManager,
    SystemdSdPam,
    PortalFuseMountHelper,
    SshdSession,
}

// Scheduling state is a liveness check, not part of process incarnation identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrustedPlatformProcessIdentity {
    class: TrustedPlatformProcessClass,
    start_time: u64,
    uid: u32,
    parent_pid: i32,
    directory_device: u64,
    directory_inode: u64,
    parent_start_time: Option<u64>,
    parent_directory_device: Option<u64>,
    parent_directory_inode: Option<u64>,
    ancestor_pid: Option<i32>,
    ancestor_start_time: Option<u64>,
    ancestor_directory_device: Option<u64>,
    ancestor_directory_inode: Option<u64>,
    platform_binary_device: Option<u64>,
    platform_binary_inode: Option<u64>,
}

#[derive(Clone, Copy)]
enum QuarantineInventoryClass {
    Cwd = 0,
    Root = 1,
    Fd = 2,
    FdInfo = 3,
    Maps = 4,
    MountNamespace = 5,
    MountInfo = 6,
}

const QUARANTINE_INVENTORY_CLASS_COUNT: usize = 7;
const QUARANTINE_INVENTORY_CLASS_NAMES: [&[u8]; QUARANTINE_INVENTORY_CLASS_COUNT] = [
    b"cwd",
    b"root",
    b"fd",
    b"fdinfo",
    b"maps",
    b"mount-namespace",
    b"mountinfo",
];

#[derive(Default)]
struct QuarantineInventoryFailures {
    first: Option<String>,
    all_permission_denied: bool,
    permission_denied_classes: u8,
    mount_namespace_permission_denied: bool,
}

impl QuarantineInventoryFailures {
    fn record_io(
        &mut self,
        class: QuarantineInventoryClass,
        error: &std::io::Error,
        message: String,
    ) {
        let permission_denied = error.kind() == std::io::ErrorKind::PermissionDenied;
        let permission_only_before = self.first.is_some() && self.all_permission_denied;
        if self.first.is_none() || (permission_only_before && !permission_denied) {
            self.all_permission_denied = permission_denied;
            self.first = Some(message);
        } else {
            self.all_permission_denied &= permission_denied;
        }
        if permission_denied {
            self.permission_denied_classes |= 1_u8 << class as u8;
            if matches!(class, QuarantineInventoryClass::MountNamespace) {
                self.mount_namespace_permission_denied = true;
            }
        }
    }

    fn record_non_permission(&mut self, message: String) {
        if self.first.is_none() || self.all_permission_denied {
            self.first = Some(message);
        }
        self.all_permission_denied = false;
    }
}

#[derive(Default)]
struct TrustedPlatformExemptionCounts {
    systemd_user_manager: u32,
    systemd_sd_pam: u32,
    portal_fuse_mount_helper: u32,
    sshd_session: u32,
    /// Tasks skipped because no uid slot is ours (#2816, #2827): fully foreign
    /// tasks skipped before any inventory read, plus permission-denied tasks
    /// that run with a foreign effective and filesystem uid. Counted apart
    /// from the trusted-platform total so that total keeps its meaning. It
    /// describes the latest pass only (`begin_pass` resets it) and is NOT part
    /// of the digest: every other user's process is counted, so a root task
    /// starting or exiting between two passes must not change the evidence.
    foreign_credential_skips: u32,
    permission_denied_classes: [u32; QUARANTINE_INVENTORY_CLASS_COUNT],
    /// Unreadable setuid FUSE mount helpers exempted by their mount proof
    /// (#4551, `fuse_mount_helper.rs`), counted per pass like the classes
    /// above, and their (pid, start time).
    fuse_mount_helper: u32,
    fuse_mount_helper_tasks: std::collections::BTreeSet<(i32, u64)>,
}

impl TrustedPlatformExemptionCounts {
    fn begin_pass(&mut self) {
        self.foreign_credential_skips = 0;
    }

    #[cfg(target_os = "linux")]
    fn record_fuse_mount_helper(
        &mut self,
        pid: i32,
        start_time: u64,
        permission_denied_classes: u8,
    ) -> crate::error::Result<()> {
        self.fuse_mount_helper = self.fuse_mount_helper.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process(
                "quarantine FUSE mount-helper exemption count overflowed".into(),
            )
        })?;
        self.fuse_mount_helper_tasks.insert((pid, start_time));
        self.record_denied_classes(permission_denied_classes)
    }

    fn exempted_unreadable_pids(&self) -> Vec<i32> {
        let mut pids = self
            .fuse_mount_helper_tasks
            .iter()
            .map(|(pid, _)| *pid)
            .collect::<Vec<_>>();
        pids.dedup();
        pids
    }

    fn record_foreign_credential_skip(&mut self) -> crate::error::Result<()> {
        self.foreign_credential_skips =
            self.foreign_credential_skips
                .checked_add(1)
                .ok_or_else(|| {
                    crate::error::DaemonError::Process(
                        "quarantine foreign-credential skip count overflowed".into(),
                    )
                })?;
        Ok(())
    }

    fn record(
        &mut self,
        class: TrustedPlatformProcessClass,
        permission_denied_classes: u8,
    ) -> crate::error::Result<()> {
        let count = match class {
            TrustedPlatformProcessClass::SystemdUserManager => &mut self.systemd_user_manager,
            TrustedPlatformProcessClass::SystemdSdPam => &mut self.systemd_sd_pam,
            TrustedPlatformProcessClass::PortalFuseMountHelper => {
                &mut self.portal_fuse_mount_helper
            }
            TrustedPlatformProcessClass::SshdSession => &mut self.sshd_session,
        };
        *count = count.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process(
                "quarantine trusted-platform exemption count overflowed".into(),
            )
        })?;
        self.record_denied_classes(permission_denied_classes)
    }

    fn record_denied_classes(&mut self, permission_denied_classes: u8) -> crate::error::Result<()> {
        for (index, count) in self.permission_denied_classes.iter_mut().enumerate() {
            if permission_denied_classes & (1_u8 << index) == 0 {
                continue;
            }
            *count = count.checked_add(1).ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "quarantine trusted-platform denied-class count overflowed".into(),
                )
            })?;
        }
        Ok(())
    }

    fn total(&self) -> crate::error::Result<u32> {
        self.systemd_user_manager
            .checked_add(self.systemd_sd_pam)
            .and_then(|count| count.checked_add(self.portal_fuse_mount_helper))
            .and_then(|count| count.checked_add(self.sshd_session))
            .and_then(|count| count.checked_add(self.fuse_mount_helper))
            .ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "quarantine trusted-platform exemption total overflowed".into(),
                )
            })
    }

    fn digest(&self, fixed_point_passes: u32) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"rsi-quarantine-trusted-platform-exemptions-v2\0");
        digest.update(fixed_point_passes.to_be_bytes());
        digest.update(b"systemd-user-manager\0");
        digest.update(self.systemd_user_manager.to_be_bytes());
        digest.update(b"systemd-sd-pam\0");
        digest.update(self.systemd_sd_pam.to_be_bytes());
        digest.update(b"portal-fusermount3\0");
        digest.update(self.portal_fuse_mount_helper.to_be_bytes());
        // Appended only when present so digests recorded before the sshd
        // class existed stay byte-identical.
        if self.sshd_session != 0 {
            digest.update(b"sshd-session\0");
            digest.update(self.sshd_session.to_be_bytes());
        }
        // Likewise appended only when present (#4551); it binds each
        // exempted helper's pid and start time.
        if self.fuse_mount_helper != 0 {
            digest.update(b"unreadable-fuse-mount-helper\0");
            digest.update(self.fuse_mount_helper.to_be_bytes());
            for (pid, start_time) in &self.fuse_mount_helper_tasks {
                digest.update(pid.to_be_bytes());
                digest.update(start_time.to_be_bytes());
            }
        }
        // `foreign_credential_skips` is deliberately absent (#2827): it is an
        // operator-facing count of uninspected foreign processes, not
        // fixed-point evidence, and it varies with unrelated system activity.
        for (name, count) in QUARANTINE_INVENTORY_CLASS_NAMES
            .iter()
            .zip(self.permission_denied_classes)
        {
            digest.update(name);
            digest.update(b"\0");
            digest.update(count.to_be_bytes());
        }
        digest.finalize().into()
    }
}

impl Default for QuarantineHolderScanLimits {
    fn default() -> Self {
        Self {
            fixed_point_passes: QUARANTINE_HOLDER_FIXED_POINT_PASSES,
            total_deadline: QUARANTINE_HOLDER_TOTAL_DEADLINE,
            max_proc_entries: QUARANTINE_HOLDER_PROC_ENTRY_MAX,
            max_task_entries: QUARANTINE_HOLDER_TASK_ENTRY_MAX,
            max_status_bytes: QUARANTINE_HOLDER_STATUS_MAX_BYTES,
            max_fd_entries: QUARANTINE_HOLDER_FD_ENTRY_MAX,
            max_fdinfo_bytes: QUARANTINE_HOLDER_FDINFO_MAX_BYTES,
            max_io_uring_user_files: QUARANTINE_HOLDER_IO_URING_USER_FILES_MAX,
            max_maps_bytes: QUARANTINE_HOLDER_MAPS_MAX_BYTES,
            max_maps_records: QUARANTINE_HOLDER_MAPS_MAX_RECORDS,
            max_mountinfo_bytes: QUARANTINE_HOLDER_MOUNTINFO_MAX_BYTES,
            max_mountinfo_records: QUARANTINE_HOLDER_MOUNTINFO_MAX_RECORDS,
            task_drift_reread_attempts: 0,
            exit_settle_budget: Duration::ZERO,
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static QUARANTINE_HOLDER_FD_BEFORE_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static QUARANTINE_HOLDER_FD_REVALIDATE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static QUARANTINE_HOLDER_FD_FINAL_CONFIRM_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

/// Reap one Session's exact daemon-owned process cohort to a two-empty-pass
/// fixed point. Linux uses the same bounded inventory, full-tuple reproof,
/// start-time proof, and pidfd signal primitive as startup recovery. macOS
/// refuses survivors or uncertain inventories without signaling numeric PIDs.
pub fn reap_session_custody_checked(
    store: &rsid_core::store_lock::Mutex<crate::store::Store>,
    session_id: Uuid,
) -> crate::error::Result<usize> {
    #[cfg(all(any(test, feature = "test-seam"), not(target_os = "linux")))]
    take_runtime_orphan_reap_failure(session_id)?;
    #[cfg(not(target_os = "linux"))]
    let scope;
    let turns = {
        let store = store.blocking_lock();
        #[cfg(not(target_os = "linux"))]
        {
            if !crate::process_recovery::needs_cohort_proof(&store, Some(session_id))? {
                return Ok(0); // Positive normal lifecycle settlement, not a recovery proof.
            }
            scope = Some(crate::process_recovery::cohort_scope(
                &store,
                Some(session_id),
            )?);
        }
        store.list_active_provider_turn_custody()?
    };
    #[cfg(not(target_os = "linux"))]
    return reap_orphans_for_session_scoped(session_id, turns, scope);
    #[cfg(target_os = "linux")]
    reap_orphans_for_session(session_id, turns)
}

/// Strict lost-custody cohort proof; callers with a Store first classify it
/// through `reap_session_custody_checked`. Linux retains its exact reaper.
pub fn reap_orphans_for_session(
    session_id: Uuid,
    turns: Vec<crate::store::provider_turn_custody::ProviderTurnCustody>,
) -> crate::error::Result<usize> {
    #[cfg(not(target_os = "linux"))]
    return reap_orphans_for_session_scoped(session_id, turns, None);
    #[cfg(target_os = "linux")]
    reap_orphans_for_session_scoped(session_id, turns)
}

/// The body of [`reap_orphans_for_session`]. On non-Linux `scope` is the
/// cohort the store describes; `None` (no store at hand) derives it from the
/// recorded provider turns alone, anchoring only on their pids.
fn reap_orphans_for_session_scoped(
    session_id: Uuid,
    turns: Vec<crate::store::provider_turn_custody::ProviderTurnCustody>,
    #[cfg(not(target_os = "linux"))] scope: Option<rsid_core::cohort_recovery::CohortScope>,
) -> crate::error::Result<usize> {
    #[cfg(any(test, feature = "test-seam"))]
    take_runtime_orphan_reap_failure(session_id)?;
    #[cfg(not(target_os = "linux"))]
    {
        let scope = scope.unwrap_or_else(|| scope_from_turns(session_id, &turns));
        return reap_recovery_cohort_checked(
            StartupProcessOwnership::for_sessions(HashSet::from([session_id])),
            scope,
            None,
        );
    }
    #[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
    if let Some(lease) = take_runtime_reap_proc_root(session_id) {
        return reap_orphans_for_session_with_runtime_reap_proc_root_lease(session_id, lease);
    }
    #[cfg(target_os = "linux")]
    {
        let mut ownership = StartupProcessOwnership::for_sessions(HashSet::from([session_id]));
        // Refuse reclamation rather than report empty and allow a second
        // provider turn to launch while this one is still alive.
        for turn in &turns {
            if turn.session_id == session_id && turn.is_adoptable()? {
                return Err(crate::error::DaemonError::Process(
                    "live_detached_turn: adoption required before reclaim".into(),
                ));
            }
        }
        ownership.detached_turns = turns;
        reap_startup_owned_orphans_checked(&ownership)
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
pub fn prepare_runtime_reap_proc_root_operation(
    session_id: Uuid,
) -> crate::error::Result<Option<Box<dyn FnOnce() -> crate::error::Result<usize> + Send>>> {
    // This must precede permit consumption: an injected failure leaves the
    // guard pending so normal Drop removes it without changing test custody.
    take_runtime_orphan_reap_failure(session_id)?;
    Ok(take_runtime_reap_proc_root(session_id).map(|lease| {
        Box::new(move || {
            reap_orphans_for_session_with_runtime_reap_proc_root_lease(session_id, lease)
        }) as Box<dyn FnOnce() -> crate::error::Result<usize> + Send>
    }))
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn reap_orphans_for_session_with_runtime_reap_proc_root_lease(
    session_id: Uuid,
    lease: RuntimeReapProcRootLease,
) -> crate::error::Result<usize> {
    reap_startup_owned_orphans_at(
        &StartupProcessOwnership::for_sessions(HashSet::from([session_id])),
        lease.proc_root(),
        None,
    )
}

#[cfg(any(test, feature = "test-seam"))]
static RUNTIME_REAP_FAILURE: std::sync::LazyLock<std::sync::Mutex<HashSet<Uuid>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

#[cfg(any(test, feature = "test-seam"))]
fn take_runtime_orphan_reap_failure(session_id: Uuid) -> crate::error::Result<()> {
    let mut guard = RUNTIME_REAP_FAILURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.remove(&session_id) {
        return Err(crate::error::DaemonError::Process(
            "injected runtime orphan reap failure".into(),
        ));
    }
    Ok(())
}

/// True while an injected reap failure for `session_id` is still unconsumed,
/// i.e. no runtime reap of that session has run since it was injected.
#[cfg(any(test, feature = "test-seam"))]
pub fn runtime_orphan_reap_failure_pending_for_test(session_id: Uuid) -> bool {
    RUNTIME_REAP_FAILURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&session_id)
}

#[cfg(any(test, feature = "test-seam"))]
pub fn fail_runtime_orphan_reap_for_test(session_id: Uuid) {
    RUNTIME_REAP_FAILURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id);
}

#[cfg(any(test, feature = "test-seam"))]
static CAPACITY_REAP_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(test, feature = "test-seam"))]
pub fn fail_next_capacity_orphan_reap() {
    CAPACITY_REAP_FAILURE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Proof-bearing capacity-only orphan exclusion. Any inventory, signal, or
/// post-kill verification failure refuses the provider boundary.
pub fn reap_capacity_orphans_checked(session_id: Uuid) -> crate::error::Result<usize> {
    #[cfg(any(test, feature = "test-seam"))]
    if CAPACITY_REAP_FAILURE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return Err(crate::error::DaemonError::Process(
            "injected capacity orphan reap failure".into(),
        ));
    }
    #[cfg(not(target_os = "linux"))]
    {
        return reap_orphans_for_session(session_id, Vec::new());
    }
    #[cfg(target_os = "linux")]
    reap_startup_owned_orphans_checked(&StartupProcessOwnership::for_sessions(HashSet::from([
        session_id,
    ])))
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
static STARTUP_PROVIDER_REAP_FAILURE: std::sync::Mutex<Option<Uuid>> = std::sync::Mutex::new(None);
#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum StartupSettlementFaultKind {
    Reap,
    ScanProof,
}

#[cfg(any(test, feature = "test-seam"))]
#[derive(Default)]
struct StartupSettlementFaultRegistry {
    next_token: u64,
    pending: HashMap<(StartupSettlementFaultKind, Uuid), Vec<u64>>,
}

#[cfg(any(test, feature = "test-seam"))]
static STARTUP_SETTLEMENT_FAULTS: std::sync::LazyLock<
    std::sync::Mutex<StartupSettlementFaultRegistry>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(StartupSettlementFaultRegistry::default()));

#[cfg(any(test, feature = "test-seam"))]
pub struct StartupSettlementFaultGuard {
    kind: StartupSettlementFaultKind,
    candidate_id: Uuid,
    token: u64,
}

#[cfg(any(test, feature = "test-seam"))]
impl Drop for StartupSettlementFaultGuard {
    fn drop(&mut self) {
        let mut registry = STARTUP_SETTLEMENT_FAULTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (self.kind, self.candidate_id);
        if let Some(tokens) = registry.pending.get_mut(&key)
            && let Some(index) = tokens.iter().position(|token| *token == self.token)
        {
            tokens.remove(index);
            if tokens.is_empty() {
                registry.pending.remove(&key);
            }
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
fn scoped_startup_settlement_fault(
    kind: StartupSettlementFaultKind,
    candidate_id: Uuid,
) -> StartupSettlementFaultGuard {
    let mut registry = STARTUP_SETTLEMENT_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.next_token = registry.next_token.wrapping_add(1);
    let token = registry.next_token;
    registry
        .pending
        .entry((kind, candidate_id))
        .or_default()
        .push(token);
    StartupSettlementFaultGuard {
        kind,
        candidate_id,
        token,
    }
}

#[cfg(any(test, feature = "test-seam"))]
pub fn scoped_startup_settlement_reap_failure(candidate_id: Uuid) -> StartupSettlementFaultGuard {
    scoped_startup_settlement_fault(StartupSettlementFaultKind::Reap, candidate_id)
}

#[cfg(any(test, feature = "test-seam"))]
pub fn scoped_startup_settlement_scan_proof_failure(
    candidate_id: Uuid,
) -> StartupSettlementFaultGuard {
    scoped_startup_settlement_fault(StartupSettlementFaultKind::ScanProof, candidate_id)
}

type StartupAfterScanHook = Option<Box<dyn FnOnce()>>;

/// A live process of this uid that the settlement orphan scan could neither
/// prove nor signal: the kernel withheld its environment, so its RSI stamps
/// are unread (#149, macOS platform and hardened binaries). Paths are what
/// libproc reports, `None` when unreadable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprovenProcess {
    pub pid: u32,
    pub start_time_micros: u64,
    pub executable: Option<std::path::PathBuf>,
    pub working_directory: Option<std::path::PathBuf>,
}

/// What a settlement orphan reap did: the exact owners it killed, and the
/// processes it left alone because it could not prove them (#149). Kill
/// authority is unchanged: an unproven process is only reported.
#[derive(Debug, Default)]
pub struct SettlementOrphanReap {
    pub reaped: usize,
    pub unproven: Vec<UnprovenProcess>,
}

/// Test seam (#149): the unproven processes a settlement reap whose
/// candidates include the keyed Session reports in place of the real scan's,
/// so a test drives the receipt without a withheld process (and no real
/// process is touched: an injected process is never signalled).
#[cfg(any(test, feature = "test-seam"))]
static INJECTED_UNPROVEN_PROCESSES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<Uuid, Vec<UnprovenProcess>>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-seam"))]
pub fn inject_unproven_settlement_processes(candidate_id: Uuid, processes: Vec<UnprovenProcess>) {
    INJECTED_UNPROVEN_PROCESSES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(candidate_id, processes);
}

#[cfg(any(test, feature = "test-seam"))]
fn take_injected_unproven_processes(candidate_ids: &[Uuid]) -> Option<Vec<UnprovenProcess>> {
    let mut registry = INJECTED_UNPROVEN_PROCESSES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    candidate_ids.iter().find_map(|id| registry.remove(id))
}

#[cfg(any(test, feature = "test-seam"))]
pub struct StartupReaperChild {
    child: Option<std::process::Child>,
    proc_entry: Option<PathBuf>,
}

#[cfg(any(test, feature = "test-seam"))]
impl StartupReaperChild {
    pub fn unregistered(child: std::process::Child) -> Self {
        Self {
            child: Some(child),
            proc_entry: None,
        }
    }

    pub fn pid(&self) -> i32 {
        self.child
            .as_ref()
            .expect("startup fixture child owner")
            .id() as i32
    }

    #[cfg(target_os = "linux")]
    fn register_proc_entry(&mut self, proc_entry: PathBuf) {
        assert!(self.proc_entry.replace(proc_entry).is_none());
    }

    pub fn wait_for_environment(&self, needle: &str) {
        wait_for_process_environment_until(
            self,
            needle,
            StdInstant::now() + Duration::from_secs(2),
        )
        .unwrap_or_else(|error| panic!("{error}"));
    }

    pub fn wait_signalled(&mut self, label: &str) {
        let status = self
            .child
            .take()
            .expect("startup fixture child owner")
            .wait()
            .expect("wait startup fixture child");
        self.remove_entry();
        assert!(status.code().is_none(), "{label}: expected signal exit");
    }

    pub fn is_alive(&mut self, label: &str) -> bool {
        self.child
            .as_mut()
            .expect("startup fixture child owner")
            .try_wait()
            .unwrap_or_else(|error| panic!("{label}: probe startup fixture child: {error}"))
            .is_none()
    }

    pub fn assert_alive(&mut self, label: &str) {
        assert!(self.is_alive(label), "{label}: child unexpectedly exited");
    }

    fn remove_entry(&mut self) {
        if let Some(entry) = self.proc_entry.take() {
            let _ = std::fs::remove_dir_all(entry);
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
fn wait_for_process_environment_until(
    child: &StartupReaperChild,
    needle: &str,
    deadline: StdInstant,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let read = || orphans_macos::read_environment(child.pid()).ok().flatten();
    #[cfg(not(target_os = "macos"))]
    let path = format!("/proc/{}/environ", child.pid());
    #[cfg(not(target_os = "macos"))]
    let read = || std::fs::read(&path).ok();
    loop {
        if read().is_some_and(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|token| token == needle.as_bytes())
        }) {
            return Ok(());
        }
        if StdInstant::now() >= deadline {
            return Err(format!("late process environment never exposed {needle}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(any(test, feature = "test-seam"))]
impl Drop for StartupReaperChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.remove_entry();
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
#[derive(Clone)]
pub struct StartupReaperFixture {
    inner: std::sync::Arc<StartupReaperFixtureInner>,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
struct StartupReaperFixtureInner {
    _directory: tempfile::TempDir,
    proc_root: PathBuf,
    domain: StartupProcessDomain,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
#[derive(Clone, Copy)]
enum StartupReaperFixtureRegistrationFault {
    AfterStatLink,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
struct StartupReaperFixtureSpawnError {
    message: String,
    pid: Option<i32>,
    entry: Option<PathBuf>,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
impl StartupReaperFixture {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().expect("startup reaper fixture directory");
        let proc_root = directory.path().join("proc");
        std::fs::create_dir_all(proc_root.join("self")).expect("fixture proc self");
        let socket = directory.path().join(rsi_common::identity::SOCKET_FILENAME);
        Self {
            inner: std::sync::Arc::new(StartupReaperFixtureInner {
                _directory: directory,
                proc_root,
                domain: StartupProcessDomain::for_socket(&socket),
            }),
        }
    }

    pub fn proc_root(&self) -> &Path {
        &self.inner.proc_root
    }

    fn domain(&self) -> StartupProcessDomain {
        self.inner.domain.clone()
    }

    fn spawn(
        &self,
        session_id: Option<Uuid>,
        invocation_id: Option<Uuid>,
        domain: &StartupProcessDomain,
        namespaced: bool,
    ) -> StartupReaperChild {
        self.spawn_with_options(
            session_id,
            invocation_id,
            domain,
            namespaced,
            StdInstant::now() + Duration::from_secs(2),
            None,
        )
        .unwrap_or_else(|error| panic!("startup fixture child setup failed: {}", error.message))
    }

    pub fn spawn_runtime_session(&self, session_id: Uuid) -> StartupReaperChild {
        self.spawn(
            Some(session_id),
            None,
            &StartupProcessDomain::default_domain(),
            true,
        )
    }

    pub fn spawn_unreadable_runtime_session(&self, session_id: Uuid) -> StartupReaperChild {
        let child = self.spawn_runtime_session(session_id);
        let environ = self
            .proc_root()
            .join(child.pid().to_string())
            .join("environ");
        std::fs::remove_file(&environ).expect("remove fixture environ symlink");
        std::fs::write(&environ, b"unreadable fixture environment")
            .expect("write fixture unreadable environ");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&environ, std::fs::Permissions::from_mode(0o000))
            .expect("make fixture environ unreadable");
        child
    }

    pub fn scoped_runtime_reap_root(
        &self,
        session_id: Uuid,
    ) -> Result<RuntimeReapProcRootGuard, String> {
        register_runtime_reap_proc_root(session_id, std::sync::Arc::clone(&self.inner))
    }

    fn spawn_with_options(
        &self,
        session_id: Option<Uuid>,
        invocation_id: Option<Uuid>,
        domain: &StartupProcessDomain,
        namespaced: bool,
        deadline: StdInstant,
        registration_fault: Option<StartupReaperFixtureRegistrationFault>,
    ) -> Result<StartupReaperChild, StartupReaperFixtureSpawnError> {
        let mut command = std::process::Command::new("sleep");
        command
            .arg("30")
            .env_remove(rsi_common::identity::ENV_SESSION_ID)
            .env_remove(rsi_common::identity::ENV_MODEL_INVOCATION_ID)
            .env_remove(rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE)
            .env_remove(rsi_common::identity::ENV_SOCKET);
        if let Some(session_id) = session_id {
            command.env(rsi_common::identity::ENV_SESSION_ID, session_id.to_string());
        }
        if let Some(invocation_id) = invocation_id {
            command.env(
                rsi_common::identity::ENV_MODEL_INVOCATION_ID,
                invocation_id.to_string(),
            );
        }
        if namespaced {
            command.env(
                rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
                OsString::from_vec(domain.namespace.clone()),
            );
        }
        command.env(
            rsi_common::identity::ENV_SOCKET,
            OsString::from_vec(domain.legacy_socket.clone()),
        );
        let mut child = StartupReaperChild::unregistered(command.spawn().map_err(|error| {
            StartupReaperFixtureSpawnError {
                message: format!("spawn startup fixture child: {error}"),
                pid: None,
                entry: None,
            }
        })?);
        wait_for_exact_process_environment_until(
            &child,
            session_id,
            invocation_id,
            domain,
            namespaced,
            deadline,
        )
        .map_err(|message| StartupReaperFixtureSpawnError {
            message,
            pid: Some(child.pid()),
            entry: None,
        })?;
        let pid = child.pid();
        let entry = self.inner.proc_root.join(pid.to_string());
        child.register_proc_entry(entry.clone());
        std::fs::create_dir(&entry).map_err(|error| StartupReaperFixtureSpawnError {
            message: format!("create fixture process entry: {error}"),
            pid: Some(pid),
            entry: Some(entry.clone()),
        })?;
        std::os::unix::fs::symlink(
            Path::new("/proc").join(pid.to_string()).join("stat"),
            entry.join("stat"),
        )
        .map_err(|error| StartupReaperFixtureSpawnError {
            message: format!("link live fixture stat: {error}"),
            pid: Some(pid),
            entry: Some(entry.clone()),
        })?;
        if matches!(
            registration_fault,
            Some(StartupReaperFixtureRegistrationFault::AfterStatLink)
        ) {
            return Err(StartupReaperFixtureSpawnError {
                message: "injected fixture registration failure after stat link".into(),
                pid: Some(pid),
                entry: Some(entry.clone()),
            });
        }
        std::os::unix::fs::symlink(
            Path::new("/proc").join(pid.to_string()).join("environ"),
            entry.join("environ"),
        )
        .map_err(|error| StartupReaperFixtureSpawnError {
            message: format!("link live fixture environ: {error}"),
            pid: Some(pid),
            entry: Some(entry),
        })?;
        Ok(child)
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn wait_for_exact_process_environment_until(
    child: &StartupReaperChild,
    session_id: Option<Uuid>,
    invocation_id: Option<Uuid>,
    domain: &StartupProcessDomain,
    namespaced: bool,
    deadline: StdInstant,
) -> Result<(), String> {
    let path = format!("/proc/{}/environ", child.pid());
    loop {
        if StdInstant::now() >= deadline {
            return Err("exact process environment never became ready".into());
        }
        let matches = std::fs::read(&path)
            .ok()
            .and_then(|environment| parse_startup_stamp_observation(&environment).ok())
            .is_some_and(|stamps| {
                let raw_matches = |field: &StartupObservedRawField, expected: Option<&[u8]>| {
                    field.token_count == usize::from(expected.is_some())
                        && field.values.len() == usize::from(expected.is_some())
                        && field.values.first().map(Vec::as_slice) == expected
                };
                let stamp_matches = |field: &StartupObservedStampField, expected: Option<Uuid>| {
                    !field.malformed
                        && field.token_count == usize::from(expected.is_some())
                        && field.canonical_values.as_slice()
                            == expected.as_ref().map(std::slice::from_ref).unwrap_or(&[])
                };
                raw_matches(
                    &stamps.namespace,
                    namespaced.then_some(domain.namespace.as_slice()),
                ) && raw_matches(&stamps.socket, Some(domain.legacy_socket.as_slice()))
                    && stamp_matches(&stamps.session, session_id)
                    && stamp_matches(&stamps.invocation, invocation_id)
            });
        if matches {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeReapProcRootEntryState {
    Pending,
    Leased,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
struct RuntimeReapProcRootEntry {
    token: u64,
    fixture: std::sync::Arc<StartupReaperFixtureInner>,
    state: RuntimeReapProcRootEntryState,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
struct RuntimeReapProcRootRegistry {
    next_token: u64,
    entries: HashMap<Uuid, Vec<RuntimeReapProcRootEntry>>,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
static RUNTIME_REAP_PROC_ROOTS: std::sync::LazyLock<std::sync::Mutex<RuntimeReapProcRootRegistry>> =
    std::sync::LazyLock::new(|| {
        std::sync::Mutex::new(RuntimeReapProcRootRegistry {
            next_token: 0,
            entries: HashMap::new(),
        })
    });

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
pub struct RuntimeReapProcRootGuard {
    session_id: Uuid,
    token: u64,
    fixture: std::sync::Arc<StartupReaperFixtureInner>,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
struct RuntimeReapProcRootLease {
    session_id: Uuid,
    token: u64,
    fixture: std::sync::Arc<StartupReaperFixtureInner>,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn register_runtime_reap_proc_root(
    session_id: Uuid,
    fixture: std::sync::Arc<StartupReaperFixtureInner>,
) -> Result<RuntimeReapProcRootGuard, String> {
    let mut registry = RUNTIME_REAP_PROC_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registry.entries.get(&session_id).is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| !std::sync::Arc::ptr_eq(&entry.fixture, &fixture))
    }) {
        return Err("runtime reap proc-root collision for session".into());
    }
    let token = registry
        .next_token
        .checked_add(1)
        .ok_or_else(|| "runtime reap proc-root token counter exhausted".to_string())?;
    registry.next_token = token;
    registry
        .entries
        .entry(session_id)
        .or_default()
        .push(RuntimeReapProcRootEntry {
            token,
            fixture: std::sync::Arc::clone(&fixture),
            state: RuntimeReapProcRootEntryState::Pending,
        });
    Ok(RuntimeReapProcRootGuard {
        session_id,
        token,
        fixture,
    })
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn take_runtime_reap_proc_root(session_id: Uuid) -> Option<RuntimeReapProcRootLease> {
    let mut registry = RUNTIME_REAP_PROC_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = registry
        .entries
        .get_mut(&session_id)?
        .iter_mut()
        .rev()
        .find(|entry| entry.state == RuntimeReapProcRootEntryState::Pending)?;
    entry.state = RuntimeReapProcRootEntryState::Leased;
    Some(RuntimeReapProcRootLease {
        session_id,
        token: entry.token,
        fixture: std::sync::Arc::clone(&entry.fixture),
    })
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn remove_runtime_reap_proc_root_entry(
    session_id: Uuid,
    token: u64,
    state: RuntimeReapProcRootEntryState,
) {
    let mut registry = RUNTIME_REAP_PROC_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entries) = registry.entries.get_mut(&session_id) else {
        return;
    };
    if let Some(index) = entries
        .iter()
        .position(|entry| entry.token == token && entry.state == state)
    {
        entries.remove(index);
    }
    if entries.is_empty() {
        registry.entries.remove(&session_id);
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
impl RuntimeReapProcRootLease {
    fn proc_root(&self) -> &Path {
        &self.fixture.proc_root
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
impl Drop for RuntimeReapProcRootGuard {
    fn drop(&mut self) {
        let _ = &self.fixture;
        remove_runtime_reap_proc_root_entry(
            self.session_id,
            self.token,
            RuntimeReapProcRootEntryState::Pending,
        );
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
impl Drop for RuntimeReapProcRootLease {
    fn drop(&mut self) {
        remove_runtime_reap_proc_root_entry(
            self.session_id,
            self.token,
            RuntimeReapProcRootEntryState::Leased,
        );
    }
}

#[cfg(any(test, feature = "test-seam", target_os = "linux", target_os = "macos"))]
fn run_startup_provider_after_scan_hook(hook: &mut StartupAfterScanHook) -> bool {
    if let Some(hook) = hook.take() {
        hook();
        true
    } else {
        false
    }
}

#[cfg(any(test, feature = "test-seam"))]
fn take_startup_settlement_fault(kind: StartupSettlementFaultKind, candidate_ids: &[Uuid]) -> bool {
    let mut registry = STARTUP_SETTLEMENT_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for candidate_id in candidate_ids {
        let key = (kind, *candidate_id);
        if let Some(tokens) = registry.pending.get_mut(&key)
            && tokens.pop().is_some()
        {
            if tokens.is_empty() {
                registry.pending.remove(&key);
            }
            return true;
        }
    }
    false
}

use crate::startup_process_identity::{StartupExactStamp, StartupProcessOwnership};
#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
use crate::startup_process_identity::{StartupObservedRawField, StartupObservedStampField};
#[cfg(any(test, feature = "test-seam", target_os = "linux"))]
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use crate::startup_process_identity::{StartupOwnershipProof, StartupProcessDomain};
#[cfg(any(test, feature = "test-seam", target_os = "linux", target_os = "macos"))]
use crate::startup_process_identity::{StartupStampObservation, parse_startup_stamp_observation};

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
struct StartupObservedProcess {
    pid: i32,
    start_time: u64,
    stamps: StartupStampObservation,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct StartupProcessInventory {
    processes: Vec<StartupObservedProcess>,
    session_ids: HashSet<Uuid>,
    invocation_ids: HashSet<Uuid>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug)]
struct StartupOrphanIdentity {
    pid: i32,
    start_time: u64,
    stamps: StartupExactStamp,
}

/// Perform bounded, proof-bearing fixed-point `/proc` passes (libproc on macOS,
/// `orphans_macos`; an explicit refusal elsewhere) for the retained settlement
/// cohort. Recovery may perform Git effects only after two
/// consecutive complete empty inventories prove that every exact-stamped
/// same-UID provider is absent, PID-reused, or dead after SIGKILL.
pub fn reap_startup_settlement_orphans_checked(
    candidate_ids: &[Uuid],
) -> crate::error::Result<usize> {
    reap_startup_settlement_orphans_reporting(candidate_ids).map(|reap| reap.reaped)
}

/// [`reap_startup_settlement_orphans_checked`] that also returns the processes
/// the scan could not prove (#149). Only macOS reports any: there the kernel
/// withholds the environment of platform and hardened binaries.
pub fn reap_startup_settlement_orphans_reporting(
    candidate_ids: &[Uuid],
) -> crate::error::Result<SettlementOrphanReap> {
    #[cfg(any(test, feature = "test-seam"))]
    if take_startup_settlement_fault(StartupSettlementFaultKind::Reap, candidate_ids) {
        return Err(crate::error::DaemonError::Process(
            "injected startup settlement orphan reap failure".into(),
        ));
    }
    let ownership = StartupProcessOwnership::for_sessions(candidate_ids.iter().copied().collect());
    #[cfg(target_os = "macos")]
    let reap = orphans_macos::reap_owned_orphans(&ownership, None)?;
    #[cfg(not(target_os = "macos"))]
    let reap = SettlementOrphanReap {
        reaped: reap_startup_owned_orphans_checked(&ownership)?,
        unproven: Vec::new(),
    };
    #[cfg(any(test, feature = "test-seam"))]
    let reap = match take_injected_unproven_processes(candidate_ids) {
        Some(unproven) => SettlementOrphanReap { unproven, ..reap },
        None => reap,
    };
    Ok(reap)
}

/// Process-first startup ownership repair. Every bounded fixed-point pass
/// inventories process-carried identity before accepting this daemon's exact
/// socket/database namespace. Namespace-less legacy tuples are authorized by
/// one deadline-bounded Store snapshot and additionally require the exact
/// legacy socket. This catches late provider/tool children without allowing a
/// copied database's overlapping UUIDs to cross daemon domains. The complete
/// observed tuple is pinned for the final start-time + pidfd reproof.
#[doc(hidden)]
pub fn reap_startup_process_ownership_checked(
    store: &crate::store::Store,
) -> crate::error::Result<usize> {
    #[cfg(not(target_os = "linux"))]
    let reap = (|| {
        #[cfg(target_os = "macos")]
        if crate::process_recovery::previous_os_boot_is_gone(
            store,
            rsid_core::os_boot::macos_boot_session_uuid(),
        )? {
            return Ok(0);
        }
        if !crate::process_recovery::needs_cohort_proof(store, None)? {
            return Ok(0); // No old-custody recovery is being admitted at startup.
        }
        reap_recovery_cohort_checked(
            StartupProcessOwnership {
                namespaced_session_ids: None,
                ..StartupProcessOwnership::for_sessions(HashSet::new())
            },
            crate::process_recovery::cohort_scope(store, None)?,
            Some(store),
        )
    })();
    #[cfg(target_os = "linux")]
    let reap = reap_startup_process_ownership_inner(store);
    reap.map_err(|error| match error {
        error @ crate::error::DaemonError::StartupProviderInventory(_) => error,
        error => crate::error::DaemonError::StartupProviderInventory(error.to_string()),
    })
}

/// The cohort a store-less proof can describe: the recorded provider turns
/// of `session_id`, by pid and kernel start time (anchors) and creation time. Without the store the
/// session roots are unknown, so only a recorded launch links an unreadable
/// process to the cohort.
#[cfg(not(target_os = "linux"))]
fn scope_from_turns(
    session_id: Uuid,
    turns: &[crate::store::provider_turn_custody::ProviderTurnCustody],
) -> rsid_core::cohort_recovery::CohortScope {
    let own = turns.iter().filter(|turn| turn.session_id == session_id);
    rsid_core::cohort_recovery::CohortScope {
        earliest_launch_micros: own
            .clone()
            .map(|turn| u64::try_from(turn.created_at.timestamp_micros()).ok())
            .collect::<Option<Vec<_>>>()
            .and_then(|micros| micros.into_iter().min()),
        anchors: own
            .filter_map(|turn| {
                rsid_core::cohort_recovery::Anchor::from_custody(
                    i64::from(turn.pid),
                    turn.start_time,
                )
            })
            .collect(),
        roots: Vec::new(),
    }
}

#[cfg(not(target_os = "linux"))]
fn reap_recovery_cohort_checked(
    ownership: StartupProcessOwnership,
    scope: rsid_core::cohort_recovery::CohortScope,
    store: Option<&crate::store::Store>,
) -> crate::error::Result<usize> {
    #[cfg(target_os = "macos")]
    return orphans_macos::prove_recovery_absent(ownership, &scope, store);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ownership, scope, store);
        Err(crate::error::DaemonError::Process(
            "provider_cohort_recovery_held: process inventory unsupported on this platform".into(),
        ))
    }
}

#[cfg(target_os = "linux")]
fn reap_startup_process_ownership_inner(
    store: &crate::store::Store,
) -> crate::error::Result<usize> {
    reap_startup_process_ownership_for_domain_at(
        store,
        StartupProcessDomain::default_domain(),
        Path::new("/proc"),
        None,
    )
}

#[cfg(target_os = "linux")]
fn reap_startup_process_ownership_for_domain_at(
    store: &crate::store::Store,
    domain: StartupProcessDomain,
    proc_root: &Path,
    mut after_scan_hook: StartupAfterScanHook,
) -> crate::error::Result<usize> {
    let self_pid = std::process::id() as i32;
    let self_uid = std::fs::metadata(proc_root.join("self"))
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "startup provider inventory self identity failed: {error}"
            ))
        })?
        .uid();
    let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
    let mut reaped = 0_usize;
    let mut consecutive_empty_passes = 0_u8;
    for _ in 0..STARTUP_ORPHAN_FIXED_POINT_MAX_PASSES {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        let inventory = scan_startup_process_inventory(proc_root, self_pid, self_uid, deadline)?;
        let mut observed_session_ids = inventory.session_ids.into_iter().collect::<Vec<_>>();
        let mut observed_invocation_ids = inventory.invocation_ids.into_iter().collect::<Vec<_>>();
        observed_session_ids.sort_unstable();
        observed_invocation_ids.sort_unstable();
        let (session_ids, invocation_ids) = store.authorize_startup_process_ids(
            &observed_session_ids,
            &observed_invocation_ids,
            deadline,
        )?;
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider ownership lookup exceeded its deadline".into(),
            ));
        }
        let ownership = StartupProcessOwnership {
            domain: domain.clone(),
            detached_turns: store.list_active_provider_turn_custody()?,
            namespaced_session_ids: None,
            session_ids,
            invocation_ids,
        };
        let mut observed = Vec::new();
        for process in inventory.processes {
            if let Some(stamps) = process
                .stamps
                .authorized_exact_stamp(process.pid, &ownership)?
            {
                if detached_stamp_is_protected(&stamps, &ownership, proc_root)? {
                    continue;
                }
                observed.push(StartupOrphanIdentity {
                    pid: process.pid,
                    start_time: process.start_time,
                    stamps,
                });
            }
        }

        #[cfg(any(test, feature = "test-seam"))]
        {
            let mut guard = STARTUP_PROVIDER_REAP_FAILURE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some_and(|session_id| ownership.session_ids.contains(&session_id)) {
                *guard = None;
                return Err(crate::error::DaemonError::Process(
                    "injected startup provider orphan inventory failure".into(),
                ));
            }
        }

        let test_inventory_changed = run_startup_provider_after_scan_hook(&mut after_scan_hook);
        if observed.is_empty() {
            consecutive_empty_passes = if test_inventory_changed {
                0
            } else {
                consecutive_empty_passes.saturating_add(1)
            };
            if consecutive_empty_passes >= 2 {
                return Ok(reaped);
            }
            continue;
        }
        consecutive_empty_passes = 0;
        reaped = reaped
            .checked_add(kill_startup_provider_orphans(
                proc_root, observed, &ownership, deadline,
            )?)
            .ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "startup provider orphan reap count overflowed".into(),
                )
            })?;
    }
    Err(crate::error::DaemonError::Process(
        "startup provider inventory did not reach a fixed point".into(),
    ))
}

#[cfg(target_os = "linux")]
fn detached_stamp_is_protected(
    stamps: &StartupExactStamp,
    ownership: &StartupProcessOwnership,
    proc_root: &Path,
) -> crate::error::Result<bool> {
    // Protect the exact invocation cohort (shim, provider and tools), never
    // other incarnations sharing only the Session UUID or a legacy stamp.
    if stamps.proof != StartupOwnershipProof::Namespaced {
        return Ok(false);
    }
    for turn in &ownership.detached_turns {
        if stamps.session_id == Some(turn.session_id)
            && stamps.invocation_id == Some(turn.invocation_id)
            && turn.is_adoptable_at(proc_root, &ownership.domain.namespace)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
fn reap_startup_owned_orphans_checked(
    ownership: &StartupProcessOwnership,
) -> crate::error::Result<usize> {
    reap_startup_owned_orphans_at(ownership, Path::new("/proc"), None)
}

fn reap_startup_owned_orphans_at(
    ownership: &StartupProcessOwnership,
    proc_root: &Path,
    after_scan_hook: StartupAfterScanHook,
) -> crate::error::Result<usize> {
    // macOS reads the same exact stamps through libproc (#106, hub #3092).
    #[cfg(target_os = "macos")]
    {
        let _ = proc_root;
        return orphans_macos::reap_owned_orphans(ownership, after_scan_hook)
            .map(|reap| reap.reaped);
    }
    // No process inventory: refuse, so settlement keeps its durable fences.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (ownership, proc_root, after_scan_hook);
        return Err(crate::error::DaemonError::Process(
            "startup provider orphan inventory is unsupported on this platform".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let mut after_scan_hook = after_scan_hook;
        if ownership.session_ids.len() > crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
            || ownership.invocation_ids.len() > crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
        {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider candidate bound exceeded ({})",
                crate::store::STARTUP_PROVIDER_CANDIDATE_MAX
            )));
        }
        if ownership.is_empty() {
            return Ok(0);
        }

        let self_pid = std::process::id() as i32;
        let self_uid = std::fs::metadata(proc_root.join("self"))
            .map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "startup provider inventory self identity failed: {error}"
                ))
            })?
            .uid();
        let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
        let mut reaped = 0_usize;
        let mut consecutive_empty_passes = 0_u8;
        for _ in 0..STARTUP_ORPHAN_FIXED_POINT_MAX_PASSES {
            if StdInstant::now() >= deadline {
                return Err(crate::error::DaemonError::Process(
                    "startup provider inventory exceeded its deadline".into(),
                ));
            }
            let inventory =
                scan_startup_process_inventory(proc_root, self_pid, self_uid, deadline)?;
            let mut observed = Vec::new();
            for process in inventory.processes {
                if let Some(stamps) = process
                    .stamps
                    .authorized_exact_stamp(process.pid, ownership)?
                {
                    if detached_stamp_is_protected(&stamps, ownership, proc_root)? {
                        continue;
                    }
                    observed.push(StartupOrphanIdentity {
                        pid: process.pid,
                        start_time: process.start_time,
                        stamps,
                    });
                }
            }
            let test_inventory_changed = run_startup_provider_after_scan_hook(&mut after_scan_hook);
            if observed.is_empty() {
                consecutive_empty_passes = if test_inventory_changed {
                    0
                } else {
                    consecutive_empty_passes.saturating_add(1)
                };
                if consecutive_empty_passes >= 2 {
                    return Ok(reaped);
                }
                continue;
            }
            consecutive_empty_passes = 0;
            reaped = reaped
                .checked_add(kill_startup_provider_orphans(
                    proc_root, observed, ownership, deadline,
                )?)
                .ok_or_else(|| {
                    crate::error::DaemonError::Process(
                        "startup provider orphan reap count overflowed".into(),
                    )
                })?;
        }
        Err(crate::error::DaemonError::Process(
            "startup provider inventory did not reach a fixed point".into(),
        ))
    }
}

/// Prove that the same bounded process inventory needed by the destructive
/// reaper is readable without sending a signal.  Fresh settlement uses this
/// before durable intent so an unknowable same-UID process produces zero
/// database, Git, or process effects.  The process set is re-read and killed
/// only after the journal exists, closing scan drift without an unjournaled
/// process effect.
pub fn prove_startup_settlement_orphan_scan_readable(
    candidate_ids: &[Uuid],
) -> crate::error::Result<()> {
    #[cfg(any(test, feature = "test-seam"))]
    if take_startup_settlement_fault(StartupSettlementFaultKind::ScanProof, candidate_ids) {
        return Err(crate::error::DaemonError::Process(
            "injected startup settlement orphan scan proof failure".into(),
        ));
    }
    if candidate_ids.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        return orphans_macos::prove_scan_readable(&StartupProcessOwnership::for_sessions(
            candidate_ids.iter().copied().collect(),
        ));
    }
    // No process inventory: refuse before durable intent (zero effects).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = candidate_ids;
        return Err(crate::error::DaemonError::Process(
            "startup provider orphan inventory is unsupported on this platform".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let ownership =
            StartupProcessOwnership::for_sessions(candidate_ids.iter().copied().collect());
        let proc_root = Path::new("/proc");
        let self_pid = std::process::id() as i32;
        let self_uid = std::fs::metadata(proc_root.join("self"))
            .map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "startup settlement self identity failed: {error}"
                ))
            })?
            .uid();
        let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
        let inventory = scan_startup_process_inventory(proc_root, self_pid, self_uid, deadline)?;
        for process in inventory.processes {
            process
                .stamps
                .authorized_exact_stamp(process.pid, &ownership)?;
        }
        Ok(())
    }
}

/// Read the same bounded provider inventory as startup settlement, but require
/// that no exact-stamped provider for the selected terminal Sessions exists.
/// Ordinary archive cleanup never kills a process to manufacture eligibility.
pub fn prove_archive_cleanup_has_no_provider_processes(
    candidate_ids: &[Uuid],
) -> crate::error::Result<()> {
    if !find_archive_cleanup_live_provider_sessions(candidate_ids)?.is_empty() {
        return Err(crate::error::DaemonError::Process(
            "archive cleanup provider process is still live".into(),
        ));
    }
    Ok(())
}

/// #9149: one provider-process inventory for all purge candidates in a wave, returning only live session ids.
pub fn find_archive_cleanup_live_provider_sessions(
    candidate_ids: &[Uuid],
) -> crate::error::Result<HashSet<Uuid>> {
    if candidate_ids.is_empty() {
        return Ok(HashSet::new());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = candidate_ids;
        Ok(HashSet::new())
    }
    #[cfg(target_os = "linux")]
    {
        let ownership =
            StartupProcessOwnership::for_sessions(candidate_ids.iter().copied().collect());
        #[cfg(any(test, feature = "test-seam"))]
        let test_proc = archive_cleanup_test_proc_for_session(candidate_ids);
        #[cfg(any(test, feature = "test-seam"))]
        let test_context = if test_proc.is_none() {
            current_quarantine_holder_test_proc_context()
        } else {
            None
        };
        #[cfg(any(test, feature = "test-seam"))]
        let proc_root = test_proc
            .as_deref()
            .or_else(|| {
                test_context
                    .as_ref()
                    .map(|context| context.proc_root.as_path())
            })
            .unwrap_or_else(|| Path::new("/proc"));
        #[cfg(not(any(test, feature = "test-seam")))]
        let proc_root = Path::new("/proc");
        let current_pid = std::process::id() as i32;
        #[cfg(any(test, feature = "test-seam"))]
        let self_uid = if let Some(context) = test_context.as_ref() {
            context.uid
        } else {
            std::fs::metadata(proc_root.join("self"))
                .map_err(|error| {
                    crate::error::DaemonError::Process(format!(
                        "archive cleanup process inventory identity failed: {error}"
                    ))
                })?
                .uid()
        };
        #[cfg(not(any(test, feature = "test-seam")))]
        let self_uid = std::fs::metadata(proc_root.join("self"))
            .map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "archive cleanup process inventory identity failed: {error}"
                ))
            })?
            .uid();
        let deadline = StdInstant::now() + STARTUP_ORPHAN_TOTAL_DEADLINE;
        let inventory = scan_startup_process_inventory(proc_root, current_pid, self_uid, deadline)?;
        let mut live = HashSet::new();
        for process in inventory.processes {
            if let Some(stamps) = process
                .stamps
                .authorized_exact_stamp(process.pid, &ownership)?
                && let Some(session_id) = stamps.session_id
            {
                live.insert(session_id);
            }
        }
        Ok(live)
    }
}

/// Inventory references once for the preliminary proof of a retained cohort.
/// The final post-marker proof remains fresh: this snapshot never authorizes
/// deletion, and is never used by the destructive-step re-proof.
trait QuarantineHolderTarget {
    fn begin_task(&self) {}
    fn finish_task(&self, _live: bool) {}
    fn contains_identity(&self, device: u64, inode: u64) -> bool;
    fn contains_device(&self, device: u64) -> bool;
    fn mount_device_may_hold_tree(&self, major: u64, minor: u64) -> bool;
    fn names_path(&self, path: &Path) -> bool;
    /// #9230: whether any covered tree lives on an anonymous device (`major == 0`).
    fn has_anonymous_device(&self) -> bool;
    /// #9230: whether `path` names a covered tree whose own device is anonymous.
    fn anonymous_device_names_path(&self, path: &Path) -> bool;
    /// #9214: whether any entry of an anonymous-device tree has this inode, whatever device `/proc/<pid>/maps` names.
    fn contains_inode(&self, inode: u64) -> bool;
    /// #9214: decide a `maps` record whose device cannot be compared with `stat` (an anonymous device, major 0) by its inode, excused only when `resolved` gives the same inode on another `st_dev`.
    fn uncomparable_map_record_holds(&self, inode: u64, resolved: Option<(u64, u64)>) -> bool;
    #[cfg(any(test, feature = "test-seam"))]
    fn records_original_root_path(&self, _path: &Path) -> bool {
        false
    }
}

impl QuarantineHolderTarget for QuarantineTreeProof {
    fn contains_identity(&self, device: u64, inode: u64) -> bool {
        self.contains_identity(device, inode)
    }
    fn contains_device(&self, device: u64) -> bool {
        self.contains_device(device)
    }
    fn mount_device_may_hold_tree(&self, major: u64, minor: u64) -> bool {
        self.mount_device_may_hold_tree(major, minor)
    }
    fn names_path(&self, path: &Path) -> bool {
        path.is_absolute() && path.starts_with(self.root())
    }
    fn has_anonymous_device(&self) -> bool {
        proc_map_device_is_anonymous(self.root_identity().device())
    }
    fn anonymous_device_names_path(&self, path: &Path) -> bool {
        self.has_anonymous_device() && self.names_path(path)
    }
    fn contains_inode(&self, inode: u64) -> bool {
        // #9149: a walk rejects every cross-device entry, so each tree identity shares the root's device.
        self.has_anonymous_device() && self.contains_identity(self.root_identity().device(), inode)
    }
    fn uncomparable_map_record_holds(&self, inode: u64, resolved: Option<(u64, u64)>) -> bool {
        self.has_anonymous_device()
            && !resolved.is_some_and(|(device, resolved_inode)| {
                resolved_inode == inode && device != self.root_identity().device()
            })
    }
}

struct QuarantineHolderReferences<'a> {
    trees: &'a [QuarantineTreeProof],
    original_roots: &'a [std::path::PathBuf],
    all_devices: HashSet<u64>,
    anonymous_devices: HashSet<u64>,
    all_identities: HashSet<(u64, u64)>,
    identities: std::cell::RefCell<HashSet<(u64, u64)>>,
    paths: std::cell::RefCell<HashSet<std::path::PathBuf>>,
    pending_identities: std::cell::RefCell<HashSet<(u64, u64)>>,
    pending_paths: std::cell::RefCell<HashSet<std::path::PathBuf>>,
}

impl QuarantineHolderTarget for QuarantineHolderReferences<'_> {
    fn begin_task(&self) {
        self.pending_identities.borrow_mut().clear();
        self.pending_paths.borrow_mut().clear();
    }
    fn finish_task(&self, live: bool) {
        if live {
            self.identities
                .borrow_mut()
                .extend(self.pending_identities.borrow_mut().drain());
            self.paths
                .borrow_mut()
                .extend(self.pending_paths.borrow_mut().drain());
        }
    }
    fn contains_identity(&self, device: u64, inode: u64) -> bool {
        // #9149: O(1) lookup against the merged tree identities so 32 roots cost no more than one.
        if self.all_devices.contains(&device) && self.all_identities.contains(&(device, inode)) {
            self.pending_identities.borrow_mut().insert((device, inode));
        }
        false
    }
    fn contains_device(&self, device: u64) -> bool {
        self.all_devices.contains(&device)
    }
    fn mount_device_may_hold_tree(&self, major: u64, minor: u64) -> bool {
        self.trees
            .iter()
            .any(|tree| tree.mount_device_may_hold_tree(major, minor))
    }
    fn has_anonymous_device(&self) -> bool {
        !self.anonymous_devices.is_empty()
    }
    fn anonymous_device_names_path(&self, path: &Path) -> bool {
        if !self.anonymous_devices.is_empty()
            && path.is_absolute()
            && self.trees.iter().enumerate().any(|(index, tree)| {
                self.anonymous_devices
                    .contains(&tree.root_identity().device())
                    && (tree.names_path(path)
                        || self
                            .original_roots
                            .get(index)
                            .is_some_and(|root| path.starts_with(root)))
            })
        {
            self.pending_paths.borrow_mut().insert(path.to_path_buf());
        }
        false
    }
    fn contains_inode(&self, inode: u64) -> bool {
        self.anonymous_devices
            .iter()
            .any(|device| self.all_identities.contains(&(*device, inode)))
    }
    fn uncomparable_map_record_holds(&self, inode: u64, resolved: Option<(u64, u64)>) -> bool {
        let mut pending = self.pending_identities.borrow_mut();
        if let Some((device, resolved_inode)) = resolved
            && resolved_inode == inode
        {
            if self.anonymous_devices.contains(&device)
                && self.all_identities.contains(&(device, inode))
            {
                pending.insert((device, inode));
            }
            return false;
        }
        for device in &self.anonymous_devices {
            if self.all_identities.contains(&(*device, inode)) {
                pending.insert((*device, inode));
            }
        }
        false
    }
    fn names_path(&self, path: &Path) -> bool {
        if path.is_absolute()
            && (self.trees.iter().any(|tree| tree.names_path(path))
                || self
                    .original_roots
                    .iter()
                    .any(|root| path.starts_with(root)))
        {
            self.pending_paths.borrow_mut().insert(path.to_path_buf());
        }
        false
    }
    #[cfg(any(test, feature = "test-seam"))]
    fn records_original_root_path(&self, path: &Path) -> bool {
        if path.is_absolute()
            && self
                .original_roots
                .iter()
                .any(|root| path.starts_with(root))
        {
            self.pending_paths.borrow_mut().insert(path.to_path_buf());
            true
        } else {
            false
        }
    }
}

/// Where the shared holder inventory reads processes: a `/proc` tree (Linux, or
/// the synthetic one a test installs) or, on macOS, libproc.
#[cfg(any(target_os = "linux", target_os = "macos"))]
enum SharedQuarantineHolderSource {
    #[cfg_attr(
        all(target_os = "macos", not(any(test, feature = "test-seam"))),
        allow(dead_code)
    )]
    Proc { root: std::path::PathBuf, uid: u32 },
    #[cfg(target_os = "macos")]
    Native { uid: u32 },
}

/// The source of the single-tree proof (`prove_quarantine_holders_within`),
/// chosen once for the whole shared pass: a test's synthetic `/proc` first,
/// then the host's own inventory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shared_quarantine_holder_source(
    trees: &[QuarantineTreeProof],
) -> crate::error::Result<SharedQuarantineHolderSource> {
    let _ = trees;
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(context) = current_quarantine_holder_test_proc_context() {
        return Ok(SharedQuarantineHolderSource::Proc {
            root: context.proc_root,
            uid: context.uid,
        });
    }
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(context) = trees
        .first()
        .and_then(|tree| registered_holder_test_proc_for_tree(tree.root()))
    {
        return Ok(SharedQuarantineHolderSource::Proc {
            root: context.proc_root,
            uid: context.uid,
        });
    }
    #[cfg(target_os = "macos")]
    {
        Ok(SharedQuarantineHolderSource::Native {
            uid: nix::unistd::getuid().as_raw(),
        })
    }
    #[cfg(target_os = "linux")]
    {
        let root = std::path::PathBuf::from("/proc");
        let uid = std::fs::metadata(root.join("self"))
            .map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "quarantine holder self identity failed: {error}"
                ))
            })?
            .uid();
        Ok(SharedQuarantineHolderSource::Proc { root, uid })
    }
}

pub struct SharedQuarantineHolderInventory {
    trees: Vec<QuarantineTreeProof>,
    original_roots: Vec<std::path::PathBuf>,
    drifted_roots: HashSet<(u64, u64)>,
    identities: HashSet<(u64, u64)>,
    paths: HashSet<std::path::PathBuf>,
    exemptions: TrustedPlatformExemptionCounts,
    failure: Option<String>,
    deferred: bool,
}

impl SharedQuarantineHolderInventory {
    pub fn capture(trees: Vec<QuarantineTreeProof>) -> Self {
        Self::capture_with_options(trees, Vec::new(), None)
    }

    /// #9149: run one shared holder inventory for a purge batch on a supervised helper thread so a hung syscall never stalls the pass.
    pub fn capture_supervised(
        repositories: Vec<std::path::PathBuf>,
        trees: Vec<QuarantineTreeProof>,
        original_roots: Vec<std::path::PathBuf>,
        budget: Duration,
    ) -> Self {
        if trees.is_empty() {
            return Self::capture_with_options(trees, original_roots, Some(budget));
        }
        let mut unique_repositories = repositories;
        unique_repositories.sort();
        unique_repositories.dedup();
        let mut slots = Vec::with_capacity(unique_repositories.len());
        for repository in &unique_repositories {
            match LockedReproofSlot::claim(repository) {
                Ok(slot) => slots.push(slot),
                Err(error) => {
                    return Self::failed(trees, original_roots, error.to_string(), false);
                }
            }
        }
        #[cfg(any(test, feature = "test-seam"))]
        let test_context = current_quarantine_holder_test_proc_context();
        #[cfg(any(test, feature = "test-seam"))]
        let hook_roots = if original_roots.is_empty() {
            trees
                .iter()
                .map(|tree| tree.root().to_path_buf())
                .collect::<Vec<_>>()
        } else {
            original_roots.clone()
        };
        let trees_for_thread = trees.clone();
        let original_roots_for_thread = original_roots.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("quarantine-holder-reproof".into())
            .spawn(move || {
                #[cfg(any(test, feature = "test-seam"))]
                for root in &hook_roots {
                    locked_reproof_test_hook::run(root);
                }
                let run = || {
                    Self::capture_with_options(
                        trees_for_thread,
                        original_roots_for_thread,
                        Some(budget),
                    )
                };
                #[cfg(any(test, feature = "test-seam"))]
                let inventory = match test_context {
                    Some(ctx) => with_quarantine_holder_test_proc(&ctx.proc_root, ctx.uid, run),
                    None => run(),
                };
                #[cfg(not(any(test, feature = "test-seam")))]
                let inventory = run();
                // #9318: release repository slots before waking the caller so back-to-back scans never race the finished helper.
                drop(slots);
                let _ = sender.send(inventory);
            });
        if let Err(error) = spawned {
            return Self::failed(
                trees,
                original_roots,
                format!("quarantine holder re-proof helper could not start: {error}"),
                false,
            );
        }
        receiver.recv_timeout(budget).unwrap_or_else(|_| {
            Self::failed(
                trees,
                original_roots,
                "quarantine holder re-proof exceeded its wall-clock budget".into(),
                false,
            )
        })
    }

    fn failed(
        trees: Vec<QuarantineTreeProof>,
        original_roots: Vec<std::path::PathBuf>,
        failure: String,
        deferred: bool,
    ) -> Self {
        Self {
            trees,
            original_roots,
            drifted_roots: HashSet::new(),
            identities: HashSet::new(),
            paths: HashSet::new(),
            exemptions: TrustedPlatformExemptionCounts::default(),
            failure: Some(failure),
            deferred,
        }
    }

    fn capture_with_options(
        trees: Vec<QuarantineTreeProof>,
        original_roots: Vec<std::path::PathBuf>,
        budget: Option<Duration>,
    ) -> Self {
        let all_devices = trees
            .iter()
            .map(|tree| tree.root_identity().device())
            .collect::<HashSet<_>>();
        let anonymous_devices = all_devices
            .iter()
            .copied()
            .filter(|device| proc_map_device_is_anonymous(*device))
            .collect::<HashSet<_>>();
        let all_identities = trees
            .iter()
            .flat_map(QuarantineTreeProof::identities_iter)
            .collect::<HashSet<_>>();
        let references = QuarantineHolderReferences {
            trees: &trees,
            original_roots: &original_roots,
            all_devices,
            anonymous_devices,
            all_identities,
            identities: Default::default(),
            paths: Default::default(),
            pending_identities: Default::default(),
            pending_paths: Default::default(),
        };
        #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(unused_mut))]
        let mut exemptions = TrustedPlatformExemptionCounts::default();
        let mut drifted_roots = HashSet::new();
        let started = StdInstant::now();
        let result = (|| {
            if trees.is_empty() {
                return Ok(());
            }
            // Every other platform has no process inventory: refuse, so a
            // cohort root is retained rather than removed unproved.
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            return Err(crate::error::DaemonError::Process(
                "quarantine holder inventory is unsupported on this platform".into(),
            ));
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let source = shared_quarantine_holder_source(&trees)?;
                let mut limits = QuarantineHolderScanLimits::for_busy_host();
                if let Some(budget) = budget {
                    limits.total_deadline = limits.total_deadline.min(budget);
                }
                #[cfg(any(test, feature = "test-seam"))]
                let limits = quarantine_holder_slow_scan_test_limits(limits);
                let mut deadline = started + limits.total_deadline;
                retry_transient_holder_inventory(
                    QUARANTINE_HOLDER_INVENTORY_ATTEMPTS,
                    QUARANTINE_HOLDER_INVENTORY_BACKOFF,
                    || {
                        references.identities.borrow_mut().clear();
                        references.paths.borrow_mut().clear();
                        exemptions = TrustedPlatformExemptionCounts::default();
                        drifted_roots.clear();
                        for pass in 0..limits.fixed_point_passes {
                            for tree in &trees {
                                if prove_quarantine_root_identity(tree).is_err() {
                                    let id = tree.root_identity();
                                    drifted_roots.insert((id.device(), id.inode()));
                                }
                            }
                            // The skip count describes the latest pass only
                            // (#2828), as in the single-tree proof.
                            exemptions.begin_pass();
                            match &source {
                                SharedQuarantineHolderSource::Proc { root, uid } => {
                                    scan_quarantine_holders(
                                        root,
                                        *uid,
                                        &references,
                                        deadline,
                                        limits,
                                        &mut exemptions,
                                    )?;
                                }
                                // The libproc inventory of the single-tree
                                // macOS proof (#3091), recording every
                                // live same-uid reference for all roots.
                                #[cfg(target_os = "macos")]
                                SharedQuarantineHolderSource::Native { uid } => {
                                    holders_macos::scan_quarantine_holders(
                                        *uid,
                                        &references,
                                        deadline,
                                        limits,
                                    )?;
                                }
                            }
                            for tree in &trees {
                                if prove_quarantine_root_identity(tree).is_err() {
                                    let id = tree.root_identity();
                                    drifted_roots.insert((id.device(), id.inode()));
                                }
                            }
                            if pass == 0 {
                                deadline = started
                                    + quarantine_holder_measured_budget(started.elapsed(), limits);
                            }
                            std::thread::yield_now();
                        }
                        if StdInstant::now() >= deadline {
                            return Err(crate::error::DaemonError::QuarantineProofDeferred);
                        }
                        Ok::<_, crate::error::DaemonError>(())
                    },
                )
            }
        })();
        if let Err(error) = &result {
            tracing::warn!(error = %error, roots = trees.len(),
                "Shared quarantine holder inventory failed; retaining cohort roots");
        }
        tracing::info!(
            roots = trees.len(),
            duration_ms = started.elapsed().as_millis() as u64,
            complete = result.is_ok(),
            exempted_unreadable_pids = ?exemptions.exempted_unreadable_pids(),
            "Shared quarantine holder inventory completed"
        );
        let identities = references.identities.into_inner();
        let paths = references.paths.into_inner();
        Self {
            trees,
            original_roots,
            drifted_roots,
            identities,
            paths,
            exemptions,
            deferred: matches!(
                &result,
                Err(crate::error::DaemonError::QuarantineProofDeferred)
            ),
            failure: result.err().map(|error| error.to_string()),
        }
    }

    /// #9149: query one covered quarantined root against this pass's shared holder inventory.
    pub fn check(&self, tree: &QuarantineTreeProof) -> crate::error::Result<QuarantineHolderProof> {
        self.preliminary_proof(tree).unwrap_or_else(|| {
            Err(crate::error::DaemonError::Process(
                "quarantine holder inventory did not cover this root".into(),
            ))
        })
    }

    fn preliminary_proof(
        &self,
        tree: &QuarantineTreeProof,
    ) -> Option<crate::error::Result<QuarantineHolderProof>> {
        if self.deferred {
            return Some(Err(crate::error::DaemonError::QuarantineProofDeferred));
        }
        // An incomplete scan may only withhold authority, never grant it.
        if let Some(failure) = &self.failure {
            // Keep timeout/work-bound classification intact (#2093 owns it).
            let failure = if failure.contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE) {
                "quarantine holder inventory is incomplete: shared pass failed (see pass diagnostic)".to_string()
            } else {
                failure.clone()
            };
            return Some(Err(crate::error::DaemonError::Process(failure)));
        }
        let index = self.trees.iter().position(|covered| {
            covered.root_identity() == tree.root_identity()
                && covered.tree_digest() == tree.tree_digest()
        })?;
        let root_id = tree.root_identity();
        if self
            .drifted_roots
            .contains(&(root_id.device(), root_id.inode()))
        {
            return Some(Err(crate::error::DaemonError::Process(
                "quarantine root identity drifted during holder proof".into(),
            )));
        }
        let original_root = self.original_roots.get(index);
        if self
            .identities
            .iter()
            .any(|(device, inode)| tree.contains_identity(*device, *inode))
            || self.paths.iter().any(|path| {
                tree.names_path(path) || original_root.is_some_and(|root| path.starts_with(root))
            })
        {
            return Some(Err(crate::error::DaemonError::Process(
                "same-UID task retains quarantine in the shared holder inventory".into(),
            )));
        }
        Some(prove_quarantine_root_identity(tree).and_then(|()| {
            quarantine_holder_proof(
                tree,
                QuarantineHolderScanLimits::default().fixed_point_passes as u32,
                &self.exemptions,
            )
        }))
    }
}

thread_local! {
    static SHARED_QUARANTINE_HOLDER_INVENTORY: std::cell::RefCell<Option<std::sync::Arc<SharedQuarantineHolderInventory>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn with_shared_quarantine_holder_inventory<T>(
    inventory: std::sync::Arc<SharedQuarantineHolderInventory>,
    work: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<std::sync::Arc<SharedQuarantineHolderInventory>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            SHARED_QUARANTINE_HOLDER_INVENTORY.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _reset =
        Reset(SHARED_QUARANTINE_HOLDER_INVENTORY.with(|slot| slot.replace(Some(inventory))));
    work()
}

pub fn prove_preliminary_quarantine_holders(
    tree: &QuarantineTreeProof,
) -> crate::error::Result<QuarantineHolderProof> {
    if let Some(proof) = SHARED_QUARANTINE_HOLDER_INVENTORY.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|inventory| inventory.preliminary_proof(tree))
    }) {
        return proof;
    }
    prove_quarantine_has_no_untrusted_same_uid_holders(tree)
}

/// Prove, without signaling anything, that no untrusted same-UID task retains
/// a path or inode inside the quarantined worktree. Two complete empty `/proc`
/// passes are required. The exact systemd user-manager and sd-pam classes may
/// carry explicit, recorded permission-only inventory exemptions; every
/// readable inventory is still scanned and any observed holder, malformed or
/// drifting inventory, work bound, or deadline failure retains the quarantine.
/// This proves absence only from the bounded kernel inventories named here,
/// not universal kernel-reference absence. Queued SCM_RIGHTS and in-flight
/// AIO/io_uring references that are not reported through those inventories are
/// accepted limitations of the non-adversarial single-user threat boundary.
pub fn prove_quarantine_has_no_untrusted_same_uid_holders(
    tree: &QuarantineTreeProof,
) -> crate::error::Result<QuarantineHolderProof> {
    prove_quarantine_holders_within(tree, None)
}

/// The final holder re-proof taken under the destructive-step fence (#1141,
/// #1123 F10). The first proof runs outside the repository lock and can be stale
/// by the time the lock is held; this one runs on a supervised helper thread and
/// the caller waits at most `budget` wall-clock for it, so even a `/proc` or
/// path read stalled in the kernel (a hung NFS/FUSE/autofs target) cannot hold
/// the caller's repository lock past the budget. A holder acquired since the
/// first proof, a scan that does not finish inside the budget, or an earlier
/// helper for the same `repository` that is still blocked, is an error and the
/// caller retains the quarantine. The helper only reads: it holds no lock and
/// deletes nothing, and when it times out it is left to finish and be dropped.
pub fn reprove_quarantine_has_no_untrusted_same_uid_holders_within(
    repository: &Path,
    tree: &QuarantineTreeProof,
    budget: Duration,
) -> crate::error::Result<QuarantineHolderProof> {
    let slot = LockedReproofSlot::claim(repository)?;
    let tree = tree.clone();
    #[cfg(any(test, feature = "test-seam"))]
    let test_context = current_quarantine_holder_test_proc_context();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("quarantine-holder-reproof".into())
        .spawn(move || {
            #[cfg(any(test, feature = "test-seam"))]
            locked_reproof_test_hook::run(tree.root());
            #[cfg(any(test, feature = "test-seam"))]
            let result = match test_context {
                Some(context) => {
                    with_quarantine_holder_test_proc(&context.proc_root, context.uid, || {
                        prove_quarantine_holders_within(&tree, Some(budget))
                    })
                }
                None => prove_quarantine_holders_within(&tree, Some(budget)),
            };
            #[cfg(not(any(test, feature = "test-seam")))]
            let result = prove_quarantine_holders_within(&tree, Some(budget));
            // #9318: release the repository slot before waking the caller so back-to-back re-proofs never race the finished helper.
            drop(slot);
            // The caller may have given up already.
            let _ = sender.send(result);
        })
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder re-proof helper could not start: {error}"
            ))
        })?;
    receiver.recv_timeout(budget).unwrap_or_else(|_| {
        Err(crate::error::DaemonError::Process(
            "quarantine holder re-proof exceeded its wall-clock budget".into(),
        ))
    })
}

/// At most one re-proof helper per repository may be outstanding: a helper
/// blocked in a stalled syscall keeps its slot until the syscall returns, so a
/// stalled target can strand one thread per repository, never one per pass.
struct LockedReproofSlot {
    repository: std::path::PathBuf,
}

static LOCKED_REPROOF_SLOTS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

impl LockedReproofSlot {
    fn claim(repository: &Path) -> crate::error::Result<Self> {
        let mut slots = LOCKED_REPROOF_SLOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots.iter().any(|held| held == repository) {
            return Err(crate::error::DaemonError::Process(
                "an earlier quarantine holder re-proof for this repository is still blocked".into(),
            ));
        }
        slots.push(repository.to_path_buf());
        Ok(Self {
            repository: repository.to_path_buf(),
        })
    }
}

impl Drop for LockedReproofSlot {
    fn drop(&mut self) {
        LOCKED_REPROOF_SLOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|held| *held != self.repository);
    }
}

/// Test seam: parks the supervised helper before it reads anything, keyed by
/// quarantine root, to model a syscall stalled on a hung mount.
#[cfg(any(test, feature = "test-seam"))]
pub mod locked_reproof_test_hook {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    type Hook = Arc<dyn Fn() + Send + Sync>;
    static HOOKS: Mutex<Option<HashMap<PathBuf, Hook>>> = Mutex::new(None);

    pub fn install(root: &Path, hook: impl Fn() + Send + Sync + 'static) {
        HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .insert(root.to_path_buf(), Arc::new(hook));
    }

    pub(super) fn run(root: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|hooks| hooks.get(root).cloned());
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// The holder proof, with the whole run (retries included) bounded by `budget`
/// when one is given.
fn prove_quarantine_holders_within(
    tree: &QuarantineTreeProof,
    budget: Option<Duration>,
) -> crate::error::Result<QuarantineHolderProof> {
    let started = StdInstant::now();
    let limits = || {
        let mut limits = QuarantineHolderScanLimits::for_busy_host();
        limits.total_deadline = limits.total_deadline.min(
            budget
                .unwrap_or(QUARANTINE_HOLDER_TOTAL_DEADLINE)
                .saturating_sub(started.elapsed()),
        );
        limits
    };
    #[cfg(all(
        any(test, feature = "test-seam"),
        any(target_os = "linux", target_os = "macos")
    ))]
    if let Some(context) = registered_holder_test_proc_for_tree(tree.root()) {
        return prove_quarantine_has_no_untrusted_same_uid_holders_at(
            &context.proc_root,
            context.uid,
            tree,
            limits(),
        );
    }
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(context) = current_quarantine_holder_test_proc_context() {
        return prove_quarantine_has_no_untrusted_same_uid_holders_at(
            &context.proc_root,
            context.uid,
            tree,
            limits(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        let self_uid = nix::unistd::getuid().as_raw();
        return retry_transient_holder_inventory(
            QUARANTINE_HOLDER_INVENTORY_ATTEMPTS,
            QUARANTINE_HOLDER_INVENTORY_BACKOFF,
            || prove_quarantine_has_no_untrusted_same_uid_holders_native(self_uid, tree, limits()),
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let proc_root = Path::new("/proc");
        let self_uid = std::fs::metadata(proc_root.join("self"))
            .map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "quarantine holder self identity failed: {error}"
                ))
            })?
            .uid();
        retry_transient_holder_inventory(
            QUARANTINE_HOLDER_INVENTORY_ATTEMPTS,
            QUARANTINE_HOLDER_INVENTORY_BACKOFF,
            || {
                prove_quarantine_has_no_untrusted_same_uid_holders_at(
                    proc_root,
                    self_uid,
                    tree,
                    limits(),
                )
            },
        )
    }
}

/// Run a holder proof again when it failed only because a same-UID task's
/// inventory was unstable while being read (an fd closed or reused between
/// reads, an exiting task, a half-written `fdinfo`). Such churn on a busy host
/// says nothing about the quarantine, and each attempt is a complete
/// fixed-point proof. A retained path or inode (a real holder), a deadline or
/// work-bound failure, and every other error are returned at once and are never
/// retried; only the final attempt's incomplete-inventory error is surfaced.
fn retry_transient_holder_inventory<T>(
    attempts: usize,
    backoff: Duration,
    mut prove: impl FnMut() -> crate::error::Result<T>,
) -> crate::error::Result<T> {
    let mut attempt = 1;
    loop {
        match prove() {
            Err(error)
                if attempt < attempts
                    && error
                        .to_string()
                        .contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE)
                    && !error.to_string().contains("persistent unreadable task") =>
            {
                attempt += 1;
                std::thread::sleep(backoff);
            }
            result => return result,
        }
    }
}

#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct QuarantineHolderTestProcContext {
    proc_root: std::path::PathBuf,
    uid: u32,
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static QUARANTINE_HOLDER_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static QUARANTINE_HOLDER_TASK_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static QUARANTINE_HOLDER_UNREADABLE_RECHECK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static QUARANTINE_HOLDER_DRIFT_RECHECK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static QUARANTINE_HOLDER_EXIT_SETTLE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static QUARANTINE_HOLDER_LEADER_TASK_LIST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
static QUARANTINE_HOLDER_SCANS_BY_PROC_ROOT: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, usize>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(any(test, feature = "test-seam"))]
fn note_quarantine_holder_scan_of(proc_root: &Path) {
    *QUARANTINE_HOLDER_SCANS_BY_PROC_ROOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(proc_root.to_path_buf())
        .or_default() += 1;
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static QUARANTINE_HOLDER_TEST_PROC_CONTEXTS: std::cell::RefCell<Vec<QuarantineHolderTestProcContext>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(any(test, feature = "test-seam"))]
fn current_quarantine_holder_test_proc_context() -> Option<QuarantineHolderTestProcContext> {
    QUARANTINE_HOLDER_TEST_PROC_CONTEXTS.with(|contexts| contexts.borrow().last().cloned())
}

#[cfg(any(test, feature = "test-seam"))]
struct QuarantineHolderTestProcContextGuard {
    depth: usize,
}

#[cfg(any(test, feature = "test-seam"))]
impl Drop for QuarantineHolderTestProcContextGuard {
    fn drop(&mut self) {
        QUARANTINE_HOLDER_TEST_PROC_CONTEXTS.with(|contexts| {
            let mut contexts = contexts.borrow_mut();
            assert_eq!(
                contexts.len(),
                self.depth,
                "test proc contexts dropped out of order"
            );
            contexts.pop();
        });
    }
}

#[cfg(any(test, feature = "test-seam"))]
pub fn with_quarantine_holder_test_proc<T>(
    proc_root: &Path,
    uid: u32,
    body: impl FnOnce() -> T,
) -> T {
    let depth = QUARANTINE_HOLDER_TEST_PROC_CONTEXTS.with(|contexts| {
        let mut contexts = contexts.borrow_mut();
        contexts.push(QuarantineHolderTestProcContext {
            proc_root: proc_root.to_path_buf(),
            uid,
        });
        contexts.len()
    });
    let _guard = QuarantineHolderTestProcContextGuard { depth };
    body()
}

#[cfg(any(test, feature = "test-seam"))]
pub struct SyntheticQuarantineHolderProc {
    temp_dir: tempfile::TempDir,
    uid: u32,
    namespace_root: std::path::PathBuf,
}

#[cfg(any(test, feature = "test-seam"))]
impl SyntheticQuarantineHolderProc {
    pub fn new() -> Self {
        let temp_dir = tempfile::tempdir().expect("synthetic holder proc root");
        let proc_root = temp_dir.path().to_path_buf();
        let (uid, namespace_root) = initialize_fake_holder_proc(&proc_root);
        Self {
            temp_dir,
            uid,
            namespace_root,
        }
    }

    pub fn proc_root(&self) -> &Path {
        self.temp_dir.path()
    }

    pub const fn uid(&self) -> u32 {
        self.uid
    }

    pub fn add_fd_holder(&self, path: &Path) {
        let process = write_fake_holder_process(
            self.proc_root(),
            991,
            &self.namespace_root,
            &self.namespace_root,
        );
        std::os::unix::fs::symlink(path, process.join("fd/3"))
            .expect("synthetic retained quarantine fd");
    }

    /// #9198: a /proc entry that vanished between the listing and its reads.
    pub fn add_vanished_entry(&self) {
        std::fs::create_dir(self.proc_root().join("993")).expect("synthetic vanished entry");
    }

    /// #9198: how many holder scans have read this synthetic /proc.
    pub fn holder_scans(&self) -> usize {
        QUARANTINE_HOLDER_SCANS_BY_PROC_ROOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.proc_root())
            .copied()
            .unwrap_or(0)
    }

    /// A same-UID process whose fd inventory cannot be read (`EACCES`, like a
    /// non-dumpable host process). The proof must refuse it: an unreadable
    /// process is an unknown holder, never a silent pass.
    pub fn add_unreadable_process(&self) {
        use std::os::unix::fs::PermissionsExt;
        let process = write_fake_holder_process(
            self.proc_root(),
            992,
            &self.namespace_root,
            &self.namespace_root,
        );
        std::fs::set_permissions(process.join("fd"), std::fs::Permissions::from_mode(0o000))
            .expect("synthetic unreadable fd inventory");
    }
}

#[cfg(any(test, feature = "test-seam"))]
impl Drop for SyntheticQuarantineHolderProc {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        // Let the temp dir be removed even after `add_unreadable_process`.
        let fd_dir = self.proc_root().join("992/task/992/fd");
        let _ = std::fs::set_permissions(fd_dir, std::fs::Permissions::from_mode(0o755));
    }
}

// The RPC archive fixture exercises the real proof and cleanup path against a
// stable, empty process inventory. Live /proc belongs to the host and can
// change between the intent and quarantine reproof during parallel tests.
#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
#[derive(Clone)]
struct ArchiveCleanupTestProcContext {
    session_id: Uuid,
    sandbox_base: PathBuf,
    startup_proc_root: PathBuf,
    holder_proc_root: PathBuf,
    holder_uid: u32,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
static ARCHIVE_CLEANUP_TEST_PROCS: std::sync::Mutex<Vec<ArchiveCleanupTestProcContext>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
pub struct ArchiveCleanupTestProcGuard {
    session_id: Uuid,
    _startup_proc: tempfile::TempDir,
    _holder_proc: SyntheticQuarantineHolderProc,
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
impl Drop for ArchiveCleanupTestProcGuard {
    fn drop(&mut self) {
        let mut contexts = ARCHIVE_CLEANUP_TEST_PROCS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        contexts.retain(|context| context.session_id != self.session_id);
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
pub fn scoped_archive_cleanup_test_proc(
    session_id: Uuid,
    sandbox_base: &Path,
) -> ArchiveCleanupTestProcGuard {
    let startup_proc = tempfile::tempdir().expect("archive startup proc fixture");
    std::fs::create_dir(startup_proc.path().join("self")).expect("archive proc self identity");
    let holder_proc = SyntheticQuarantineHolderProc::new();
    let context = ArchiveCleanupTestProcContext {
        session_id,
        sandbox_base: sandbox_base.to_path_buf(),
        startup_proc_root: startup_proc.path().to_path_buf(),
        holder_proc_root: holder_proc.proc_root().to_path_buf(),
        holder_uid: holder_proc.uid(),
    };
    let mut contexts = ARCHIVE_CLEANUP_TEST_PROCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        contexts
            .iter()
            .all(|existing| existing.session_id != session_id),
        "archive proc fixture session collision"
    );
    contexts.push(context);
    ArchiveCleanupTestProcGuard {
        session_id,
        _startup_proc: startup_proc,
        _holder_proc: holder_proc,
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn archive_cleanup_test_proc_for_session(candidate_ids: &[Uuid]) -> Option<PathBuf> {
    let [session_id] = candidate_ids else {
        return None;
    };
    ARCHIVE_CLEANUP_TEST_PROCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|context| context.session_id == *session_id)
        .map(|context| context.startup_proc_root.clone())
}

// Settlement fixtures run the real apply/recovery paths on tokio worker and
// blocking threads, where the thread-local holder context is not visible. Live
// `/proc` belongs to the host: one unoptimized pass over a busy host takes
// seconds and the proof needs two inside its 10 s deadline, so the proof
// failed closed (#2090). A fixture registers its synthetic holder inventory
// for every quarantine under its directory, whatever thread proves it. macOS
// needs the same seam (#220): without it the proof reads the host's libproc
// inventory, so a fixture's synthetic holder is invisible to the RPC path.
#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
static FIXTURE_HOLDER_TEST_PROCS: std::sync::Mutex<
    Vec<(PathBuf, QuarantineHolderTestProcContext)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
pub struct FixtureHolderTestProcGuard {
    fixture_root: PathBuf,
}

#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
impl Drop for FixtureHolderTestProcGuard {
    fn drop(&mut self) {
        FIXTURE_HOLDER_TEST_PROCS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(root, _)| *root != self.fixture_root);
    }
}

#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
pub fn register_fixture_holder_test_proc(
    fixture_root: &Path,
    holder: &SyntheticQuarantineHolderProc,
) -> FixtureHolderTestProcGuard {
    let mut contexts = FIXTURE_HOLDER_TEST_PROCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        contexts.iter().all(|(root, _)| root != fixture_root),
        "fixture holder proc collision"
    );
    contexts.push((
        fixture_root.to_path_buf(),
        QuarantineHolderTestProcContext {
            proc_root: holder.proc_root().to_path_buf(),
            uid: holder.uid(),
        },
    ));
    FixtureHolderTestProcGuard {
        fixture_root: fixture_root.to_path_buf(),
    }
}

/// The synthetic holder inventory a settlement fixture registered for `root`.
#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
fn fixture_holder_test_proc_for_tree(root: &Path) -> Option<QuarantineHolderTestProcContext> {
    FIXTURE_HOLDER_TEST_PROCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(fixture_root, _)| root.starts_with(fixture_root))
        .map(|(_, context)| context.clone())
}

/// The synthetic holder inventory a test registered for `root`: a settlement
/// fixture's (Linux and macOS) or, on Linux, an RPC archive fixture's.
#[cfg(all(
    any(test, feature = "test-seam"),
    any(target_os = "linux", target_os = "macos")
))]
fn registered_holder_test_proc_for_tree(root: &Path) -> Option<QuarantineHolderTestProcContext> {
    #[cfg(target_os = "linux")]
    {
        archive_cleanup_test_proc_for_tree(root)
    }
    #[cfg(target_os = "macos")]
    {
        fixture_holder_test_proc_for_tree(root)
    }
}

#[cfg(all(any(test, feature = "test-seam"), target_os = "linux"))]
fn archive_cleanup_test_proc_for_tree(root: &Path) -> Option<QuarantineHolderTestProcContext> {
    if let Some(context) = fixture_holder_test_proc_for_tree(root) {
        return Some(context);
    }
    ARCHIVE_CLEANUP_TEST_PROCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|context| root.starts_with(&context.sandbox_base))
        .map(|context| QuarantineHolderTestProcContext {
            proc_root: context.holder_proc_root.clone(),
            uid: context.holder_uid,
        })
}

fn prove_quarantine_has_no_untrusted_same_uid_holders_at(
    proc_root: &Path,
    self_uid: u32,
    tree: &QuarantineTreeProof,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<QuarantineHolderProof> {
    prove_quarantine_holders_with(tree, limits, |tree, deadline, exemptions| {
        scan_quarantine_holders(proc_root, self_uid, tree, deadline, limits, exemptions)
    })
}

/// The macOS proof: the same fixed-point passes over the libproc inventory.
#[cfg(target_os = "macos")]
fn prove_quarantine_has_no_untrusted_same_uid_holders_native(
    self_uid: u32,
    tree: &QuarantineTreeProof,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<QuarantineHolderProof> {
    prove_quarantine_holders_with(tree, limits, |tree, deadline, _exemptions| {
        holders_macos::scan_quarantine_holders(self_uid, tree, deadline, limits)
    })
}

/// The fixed-point loop shared by every inventory: `scan` is one complete pass.
fn prove_quarantine_holders_with(
    tree: &QuarantineTreeProof,
    limits: QuarantineHolderScanLimits,
    mut scan: impl FnMut(
        &QuarantineTreeProof,
        StdInstant,
        &mut TrustedPlatformExemptionCounts,
    ) -> crate::error::Result<()>,
) -> crate::error::Result<QuarantineHolderProof> {
    if limits.fixed_point_passes < 2 {
        return Err(crate::error::DaemonError::Process(
            "quarantine holder proof requires at least two fixed-point passes".into(),
        ));
    }
    let started = StdInstant::now();
    #[cfg(any(test, feature = "test-seam"))]
    let limits = quarantine_holder_slow_scan_test_limits(limits);
    let mut deadline = started + limits.total_deadline;
    let mut trusted_platform_exemptions = TrustedPlatformExemptionCounts::default();
    for pass in 0..limits.fixed_point_passes {
        trusted_platform_exemptions.begin_pass();
        prove_quarantine_root_identity(tree)?;
        scan(tree, deadline, &mut trusted_platform_exemptions)?;
        prove_quarantine_root_identity(tree)?;
        if pass == 0 {
            deadline = started + quarantine_holder_measured_budget(started.elapsed(), limits);
        }
        #[cfg(any(test, feature = "test-seam"))]
        if pass == 0 {
            QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().take() {
                    hook();
                }
            });
        }
        if pass + 1 < limits.fixed_point_passes {
            std::thread::yield_now();
        }
    }
    if StdInstant::now() >= deadline {
        return Err(crate::error::DaemonError::QuarantineProofDeferred);
    }
    prove_quarantine_root_identity(tree)?;
    let fixed_point_passes = u32::try_from(limits.fixed_point_passes).map_err(|_| {
        crate::error::DaemonError::Process(
            "quarantine holder fixed-point pass count exceeds u32".into(),
        )
    })?;
    let proof = quarantine_holder_proof(tree, fixed_point_passes, &trusted_platform_exemptions)?;
    if !proof.exempted_unreadable_pids.is_empty() {
        tracing::info!(root = %tree.root().display(), exempted_unreadable_pids = ?proof.exempted_unreadable_pids,
            "Quarantine holder proof exempted unreadable setuid FUSE mount helpers (#4551)");
    }
    Ok(proof)
}

fn quarantine_holder_proof(
    tree: &QuarantineTreeProof,
    fixed_point_passes: u32,
    trusted_platform_exemptions: &TrustedPlatformExemptionCounts,
) -> crate::error::Result<QuarantineHolderProof> {
    let trusted_platform_exemption_total = trusted_platform_exemptions.total()?;
    let trusted_platform_exemptions_digest = trusted_platform_exemptions.digest(fixed_point_passes);
    let root = tree.root_identity();
    let mut digest = Sha256::new();
    digest.update(b"rsi-quarantine-holder-proof-v3\0");
    let mut legacy_digest = Sha256::new();
    legacy_digest.update(b"rsi-quarantine-holder-proof-v2\0");
    legacy_digest.update(root.device().to_be_bytes());
    for hasher in [&mut digest, &mut legacy_digest] {
        hasher.update(root.inode().to_be_bytes());
        hasher.update(fixed_point_passes.to_be_bytes());
        hasher.update(trusted_platform_exemption_total.to_be_bytes());
        hasher.update(trusted_platform_exemptions_digest);
    }
    Ok(QuarantineHolderProof {
        fixed_point_passes,
        trusted_platform_exemptions: trusted_platform_exemption_total,
        trusted_platform_exemptions_digest: format!(
            "sha256:{}",
            hex::encode(trusted_platform_exemptions_digest)
        ),
        foreign_credential_skips: trusted_platform_exemptions.foreign_credential_skips,
        exempted_unreadable_pids: trusted_platform_exemptions.exempted_unreadable_pids(),
        evidence_digest: format!("sha256:{}", hex::encode(digest.finalize())),
        legacy_evidence_digest: format!("sha256:{}", hex::encode(legacy_digest.finalize())),
    })
}

/// Two complete scans plus one scan's scheduling margin per pass. Explicit
/// caller budgets (notably the locked reproof) remain a hard upper bound.
fn quarantine_holder_measured_budget(
    first_pass: Duration,
    limits: QuarantineHolderScanLimits,
) -> Duration {
    first_pass
        .saturating_mul(u32::try_from(limits.fixed_point_passes).unwrap_or(u32::MAX))
        .saturating_mul(2)
        .max(QUARANTINE_HOLDER_MIN_DEADLINE)
        .min(limits.total_deadline)
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static QUARANTINE_HOLDER_SLOW_SCAN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Delay one real synthetic-proc scan past a small budget, without host load or
/// sleeps against the production deadline. `skip` selects the post-marker proof.
#[cfg(any(test, feature = "test-seam"))]
pub fn slow_quarantine_holder_test_scan_after(skip: usize) {
    QUARANTINE_HOLDER_SLOW_SCAN.with(|slot| slot.set(Some(skip)));
}

#[cfg(any(test, feature = "test-seam"))]
fn quarantine_holder_slow_scan_test_limits(
    mut limits: QuarantineHolderScanLimits,
) -> QuarantineHolderScanLimits {
    QUARANTINE_HOLDER_SLOW_SCAN.with(|slot| match slot.get() {
        Some(0) => {
            assert!(current_quarantine_holder_test_proc_context().is_some());
            slot.set(None);
            limits.total_deadline = Duration::from_millis(1);
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(skip) => slot.set(Some(skip - 1)),
        None => {}
    });
    limits
}

fn prove_quarantine_root_identity(tree: &QuarantineTreeProof) -> crate::error::Result<()> {
    let metadata = std::fs::symlink_metadata(tree.root()).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine root identity became unavailable: {error}"
        ))
    })?;
    let expected = tree.root_identity();
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || metadata.dev() != expected.device()
        || metadata.ino() != expected.inode()
    {
        return Err(crate::error::DaemonError::Process(
            "quarantine root identity drifted during holder proof".into(),
        ));
    }
    Ok(())
}

fn read_quarantine_task_start_identity(
    task_root: &Path,
    tgid: i32,
    tid: i32,
) -> crate::error::Result<Option<(u64, u8)>> {
    let Some(stat) = read_bounded_proc_file(&task_root.join("stat"), STARTUP_ORPHAN_STAT_MAX_BYTES)
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task stat failed for tgid {tgid} tid {tid}: {error}"
            ))
        })?
    else {
        return Ok(None);
    };
    let stat = std::str::from_utf8(&stat).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine holder task stat is not UTF-8 for tgid {tgid} tid {tid}: {error}"
        ))
    })?;
    let (identity, tail) = stat.rsplit_once(") ").ok_or_else(|| {
        crate::error::DaemonError::Process(format!(
            "quarantine holder task stat is malformed for tgid {tgid} tid {tid}"
        ))
    })?;
    identity
        .split_once(" (")
        .and_then(|(value, _)| value.parse::<i32>().ok())
        .filter(|value| *value == tid)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task stat tid is invalid for tgid {tgid} tid {tid}"
            ))
        })?;
    let mut fields = tail.split_whitespace();
    let state = fields
        .next()
        .and_then(|field| field.as_bytes().first())
        .copied()
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task stat state is missing for tgid {tgid} tid {tid}"
            ))
        })?;
    let start_time = fields
        .nth(18)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task stat start time is missing for tgid {tgid} tid {tid}"
            ))
        })?
        .parse::<u64>()
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task stat start time is invalid for tgid {tgid} tid {tid}: {error}"
            ))
        })?;
    Ok(Some((start_time, state)))
}

fn read_quarantine_task_status(
    task_root: &Path,
    tgid: i32,
    tid: i32,
    max_bytes: usize,
) -> crate::error::Result<Option<ProcTaskStatus>> {
    let Some(status) =
        read_bounded_proc_file(&task_root.join("status"), max_bytes).map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task status failed for tgid {tgid} tid {tid}: {error}"
            ))
        })?
    else {
        return Ok(None);
    };
    let mut status_pid = None;
    let mut status_tgid = None;
    let mut credentials = None;
    for line in status.split(|byte| *byte == b'\n') {
        if let Some(value) = line.strip_prefix(b"Pid:") {
            if status_pid.is_some() {
                return Err(malformed_quarantine_task_status(tgid, tid));
            }
            status_pid = Some(parse_quarantine_status_id(value, "Pid", tgid, tid)?);
        } else if let Some(value) = line.strip_prefix(b"Tgid:") {
            if status_tgid.is_some() {
                return Err(malformed_quarantine_task_status(tgid, tid));
            }
            status_tgid = Some(parse_quarantine_status_id(value, "Tgid", tgid, tid)?);
        } else if let Some(value) = line.strip_prefix(b"Uid:") {
            if credentials.is_some() {
                return Err(malformed_quarantine_task_status(tgid, tid));
            }
            let mut fields = value
                .split(|byte| byte.is_ascii_whitespace())
                .filter(|field| !field.is_empty());
            let mut next_uid = || {
                fields
                    .next()
                    .ok_or_else(|| malformed_quarantine_task_status(tgid, tid))
                    .and_then(|field| parse_quarantine_status_uid(field, tgid, tid))
            };
            let parsed = ProcTaskCredentials {
                real: next_uid()?,
                effective: next_uid()?,
                saved: next_uid()?,
                filesystem: next_uid()?,
            };
            if fields.next().is_some() {
                return Err(malformed_quarantine_task_status(tgid, tid));
            }
            credentials = Some(parsed);
        }
    }
    Ok(Some(ProcTaskStatus {
        pid: status_pid.ok_or_else(|| malformed_quarantine_task_status(tgid, tid))?,
        tgid: status_tgid.ok_or_else(|| malformed_quarantine_task_status(tgid, tid))?,
        credentials: credentials.ok_or_else(|| malformed_quarantine_task_status(tgid, tid))?,
    }))
}

fn parse_quarantine_status_id(
    value: &[u8],
    label: &str,
    tgid: i32,
    tid: i32,
) -> crate::error::Result<i32> {
    let value = trim_ascii_whitespace(value);
    if value.is_empty() || value.len() > 10 || !value.iter().all(u8::is_ascii_digit) {
        return Err(malformed_quarantine_task_status(tgid, tid));
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder task status {label} is invalid for tgid {tgid} tid {tid}"
            ))
        })
}

fn parse_quarantine_status_uid(value: &[u8], tgid: i32, tid: i32) -> crate::error::Result<u32> {
    if value.is_empty() || value.len() > 10 || !value.iter().all(u8::is_ascii_digit) {
        return Err(malformed_quarantine_task_status(tgid, tid));
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| malformed_quarantine_task_status(tgid, tid))
}

fn malformed_quarantine_task_status(tgid: i32, tid: i32) -> crate::error::DaemonError {
    crate::error::DaemonError::Process(format!(
        "quarantine holder task status is malformed for tgid {tgid} tid {tid}"
    ))
}

// #9198: a /proc read that failed only because the task is mid-exit (ENOENT/ESRCH on cwd, root, fd, maps, ns, mountinfo) ends once the task is a zombie or gone; a permission failure never qualifies.
const QUARANTINE_EXIT_TAIL_REASONS: [&str; 24] = [
    "cwd identity read failed",
    "root identity read failed",
    "fd target changed",
    "fd identity changed",
    "live or was reused",
    "fd target disappeared",
    "fd identity disappeared",
    "fd inventory failed",
    "fd enumeration failed",
    "fd target read failed",
    "fd identity read failed",
    "fd target revalidation failed",
    "fd identity revalidation failed",
    "maps inventory disappeared",
    "maps inventory failed",
    "mount inventory disappeared",
    "mount inventory failed",
    "mount namespace identity failed",
    "mount namespace revalidation failed",
    "mount namespace drifted",
    "io_uring fdinfo disappeared",
    "task identity revalidation failed",
    "task status disappeared",
    "task credentials disappeared",
];

fn is_quarantine_exit_tail_failure(error: &crate::error::DaemonError) -> bool {
    let message = error.to_string();
    !message.contains("Permission denied")
        && QUARANTINE_EXIT_TAIL_REASONS
            .iter()
            .any(|reason| message.contains(reason))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuarantineTaskSettle {
    Gone,
    Reused,
    Live,
}

impl QuarantineTaskSettle {
    fn ended(self) -> bool {
        !matches!(self, Self::Live)
    }
}

fn quarantine_task_settle_now(
    task_root: &Path,
    tgid: i32,
    tid: i32,
    start_time: u64,
) -> crate::error::Result<QuarantineTaskSettle> {
    Ok(
        match read_quarantine_task_start_identity(task_root, tgid, tid)? {
            None => QuarantineTaskSettle::Gone,
            Some((current, _)) if current != start_time => QuarantineTaskSettle::Reused,
            Some((_, state)) if matches!(state, b'Z' | b'X' | b'x') => QuarantineTaskSettle::Gone,
            Some(_) => QuarantineTaskSettle::Live,
        },
    )
}

// #9198: Gone when the task is gone or a zombie, Reused when a new incarnation took its id, Live otherwise, now or within the exit-settle budget. A zero budget keeps the single immediate check.
fn quarantine_task_settle_after_exit(
    task_root: &Path,
    tgid: i32,
    tid: i32,
    start_time: u64,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<QuarantineTaskSettle> {
    let first = quarantine_task_settle_now(task_root, tgid, tid, start_time)?;
    if first.ended() {
        return Ok(first);
    }
    let started = StdInstant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(hook) = QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        let now = StdInstant::now();
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= limits.exit_settle_budget || now >= deadline {
            return Ok(QuarantineTaskSettle::Live);
        }
        let remaining = (limits.exit_settle_budget - elapsed).min(deadline - now);
        std::thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(Duration::from_millis(32));
        let settled = quarantine_task_settle_now(task_root, tgid, tid, start_time)?;
        if settled.ended() {
            return Ok(settled);
        }
    }
}

#[derive(Debug)]
enum TaskIncarnationOutcome {
    Done,
    Reused(Option<crate::error::DaemonError>),
}

#[derive(Debug)]
enum TaskInventoryOutcome {
    Completed,
    Gone,
    Reused(Option<crate::error::DaemonError>),
}

fn quarantine_task_reuse_unresolved_error(
    tgid: i32,
    tid: i32,
    cause: Option<crate::error::DaemonError>,
) -> crate::error::DaemonError {
    match cause {
        Some(error)
            if error
                .to_string()
                .contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE) =>
        {
            error
        }
        Some(error) => crate::error::DaemonError::Process(format!(
            "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} task incarnation reused repeatedly for tgid {tgid} tid {tid}: {error}"
        )),
        None => crate::error::DaemonError::Process(format!(
            "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} task incarnation reused repeatedly for tgid {tgid} tid {tid}"
        )),
    }
}

// #9198: a leader whose task directory is unreadable but whose /proc entry remains may be mid-exit with live siblings. Re-list within the exit-settle budget: Some(tasks) is a complete enumeration, None means the group is gone, and an unresolved listing is an error, never a skip.
fn relist_quarantine_group_tasks(
    proc_root: &Path,
    process_root: &Path,
    pid: i32,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<Option<std::fs::ReadDir>> {
    let started = StdInstant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        #[cfg(any(test, feature = "test-seam"))]
        if let Some(hook) = QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        let now = StdInstant::now();
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= limits.exit_settle_budget || now >= deadline {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine holder task enumeration disappeared for a live or reused tgid {pid} and did not return within the exit-settle budget"
            )));
        }
        let remaining = (limits.exit_settle_budget - elapsed).min(deadline - now);
        std::thread::sleep(pause.min(remaining));
        pause = (pause * 2).min(Duration::from_millis(32));
        match std::fs::read_dir(process_root.join("task")) {
            Ok(tasks) => return Ok(Some(tasks)),
            Err(error) if proc_task_disappeared(&error) => {
                if read_proc_start_identity(proc_root, pid)?.is_none() {
                    return Ok(None);
                }
            }
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine holder task enumeration failed for tgid {pid}: {error}"
                )));
            }
        }
    }
}

fn revalidate_quarantine_task(
    task_root: &Path,
    tgid: i32,
    tid: i32,
    expected_start_time: u64,
    expected_credentials: ProcTaskCredentials,
    max_status_bytes: usize,
) -> crate::error::Result<QuarantineTaskSettle> {
    let initial = quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)?;
    if initial.ended() {
        return Ok(initial);
    }
    let metadata = match std::fs::symlink_metadata(task_root) {
        Ok(metadata) => metadata,
        Err(error) => {
            let settled = quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)?;
            if settled.ended() {
                return Ok(settled);
            }
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine holder task identity revalidation failed for tgid {tgid} tid {tid}: {error}"
            )));
        }
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(crate::error::DaemonError::Process(format!(
            "quarantine holder task identity changed for tgid {tgid} tid {tid}"
        )));
    }
    let status = match read_quarantine_task_status(task_root, tgid, tid, max_status_bytes) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let settled = quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)?;
            if settled.ended() {
                return Ok(settled);
            }
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine holder task status disappeared for tgid {tgid} tid {tid}"
            )));
        }
        Err(error) => {
            let settled = quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)?;
            if settled.ended() {
                return Ok(settled);
            }
            return Err(error);
        }
    };
    if status.pid != tid || status.tgid != tgid || status.credentials != expected_credentials {
        let settled = quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)?;
        if settled.ended() {
            return Ok(settled);
        }
        return Err(crate::error::DaemonError::Process(format!(
            "quarantine holder task credentials drifted for tgid {tgid} tid {tid}"
        )));
    }
    quarantine_task_settle_now(task_root, tgid, tid, expected_start_time)
}

#[cfg(any(test, feature = "test-seam"))]
fn initialize_fake_holder_proc(proc_root: &Path) -> (u32, std::path::PathBuf) {
    let self_namespace = proc_root.join("self/ns");
    std::fs::create_dir_all(&self_namespace).expect("fake self mount namespace");
    std::fs::write(self_namespace.join("mnt"), "shared namespace\n")
        .expect("fake self mount namespace identity");
    let namespace_root = proc_root.join("namespace-root");
    std::fs::create_dir(&namespace_root).expect("fake process namespace root");
    let uid = std::fs::metadata(proc_root)
        .expect("fake proc identity")
        .uid();
    (uid, namespace_root)
}

#[cfg(any(test, feature = "test-seam"))]
fn write_fake_holder_process(
    proc_root: &Path,
    pid: i32,
    namespace_root: &Path,
    cwd: &Path,
) -> std::path::PathBuf {
    write_fake_holder_task(proc_root, pid, pid, namespace_root, cwd, b'S', 424242)
}

#[cfg(any(test, feature = "test-seam"))]
#[allow(clippy::too_many_arguments)]
fn write_fake_holder_task(
    proc_root: &Path,
    tgid: i32,
    tid: i32,
    namespace_root: &Path,
    cwd: &Path,
    state: u8,
    start_time: u64,
) -> std::path::PathBuf {
    let process = proc_root.join(tgid.to_string());
    let task = process.join("task").join(tid.to_string());
    std::fs::create_dir_all(task.join("fd")).expect("fake fd inventory");
    std::fs::create_dir_all(task.join("fdinfo")).expect("fake fdinfo inventory");
    std::fs::create_dir_all(task.join("ns")).expect("fake namespace inventory");
    std::fs::hard_link(proc_root.join("self/ns/mnt"), task.join("ns/mnt"))
        .expect("shared fake mount namespace");
    std::os::unix::fs::symlink(namespace_root, task.join("root")).expect("fake process root");
    std::os::unix::fs::symlink(cwd, task.join("cwd")).expect("fake process cwd");
    let mut stat_fields = vec!["0".to_string(); 20];
    stat_fields[0] = char::from(state).to_string();
    stat_fields[1] = "1".into();
    stat_fields[19] = start_time.to_string();
    let stat = format!("{tid} (holder) {}\n", stat_fields.join(" "));
    std::fs::write(task.join("stat"), &stat).expect("fake task stat");
    if tid == tgid {
        std::fs::write(process.join("stat"), stat).expect("fake process stat");
    }
    let uid = std::fs::metadata(proc_root)
        .expect("fake proc identity")
        .uid();
    std::fs::write(
        task.join("status"),
        format!("Name:\tholder\nTgid:\t{tgid}\nPid:\t{tid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .expect("fake task status");
    std::fs::write(task.join("maps"), "").expect("fake process maps");
    std::fs::write(
        task.join("mountinfo"),
        "1 0 00:00 / / rw - rootfs rootfs rw\n",
    )
    .expect("fake process mountinfo");
    task
}

fn scan_quarantine_holders(
    proc_root: &Path,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    trusted_platform_exemptions: &mut TrustedPlatformExemptionCounts,
) -> crate::error::Result<()> {
    #[cfg(any(test, feature = "test-seam"))]
    QUARANTINE_HOLDER_SCAN_COUNT.with(|count| count.set(count.get() + 1));
    #[cfg(any(test, feature = "test-seam"))]
    note_quarantine_holder_scan_of(proc_root);
    let _self_mount_namespace =
        std::fs::metadata(proc_root.join("self/ns/mnt")).map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder self mount namespace failed: {error}"
            ))
        })?;
    let processes = std::fs::read_dir(proc_root).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine holder /proc enumeration failed: {error}"
        ))
    })?;
    let mut process_entries = 0_usize;
    let mut task_entries = 0_usize;
    let mut fd_entries = 0_usize;
    for process in processes {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::QuarantineProofDeferred);
        }
        process_entries = process_entries.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process("quarantine holder process count overflowed".into())
        })?;
        if process_entries > limits.max_proc_entries {
            return Err(crate::error::DaemonError::Process(
                "quarantine holder process count exceeded bound".into(),
            ));
        }
        let process = process.map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder process entry failed: {error}"
            ))
        })?;
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|value| value.parse::<i32>().ok())
        else {
            continue;
        };
        let process_root = proc_root.join(pid.to_string());
        let leader_identity = read_proc_start_identity(proc_root, pid)?;
        #[cfg(any(test, feature = "test-seam"))]
        QUARANTINE_HOLDER_LEADER_TASK_LIST_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook();
            }
        });
        let tasks = match std::fs::read_dir(process_root.join("task")) {
            Ok(tasks) => tasks,
            Err(error) if proc_task_disappeared(&error) => {
                let mut current = read_proc_start_identity(proc_root, pid)?;
                if current.is_none() {
                    continue;
                }
                // #9286: a leader state drift or PID reuse must confirm disappearance or route through the bounded relist instead of skipping live siblings.
                let mut retried = None;
                if limits.task_drift_reread_attempts > 0 && current != leader_identity {
                    match std::fs::read_dir(process_root.join("task")) {
                        Ok(tasks) => retried = Some(tasks),
                        Err(retry_error) if proc_task_disappeared(&retry_error) => {
                            current = read_proc_start_identity(proc_root, pid)?;
                            if current.is_none() {
                                continue;
                            }
                        }
                        Err(retry_error) => {
                            return Err(crate::error::DaemonError::Process(format!(
                                "quarantine holder task enumeration failed for tgid {pid}: {retry_error}"
                            )));
                        }
                    }
                }
                if let Some(tasks) = retried {
                    tasks
                } else {
                    if limits.exit_settle_budget.is_zero() {
                        return Err(crate::error::DaemonError::Process(format!(
                            "quarantine holder task enumeration disappeared for a live or reused tgid {pid} (initial identity {leader_identity:?}, current identity {current:?})"
                        )));
                    }
                    match relist_quarantine_group_tasks(
                        proc_root,
                        &process_root,
                        pid,
                        deadline,
                        limits,
                    )? {
                        Some(tasks) => tasks,
                        None => continue,
                    }
                }
            }
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine holder task enumeration failed for tgid {pid}: {error}"
                )));
            }
        };
        for task in tasks {
            if StdInstant::now() >= deadline {
                return Err(crate::error::DaemonError::QuarantineProofDeferred);
            }
            task_entries = task_entries.checked_add(1).ok_or_else(|| {
                crate::error::DaemonError::Process("quarantine holder task count overflowed".into())
            })?;
            if task_entries > limits.max_task_entries {
                return Err(crate::error::DaemonError::Process(
                    "quarantine holder task count exceeded bound".into(),
                ));
            }
            let task = task.map_err(|error| {
                crate::error::DaemonError::Process(format!(
                    "quarantine holder task entry failed for tgid {pid}: {error}"
                ))
            })?;
            let Some(tid) = task
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<i32>().ok())
            else {
                continue;
            };
            let task_root = process_root.join("task").join(tid.to_string());
            let max_reuse_reinspections = 1 + limits.task_drift_reread_attempts;
            let mut reuse_reinspections = 0_usize;
            loop {
                if reuse_reinspections > 0 {
                    if StdInstant::now() >= deadline {
                        return Err(crate::error::DaemonError::QuarantineProofDeferred);
                    }
                    task_entries = task_entries.checked_add(1).ok_or_else(|| {
                        crate::error::DaemonError::Process(
                            "quarantine holder task count overflowed".into(),
                        )
                    })?;
                    if task_entries > limits.max_task_entries {
                        return Err(crate::error::DaemonError::Process(
                            "quarantine holder task count exceeded bound".into(),
                        ));
                    }
                }
                match scan_quarantine_task_incarnation(
                    proc_root,
                    &task_root,
                    pid,
                    tid,
                    self_uid,
                    tree,
                    deadline,
                    limits,
                    &mut fd_entries,
                    trusted_platform_exemptions,
                )? {
                    TaskIncarnationOutcome::Done => break,
                    TaskIncarnationOutcome::Reused(cause) => {
                        if reuse_reinspections < max_reuse_reinspections
                            && StdInstant::now() < deadline
                        {
                            reuse_reinspections += 1;
                            continue;
                        }
                        if StdInstant::now() >= deadline {
                            return Err(crate::error::DaemonError::QuarantineProofDeferred);
                        }
                        return Err(quarantine_task_reuse_unresolved_error(pid, tid, cause));
                    }
                }
            }
        }
    }
    if StdInstant::now() >= deadline {
        return Err(crate::error::DaemonError::QuarantineProofDeferred);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_quarantine_task_incarnation(
    proc_root: &Path,
    task_root: &Path,
    pid: i32,
    tid: i32,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    fd_entries: &mut usize,
    trusted_platform_exemptions: &mut TrustedPlatformExemptionCounts,
) -> crate::error::Result<TaskIncarnationOutcome> {
    let Some((start_time, state)) = read_quarantine_task_start_identity(task_root, pid, tid)?
    else {
        return Ok(TaskIncarnationOutcome::Done);
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(TaskIncarnationOutcome::Done);
    }
    let settle_precheck =
        |error: crate::error::DaemonError| -> crate::error::Result<TaskIncarnationOutcome> {
            match quarantine_task_settle_after_exit(
                task_root, pid, tid, start_time, deadline, limits,
            )? {
                QuarantineTaskSettle::Gone => Ok(TaskIncarnationOutcome::Done),
                QuarantineTaskSettle::Reused => Ok(TaskIncarnationOutcome::Reused(Some(error))),
                QuarantineTaskSettle::Live => Err(error),
            }
        };
    match std::fs::symlink_metadata(task_root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine holder task identity is not a directory for tgid {pid} tid {tid}"
            )));
        }
        Err(error) => {
            return settle_precheck(crate::error::DaemonError::Process(format!(
                "quarantine holder task identity failed for tgid {pid} tid {tid}: {error}"
            )));
        }
    }
    let status = match read_quarantine_task_status(task_root, pid, tid, limits.max_status_bytes) {
        Ok(Some(status)) => status,
        Ok(None) => {
            return settle_precheck(crate::error::DaemonError::Process(format!(
                "quarantine holder task credentials disappeared for tgid {pid} tid {tid}"
            )));
        }
        Err(error) => return settle_precheck(error),
    };
    if status.pid != tid || status.tgid != pid {
        return settle_precheck(crate::error::DaemonError::Process(format!(
            "quarantine holder task status identity drifted for tgid {pid} tid {tid}"
        )));
    }
    let credentials = status.credentials;
    if !credentials.contains(self_uid) {
        return match revalidate_quarantine_task(
            task_root,
            pid,
            tid,
            start_time,
            credentials,
            limits.max_status_bytes,
        )? {
            QuarantineTaskSettle::Live => {
                // #2827: not inspected, only identified as foreign; count it.
                trusted_platform_exemptions.record_foreign_credential_skip()?;
                Ok(TaskIncarnationOutcome::Done)
            }
            QuarantineTaskSettle::Gone => Ok(TaskIncarnationOutcome::Done),
            QuarantineTaskSettle::Reused => Ok(TaskIncarnationOutcome::Reused(None)),
        };
    }
    let trusted_platform_identity =
        match authenticate_trusted_platform_process(proc_root, pid, self_uid) {
            Ok(identity) => identity,
            Err(error) => return settle_precheck(error),
        };
    tree.begin_task();
    match scan_quarantine_task_inventory(
        proc_root,
        task_root,
        pid,
        tid,
        start_time,
        credentials,
        self_uid,
        tree,
        deadline,
        limits,
        fd_entries,
        trusted_platform_identity,
        trusted_platform_exemptions,
    )? {
        TaskInventoryOutcome::Completed => {
            match quarantine_task_settle_now(task_root, pid, tid, start_time)? {
                QuarantineTaskSettle::Live => {
                    tree.finish_task(true);
                    Ok(TaskIncarnationOutcome::Done)
                }
                QuarantineTaskSettle::Gone => {
                    tree.finish_task(false);
                    Ok(TaskIncarnationOutcome::Done)
                }
                QuarantineTaskSettle::Reused => {
                    tree.finish_task(false);
                    Ok(TaskIncarnationOutcome::Reused(None))
                }
            }
        }
        TaskInventoryOutcome::Gone => {
            tree.finish_task(false);
            Ok(TaskIncarnationOutcome::Done)
        }
        TaskInventoryOutcome::Reused(cause) => {
            tree.finish_task(false);
            Ok(TaskIncarnationOutcome::Reused(cause))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_quarantine_task_inventory(
    proc_root: &Path,
    process_root: &Path,
    tgid: i32,
    pid: i32,
    start_time: u64,
    credentials: ProcTaskCredentials,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    fd_entries: &mut usize,
    trusted_platform_identity: Option<TrustedPlatformProcessIdentity>,
    trusted_platform_exemptions: &mut TrustedPlatformExemptionCounts,
) -> crate::error::Result<TaskInventoryOutcome> {
    let result = scan_quarantine_task_inventory_rereading(
        proc_root,
        process_root,
        tgid,
        pid,
        start_time,
        credentials,
        self_uid,
        tree,
        deadline,
        limits,
        fd_entries,
        trusted_platform_identity,
        trusted_platform_exemptions,
    );
    match result {
        Err(error)
            if !limits.exit_settle_budget.is_zero() && is_quarantine_exit_tail_failure(&error) =>
        {
            match quarantine_task_settle_after_exit(
                process_root,
                tgid,
                pid,
                start_time,
                deadline,
                limits,
            )? {
                QuarantineTaskSettle::Gone => Ok(TaskInventoryOutcome::Gone),
                QuarantineTaskSettle::Reused => Ok(TaskInventoryOutcome::Reused(Some(error))),
                QuarantineTaskSettle::Live => Err(error),
            }
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_quarantine_task_inventory_rereading(
    proc_root: &Path,
    process_root: &Path,
    tgid: i32,
    pid: i32,
    start_time: u64,
    credentials: ProcTaskCredentials,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    fd_entries: &mut usize,
    trusted_platform_identity: Option<TrustedPlatformProcessIdentity>,
    trusted_platform_exemptions: &mut TrustedPlatformExemptionCounts,
) -> crate::error::Result<TaskInventoryOutcome> {
    let max_drift_attempts = 1 + limits.task_drift_reread_attempts;
    let mut unreadable_attempts = 0_usize;
    let mut drift_attempts = 0_usize;
    loop {
        if unreadable_attempts > 0 || drift_attempts > 0 {
            tree.begin_task();
        }
        let result = scan_quarantine_task_inventory_once(
            proc_root,
            process_root,
            tgid,
            pid,
            start_time,
            credentials,
            self_uid,
            tree,
            deadline,
            limits,
            fd_entries,
            trusted_platform_identity,
            trusted_platform_exemptions,
        );
        let Err(error) = result else {
            return result;
        };
        let message = error.to_string();
        if !message.contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE) {
            return Err(error);
        }
        let is_unreadable_reason = [
            "cwd identity read failed",
            "root identity read failed",
            "Permission denied",
        ]
        .iter()
        .any(|reason| message.contains(reason));
        if is_unreadable_reason {
            unreadable_attempts += 1;
            #[cfg(any(test, feature = "test-seam"))]
            QUARANTINE_HOLDER_UNREADABLE_RECHECK_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().take() {
                    hook();
                }
            });
            // #9149: let an exiting task finish tearing down between exit_fs() and EXIT_ZOMBIE before declaring it persistently unreadable.
            if limits.task_drift_reread_attempts > 0
                && unreadable_attempts == 1
                && !message.contains("Permission denied")
                && StdInstant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                QuarantineTaskSettle::Reused => {
                    return Ok(TaskInventoryOutcome::Reused(Some(error)));
                }
                QuarantineTaskSettle::Live => {}
            }
            if unreadable_attempts >= 2 {
                let comm = read_bounded_proc_file(&process_root.join("comm"), 256)
                    .ok()
                    .flatten()
                    .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
                    .unwrap_or_else(|| "unknown".into());
                return Err(crate::error::DaemonError::Process(format!(
                    "{error}; persistent unreadable task tgid {tgid} pid {pid} uid {} comm {comm:?}",
                    credentials.effective
                )));
            }
            continue;
        }
        let is_transient_drift = [
            "fd target changed",
            "fd identity changed",
            "live or was reused",
            "fd target disappeared",
            "fd identity disappeared",
            "fd inventory failed",
            "fd enumeration failed",
            "fd target read failed",
            "fd identity read failed",
            "fd target revalidation failed",
            "fd identity revalidation failed",
            "maps inventory disappeared",
            "mount inventory disappeared",
            "io_uring fdinfo disappeared",
        ]
        .iter()
        .any(|reason| message.contains(reason));
        if is_transient_drift && limits.task_drift_reread_attempts > 0 {
            drift_attempts += 1;
            #[cfg(any(test, feature = "test-seam"))]
            QUARANTINE_HOLDER_DRIFT_RECHECK_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().take() {
                    hook();
                }
            });
            match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                QuarantineTaskSettle::Reused => {
                    return Ok(TaskInventoryOutcome::Reused(Some(error)));
                }
                QuarantineTaskSettle::Live => {}
            }
            if drift_attempts < max_drift_attempts && StdInstant::now() < deadline {
                if drift_attempts > 1 {
                    std::thread::sleep(Duration::from_millis(1));
                } else {
                    std::thread::yield_now();
                }
                continue;
            }
        }
        return Err(error);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_quarantine_task_inventory_once(
    proc_root: &Path,
    process_root: &Path,
    tgid: i32,
    pid: i32,
    start_time: u64,
    credentials: ProcTaskCredentials,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    fd_entries: &mut usize,
    trusted_platform_identity: Option<TrustedPlatformProcessIdentity>,
    trusted_platform_exemptions: &mut TrustedPlatformExemptionCounts,
) -> crate::error::Result<TaskInventoryOutcome> {
    #[cfg(any(test, feature = "test-seam"))]
    QUARANTINE_HOLDER_TASK_SCAN_COUNT.with(|count| count.set(count.get() + 1));
    let mut holder = None;
    let mut inventory_failures = QuarantineInventoryFailures::default();
    let mut mountinfo_complete = false;
    // The task's own mountinfo once proved to name no root, for the FUSE
    // mount-helper exemption (#4551).
    #[cfg(target_os = "linux")]
    let mut task_mountinfo = None;
    for (name, kind) in [("cwd", "cwd"), ("root", "root")] {
        let class = if name == "cwd" {
            QuarantineInventoryClass::Cwd
        } else {
            QuarantineInventoryClass::Root
        };
        match std::fs::metadata(process_root.join(name)) {
            Ok(target) => {
                if tree.contains_identity(target.dev(), target.ino()) {
                    holder = Some(kind);
                }
            }
            Err(error) => {
                inventory_failures.record_io(
                    class,
                    &error,
                    format!("{kind} identity read failed for pid {pid}: {error}"),
                );
            }
        };
    }

    match std::fs::read_dir(process_root.join("fd")) {
        Ok(descriptors) => {
            for descriptor in descriptors {
                if StdInstant::now() >= deadline {
                    return Err(crate::error::DaemonError::QuarantineProofDeferred);
                }
                *fd_entries = fd_entries.checked_add(1).ok_or_else(|| {
                    crate::error::DaemonError::Process(
                        "quarantine holder fd count overflowed".into(),
                    )
                })?;
                if *fd_entries > limits.max_fd_entries {
                    return Err(crate::error::DaemonError::Process(
                        "quarantine holder fd count exceeded bound".into(),
                    ));
                }
                let descriptor = match descriptor {
                    Ok(descriptor) => descriptor,
                    Err(error) => {
                        inventory_failures.record_io(
                            QuarantineInventoryClass::Fd,
                            &error,
                            format!("fd enumeration failed for pid {pid}: {error}"),
                        );
                        continue;
                    }
                };
                let descriptor_path = descriptor.path();
                let descriptor_name = descriptor.file_name();
                // #9149: re-read a single drifting descriptor by itself so busy build processes do not fail the whole /proc scan.
                for fd_attempt in 0..=limits.task_drift_reread_attempts {
                    if StdInstant::now() >= deadline {
                        return Err(crate::error::DaemonError::QuarantineProofDeferred);
                    }
                    let mut attempt_failures = QuarantineInventoryFailures::default();
                    let mut fdinfo_hard_error = false;
                    #[cfg(any(test, feature = "test-seam"))]
                    QUARANTINE_HOLDER_FD_BEFORE_READ_HOOK.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().take() {
                            hook();
                        }
                    });
                    let mut descriptor_target_not_found = false;
                    let descriptor_target = match std::fs::read_link(&descriptor_path) {
                        Ok(target) => Some(target),
                        Err(error) if proc_task_disappeared(&error) => {
                            descriptor_target_not_found = true;
                            None
                        }
                        Err(error) => {
                            inventory_failures.record_io(
                                QuarantineInventoryClass::Fd,
                                &error,
                                format!("fd target read failed for pid {pid}: {error}"),
                            );
                            None
                        }
                    };
                    let mut descriptor_identity_not_found = false;
                    let descriptor_identity = match std::fs::metadata(&descriptor_path) {
                        Ok(target) => {
                            if tree.contains_identity(target.dev(), target.ino()) {
                                holder = Some("fd");
                            }
                            Some((target.dev(), target.ino()))
                        }
                        Err(error) if proc_task_disappeared(&error) => {
                            descriptor_identity_not_found = true;
                            None
                        }
                        Err(error) => {
                            inventory_failures.record_io(
                                QuarantineInventoryClass::Fd,
                                &error,
                                format!("fd identity read failed for pid {pid}: {error}"),
                            );
                            None
                        }
                    };
                    #[cfg(any(test, feature = "test-seam"))]
                    if descriptor_identity_not_found
                        && proc_root != Path::new("/proc")
                        && descriptor_target
                            .as_ref()
                            .is_some_and(|target| tree.records_original_root_path(target))
                    {
                        break;
                    }
                    let initially_closed =
                        descriptor_target_not_found && descriptor_identity_not_found;
                    let descriptor_is_io_uring = descriptor_target.as_ref().is_some_and(|target| {
                        target.as_os_str().as_bytes() == b"anon_inode:[io_uring]"
                    });
                    let mut fdinfo_not_found = false;
                    if !initially_closed && (descriptor_is_io_uring || descriptor_target.is_none())
                    {
                        let fdinfo_path = process_root.join("fdinfo").join(&descriptor_name);
                        match read_bounded_proc_file(&fdinfo_path, limits.max_fdinfo_bytes) {
                            Ok(Some(fdinfo)) => {
                                let has_user_files = fdinfo
                                    .split(|byte| *byte == b'\n')
                                    .any(|line| line.starts_with(b"UserFiles:\t"));
                                if descriptor_is_io_uring || has_user_files {
                                    match process_io_uring_fdinfo_holds_tree(
                                        &process_root,
                                        &fdinfo,
                                        tree,
                                        limits.max_io_uring_user_files,
                                        deadline,
                                    ) {
                                        Ok(true) => holder = Some("io_uring fixed file"),
                                        Ok(false) => {}
                                        Err(error) => {
                                            fdinfo_hard_error = true;
                                            inventory_failures.record_non_permission(format!(
                                                "io_uring fdinfo proof failed for pid {pid}: {error}"
                                            ));
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                fdinfo_not_found = true;
                            }
                            Err(error) => {
                                fdinfo_hard_error = true;
                                inventory_failures.record_io(
                                    QuarantineInventoryClass::FdInfo,
                                    &error,
                                    format!("io_uring fdinfo failed for pid {pid}: {error}"),
                                );
                            }
                        }
                    }
                    #[cfg(any(test, feature = "test-seam"))]
                    QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().take() {
                            hook();
                        }
                    });
                    let mut revalidated_target_not_found = false;
                    let revalidated_target = match std::fs::read_link(&descriptor_path) {
                        Ok(target) => Some(target),
                        Err(error) if proc_task_disappeared(&error) => {
                            revalidated_target_not_found = true;
                            None
                        }
                        Err(error) => {
                            inventory_failures.record_io(
                                QuarantineInventoryClass::Fd,
                                &error,
                                format!("fd target revalidation failed for pid {pid}: {error}"),
                            );
                            None
                        }
                    };
                    #[cfg(any(test, feature = "test-seam"))]
                    QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().take() {
                            hook();
                        }
                    });
                    let mut revalidated_identity_not_found = false;
                    let revalidated_identity = match std::fs::metadata(&descriptor_path) {
                        Ok(revalidated) => {
                            let revalidated_identity = (revalidated.dev(), revalidated.ino());
                            if tree
                                .contains_identity(revalidated_identity.0, revalidated_identity.1)
                            {
                                holder = Some("fd");
                            }
                            Some(revalidated_identity)
                        }
                        Err(error) if proc_task_disappeared(&error) => {
                            revalidated_identity_not_found = true;
                            None
                        }
                        Err(error) => {
                            inventory_failures.record_io(
                                QuarantineInventoryClass::Fd,
                                &error,
                                format!("fd identity revalidation failed for pid {pid}: {error}"),
                            );
                            None
                        }
                    };
                    // A descriptor that churns only between objects on devices
                    // that hold no quarantine entry (procfs handles of a
                    // concurrent daemon's own holder scan, dmabufs, pipes, sockets)
                    // cannot retain the tree, so its drift is not an incomplete
                    // inventory. Any observed identity on a tree device keeps the
                    // strict fail-closed handling below.
                    let drifted = descriptor_target != revalidated_target
                        || descriptor_identity != revalidated_identity;
                    let observed_identities = [descriptor_identity, revalidated_identity];
                    // An io_uring can retain tree files as fixed files while its own
                    // inode lives on a foreign device, and its fdinfo is inspected
                    // only for the initially read target. Drift to or from an
                    // io_uring therefore never takes the foreign-device skip
                    // (Codex review of #393).
                    let observed_io_uring =
                        [&descriptor_target, &revalidated_target]
                            .iter()
                            .any(|target| {
                                target.as_ref().is_some_and(|target| {
                                    target.as_os_str().as_bytes() == b"anon_inode:[io_uring]"
                                })
                            });
                    if drifted
                        && !observed_io_uring
                        && observed_identities.iter().flatten().count() > 0
                        && observed_identities
                            .iter()
                            .flatten()
                            .all(|(device, _)| !tree.contains_device(*device))
                    {
                        break;
                    }
                    let revalidated_closed =
                        revalidated_target_not_found && revalidated_identity_not_found;
                    if revalidated_closed {
                        break;
                    }
                    let revalidated_partially_closed =
                        revalidated_target_not_found ^ revalidated_identity_not_found;
                    if revalidated_partially_closed {
                        #[cfg(any(test, feature = "test-seam"))]
                        QUARANTINE_HOLDER_FD_FINAL_CONFIRM_HOOK.with(|slot| {
                            if let Some(hook) = slot.borrow_mut().take() {
                                hook();
                            }
                        });
                        let mut confirmed_target_not_found = false;
                        match std::fs::read_link(&descriptor_path) {
                            Ok(_) => {}
                            Err(error) if proc_task_disappeared(&error) => {
                                confirmed_target_not_found = true;
                            }
                            Err(error) => {
                                inventory_failures.record_io(
                                    QuarantineInventoryClass::Fd,
                                    &error,
                                    format!(
                                        "fd target final close confirmation failed for pid {pid}: {error}"
                                    ),
                                );
                            }
                        }
                        let mut confirmed_identity_not_found = false;
                        match std::fs::metadata(&descriptor_path) {
                            Ok(confirmed) => {
                                if tree.contains_identity(confirmed.dev(), confirmed.ino()) {
                                    holder = Some("fd");
                                }
                            }
                            Err(error) if proc_task_disappeared(&error) => {
                                confirmed_identity_not_found = true;
                            }
                            Err(error) => {
                                inventory_failures.record_io(
                                    QuarantineInventoryClass::Fd,
                                    &error,
                                    format!(
                                        "fd identity final close confirmation failed for pid {pid}: {error}"
                                    ),
                                );
                            }
                        }
                        if confirmed_target_not_found && confirmed_identity_not_found {
                            break;
                        }
                        if fdinfo_not_found {
                            attempt_failures.record_non_permission(format!(
                                "io_uring fdinfo disappeared for a live or reused fd in pid {pid}"
                            ));
                            fdinfo_not_found = false;
                        }
                        attempt_failures.record_non_permission(format!(
                            "fd remained live or was reused after a partial close observation for pid {pid}"
                        ));
                    }
                    if fdinfo_not_found {
                        attempt_failures.record_non_permission(format!(
                            "io_uring fdinfo disappeared for a live or reused fd in pid {pid}"
                        ));
                    }
                    if let Some(revalidated) = revalidated_target.as_ref() {
                        if descriptor_target.as_ref() != Some(revalidated) {
                            attempt_failures.record_non_permission(format!(
                                "fd target changed during proof for pid {pid}"
                            ));
                        }
                    } else if revalidated_target_not_found {
                        attempt_failures.record_non_permission(format!(
                            "fd target disappeared without a complete close proof for pid {pid}"
                        ));
                    }
                    if let Some(revalidated) = revalidated_identity {
                        if descriptor_identity != Some(revalidated) {
                            attempt_failures.record_non_permission(format!(
                                "fd identity changed during proof for pid {pid}"
                            ));
                        }
                    } else if revalidated_identity_not_found {
                        attempt_failures.record_non_permission(format!(
                            "fd identity disappeared without a complete close proof for pid {pid}"
                        ));
                    }
                    if attempt_failures.first.is_none() {
                        break;
                    }
                    if !fdinfo_hard_error && fd_attempt < limits.task_drift_reread_attempts {
                        continue;
                    }
                    if let Some(first) = attempt_failures.first {
                        inventory_failures.record_non_permission(first);
                    }
                    break;
                }
            }
        }
        Err(error) => {
            inventory_failures.record_io(
                QuarantineInventoryClass::Fd,
                &error,
                format!("fd inventory failed for pid {pid}: {error}"),
            );
        }
    }

    match read_bounded_proc_file(&process_root.join("maps"), limits.max_maps_bytes) {
        Ok(Some(maps)) => {
            let mut map_records = 0_usize;
            for line in maps.split(|byte| *byte == b'\n') {
                if StdInstant::now() >= deadline {
                    return Err(crate::error::DaemonError::QuarantineProofDeferred);
                }
                if line.is_empty() {
                    continue;
                }
                map_records = map_records.checked_add(1).ok_or_else(|| {
                    crate::error::DaemonError::Process(
                        "quarantine holder map count overflowed".into(),
                    )
                })?;
                if map_records > limits.max_maps_records {
                    return Err(crate::error::DaemonError::Process(
                        "quarantine holder map count exceeded bound".into(),
                    ));
                }
                match parse_proc_map_identity(line) {
                    Ok(Some((device, inode))) => {
                        if proc_map_record_holds_tree(process_root, line, device, inode, tree) {
                            holder = Some("mmap");
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        inventory_failures.record_non_permission(format!(
                            "maps inventory proof failed for pid {pid}: {error}"
                        ));
                        break;
                    }
                }
            }
        }
        Ok(None) => {
            inventory_failures
                .record_non_permission(format!("maps inventory disappeared for pid {pid}"));
        }
        Err(error) => {
            inventory_failures.record_io(
                QuarantineInventoryClass::Maps,
                &error,
                format!("maps inventory failed for pid {pid}: {error}"),
            );
        }
    }

    let mount_namespace_path = process_root.join("ns/mnt");
    let mount_namespace_identity = match std::fs::metadata(&mount_namespace_path) {
        Ok(namespace) => Some((namespace.dev(), namespace.ino())),
        Err(error) => {
            inventory_failures.record_io(
                QuarantineInventoryClass::MountNamespace,
                &error,
                format!("mount namespace identity failed for pid {pid}: {error}"),
            );
            None
        }
    };
    match read_bounded_proc_file(&process_root.join("mountinfo"), limits.max_mountinfo_bytes) {
        Ok(Some(mountinfo)) => {
            match process_mountinfo_holds_tree(
                &process_root,
                &mountinfo,
                tree,
                limits.max_mountinfo_records,
                deadline,
            ) {
                Ok(observation) => {
                    mountinfo_complete = true;
                    if observation.holder {
                        holder = Some("mount");
                    }
                    if observation.resolution_permission_denied {
                        let error = std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "mount namespace path resolution denied",
                        );
                        inventory_failures.record_io(
                            QuarantineInventoryClass::MountInfo,
                            &error,
                            format!("mount namespace path resolution denied for pid {pid}"),
                        );
                    }
                }
                Err(error) => {
                    inventory_failures.record_non_permission(format!(
                        "mount inventory proof failed for pid {pid}: {error}"
                    ));
                }
            }
            #[cfg(target_os = "linux")]
            if mountinfo_complete {
                task_mountinfo = Some(mountinfo);
            }
        }
        Ok(None) => {
            inventory_failures
                .record_non_permission(format!("mount inventory disappeared for pid {pid}"));
        }
        Err(error) => {
            inventory_failures.record_io(
                QuarantineInventoryClass::MountInfo,
                &error,
                format!("mount inventory failed for pid {pid}: {error}"),
            );
        }
    }

    match revalidate_quarantine_task(
        process_root,
        tgid,
        pid,
        start_time,
        credentials,
        limits.max_status_bytes,
    )? {
        QuarantineTaskSettle::Live => {}
        QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
        QuarantineTaskSettle::Reused => return Ok(TaskInventoryOutcome::Reused(None)),
    }
    #[cfg(any(test, feature = "test-seam"))]
    QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
    if let Some((expected_device, expected_inode)) = mount_namespace_identity {
        match std::fs::metadata(&mount_namespace_path) {
            Ok(namespace)
                if namespace.dev() == expected_device && namespace.ino() == expected_inode => {}
            Ok(_) => {
                match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                    QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                    QuarantineTaskSettle::Reused => return Ok(TaskInventoryOutcome::Reused(None)),
                    QuarantineTaskSettle::Live => {}
                }
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine holder mount namespace drifted for tgid {tgid} tid {pid}"
                )));
            }
            Err(error) => {
                match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                    QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                    QuarantineTaskSettle::Reused => return Ok(TaskInventoryOutcome::Reused(None)),
                    QuarantineTaskSettle::Live => {}
                }
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine holder mount namespace revalidation failed for tgid {tgid} tid {pid}: {error}"
                )));
            }
        }
    }
    if let Some(kind) = holder {
        return Err(crate::error::DaemonError::Process(format!(
            "same-UID task tgid {tgid} tid {pid} retains quarantine through {kind}"
        )));
    }
    if let Some(trusted_platform_identity) = trusted_platform_identity {
        let current = match authenticate_trusted_platform_process(proc_root, tgid, self_uid) {
            Ok(current) => current,
            Err(error) => {
                match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                    QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                    QuarantineTaskSettle::Reused => {
                        return Ok(TaskInventoryOutcome::Reused(Some(error)));
                    }
                    QuarantineTaskSettle::Live => {}
                }
                return Err(error);
            }
        };
        if current != Some(trusted_platform_identity) {
            match quarantine_task_settle_now(process_root, tgid, pid, start_time)? {
                QuarantineTaskSettle::Gone => return Ok(TaskInventoryOutcome::Gone),
                QuarantineTaskSettle::Reused => return Ok(TaskInventoryOutcome::Reused(None)),
                QuarantineTaskSettle::Live => {}
            }
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine trusted-platform identity drifted for tgid {tgid} tid {pid}"
            )));
        }
    }
    if let Some(failure) = inventory_failures.first {
        if inventory_failures.all_permission_denied
            && (!inventory_failures.mount_namespace_permission_denied || mountinfo_complete)
            && let Some(identity) = trusted_platform_identity
        {
            trusted_platform_exemptions
                .record(identity.class, inventory_failures.permission_denied_classes)?;
            return Ok(TaskInventoryOutcome::Completed);
        }
        // #4551: a setuid-root FUSE mount helper started by our uid can affect
        // a root only through a mount; it is exempt when the mount tables
        // prove none lies at or under any root (`fuse_mount_helper.rs`).
        #[cfg(target_os = "linux")]
        let mut fuse_mount_helper_refusal = None;
        #[cfg(target_os = "linux")]
        if inventory_failures.all_permission_denied
            && let Some(task_mountinfo) = task_mountinfo.as_deref()
        {
            use fuse_mount_helper::FuseMountHelperVerdict;
            match fuse_mount_helper::prove_unreadable_fuse_mount_helper(
                proc_root,
                process_root,
                tgid,
                pid,
                credentials,
                self_uid,
                task_mountinfo,
                tree,
                limits,
                deadline,
            )? {
                FuseMountHelperVerdict::Exempt => {
                    return match revalidate_quarantine_task(
                        process_root,
                        tgid,
                        pid,
                        start_time,
                        credentials,
                        limits.max_status_bytes,
                    )? {
                        QuarantineTaskSettle::Live => {
                            trusted_platform_exemptions.record_fuse_mount_helper(
                                tgid,
                                start_time,
                                inventory_failures.permission_denied_classes,
                            )?;
                            tracing::debug!(
                                tgid,
                                start_time,
                                "quarantine holder inventory exempted an unreadable setuid FUSE mount helper"
                            );
                            Ok(TaskInventoryOutcome::Completed)
                        }
                        QuarantineTaskSettle::Gone => Ok(TaskInventoryOutcome::Gone),
                        QuarantineTaskSettle::Reused => Ok(TaskInventoryOutcome::Reused(None)),
                    };
                }
                FuseMountHelperVerdict::Refused(reason) => {
                    fuse_mount_helper_refusal = Some(reason);
                }
                FuseMountHelperVerdict::NotAHelper => {}
            }
        }
        // #2816/#2822: a task whose inventory the kernel refuses us may be
        // skipped only when it cannot retain or regain our uid, i.e. its real,
        // effective, saved AND filesystem uids are all foreign. A task that
        // keeps our uid as its real or saved uid (a `sudo` monitor: real uid
        // ours, effective root) may hold handles opened before a uid switch,
        // or switch back, so skipping it could certify recovery while a
        // same-uid holder still has the quarantined tree. Such a task fails
        // closed; the error below names its tgid/tid, which the recorded
        // settlement note surfaces to the operator.
        // Accepted consequence (PM decision on #2822): while an operator
        // `sudo` runs, settlement of quarantined roots fails closed and
        // recovers on the first pass after it exits. Deletion safety
        // outranks settlement latency.
        // Only permission denials qualify: a missing or malformed entry (an
        // exiting task) and any readable holder (returned above) also fail
        // closed. Enumeration already skips fully foreign tasks before any
        // inventory read; this is the same rule kept as defence in depth.
        if inventory_failures.all_permission_denied && !credentials.contains(self_uid) {
            tracing::info!(
                tgid,
                pid,
                effective_uid = credentials.effective,
                filesystem_uid = credentials.filesystem,
                denied_classes = inventory_failures.permission_denied_classes,
                "quarantine holder inventory skipped an uninspectable foreign-uid task"
            );
            trusted_platform_exemptions.record_foreign_credential_skip()?;
            return Ok(TaskInventoryOutcome::Completed);
        }
        #[cfg(target_os = "linux")]
        if let Some(reason) = fuse_mount_helper_refusal {
            return Err(crate::error::DaemonError::Process(format!(
                "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} {failure} (FUSE mount-helper exemption refused: {reason})"
            )));
        }
        return Err(crate::error::DaemonError::Process(format!(
            "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} {failure}"
        )));
    }
    Ok(TaskInventoryOutcome::Completed)
}

// #9230: anonymous-device trees check path (overlayfs over block fs, btrfs) and, when maps is also anonymous, inode (btrfs subvolumes).
fn proc_map_record_holds_tree(
    process_root: &Path,
    line: &[u8],
    device: u64,
    inode: u64,
    tree: &dyn QuarantineHolderTarget,
) -> bool {
    if tree.contains_identity(device, inode) {
        return true;
    }
    if !tree.has_anonymous_device() {
        return false;
    }
    let path = proc_map_record_path(line);
    if path.is_some_and(|path| tree.anonymous_device_names_path(path)) {
        return true;
    }
    if !proc_map_device_is_anonymous(device) {
        return false;
    }
    if !tree.contains_inode(inode) {
        return false;
    }
    let resolved = path.and_then(|path| proc_map_path_identity(process_root, path));
    tree.uncomparable_map_record_holds(inode, resolved)
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static TEST_DEVICE_ANONYMOUS_OVERRIDE: std::cell::RefCell<HashMap<u64, bool>> =
        std::cell::RefCell::new(HashMap::new());
}

// #9214: an anonymous device number is allocated at mount time, so a maps record need not carry the number stat reports.
fn proc_map_device_is_anonymous(device: u64) -> bool {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(anonymous) =
        TEST_DEVICE_ANONYMOUS_OVERRIDE.with(|slot| slot.borrow().get(&device).copied())
    {
        return anonymous;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        nix::libc::major(device as _) == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = device;
        false
    }
}

// #9214: the absolute path a maps record names after its five fields; ` (deleted)` or a non-path name leaves it unresolved.
fn proc_map_record_path(line: &[u8]) -> Option<&Path> {
    let mut rest = line;
    for _ in 0..5 {
        rest = trim_leading_proc_whitespace(rest);
        let end = rest.iter().position(u8::is_ascii_whitespace)?;
        rest = &rest[end..];
    }
    let path = trim_leading_proc_whitespace(rest);
    if path.first() != Some(&b'/') {
        return None;
    }
    Some(Path::new(std::ffi::OsStr::from_bytes(path)))
}

fn trim_leading_proc_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

// #9214: the identity the task's own root gives the record's path, which shows another file of the same inode on another st_dev.
fn proc_map_path_identity(process_root: &Path, path: &Path) -> Option<(u64, u64)> {
    process_namespace_path_metadata(process_root, path.as_os_str().as_bytes(), "mapped file")
        .ok()
        .map(|identity| (identity.device, identity.inode))
}

fn parse_proc_map_identity(line: &[u8]) -> crate::error::Result<Option<(u64, u64)>> {
    let mut fields = line
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let _address = fields.next().ok_or_else(malformed_proc_map)?;
    let _permissions = fields.next().ok_or_else(malformed_proc_map)?;
    let _offset = fields.next().ok_or_else(malformed_proc_map)?;
    let device = fields.next().ok_or_else(malformed_proc_map)?;
    let inode = fields.next().ok_or_else(malformed_proc_map)?;
    let device = std::str::from_utf8(device).map_err(|_| {
        crate::error::DaemonError::Process("quarantine holder maps device is not ASCII".into())
    })?;
    let (major, minor) = device.split_once(':').ok_or_else(|| {
        crate::error::DaemonError::Process("quarantine holder maps device is malformed".into())
    })?;
    let major = u64::from_str_radix(major, 16).map_err(|_| {
        crate::error::DaemonError::Process("quarantine holder maps major device is invalid".into())
    })?;
    let minor = u64::from_str_radix(minor, 16).map_err(|_| {
        crate::error::DaemonError::Process("quarantine holder maps minor device is invalid".into())
    })?;
    let inode = std::str::from_utf8(inode)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            crate::error::DaemonError::Process("quarantine holder maps inode is invalid".into())
        })?;
    if inode == 0 {
        return Ok(None);
    }
    Ok(Some((proc_map_device_id(major, minor)?, inode)))
}

fn proc_map_device_id(major: u64, minor: u64) -> crate::error::Result<u64> {
    #[cfg(target_os = "linux")]
    {
        Ok(nix::sys::stat::makedev(major, minor))
    }
    #[cfg(target_os = "macos")]
    {
        let major = u8::try_from(major).map_err(|_| {
            crate::error::DaemonError::Process(
                "quarantine holder maps major device exceeds the platform range".into(),
            )
        })?;
        if minor > 0x00ff_ffff {
            return Err(crate::error::DaemonError::Process(
                "quarantine holder maps minor device exceeds the platform range".into(),
            ));
        }
        let minor = i32::try_from(minor).map_err(|_| {
            crate::error::DaemonError::Process(
                "quarantine holder maps minor device exceeds the platform range".into(),
            )
        })?;
        Ok(nix::libc::makedev(i32::from(major), minor) as u64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (major, minor);
        Err(crate::error::DaemonError::Process(
            "quarantine holder maps device identities are unsupported on this platform".into(),
        ))
    }
}

fn malformed_proc_map() -> crate::error::DaemonError {
    crate::error::DaemonError::Process("quarantine holder maps record is malformed".into())
}

fn process_io_uring_fdinfo_holds_tree(
    process_root: &Path,
    fdinfo: &[u8],
    tree: &dyn QuarantineHolderTarget,
    max_user_files: usize,
    deadline: StdInstant,
) -> crate::error::Result<bool> {
    let mut declared_user_files = None;
    let mut records = 0_usize;
    let mut last_index = None;
    let mut found_terminator = false;
    for line in fdinfo.split(|byte| *byte == b'\n') {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::QuarantineProofDeferred);
        }
        let Some(declared) = declared_user_files else {
            let Some(count) = line.strip_prefix(b"UserFiles:\t") else {
                continue;
            };
            let count = parse_bounded_ascii_usize(count, "io_uring UserFiles count")?;
            if count > max_user_files {
                return Err(crate::error::DaemonError::Process(
                    "quarantine holder io_uring UserFiles count exceeded bound".into(),
                ));
            }
            declared_user_files = Some(count);
            continue;
        };
        if let Some(user_bufs) = line.strip_prefix(b"UserBufs:\t") {
            let _ = parse_bounded_ascii_usize(user_bufs, "io_uring UserBufs count")?;
            found_terminator = true;
            break;
        }
        if line.is_empty() {
            return Err(malformed_io_uring_fdinfo());
        }
        records = records.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process(
                "quarantine holder io_uring UserFiles count overflowed".into(),
            )
        })?;
        if records > declared || records > max_user_files {
            return Err(crate::error::DaemonError::Process(
                "quarantine holder io_uring UserFiles records exceeded bound".into(),
            ));
        }
        let separator = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or_else(malformed_io_uring_fdinfo)?;
        let (index, path) = line.split_at(separator);
        let index = trim_ascii_whitespace(index);
        let index = parse_bounded_ascii_usize(index, "io_uring UserFiles index")?;
        if index >= declared || last_index.is_some_and(|last| index <= last) {
            return Err(malformed_io_uring_fdinfo());
        }
        last_index = Some(index);
        let path = path
            .strip_prefix(b": ")
            .filter(|path| !path.is_empty())
            .ok_or_else(malformed_io_uring_fdinfo)?;
        let path = decode_proc_mount_path(path)?;
        if path.ends_with(b" (deleted)") {
            return Err(crate::error::DaemonError::Process(
                "quarantine holder io_uring fixed file is deleted or unresolvable".into(),
            ));
        }
        let target = process_namespace_path_metadata(process_root, &path, "io_uring fixed file")?;
        if tree.contains_identity(target.device, target.inode) {
            return Ok(true);
        }
    }
    if declared_user_files.is_none() || !found_terminator {
        return Err(malformed_io_uring_fdinfo());
    }
    Ok(false)
}

fn parse_bounded_ascii_usize(bytes: &[u8], label: &str) -> crate::error::Result<usize> {
    if bytes.is_empty() || bytes.len() > 20 || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(crate::error::DaemonError::Process(format!(
            "quarantine holder {label} is malformed"
        )));
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "quarantine holder {label} exceeds its numeric bound"
            ))
        })
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn malformed_io_uring_fdinfo() -> crate::error::DaemonError {
    crate::error::DaemonError::Process(
        "quarantine holder io_uring fdinfo is malformed or incomplete".into(),
    )
}

#[derive(Default)]
struct QuarantineMountinfoObservation {
    holder: bool,
    resolution_permission_denied: bool,
}

fn process_mountinfo_holds_tree(
    process_root: &Path,
    mountinfo: &[u8],
    tree: &dyn QuarantineHolderTarget,
    max_records: usize,
    deadline: StdInstant,
) -> crate::error::Result<QuarantineMountinfoObservation> {
    let mut observation = QuarantineMountinfoObservation::default();
    let mut records = 0_usize;
    for line in mountinfo.split(|byte| *byte == b'\n') {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::QuarantineProofDeferred);
        }
        if line.is_empty() {
            continue;
        }
        records = records.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process("quarantine holder mount count overflowed".into())
        })?;
        if records > max_records {
            return Err(crate::error::DaemonError::Process(
                "quarantine holder mount count exceeded bound".into(),
            ));
        }
        let mut fields = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let mount_id = fields.next().ok_or_else(malformed_proc_mount)?;
        let parent_id = fields.next().ok_or_else(malformed_proc_mount)?;
        let device = fields.next().ok_or_else(malformed_proc_mount)?;
        let root = fields.next().ok_or_else(malformed_proc_mount)?;
        let mountpoint = fields.next().ok_or_else(malformed_proc_mount)?;
        let options = fields.next().ok_or_else(malformed_proc_mount)?;
        validate_proc_mount_decimal(mount_id)?;
        validate_proc_mount_decimal(parent_id)?;
        let device_separator = device
            .iter()
            .position(|byte| *byte == b':')
            .ok_or_else(malformed_proc_mount)?;
        let (major, minor) = device.split_at(device_separator);
        let minor = minor.get(1..).ok_or_else(malformed_proc_mount)?;
        validate_proc_mount_decimal(major)?;
        validate_proc_mount_decimal(minor)?;
        // A path that cannot be resolved is excused only when the record's
        // superblock cannot serve the tree: a bind mount of any tree
        // directory shares the tree's device (#1226). systemd masks
        // `/run/credentials` in a sandboxed unit's namespace with a mode-000
        // directory, so its credential mounts are never resolvable.
        let may_hold_tree = match (
            std::str::from_utf8(major)
                .ok()
                .and_then(|value| value.parse::<u64>().ok()),
            std::str::from_utf8(minor)
                .ok()
                .and_then(|value| value.parse::<u64>().ok()),
        ) {
            (Some(major), Some(minor)) => tree.mount_device_may_hold_tree(major, minor),
            _ => true,
        };
        if options.is_empty() {
            return Err(malformed_proc_mount());
        }
        let mut optional_fields = 0_usize;
        loop {
            let field = fields.next().ok_or_else(malformed_proc_mount)?;
            if field == b"-" {
                break;
            }
            optional_fields = optional_fields
                .checked_add(1)
                .ok_or_else(malformed_proc_mount)?;
            if optional_fields > 64 {
                return Err(malformed_proc_mount());
            }
        }
        let filesystem_type = fields.next().ok_or_else(malformed_proc_mount)?;
        let mount_source = fields.next().ok_or_else(malformed_proc_mount)?;
        let super_options = fields.next().ok_or_else(malformed_proc_mount)?;
        if filesystem_type.is_empty()
            || mount_source.is_empty()
            || super_options.is_empty()
            || fields.next().is_some()
        {
            return Err(malformed_proc_mount());
        }
        // Both path fields are decoded and validated. The mountpoint reached
        // through `/proc/<pid>/root` is the kernel-visible identity of the
        // mounted root, including bind mounts of the quarantined directory.
        let root = decode_proc_mount_path(root)?;
        let mountpoint = decode_proc_mount_path(mountpoint)?;
        if mount_path_lexically_names_tree(&root, tree)
            || mount_path_lexically_names_tree(&mountpoint, tree)
        {
            observation.holder = true;
            continue;
        }
        // An autofs record is only the trigger directory of an automount: it
        // holds no files, and a filesystem mounted through it has a record of
        // its own. Resolving it would start the mount and block this proof
        // (and the repository lock above it) until the mount settles, 90 s per
        // attempt for an absent disk (#1117), so it is never resolved.
        if filesystem_type == b"autofs" {
            continue;
        }
        match process_namespace_mount_path_metadata(process_root, &mountpoint, "mountpoint")? {
            NamespaceMountPathMetadata::Present(mount_target) => {
                if tree.contains_identity(mount_target.device, mount_target.inode) {
                    observation.holder = true;
                }
            }
            NamespaceMountPathMetadata::PermissionDenied => {
                observation.resolution_permission_denied |= may_hold_tree;
            }
            NamespaceMountPathMetadata::NotFound => {
                return Err(crate::error::DaemonError::Process(
                    "quarantine holder mountpoint disappeared".into(),
                ));
            }
        }
        // `root` is relative to the mounted filesystem and is not guaranteed
        // to have a namespace-visible pathname. Resolve it when it does; the
        // mountpoint identity above remains the authoritative mounted-root
        // proof for ordinary and bind mounts.
        match process_namespace_mount_path_metadata(process_root, &root, "mount root") {
            Ok(NamespaceMountPathMetadata::Present(source_root)) => {
                if tree.contains_identity(source_root.device, source_root.inode) {
                    observation.holder = true;
                }
            }
            Ok(NamespaceMountPathMetadata::PermissionDenied) => {
                observation.resolution_permission_denied |= may_hold_tree;
            }
            Ok(NamespaceMountPathMetadata::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(observation)
}

fn validate_proc_mount_decimal(value: &[u8]) -> crate::error::Result<()> {
    if value.is_empty()
        || value.len() > 20
        || !value.iter().all(u8::is_ascii_digit)
        || std::str::from_utf8(value)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .is_none()
    {
        return Err(malformed_proc_mount());
    }
    Ok(())
}

fn mount_path_lexically_names_tree(path: &[u8], tree: &dyn QuarantineHolderTarget) -> bool {
    let path = Path::new(std::ffi::OsStr::from_bytes(path));
    tree.names_path(path)
}

enum NamespaceMountPathMetadata {
    Present(NamespacePathIdentity),
    PermissionDenied,
    NotFound,
}

/// The device and inode of a path reached through `/proc/<pid>/root`.
#[derive(Clone, Copy, Debug)]
struct NamespacePathIdentity {
    device: u64,
    inode: u64,
}

/// Stats `path` (following symlinks) without triggering an automount of its
/// final component. `std::fs::metadata` uses `statx` without
/// `AT_NO_AUTOMOUNT`, so stat-ing an untriggered automount point starts the
/// mount and blocks until it settles (#1117). With the flag an untriggered
/// automount point reports its own trigger directory, and a mounted one
/// reports the mounted root as before.
fn namespace_path_identity(path: &Path) -> std::io::Result<NamespacePathIdentity> {
    #[cfg(target_os = "linux")]
    let flags = nix::fcntl::AtFlags::AT_NO_AUTOMOUNT;
    #[cfg(not(target_os = "linux"))]
    let flags = nix::fcntl::AtFlags::empty();
    let stat =
        nix::sys::stat::fstatat(nix::fcntl::AT_FDCWD, path, flags).map_err(std::io::Error::from)?;
    Ok(NamespacePathIdentity {
        device: stat.st_dev as u64,
        inode: stat.st_ino,
    })
}

fn process_namespace_mount_path_metadata(
    process_root: &Path,
    absolute: &[u8],
    label: &str,
) -> crate::error::Result<NamespaceMountPathMetadata> {
    let relative = absolute.strip_prefix(b"/").ok_or_else(|| {
        crate::error::DaemonError::Process(format!("quarantine holder {label} is not absolute"))
    })?;
    let relative = Path::new(&OsString::from_vec(relative.to_vec())).to_path_buf();
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(crate::error::DaemonError::Process(format!(
            "quarantine holder {label} is not normalized"
        )));
    }
    match namespace_path_identity(&process_root.join("root").join(relative)) {
        Ok(identity) => Ok(NamespaceMountPathMetadata::Present(identity)),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Ok(NamespaceMountPathMetadata::PermissionDenied)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(NamespaceMountPathMetadata::NotFound)
        }
        Err(error) => Err(crate::error::DaemonError::Process(format!(
            "quarantine holder {label} identity failed: {error}"
        ))),
    }
}

fn process_namespace_path_metadata(
    process_root: &Path,
    absolute: &[u8],
    label: &str,
) -> crate::error::Result<NamespacePathIdentity> {
    let relative = absolute.strip_prefix(b"/").ok_or_else(|| {
        crate::error::DaemonError::Process(format!("quarantine holder {label} is not absolute"))
    })?;
    let relative = Path::new(&OsString::from_vec(relative.to_vec())).to_path_buf();
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(crate::error::DaemonError::Process(format!(
            "quarantine holder {label} is not normalized"
        )));
    }
    namespace_path_identity(&process_root.join("root").join(relative)).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine holder {label} identity failed: {error}"
        ))
    })
}

fn malformed_proc_mount() -> crate::error::DaemonError {
    crate::error::DaemonError::Process("quarantine holder mount record is malformed".into())
}

fn decode_proc_mount_path(encoded: &[u8]) -> crate::error::Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0_usize;
    while index < encoded.len() {
        if encoded[index] != b'\\' {
            decoded.push(encoded[index]);
            index += 1;
            continue;
        }
        let escape = encoded.get(index + 1..index + 4).ok_or_else(|| {
            crate::error::DaemonError::Process(
                "quarantine holder mount path has a truncated escape".into(),
            )
        })?;
        let value = match escape {
            b"040" => b' ',
            b"011" => b'\t',
            b"012" => b'\n',
            b"134" => b'\\',
            _ => {
                return Err(crate::error::DaemonError::Process(
                    "quarantine holder mount path has an unsupported escape".into(),
                ));
            }
        };
        decoded.push(value);
        index += 4;
    }
    Ok(decoded)
}

#[cfg(target_os = "linux")]
fn scan_startup_process_inventory(
    proc_root: &Path,
    self_pid: i32,
    self_uid: u32,
    deadline: StdInstant,
) -> crate::error::Result<StartupProcessInventory> {
    let entries = std::fs::read_dir(proc_root).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "startup provider /proc enumeration failed: {error}"
        ))
    })?;
    let mut processes = Vec::new();
    let mut session_ids = HashSet::new();
    let mut invocation_ids = HashSet::new();
    let mut stamp_token_count = 0_usize;
    let mut entry_count = 0_usize;
    for entry in entries {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        entry_count = entry_count.checked_add(1).ok_or_else(|| {
            crate::error::DaemonError::Process(
                "startup provider /proc entry count overflowed".into(),
            )
        })?;
        if entry_count > STARTUP_ORPHAN_PROC_ENTRY_MAX {
            return Err(crate::error::DaemonError::Process(
                "startup provider /proc entry bound exceeded".into(),
            ));
        }
        let entry = entry.map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "startup provider /proc entry failed: {error}"
            ))
        })?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|value| value.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider process identity failed for pid {pid}: {error}"
                )));
            }
        };
        if metadata.uid() != self_uid {
            continue;
        }
        let Some((start_time, state)) = read_proc_start_identity(proc_root, pid)? else {
            continue;
        };
        // A zombie (or already-dead task) cannot execute against a settlement
        // root and often exposes an unreadable empty environ.
        if matches!(state, b'Z' | b'X' | b'x') {
            continue;
        }
        let environ_path = proc_root.join(pid.to_string()).join("environ");
        let environ = match read_bounded_proc_file(&environ_path, STARTUP_ORPHAN_ENV_MAX_BYTES) {
            Ok(Some(environ)) => environ,
            Ok(None) => {
                tracing::debug!(
                    pid,
                    "startup provider process disappeared before environ proof"
                );
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::debug!(pid, %error, "startup provider environ is unreadable; skipping unproven process");
                continue;
            }
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider environ read failed for pid {pid}: {error}"
                )));
            }
        };
        let stamps = parse_startup_stamp_observation(&environ)?;
        if stamps.is_empty() {
            continue;
        }
        stamp_token_count = stamp_token_count
            .checked_add(stamps.token_count()?)
            .ok_or_else(|| {
                crate::error::DaemonError::Process(
                    "startup provider stamp tuple count overflowed".into(),
                )
            })?;
        if stamp_token_count > STARTUP_ORPHAN_STAMP_TUPLE_MAX {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider stamp tuple bound exceeded at pid {pid} ({STARTUP_ORPHAN_STAMP_TUPLE_MAX})"
            )));
        }
        if processes.len() >= STARTUP_ORPHAN_STAMP_TUPLE_MAX {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider stamped-process bound exceeded at pid {pid} ({STARTUP_ORPHAN_STAMP_TUPLE_MAX})"
            )));
        }
        for session_id in &stamps.session.canonical_values {
            session_ids.insert(*session_id);
        }
        for invocation_id in &stamps.invocation.canonical_values {
            invocation_ids.insert(*invocation_id);
        }
        if session_ids.len() > STARTUP_ORPHAN_STAMP_TUPLE_MAX
            || invocation_ids.len() > STARTUP_ORPHAN_STAMP_TUPLE_MAX
        {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider canonical identity bound exceeded at pid {pid} ({STARTUP_ORPHAN_STAMP_TUPLE_MAX})"
            )));
        }
        processes.push(StartupObservedProcess {
            pid,
            start_time,
            stamps,
        });
    }
    Ok(StartupProcessInventory {
        processes,
        session_ids,
        invocation_ids,
    })
}

#[cfg(target_os = "linux")]
fn kill_startup_provider_orphans(
    proc_root: &Path,
    observed: Vec<StartupOrphanIdentity>,
    ownership: &StartupProcessOwnership,
    overall_deadline: StdInstant,
) -> crate::error::Result<usize> {
    let mut signaled = Vec::new();
    for identity in observed {
        if StdInstant::now() >= overall_deadline {
            return Err(crate::error::DaemonError::Process(
                "startup provider inventory exceeded its deadline".into(),
            ));
        }
        let Some(pid) = rustix::process::Pid::from_raw(identity.pid) else {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider observed invalid pid {}",
                identity.pid
            )));
        };
        // Pin the kernel process identity before the final start-time and
        // environment proof. A later numeric-PID reuse cannot redirect the
        // signal sent through this descriptor.
        let pidfd = match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
            Ok(pidfd) => pidfd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider pidfd_open failed for pid {}: {error}",
                    identity.pid
                )));
            }
        };
        let Some((current_start_time, _)) = read_proc_start_identity(proc_root, identity.pid)?
        else {
            continue;
        };
        if current_start_time != identity.start_time {
            continue;
        }
        let environ_path = proc_root.join(identity.pid.to_string()).join("environ");
        let environ = match read_bounded_proc_file(&environ_path, STARTUP_ORPHAN_ENV_MAX_BYTES) {
            Ok(Some(environ)) => environ,
            Ok(None) => {
                tracing::debug!(
                    pid = identity.pid,
                    "startup provider process disappeared before final environ proof"
                );
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::debug!(pid = identity.pid, %error, "startup provider final environ is unreadable; skipping unproven process");
                continue;
            }
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider pre-kill environ failed for pid {}: {error}",
                    identity.pid
                )));
            }
        };
        let stamps = parse_startup_stamp_observation(&environ)?
            .authorized_exact_stamp(identity.pid, ownership)?;
        if stamps.as_ref() != Some(&identity.stamps) {
            return Err(crate::error::DaemonError::Process(format!(
                "startup provider process {} changed exact ownership tuple before kill",
                identity.pid
            )));
        }
        let Some((final_start_time, final_state)) =
            read_proc_start_identity(proc_root, identity.pid)?
        else {
            continue;
        };
        if final_start_time != identity.start_time || matches!(final_state, b'Z' | b'X' | b'x') {
            continue;
        }
        // #1227: name every process this /proc scan kills, and why.
        let target = rsid_core::process_control::SignalTarget::describe(identity.pid);
        // #9522, #9517, #9526: never signal a process inside an old-harness
        // unit even if an environment stamp were ever copied or forged into it.
        // Under `cfg(test)` only (this crate's own unit tests, never any built
        // binary or downstream crate), allow `self_unit` (still refusing the
        // old daemon unit and every other old-harness unit) because hub test
        // jobs run inside an old-harness job unit and `StartupReaperFixture`
        // spawns dummy children in the test runner's own cgroup.
        #[cfg(not(test))]
        if target
            .unit
            .as_deref()
            .is_some_and(rsi_common::identity::old_harness::owns_unit)
        {
            return Err(crate::error::DaemonError::Process(format!(
                "refusing to signal pid {} inside old-harness unit {:?}",
                identity.pid, target.unit
            )));
        }
        #[cfg(test)]
        {
            let self_unit = i32::try_from(std::process::id())
                .ok()
                .and_then(|pid| rsid_core::process_control::SignalTarget::describe(pid).unit);
            if let Some(unit) = target.unit.as_deref()
                && rsi_common::identity::old_harness::owns_unit(unit)
                && (unit == rsi_common::identity::old_harness::DAEMON_UNIT
                    || self_unit.as_deref() != Some(unit))
            {
                return Err(crate::error::DaemonError::Process(format!(
                    "refusing to signal pid {} inside old-harness unit {:?}",
                    identity.pid, target.unit
                )));
            }
        }
        let reason = format!(
            "orphan stamped with session {} (invocation {})",
            identity
                .stamps
                .session_id
                .map_or_else(|| "-".to_string(), |id| id.to_string()),
            identity
                .stamps
                .invocation_id
                .map_or_else(|| "-".to_string(), |id| id.to_string()),
        );
        let record = rsid_core::process_control::SignalRecord {
            pid: identity.pid,
            pgid: None,
            signal: "SIGKILL",
            reason: &reason,
            target: &target,
        };
        let sent = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::KILL);
        rsid_core::process_control::log_signal(
            &record,
            std::panic::Location::caller(),
            &match &sent {
                Ok(()) => "sent".to_string(),
                Err(error) => format!("failed: {error}"),
            },
        );
        match sent {
            Ok(()) => signaled.push(identity),
            Err(rustix::io::Errno::SRCH) => {}
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "startup provider pidfd SIGKILL failed for pid {}: {error}",
                    identity.pid
                )));
            }
        }
    }

    let reaped = signaled.len();
    let deadline = std::cmp::min(
        StdInstant::now() + STARTUP_ORPHAN_POST_KILL_GRACE,
        overall_deadline,
    );
    let mut pending = signaled;
    while !pending.is_empty() && StdInstant::now() < deadline {
        let mut still_live = Vec::new();
        for identity in pending {
            match read_proc_start_identity(proc_root, identity.pid)? {
                None => {}
                Some((start_time, _)) if start_time != identity.start_time => {}
                Some((_, state)) if matches!(state, b'Z' | b'X' | b'x') => {}
                Some(_) => still_live.push(identity),
            }
        }
        pending = still_live;
        if !pending.is_empty() {
            std::thread::sleep(STARTUP_ORPHAN_POST_KILL_POLL);
        }
    }
    if let Some(identity) = pending.first() {
        return Err(crate::error::DaemonError::Process(format!(
            "startup provider orphan remained live after SIGKILL for pid {}",
            identity.pid
        )));
    }
    Ok(reaped)
}

#[allow(dead_code)]
#[cfg(not(target_os = "linux"))]
fn kill_startup_provider_orphans(
    _proc_root: &Path,
    _observed: Vec<StartupOrphanIdentity>,
    _ownership: &StartupProcessOwnership,
    _overall_deadline: StdInstant,
) -> crate::error::Result<usize> {
    Err(crate::error::DaemonError::Process(
        "provider_cohort_recovery_held: identity-safe signaling unsupported on this platform"
            .into(),
    ))
}

fn read_bounded_proc_file(path: &Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    let Some(file) = normalize_proc_open(File::open(path))? else {
        return Ok(None);
    };
    read_bounded_proc_reader(file, max_bytes)
}

fn normalize_proc_open<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(error) if proc_task_disappeared(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn proc_task_disappeared(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
        || (cfg!(target_os = "linux") && error.raw_os_error() == Some(nix::libc::ESRCH))
}

fn read_bounded_proc_reader(
    reader: impl Read,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    match reader
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
    {
        Ok(_) => {}
        // Linux procfs may report either ENOENT or ESRCH when a task exits
        // during open/read. Both mean the inventory entry disappeared, not
        // that an unknown live process escaped the ownership proof.
        Err(error) if proc_task_disappeared(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bounded /proc field exceeds byte limit",
        ));
    }
    Ok(Some(bytes))
}

fn read_proc_start_identity(proc_root: &Path, pid: i32) -> crate::error::Result<Option<(u64, u8)>> {
    let Some(stat) = read_bounded_proc_file(
        &proc_root.join(pid.to_string()).join("stat"),
        STARTUP_ORPHAN_STAT_MAX_BYTES,
    )
    .map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat read failed for pid {pid}: {error}"
        ))
    })?
    else {
        return Ok(None);
    };
    let stat = std::str::from_utf8(&stat).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat is not UTF-8 for pid {pid}: {error}"
        ))
    })?;
    let tail = stat
        .rsplit_once(") ")
        .map(|(_, tail)| tail)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat is malformed for pid {pid}"
            ))
        })?;
    let fields = tail.split_whitespace().collect::<Vec<_>>();
    let state = fields
        .first()
        .and_then(|field| field.as_bytes().first())
        .copied()
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat state is missing for pid {pid}"
            ))
        })?;
    let start_time = fields
        .get(19)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat start time is missing for pid {pid}"
            ))
        })?
        .parse::<u64>()
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat start time is invalid for pid {pid}: {error}"
            ))
        })?;
    Ok(Some((start_time, state)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PortalFuseMountHelperObservation {
    helper_start_time: u64,
    helper_directory_device: u64,
    helper_directory_inode: u64,
    parent_pid: i32,
    parent_start_time: u64,
    parent_directory_device: u64,
    parent_directory_inode: u64,
    manager_pid: i32,
    manager_start_time: u64,
    manager_directory_device: u64,
    manager_directory_inode: u64,
    portal_binary_device: u64,
    portal_binary_inode: u64,
}

#[derive(Clone, Copy)]
struct PortalTrustBaseline<'a> {
    privileged_uid: u32,
    portal_executable: &'a Path,
}

impl PortalTrustBaseline<'static> {
    fn production() -> Self {
        Self {
            privileged_uid: 0,
            portal_executable: Path::new(PORTAL_EXECUTABLE),
        }
    }
}

fn observe_exact_portal_fuse_mount_helper(
    proc_root: &Path,
    pid: i32,
    uid: u32,
    baseline: PortalTrustBaseline<'_>,
) -> crate::error::Result<Option<PortalFuseMountHelperObservation>> {
    // The helper is setuid-root, so the user's daemon cannot dereference its
    // `/proc/<pid>/exe`. Bind it instead to exact root-effective credentials,
    // byte-exact argv/cgroup, and the root-owned executable identity of its
    // authenticated document-portal parent and systemd --user ancestor.
    let Some((comm, parent_pid)) = read_proc_comm_and_parent(proc_root, pid)? else {
        return Ok(None);
    };
    if comm != "fusermount3" || parent_pid <= 1 {
        return Ok(None);
    }
    let process_root = proc_root.join(pid.to_string());
    let helper_metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == baseline.privileged_uid =>
        {
            metadata
        }
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine portal mount-helper identity failed for pid {pid}: {error}"
            )));
        }
    };
    let Some((helper_start_time, helper_state)) = read_proc_start_identity(proc_root, pid)? else {
        return Ok(None);
    };
    if matches!(helper_state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }
    let Some(helper_status) =
        read_quarantine_task_status(&process_root, pid, pid, QUARANTINE_HOLDER_STATUS_MAX_BYTES)?
    else {
        return Ok(None);
    };
    if helper_status.pid != pid
        || helper_status.tgid != pid
        || !portal_fuse_mount_helper_credentials_are_exact(
            helper_status.credentials,
            uid,
            baseline.privileged_uid,
        )
        || !process_has_exact_cgroup(
            proc_root,
            pid,
            &portal_service_cgroup(uid),
            "portal mount-helper",
        )?
        || !process_has_exact_cmdline(
            proc_root,
            pid,
            &portal_fuse_mount_helper_cmdline(uid),
            "portal mount-helper",
        )?
    {
        return Ok(None);
    }

    let Some(parent) = observe_exact_document_portal(proc_root, parent_pid, uid, baseline)? else {
        return Ok(None);
    };
    Ok(Some(PortalFuseMountHelperObservation {
        helper_start_time,
        helper_directory_device: helper_metadata.dev(),
        helper_directory_inode: helper_metadata.ino(),
        parent_pid,
        parent_start_time: parent.start_time,
        parent_directory_device: parent.directory_device,
        parent_directory_inode: parent.directory_inode,
        manager_pid: parent.manager_pid,
        manager_start_time: parent.manager_start_time,
        manager_directory_device: parent.manager_directory_device,
        manager_directory_inode: parent.manager_directory_inode,
        portal_binary_device: parent.binary_device,
        portal_binary_inode: parent.binary_inode,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DocumentPortalObservation {
    start_time: u64,
    directory_device: u64,
    directory_inode: u64,
    manager_pid: i32,
    manager_start_time: u64,
    manager_directory_device: u64,
    manager_directory_inode: u64,
    binary_device: u64,
    binary_inode: u64,
}

fn observe_exact_document_portal(
    proc_root: &Path,
    pid: i32,
    uid: u32,
    baseline: PortalTrustBaseline<'_>,
) -> crate::error::Result<Option<DocumentPortalObservation>> {
    let Some((comm, manager_pid)) = read_proc_comm_and_parent(proc_root, pid)? else {
        return Ok(None);
    };
    if comm != "xdg-document-po" || manager_pid <= 1 {
        return Ok(None);
    }
    let process_root = proc_root.join(pid.to_string());
    let metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata)
            if metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.uid() == uid =>
        {
            metadata
        }
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine document-portal identity failed for pid {pid}: {error}"
            )));
        }
    };
    let Some((start_time, state)) = read_proc_start_identity(proc_root, pid)? else {
        return Ok(None);
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }
    let Some(status) =
        read_quarantine_task_status(&process_root, pid, pid, QUARANTINE_HOLDER_STATUS_MAX_BYTES)?
    else {
        return Ok(None);
    };
    let ordinary_credentials = ProcTaskCredentials {
        real: uid,
        effective: uid,
        saved: uid,
        filesystem: uid,
    };
    if status.pid != pid
        || status.tgid != pid
        || status.credentials != ordinary_credentials
        || !process_has_exact_cgroup(
            proc_root,
            pid,
            &portal_service_cgroup(uid),
            "document portal",
        )?
        || !process_has_exact_cmdline(
            proc_root,
            pid,
            &nul_terminated_path(baseline.portal_executable),
            "document portal",
        )?
    {
        return Ok(None);
    }
    let Some((binary_device, binary_inode)) =
        exact_document_portal_binary(proc_root, pid, baseline)?
    else {
        return Ok(None);
    };
    let Some(manager) = authenticate_trusted_platform_process(proc_root, manager_pid, uid)? else {
        return Ok(None);
    };
    if manager.class != TrustedPlatformProcessClass::SystemdUserManager {
        return Ok(None);
    }
    Ok(Some(DocumentPortalObservation {
        start_time,
        directory_device: metadata.dev(),
        directory_inode: metadata.ino(),
        manager_pid,
        manager_start_time: manager.start_time,
        manager_directory_device: manager.directory_device,
        manager_directory_inode: manager.directory_inode,
        binary_device,
        binary_inode,
    }))
}

fn exact_document_portal_binary(
    proc_root: &Path,
    pid: i32,
    baseline: PortalTrustBaseline<'_>,
) -> crate::error::Result<Option<(u64, u64)>> {
    let expected = match std::fs::canonicalize(baseline.portal_executable) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine document-portal executable baseline failed: {error}"
            )));
        }
    };
    let observed = match std::fs::canonicalize(proc_root.join(pid.to_string()).join("exe")) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine document-portal executable identity failed for pid {pid}: {error}"
            )));
        }
    };
    if observed != expected {
        return Ok(None);
    }
    let metadata = std::fs::metadata(&expected).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine document-portal executable metadata failed: {error}"
        ))
    })?;
    if !metadata.is_file()
        || metadata.uid() != baseline.privileged_uid
        || metadata.mode() & 0o022 != 0
    {
        return Ok(None);
    }
    Ok(Some((metadata.dev(), metadata.ino())))
}

fn portal_service_cgroup(uid: u32) -> String {
    format!(
        "0::/user.slice/user-{uid}.slice/user@{uid}.service/session.slice/xdg-document-portal.service"
    )
}

fn portal_fuse_mount_helper_cmdline(uid: u32) -> Vec<u8> {
    format!(
        "fusermount3\0-o\0rw,nosuid,nodev,fsname=portal,auto_unmount,subtype=portal\0--\0/run/user/{uid}/doc\0"
    )
    .into_bytes()
}

fn nul_terminated_path(path: &Path) -> Vec<u8> {
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn portal_fuse_mount_helper_credentials_are_exact(
    credentials: ProcTaskCredentials,
    uid: u32,
    privileged_uid: u32,
) -> bool {
    credentials
        == (ProcTaskCredentials {
            real: uid,
            effective: privileged_uid,
            saved: privileged_uid,
            filesystem: privileged_uid,
        })
}

fn process_has_exact_cmdline(
    proc_root: &Path,
    pid: i32,
    expected: &[u8],
    label: &str,
) -> crate::error::Result<bool> {
    let cmdline = match read_bounded_proc_file(
        &proc_root.join(pid.to_string()).join("cmdline"),
        QUARANTINE_PLATFORM_CMDLINE_MAX_BYTES,
    ) {
        Ok(Some(cmdline)) => cmdline,
        Ok(None) => {
            tracing::debug!(pid, label, "process disappeared before exact cmdline proof");
            return Ok(false);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::debug!(pid, label, %error, "process cmdline is unreadable; exact identity is unproven");
            return Ok(false);
        }
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine {label} command line failed for pid {pid}: {error}"
            )));
        }
    };
    Ok(cmdline == expected)
}

fn process_has_exact_cgroup(
    proc_root: &Path,
    pid: i32,
    expected: &str,
    label: &str,
) -> crate::error::Result<bool> {
    let Some(cgroup) = read_bounded_proc_file(
        &proc_root.join(pid.to_string()).join("cgroup"),
        STARTUP_ORPHAN_CGROUP_MAX_BYTES,
    )
    .map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine {label} cgroup failed for pid {pid}: {error}"
        ))
    })?
    else {
        return Ok(false);
    };
    let cgroup = std::str::from_utf8(&cgroup).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "quarantine {label} cgroup is not UTF-8 for pid {pid}: {error}"
        ))
    })?;
    let mut lines = cgroup.lines();
    Ok(lines.next() == Some(expected) && lines.next().is_none())
}

fn authenticate_portal_fuse_mount_helper(
    proc_root: &Path,
    pid: i32,
    uid: u32,
) -> crate::error::Result<Option<TrustedPlatformProcessIdentity>> {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some((privileged_uid, portal_executable)) =
        PORTAL_TRUST_BASELINE_TEST_OVERRIDE.with(|slot| slot.borrow().clone())
    {
        return authenticate_portal_fuse_mount_helper_at(
            proc_root,
            pid,
            uid,
            PortalTrustBaseline {
                privileged_uid,
                portal_executable: &portal_executable,
            },
        );
    }
    authenticate_portal_fuse_mount_helper_at(proc_root, pid, uid, PortalTrustBaseline::production())
}

// Test-only, thread-local replacement for the production portal trust
// baseline (privileged uid and portal executable path), so a bounded fake
// `/proc` fixture can drive the full holder proof without walking the host.
#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static PORTAL_TRUST_BASELINE_TEST_OVERRIDE: std::cell::RefCell<Option<(u32, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

fn authenticate_portal_fuse_mount_helper_at(
    proc_root: &Path,
    pid: i32,
    uid: u32,
    baseline: PortalTrustBaseline<'_>,
) -> crate::error::Result<Option<TrustedPlatformProcessIdentity>> {
    let Some(observed) = observe_exact_portal_fuse_mount_helper(proc_root, pid, uid, baseline)?
    else {
        return Ok(None);
    };
    if observe_exact_portal_fuse_mount_helper(proc_root, pid, uid, baseline)? != Some(observed) {
        return Ok(None);
    }
    Ok(Some(TrustedPlatformProcessIdentity {
        class: TrustedPlatformProcessClass::PortalFuseMountHelper,
        start_time: observed.helper_start_time,
        uid,
        parent_pid: observed.parent_pid,
        directory_device: observed.helper_directory_device,
        directory_inode: observed.helper_directory_inode,
        parent_start_time: Some(observed.parent_start_time),
        parent_directory_device: Some(observed.parent_directory_device),
        parent_directory_inode: Some(observed.parent_directory_inode),
        ancestor_pid: Some(observed.manager_pid),
        ancestor_start_time: Some(observed.manager_start_time),
        ancestor_directory_device: Some(observed.manager_directory_device),
        ancestor_directory_inode: Some(observed.manager_directory_inode),
        platform_binary_device: Some(observed.portal_binary_device),
        platform_binary_inode: Some(observed.portal_binary_inode),
    }))
}

/// One readable link of the OpenSSH privilege-separation chain, bound to the
/// root-owned listener through `/proc/<pid>/status` credentials (readable even
/// when the process is not).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SshdChainLink {
    pid: i32,
    parent_pid: i32,
    start_time: u64,
    directory_device: u64,
    directory_inode: u64,
}

fn observe_root_sshd_link(
    proc_root: &Path,
    pid: i32,
    privileged_uid: u32,
    expected_comm: &[&str],
) -> crate::error::Result<Option<SshdChainLink>> {
    if pid <= 1 {
        return Ok(None);
    }
    let Some((comm, parent_pid)) = read_proc_comm_and_parent(proc_root, pid)? else {
        return Ok(None);
    };
    if !expected_comm.contains(&comm.as_str()) {
        return Ok(None);
    }
    let process_root = proc_root.join(pid.to_string());
    let metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine sshd chain identity failed for pid {pid}: {error}"
            )));
        }
    };
    let Some((start_time, state)) = read_proc_start_identity(proc_root, pid)? else {
        return Ok(None);
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }
    let Some(status) =
        read_quarantine_task_status(&process_root, pid, pid, QUARANTINE_HOLDER_STATUS_MAX_BYTES)?
    else {
        return Ok(None);
    };
    let root_credentials = ProcTaskCredentials {
        real: privileged_uid,
        effective: privileged_uid,
        saved: privileged_uid,
        filesystem: privileged_uid,
    };
    if status.pid != pid || status.tgid != pid || status.credentials != root_credentials {
        return Ok(None);
    }
    Ok(Some(SshdChainLink {
        pid,
        parent_pid,
        start_time,
        directory_device: metadata.dev(),
        directory_inode: metadata.ino(),
    }))
}

/// Observe the strict sshd chain above a per-login `sshd-session` child: the
/// parent is a fully root-credentialed `sshd` or `sshd-session` (the
/// privileged monitor), and an `sshd-session` monitor is itself the child of a
/// fully root-credentialed `sshd` listener. Returns the parent and, when
/// present, the listener.
fn observe_sshd_parent_chain(
    proc_root: &Path,
    parent_pid: i32,
    privileged_uid: u32,
) -> crate::error::Result<Option<(SshdChainLink, Option<SshdChainLink>)>> {
    let Some(parent) = observe_root_sshd_link(
        proc_root,
        parent_pid,
        privileged_uid,
        &["sshd-session", "sshd"],
    )?
    else {
        return Ok(None);
    };
    let Some((parent_comm, _)) = read_proc_comm_and_parent(proc_root, parent_pid)? else {
        return Ok(None);
    };
    if parent_comm == "sshd" {
        return Ok(Some((parent, None)));
    }
    let Some(listener) =
        observe_root_sshd_link(proc_root, parent.parent_pid, privileged_uid, &["sshd"])?
    else {
        return Ok(None);
    };
    Ok(Some((parent, Some(listener))))
}

fn observe_sshd_session_process(
    proc_root: &Path,
    pid: i32,
    uid: u32,
    privileged_uid: u32,
) -> crate::error::Result<Option<(SshdChainLink, (SshdChainLink, Option<SshdChainLink>))>> {
    // The per-login child keeps the `sshd-session` comm; its argv title
    // (`sshd-session: <user>@pts/N`) is rewritable by the process and is not
    // trusted. Its readable status must show it is the unprivileged user (never
    // an elevated or root task), and its parent chain must be root-credentialed
    // `sshd`/`sshd-session`, which a same-UID process cannot forge.
    if privileged_uid == uid {
        return Ok(None);
    }
    let Some((comm, parent_pid)) = read_proc_comm_and_parent(proc_root, pid)? else {
        return Ok(None);
    };
    if comm != "sshd-session" || parent_pid <= 1 {
        return Ok(None);
    }
    let process_root = proc_root.join(pid.to_string());
    let metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata)
            if metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.uid() == uid =>
        {
            metadata
        }
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine sshd-session identity failed for pid {pid}: {error}"
            )));
        }
    };
    let Some((start_time, state)) = read_proc_start_identity(proc_root, pid)? else {
        return Ok(None);
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }
    let Some(status) =
        read_quarantine_task_status(&process_root, pid, pid, QUARANTINE_HOLDER_STATUS_MAX_BYTES)?
    else {
        return Ok(None);
    };
    let user_credentials = ProcTaskCredentials {
        real: uid,
        effective: uid,
        saved: uid,
        filesystem: uid,
    };
    if status.pid != pid || status.tgid != pid || status.credentials != user_credentials {
        return Ok(None);
    }
    let Some(chain) = observe_sshd_parent_chain(proc_root, parent_pid, privileged_uid)? else {
        return Ok(None);
    };
    let link = SshdChainLink {
        pid,
        parent_pid,
        start_time,
        directory_device: metadata.dev(),
        directory_inode: metadata.ino(),
    };
    Ok(Some((link, chain)))
}

/// Authenticate the per-login OpenSSH privilege-separated child
/// (`sshd-session: <user>@pts/N`). It cannot hold a quarantine tree, but its
/// `/proc` inventory is unreadable to the same-UID daemon, so without an
/// exemption every ssh login would refuse every archive. Identity is the exact
/// `sshd-session` comm, all-user credentials, and a fully root-credentialed
/// sshd/sshd-session parent chain, observed twice for stability.
fn authenticate_sshd_session_process(
    proc_root: &Path,
    pid: i32,
    uid: u32,
    privileged_uid: u32,
) -> crate::error::Result<Option<TrustedPlatformProcessIdentity>> {
    let Some(observed) = observe_sshd_session_process(proc_root, pid, uid, privileged_uid)? else {
        return Ok(None);
    };
    if observe_sshd_session_process(proc_root, pid, uid, privileged_uid)? != Some(observed) {
        return Ok(None);
    }
    let (link, (parent, listener)) = observed;
    Ok(Some(TrustedPlatformProcessIdentity {
        class: TrustedPlatformProcessClass::SshdSession,
        start_time: link.start_time,
        uid,
        parent_pid: link.parent_pid,
        directory_device: link.directory_device,
        directory_inode: link.directory_inode,
        parent_start_time: Some(parent.start_time),
        parent_directory_device: Some(parent.directory_device),
        parent_directory_inode: Some(parent.directory_inode),
        ancestor_pid: listener.map(|link| link.pid),
        ancestor_start_time: listener.map(|link| link.start_time),
        ancestor_directory_device: listener.map(|link| link.directory_device),
        ancestor_directory_inode: listener.map(|link| link.directory_inode),
        platform_binary_device: None,
        platform_binary_inode: None,
    }))
}

/// Authenticate the four narrow trusted platform classes admitted by the
/// quarantine policy. This does not prove that they hold no references:
/// manager FDSTORE/transient stdio/RootDirectory descriptors, sd-pam inherited
/// descriptors, the exact portal fusermount helper's privileged descriptors,
/// inotify/path watches, queued SCM_RIGHTS, and in-flight AIO/io_uring
/// references can remain unobservable. It only permits explicitly recorded
/// `PermissionDenied` inventory fields under the non-adversarial single-user
/// platform boundary.
///
/// The systemd user manager and its `(sd-pam)` are identified by the one shared
/// rule, [`rsid_core::user_manager_identity`] (#4491): the manager is the main
/// PID that PID 1 reports for `user@UID.service`, and sd-pam a never-executed
/// direct child of it. A name, a cgroup, a session lineage or adoption by PID 1
/// is writable by a same-UID process and proves nothing. This function then
/// pins that identity's incarnation (start time, process directory) so a
/// changed process is a drift, not a match.
fn authenticate_trusted_platform_process(
    proc_root: &Path,
    pid: i32,
    uid: u32,
) -> crate::error::Result<Option<TrustedPlatformProcessIdentity>> {
    if let Some(identity) = authenticate_portal_fuse_mount_helper(proc_root, pid, uid)? {
        return Ok(Some(identity));
    }
    if let Some(identity) = authenticate_sshd_session_process(proc_root, pid, uid, 0)? {
        return Ok(Some(identity));
    }
    let Some((comm, parent_pid)) = read_proc_comm_and_parent(proc_root, pid)? else {
        return Ok(None);
    };
    // Every other process is untrusted without asking the system manager.
    if !rsid_core::user_manager_identity::may_name_user_manager_process(&comm) {
        return Ok(None);
    }
    let class =
        match rsid_core::user_manager_identity::classify_user_manager_process(proc_root, pid, uid)
            .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "quarantine trusted-platform user manager identity failed for pid {pid}: {error}"
            ))
        })? {
            Some(rsid_core::user_manager_identity::UserManagerProcess::Manager) => {
                TrustedPlatformProcessClass::SystemdUserManager
            }
            Some(rsid_core::user_manager_identity::UserManagerProcess::SdPam) => {
                TrustedPlatformProcessClass::SystemdSdPam
            }
            None => return Ok(None),
        };
    let process_root = proc_root.join(pid.to_string());
    let metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata)
            if metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.uid() == uid =>
        {
            metadata
        }
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine trusted-platform identity failed for pid {pid}: {error}"
            )));
        }
    };
    let Some((start_time, state)) = read_proc_start_identity(proc_root, pid)? else {
        return Ok(None);
    };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }

    // sd-pam's parent is the manager the shared rule just identified; pin its
    // incarnation too.
    let mut parent_start_time = None;
    let mut parent_directory_device = None;
    let mut parent_directory_inode = None;
    if matches!(class, TrustedPlatformProcessClass::SystemdSdPam) {
        let parent_root = proc_root.join(parent_pid.to_string());
        let parent_metadata = match std::fs::symlink_metadata(&parent_root) {
            Ok(metadata)
                if metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && metadata.uid() == uid =>
            {
                metadata
            }
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine trusted-platform parent identity failed for pid {parent_pid}: {error}"
                )));
            }
        };
        let Some((observed_parent_start, observed_parent_state)) =
            read_proc_start_identity(proc_root, parent_pid)?
        else {
            return Ok(None);
        };
        if matches!(observed_parent_state, b'Z' | b'X' | b'x') {
            return Ok(None);
        }
        parent_start_time = Some(observed_parent_start);
        parent_directory_device = Some(parent_metadata.dev());
        parent_directory_inode = Some(parent_metadata.ino());
    }

    let Some((current_start_time, current_state)) = read_proc_start_identity(proc_root, pid)?
    else {
        return Ok(None);
    };
    let current_metadata = match std::fs::symlink_metadata(&process_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(crate::error::DaemonError::Process(format!(
                "quarantine trusted-platform identity revalidation failed for pid {pid}: {error}"
            )));
        }
    };
    if current_start_time != start_time
        || matches!(current_state, b'Z' | b'X' | b'x')
        || current_metadata.uid() != uid
        || current_metadata.dev() != metadata.dev()
        || current_metadata.ino() != metadata.ino()
        || read_proc_comm_and_parent(proc_root, pid)? != Some((comm.clone(), parent_pid))
    {
        return Ok(None);
    }
    if let Some(expected_parent_start) = parent_start_time {
        let parent_root = proc_root.join(parent_pid.to_string());
        let Some((current_parent_start, current_parent_state)) =
            read_proc_start_identity(proc_root, parent_pid)?
        else {
            return Ok(None);
        };
        let current_parent_metadata = match std::fs::symlink_metadata(&parent_root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(crate::error::DaemonError::Process(format!(
                    "quarantine trusted-platform parent revalidation failed for pid {parent_pid}: {error}"
                )));
            }
        };
        if current_parent_start != expected_parent_start
            || matches!(current_parent_state, b'Z' | b'X' | b'x')
            || current_parent_metadata.uid() != uid
            || Some(current_parent_metadata.dev()) != parent_directory_device
            || Some(current_parent_metadata.ino()) != parent_directory_inode
        {
            return Ok(None);
        }
    }
    Ok(Some(TrustedPlatformProcessIdentity {
        class,
        start_time,
        uid,
        parent_pid,
        directory_device: metadata.dev(),
        directory_inode: metadata.ino(),
        parent_start_time,
        parent_directory_device,
        parent_directory_inode,
        ancestor_pid: None,
        ancestor_start_time: None,
        ancestor_directory_device: None,
        ancestor_directory_inode: None,
        platform_binary_device: None,
        platform_binary_inode: None,
    }))
}

fn read_proc_comm_and_parent(
    proc_root: &Path,
    pid: i32,
) -> crate::error::Result<Option<(String, i32)>> {
    let Some(stat) = read_bounded_proc_file(
        &proc_root.join(pid.to_string()).join("stat"),
        STARTUP_ORPHAN_STAT_MAX_BYTES,
    )
    .map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat read failed for pid {pid}: {error}"
        ))
    })?
    else {
        return Ok(None);
    };
    let stat = std::str::from_utf8(&stat).map_err(|error| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat is not UTF-8 for pid {pid}: {error}"
        ))
    })?;
    let open = stat.find('(').ok_or_else(|| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat comm is missing for pid {pid}"
        ))
    })?;
    let (head, tail) = stat.rsplit_once(") ").ok_or_else(|| {
        crate::error::DaemonError::Process(format!(
            "startup provider stat is malformed for pid {pid}"
        ))
    })?;
    let comm = head
        .get(open + 1..)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat comm is malformed for pid {pid}"
            ))
        })?
        .to_string();
    let parent_pid = tail
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat parent is missing for pid {pid}"
            ))
        })?
        .parse::<i32>()
        .map_err(|error| {
            crate::error::DaemonError::Process(format!(
                "startup provider stat parent is invalid for pid {pid}: {error}"
            ))
        })?;
    Ok(Some((comm, parent_pid)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(target_os = "linux")]
    use std::path::PathBuf;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn offline_attestation_is_unsupported_without_touching_state_on_non_macos() {
        let fixture = crate::test_support::disk_backed_tempdir("unsupported-attestation");
        let receipt = fixture.path().join("review.json");
        for legacy in [None, Some(Uuid::new_v4())] {
            for confirm in [None, Some("sha256:unused")] {
                let error = attest_recovery_absent(&receipt, confirm, confirm.is_some(), legacy)
                    .unwrap_err();
                assert!(
                    matches!(error, crate::error::DaemonError::Process(ref reason)
                    if reason == "unsupported_on_platform")
                );
                assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 0);
            }
        }
    }

    impl QuarantineHolderProof {
        #[cfg(target_os = "linux")]
        pub(super) fn exempted_unreadable_pids(&self) -> &[i32] {
            &self.exempted_unreadable_pids
        }

        /// Uninspectable tasks skipped because they run as another uid (#2816).
        #[cfg(target_os = "linux")]
        const fn foreign_credential_skips(&self) -> u32 {
            self.foreign_credential_skips
        }
    }

    struct VanishedProcReader(i32);

    impl Read for VanishedProcReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(self.0))
        }
    }

    #[test]
    fn quarantine_holder_measured_deadline_scales_and_respects_ceiling() {
        let limits = QuarantineHolderScanLimits::default();
        assert_eq!(
            quarantine_holder_measured_budget(Duration::from_millis(1), limits),
            Duration::from_secs(10)
        );
        assert_eq!(
            quarantine_holder_measured_budget(Duration::from_millis(6200), limits),
            Duration::from_millis(24800)
        );
        assert_eq!(
            quarantine_holder_measured_budget(Duration::from_secs(50), limits),
            Duration::from_secs(60)
        );
        let locked = QuarantineHolderScanLimits {
            total_deadline: Duration::from_secs(3),
            ..limits
        };
        assert_eq!(
            quarantine_holder_measured_budget(Duration::from_secs(2), locked),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn bounded_proc_open_and_reader_treat_task_disappearance_as_absent() {
        let enoent = io::Error::from_raw_os_error(nix::libc::ENOENT);
        assert!(
            normalize_proc_open::<File>(Err(enoent))
                .expect("missing proc entry")
                .is_none()
        );
        assert_eq!(
            read_bounded_proc_reader(VanishedProcReader(nix::libc::ENOENT), 16)
                .expect("missing proc reader"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bounded_proc_open_and_reader_treat_esrch_as_absent() {
        let esrch = io::Error::from_raw_os_error(nix::libc::ESRCH);
        assert!(
            normalize_proc_open::<File>(Err(esrch))
                .expect("proc open must recognize ESRCH as task disappearance")
                .is_none()
        );
        assert_eq!(
            read_bounded_proc_reader(VanishedProcReader(nix::libc::ESRCH), 16)
                .expect("a vanished Linux proc task is an absent inventory entry"),
            None
        );
    }

    #[test]
    fn bounded_proc_open_and_reader_preserve_inventory_errors() {
        #[cfg(target_os = "linux")]
        let errors = [nix::libc::EACCES, nix::libc::EIO];
        // ESRCH is only recognized as disappearance for Linux procfs. Other
        // targets must preserve the error rather than invent a process proof.
        #[cfg(not(target_os = "linux"))]
        let errors = [nix::libc::EACCES, nix::libc::EIO, nix::libc::ESRCH];
        for errno in errors {
            assert_eq!(
                normalize_proc_open::<File>(Err(io::Error::from_raw_os_error(errno)))
                    .expect_err("inventory open failure must propagate")
                    .raw_os_error(),
                Some(errno)
            );
            assert_eq!(
                read_bounded_proc_reader(VanishedProcReader(errno), 16)
                    .expect_err("inventory read failure must propagate")
                    .raw_os_error(),
                Some(errno)
            );
        }
    }

    /// A platform stat as the hub's kernel writes it (#4478): `(sd-pam)` never
    /// executed (`PF_FORKNOEXEC` set, flags 0x400140); every other process
    /// has (0x400100).
    #[cfg(target_os = "linux")]
    fn write_fake_platform_stat(
        process_root: &Path,
        pid: i32,
        comm: &str,
        parent_pid: i32,
        start_time: u64,
    ) {
        let flags = if comm == "(sd-pam)" {
            0x0040_0140
        } else {
            0x0040_0100
        };
        write_fake_platform_stat_with_flags(process_root, pid, comm, parent_pid, start_time, flags);
    }

    #[cfg(target_os = "linux")]
    fn write_fake_platform_stat_with_flags(
        process_root: &Path,
        pid: i32,
        comm: &str,
        parent_pid: i32,
        start_time: u64,
        flags: u64,
    ) {
        let mut fields = vec!["0".to_string(); 20];
        fields[0] = "S".into();
        fields[1] = parent_pid.to_string();
        fields[2] = pid.to_string();
        fields[3] = pid.to_string();
        fields[6] = flags.to_string();
        fields[19] = start_time.to_string();
        std::fs::write(
            process_root.join("stat"),
            format!("{pid} ({comm}) {}\n", fields.join(" ")),
        )
        .expect("write fake platform stat");
        // The shared user-manager rule reads both processes' uids; a fixture
        // that wrote its own status keeps it.
        if rsid_core::user_manager_identity::may_name_user_manager_process(comm)
            && !process_root.join("status").exists()
        {
            let uid = std::fs::metadata(process_root)
                .expect("fake platform process owner")
                .uid();
            write_fake_platform_status(process_root, pid, uid, uid);
        }
    }

    /// What PID 1 reports as `user@UID.service`'s main PID for this fixture
    /// `/proc` (#4491).
    #[cfg(target_os = "linux")]
    fn set_fake_user_manager_main_pid(proc_root: &Path, uid: u32, main_pid: i32) {
        rsid_core::user_manager_identity::set_system_user_manager_main_pid_for_tests(
            proc_root, uid, main_pid,
        );
    }

    #[cfg(target_os = "linux")]
    fn change_fake_platform_state(process_root: &Path, state: u8) {
        let stat = std::fs::read_to_string(process_root.join("stat")).expect("read platform stat");
        let state_index = stat.rfind(") ").expect("platform comm terminator") + 2;
        let mut bytes = stat.into_bytes();
        bytes[state_index] = state;
        std::fs::write(process_root.join("stat"), bytes).expect("change only platform run state");
    }

    #[cfg(target_os = "linux")]
    fn write_fake_platform_status(
        process_root: &Path,
        pid: i32,
        real_uid: u32,
        privileged_uid: u32,
    ) {
        std::fs::write(
            process_root.join("status"),
            format!(
                "Name:\tplatform\nTgid:\t{pid}\nPid:\t{pid}\nUid:\t{real_uid}\t{privileged_uid}\t{privileged_uid}\t{privileged_uid}\n"
            ),
        )
        .expect("write fake platform status");
    }

    #[cfg(target_os = "linux")]
    fn insert_running_invocation(
        store: &crate::store::Store,
        invocation_id: Uuid,
        purpose: rsi_common::model_control::ModelInvocationPurpose,
        kind: &str,
    ) {
        const NOW: &str = "2026-08-24T20:00:00.000000000Z";
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
                 (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                  trigger_source,policy_snapshot_json,usage_confidence,created_at,started_at)
                 VALUES (?1,?2,?3,'foreground','paid_capable','admitted','running',
                         'startup-process-test','{}','unavailable',?4,?4)",
                rusqlite::params![invocation_id.to_string(), purpose.as_str(), kind, NOW],
            )
            .expect("insert durable running invocation");
    }

    // Even synthetic holder inventories use the production tree proof, which
    // requires Linux /proc/self/mountinfo. Keep that prerequisite explicit.
    #[cfg(target_os = "linux")]
    fn holder_tree_fixture() -> (tempfile::TempDir, QuarantineTreeProof, PathBuf) {
        let temp = tempfile::tempdir().expect("holder tree fixture");
        let tree_root = temp.path().join("quarantine");
        std::fs::create_dir(&tree_root).expect("quarantine tree root");
        let file = tree_root.join("mapped");
        std::fs::write(&file, "holder bytes\n").expect("quarantine tree file");
        let proof = crate::sandbox::git_worktree::prove_quarantine_tree_safe(&tree_root)
            .expect("safe holder tree");
        (temp, proof, file)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_holder_inventory_scans_140_roots_once_per_pass_and_final_proof_is_fresh() {
        let directory = tempfile::tempdir().unwrap();
        let trees = (0..140)
            .map(|index| {
                let root = directory.path().join(format!("root-{index}"));
                std::fs::create_dir(&root).unwrap();
                crate::sandbox::git_worktree::prove_quarantine_tree_safe(&root).unwrap()
            })
            .collect::<Vec<_>>();
        let proc = SyntheticQuarantineHolderProc::new();
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            QUARANTINE_HOLDER_SCAN_COUNT.with(|count| count.set(0));
            let started = StdInstant::now();
            let inventory =
                std::sync::Arc::new(SharedQuarantineHolderInventory::capture(trees.clone()));
            assert!(inventory.failure.is_none(), "{:?}", inventory.failure);
            with_shared_quarantine_holder_inventory(inventory, || {
                for tree in &trees {
                    assert_eq!(
                        prove_preliminary_quarantine_holders(tree)
                            .unwrap()
                            .fixed_point_passes(),
                        2
                    );
                }
                QUARANTINE_HOLDER_SCAN_COUNT.with(|count| assert_eq!(count.get(), 2));
                let shared = prove_preliminary_quarantine_holders(&trees[0]).unwrap();
                let fresh = prove_quarantine_has_no_untrusted_same_uid_holders(&trees[0]).unwrap();
                assert_eq!(shared, fresh);
                QUARANTINE_HOLDER_SCAN_COUNT.with(|count| assert_eq!(count.get(), 4));
                // A task acquires the root after the shared inventory. The
                // final proof must see it despite that earlier empty result.
                proc.add_fd_holder(trees[0].root());
                let error =
                    prove_quarantine_has_no_untrusted_same_uid_holders(&trees[0]).unwrap_err();
                assert!(error.to_string().contains("retains quarantine"), "{error}");
            });
            eprintln!(
                "140-root shared holder inventory and final freshness checks: {:?}",
                started.elapsed()
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_holder_inventory_preserves_typed_timeout_deferral() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            slow_quarantine_holder_test_scan_after(0);
            let inventory =
                std::sync::Arc::new(SharedQuarantineHolderInventory::capture(vec![tree.clone()]));
            with_shared_quarantine_holder_inventory(inventory, || {
                assert!(matches!(
                    prove_preliminary_quarantine_holders(&tree),
                    Err(crate::error::DaemonError::QuarantineProofDeferred)
                ));
            });
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_holder_inventory_matches_holders_to_their_root() {
        let (_first, first, _) = holder_tree_fixture();
        let (_second, second, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        proc.add_fd_holder(first.root());
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            let inventory = std::sync::Arc::new(SharedQuarantineHolderInventory::capture(vec![
                first.clone(),
                second.clone(),
            ]));
            assert!(inventory.failure.is_none());
            with_shared_quarantine_holder_inventory(inventory, || {
                assert!(
                    prove_preliminary_quarantine_holders(&first)
                        .unwrap_err()
                        .to_string()
                        .contains("retains quarantine")
                );
                prove_preliminary_quarantine_holders(&second)
                    .expect("unheld root has an empty preliminary proof");
            });
        });
    }

    /// #9149: a single drifting fd on the tree's device is re-read by itself instead of failing the shared pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn shared_holder_inventory_rereads_single_drifting_fd_without_aborting_pass_9149() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let process = write_fake_holder_process(
            proc.proc_root(),
            177,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        let first = proc.namespace_root.join("first");
        let second = proc.namespace_root.join("second");
        std::fs::write(&first, "first\n").expect("first fd target");
        std::fs::write(&second, "second\n").expect("second fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&first, &descriptor).expect("initial fd target");
        let replacement = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&replacement).expect("remove initial fd target");
                std::os::unix::fs::symlink(&second, &replacement)
                    .expect("replace fd target during proof");
            }));
        });
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            QUARANTINE_HOLDER_SCAN_COUNT.with(|count| count.set(0));
            QUARANTINE_HOLDER_TASK_SCAN_COUNT.with(|count| count.set(0));
            let inventory = SharedQuarantineHolderInventory::capture(vec![tree.clone()]);
            assert!(inventory.failure.is_none(), "{:?}", inventory.failure);
            inventory
                .check(&tree)
                .expect("single-fd reread settles without aborting the scan");
            QUARANTINE_HOLDER_SCAN_COUNT.with(|count| assert_eq!(count.get(), 2));
            QUARANTINE_HOLDER_TASK_SCAN_COUNT.with(|count| assert_eq!(count.get(), 2));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unreadable_holder_pid_is_rechecked_once_for_exit_reuse_or_restored_access() {
        for mode in ["exit", "reuse", "readable"] {
            let (_directory, tree, _) = holder_tree_fixture();
            let proc = SyntheticQuarantineHolderProc::new();
            let task = write_fake_holder_process(
                proc.proc_root(),
                123,
                &proc.namespace_root,
                &proc.namespace_root,
            );
            std::fs::remove_file(task.join("cwd")).unwrap();
            let task_for_hook = task.clone();
            let process_for_hook = proc.proc_root().join("123");
            let namespace_for_hook = proc.namespace_root.clone();
            QUARANTINE_HOLDER_UNREADABLE_RECHECK_HOOK.with(|slot| {
                slot.replace(Some(Box::new(move || match mode {
                    "exit" => std::fs::remove_dir_all(process_for_hook).unwrap(),
                    "reuse" => {
                        let stat = std::fs::read_to_string(task_for_hook.join("stat")).unwrap();
                        std::fs::write(
                            task_for_hook.join("stat"),
                            stat.replace("424242", "424243"),
                        )
                        .unwrap();
                        std::os::unix::fs::symlink(namespace_for_hook, task_for_hook.join("cwd"))
                            .unwrap();
                    }
                    "readable" => {
                        std::os::unix::fs::symlink(namespace_for_hook, task_for_hook.join("cwd"))
                            .unwrap()
                    }
                    _ => unreachable!(),
                })));
            });
            with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
                QUARANTINE_HOLDER_SCAN_COUNT.with(|count| count.set(0));
                prove_quarantine_has_no_untrusted_same_uid_holders(&tree).expect(mode);
                QUARANTINE_HOLDER_SCAN_COUNT.with(|count| assert_eq!(count.get(), 2, "{mode}"));
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn persistent_unreadable_holder_fails_one_shared_pass_without_per_root_rescans() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let task = write_fake_holder_process(
            proc.proc_root(),
            123,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        std::fs::remove_file(task.join("cwd")).unwrap();
        std::fs::write(task.join("comm"), "unreadable-fixture\n").unwrap();
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            QUARANTINE_HOLDER_SCAN_COUNT.with(|count| count.set(0));
            QUARANTINE_HOLDER_TASK_SCAN_COUNT.with(|count| count.set(0));
            let inventory = std::sync::Arc::new(SharedQuarantineHolderInventory::capture(vec![
                    tree.clone();
                    140
                ]));
            let failure = inventory.failure.as_ref().unwrap();
            assert!(failure.contains("pid 123"), "{failure}");
            assert!(
                failure.contains(&format!("uid {}", proc.uid())),
                "{failure}"
            );
            assert!(failure.contains("unreadable-fixture"), "{failure}");
            with_shared_quarantine_holder_inventory(inventory, || {
                for _ in 0..140 {
                    assert!(
                        prove_preliminary_quarantine_holders(&tree)
                            .unwrap_err()
                            .to_string()
                            .contains("shared pass failed")
                    );
                }
            });
            QUARANTINE_HOLDER_SCAN_COUNT.with(|count| assert_eq!(count.get(), 1));
            QUARANTINE_HOLDER_TASK_SCAN_COUNT.with(|count| assert_eq!(count.get(), 2));
        });
    }

    /// #9198: a task past exit_task_namespaces but not yet a zombie (its ns/mnt read fails) settles once it is gone or a zombie, instead of failing the whole shared scan.
    #[cfg(target_os = "linux")]
    #[test]
    fn task_exiting_past_its_namespace_settles_instead_of_failing_the_scan_9198() {
        for mode in ["gone", "zombie"] {
            let (_directory, tree, _) = holder_tree_fixture();
            let proc = SyntheticQuarantineHolderProc::new();
            let task = write_fake_holder_process(
                proc.proc_root(),
                123,
                &proc.namespace_root,
                &proc.namespace_root,
            );
            std::fs::remove_file(task.join("ns/mnt")).unwrap();
            let task_for_hook = task.clone();
            let process_for_hook = proc.proc_root().join("123");
            QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                slot.replace(Some(Box::new(move || match mode {
                    "gone" => std::fs::remove_dir_all(process_for_hook).unwrap(),
                    "zombie" => {
                        let stat = std::fs::read_to_string(task_for_hook.join("stat")).unwrap();
                        let zombie = stat.replacen(") S ", ") Z ", 1);
                        assert_ne!(zombie, stat);
                        std::fs::write(task_for_hook.join("stat"), &zombie).unwrap();
                    }
                    _ => unreachable!(),
                })));
            });
            with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
                prove_quarantine_has_no_untrusted_same_uid_holders(&tree).expect(mode);
            });
            QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                assert!(slot.borrow().is_none(), "{mode}: the settle wait ran");
            });
        }
    }

    /// #9198: a live same-UID task whose namespace stays unreadable keeps the scan incomplete; the settle wait is bounded and never grants authority.
    #[cfg(target_os = "linux")]
    #[test]
    fn live_task_with_unreadable_namespace_keeps_the_shared_scan_incomplete_9198() {
        let directory = tempfile::tempdir().unwrap();
        let trees = (0..32)
            .map(|index| {
                let root = directory.path().join(format!("root-{index}"));
                std::fs::create_dir(&root).unwrap();
                crate::sandbox::git_worktree::prove_quarantine_tree_safe(&root).unwrap()
            })
            .collect::<Vec<_>>();
        let proc = SyntheticQuarantineHolderProc::new();
        let task = write_fake_holder_process(
            proc.proc_root(),
            123,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        std::fs::remove_file(task.join("ns/mnt")).unwrap();
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            let inventory = SharedQuarantineHolderInventory::capture(trees.clone());
            let failure = inventory.failure.as_ref().expect("live unreadable task");
            assert!(
                failure.contains("mount namespace identity failed for pid 123"),
                "{failure}"
            );
            for (index, tree) in trees.iter().enumerate() {
                let error = inventory
                    .check(tree)
                    .expect_err(&format!("distinct root {index} must be retained"));
                assert!(
                    error.to_string().contains("shared pass failed"),
                    "root {index}: {error}"
                );
            }
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_supervised_releases_slot_before_returning_and_holds_it_while_blocked_9318() {
        let (directory, tree, _) = holder_tree_fixture();
        let repo = directory.path().join("repo");
        let proc = SyntheticQuarantineHolderProc::new();
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            for iteration in 0..100 {
                let inventory = SharedQuarantineHolderInventory::capture_supervised(
                    vec![repo.clone()],
                    vec![tree.clone()],
                    vec![tree.root().to_path_buf()],
                    Duration::from_secs(30),
                );
                assert!(
                    inventory.failure.is_none(),
                    "iteration {iteration}: {:?}",
                    inventory.failure
                );
                inventory.check(&tree).expect("free root");
                assert!(
                    LOCKED_REPROOF_SLOTS
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|held| held != &repo),
                    "iteration {iteration}: slot remained held after capture_supervised returned"
                );
            }
            for iteration in 0..20 {
                reprove_quarantine_has_no_untrusted_same_uid_holders_within(
                    &repo,
                    &tree,
                    Duration::from_secs(30),
                )
                .unwrap_or_else(|error| panic!("iteration {iteration}: {error}"));
                assert!(
                    LOCKED_REPROOF_SLOTS
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|held| held != &repo),
                    "iteration {iteration}: slot remained held after reprove returned"
                );
            }

            let blocked_repo = directory.path().join("blocked-repo");
            let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let parked_tx = std::sync::Mutex::new(parked_tx);
            let release_rx = std::sync::Mutex::new(release_rx);
            let park_once = std::sync::atomic::AtomicBool::new(true);
            locked_reproof_test_hook::install(tree.root(), move || {
                if park_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    parked_tx.lock().unwrap().send(()).ok();
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(120));
                }
            });
            let timed_out = SharedQuarantineHolderInventory::capture_supervised(
                vec![blocked_repo.clone()],
                vec![tree.clone()],
                vec![tree.root().to_path_buf()],
                Duration::from_millis(50),
            );
            parked_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("stalled helper parked");
            let timeout_error = timed_out
                .check(&tree)
                .expect_err("timed-out scan must fail closed");
            assert!(
                timeout_error
                    .to_string()
                    .contains("exceeded its wall-clock budget"),
                "{timeout_error}"
            );

            let while_blocked = SharedQuarantineHolderInventory::capture_supervised(
                vec![blocked_repo.clone()],
                vec![tree.clone()],
                vec![tree.root().to_path_buf()],
                Duration::from_secs(30),
            );
            let blocked_error = while_blocked
                .check(&tree)
                .expect_err("overlapping scan on blocked repo must fail closed");
            assert!(
                blocked_error.to_string().contains("is still blocked"),
                "{blocked_error}"
            );

            release_tx.send(()).ok();
            let deadline = StdInstant::now() + Duration::from_secs(30);
            loop {
                let recovered = SharedQuarantineHolderInventory::capture_supervised(
                    vec![blocked_repo.clone()],
                    vec![tree.clone()],
                    vec![tree.root().to_path_buf()],
                    Duration::from_secs(30),
                );
                if recovered.failure.is_none() {
                    recovered.check(&tree).expect("recovered after unblock");
                    break;
                }
                assert!(
                    StdInstant::now() < deadline,
                    "slot never freed after unblocking helper: {:?}",
                    recovered.failure
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });
    }

    /// #9198: a /proc entry that vanished between listing and reading (no stat, no task directory) is skipped, not a failed inventory.
    #[cfg(target_os = "linux")]
    #[test]
    fn vanished_proc_entry_is_skipped_by_the_shared_scan_9198() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        std::fs::create_dir(proc.proc_root().join("777")).unwrap();
        write_fake_holder_process(
            proc.proc_root(),
            123,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            let inventory = SharedQuarantineHolderInventory::capture(vec![tree.clone(); 32]);
            assert!(inventory.failure.is_none(), "{:?}", inventory.failure);
            inventory.check(&tree).expect("free root");
        });
    }

    #[cfg(target_os = "linux")]
    fn settling_limits_9198() -> QuarantineHolderScanLimits {
        QuarantineHolderScanLimits {
            exit_settle_budget: Duration::from_millis(80),
            ..QuarantineHolderScanLimits::default()
        }
    }

    #[cfg(target_os = "linux")]
    fn write_fake_leader_stat_only_9198(proc_root: &Path, pid: i32, state: u8, start: u64) {
        let process = proc_root.join(pid.to_string());
        std::fs::create_dir_all(&process).unwrap();
        let mut fields = vec!["0".to_string(); 20];
        fields[0] = char::from(state).to_string();
        fields[1] = "1".into();
        fields[19] = start.to_string();
        std::fs::write(
            process.join("stat"),
            format!("{pid} (holder) {}\n", fields.join(" ")),
        )
        .unwrap();
    }

    /// #9198: a zombie leader whose task directory is unavailable may still have live siblings; with nothing resolving the listing the scan stays incomplete.
    #[cfg(target_os = "linux")]
    #[test]
    fn zombie_leader_with_unavailable_task_directory_keeps_the_scan_incomplete_9198() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().unwrap();
        let (uid, _namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        write_fake_leader_stat_only_9198(proc_temp.path(), 404, b'Z', 5001);
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            settling_limits_9198(),
        )
        .expect_err("an unlistable zombie-leader group must not be skipped");
        assert!(
            error.to_string().contains("task enumeration disappeared"),
            "{error}"
        );
    }

    /// #9198: when the zombie leader's task directory returns, the complete enumeration scans the live sibling that holds the root.
    #[cfg(target_os = "linux")]
    #[test]
    fn zombie_leader_task_directory_returning_scans_its_live_sibling_9198() {
        let (_directory, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().unwrap();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        write_fake_leader_stat_only_9198(proc_temp.path(), 404, b'Z', 5001);
        let proc_root = proc_temp.path().to_path_buf();
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let worker = write_fake_holder_task(
                    &proc_root,
                    404,
                    405,
                    &namespace_root,
                    &namespace_root,
                    b'S',
                    5002,
                );
                std::os::unix::fs::symlink(file, worker.join("fd/8")).unwrap();
            })));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            settling_limits_9198(),
        )
        .expect_err("the live sibling holds the root");
        assert!(error.to_string().contains("tid 405"), "{error}");
    }

    /// #9198: a group that disappears while its listing is retried is gone, not a failed inventory.
    #[cfg(target_os = "linux")]
    #[test]
    fn leader_group_vanishing_during_task_relist_is_skipped_9198() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().unwrap();
        let (uid, _namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        write_fake_leader_stat_only_9198(proc_temp.path(), 404, b'S', 5001);
        let process = proc_temp.path().join("404");
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                std::fs::remove_dir_all(process).unwrap()
            })));
        });
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            settling_limits_9198(),
        )
        .expect("a vanished group holds nothing");
    }

    /// #9198: a PID reused by a new process during the exit-settle wait is not a settled exit; the replacement holds the root and the scan fails closed.
    #[cfg(target_os = "linux")]
    #[test]
    fn task_replaced_during_exit_settle_fails_the_scan_closed_9198() {
        let (_directory, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().unwrap();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let task =
            write_fake_holder_process(proc_temp.path(), 123, &namespace_root, &namespace_root);
        std::fs::remove_file(task.join("ns/mnt")).unwrap();
        let root = file.parent().unwrap().to_path_buf();
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let stat = std::fs::read_to_string(task.join("stat")).unwrap();
                let replaced = stat.replace("424242", "777777");
                assert_ne!(replaced, stat);
                std::fs::write(task.join("stat"), &replaced).unwrap();
                std::fs::remove_file(task.join("cwd")).unwrap();
                std::os::unix::fs::symlink(root, task.join("cwd")).unwrap();
            })));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            settling_limits_9198(),
        )
        .expect_err("a replacement holding the root must not be certified");
        assert!(
            error.to_string().contains("retains quarantine through cwd"),
            "{error}"
        );
    }

    /// #9198: a task whose status vanished on the final pass and whose id a new process took during the settle wait was never inspected; a task pre-check must not skip it as gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn task_replaced_during_status_precheck_settle_fails_the_pass_closed_9198() {
        let (_directory, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().unwrap();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let task =
            write_fake_holder_process(proc_temp.path(), 123, &namespace_root, &namespace_root);
        let root = file.parent().unwrap().to_path_buf();
        let status_before = std::fs::read_to_string(task.join("status")).unwrap();
        let status_path = task.join("status");
        QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                std::fs::remove_file(status_path).unwrap();
            })));
        });
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let stat = std::fs::read_to_string(task.join("stat")).unwrap();
                let replaced = stat.replace("424242", "777777");
                assert_ne!(replaced, stat);
                std::fs::write(task.join("stat"), &replaced).unwrap();
                std::fs::write(task.join("status"), status_before).unwrap();
                std::fs::remove_file(task.join("cwd")).unwrap();
                std::os::unix::fs::symlink(root, task.join("cwd")).unwrap();
            })));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            settling_limits_9198(),
        )
        .expect_err("a replacement holding the root must not be certified");
        assert!(
            error.to_string().contains("retains quarantine through cwd"),
            "{error}"
        );
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            assert!(slot.borrow().is_none(), "the settle wait did not run");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_state_drift_routes_through_bounded_relist_9286() {
        let busy_limits = QuarantineHolderScanLimits {
            exit_settle_budget: Duration::from_millis(80),
            ..QuarantineHolderScanLimits::for_busy_host()
        };
        for mode in ["unresolved", "sibling_holder", "vanished"] {
            let (_directory, tree, file) = holder_tree_fixture();
            let proc_temp = tempfile::tempdir().unwrap();
            let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
            write_fake_leader_stat_only_9198(proc_temp.path(), 404, b'S', 5001);
            let proc_root = proc_temp.path().to_path_buf();
            let proc_root_drift = proc_root.clone();
            QUARANTINE_HOLDER_LEADER_TASK_LIST_HOOK.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    write_fake_leader_stat_only_9198(&proc_root_drift, 404, b'Z', 5001);
                })));
            });
            match mode {
                "unresolved" => {
                    let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                        proc_temp.path(),
                        uid,
                        &tree,
                        busy_limits,
                    )
                    .expect_err("leader state drift with missing task dir must not skip");
                    assert!(
                        error.to_string().contains("task enumeration disappeared"),
                        "{mode}: {error}"
                    );
                }
                "sibling_holder" => {
                    let proc_root_settle = proc_root.clone();
                    QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                        slot.replace(Some(Box::new(move || {
                            let worker = write_fake_holder_task(
                                &proc_root_settle,
                                404,
                                405,
                                &namespace_root,
                                &namespace_root,
                                b'S',
                                5002,
                            );
                            std::os::unix::fs::symlink(file, worker.join("fd/8")).unwrap();
                        })));
                    });
                    let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                        proc_temp.path(),
                        uid,
                        &tree,
                        busy_limits,
                    )
                    .expect_err("relist after leader state drift must catch live sibling");
                    assert!(error.to_string().contains("tid 405"), "{mode}: {error}");
                }
                "vanished" => {
                    let process = proc_root.join("404");
                    QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                        slot.replace(Some(Box::new(move || {
                            std::fs::remove_dir_all(process).unwrap();
                        })));
                    });
                    prove_quarantine_has_no_untrusted_same_uid_holders_at(
                        proc_temp.path(),
                        uid,
                        &tree,
                        busy_limits,
                    )
                    .expect("vanished group after leader drift is skipped");
                }
                _ => unreachable!(),
            }
            QUARANTINE_HOLDER_LEADER_TASK_LIST_HOOK.with(|slot| {
                assert!(slot.borrow().is_none(), "{mode}: leader drift hook ran");
            });
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reused_task_at_status_precheck_reinspects_free_and_holder_on_last_pass_9286() {
        let (_dir_a, tree_a, file_a) = holder_tree_fixture();
        let (_dir_b, tree_b, _) = holder_tree_fixture();
        let root_a = file_a.parent().unwrap().to_path_buf();

        for mode in ["free", "holder", "unreadable"] {
            let proc = SyntheticQuarantineHolderProc::new();
            let task = write_fake_holder_process(
                proc.proc_root(),
                123,
                &proc.namespace_root,
                &proc.namespace_root,
            );
            let status_before = std::fs::read_to_string(task.join("status")).unwrap();
            let status_path = task.join("status");
            let task_for_settle = task.clone();
            let root_a_for_settle = root_a.clone();
            QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    std::fs::remove_file(status_path).unwrap();
                })));
            });
            QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    let stat = std::fs::read_to_string(task_for_settle.join("stat")).unwrap();
                    std::fs::write(
                        task_for_settle.join("stat"),
                        stat.replace("424242", "777777"),
                    )
                    .unwrap();
                    std::fs::write(task_for_settle.join("status"), status_before).unwrap();
                    match mode {
                        "free" => {}
                        "holder" => {
                            std::fs::remove_file(task_for_settle.join("cwd")).unwrap();
                            std::os::unix::fs::symlink(
                                root_a_for_settle,
                                task_for_settle.join("cwd"),
                            )
                            .unwrap();
                        }
                        "unreadable" => {
                            std::fs::remove_file(task_for_settle.join("ns/mnt")).unwrap();
                        }
                        _ => unreachable!(),
                    }
                })));
            });
            let result = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc.proc_root(),
                proc.uid(),
                &tree_a,
                settling_limits_9198(),
            );
            match mode {
                "free" => {
                    result.expect("free replacement at status precheck must succeed");
                }
                "holder" => {
                    let error = result.expect_err("holder replacement on last pass must fail");
                    assert!(
                        error.to_string().contains("retains quarantine through cwd"),
                        "{error}"
                    );
                }
                "unreadable" => {
                    let error =
                        result.expect_err("unreadable replacement on last pass must fail closed");
                    assert!(
                        error
                            .to_string()
                            .contains("mount namespace identity failed for pid 123"),
                        "{error}"
                    );
                }
                _ => unreachable!(),
            }
            QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
                assert!(slot.borrow().is_none(), "{mode}: settle wait ran");
            });
        }

        let proc = SyntheticQuarantineHolderProc::new();
        let task = write_fake_holder_process(
            proc.proc_root(),
            123,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        let status_before = std::fs::read_to_string(task.join("status")).unwrap();
        let status_path = task.join("status");
        let task_for_settle = task.clone();
        std::fs::remove_file(&status_path).unwrap();
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let stat = std::fs::read_to_string(task_for_settle.join("stat")).unwrap();
                std::fs::write(
                    task_for_settle.join("stat"),
                    stat.replace("424242", "777777"),
                )
                .unwrap();
                std::fs::write(task_for_settle.join("status"), status_before).unwrap();
                std::fs::remove_file(task_for_settle.join("cwd")).unwrap();
                std::os::unix::fs::symlink(root_a, task_for_settle.join("cwd")).unwrap();
            })));
        });
        with_quarantine_holder_test_proc(proc.proc_root(), proc.uid(), || {
            let inventory =
                SharedQuarantineHolderInventory::capture(vec![tree_a.clone(), tree_b.clone()]);
            assert!(inventory.failure.is_none(), "{:?}", inventory.failure);
            assert!(
                inventory
                    .check(&tree_a)
                    .expect_err("held root must be retained")
                    .to_string()
                    .contains("retains quarantine")
            );
            inventory
                .check(&tree_b)
                .expect("unheld distinct root must not be retained by a readable replacement");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reused_task_during_unreadable_and_drift_recheck_reinspects_on_last_pass_9286() {
        let busy_limits = QuarantineHolderScanLimits {
            exit_settle_budget: Duration::from_millis(80),
            ..QuarantineHolderScanLimits::for_busy_host()
        };
        for recheck in ["unreadable", "drift"] {
            for mode in ["free", "holder"] {
                let (_directory, tree, file) = holder_tree_fixture();
                let root = file.parent().unwrap().to_path_buf();
                let proc = SyntheticQuarantineHolderProc::new();
                let task = write_fake_holder_process(
                    proc.proc_root(),
                    123,
                    &proc.namespace_root,
                    &proc.namespace_root,
                );
                let task_between = task.clone();
                QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK.with(|slot| {
                    slot.replace(Some(Box::new(move || match recheck {
                        "unreadable" => std::fs::remove_file(task_between.join("cwd")).unwrap(),
                        "drift" => std::fs::remove_file(task_between.join("maps")).unwrap(),
                        _ => unreachable!(),
                    })));
                });
                let task_hook = task.clone();
                let namespace_root = proc.namespace_root.clone();
                let replacement: Box<dyn FnOnce()> = Box::new(move || {
                    let stat = std::fs::read_to_string(task_hook.join("stat")).unwrap();
                    std::fs::write(task_hook.join("stat"), stat.replace("424242", "777777"))
                        .unwrap();
                    if recheck == "drift" {
                        std::fs::write(task_hook.join("maps"), "").unwrap();
                    }
                    let _ = std::fs::remove_file(task_hook.join("cwd"));
                    let target = match mode {
                        "free" => namespace_root,
                        "holder" => root,
                        _ => unreachable!(),
                    };
                    std::os::unix::fs::symlink(target, task_hook.join("cwd")).unwrap();
                });
                match recheck {
                    "unreadable" => {
                        QUARANTINE_HOLDER_UNREADABLE_RECHECK_HOOK.with(|slot| {
                            slot.replace(Some(replacement));
                        });
                    }
                    "drift" => {
                        QUARANTINE_HOLDER_DRIFT_RECHECK_HOOK.with(|slot| {
                            slot.replace(Some(replacement));
                        });
                    }
                    _ => unreachable!(),
                }
                let result = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                    proc.proc_root(),
                    proc.uid(),
                    &tree,
                    busy_limits,
                );
                match mode {
                    "free" => {
                        result.expect(&format!("{recheck}/{mode}: free replacement must succeed"));
                    }
                    "holder" => {
                        let error = result.expect_err(&format!(
                            "{recheck}/{mode}: holder replacement on last pass must fail closed"
                        ));
                        assert!(
                            error.to_string().contains("retains quarantine through cwd"),
                            "{recheck}/{mode}: {error}"
                        );
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repeated_task_reuse_beyond_bound_fails_closed_9286() {
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let task = write_fake_holder_process(
            proc.proc_root(),
            123,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        std::fs::remove_file(task.join("status")).unwrap();
        let task_first = task.clone();
        let task_second = task.clone();
        QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let stat = std::fs::read_to_string(task_first.join("stat")).unwrap();
                std::fs::write(task_first.join("stat"), stat.replace("424242", "777777")).unwrap();
                QUARANTINE_HOLDER_EXIT_SETTLE_HOOK.with(|next| {
                    next.replace(Some(Box::new(move || {
                        let stat = std::fs::read_to_string(task_second.join("stat")).unwrap();
                        std::fs::write(task_second.join("stat"), stat.replace("777777", "888888"))
                            .unwrap();
                    })));
                });
            })));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc.proc_root(),
            proc.uid(),
            &tree,
            settling_limits_9198(),
        )
        .expect_err("repeated reuse past reinspection bound must fail closed");
        let message = error.to_string();
        assert!(
            message.contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE)
                && message.contains("reused repeatedly"),
            "{message}"
        );
    }

    /// A fake task whose `cwd` read fails with EACCES (the link points below a
    /// mode-000 directory) and whose credentials are `uids` (real, effective,
    /// saved, filesystem). Returns the directory to restore before cleanup.
    #[cfg(target_os = "linux")]
    fn write_fake_eacces_cwd_process(
        proc: &SyntheticQuarantineHolderProc,
        locked_parent: &Path,
        uids: [u32; 4],
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let task = write_fake_holder_process(
            proc.proc_root(),
            285_532,
            &proc.namespace_root,
            &proc.namespace_root,
        );
        let locked = locked_parent.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::remove_file(task.join("cwd")).unwrap();
        std::os::unix::fs::symlink(locked.join("inner"), task.join("cwd")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0)).unwrap();
        std::fs::write(
            task.join("status"),
            format!(
                "Name:\tsudo\nTgid:\t285532\nPid:\t285532\nUid:\t{}\t{}\t{}\t{}\n",
                uids[0], uids[1], uids[2], uids[3]
            ),
        )
        .unwrap();
        std::fs::write(task.join("comm"), "sudo\n").unwrap();
        locked
    }

    #[cfg(target_os = "linux")]
    fn restore_fake_locked_dir(locked: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn foreign_credential_skip_count_does_not_change_the_exemption_digest() {
        let mut counts = TrustedPlatformExemptionCounts::default();
        let before = counts.digest(2);
        counts
            .record_foreign_credential_skip()
            .expect("count a foreign skip");
        assert_eq!(counts.foreign_credential_skips, 1);
        assert_eq!(counts.digest(2), before);
        counts.begin_pass();
        assert_eq!(counts.foreign_credential_skips, 0);
    }

    /// #2816/#2822: an unreadable task none of whose four uids is ours is
    /// skipped; one that keeps our uid as its real or saved uid (an operator's
    /// root `sudo`: real uid ours, effective/filesystem root) fails closed
    /// with no skip counted, as does one acting as our uid.
    #[cfg(target_os = "linux")]
    #[test]
    fn unreadable_foreign_uid_task_is_skipped_and_noted_but_same_uid_fails_closed() {
        if nix::unistd::geteuid().is_root() {
            return; // root can read the locked cwd; the EACCES stub cannot be built.
        }
        let scratch = tempfile::tempdir().unwrap();
        // Effective and filesystem uids foreign but the real or saved uid
        // ours (a `sudo` monitor, or a task that can switch back): fail
        // closed and name the pid, never skip.
        for (label, ours_at) in [("real uid ours", 0_usize), ("saved uid ours", 2_usize)] {
            let (_directory, tree, _) = holder_tree_fixture();
            let proc = SyntheticQuarantineHolderProc::new();
            let own = proc.uid();
            let parent = scratch.path().join(label.replace(' ', "-"));
            let mut uids = [own.wrapping_add(1); 4];
            uids[ours_at] = own;
            let locked = write_fake_eacces_cwd_process(&proc, &parent, uids);
            let result = with_quarantine_holder_test_proc(proc.proc_root(), own, || {
                prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
            });
            restore_fake_locked_dir(&locked);
            let error = result.expect_err(label);
            assert!(error.to_string().contains("285532"), "{label}: {error}");
        }

        // All four uids foreign: skipped before any inventory read, so the
        // proof succeeds, counts the skip once (latest pass) and records no
        // same-uid exemption.
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let own = proc.uid();
        let locked = write_fake_eacces_cwd_process(
            &proc,
            &scratch.path().join("all-foreign"),
            [own.wrapping_add(1); 4],
        );
        let proof = with_quarantine_holder_test_proc(proc.proc_root(), own, || {
            prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
        });
        restore_fake_locked_dir(&locked);
        let proof = proof.expect("a fully foreign task is skipped");
        assert_eq!(proof.foreign_credential_skips(), 1);
        assert_eq!(proof.trusted_platform_exemptions(), 0);

        // Same-uid: effective uid is ours, so the unreadable cwd stays fatal.
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let own = proc.uid();
        let locked = write_fake_eacces_cwd_process(
            &proc,
            &scratch.path().join("same-uid"),
            [own, own, own, own],
        );
        let result = with_quarantine_holder_test_proc(proc.proc_root(), own, || {
            prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
        });
        restore_fake_locked_dir(&locked);
        let error = result.expect_err("an unreadable same-uid task must fail closed");
        assert!(error.to_string().contains("285532"), "{error}");

        // Foreign effective uid with a readable holder-class failure that is
        // not a permission denial (missing cwd) also stays fatal.
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let own = proc.uid();
        let locked = write_fake_eacces_cwd_process(
            &proc,
            &scratch.path().join("missing"),
            [
                own,
                own.wrapping_add(1),
                own.wrapping_add(1),
                own.wrapping_add(1),
            ],
        );
        restore_fake_locked_dir(&locked);
        std::fs::remove_dir_all(&locked).unwrap();
        let result = with_quarantine_holder_test_proc(proc.proc_root(), own, || {
            prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
        });
        result.expect_err("a non-permission failure is never skipped");
    }

    /// #2828: the shared inventory runs every fixed-point pass over the same
    /// counts, so the skip count must describe the latest pass only, as in the
    /// single-tree proof: one persistent fully foreign task is one skip, not
    /// one per pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn shared_inventory_counts_a_persistent_foreign_task_once_not_once_per_pass() {
        if nix::unistd::geteuid().is_root() {
            return; // root can read the locked cwd; the EACCES stub cannot be built.
        }
        let scratch = tempfile::tempdir().unwrap();
        let (_directory, tree, _) = holder_tree_fixture();
        let proc = SyntheticQuarantineHolderProc::new();
        let own = proc.uid();
        let locked = write_fake_eacces_cwd_process(&proc, scratch.path(), [own.wrapping_add(1); 4]);
        let outcome = with_quarantine_holder_test_proc(proc.proc_root(), own, || {
            let inventory =
                std::sync::Arc::new(SharedQuarantineHolderInventory::capture(vec![tree.clone()]));
            let failure = inventory.failure.clone();
            let shared = with_shared_quarantine_holder_inventory(inventory, || {
                prove_preliminary_quarantine_holders(&tree)
            });
            let single = prove_quarantine_has_no_untrusted_same_uid_holders(&tree);
            (failure, shared, single)
        });
        restore_fake_locked_dir(&locked);
        let (failure, shared, single) = outcome;
        assert!(failure.is_none(), "{failure:?}");
        let shared = shared.expect("shared proof for a fully foreign task");
        let single = single.expect("single-tree proof for a fully foreign task");
        assert!(QuarantineHolderScanLimits::default().fixed_point_passes > 1);
        assert_eq!(shared.foreign_credential_skips(), 1);
        assert_eq!(single.foreign_credential_skips(), 1);
        assert_eq!(shared, single);
    }

    #[test]
    fn quarantine_holder_test_proc_context_restores_nested_scope() {
        let outer = SyntheticQuarantineHolderProc::new();
        let inner = SyntheticQuarantineHolderProc::new();

        with_quarantine_holder_test_proc(outer.proc_root(), outer.uid(), || {
            assert_eq!(
                current_quarantine_holder_test_proc_context()
                    .expect("outer test proc context")
                    .proc_root,
                outer.proc_root()
            );
            with_quarantine_holder_test_proc(inner.proc_root(), inner.uid(), || {
                assert_eq!(
                    current_quarantine_holder_test_proc_context()
                        .expect("inner test proc context")
                        .proc_root,
                    inner.proc_root()
                );
            });
            assert_eq!(
                current_quarantine_holder_test_proc_context()
                    .expect("restored outer test proc context")
                    .proc_root,
                outer.proc_root()
            );
        });
        assert!(current_quarantine_holder_test_proc_context().is_none());
    }

    #[test]
    fn quarantine_holder_test_proc_context_restores_after_panic() {
        let outer = SyntheticQuarantineHolderProc::new();
        let inner = SyntheticQuarantineHolderProc::new();

        with_quarantine_holder_test_proc(outer.proc_root(), outer.uid(), || {
            let panic = std::panic::catch_unwind(|| {
                with_quarantine_holder_test_proc(inner.proc_root(), inner.uid(), || {
                    panic!("test context unwind");
                });
            });
            assert!(panic.is_err());
            assert_eq!(
                current_quarantine_holder_test_proc_context()
                    .expect("outer context restored after panic")
                    .proc_root,
                outer.proc_root()
            );
        });
        assert!(current_quarantine_holder_test_proc_context().is_none());
    }

    #[test]
    fn quarantine_holder_test_proc_context_is_thread_local() {
        let fixture = SyntheticQuarantineHolderProc::new();
        with_quarantine_holder_test_proc(fixture.proc_root(), fixture.uid(), || {
            let worker = std::thread::spawn(current_quarantine_holder_test_proc_context);
            assert!(
                worker
                    .join()
                    .expect("test context worker must not panic")
                    .is_none(),
                "a test proc context must not leak to another thread"
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_slow_scan_returns_typed_deferral_then_succeeds() {
        let (_tree_temp, tree, _retained) = holder_tree_fixture();
        let fixture = SyntheticQuarantineHolderProc::new();
        with_quarantine_holder_test_proc(fixture.proc_root(), fixture.uid(), || {
            slow_quarantine_holder_test_scan_after(0);
            assert!(matches!(
                prove_quarantine_has_no_untrusted_same_uid_holders(&tree),
                Err(crate::error::DaemonError::QuarantineProofDeferred)
            ));
            let proof = prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
                .expect("a fresh complete proof succeeds after the slow scan");
            assert_eq!(proof.fixed_point_passes, 2);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_test_proc_context_drives_wrapper_and_fixture_holder() {
        let (_tree_temp, tree, retained) = holder_tree_fixture();
        let fixture = SyntheticQuarantineHolderProc::new();

        with_quarantine_holder_test_proc(fixture.proc_root(), fixture.uid(), || {
            prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
                .expect("empty synthetic holder inventory");
        });
        fixture.add_fd_holder(&retained);
        let error = with_quarantine_holder_test_proc(fixture.proc_root(), fixture.uid(), || {
            prove_quarantine_has_no_untrusted_same_uid_holders(&tree)
                .expect_err("synthetic retained fd must block quarantine removal")
        });
        assert!(error.to_string().contains("through fd"), "{error}");
    }

    #[test]
    fn holder_inventory_retry_absorbs_transient_instability_but_never_a_holder() {
        let incomplete = || {
            crate::error::DaemonError::Process(format!(
                "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} fd target changed during proof for pid 1"
            ))
        };
        let holder = || {
            crate::error::DaemonError::Process(
                "same-UID task tgid 1 tid 1 retains quarantine through fd".into(),
            )
        };

        // Transient instability that clears is absorbed.
        let mut calls = 0;
        let result = retry_transient_holder_inventory(4, Duration::ZERO, || {
            calls += 1;
            if calls < 3 {
                Err(incomplete())
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.expect("transient instability retried"), 3);

        // Persistent instability still fails closed after the bounded attempts.
        let mut calls = 0;
        let error = retry_transient_holder_inventory::<()>(4, Duration::ZERO, || {
            calls += 1;
            Err(incomplete())
        })
        .expect_err("persistent instability fails closed");
        assert_eq!(calls, 4);
        assert!(
            error.to_string().contains("inventory is incomplete"),
            "{error}"
        );

        // A real holder is refused on the first observation, never retried.
        let mut calls = 0;
        let error = retry_transient_holder_inventory::<()>(4, Duration::ZERO, || {
            calls += 1;
            Err(holder())
        })
        .expect_err("a holder is refused");
        assert_eq!(calls, 1);
        assert!(error.to_string().contains("retains quarantine"), "{error}");
    }

    #[test]
    fn proc_map_device_identity_uses_platform_encoding() {
        let file = tempfile::NamedTempFile::new().expect("mapped file fixture");
        let metadata = file.as_file().metadata().expect("mapped file identity");
        let record = format!(
            "1000-2000 rw-s 00000000 {:x}:{:x} {} /mapped\n",
            nix::libc::major(metadata.dev() as _),
            nix::libc::minor(metadata.dev() as _),
            metadata.ino(),
        );

        let identity = parse_proc_map_identity(record.as_bytes())
            .expect("valid proc maps identity")
            .expect("nonzero mapped inode");

        assert_eq!(identity, (metadata.dev(), metadata.ino()));
    }

    // #9214: a maps device with major 0 that can never be the file's own st_dev.
    #[cfg(target_os = "linux")]
    fn uncomparable_maps_device(st_dev: u64) -> String {
        let (major, minor) = (
            nix::libc::major(st_dev as _) as u64,
            nix::libc::minor(st_dev as _) as u64,
        );
        if major == 0 {
            format!("00:{:x}", minor.wrapping_add(1))
        } else {
            "00:33".to_string()
        }
    }

    // #9214: a named (comparable) maps device that is never the tree's own.
    #[cfg(target_os = "linux")]
    fn named_maps_device(st_dev: u64) -> String {
        let (major, minor) = (
            nix::libc::major(st_dev as _) as u64,
            nix::libc::minor(st_dev as _) as u64,
        );
        let major = if major <= 1 { 8 } else { major + 1 };
        format!("{major:x}:{minor:x}")
    }

    // #9230: pin a device's anonymous classification in unit tests so ext4, overlayfs and btrfs cases do not depend on `/tmp`'s host filesystem.
    #[cfg(target_os = "linux")]
    fn with_test_device_anonymous<T>(device: u64, anonymous: bool, run: impl FnOnce() -> T) -> T {
        struct Guard {
            device: u64,
            previous: Option<bool>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                TEST_DEVICE_ANONYMOUS_OVERRIDE.with(|slot| {
                    let mut map = slot.borrow_mut();
                    match self.previous {
                        Some(value) => {
                            map.insert(self.device, value);
                        }
                        None => {
                            map.remove(&self.device);
                        }
                    }
                });
            }
        }
        let previous =
            TEST_DEVICE_ANONYMOUS_OVERRIDE.with(|slot| slot.borrow_mut().insert(device, anonymous));
        let _guard = Guard { device, previous };
        run()
    }

    /// #9214: on btrfs a `maps` record names the superblock device where `stat` names the subvolume's own, so the record keeps the root by its path or inode.
    #[cfg(target_os = "linux")]
    #[test]
    fn maps_record_whose_device_differs_from_stat_keeps_the_root_9214() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let metadata = std::fs::metadata(&file).expect("mapped file identity");
        let device = uncomparable_maps_device(metadata.dev());
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 111, &namespace_root, &namespace_root);
        let single_scan = |tree: &QuarantineTreeProof| {
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                tree,
                QuarantineHolderScanLimits::default(),
            )
        };
        let shared_scan = |tree: &QuarantineTreeProof| {
            with_quarantine_holder_test_proc(proc_temp.path(), uid, || {
                SharedQuarantineHolderInventory::capture(vec![tree.clone()])
            })
            .check(tree)
        };
        with_test_device_anonymous(metadata.dev(), true, || {
            for (branch, record) in [
                (
                    "the record's path lies below the root",
                    format!(
                        "1000-2000 r--p 00000000 {device} 987654321 {} (deleted)\n",
                        file.display()
                    ),
                ),
                (
                    "the record names the tree's inode",
                    format!("1000-2000 r--p 00000000 {device} {}\n", metadata.ino()),
                ),
                (
                    "the record names the tree's file",
                    format!(
                        "1000-2000 r--p 00000000 {device} {} {}\n",
                        metadata.ino(),
                        file.display()
                    ),
                ),
            ] {
                std::fs::write(process.join("maps"), &record).expect("fake subvolume mapping");
                let error = single_scan(&tree).expect_err("the single scan keeps a mapped root");
                assert!(
                    error.to_string().contains("through mmap"),
                    "{branch}: {error}"
                );
                let error = shared_scan(&tree).expect_err("the shared scan keeps a mapped root");
                assert!(
                    error.to_string().contains("retains quarantine"),
                    "{branch}: {error}"
                );
            }
        });
    }

    /// #9214: such a record is excused only when its own path proves the same inode on another device.
    #[cfg(target_os = "linux")]
    #[test]
    fn uncomparable_maps_record_is_excused_only_by_the_same_inode_on_another_device_9214() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let metadata = std::fs::metadata(&file).expect("mapped file identity");
        let tree_device = tree.root_identity().device();
        assert_eq!(
            metadata.dev(),
            tree_device,
            "a tree walk refuses a cross-device entry"
        );
        with_test_device_anonymous(tree_device, true, || {
            assert!(
                tree.contains_inode(metadata.ino()),
                "the tree holds its file"
            );
            assert!(
                tree.uncomparable_map_record_holds(metadata.ino(), None),
                "a record that cannot be resolved keeps the root"
            );
            assert!(
                tree.uncomparable_map_record_holds(
                    metadata.ino(),
                    Some((tree_device, metadata.ino()))
                ),
                "the tree's own file keeps the root"
            );
            assert!(
                !tree.uncomparable_map_record_holds(
                    metadata.ino(),
                    Some((tree_device.wrapping_add(1), metadata.ino()))
                ),
                "the same inode on another device is another file"
            );
        });
    }

    /// #9214: a record of another file, or of another file system, holds nothing, so the purge is never stopped for good.
    #[cfg(target_os = "linux")]
    #[test]
    fn maps_record_of_another_file_does_not_hold_the_tree_9214() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 112, &namespace_root, &namespace_root);
        let foreign = tempfile::NamedTempFile::new().expect("foreign mapped file");
        let foreign_metadata = foreign.as_file().metadata().expect("foreign identity");
        let tree_metadata = std::fs::metadata(&file).expect("mapped file identity");
        std::fs::write(
            process.join("maps"),
            format!(
                "1000-2000 r--p 00000000 {} {} {}\n",
                uncomparable_maps_device(foreign_metadata.dev()),
                foreign_metadata.ino(),
                foreign.path().display()
            ),
        )
        .expect("fake foreign mapping");
        with_test_device_anonymous(tree.root_identity().device(), true, || {
            let proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .expect("another file on an uncomparable device holds nothing");
            assert_eq!(proof.fixed_point_passes(), 2);
        });

        let named = named_maps_device(tree.root_identity().device());
        let (major, minor) = named.split_once(':').expect("major:minor");
        let device = proc_map_device_id(
            u64::from_str_radix(major, 16).expect("hex major device"),
            u64::from_str_radix(minor, 16).expect("hex minor device"),
        )
        .expect("platform maps device");
        assert_ne!(device, tree.root_identity().device());
        let record = format!(
            "1000-2000 r--p 00000000 {named} {} {}\n",
            tree_metadata.ino(),
            file.display()
        );
        with_test_device_anonymous(tree.root_identity().device(), false, || {
            assert!(
                !proc_map_record_holds_tree(
                    proc_temp.path(),
                    record.as_bytes(),
                    device,
                    tree_metadata.ino(),
                    &tree
                ),
                "a named device that differs from stat is another file system"
            );
        });
        let foreign_named_record = format!(
            "1000-2000 r--p 00000000 {named} {} {}\n",
            tree_metadata.ino(),
            foreign.path().display()
        );
        with_test_device_anonymous(tree.root_identity().device(), true, || {
            assert!(
                !proc_map_record_holds_tree(
                    proc_temp.path(),
                    foreign_named_record.as_bytes(),
                    device,
                    tree_metadata.ino(),
                    &tree
                ),
                "a named device outside an anonymous tree does not match by inode"
            );
        });
    }

    /// #9230: an ext4 tree ignores unrelated anonymous mappings with the same inode while still keeping a real mapping of its own file.
    #[cfg(target_os = "linux")]
    #[test]
    fn ext4_tree_ignores_unrelated_anonymous_mapping_and_keeps_real_mapping_9230() {
        assert!(proc_map_device_is_anonymous(
            proc_map_device_id(0, 42).expect("anonymous device")
        ));
        assert!(!proc_map_device_is_anonymous(
            proc_map_device_id(8, 1).expect("sda block device")
        ));
        assert!(!proc_map_device_is_anonymous(
            proc_map_device_id(259, 4).expect("nvme block device")
        ));

        let (_tree_temp, tree, file) = holder_tree_fixture();
        let metadata = std::fs::metadata(&file).expect("mapped file identity");
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 113, &namespace_root, &namespace_root);
        let single_scan = || {
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
        };
        let shared_scan = || {
            with_quarantine_holder_test_proc(proc_temp.path(), uid, || {
                SharedQuarantineHolderInventory::capture(vec![tree.clone()])
            })
            .check(&tree)
        };
        let anon_device = uncomparable_maps_device(metadata.dev());
        with_test_device_anonymous(metadata.dev(), false, || {
            for (kind, record) in [
                (
                    "deleted memfd",
                    format!(
                        "1000-2000 rw-s 00000000 {anon_device} {} /memfd:unrelated (deleted)\n",
                        metadata.ino()
                    ),
                ),
                (
                    "deleted SYSV",
                    format!(
                        "1000-2000 rw-s 00000000 {anon_device} {} /SYSV00000000 (deleted)\n",
                        metadata.ino()
                    ),
                ),
                (
                    "deleted /dev/zero",
                    format!(
                        "1000-2000 rw-s 00000000 {anon_device} {} /dev/zero (deleted)\n",
                        metadata.ino()
                    ),
                ),
                (
                    "pathless anonymous mapping",
                    format!("1000-2000 r--p 00000000 {anon_device} {}\n", metadata.ino()),
                ),
            ] {
                std::fs::write(process.join("maps"), &record).expect("fake anonymous mapping");
                let proof = single_scan()
                    .unwrap_or_else(|error| panic!("{kind} must not hold ext4 tree: {error}"));
                assert_eq!(proof.fixed_point_passes(), 2);
                let proof = shared_scan().unwrap_or_else(|error| {
                    panic!("{kind} must not hold ext4 tree in shared scan: {error}")
                });
                assert_eq!(proof.fixed_point_passes(), 2);
            }

            let real_record = format!(
                "1000-2000 r--p 00000000 {:x}:{:x} {} {}\n",
                nix::libc::major(metadata.dev() as _),
                nix::libc::minor(metadata.dev() as _),
                metadata.ino(),
                file.display()
            );
            std::fs::write(process.join("maps"), &real_record).expect("fake real mapping");
            let error = single_scan().expect_err("real mapping keeps ext4 tree");
            assert!(error.to_string().contains("through mmap"), "{error}");
            let error = shared_scan().expect_err("real mapping keeps ext4 tree in shared scan");
            assert!(error.to_string().contains("retains quarantine"), "{error}");
        });
    }

    /// #9230: an overlayfs tree over ext4 has an anonymous `stat` device and a named `maps` device, so a mapping of its file is kept by path.
    #[cfg(target_os = "linux")]
    #[test]
    fn overlay_tree_over_ext4_keeps_mapped_file_by_path_9230() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let metadata = std::fs::metadata(&file).expect("mapped file identity");
        let backing_ext4 = named_maps_device(metadata.dev());
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 114, &namespace_root, &namespace_root);
        let single_scan = || {
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
        };
        let shared_scan = || {
            with_quarantine_holder_test_proc(proc_temp.path(), uid, || {
                SharedQuarantineHolderInventory::capture(vec![tree.clone()])
            })
            .check(&tree)
        };
        with_test_device_anonymous(metadata.dev(), true, || {
            for (branch, record) in [
                (
                    "live overlay file backed by ext4",
                    format!(
                        "1000-2000 r--p 00000000 {backing_ext4} 987654321 {}\n",
                        file.display()
                    ),
                ),
                (
                    "deleted overlay file backed by ext4",
                    format!(
                        "1000-2000 r--p 00000000 {backing_ext4} 987654321 {} (deleted)\n",
                        file.display()
                    ),
                ),
            ] {
                std::fs::write(process.join("maps"), &record).expect("fake overlay mapping");
                let error = single_scan().expect_err("single scan keeps overlay tree");
                assert!(
                    error.to_string().contains("through mmap"),
                    "{branch}: {error}"
                );
                let error = shared_scan().expect_err("shared scan keeps overlay tree");
                assert!(
                    error.to_string().contains("retains quarantine"),
                    "{branch}: {error}"
                );
            }

            let original_root = PathBuf::from("/overlay/original-sandbox");
            std::fs::write(
                process.join("maps"),
                format!(
                    "1000-2000 r--p 00000000 {backing_ext4} 987654321 {}/mapped\n",
                    original_root.display()
                ),
            )
            .expect("fake overlay original-root mapping");
            let error = with_quarantine_holder_test_proc(proc_temp.path(), uid, || {
                SharedQuarantineHolderInventory::capture_with_options(
                    vec![tree.clone()],
                    vec![original_root],
                    None,
                )
            })
            .check(&tree)
            .expect_err("shared scan keeps overlay tree by original root path");
            assert!(error.to_string().contains("retains quarantine"), "{error}");

            std::fs::write(
                process.join("maps"),
                format!(
                    "1000-2000 r--p 00000000 {backing_ext4} {} /usr/lib/unrelated.so\n",
                    metadata.ino()
                ),
            )
            .expect("fake unrelated ext4 mapping");
            assert_eq!(
                single_scan()
                    .expect("unrelated ext4 file does not hold overlay tree")
                    .fixed_point_passes(),
                2
            );
            assert_eq!(
                shared_scan()
                    .expect("unrelated ext4 file does not hold overlay tree in shared scan")
                    .fixed_point_passes(),
                2
            );
        });
    }

    /// #9230: a shared scan over several btrfs subvolumes marks only the subvolume a record resolves to and excuses another device with the same inode.
    #[cfg(target_os = "linux")]
    #[test]
    fn shared_scan_resolves_btrfs_subvolume_collision_to_one_device_9230() {
        let subvol_a = proc_map_device_id(0, 0x40).expect("first btrfs subvolume device");
        let subvol_b = proc_map_device_id(0, 0x41).expect("second btrfs subvolume device");
        let subvol_other = proc_map_device_id(0, 0x42).expect("unrelated btrfs subvolume device");
        let ext4_device = proc_map_device_id(8, 1).expect("ext4 device");
        let shared_inode = 42_000_u64;

        let make_references = || QuarantineHolderReferences {
            trees: &[],
            original_roots: &[],
            all_devices: HashSet::from([subvol_a, subvol_b, ext4_device]),
            anonymous_devices: HashSet::from([subvol_a, subvol_b]),
            all_identities: HashSet::from([
                (subvol_a, shared_inode),
                (subvol_b, shared_inode),
                (ext4_device, shared_inode),
            ]),
            identities: Default::default(),
            paths: Default::default(),
            pending_identities: Default::default(),
            pending_paths: Default::default(),
        };

        let references = make_references();
        assert!(references.contains_inode(shared_inode));
        references.begin_task();
        assert!(
            !references.uncomparable_map_record_holds(shared_inode, Some((subvol_a, shared_inode)))
        );
        references.finish_task(true);
        assert_eq!(
            references.identities.into_inner(),
            HashSet::from([(subvol_a, shared_inode)]),
            "resolving to the first subvolume marks only the first subvolume"
        );

        let references = make_references();
        references.begin_task();
        assert!(
            !references
                .uncomparable_map_record_holds(shared_inode, Some((subvol_other, shared_inode)))
        );
        references.finish_task(true);
        assert!(
            references.identities.into_inner().is_empty(),
            "same inode on another device holds no subvolume in the shared scan"
        );

        for (case, resolved) in [
            ("unresolved record", None),
            (
                "replaced file with different inode",
                Some((subvol_other, shared_inode + 1)),
            ),
        ] {
            let references = make_references();
            references.begin_task();
            assert!(!references.uncomparable_map_record_holds(shared_inode, resolved));
            references.finish_task(true);
            assert_eq!(
                references.identities.into_inner(),
                HashSet::from([(subvol_a, shared_inode), (subvol_b, shared_inode)]),
                "{case} marks only anonymous-device subvolumes, never the ext4 tree"
            );
        }

        let (tree_temp, tree_a, file_a) = holder_tree_fixture();
        let metadata_a = std::fs::metadata(&file_a).expect("first subvolume file identity");
        let dev_a = metadata_a.dev();
        let ino = metadata_a.ino();
        let dev_b = proc_map_device_id(
            0,
            (nix::libc::minor(dev_a as _) as u64).wrapping_add(1).max(1),
        )
        .expect("second synthetic subvolume device");
        assert_ne!(dev_a, dev_b);
        let superblock = format!(
            "00:{:x}",
            (nix::libc::minor(dev_a as _) as u64).wrapping_add(2).max(2)
        );
        let alias = tree_temp.path().join("bind-alias");
        std::fs::hard_link(&file_a, &alias).expect("alias sharing first subvolume identity");
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 115, Path::new("/"), &namespace_root);
        let trees = [tree_a];

        with_test_device_anonymous(dev_a, true, || {
            for (branch, mapped_path) in [
                ("path outside tree root resolves to first subvolume", &alias),
                (
                    "path inside first tree root resolves to first subvolume",
                    &file_a,
                ),
            ] {
                std::fs::write(
                    process.join("maps"),
                    format!(
                        "1000-2000 r--p 00000000 {superblock} {ino} {}\n",
                        mapped_path.display()
                    ),
                )
                .expect("fake btrfs superblock mapping");
                let references = QuarantineHolderReferences {
                    trees: &trees,
                    original_roots: &[],
                    all_devices: HashSet::from([dev_a, dev_b]),
                    anonymous_devices: HashSet::from([dev_a, dev_b]),
                    all_identities: HashSet::from([(dev_a, ino), (dev_b, ino)]),
                    identities: Default::default(),
                    paths: Default::default(),
                    pending_identities: Default::default(),
                    pending_paths: Default::default(),
                };
                let mut exemptions = TrustedPlatformExemptionCounts::default();
                scan_quarantine_holders(
                    proc_temp.path(),
                    uid,
                    &references,
                    StdInstant::now() + Duration::from_secs(5),
                    QuarantineHolderScanLimits::default(),
                    &mut exemptions,
                )
                .expect("shared holder scan completes");
                let held = references.identities.into_inner();
                assert!(
                    held.contains(&(dev_a, ino)),
                    "{branch}: first subvolume must be held"
                );
                assert!(
                    !held.contains(&(dev_b, ino)),
                    "{branch}: second subvolume must remain free"
                );
            }
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn proc_map_device_identity_rejects_oversized_macos_components() {
        for (major, minor) in [(0x100, 0), (0, 0x0100_0000)] {
            assert!(
                proc_map_device_id(major, minor).is_err(),
                "oversized macOS device component {major:x}:{minor:x} must fail closed"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_detects_divergent_namespace_holders() {
        for kind in ["cwd", "fd", "mmap", "mount", "io_uring"] {
            let (tree_temp, tree, file) = holder_tree_fixture();
            let proc_temp = tempfile::tempdir().expect("fake proc root");
            let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
            let cwd = if kind == "cwd" {
                tree.root()
            } else {
                namespace_root.as_path()
            };
            let process = write_fake_holder_process(proc_temp.path(), 101, &namespace_root, cwd);
            std::fs::remove_file(process.join("ns/mnt")).expect("remove shared namespace identity");
            std::fs::write(process.join("ns/mnt"), "private namespace\n")
                .expect("write divergent namespace identity");
            match kind {
                "fd" => std::os::unix::fs::symlink(&file, process.join("fd/3"))
                    .expect("fake retained fd"),
                "mmap" => {
                    let metadata = std::fs::metadata(&file).expect("mapped file identity");
                    std::fs::write(
                        process.join("maps"),
                        format!(
                            "1000-2000 rw-s 00000000 {:x}:{:x} {} {}\n",
                            nix::libc::major(metadata.dev() as _),
                            nix::libc::minor(metadata.dev() as _),
                            metadata.ino(),
                            file.display()
                        ),
                    )
                    .expect("fake shared mapping");
                }
                "mount" => {
                    std::os::unix::fs::symlink(tree.root(), namespace_root.join("alias"))
                        .expect("fake bind-mount target");
                    std::fs::write(
                        process.join("mountinfo"),
                        format!(
                            "2 1 00:00 {} /alias rw - none none rw\n",
                            tree.root().display()
                        ),
                    )
                    .expect("fake bind mount inventory");
                }
                "io_uring" => {
                    std::os::unix::fs::symlink("anon_inode:[io_uring]", process.join("fd/7"))
                        .expect("fake io_uring descriptor");
                    std::os::unix::fs::symlink(&file, namespace_root.join("registered"))
                        .expect("fake registered file namespace path");
                    std::fs::write(
                        process.join("fdinfo/7"),
                        "pos:\t0\nflags:\t02000002\nUserFiles:\t1\n    0: /registered\nUserBufs:\t0\n",
                    )
                    .expect("fake io_uring fdinfo");
                }
                "cwd" => {}
                _ => unreachable!(),
            }

            let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .expect_err("same-UID tree holder must retain quarantine");
            assert!(
                error.to_string().contains(kind),
                "{kind} holder evidence was not identified: {error}"
            );
            drop(tree_temp);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn io_uring_fdinfo_proof_fails_closed_on_ambiguous_or_bounded_inventory() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (_uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 151, &namespace_root, &namespace_root);
        std::os::unix::fs::symlink(&file, namespace_root.join("registered"))
            .expect("fake registered file namespace path");
        let deadline = StdInstant::now() + Duration::from_secs(1);

        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fixed file");
        let ordinary = b"UserFiles:\t2\n    0: /outside\n    1: /registered\nUserBufs:\t0\n";
        assert!(
            process_io_uring_fdinfo_holds_tree(&process, ordinary, &tree, 2, deadline)
                .expect("canonical io_uring fdinfo"),
            "a registered quarantine inode must be detected"
        );
        assert!(
            process_io_uring_fdinfo_holds_tree(&process, ordinary, &tree, 1, deadline).is_err(),
            "the declared fixed-file table must be bounded"
        );
        for malformed in [
            b"UserBufs:\t0\n".as_slice(),
            b"UserFiles:\t1\n    0: /outside\n".as_slice(),
            b"UserFiles:\t1\n    0: /registered\\040(deleted)\nUserBufs:\t0\n".as_slice(),
            b"UserFiles:\t2\n    1: /outside\n    0: /registered\nUserBufs:\t0\n".as_slice(),
        ] {
            assert!(
                process_io_uring_fdinfo_holds_tree(&process, malformed, &tree, 2, deadline)
                    .is_err(),
                "ambiguous io_uring fdinfo must fail closed"
            );
        }

        std::os::unix::fs::symlink("anon_inode:[io_uring]", process.join("fd/9"))
            .expect("fake unreadable io_uring descriptor");
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            std::fs::metadata(proc_temp.path())
                .expect("fake proc identity")
                .uid(),
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("missing io_uring fdinfo must fail closed");
        assert!(
            error.to_string().contains("fd target disappeared")
                || error.to_string().contains("fdinfo"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_fd_target_reuse_fails_the_pass() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 171, &namespace_root, &namespace_root);
        let first = namespace_root.join("first");
        let second = namespace_root.join("second");
        std::fs::write(&first, "first\n").expect("first fd target");
        std::fs::write(&second, "second\n").expect("second fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&first, &descriptor).expect("initial fd target");
        let replacement = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&replacement).expect("remove initial fd target");
                std::os::unix::fs::symlink(&second, &replacement)
                    .expect("replace fd target during proof");
            }));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("fd target reuse must fail the holder pass");
        assert!(error.to_string().contains("fd target changed"), "{error}");

        std::fs::remove_file(&descriptor).expect("remove replacement fd target");
        std::os::unix::fs::symlink(&first, &descriptor).expect("restored fd target");
        let replaced_path = first.clone();
        let retired_path = namespace_root.join("retired-first");
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&replaced_path, retired_path)
                    .expect("retire original same-path fd target");
                std::fs::write(replaced_path, "replacement\n")
                    .expect("replace same-path fd identity");
            }));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("same-label fd reuse must fail the holder pass");
        assert!(error.to_string().contains("fd identity changed"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_tolerates_fd_churn_on_devices_outside_the_tree() {
        let (_tree_temp, tree, retained) = holder_tree_fixture();
        let tree_device = std::fs::metadata(&retained).expect("tree file").dev();
        let null = Path::new("/dev/null");
        let zero = Path::new("/dev/zero");
        let foreign = std::fs::metadata(null).expect("/dev/null").dev();
        assert_ne!(
            foreign, tree_device,
            "fixture needs a device outside the tree"
        );
        assert!(!tree.contains_device(foreign));
        assert!(tree.contains_device(tree_device));

        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 173, &namespace_root, &namespace_root);
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(null, &descriptor).expect("initial foreign fd target");
        let replacement = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&replacement).expect("remove initial fd target");
                std::os::unix::fs::symlink(zero, &replacement).expect("replace fd target");
            }));
        });
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("churn between objects outside the tree must not fail the pass");

        // The same churn ending on the tree's device stays fail-closed.
        std::fs::remove_file(&descriptor).expect("remove replacement fd target");
        std::os::unix::fs::symlink(null, &descriptor).expect("restored foreign fd target");
        let onto_tree_device = namespace_root.join("same-device");
        std::fs::write(&onto_tree_device, "same device\n").expect("same-device target");
        let replacement = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&replacement).expect("remove initial fd target");
                std::os::unix::fs::symlink(&onto_tree_device, &replacement)
                    .expect("replace fd target with a same-device file");
            }));
        });
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("churn onto the tree's device must fail the pass");
        assert!(error.to_string().contains("fd target changed"), "{error}");

        // A descriptor that holds a tree entry is still refused outright.
        std::fs::remove_file(&descriptor).expect("remove same-device fd target");
        std::os::unix::fs::symlink(&retained, &descriptor).expect("retained tree fd target");
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a real holder is still refused");
        assert!(error.to_string().contains("through fd"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_refuses_fd_reuse_as_io_uring_during_the_pass() {
        // A foreign-device fd reused as an io_uring between the reads could
        // retain tree files as fixed files; the drift must fail the pass
        // rather than take the foreign-device skip.
        let (_tree_temp, tree, _retained) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 174, &namespace_root, &namespace_root);
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink("/dev/null", &descriptor).expect("initial foreign fd target");
        let replacement = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&replacement).expect("remove initial fd target");
                std::os::unix::fs::symlink("anon_inode:[io_uring]", &replacement)
                    .expect("reuse the fd as an io_uring");
            }));
        });
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("fd reuse as an io_uring during the pass must fail closed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_accepts_fd_closed_before_initial_read() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 172, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_BEFORE_READ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd before initial read");
            }));
        });

        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("a descriptor proven closed before its initial read is not incomplete inventory");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_accepts_fd_closed_after_identity_read() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 173, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd after identity read");
            }));
        });

        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("a descriptor proven closed during revalidation is not incomplete inventory");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_accepts_fd_closed_between_revalidation_reads() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 175, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd after revalidated target read");
            }));
        });

        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("a final both-ENOENT observation must confirm the fd closed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_accepts_fd_closed_after_missing_revalidation_target() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 176, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let removed_before_target = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(removed_before_target)
                    .expect("close fd before revalidated target read");
            }));
        });
        let reopened_before_identity = descriptor.clone();
        let reopened_target = outside.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::os::unix::fs::symlink(reopened_target, reopened_before_identity)
                    .expect("reopen fd before revalidated identity read");
            }));
        });
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_FINAL_CONFIRM_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd before final confirmation");
            }));
        });

        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("a final both-ENOENT observation must confirm the reopened fd closed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_partial_close_reuse_to_nonholder_fails() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 177, &namespace_root, &namespace_root);
        let first = namespace_root.join("first");
        let second = namespace_root.join("second");
        std::fs::write(&first, "first\n").expect("first fd target");
        std::fs::write(&second, "second\n").expect("second fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&first, &descriptor).expect("initial fd target");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd after revalidated target read");
            }));
        });
        let reused = descriptor.clone();
        QUARANTINE_HOLDER_FD_FINAL_CONFIRM_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::os::unix::fs::symlink(second, reused)
                    .expect("reuse fd number for a nonholder");
            }));
        });

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a live or reused nonholder fd must fail the close proof");
        assert!(error.to_string().contains("live or was reused"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_partial_close_reuse_to_holder_is_holder_winning() {
        let (_tree_temp, tree, retained) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 178, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing).expect("close fd after revalidated target read");
            }));
        });
        let reused = descriptor.clone();
        QUARANTINE_HOLDER_FD_FINAL_CONFIRM_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::os::unix::fs::symlink(retained, reused)
                    .expect("reuse fd number for quarantine holder");
            }));
        });

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a holder observed during final confirmation must retain quarantine");
        assert!(error.to_string().contains("through fd"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_confirmed_close_preserves_prior_fdinfo_failure() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 179, &namespace_root, &namespace_root);
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink("anon_inode:[io_uring]", &descriptor)
            .expect("fake io_uring descriptor");
        std::fs::write(process.join("fdinfo/4"), "UserFiles:\t0\n")
            .expect("malformed io_uring fdinfo");
        let closing = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_BETWEEN_READS_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(closing)
                    .expect("close io_uring fd after revalidated target read");
            }));
        });

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a confirmed close must not erase prior malformed fdinfo evidence");
        assert!(error.to_string().contains("io_uring fdinfo"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_fd_number_reuse_opened_to_holder_is_holder_winning() {
        let (_tree_temp, tree, retained) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 174, &namespace_root, &namespace_root);
        let outside = namespace_root.join("outside");
        std::fs::write(&outside, "outside\n").expect("outside fd target");
        let descriptor = process.join("fd/4");
        std::os::unix::fs::symlink(&outside, &descriptor).expect("initial fd target");
        let reused = descriptor.clone();
        QUARANTINE_HOLDER_FD_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&reused).expect("close initial fd");
                std::os::unix::fs::symlink(retained, reused)
                    .expect("reuse fd number for quarantine holder");
            }));
        });

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a reused fd number opened to the quarantine must retain it");
        assert!(error.to_string().contains("through fd"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_requires_two_empty_passes_and_stable_task_namespace() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 202, &namespace_root, &namespace_root);

        let first_proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("two complete empty holder passes");
        assert_eq!(first_proof.fixed_point_passes(), 2);
        assert!(first_proof.evidence_digest().starts_with("sha256:"));
        // The persisted digest binds no device; the legacy twin still does (#7025).
        assert!(first_proof.legacy_evidence_digest().starts_with("sha256:"));
        assert_ne!(
            first_proof.evidence_digest(),
            first_proof.legacy_evidence_digest()
        );
        let replayed_proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("replay identical empty holder proof");
        assert_eq!(replayed_proof, first_proof);

        let late_fd = process.join("fd/9");
        let late_file = file.clone();
        QUARANTINE_HOLDER_BETWEEN_PASSES_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::os::unix::fs::symlink(late_file, late_fd).expect("late retained descriptor");
            }));
        });
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .is_err(),
            "a holder introduced between empty passes must be observed"
        );
        std::fs::remove_file(process.join("fd/9")).expect("remove late fd fixture");

        std::fs::remove_file(process.join("ns/mnt")).expect("remove shared namespace marker");
        std::fs::write(process.join("ns/mnt"), "private namespace\n")
            .expect("divergent namespace marker");
        let divergent_proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("a stable divergent namespace with complete empty inventories is safe");
        assert_eq!(divergent_proof, first_proof);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_rejects_mount_namespace_drift() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 203, &namespace_root, &namespace_root);
        let namespace = process.join("ns/mnt");
        QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&namespace).expect("remove initial namespace identity");
                std::fs::write(&namespace, "replacement namespace\n")
                    .expect("replace namespace identity");
            }));
        });

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("mount namespace drift during inventory must fail closed");
        assert!(
            error.to_string().contains("mount namespace drifted"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_never_resolves_an_autofs_trigger_directory() {
        // #1117: resolving an untriggered automount point starts the mount and
        // blocks the proof until it settles. The fake namespace has no
        // /mnt/backup, so any resolution attempt would fail the proof as a
        // vanished mountpoint instead of passing it.
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 404, &namespace_root, &namespace_root);
        let rootfs = "1 0 00:00 / / rw - rootfs rootfs rw\n";
        let autofs_options = "rw,fd=90,pgrp=1,timeout=120,minproto=5,maxproto=5,direct";
        std::fs::write(
            process.join("mountinfo"),
            format!(
                "{rootfs}2 1 0:63 / /mnt/backup rw,relatime shared:9 - autofs systemd-1 \
                 {autofs_options}\n"
            ),
        )
        .expect("fake mountinfo with an automount trigger");
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("an automount trigger outside the tree holds nothing and is not resolved");

        // A mount at or below the quarantined tree still holds it, autofs or not.
        std::fs::write(
            process.join("mountinfo"),
            format!(
                "{rootfs}2 1 0:63 / {} rw,relatime shared:9 - autofs systemd-1 {autofs_options}\n",
                tree.root().display()
            ),
        )
        .expect("fake mountinfo with an automount inside the tree");
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("an automount inside the tree retains it");
        assert!(
            error
                .to_string()
                .contains("retains quarantine through mount"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_excuses_an_unresolvable_mount_of_another_superblock() {
        // #1226: systemd masks /run/credentials with a mode-000 directory in
        // a sandboxed unit's namespace, so its credential tmpfs mounts never
        // resolve. A mount of another superblock cannot expose the tree; a
        // mount of the tree's own device under the same mask still retains.
        // SAFETY: `geteuid` has no preconditions and cannot mutate state.
        if unsafe { nix::libc::geteuid() } == 0 {
            return; // root ignores the mode-000 mask the fixture relies on
        }
        use std::os::unix::fs::PermissionsExt;
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 405, &namespace_root, &namespace_root);
        let masked = namespace_root.join("run/credentials");
        std::fs::create_dir_all(masked.join("systemd-journald.service"))
            .expect("masked credential mountpoint");
        std::fs::set_permissions(&masked, std::fs::Permissions::from_mode(0o000))
            .expect("mask credential directory");
        let rootfs = "1 0 00:00 / / rw - rootfs rootfs rw\n";
        let prove = |device: String| {
            std::fs::write(
                process.join("mountinfo"),
                format!(
                    "{rootfs}2 1 {device} / /run/credentials/systemd-journald.service \
                     ro,nosuid shared:9 - tmpfs tmpfs ro,mode=700\n"
                ),
            )
            .expect("fake mountinfo with a masked mount");
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
        };

        let tree_device = tree.root_identity().device();
        let foreign = (nix::libc::major(tree_device) ^ 0x7ff) & 0xfff;
        let other_superblock = prove(format!("{foreign}:999999"));
        let tree_superblock = prove(format!(
            "{}:{}",
            nix::libc::major(tree_device),
            nix::libc::minor(tree_device)
        ));
        std::fs::set_permissions(&masked, std::fs::Permissions::from_mode(0o700))
            .expect("unmask credential directory for cleanup");
        other_superblock.expect("an unresolvable mount of another superblock cannot hold the tree");
        let error =
            tree_superblock.expect_err("an unresolvable mount of the tree's superblock retains it");
        assert!(
            error
                .to_string()
                .contains("mount namespace path resolution denied for pid 405"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_proof_fails_closed_on_proc_denial_and_work_bounds() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let process =
            write_fake_holder_process(proc_temp.path(), 303, &namespace_root, &namespace_root);
        std::fs::remove_file(process.join("maps")).expect("remove maps inventory");
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .is_err(),
            "an unreadable live inventory must fail closed"
        );
        std::fs::write(process.join("maps"), "").expect("restore maps inventory");
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits {
                    max_proc_entries: 0,
                    ..QuarantineHolderScanLimits::default()
                },
            )
            .is_err(),
            "a process work-bound overrun must fail closed"
        );
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits {
                    max_task_entries: 0,
                    ..QuarantineHolderScanLimits::default()
                },
            )
            .is_err(),
            "a task work-bound overrun must fail closed"
        );
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits {
                    max_maps_records: 0,
                    ..QuarantineHolderScanLimits::default()
                },
            )
            .is_ok(),
            "an empty maps inventory remains within a zero-record bound"
        );
        assert!(
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits {
                    total_deadline: Duration::ZERO,
                    ..QuarantineHolderScanLimits::default()
                },
            )
            .is_err(),
            "an exhausted holder-proof deadline must fail closed"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_scans_live_siblings_after_leader_zombie() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        write_fake_holder_task(
            proc_temp.path(),
            404,
            404,
            &namespace_root,
            &namespace_root,
            b'Z',
            5001,
        );
        let worker = write_fake_holder_task(
            proc_temp.path(),
            404,
            405,
            &namespace_root,
            &namespace_root,
            b'S',
            5002,
        );
        std::os::unix::fs::symlink(file, worker.join("fd/8")).expect("worker-private retained fd");

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a live sibling must be scanned after its leader becomes a zombie");
        assert!(error.to_string().contains("tid 405"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_rejects_ambiguous_task_group_binding() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let task =
            write_fake_holder_process(proc_temp.path(), 406, &namespace_root, &namespace_root);
        std::fs::write(
            task.join("status"),
            format!("Pid:\t406\nTgid:\t999\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .expect("drifting task status");

        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a task may not inherit a different TGID's inventory or trust class");
        assert!(
            error.to_string().contains("status identity drifted"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trusted_systemd_permission_exemptions_are_explicit_and_holder_losing() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let task =
            write_fake_holder_process(proc_temp.path(), 407, &namespace_root, &namespace_root);
        let process = proc_temp.path().join("407");
        let mut stat_fields = vec!["0".to_string(); 20];
        stat_fields[0] = "S".into();
        stat_fields[1] = "1".into();
        stat_fields[19] = "6001".into();
        std::fs::write(
            process.join("stat"),
            format!("407 (systemd) {}\n", stat_fields.join(" ")),
        )
        .expect("trusted systemd stat");
        write_fake_platform_status(&process, 407, uid, uid);
        // PID 1 reports this process as user@UID.service's main PID (#4491).
        set_fake_user_manager_main_pid(proc_temp.path(), uid, 407);

        let denied = proc_temp.path().join("denied");
        std::fs::create_dir(&denied).expect("denied inventory parent");
        std::fs::write(denied.join("target"), "denied\n").expect("denied inventory target");
        std::fs::remove_file(task.join("cwd")).expect("replace cwd inventory");
        std::fs::remove_file(task.join("root")).expect("replace root inventory");
        std::fs::remove_file(task.join("ns/mnt")).expect("replace namespace inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("cwd"))
            .expect("denied cwd inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("root"))
            .expect("denied root inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("ns/mnt"))
            .expect("denied namespace inventory");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000))
            .expect("deny inventory traversal");
        std::fs::set_permissions(task.join("fd"), std::fs::Permissions::from_mode(0o000))
            .expect("deny fd inventory");
        std::fs::set_permissions(task.join("maps"), std::fs::Permissions::from_mode(0o000))
            .expect("deny maps inventory");
        let _restore_modes = RestoreFixtureModes(vec![
            (denied.clone(), 0o700),
            (task.join("fd"), 0o700),
            (task.join("maps"), 0o600),
        ]);

        let proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("exact systemd class may record permission-only platform exemptions");
        assert_eq!(proof.trusted_platform_exemptions(), 2);
        assert!(
            proof
                .trusted_platform_exemptions_digest()
                .starts_with("sha256:")
        );

        // Flip scheduling state between authentication and the final inventory
        // reauthentication. Permission exemptions must survive every live state.
        for state in [b'R', b'D', b'S'] {
            let process = process.clone();
            QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    change_fake_platform_state(&process, state);
                }));
            });
            let current = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .expect("live run-state changes preserve the permission exemption");
            assert_eq!(current, proof);
        }
        for drift in ["start", "main pid", "dead"] {
            let hook_process = process.clone();
            let hook_proc_root = proc_temp.path().to_path_buf();
            QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || match drift {
                    "start" => write_fake_platform_stat(&hook_process, 407, "systemd", 1, 6002),
                    // PID 1 now reports another main process (#4491).
                    "main pid" => set_fake_user_manager_main_pid(&hook_proc_root, uid, 408),
                    _ => change_fake_platform_state(&hook_process, b'Z'),
                }));
            });
            let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_temp.path(),
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
            .expect_err("incarnation, trust boundary, and liveness drift still fail closed");
            assert!(
                error
                    .to_string()
                    .contains("trusted-platform identity drifted"),
                "{drift}: {error}"
            );
            write_fake_platform_stat(&process, 407, "systemd", 1, 6001);
            set_fake_user_manager_main_pid(proc_temp.path(), uid, 407);
        }

        std::fs::write(task.join("mountinfo"), "2 1 00:00 / / rw\n")
            .expect("malformed trusted mount inventory");
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("malformed readable inventory may not receive a platform exemption");
        assert!(
            error.to_string().contains("mount inventory proof"),
            "{error}"
        );

        std::fs::write(
            task.join("mountinfo"),
            format!(
                "2 1 00:00 {} {} rw - none none rw\n",
                tree.root().display(),
                tree.root().display()
            ),
        )
        .expect("lexical quarantine mount");
        let error = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_temp.path(),
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("an observed holder must win over trusted-platform permission exemptions");
        assert!(error.to_string().contains("mount"), "{error}");

        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o700))
            .expect("restore denied fixture parent");
        std::fs::set_permissions(task.join("fd"), std::fs::Permissions::from_mode(0o700))
            .expect("restore fd fixture");
        std::fs::set_permissions(task.join("maps"), std::fs::Permissions::from_mode(0o600))
            .expect("restore maps fixture");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trusted_sd_pam_identity_ignores_live_parent_state_but_requires_same_incarnation() {
        let proc_temp = tempfile::tempdir().expect("fake platform proc root");
        let proc_root = proc_temp.path();
        let uid = std::fs::metadata(proc_root).unwrap().uid();
        for (pid, comm, parent) in [(410, "systemd", 1), (411, "(sd-pam)", 410)] {
            let root = proc_root.join(pid.to_string());
            std::fs::create_dir(&root).unwrap();
            write_fake_platform_stat(&root, pid, comm, parent, pid as u64);
        }
        set_fake_user_manager_main_pid(proc_root, uid, 410);
        let identity = authenticate_trusted_platform_process(proc_root, 411, uid)
            .unwrap()
            .unwrap();
        for state in [b'R', b'D', b'S'] {
            for pid in [410, 411] {
                change_fake_platform_state(&proc_root.join(pid.to_string()), state);
            }
            assert_eq!(
                authenticate_trusted_platform_process(proc_root, 411, uid).unwrap(),
                Some(identity)
            );
        }
        for pid in [410, 411] {
            let root = proc_root.join(pid.to_string());
            change_fake_platform_state(&root, b'Z');
            assert!(
                authenticate_trusted_platform_process(proc_root, 411, uid)
                    .unwrap()
                    .is_none()
            );
            change_fake_platform_state(&root, b'S');
        }
        write_fake_platform_stat(&proc_root.join("410"), 410, "systemd", 1, 999);
        let replacement = authenticate_trusted_platform_process(proc_root, 411, uid)
            .unwrap()
            .unwrap();
        assert_ne!(
            replacement, identity,
            "parent start time still pins the incarnation"
        );
    }

    /// #4438: a desktop launcher moved the hub's sd-pam into a Chrome app
    /// scope. Placement is user-writable, so it neither grants nor denies
    /// trust (#4491): the never-executed direct child of PID 1's MainPID is
    /// sd-pam in any cgroup; an executed child of that manager is not.
    #[cfg(target_os = "linux")]
    #[test]
    fn relocated_sd_pam_is_trusted_by_its_lineage_not_its_cgroup_4438() {
        let proc_temp = tempfile::tempdir().expect("fake platform proc root");
        let proc_root = proc_temp.path();
        let uid = std::fs::metadata(proc_root).unwrap().uid();
        let manager = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service");
        let write = |pid: i32, comm: &str, parent: i32, start: u64, cgroup: &str| {
            let root = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&root).unwrap();
            write_fake_platform_stat(&root, pid, comm, parent, start);
            std::fs::write(root.join("cgroup"), format!("{cgroup}\n")).unwrap();
        };
        write(1501, "systemd", 1, 2530, &format!("{manager}/init.scope"));
        set_fake_user_manager_main_pid(proc_root, uid, 1501);
        let app_scope = format!("{manager}/app.slice/app-com.google.Chrome-1503.scope");
        for cgroup in [
            app_scope.clone(),
            format!("{manager}/init.scope"),
            format!("{manager}/session.slice/pipewire.service"),
        ] {
            write(1503, "(sd-pam)", 1501, 2531, &cgroup);
            let identity = authenticate_trusted_platform_process(proc_root, 1503, uid)
                .unwrap()
                .unwrap_or_else(|| panic!("genuine sd-pam in {cgroup} is trusted"));
            assert_eq!(identity.class, TrustedPlatformProcessClass::SystemdSdPam);
            assert_eq!(identity.parent_pid, 1501);
            assert_eq!(identity.parent_start_time, Some(2530));
        }
        // A later child of the manager that executed and renamed itself.
        let root = proc_root.join("1600");
        std::fs::create_dir_all(&root).unwrap();
        write_fake_platform_stat_with_flags(&root, 1600, "(sd-pam)", 1501, 9000, 0x0040_0100);
        std::fs::write(root.join("cgroup"), format!("{app_scope}\n")).unwrap();
        assert_eq!(
            authenticate_trusted_platform_process(proc_root, 1600, uid).unwrap(),
            None
        );
    }

    /// #4480: an ordinary user service the manager started, like the hub's
    /// pipewire (pid 1515, nine ticks after its manager), renamed to
    /// `(sd-pam)`, is never the manager's sd-pam: it executed its own binary,
    /// which clears `PF_FORKNOEXEC`. That holds in its own service cgroup, in
    /// an app scope and after it moved itself into init.scope.
    #[cfg(target_os = "linux")]
    #[test]
    fn early_user_service_renamed_sd_pam_is_not_trusted_4480() {
        let proc_temp = tempfile::tempdir().expect("fake platform proc root");
        let proc_root = proc_temp.path();
        let uid = std::fs::metadata(proc_root).unwrap().uid();
        let manager = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service");
        let write = |pid: i32, comm: &str, flags: u64, cgroup: &str| {
            let root = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&root).unwrap();
            let (parent, start) = if pid == 1501 { (1, 2530) } else { (1501, 2539) };
            write_fake_platform_stat_with_flags(&root, pid, comm, parent, start, flags);
            std::fs::write(root.join("cgroup"), format!("{cgroup}\n")).unwrap();
        };
        // The hub's observed /proc values (#4478).
        write(
            1501,
            "systemd",
            0x0040_0100,
            &format!("{manager}/init.scope"),
        );
        set_fake_user_manager_main_pid(proc_root, uid, 1501);
        let cgroups = [
            format!("{manager}/session.slice/pipewire.service"),
            format!("{manager}/app.slice/app-com.google.Chrome-1515.scope"),
            format!("{manager}/init.scope"),
        ];
        for cgroup in &cgroups {
            write(1515, "(sd-pam)", 0x0040_0140, cgroup);
            assert_eq!(
                authenticate_trusted_platform_process(proc_root, 1515, uid)
                    .unwrap()
                    .map(|identity| identity.class),
                Some(TrustedPlatformProcessClass::SystemdSdPam),
                "the never-executed child in {cgroup}"
            );
            for (shape, comm, flags) in [
                ("ordinary exec'd service", "(sd-pam)", 0x0040_0000),
                ("exec'd, other flags", "(sd-pam)", 0x0040_0100),
                ("not the exact comm", "sd-pam", 0x0040_0140),
            ] {
                write(1515, comm, flags, cgroup);
                assert_eq!(
                    authenticate_trusted_platform_process(proc_root, 1515, uid).unwrap(),
                    None,
                    "{shape} in {cgroup}"
                );
            }
        }
        // Unparseable flags (a readable stat, valid start) trust nothing.
        let root = proc_root.join("1515");
        let mut fields = vec!["0".to_string(); 20];
        fields[0] = "S".into();
        fields[1] = "1501".into();
        fields[6] = "flags".into();
        fields[19] = "2539".into();
        std::fs::write(
            root.join("stat"),
            format!("1515 ((sd-pam)) {}\n", fields.join(" ")),
        )
        .unwrap();
        assert_eq!(
            authenticate_trusted_platform_process(proc_root, 1515, uid).unwrap(),
            None
        );
    }

    /// #4491: a same-UID executable M led its own session, renamed itself
    /// `systemd`, was adopted by PID 1 and moved itself into init.scope; its
    /// fork H never executed and renamed itself `(sd-pam)`. Every kernel fact
    /// the #4480 rule read matches, but PID 1 still reports the real manager
    /// 1501 as user@UID.service's main PID, so neither is trusted. Without an
    /// answer from PID 1 even the genuine pair is untrusted.
    #[cfg(target_os = "linux")]
    #[test]
    fn fake_manager_adopted_by_pid_1_and_its_child_are_not_trusted_4491() {
        let proc_temp = tempfile::tempdir().expect("fake platform proc root");
        let proc_root = proc_temp.path();
        let uid = std::fs::metadata(proc_root).unwrap().uid();
        let manager = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service");
        let write = |pid: i32, comm: &str, parent: i32, start: u64, cgroup: &str| {
            let root = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&root).unwrap();
            write_fake_platform_stat(&root, pid, comm, parent, start);
            std::fs::write(root.join("cgroup"), format!("{cgroup}\n")).unwrap();
        };
        let init_scope = format!("{manager}/init.scope");
        // The hub today: MainPID 1501, sd-pam 1503 with PPid 1501.
        write(1501, "systemd", 1, 2530, &init_scope);
        write(1503, "(sd-pam)", 1501, 2531, &init_scope);
        // The fake pair, like the hub's PPID-1 app.slice processes 1994/2308.
        write(2308, "systemd", 1, 9000, &init_scope);
        write(2309, "(sd-pam)", 2308, 9001, &init_scope);
        set_fake_user_manager_main_pid(proc_root, uid, 1501);
        let class = |pid: i32| {
            authenticate_trusted_platform_process(proc_root, pid, uid)
                .unwrap()
                .map(|identity| identity.class)
        };
        assert_eq!(class(2308), None, "fake manager");
        assert_eq!(class(2309), None, "fake manager's child");
        // Moved out of init.scope, the fake child is still untrusted.
        write(
            2309,
            "(sd-pam)",
            2308,
            9001,
            &format!("{manager}/app.slice/app-x.scope"),
        );
        assert_eq!(class(2309), None, "relocated fake child");
        assert_eq!(
            class(1501),
            Some(TrustedPlatformProcessClass::SystemdUserManager)
        );
        assert_eq!(class(1503), Some(TrustedPlatformProcessClass::SystemdSdPam));

        // No main process, or no answer, trusts nothing.
        set_fake_user_manager_main_pid(proc_root, uid, 0);
        assert_eq!(class(1501), None, "MainPID 0");
        assert_eq!(class(1503), None, "MainPID 0");
        rsid_core::user_manager_identity::fail_system_user_manager_main_pid_for_tests(
            proc_root, uid,
        );
        assert_eq!(class(1501), None, "MainPID lookup error");
        assert_eq!(class(1503), None, "MainPID lookup error");
    }

    /// #4480 at the holder proof: an early user service renamed to `(sd-pam)`
    /// whose inventory is permission-denied gets no platform exemption, so the
    /// proof fails closed and the quarantine is retained. The genuine sd-pam
    /// lineage with the same denied inventory keeps its exemptions.
    #[cfg(target_os = "linux")]
    #[test]
    fn early_user_service_renamed_sd_pam_gets_no_holder_exemption_4480() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let proc_root = proc_temp.path();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_root);
        let manager = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service");
        write_fake_holder_process(proc_root, 1501, &namespace_root, &namespace_root);
        let manager_root = proc_root.join("1501");
        write_fake_platform_stat(&manager_root, 1501, "systemd", 1, 2530);
        std::fs::write(
            manager_root.join("cgroup"),
            format!("{manager}/init.scope\n"),
        )
        .unwrap();
        set_fake_user_manager_main_pid(proc_root, uid, 1501);

        let task = write_fake_holder_process(proc_root, 1515, &namespace_root, &namespace_root);
        let process = proc_root.join("1515");
        std::fs::write(
            process.join("cgroup"),
            format!("{manager}/session.slice/pipewire.service\n"),
        )
        .unwrap();
        let _restore_modes = deny_fake_cwd_and_fd_inventory(proc_root, &task);

        // The hub's pipewire, renamed: it executed its own binary.
        write_fake_platform_stat_with_flags(&process, 1515, "(sd-pam)", 1501, 2539, 0x0040_0000);
        assert_eq!(
            authenticate_trusted_platform_process(proc_root, 1515, uid).unwrap(),
            None
        );
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_root,
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect_err("a renamed early user service with denied inventory fails the proof");

        // The genuine lineage, same cgroup, start and denied inventory.
        write_fake_platform_stat(&process, 1515, "(sd-pam)", 1501, 2539);
        let proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_root,
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        )
        .expect("the manager's own sd-pam keeps its permission-only exemptions");
        assert!(proof.trusted_platform_exemptions() > 0);
    }

    /// #4491 at the holder proof: the fake manager's never-executed child H,
    /// renamed `(sd-pam)` and holding a permission-denied inventory, gets no
    /// exemption, so the proof fails closed and the quarantine is retained.
    /// The same process as a child of PID 1's MainPID (the genuine sd-pam)
    /// keeps its exemptions, and a failed or empty MainPID answer fails the
    /// proof closed again.
    #[cfg(target_os = "linux")]
    #[test]
    fn fake_manager_child_gets_no_holder_exemption_4491() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let proc_root = proc_temp.path();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_root);
        let init_scope = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/init.scope");
        // The real manager 1501 and the fake M 2308: both named systemd,
        // adopted by PID 1 and in init.scope, with readable inventories.
        for (pid, start) in [(1501, 2530), (2308, 9000)] {
            write_fake_holder_process(proc_root, pid, &namespace_root, &namespace_root);
            let root = proc_root.join(pid.to_string());
            write_fake_platform_stat(&root, pid, "systemd", 1, start);
            std::fs::write(root.join("cgroup"), format!("{init_scope}\n")).unwrap();
        }
        set_fake_user_manager_main_pid(proc_root, uid, 1501);

        let task = write_fake_holder_process(proc_root, 1503, &namespace_root, &namespace_root);
        let process = proc_root.join("1503");
        std::fs::write(process.join("cgroup"), format!("{init_scope}\n")).unwrap();
        let _restore_modes = deny_fake_cwd_and_fd_inventory(proc_root, &task);
        let prove = || {
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_root,
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
        };

        // H: M's fork, never executed, renamed (sd-pam).
        write_fake_platform_stat(&process, 1503, "(sd-pam)", 2308, 9001);
        assert_eq!(
            authenticate_trusted_platform_process(proc_root, 1503, uid).unwrap(),
            None
        );
        prove().expect_err("the fake manager's child with denied inventory fails the proof");

        // The genuine sd-pam: a child of PID 1's MainPID.
        write_fake_platform_stat(&process, 1503, "(sd-pam)", 1501, 2531);
        let proof = prove().expect("the manager's own sd-pam keeps its permission-only exemptions");
        assert!(proof.trusted_platform_exemptions() > 0);

        set_fake_user_manager_main_pid(proc_root, uid, 0);
        prove().expect_err("MainPID 0 fails the proof closed");
        rsid_core::user_manager_identity::fail_system_user_manager_main_pid_for_tests(
            proc_root, uid,
        );
        prove().expect_err("a failed MainPID lookup fails the proof closed");
    }

    /// Make `task`'s cwd point through a mode-000 directory and its fd
    /// directory unreadable: the shape of the hub's non-dumpable sd-pam.
    #[cfg(target_os = "linux")]
    fn deny_fake_cwd_and_fd_inventory(proc_root: &Path, task: &Path) -> RestoreFixtureModes {
        let denied = proc_root.join("denied");
        std::fs::create_dir(&denied).expect("denied inventory parent");
        std::fs::write(denied.join("target"), "denied\n").expect("denied inventory target");
        std::fs::remove_file(task.join("cwd")).expect("replace cwd inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("cwd"))
            .expect("denied cwd inventory");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000))
            .expect("deny inventory traversal");
        std::fs::set_permissions(task.join("fd"), std::fs::Permissions::from_mode(0o000))
            .expect("deny fd inventory");
        RestoreFixtureModes(vec![(denied, 0o700), (task.join("fd"), 0o700)])
    }

    /// #252: puts a fixture's denied modes back when the test ends, an
    /// assertion panic included. Without it a failed holder-proof test left
    /// its mode-000 `denied` and `<pid>/task/<pid>/fd` directories under the
    /// job's shared target `.rsi-tmp`, which `TempDir` cannot remove and the
    /// target reclaim could not delete.
    #[cfg(target_os = "linux")]
    struct RestoreFixtureModes(Vec<(PathBuf, u32)>);

    #[cfg(target_os = "linux")]
    impl Drop for RestoreFixtureModes {
        fn drop(&mut self) {
            for (path, mode) in &self.0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode));
            }
        }
    }

    #[cfg(target_os = "linux")]
    struct FakeSshdLogin {
        session_pid: i32,
        monitor_pid: i32,
        listener_pid: i32,
        task: PathBuf,
        denied: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Drop for FakeSshdLogin {
        fn drop(&mut self) {
            restore_fake_sshd_login_modes(self);
        }
    }

    /// Synthetic listener -> privileged monitor -> per-login session chain.
    /// The session's inventory is made unreadable the way the kernel hides a
    /// non-dumpable same-UID task; the chain's status files carry the credentials.
    #[cfg(target_os = "linux")]
    fn write_fake_sshd_login(
        proc_root: &Path,
        namespace_root: &Path,
        uid: u32,
        session_comm: &str,
    ) -> FakeSshdLogin {
        let (listener_pid, monitor_pid, session_pid) = (4001, 4002, 4003);
        for (pid, parent, comm, owner) in [
            (listener_pid, 1, "sshd", 0),
            (monitor_pid, listener_pid, "sshd-session", 0),
            (session_pid, monitor_pid, session_comm, uid),
        ] {
            write_fake_holder_process(proc_root, pid, namespace_root, namespace_root);
            let process = proc_root.join(pid.to_string());
            write_fake_platform_stat(&process, pid, comm, parent, 5_000 + u64::from(pid as u32));
            write_fake_platform_status(&process, pid, owner, owner);
            // Root-credentialed chain members are skipped by the holder scan.
            std::fs::write(
                process.join("task").join(pid.to_string()).join("status"),
                format!(
                    "Name:\t{comm}\nTgid:\t{pid}\nPid:\t{pid}\nUid:\t{owner}\t{owner}\t{owner}\t{owner}\n"
                ),
            )
            .expect("fake sshd chain task status");
        }
        let task = proc_root
            .join(session_pid.to_string())
            .join("task")
            .join(session_pid.to_string());
        let denied = proc_root.join("denied");
        std::fs::create_dir(&denied).expect("denied inventory parent");
        std::fs::write(denied.join("target"), "denied\n").expect("denied inventory target");
        std::fs::remove_file(task.join("cwd")).expect("replace cwd inventory");
        std::fs::remove_file(task.join("root")).expect("replace root inventory");
        std::fs::remove_file(task.join("ns/mnt")).expect("replace namespace inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("cwd"))
            .expect("denied cwd inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("root"))
            .expect("denied root inventory");
        std::os::unix::fs::symlink(denied.join("target"), task.join("ns/mnt"))
            .expect("denied namespace inventory");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000))
            .expect("deny inventory traversal");
        std::fs::set_permissions(task.join("fd"), std::fs::Permissions::from_mode(0o000))
            .expect("deny fd inventory");
        std::fs::set_permissions(task.join("maps"), std::fs::Permissions::from_mode(0o000))
            .expect("deny maps inventory");
        FakeSshdLogin {
            session_pid,
            monitor_pid,
            listener_pid,
            task,
            denied,
        }
    }

    #[cfg(target_os = "linux")]
    fn restore_fake_sshd_login(login: &FakeSshdLogin) {
        std::fs::set_permissions(&login.denied, std::fs::Permissions::from_mode(0o700))
            .expect("restore denied fixture parent");
        std::fs::set_permissions(
            login.task.join("fd"),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("restore fd fixture");
        std::fs::set_permissions(
            login.task.join("maps"),
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("restore maps fixture");
    }

    /// The same restore without panicking, for `Drop` (#252).
    #[cfg(target_os = "linux")]
    fn restore_fake_sshd_login_modes(login: &FakeSshdLogin) {
        let _ = std::fs::set_permissions(&login.denied, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(
            login.task.join("fd"),
            std::fs::Permissions::from_mode(0o700),
        );
        let _ = std::fs::set_permissions(
            login.task.join("maps"),
            std::fs::Permissions::from_mode(0o600),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sshd_session_login_does_not_block_holder_proof_but_lookalikes_still_refuse() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake proc root");
        let proc_root = proc_temp.path();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_root);
        let login = write_fake_sshd_login(proc_root, &namespace_root, uid, "sshd-session");
        let prove = || {
            prove_quarantine_has_no_untrusted_same_uid_holders_at(
                proc_root,
                uid,
                &tree,
                QuarantineHolderScanLimits::default(),
            )
        };
        let session = proc_root.join(login.session_pid.to_string());
        let monitor = proc_root.join(login.monitor_pid.to_string());
        let listener = proc_root.join(login.listener_pid.to_string());

        let proof = prove().expect("a genuine ssh login is a trusted platform process");
        // One exempt process is recorded once per fixed-point pass.
        assert_eq!(proof.trusted_platform_exemptions(), 2);
        let identity = authenticate_sshd_session_process(proc_root, login.session_pid, uid, 0)
            .expect("authenticate sshd-session")
            .expect("genuine sshd-session is trusted");
        assert_eq!(identity.class, TrustedPlatformProcessClass::SshdSession);
        assert_eq!(identity.parent_pid, login.monitor_pid);
        assert_eq!(identity.ancestor_pid, Some(login.listener_pid));

        for state in [b'R', b'D', b'S'] {
            let roots = [session.clone(), monitor.clone(), listener.clone()];
            QUARANTINE_HOLDER_MOUNT_NAMESPACE_REVALIDATE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    for root in roots {
                        change_fake_platform_state(&root, state);
                    }
                }));
            });
            assert_eq!(
                prove().expect("live SSH chain state changes preserve the proof"),
                proof
            );
            assert_eq!(
                authenticate_sshd_session_process(proc_root, login.session_pid, uid, 0).unwrap(),
                Some(identity)
            );
        }

        let refused = |label: &str| {
            let error = prove().expect_err(label);
            assert!(
                error
                    .to_string()
                    .contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE),
                "{label}: {error}"
            );
        };

        // Same-UID lookalike comm.
        write_fake_platform_stat(
            &session,
            login.session_pid,
            "sshd-session-fake",
            login.monitor_pid,
            5_003,
        );
        refused("a renamed comm is an unknown holder");
        write_fake_platform_stat(
            &session,
            login.session_pid,
            "sshd",
            login.monitor_pid,
            5_003,
        );
        refused("only the exact sshd-session comm is exempt");
        write_fake_platform_stat(
            &session,
            login.session_pid,
            "sshd-session",
            login.monitor_pid,
            5_003,
        );
        prove().expect("restored comm is trusted again");

        // Parent that is not a root-credentialed sshd.
        write_fake_platform_status(&monitor, login.monitor_pid, uid, uid);
        refused("a same-UID parent fails the root parent check");
        write_fake_platform_status(&monitor, login.monitor_pid, 0, 0);
        write_fake_platform_status(&monitor, login.monitor_pid, 0, uid);
        refused("a parent with any non-root credential fails");
        write_fake_platform_status(&monitor, login.monitor_pid, 0, 0);
        write_fake_platform_stat(
            &monitor,
            login.monitor_pid,
            "bash",
            login.listener_pid,
            5_002,
        );
        refused("a root parent that is not sshd fails");
        write_fake_platform_stat(
            &monitor,
            login.monitor_pid,
            "sshd-session",
            login.listener_pid,
            5_002,
        );

        // Listener above an sshd-session monitor must be a root sshd.
        write_fake_platform_stat(&listener, login.listener_pid, "sshd", 1, 5_001);
        write_fake_platform_status(&listener, login.listener_pid, uid, uid);
        refused("a same-UID listener fails the chain");
        write_fake_platform_status(&listener, login.listener_pid, 0, 0);
        write_fake_platform_stat(&listener, login.listener_pid, "not-sshd", 1, 5_001);
        refused("a non-sshd listener fails the chain");
        write_fake_platform_stat(&listener, login.listener_pid, "sshd", 1, 5_001);

        // The session itself must be exactly the unprivileged user.
        std::fs::write(
            session.join("status"),
            format!(
                "Name:\tsshd-session\nTgid:\t{pid}\nPid:\t{pid}\nUid:\t{uid}\t0\t0\t0\n",
                pid = login.session_pid
            ),
        )
        .expect("elevated session status");
        refused("a session with a privileged credential is unknown");
        write_fake_platform_status(&session, login.session_pid, uid, uid);

        // A readable holder still wins over the exemption.
        std::fs::write(
            login.task.join("mountinfo"),
            format!(
                "2 1 00:00 {} {} rw - none none rw\n",
                tree.root().display(),
                tree.root().display()
            ),
        )
        .expect("lexical quarantine mount");
        let error = prove().expect_err("an observed holder must win over the sshd exemption");
        assert!(error.to_string().contains("mount"), "{error}");

        restore_fake_sshd_login(&login);
    }

    /// Mac #1364: Linux only. The fixture's `systemd --user` ancestor is trusted
    /// by `classify_user_manager_process`, which answers `None` off Linux, so
    /// the exact helper can never authenticate there; its siblings are gated
    /// the same way.
    #[cfg(target_os = "linux")]
    #[test]
    fn portal_fusermount_exemption_requires_exact_privilege_argv_cgroup_and_ancestry() {
        let proc_temp = tempfile::tempdir().expect("fake portal proc root");
        let proc_root = proc_temp.path();
        let uid = std::fs::metadata(proc_root).expect("fake proc uid").uid();
        let privileged_uid = uid;
        let manager_pid = 700;
        let portal_pid = 701;
        let helper_pid = 702;
        let manager_root = proc_root.join(manager_pid.to_string());
        let portal_root = proc_root.join(portal_pid.to_string());
        let helper_root = proc_root.join(helper_pid.to_string());
        std::fs::create_dir_all(&manager_root).expect("fake manager root");
        std::fs::create_dir_all(&portal_root).expect("fake portal root");
        std::fs::create_dir_all(&helper_root).expect("fake helper root");

        write_fake_platform_stat(&manager_root, manager_pid, "systemd", 1, 10_001);
        std::fs::write(
            manager_root.join("cgroup"),
            format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/init.scope\n"),
        )
        .expect("fake manager cgroup");
        set_fake_user_manager_main_pid(proc_root, uid, manager_pid);

        let portal_binary = proc_temp.path().join("xdg-document-portal");
        std::fs::write(&portal_binary, "trusted portal binary\n").expect("fake portal binary");
        write_fake_platform_stat(
            &portal_root,
            portal_pid,
            "xdg-document-po",
            manager_pid,
            10_002,
        );
        write_fake_platform_status(&portal_root, portal_pid, uid, uid);
        std::fs::write(
            portal_root.join("cgroup"),
            format!("{}\n", portal_service_cgroup(uid)),
        )
        .expect("fake portal cgroup");
        std::fs::write(
            portal_root.join("cmdline"),
            nul_terminated_path(&portal_binary),
        )
        .expect("fake portal argv");
        std::os::unix::fs::symlink(&portal_binary, portal_root.join("exe"))
            .expect("fake portal exe");

        write_fake_platform_stat(&helper_root, helper_pid, "fusermount3", portal_pid, 10_003);
        write_fake_platform_status(&helper_root, helper_pid, uid, privileged_uid);
        std::fs::write(
            helper_root.join("cgroup"),
            format!("{}\n", portal_service_cgroup(uid)),
        )
        .expect("fake helper cgroup");
        let exact_cmdline = portal_fuse_mount_helper_cmdline(uid);
        std::fs::write(helper_root.join("cmdline"), &exact_cmdline).expect("fake helper argv");
        let baseline = PortalTrustBaseline {
            privileged_uid,
            portal_executable: &portal_binary,
        };
        let exact = authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
            .expect("authenticate exact fake portal helper")
            .expect("exact fake portal helper is trusted");
        assert_eq!(
            exact.class,
            TrustedPlatformProcessClass::PortalFuseMountHelper
        );
        assert_eq!(exact.ancestor_pid, Some(manager_pid));
        assert!(exact.platform_binary_inode.is_some());
        for state in [b'R', b'D', b'S'] {
            for root in [&helper_root, &portal_root, &manager_root] {
                change_fake_platform_state(root, state);
            }
            assert_eq!(
                authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                    .unwrap(),
                Some(exact),
                "live helper, parent, and ancestor run states preserve identity"
            );
        }
        for root in [&helper_root, &portal_root, &manager_root] {
            change_fake_platform_state(root, b'Z');
            assert!(
                authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                    .unwrap()
                    .is_none()
            );
            change_fake_platform_state(root, b'S');
        }
        let mut counts = TrustedPlatformExemptionCounts::default();
        counts
            .record(
                TrustedPlatformProcessClass::PortalFuseMountHelper,
                1_u8 << QuarantineInventoryClass::Cwd as u8,
            )
            .expect("record portal helper exemption");
        assert_eq!(counts.total().expect("portal helper count"), 1);
        assert_ne!(
            counts.digest(2),
            TrustedPlatformExemptionCounts::default().digest(2)
        );

        for hostile_cmdline in [
            b"fusermount3\0-o\0rw\0--\0/tmp/quarantine\0".as_slice(),
            b"fusermount3\0-o\0rw,nosuid,nodev,fsname=portal,auto_unmount,subtype=portal\0--\0/run/user/0/doc\0extra\0"
                .as_slice(),
            exact_cmdline.strip_suffix(&[0]).expect("trailing NUL"),
        ] {
            std::fs::write(helper_root.join("cmdline"), hostile_cmdline)
                .expect("hostile helper argv");
            assert!(
                authenticate_portal_fuse_mount_helper_at(
                    proc_root,
                    helper_pid,
                    uid,
                    baseline,
                )
                .expect("reject hostile helper argv")
                .is_none(),
                "helper argv must match byte-for-byte"
            );
        }
        std::fs::write(helper_root.join("cmdline"), &exact_cmdline).expect("restore helper argv");
        std::fs::write(
            helper_root.join("cgroup"),
            format!("{}\n0::/hostile.scope\n", portal_service_cgroup(uid)),
        )
        .expect("hostile helper cgroup");
        assert!(
            authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                .expect("reject hostile helper cgroup")
                .is_none()
        );
        std::fs::write(
            helper_root.join("cgroup"),
            format!("{}\n", portal_service_cgroup(uid)),
        )
        .expect("restore helper cgroup");
        std::fs::write(
            portal_root.join("cmdline"),
            [nul_terminated_path(&portal_binary), b"extra\0".to_vec()].concat(),
        )
        .expect("hostile portal argv");
        assert!(
            authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                .expect("reject hostile portal argv")
                .is_none()
        );
        std::fs::write(
            portal_root.join("cmdline"),
            nul_terminated_path(&portal_binary),
        )
        .expect("restore portal argv");
        write_fake_platform_stat(&portal_root, portal_pid, "xdg-document-po", 999, 10_002);
        assert!(
            authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                .expect("reject hostile portal ancestry")
                .is_none()
        );
        write_fake_platform_stat(
            &portal_root,
            portal_pid,
            "xdg-document-po",
            manager_pid,
            10_002,
        );
        // A manager PID 1 does not report as user@UID.service's main PID is no
        // trusted ancestor (#4491), whatever its name, parent or cgroup.
        set_fake_user_manager_main_pid(proc_root, uid, manager_pid + 100);
        assert!(
            authenticate_portal_fuse_mount_helper_at(proc_root, helper_pid, uid, baseline)
                .expect("reject an unauthenticated manager ancestor")
                .is_none()
        );
        set_fake_user_manager_main_pid(proc_root, uid, manager_pid);

        assert!(portal_fuse_mount_helper_credentials_are_exact(
            ProcTaskCredentials {
                real: 1000,
                effective: 0,
                saved: 0,
                filesystem: 0,
            },
            1000,
            0,
        ));
        for credentials in [
            ProcTaskCredentials {
                real: 1000,
                effective: 1000,
                saved: 1000,
                filesystem: 1000,
            },
            ProcTaskCredentials {
                real: 1000,
                effective: 0,
                saved: 0,
                filesystem: 1000,
            },
            ProcTaskCredentials {
                real: 1001,
                effective: 0,
                saved: 0,
                filesystem: 0,
            },
        ] {
            assert!(!portal_fuse_mount_helper_credentials_are_exact(
                credentials,
                1000,
                0,
            ));
        }
    }

    /// Deterministic counterpart of the live-host smoke test below: the exact
    /// portal fusermount helper (with permission-only unreadable inventory
    /// fields) sits in a bounded fake `/proc`, and the full production holder
    /// proof must record its exemption without walking the real host.
    #[cfg(target_os = "linux")]
    #[test]
    fn fake_proc_exact_portal_fusermount_helper_does_not_block_an_empty_tree_proof() {
        let (_tree_temp, tree, _file) = holder_tree_fixture();
        let proc_temp = tempfile::tempdir().expect("fake portal proc root");
        let proc_root = proc_temp.path();
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_root);
        let (manager_pid, portal_pid, helper_pid) = (700, 701, 702);
        let manager_task = write_fake_holder_task(
            proc_root,
            manager_pid,
            manager_pid,
            &namespace_root,
            &namespace_root,
            b'S',
            10_001,
        );
        let portal_task = write_fake_holder_task(
            proc_root,
            portal_pid,
            portal_pid,
            &namespace_root,
            &namespace_root,
            b'S',
            10_002,
        );
        let helper_task = write_fake_holder_task(
            proc_root,
            helper_pid,
            helper_pid,
            &namespace_root,
            &namespace_root,
            b'S',
            10_003,
        );
        let manager_root = proc_root.join(manager_pid.to_string());
        let portal_root = proc_root.join(portal_pid.to_string());
        let helper_root = proc_root.join(helper_pid.to_string());
        for (root, task, pid, comm, parent, start) in [
            (
                &manager_root,
                &manager_task,
                manager_pid,
                "systemd",
                1,
                10_001,
            ),
            (
                &portal_root,
                &portal_task,
                portal_pid,
                "xdg-document-po",
                manager_pid,
                10_002,
            ),
            (
                &helper_root,
                &helper_task,
                helper_pid,
                "fusermount3",
                portal_pid,
                10_003,
            ),
        ] {
            write_fake_platform_stat(root, pid, comm, parent, start);
            write_fake_platform_stat(task, pid, comm, parent, start);
        }
        std::fs::write(
            manager_root.join("cgroup"),
            format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/init.scope\n"),
        )
        .expect("fake manager cgroup");
        set_fake_user_manager_main_pid(proc_root, uid, manager_pid);
        let portal_binary = proc_root.join("xdg-document-portal");
        std::fs::write(&portal_binary, "trusted portal binary\n").expect("fake portal binary");
        std::fs::write(
            portal_root.join("cgroup"),
            format!("{}\n", portal_service_cgroup(uid)),
        )
        .expect("fake portal cgroup");
        std::fs::write(
            portal_root.join("cmdline"),
            nul_terminated_path(&portal_binary),
        )
        .expect("fake portal argv");
        std::os::unix::fs::symlink(&portal_binary, portal_root.join("exe"))
            .expect("fake portal exe");
        write_fake_platform_status(&portal_root, portal_pid, uid, uid);
        write_fake_platform_status(&helper_root, helper_pid, uid, uid);
        std::fs::write(
            helper_root.join("cgroup"),
            format!("{}\n", portal_service_cgroup(uid)),
        )
        .expect("fake helper cgroup");
        std::fs::write(
            helper_root.join("cmdline"),
            portal_fuse_mount_helper_cmdline(uid),
        )
        .expect("fake helper argv");
        // The privileged helper's own cwd is unreadable to the same uid.
        let denied = proc_root.join("denied");
        std::fs::create_dir(&denied).expect("denied inventory parent");
        std::fs::write(denied.join("target"), "denied\n").expect("denied inventory target");
        std::fs::remove_file(helper_task.join("cwd")).expect("replace helper cwd");
        std::os::unix::fs::symlink(denied.join("target"), helper_task.join("cwd"))
            .expect("denied helper cwd");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000))
            .expect("deny inventory traversal");
        let _restore_modes = RestoreFixtureModes(vec![(denied.clone(), 0o700)]);

        PORTAL_TRUST_BASELINE_TEST_OVERRIDE
            .with(|slot| *slot.borrow_mut() = Some((uid, portal_binary.clone())));
        let helper_identity = authenticate_portal_fuse_mount_helper(proc_root, helper_pid, uid)
            .expect("authenticate fake portal helper")
            .expect("exact fake portal helper is trusted");
        let proof = prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_root,
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        );
        PORTAL_TRUST_BASELINE_TEST_OVERRIDE.with(|slot| *slot.borrow_mut() = None);
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o700))
            .expect("restore inventory traversal");
        let proof =
            proof.expect("the exact portal helper receives a recorded permission exemption");
        assert_eq!(
            helper_identity.class,
            TrustedPlatformProcessClass::PortalFuseMountHelper
        );
        assert_eq!(proof.trusted_platform_exemptions(), 2);
    }

    /// Live-host smoke check (walks every real process on the machine against
    /// the production deadline, so it depends on host load): run explicitly
    /// with `--ignored`. The deterministic coverage is the fake-/proc test.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "walks the live host /proc against the production deadline (#832); run with --ignored"]
    fn live_exact_portal_fusermount_helper_does_not_block_an_empty_tree_proof() {
        let proc_root = Path::new("/proc");
        let uid = std::fs::metadata(proc_root.join("self"))
            .expect("live self identity")
            .uid();
        let mut exact_helper = None;
        for entry in std::fs::read_dir(proc_root).expect("live proc inventory") {
            let entry = entry.expect("live proc entry");
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<i32>().ok())
            else {
                continue;
            };
            if !matches!(
                read_proc_comm_and_parent(proc_root, pid),
                Ok(Some((ref comm, _))) if comm == "fusermount3"
            ) {
                continue;
            }
            if let Some(identity) = authenticate_portal_fuse_mount_helper(proc_root, pid, uid)
                .expect("authenticate live platform candidate")
            {
                exact_helper = Some((pid, identity));
                break;
            }
        }
        let Some((helper_pid, helper_identity)) = exact_helper else {
            return;
        };
        let (_temp, tree, _file) = holder_tree_fixture();
        let proof = match prove_quarantine_has_no_untrusted_same_uid_holders_at(
            proc_root,
            uid,
            &tree,
            QuarantineHolderScanLimits::default(),
        ) {
            Ok(proof) => proof,
            Err(crate::error::DaemonError::Process(message)) => {
                // A live, unrelated same-UID process with an unreadable cwd makes
                // the host-wide empty-tree proof unavailable. Production must
                // still fail closed; only this live-platform test is unsupported.
                let inaccessible_pid = message
                    .strip_prefix(
                        "quarantine holder inventory is incomplete: cwd identity read failed for pid ",
                    )
                    .and_then(|rest| rest.strip_suffix(": Permission denied (os error 13)"))
                    .and_then(|value| value.parse::<i32>().ok());
                if let Some(pid) = inaccessible_pid
                    && pid != helper_pid
                    && pid != helper_identity.parent_pid
                    && Some(pid) != helper_identity.ancestor_pid
                    && matches!(
                        authenticate_trusted_platform_process(proc_root, pid, uid),
                        Ok(None)
                    )
                {
                    eprintln!(
                        "unsupported live /proc proof: unrelated pid {pid} has an unreadable cwd"
                    );
                    return;
                }
                panic!(
                    "the exact live portal helper must receive a recorded permission-only exemption: {message}"
                );
            }
            Err(error) => panic!(
                "the exact live portal helper must receive a recorded permission-only exemption: {error}"
            ),
        };
        if authenticate_portal_fuse_mount_helper(proc_root, helper_pid, uid)
            .expect("recheck live platform helper")
            != Some(helper_identity)
        {
            eprintln!("unsupported live /proc proof: portal helper identity changed");
            return;
        }
        assert!(proof.trusted_platform_exemptions() >= 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quarantine_holder_scans_a_thread_private_file_table_when_unshare_is_available() {
        let (_tree_temp, tree, file) = holder_tree_fixture();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            // SAFETY: CLONE_FILES affects only the calling thread's descriptor
            // table and the test keeps the thread alive until proof completes.
            if unsafe { nix::libc::unshare(nix::libc::CLONE_FILES) } != 0 {
                ready_tx
                    .send(Err(std::io::Error::last_os_error()))
                    .expect("report unshare result");
                return;
            }
            let retained = File::open(file).expect("open thread-private quarantine fd");
            // SAFETY: gettid has no pointer arguments or memory side effects.
            let tid = unsafe { nix::libc::syscall(nix::libc::SYS_gettid) as i32 };
            ready_tx.send(Ok(tid)).expect("report worker tid");
            release_rx.recv().expect("release worker");
            drop(retained);
        });
        let tid = match ready_rx.recv().expect("receive unshare result") {
            Ok(tid) => tid,
            Err(error)
                if error.raw_os_error().is_some_and(|code| {
                    [nix::libc::EPERM, nix::libc::EINVAL, nix::libc::ENOSYS].contains(&code)
                }) =>
            {
                worker.join().expect("join unsupported unshare worker");
                return;
            }
            Err(error) => panic!("unexpected CLONE_FILES unshare failure: {error}"),
        };
        let tgid = std::process::id() as i32;
        let task_root = Path::new("/proc")
            .join(tgid.to_string())
            .join("task")
            .join(tid.to_string());
        let (start_time, _) = read_quarantine_task_start_identity(&task_root, tgid, tid)
            .expect("read worker task identity")
            .expect("live worker task identity");
        let status =
            read_quarantine_task_status(&task_root, tgid, tid, QUARANTINE_HOLDER_STATUS_MAX_BYTES)
                .expect("read worker task status")
                .expect("live worker task status");
        let mut fd_entries = 0;
        let result = scan_quarantine_task_inventory(
            Path::new("/proc"),
            &task_root,
            tgid,
            tid,
            start_time,
            status.credentials,
            status.credentials.filesystem,
            &tree,
            StdInstant::now() + Duration::from_secs(5),
            QuarantineHolderScanLimits::default(),
            &mut fd_entries,
            None,
            &mut TrustedPlatformExemptionCounts::default(),
        );
        release_tx.send(()).expect("release worker");
        worker.join().expect("join unshared file-table worker");
        let error = result.expect_err("thread-private fd inventory must be scanned");
        assert!(error.to_string().contains("fd"), "{error}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_settlement_reapers_take_the_libproc_inventory_to_a_fixed_point() {
        let session_id = Uuid::new_v4();
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([session_id]));
        let root = tempfile::tempdir().unwrap();
        let missing_proc = root.path().join("missing-proc");
        let scanned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_scanned = scanned.clone();
        assert_eq!(
            reap_startup_owned_orphans_at(
                &ownership,
                &missing_proc,
                Some(Box::new(move || {
                    hook_scanned.store(true, std::sync::atomic::Ordering::SeqCst);
                })),
            )
            .expect("macOS settlement reaper"),
            0
        );
        assert!(
            scanned.load(std::sync::atomic::Ordering::SeqCst),
            "the reaper ran a real inventory pass, not the old no-op"
        );
        prove_startup_settlement_orphan_scan_readable(&[session_id])
            .expect("macOS settlement scan proof");
        assert_eq!(
            reap_startup_settlement_orphans_checked(&[session_id])
                .expect("macOS settlement entry point"),
            0
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reap_unknown_session_reaps_nothing() {
        let fixture = StartupReaperFixture::new();
        let ownership = StartupProcessOwnership::for_sessions_in_domain(
            HashSet::from([Uuid::new_v4()]),
            fixture.domain(),
        );
        // A fresh, never-stamped session id matches no process in the explicit
        // empty view. The production wrapper is covered separately.
        let reaped = reap_startup_owned_orphans_at(&ownership, fixture.proc_root(), None)
            .expect("bounded filtered runtime inventory");
        assert_eq!(reaped, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaper_fixtures_have_unique_domains_and_filtered_proc_views() {
        let local = StartupReaperFixture::new();
        let foreign = StartupReaperFixture::new();
        assert_ne!(local.domain().namespace, foreign.domain().namespace);
        let child = local.spawn(Some(Uuid::new_v4()), None, &local.domain(), true);
        let entries = std::fs::read_dir(local.proc_root())
            .expect("read filtered proc")
            .filter_map(|entry| {
                entry
                    .expect("fixture proc entry")
                    .file_name()
                    .into_string()
                    .ok()
            })
            .collect::<Vec<_>>();
        assert!(entries.contains(&child.pid().to_string()));
        assert!(!foreign.proc_root().join(child.pid().to_string()).exists());
        drop(child);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaper_child_guard_kills_and_waits_on_unwind() {
        let fixture = StartupReaperFixture::new();
        let child = fixture.spawn(Some(Uuid::new_v4()), None, &fixture.domain(), true);
        let pid = child.pid();
        let entry = fixture.proc_root().join(pid.to_string());
        let _ = std::panic::catch_unwind(|| {
            let _child = child;
            panic!("fixture unwind");
        });
        assert!(!entry.exists());
        let mut status = 0;
        // SAFETY: this probes only the reaped child PID captured above.
        assert_eq!(
            unsafe { nix::libc::waitpid(pid, &mut status, nix::libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(nix::libc::ECHILD)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaper_runtime_session_readiness_proves_exact_full_tuple() {
        let fixture = StartupReaperFixture::new();
        let session_id = Uuid::new_v4();
        let mut child = fixture.spawn_runtime_session(session_id);
        let environment = std::fs::read(format!("/proc/{}/environ", child.pid()))
            .expect("read ready runtime fixture environment");
        let stamps = parse_startup_stamp_observation(&environment).expect("parse ready stamps");
        let expected = StartupProcessDomain::default_domain();
        assert_eq!(stamps.namespace.values, vec![expected.namespace]);
        assert_eq!(stamps.socket.values, vec![expected.legacy_socket]);
        assert_eq!(stamps.session.canonical_values, vec![session_id]);
        assert!(!stamps.session.malformed);
        assert_eq!(stamps.invocation.token_count, 0);
        assert!(stamps.invocation.canonical_values.is_empty());
        assert!(child.is_alive("exact-ready fixture child remains live"));
    }

    #[test]
    fn an_unbound_test_process_owns_a_private_ownership_namespace_1428() {
        let private_socket = std::env::temp_dir()
            .join(format!("seed-test-home-{}", std::process::id()))
            .join("daemon.sock");
        assert_eq!(
            StartupProcessDomain::default_domain().namespace,
            rsi_common::identity::process_ownership_namespace_for_socket(&private_socket)
                .into_bytes()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaper_child_guard_owns_forced_readiness_failure_cleanup() {
        let fixture = StartupReaperFixture::new();
        let session_id = Uuid::new_v4();
        let error = match fixture.spawn_with_options(
            Some(session_id),
            None,
            &StartupProcessDomain::default_domain(),
            true,
            StdInstant::now(),
            None,
        ) {
            Ok(_) => panic!("zero deadline must fail readiness"),
            Err(error) => error,
        };
        assert!(error.message.contains("never became ready"));
        let pid = error.pid.expect("readiness failure child pid");
        assert!(error.entry.is_none());
        assert!(!fixture.proc_root().join(pid.to_string()).exists());
        assert_eq!(
            nix::sys::wait::waitpid(
                nix::unistd::Pid::from_raw(pid),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ),
            Err(nix::errno::Errno::ECHILD)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaper_child_guard_owns_forced_registration_failure_cleanup() {
        let fixture = StartupReaperFixture::new();
        let error = match fixture.spawn_with_options(
            Some(Uuid::new_v4()),
            None,
            &StartupProcessDomain::default_domain(),
            true,
            StdInstant::now() + Duration::from_secs(2),
            Some(StartupReaperFixtureRegistrationFault::AfterStatLink),
        ) {
            Ok(_) => panic!("injected registration failure must fail setup"),
            Err(error) => error,
        };
        assert!(error.message.contains("after stat link"));
        let pid = error.pid.expect("registration failure child pid");
        assert!(
            !error.entry.expect("registration failure entry").exists(),
            "child drop removes partial fixture proc entry"
        );
        assert_eq!(
            nix::sys::wait::waitpid(
                nix::unistd::Pid::from_raw(pid),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ),
            Err(nix::errno::Errno::ECHILD)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runtime_reap_proc_root_permits_are_session_keyed_nested_cross_thread_and_unwind_safe() {
        let fixture = StartupReaperFixture::new();
        let foreign_fixture = StartupReaperFixture::new();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();

        let outer = fixture
            .scoped_runtime_reap_root(first)
            .expect("register outer fixture root");
        let inner = fixture
            .scoped_runtime_reap_root(first)
            .expect("same-fixture nesting is allowed");
        let second_guard = fixture
            .scoped_runtime_reap_root(second)
            .expect("independent session key is allowed");
        assert!(
            foreign_fixture.scoped_runtime_reap_root(first).is_err(),
            "same-session foreign fixture collision is rejected"
        );

        let inner_lease = take_runtime_reap_proc_root(first).expect("newest nested permit leases");
        assert_eq!(inner_lease.proc_root(), fixture.proc_root());
        drop(inner);
        drop(inner_lease);
        let outer_lease =
            take_runtime_reap_proc_root(first).expect("outer permit remains after inner drop");
        assert_eq!(outer_lease.proc_root(), fixture.proc_root());
        drop(outer);
        drop(outer_lease);
        let second_lease =
            take_runtime_reap_proc_root(second).expect("second key stays independent");
        drop(second_guard);
        drop(second_lease);
        assert!(take_runtime_reap_proc_root(first).is_none());
        assert!(take_runtime_reap_proc_root(second).is_none());

        let unwind_id = Uuid::new_v4();
        let _ = std::panic::catch_unwind(|| {
            let _guard = fixture
                .scoped_runtime_reap_root(unwind_id)
                .expect("register unwind fixture root");
            panic!("exercise permit guard unwind");
        });
        assert!(take_runtime_reap_proc_root(unwind_id).is_none());

        let thread_id = Uuid::new_v4();
        let thread_fixture = StartupReaperFixture::new();
        let thread_guard = thread_fixture
            .scoped_runtime_reap_root(thread_id)
            .expect("register cross-thread fixture root");
        let expected_root = thread_fixture.proc_root().to_path_buf();
        drop(thread_fixture);
        std::thread::spawn(move || {
            let lease = take_runtime_reap_proc_root(thread_id).expect("worker consumes permit");
            assert_eq!(lease.proc_root(), expected_root);
            assert!(lease.proc_root().exists(), "lease keeps fixture root alive");
            drop(thread_guard);
            assert!(lease.proc_root().exists(), "consumed guard drop is inert");
            drop(lease);
        })
        .join()
        .expect("cross-thread permit worker");
        assert!(take_runtime_reap_proc_root(thread_id).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runtime_reap_proc_root_pending_inner_drop_leases_outer_and_reclaims_every_arc() {
        let fixture = StartupReaperFixture::new();
        let fixture_weak = std::sync::Arc::downgrade(&fixture.inner);
        let session_id = Uuid::new_v4();
        let outer = fixture
            .scoped_runtime_reap_root(session_id)
            .expect("register outer fixture root");
        let outer_token = outer.token;
        let inner = fixture
            .scoped_runtime_reap_root(session_id)
            .expect("register same-fixture inner root");
        drop(inner);

        let lease = take_runtime_reap_proc_root(session_id)
            .expect("pending inner drop exposes the outer permit");
        assert_eq!(lease.token, outer_token, "outer token is selected");
        assert_eq!(
            lease.proc_root(),
            fixture.proc_root(),
            "outer root is selected"
        );
        drop(outer);
        drop(fixture);
        assert!(
            fixture_weak.upgrade().is_some(),
            "leased root remains owned"
        );
        drop(lease);
        assert!(take_runtime_reap_proc_root(session_id).is_none());
        assert!(
            fixture_weak.upgrade().is_none(),
            "final lease drop reclaims every Arc"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runtime_reap_proc_root_operation_survives_detached_blocking_cancellation() {
        let fixture = StartupReaperFixture::new();
        let fixture_weak = std::sync::Arc::downgrade(&fixture.inner);
        let session_id = Uuid::new_v4();
        let mut child = fixture.spawn_runtime_session(session_id);
        let child_entry = fixture.proc_root().join(child.pid().to_string());
        let guard = fixture
            .scoped_runtime_reap_root(session_id)
            .expect("register exact runtime fixture root");
        let operation = prepare_runtime_reap_proc_root_operation(session_id)
            .expect("prepare runtime reap operation")
            .expect("exact-session permit transfers synchronously");
        drop(guard);
        drop(fixture);
        assert!(
            child_entry.exists(),
            "operation retains the synthetic proc root"
        );
        assert!(
            fixture_weak.upgrade().is_some(),
            "operation owns the fixture Arc"
        );

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = tokio::task::spawn_blocking(move || {
            started_tx.send(()).expect("report queued blocking closure");
            release_rx
                .recv()
                .expect("release detached blocking closure");
            done_tx
                .send(operation())
                .expect("report detached blocking closure result");
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocking closure owns the operation before cancellation");
        drop(handle);
        release_tx
            .send(())
            .expect("release detached blocking closure");
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("detached blocking closure completion")
                .expect("synthetic-root reaper succeeds"),
            1,
            "detached closure must reap through its synthetic root"
        );
        child.wait_signalled("detached operation target");
        assert!(
            !child_entry.exists(),
            "reaper removes synthetic target entry"
        );
        assert!(take_runtime_reap_proc_root(session_id).is_none());
        assert!(
            fixture_weak.upgrade().is_none(),
            "completion releases registry and lease Arcs"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runtime_reap_failure_precedes_proc_root_permit_consumption() {
        let fixture = StartupReaperFixture::new();
        let session_id = Uuid::new_v4();
        let guard = fixture
            .scoped_runtime_reap_root(session_id)
            .expect("register exact runtime fixture root");
        fail_runtime_orphan_reap_for_test(session_id);
        let error = match prepare_runtime_reap_proc_root_operation(session_id) {
            Ok(_) => panic!("injected runtime failure wins before permit consumption"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("injected runtime orphan reap failure")
        );
        let lease = take_runtime_reap_proc_root(session_id)
            .expect("failed preparation leaves the exact permit pending");
        assert_eq!(lease.proc_root(), fixture.proc_root());
        drop(guard);
        drop(lease);
        assert!(take_runtime_reap_proc_root(session_id).is_none());
    }

    #[test]
    fn startup_public_entrypoints_keep_default_domain_and_live_proc() {
        let source = include_str!("reaper.rs");
        let body = source
            .split_once("fn reap_startup_process_ownership_inner")
            .expect("production process-first wrapper")
            .1;
        assert!(body.contains("StartupProcessDomain::default_domain()"));
        assert!(body.contains("Path::new(\"/proc\")"));
        assert_eq!(
            source.matches("STARTUP_PROVIDER_AFTER_SCAN_HOOK").count(),
            1
        );
    }

    #[test]
    fn startup_settlement_fault_permits_are_candidate_keyed_across_threads_and_unwind_safe() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let permit = scoped_startup_settlement_reap_failure(first);
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[second]
        ));
        std::thread::spawn(move || {
            assert!(take_startup_settlement_fault(
                StartupSettlementFaultKind::Reap,
                &[first]
            ));
            drop(permit);
        })
        .join()
        .expect("cross-thread permit consumer");
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[first]
        ));

        let candidate = Uuid::new_v4();
        let _ = std::panic::catch_unwind(|| {
            let _permit = scoped_startup_settlement_scan_proof_failure(candidate);
            panic!("exercise permit unwind cleanup");
        });
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::ScanProof,
            &[candidate]
        ));

        let nested = Uuid::new_v4();
        let outer = scoped_startup_settlement_reap_failure(nested);
        let inner = scoped_startup_settlement_reap_failure(nested);
        drop(inner);
        assert!(take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[nested]
        ));
        drop(outer);
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[nested]
        ));

        let kind_isolated = Uuid::new_v4();
        let reap = scoped_startup_settlement_reap_failure(kind_isolated);
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::ScanProof,
            &[kind_isolated]
        ));
        assert!(take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[kind_isolated]
        ));
        drop(reap);
        assert!(!take_startup_settlement_fault(
            StartupSettlementFaultKind::Reap,
            &[kind_isolated]
        ));
    }

    #[test]
    fn startup_after_scan_hook_is_one_shot_nested_thread_isolated_and_unwind_safe() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls = std::sync::Arc::clone(&calls);
        let mut hook: StartupAfterScanHook = Some(Box::new(move || {
            hook_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert!(run_startup_provider_after_scan_hook(&mut hook));
        assert!(!run_startup_provider_after_scan_hook(&mut hook));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let nested_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner_calls = std::sync::Arc::clone(&nested_calls);
        let outer_calls = std::sync::Arc::clone(&nested_calls);
        let mut outer: StartupAfterScanHook = Some(Box::new(move || {
            outer_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut inner: StartupAfterScanHook = Some(Box::new(move || {
                inner_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            assert!(run_startup_provider_after_scan_hook(&mut inner));
        }));
        assert!(run_startup_provider_after_scan_hook(&mut outer));
        assert_eq!(nested_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        let thread_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread_hook_calls = std::sync::Arc::clone(&thread_calls);
        std::thread::spawn(move || {
            let mut thread_hook: StartupAfterScanHook = Some(Box::new(move || {
                thread_hook_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            assert!(run_startup_provider_after_scan_hook(&mut thread_hook));
            assert!(!run_startup_provider_after_scan_hook(&mut thread_hook));
        })
        .join()
        .expect("thread-local invocation hook");
        assert_eq!(thread_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        struct PendingCapture(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for PendingCapture {
            fn drop(&mut self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pending_drops = std::sync::Arc::clone(&drops);
        let _ = std::panic::catch_unwind(move || {
            let capture = PendingCapture(pending_drops);
            let _pending: StartupAfterScanHook = Some(Box::new(move || {
                drop(capture);
            }));
            panic!("drop pending after-scan capture during unwind");
        });
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_settlement_reaper_reaches_fixed_point_and_preserves_unrelated_processes() {
        let fixture = StartupReaperFixture::new();
        let candidate = Uuid::new_v4();
        let unrelated_id = Uuid::new_v4();
        let mut first = fixture.spawn(Some(candidate), None, &fixture.domain(), true);
        let spawned_after_scan = std::sync::Arc::new(std::sync::Mutex::new(None));
        let hook_child = std::sync::Arc::clone(&spawned_after_scan);
        let mut unrelated = fixture.spawn(Some(unrelated_id), None, &fixture.domain(), true);
        let hook_fixture = fixture.clone();

        let ownership = StartupProcessOwnership::for_sessions_in_domain(
            HashSet::from([candidate]),
            fixture.domain(),
        );
        let reaped = reap_startup_owned_orphans_at(
            &ownership,
            fixture.proc_root(),
            Some(Box::new(move || {
                *hook_child.lock().expect("lock hook child") =
                    Some(hook_fixture.spawn(Some(candidate), None, &hook_fixture.domain(), true));
            })),
        )
        .expect("reap exact candidate cohort to fixed point");
        assert_eq!(reaped, 2);
        first.wait_signalled("first stamped child");
        let mut late = spawned_after_scan
            .lock()
            .expect("lock late child")
            .take()
            .expect("after-scan hook spawned child");
        late.wait_signalled("after-scan stamped child");
        unrelated.assert_alive("different exact session stamp must survive");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_preserves_exact_detached_cohort_but_reaps_other_invocations() {
        use crate::store::provider_turn_custody::NewProviderTurnCustody;
        let store = crate::store::Store::open_in_memory().unwrap();
        let fixture = StartupReaperFixture::new();
        let mut session = rsid_store::test_support::make_test_session();
        session.id = Uuid::new_v4();
        store.insert_session(&session).unwrap();
        let invocation = Uuid::new_v4();
        insert_running_invocation(
            &store,
            invocation,
            rsi_common::model_control::ModelInvocationPurpose::SessionLaunchFresh,
            "session_lifecycle",
        );
        store
            .conn
            .execute(
                "UPDATE model_invocations SET session_id=?2 WHERE id=?1",
                rusqlite::params![invocation.to_string(), session.id.to_string()],
            )
            .unwrap();
        store
            .set_session_model_invocation(session.id, Some(invocation))
            .unwrap();
        let mut shim = fixture.spawn(Some(session.id), Some(invocation), &fixture.domain(), true);
        let mut provider =
            fixture.spawn(Some(session.id), Some(invocation), &fixture.domain(), true);
        let mut stale = fixture.spawn(
            Some(session.id),
            Some(Uuid::new_v4()),
            &fixture.domain(),
            true,
        );
        let spool = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: lock files only; no sandbox allocation.
        let lock = std::fs::File::create(spool.path().join("alive.lock")).unwrap();
        lock.lock().unwrap();
        let stat = std::fs::read_to_string(
            fixture
                .proc_root()
                .join(shim.pid().to_string())
                .join("stat"),
        )
        .unwrap();
        let start_time = stat
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        store
            .insert_provider_turn_custody(&NewProviderTurnCustody {
                worker_scope: None,
                invocation_id: invocation,
                session_id: session.id,
                spool_dir: spool.path().to_path_buf(),
                pid: shim.pid() as u32,
                start_time: Some(start_time),
                boot_id: Uuid::new_v4(),
            })
            .unwrap();
        assert_eq!(
            reap_startup_process_ownership_for_domain_at(
                &store,
                fixture.domain(),
                fixture.proc_root(),
                None
            )
            .unwrap(),
            1
        );
        stale.wait_signalled("stale invocation is reaped");
        shim.assert_alive("detached shim survives startup");
        provider.assert_alive("provider in the exact detached invocation survives startup");
        // Once lock liveness is gone the same durable row grants no exemption.
        lock.unlock().unwrap();
        assert_eq!(
            reap_startup_process_ownership_for_domain_at(
                &store,
                fixture.domain(),
                fixture.proc_root(),
                None
            )
            .unwrap(),
            2
        );
        shim.wait_signalled("unlocked shim is ordinary orphan");
        provider.wait_signalled("unlocked provider is ordinary orphan");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_process_first_reaps_pre_session_agent_child_and_scheduled_fresh_invocations() {
        let store = crate::store::Store::open_in_memory().expect("startup ownership store");
        let fixture = StartupReaperFixture::new();
        let agent_invocation = Uuid::new_v4();
        let scheduled_invocation = Uuid::new_v4();
        let reserved_child = Uuid::new_v4();
        insert_running_invocation(
            &store,
            agent_invocation,
            rsi_common::model_control::ModelInvocationPurpose::AgentSpawnChild,
            "orchestration",
        );
        insert_running_invocation(
            &store,
            scheduled_invocation,
            rsi_common::model_control::ModelInvocationPurpose::ScheduledFresh,
            "background",
        );
        let mut agent = fixture.spawn(
            Some(reserved_child),
            Some(agent_invocation),
            &fixture.domain(),
            true,
        );
        let mut scheduled =
            fixture.spawn(None, Some(scheduled_invocation), &fixture.domain(), true);

        let reaped = reap_startup_process_ownership_for_domain_at(
            &store,
            fixture.domain(),
            fixture.proc_root(),
            None,
        )
        .expect("process-first invocation recovery");
        assert_eq!(reaped, 2);
        agent.wait_signalled("pre-Session AgentChild invocation");
        scheduled.wait_signalled("scheduled Fresh invocation");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_process_first_reaps_terminal_sessions_and_foreign_extra_cannot_veto() {
        let store = crate::store::Store::open_in_memory().expect("startup ownership store");
        let fixture = StartupReaperFixture::new();
        let completed_id = Uuid::new_v4();
        let failed_id = Uuid::new_v4();
        for (id, status) in [
            (completed_id, rsi_common::types::SessionStatus::Completed),
            (failed_id, rsi_common::types::SessionStatus::Failed),
        ] {
            let mut session = rsid_store::test_support::make_test_session();
            session.id = id;
            session.status = status;
            store
                .insert_session(&session)
                .expect("insert terminal Session");
        }
        let mut completed = fixture.spawn(
            Some(completed_id),
            Some(Uuid::new_v4()),
            &fixture.domain(),
            true,
        );
        let mut failed = fixture.spawn(Some(failed_id), None, &fixture.domain(), true);

        let reaped = reap_startup_process_ownership_for_domain_at(
            &store,
            fixture.domain(),
            fixture.proc_root(),
            None,
        )
        .expect("terminal Session ownership recovery");
        assert_eq!(reaped, 2);
        completed.wait_signalled("Completed Session orphan");
        failed.wait_signalled("Failed Session orphan");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_process_first_preserves_cloned_ids_in_another_socket_namespace() {
        let local = crate::store::Store::open_in_memory().expect("local startup Store");
        let foreign = crate::store::Store::open_in_memory().expect("foreign startup Store");
        let fixture = StartupReaperFixture::new();
        let foreign_fixture = StartupReaperFixture::new();
        let foreign_id = Uuid::new_v4();
        let mut foreign_session = rsid_store::test_support::make_test_session();
        foreign_session.id = foreign_id;
        local
            .insert_session(&foreign_session)
            .expect("insert overlapping local Session owner");
        foreign
            .insert_session(&foreign_session)
            .expect("insert foreign Session owner");
        let ambient_id = Uuid::new_v4();
        let mut foreign_process =
            fixture.spawn(Some(foreign_id), None, &foreign_fixture.domain(), true);
        let mut ambient = fixture.spawn(Some(ambient_id), None, &foreign_fixture.domain(), true);

        let reaped = reap_startup_process_ownership_for_domain_at(
            &local,
            fixture.domain(),
            fixture.proc_root(),
            None,
        )
        .expect("foreign namespace does not fail local startup");
        assert_eq!(reaped, 0);
        foreign_process.assert_alive("cloned UUID in foreign socket namespace");
        ambient.assert_alive("ambient unowned Session stamp");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_process_first_rechecks_store_ownership_after_first_empty_pass() {
        let store = crate::store::Store::open_in_memory().expect("startup ownership store");
        let fixture = StartupReaperFixture::new();
        let invocation_id = Uuid::new_v4();
        insert_running_invocation(
            &store,
            invocation_id,
            rsi_common::model_control::ModelInvocationPurpose::ScheduledFresh,
            "background",
        );
        let late = std::sync::Arc::new(std::sync::Mutex::new(None));
        let hook_child = std::sync::Arc::clone(&late);
        let hook_fixture = fixture.clone();
        let reaped = reap_startup_process_ownership_for_domain_at(
            &store,
            fixture.domain(),
            fixture.proc_root(),
            Some(Box::new(move || {
                *hook_child.lock().expect("lock late invocation") = Some(hook_fixture.spawn(
                    None,
                    Some(invocation_id),
                    &hook_fixture.domain(),
                    true,
                ));
            })),
        )
        .expect("late invocation reaches owned fixed point");
        assert_eq!(reaped, 1);
        let mut late = late
            .lock()
            .expect("lock late invocation")
            .take()
            .expect("first-empty hook spawned invocation");
        late.wait_signalled("late invocation after first empty pass");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_legacy_fallback_requires_exact_socket_and_store_owned_id() {
        let store = crate::store::Store::open_in_memory().expect("startup ownership store");
        let fixture = StartupReaperFixture::new();
        let wrong_fixture = StartupReaperFixture::new();
        let mut session = rsid_store::test_support::make_test_session();
        session.status = rsi_common::types::SessionStatus::Completed;
        store.insert_session(&session).expect("insert legacy owner");
        let mut exact = fixture.spawn(Some(session.id), None, &fixture.domain(), false);
        let mut wrong_socket =
            fixture.spawn(Some(session.id), None, &wrong_fixture.domain(), false);

        let reaped = reap_startup_process_ownership_for_domain_at(
            &store,
            fixture.domain(),
            fixture.proc_root(),
            None,
        )
        .expect("bounded legacy fallback recovery");
        assert_eq!(reaped, 1);
        exact.wait_signalled("exact legacy socket + Store ID");
        wrong_socket.assert_alive("wrong legacy socket with cloned ID");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runtime_capacity_reaper_uses_namespace_fixed_point_and_preserves_foreign_clone() {
        let fixture = StartupReaperFixture::new();
        let foreign_fixture = StartupReaperFixture::new();
        let session_id = Uuid::new_v4();
        let mut first = fixture.spawn(Some(session_id), None, &fixture.domain(), true);
        let late = std::sync::Arc::new(std::sync::Mutex::new(None));
        let hook_child = std::sync::Arc::clone(&late);
        let mut foreign = fixture.spawn(Some(session_id), None, &foreign_fixture.domain(), true);
        let hook_fixture = fixture.clone();

        let ownership = StartupProcessOwnership::for_sessions_in_domain(
            HashSet::from([session_id]),
            fixture.domain(),
        );
        let reaped = reap_startup_owned_orphans_at(
            &ownership,
            fixture.proc_root(),
            Some(Box::new(move || {
                *hook_child.lock().expect("lock runtime hook child") =
                    Some(hook_fixture.spawn(Some(session_id), None, &hook_fixture.domain(), true));
            })),
        )
        .expect("runtime exact fixed-point reap");
        assert_eq!(reaped, 2);
        first.wait_signalled("first runtime orphan");
        let mut late = late
            .lock()
            .expect("lock late runtime child")
            .take()
            .expect("runtime hook spawned late child");
        late.wait_signalled("late runtime orphan");
        foreign.assert_alive("foreign namespace with cloned Session ID");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_provider_reaper_catches_child_after_first_empty_inventory() {
        let fixture = StartupReaperFixture::new();
        let candidate = Uuid::new_v4();
        let spawned_after_empty = std::sync::Arc::new(std::sync::Mutex::new(None));
        let hook_child = std::sync::Arc::clone(&spawned_after_empty);
        let ownership = StartupProcessOwnership::for_sessions_in_domain(
            HashSet::from([candidate]),
            fixture.domain(),
        );
        let hook_fixture = fixture.clone();
        let result = reap_startup_owned_orphans_at(
            &ownership,
            fixture.proc_root(),
            Some(Box::new(move || {
                *hook_child.lock().expect("lock hook child") =
                    Some(hook_fixture.spawn(Some(candidate), None, &hook_fixture.domain(), true));
            })),
        );
        let mut late = spawned_after_empty
            .lock()
            .expect("lock late child")
            .take()
            .expect("first-empty hook spawned child");
        assert_eq!(
            result.expect("second empty inventory must observe and reap the late child"),
            1
        );
        late.wait_signalled("child spawned after first empty inventory");
    }

    #[test]
    fn startup_provider_kill_pins_identity_before_final_reproof_and_signal() {
        let source = include_str!("reaper.rs");
        let start = source
            .find("fn kill_startup_provider_orphans(")
            .expect("Linux startup provider kill function");
        let end = source[start..]
            .find("#[cfg(not(target_os = \"linux\"))]")
            .map(|offset| start + offset)
            .expect("non-Linux fallback follows Linux kill function");
        let body = &source[start..end];
        let pidfd_open = body.find("pidfd_open").expect("open kernel process handle");
        let start_reproof = body
            .find("let Some((current_start_time")
            .expect("start-time reproof");
        let environ_reproof = body
            .find("let environ = match read_bounded_proc_file")
            .expect("environment reproof");
        let final_reproof = body
            .find("let Some((final_start_time")
            .expect("final start-time reproof");
        let pinned_signal = body
            .find("pidfd_send_signal")
            .expect("signal through pinned kernel process handle");

        assert!(pidfd_open < start_reproof);
        assert!(start_reproof < environ_reproof);
        assert!(environ_reproof < final_reproof);
        assert!(final_reproof < pinned_signal);
        assert!(!body.contains("nix::sys::signal::kill"));
    }

    #[test]
    fn runtime_reapers_delegate_to_the_fixed_point_pidfd_primitive() {
        let source = include_str!("reaper.rs");
        let ordinary_start = source
            .find("pub fn reap_orphans_for_session")
            .expect("ordinary runtime reaper");
        let ordinary_end = source[ordinary_start..]
            .find("static CAPACITY_REAP_FAILURE")
            .map(|offset| ordinary_start + offset)
            .expect("capacity test seam follows ordinary reaper");
        let ordinary = &source[ordinary_start..ordinary_end];
        let capacity_start = source
            .find("pub fn reap_capacity_orphans_checked")
            .expect("capacity runtime reaper");
        let capacity_end = source[capacity_start..]
            .find("static STARTUP_PROVIDER_REAP_FAILURE")
            .map(|offset| capacity_start + offset)
            .expect("startup test seam follows capacity reaper");
        let capacity = &source[capacity_start..capacity_end];

        for body in [ordinary, capacity] {
            assert!(body.contains("reap_startup_owned_orphans_checked"));
            assert!(!body.contains("nix::sys::signal::kill"));
            assert!(!body.contains("PermissionDenied"));
        }
    }

    #[test]
    fn non_linux_recovery_requires_proof_and_never_uses_a_numeric_signal() {
        let source = include_str!("reaper.rs");
        for function in [
            "pub fn reap_orphans_for_session",
            "pub fn reap_capacity_orphans_checked",
            "pub fn reap_startup_process_ownership_checked",
        ] {
            let start = source.find(function).expect("reaper entry point");
            let body = &source[start..source.len().min(start + 1_800)];
            assert!(body.contains("cfg(not(target_os = \"linux\"))"));
            assert!(
                body.contains("reap_recovery_cohort_checked")
                    || body.contains("reap_orphans_for_session(session_id, Vec::new())")
            );
        }
        let fallback_marker =
            "#[cfg(not(target_os = \"linux\"))]\nfn kill_startup_provider_orphans(";
        let fallback = source
            .find(fallback_marker)
            .expect("non-Linux signal fallback");
        let fallback_end = source[fallback..]
            .find("fn read_bounded_proc_file")
            .map(|offset| fallback + offset)
            .expect("bounded proc reader follows non-Linux fallback");
        let body = &source[fallback..fallback_end];
        assert!(body.contains("provider_cohort_recovery_held"));
        assert!(!body.contains("nix::sys::signal::kill"));
    }

    #[test]
    fn startup_stamp_parser_rejects_duplicate_owned_identity_with_exact_pid() {
        let candidate = Uuid::new_v4();
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([candidate]));
        let namespace =
            String::from_utf8(ownership.domain.namespace.clone()).expect("test namespace is UTF-8");
        let environment = format!(
            "{}={namespace}\0{}={candidate}\0{}={candidate}\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_SESSION_ID,
            rsi_common::identity::ENV_SESSION_ID,
        );
        let observation =
            parse_startup_stamp_observation(environment.as_bytes()).expect("bounded parse");
        let error = observation
            .authorized_exact_stamp(4242, &ownership)
            .expect_err("duplicate owned stamp fails closed");
        assert!(error.to_string().contains("process 4242"));
        assert!(error.to_string().contains("duplicate SEED_SESSION_ID"));
    }

    #[test]
    fn startup_stamp_parser_rejects_owned_plus_foreign_duplicate_but_ignores_wholly_foreign() {
        let candidate = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([candidate]));
        let namespace =
            String::from_utf8(ownership.domain.namespace.clone()).expect("test namespace is UTF-8");
        let environment = format!(
            "{}={namespace}\0{}={candidate}\0{}={foreign}\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_SESSION_ID,
            rsi_common::identity::ENV_SESSION_ID,
        );
        let observation =
            parse_startup_stamp_observation(environment.as_bytes()).expect("bounded parse");
        assert!(
            observation.authorized_exact_stamp(7, &ownership).is_err(),
            "one current-DB ID makes duplicate structure fail closed"
        );
        let foreign_ownership = StartupProcessOwnership {
            domain: StartupProcessDomain::for_socket(Path::new("/tmp/foreign-daemon.sock")),
            detached_turns: Vec::new(),
            namespaced_session_ids: None,
            session_ids: HashSet::from([candidate]),
            invocation_ids: HashSet::new(),
        };
        assert_eq!(
            observation
                .authorized_exact_stamp(7, &foreign_ownership)
                .expect("foreign namespace remains inert despite overlapping UUID"),
            None
        );
    }

    #[test]
    fn startup_stamp_parser_rejects_malformed_owned_tuple_and_accepts_exact_pair() {
        let session_id = Uuid::new_v4();
        let invocation_id = Uuid::new_v4();
        let ownership = StartupProcessOwnership::for_sessions(HashSet::from([session_id]));
        let namespace =
            String::from_utf8(ownership.domain.namespace.clone()).expect("test namespace is UTF-8");
        let malformed = format!(
            "{}={namespace}\0{}={session_id}\0{}=NOT-CANONICAL\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_SESSION_ID,
            rsi_common::identity::ENV_MODEL_INVOCATION_ID,
        );
        assert!(
            parse_startup_stamp_observation(malformed.as_bytes())
                .expect("bounded malformed parse")
                .authorized_exact_stamp(99, &ownership)
                .is_err()
        );

        let exact = format!(
            "{}={namespace}\0{}={session_id}\0{}={invocation_id}\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_SESSION_ID,
            rsi_common::identity::ENV_MODEL_INVOCATION_ID,
        );
        assert_eq!(
            parse_startup_stamp_observation(exact.as_bytes())
                .expect("bounded exact parse")
                .authorized_exact_stamp(99, &ownership)
                .expect("exact pair is valid"),
            Some(StartupExactStamp {
                proof: StartupOwnershipProof::Namespaced,
                namespace: Some(namespace.into_bytes()),
                socket: None,
                session_id: Some(session_id),
                invocation_id: Some(invocation_id),
            })
        );
    }

    #[test]
    fn startup_stamp_parser_rejects_duplicate_matching_namespace_but_ignores_foreign_namespace() {
        let ownership = StartupProcessOwnership::for_sessions(HashSet::new());
        let namespace =
            String::from_utf8(ownership.domain.namespace.clone()).expect("test namespace is UTF-8");
        let duplicate = format!(
            "{}={namespace}\0{}={namespace}\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
        );
        let error = parse_startup_stamp_observation(duplicate.as_bytes())
            .expect("parse duplicate namespace")
            .authorized_exact_stamp(
                8128,
                &StartupProcessOwnership {
                    namespaced_session_ids: None,
                    ..ownership.clone()
                },
            )
            .expect_err("duplicate matching namespace fails closed");
        assert!(
            error
                .to_string()
                .contains("duplicate SEED_PROCESS_OWNERSHIP_NAMESPACE")
        );

        let foreign_namespace = rsi_common::identity::process_ownership_namespace_for_socket(
            Path::new("/tmp/rsi-parser-foreign.sock"),
        );
        let foreign = format!(
            "{}={foreign_namespace}\0{}={}\0",
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::ENV_SESSION_ID,
            Uuid::new_v4(),
        );
        assert_eq!(
            parse_startup_stamp_observation(foreign.as_bytes())
                .expect("parse foreign namespace")
                .authorized_exact_stamp(8129, &ownership)
                .expect("foreign namespace stays inert"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_inventory_skips_unreadable_same_uid_process_and_keeps_readable_stamp() {
        let directory = tempfile::tempdir().expect("create fake proc root");
        let uid = std::fs::metadata(directory.path())
            .expect("stat fake proc root")
            .uid();
        let pid = 4421;
        let process_root = directory.path().join(pid.to_string());
        std::fs::create_dir_all(&process_root).expect("create fake process");
        write_fake_platform_stat(&process_root, pid, "provider", 1, 99);
        let environ = process_root.join("environ");
        std::fs::write(
            &environ,
            format!(
                "{}={}\0",
                rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
                rsi_common::identity::process_ownership_namespace()
            ),
        )
        .expect("write fake environment");
        std::fs::set_permissions(&environ, std::fs::Permissions::from_mode(0o000))
            .expect("make fake environment unreadable");

        let readable_pid = pid + 1;
        let readable_root = directory.path().join(readable_pid.to_string());
        std::fs::create_dir_all(&readable_root).expect("create readable process");
        write_fake_platform_stat(&readable_root, readable_pid, "provider", 1, 100);
        let session_id = Uuid::new_v4();
        std::fs::write(
            readable_root.join("environ"),
            format!("{}={session_id}\0", rsi_common::identity::ENV_SESSION_ID),
        )
        .expect("write readable stamped environment");

        let inventory = scan_startup_process_inventory(
            directory.path(),
            -1,
            uid,
            StdInstant::now() + Duration::from_secs(1),
        )
        .expect("unreadable process cannot block readable ownership proof");
        std::fs::set_permissions(&environ, std::fs::Permissions::from_mode(0o600))
            .expect("restore cleanup permissions");
        assert_eq!(inventory.processes.len(), 1);
        assert_eq!(inventory.processes[0].pid, readable_pid);
        assert!(inventory.session_ids.contains(&session_id));

        let cmdline = process_root.join("cmdline");
        std::fs::write(&cmdline, b"unreadable cmdline").expect("write fake cmdline");
        std::fs::set_permissions(&cmdline, std::fs::Permissions::from_mode(0o000))
            .expect("make fake cmdline unreadable");
        assert!(
            !process_has_exact_cmdline(directory.path(), pid, b"provider\0", "startup")
                .expect("unreadable cmdline cannot prove an exact process")
        );
        std::fs::set_permissions(&cmdline, std::fs::Permissions::from_mode(0o600))
            .expect("restore cmdline cleanup permissions");
    }
}

#[cfg(all(target_os = "macos", any(test, feature = "test-seam")))]
pub use orphans_macos::stamped_orphan_child_wait;
