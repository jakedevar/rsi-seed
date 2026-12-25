//! Complete bounded native proof for detached Cargo outputs (#960).
//! Reuses the shared libproc readers; a withheld or unstable read retains output.
use nix::libc;
use rsi_common::sandbox_storage::SandboxReclaimCheck;
use rsid_core::libproc_macos::{
    Prefixes, credentials, executable, exited, fd_vnode, is_vnode, list_fds, list_pids,
    process_arguments, working_directory,
};
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

fn check(name: &'static str) -> SandboxReclaimCheck {
    SandboxReclaimCheck::new(name)
}
use rsi_common::sandbox_storage::{
    SANDBOX_STRAY_PROCESS_BLOCKERS_MAX, SandboxStrayProcessBlockerV1 as Blocker,
    SandboxStrayProcessProof as Proof, SandboxStrayProcessRefusal as Refusal,
    SandboxStrayProcessScanV1 as ScanReport,
};
use rsid_core::libproc_macos::{is_platform_binary, pid_info, process_table_start_micros};

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static TEST_INVENTORY: std::cell::RefCell<Option<Vec<i32>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
#[allow(dead_code)]
pub(super) fn with_test_inventory<T>(pids: Vec<i32>, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_INVENTORY.with(|inventory| *inventory.borrow_mut() = None);
        }
    }
    TEST_INVENTORY.with(|inventory| {
        assert!(inventory.borrow_mut().replace(pids).is_none());
    });
    let _reset = Reset;
    f()
}

fn process_inventory() -> Option<Vec<i32>> {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(pids) = TEST_INVENTORY.with(|inventory| inventory.borrow().clone()) {
        return Some(pids);
    }
    list_pids()
}

#[derive(Debug, PartialEq, Eq)]
struct ProbeFailure {
    operation: &'static str,
    proof: Proof,
    errno: Option<i32>,
}
impl ProbeFailure {
    fn native(operation: &'static str, code: i32) -> Self {
        Self {
            operation,
            proof: if operation == "budget" {
                Proof::BudgetExhausted
            } else {
                Proof::NativeReadFailed
            },
            errno: (operation != "budget").then_some(code),
        }
    }
    fn policy(operation: &'static str, proof: Proof) -> Self {
        Self {
            operation,
            proof,
            errno: None,
        }
    }
}

pub(super) struct ScanRefusal {
    pub check: SandboxReclaimCheck,
    pub report: ScanReport,
}

struct Collector {
    report: ScanReport,
    started: std::time::Instant,
    active: bool,
    active_pid: Option<i32>,
    unprovable: bool,
    unstable: bool,
    budget: bool,
}
impl Collector {
    fn new() -> Self {
        Self {
            report: ScanReport {
                refusal: Refusal::RefusedInventoryUnavailable,
                attempts: 1,
                elapsed_millis: 0,
                collection_complete: true,
                blocker_count: 0,
                blockers_truncated: false,
                blockers: Vec::new(),
            },
            started: std::time::Instant::now(),
            active: false,
            active_pid: None,
            unprovable: false,
            unstable: false,
            budget: false,
        }
    }
    fn record(&mut self, pid: Option<i32>, start: Option<u64>, failure: ProbeFailure) {
        self.active |= failure.proof == Proof::ActiveConsumer;
        if failure.proof == Proof::ActiveConsumer {
            self.active_pid = self.active_pid.or(pid);
        }
        self.unprovable |= matches!(
            failure.proof,
            Proof::NativeReadFailed
                | Proof::EnvironmentWithheldOrEmpty
                | Proof::MalformedEnvironment
                | Proof::MalformedNativeRecord
        );
        self.unstable |= matches!(failure.proof, Proof::IdentityChanged | Proof::NewPid);
        self.budget |= failure.proof == Proof::BudgetExhausted;
        if matches!(
            failure.proof,
            Proof::BudgetExhausted | Proof::InventoryUnavailable
        ) {
            self.report.collection_complete = false;
        }
        self.report.blocker_count = self.report.blocker_count.saturating_add(1);
        if self.report.blockers.len() == SANDBOX_STRAY_PROCESS_BLOCKERS_MAX {
            self.report.blockers_truncated = true;
            // A long list of uncertain residents must not hide the process
            // known to hold this target. Keep active samples first, with the
            // same record bound and an honest count of omitted uncertainty.
            if failure.proof == Proof::ActiveConsumer
                && let Some(index) = self
                    .report
                    .blockers
                    .iter()
                    .rposition(|blocker| blocker.proof != Proof::ActiveConsumer)
            {
                self.report.blockers.remove(index);
            } else {
                return;
            }
        }
        let mut blocker = Blocker {
            pid: pid.map(|pid| pid as u32),
            name: None,
            name_truncated: false,
            name_errno: None,
            platform_binary: None,
            platform_binary_errno: None,
            metadata_identity_verified: false,
            proof: failure.proof,
            operation: failure.operation.into(),
            errno: failure.errno,
        };
        // Diagnostic metadata never supplies consumer proof. Fence its process
        // incarnation separately, and omit it if either identity read fails.
        if let (Some(pid), Some(start)) = (pid, start) {
            let name = pid_info::<libc::proc_bsdinfo>(pid);
            let platform = is_platform_binary(pid);
            if process_table_start_micros(pid) == Ok(start) {
                blocker.metadata_identity_verified = true;
                match name {
                    Ok(info) => {
                        let raw = if info.pbi_name[0] != 0 {
                            &info.pbi_name[..]
                        } else {
                            &info.pbi_comm[..]
                        };
                        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
                        blocker.name_truncated = end == raw.len() || end > 32;
                        if end > 0 {
                            blocker.name = Some(
                                raw[..end.min(32)]
                                    .iter()
                                    .map(|b| {
                                        let b = *b as u8;
                                        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
                                            b as char
                                        } else {
                                            '_'
                                        }
                                    })
                                    .collect(),
                            );
                        }
                    }
                    Err(code) => blocker.name_errno = Some(code),
                }
                match platform {
                    Ok(fact) => blocker.platform_binary = Some(fact),
                    Err(code) => blocker.platform_binary_errno = Some(code),
                }
            }
        }
        self.report.blockers.push(blocker);
    }
    fn finish(mut self) -> Result<(), ScanRefusal> {
        if self.report.blocker_count == 0 {
            return Ok(());
        }
        let (refusal, name) = if self.active {
            (Refusal::RefusedActiveConsumer, "process_uses_sandbox")
        } else if self.unprovable {
            (
                Refusal::RefusedUnprovableResident,
                "refused_unprovable_resident",
            )
        } else if self.budget {
            (Refusal::RefusedBudget, "process_scan_budget")
        } else if self.unstable {
            (
                Refusal::RefusedUnstableInventory,
                "process_inventory_unstable",
            )
        } else {
            (
                Refusal::RefusedInventoryUnavailable,
                "process_scan_unreadable",
            )
        };
        self.report.refusal = refusal;
        self.report.elapsed_millis =
            self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let subject = if self.active {
            self.active_pid.map(|pid| pid as u32)
        } else {
            self.report.blockers.first().and_then(|b| b.pid)
        };
        let check = subject.map_or_else(
            || check(name),
            |pid| SandboxReclaimCheck::with_subject(name, pid.to_string()),
        );
        Err(ScanRefusal {
            check,
            report: self.report,
        })
    }
}
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}
/// Complete bounded collection: no first uncertain resident hides another.
/// A proven holder still has priority, with all encountered blockers retained.
pub(super) fn prove_no_stray_consumer(
    root: &Path,
    target: &Path,
    own_fds: &[BorrowedFd<'_>],
    pass_deadline: std::time::Instant,
) -> Result<(), ScanRefusal> {
    use rsid_core::libproc_macos::process_start;
    let roots = Prefixes::new(root);
    let targets = Prefixes::new(target);
    let uid = nix::unistd::geteuid().as_raw();
    let deadline =
        pass_deadline.min(std::time::Instant::now() + std::time::Duration::from_secs(10));
    let mut remaining = 1_000_000usize;
    let mut checkpoint = || {
        remaining = remaining.checked_sub(1).ok_or(libc::E2BIG)?;
        if std::time::Instant::now() >= deadline {
            return Err(libc::ETIMEDOUT);
        }
        Ok(())
    };
    let mut collector = Collector::new();
    let Some(mut inventory) = process_inventory() else {
        collector.record(
            None,
            None,
            ProbeFailure::policy("inventory", Proof::InventoryUnavailable),
        );
        return collector.finish();
    };
    inventory.retain(|pid| *pid > 0);
    inventory.sort_unstable();
    inventory.dedup();
    if inventory.len() > 131_072 {
        collector.record(
            None,
            None,
            ProbeFailure::policy("inventory", Proof::BudgetExhausted),
        );
        return collector.finish();
    }
    let mut identities = Vec::new();
    for &pid in &inventory {
        if let Err(code) = checkpoint() {
            collector.record(None, None, ProbeFailure::native("budget", code));
            return collector.finish();
        }
        let mut listed_start = None;
        let mut probe = || -> Result<bool, ProbeFailure> {
            // Foreign/zombie PIDs remain fenced against reuse by a consumer.
            let start =
                process_table_start_micros(pid).map_err(|e| ProbeFailure::native("identity", e))?;
            listed_start = Some(start);
            identities.push((pid, start));
            let owner = credentials(pid).map_err(|e| ProbeFailure::native("credentials", e))?;
            if owner.uid != uid && owner.ruid != uid || owner.zombie {
                return Ok(false);
            }
            let before = process_start(pid).map_err(|e| ProbeFailure::native("identity", e))?;
            if before.started_micros != start {
                return Err(ProbeFailure::policy("identity", Proof::IdentityChanged));
            }
            let held = strict_process_uses(pid, &roots, &targets, own_fds, &mut checkpoint)?;
            if held {
                return Ok(true);
            }
            if process_start(pid).map_err(|e| ProbeFailure::native("identity", e))? != before {
                return Err(ProbeFailure::policy("identity", Proof::IdentityChanged));
            }
            Ok(false)
        };
        match probe() {
            Ok(true) => collector.record(
                Some(pid),
                listed_start,
                ProbeFailure::policy("consumer", Proof::ActiveConsumer),
            ),
            Ok(false) => {}
            Err(failure) if failure.errno.is_some_and(exited) => {}
            Err(failure) => {
                let budget = failure.proof == Proof::BudgetExhausted;
                collector.record(Some(pid), listed_start, failure);
                if budget {
                    return collector.finish();
                }
            }
        }
    }
    match process_inventory() {
        None => collector.record(
            None,
            None,
            ProbeFailure::policy("inventory", Proof::InventoryUnavailable),
        ),
        Some(after) if after.len() > 131_072 => collector.record(
            None,
            None,
            ProbeFailure::policy("inventory", Proof::BudgetExhausted),
        ),
        Some(after) => verify_inventory(
            &identities,
            &after,
            process_table_start_micros,
            checkpoint,
            &mut collector,
        ),
    }
    collector.finish()
}

fn verify_inventory(
    identities: &[(i32, u64)],
    after: &[i32],
    mut read_start: impl FnMut(i32) -> Result<u64, i32>,
    mut checkpoint: impl FnMut() -> Result<(), i32>,
    collector: &mut Collector,
) {
    for &pid in after.iter().filter(|pid| **pid > 0) {
        if let Err(code) = checkpoint() {
            collector.record(None, None, ProbeFailure::native("budget", code));
            return;
        }
        if identities
            .binary_search_by_key(&pid, |(seen, _)| *seen)
            .is_err()
        {
            collector.record(
                Some(pid),
                read_start(pid).ok(),
                ProbeFailure::policy("inventory", Proof::NewPid),
            );
        }
    }
    for &(pid, start) in identities {
        if let Err(code) = checkpoint() {
            collector.record(None, None, ProbeFailure::native("budget", code));
            return;
        }
        match read_start(pid) {
            Ok(now) if now == start => {}
            Err(code) if exited(code) => {}
            Ok(_) => collector.record(
                Some(pid),
                None,
                ProbeFailure::policy("identity", Proof::IdentityChanged),
            ),
            Err(code) => collector.record(Some(pid), None, ProbeFailure::native("identity", code)),
        }
    }
}

fn strict_process_uses(
    pid: i32,
    roots: &Prefixes,
    targets: &Prefixes,
    own_fds: &[BorrowedFd<'_>],
    checkpoint: &mut impl FnMut() -> Result<(), i32>,
) -> Result<bool, ProbeFailure> {
    use rsid_core::libproc_macos::{procargs_environment, region_at};
    let failure = |step| move |code| ProbeFailure::native(step, code);
    let cwd = working_directory(pid).map_err(failure("cwd"))?.path;
    if roots.contains(&cwd)
        || executable(pid)
            .map_err(failure("exe"))?
            .is_some_and(|exe| roots.contains(&exe))
    {
        return Ok(true);
    }
    let fds = list_fds(pid).map_err(failure("fds"))?;
    for fd in &fds {
        checkpoint().map_err(failure("budget"))?;
        if pid == std::process::id() as i32
            && own_fds.iter().any(|own| own.as_raw_fd() == fd.proc_fd)
        {
            continue;
        }
        if is_vnode(&fd)
            && fd_vnode(pid, fd.proc_fd)
                .map_err(failure("vnode"))?
                .is_some_and(|vnode| roots.contains(&vnode.path))
        {
            return Ok(true);
        }
    }
    let table = |fds: &[libc::proc_fdinfo]| {
        let mut table: Vec<_> = fds.iter().map(|fd| (fd.proc_fd, fd.proc_fdtype)).collect();
        table.sort_unstable();
        table
    };
    if table(&fds) != table(&list_fds(pid).map_err(failure("fds"))?) {
        return Err(ProbeFailure::policy("fds", Proof::IdentityChanged));
    }
    let mut address = 0;
    while let Some(region) = region_at(pid, address).map_err(failure("map"))? {
        checkpoint().map_err(failure("budget"))?;
        if region
            .vnode
            .is_some_and(|vnode| roots.contains(&vnode.path))
        {
            return Ok(true);
        }
        let next = region
            .address
            .checked_add(region.size)
            .ok_or_else(|| ProbeFailure::policy("map", Proof::MalformedNativeRecord))?;
        if next <= address {
            return Err(ProbeFailure::policy("map", Proof::MalformedNativeRecord));
        }
        address = next;
    }
    let record = process_arguments(pid, 2 * 1024 * 1024).map_err(failure("args"))?;
    let environment = procargs_environment(&record);
    let environment = checked_environment(environment.as_deref(), || is_platform_binary(pid))?;
    for variable in environment.split(|byte| *byte == 0) {
        if let Some(value) = variable.strip_prefix(b"CARGO_TARGET_DIR=") {
            let configured = Path::new(OsStr::from_bytes(value));
            let configured = normalize_lexically(&cwd.join(configured));
            if targets.contains(&configured) || roots.contains(&configured) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Preserve the existing strict predicate while distinguishing policy from errno.
fn checked_environment(
    environment: Option<&[u8]>,
    platform: impl FnOnce() -> Result<bool, i32>,
) -> Result<&[u8], ProbeFailure> {
    let environment =
        environment.ok_or_else(|| ProbeFailure::policy("env", Proof::MalformedEnvironment))?;
    if environment.is_empty() && platform().map_err(|e| ProbeFailure::native("sign", e))? {
        return Err(ProbeFailure::policy(
            "env",
            Proof::EnvironmentWithheldOrEmpty,
        ));
    }
    Ok(environment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn inventory_changes_keep_the_concrete_refusal() {
        let identities = [(7, 10), (9, 20)];
        let mut collector = Collector::new();
        verify_inventory(
            &identities,
            &[7, 9, 11, 12],
            |pid| if pid == 7 { Ok(30) } else { Err(libc::EPERM) },
            || Ok(()),
            &mut collector,
        );
        let report = collector.finish().err().unwrap().report;
        assert_eq!(report.blocker_count, 4);
        assert_eq!(
            report
                .blockers
                .iter()
                .map(|b| (b.pid, b.proof))
                .collect::<Vec<_>>(),
            vec![
                (Some(11), Proof::NewPid),
                (Some(12), Proof::NewPid),
                (Some(7), Proof::IdentityChanged),
                (Some(9), Proof::NativeReadFailed)
            ]
        );
        assert_eq!(report.blockers[3].errno, Some(libc::EPERM));
        assert_eq!(report.refusal, Refusal::RefusedUnprovableResident);
        let mut stable = Collector::new();
        verify_inventory(
            &identities,
            &[7, 9],
            |pid| Ok(if pid == 7 { 10 } else { 20 }),
            || Ok(()),
            &mut stable,
        );
        assert!(stable.finish().is_ok(), "FIXTURE stable inventory proof");
        let mut exited = Collector::new();
        verify_inventory(
            &identities,
            &[7],
            |pid| if pid == 7 { Ok(10) } else { Err(libc::ESRCH) },
            || Ok(()),
            &mut exited,
        );
        assert!(exited.finish().is_ok(), "FIXTURE exited identities");
    }

    #[test]
    fn resident_report_is_bounded_and_does_not_mask_active_or_budget() {
        let mut collector = Collector::new();
        for pid in 1..=35 {
            collector.record(
                Some(pid),
                None,
                ProbeFailure::policy("env", Proof::EnvironmentWithheldOrEmpty),
            );
        }
        let refusal = collector.finish().err().unwrap();
        assert_eq!(refusal.report.refusal, Refusal::RefusedUnprovableResident);
        assert_eq!(refusal.report.blocker_count, 35);
        assert_eq!(refusal.report.blockers.len(), 32);
        assert!(refusal.report.blockers_truncated);
        assert!(refusal.report.collection_complete);
        assert_eq!(refusal.report.blockers[0].errno, None);
        assert_eq!(refusal.report.blockers[0].name, None);
        assert!(!refusal.report.blockers[0].metadata_identity_verified);
        let mut active = Collector::new();
        for pid in 1..=35 {
            active.record(
                Some(pid),
                None,
                ProbeFailure::policy("env", Proof::EnvironmentWithheldOrEmpty),
            );
        }
        active.record(
            Some(40),
            None,
            ProbeFailure::policy("consumer", Proof::ActiveConsumer),
        );
        let refusal = active.finish().err().unwrap();
        assert_eq!(refusal.report.refusal, Refusal::RefusedActiveConsumer);
        assert_eq!(refusal.check.token(), "process_uses_sandbox:40");
        assert_eq!(refusal.report.blocker_count, 36);
        assert_eq!(refusal.report.blockers.len(), 32);
        assert!(refusal.report.blockers_truncated);
        assert!(
            refusal.report.blockers.iter().any(|blocker| {
                blocker.pid == Some(40) && blocker.proof == Proof::ActiveConsumer
            })
        );
        let mut budget = Collector::new();
        verify_inventory(
            &[(7, 10)],
            &[7],
            |_| Ok(10),
            || Err(libc::ETIMEDOUT),
            &mut budget,
        );
        let report = budget.finish().err().unwrap().report;
        assert_eq!(report.refusal, Refusal::RefusedBudget);
        assert!(!report.collection_complete);
        assert_eq!(report.blockers[0].proof, Proof::BudgetExhausted);
        let mut missing = Collector::new();
        missing.record(
            None,
            None,
            ProbeFailure::policy("inventory", Proof::InventoryUnavailable),
        );
        let report = missing.finish().err().unwrap().report;
        assert_eq!(report.refusal, Refusal::RefusedInventoryUnavailable);
        assert!(!report.collection_complete);
        writeln!(std::io::stdout(), "960 FIXTURE report: 35 blockers/32 retained; overflow explicit; active beyond bound retained; budget incomplete").unwrap();
    }

    #[test]
    fn environment_uncertainty_is_not_a_native_permission_error() {
        let withheld = checked_environment(Some(b""), || Ok(true)).unwrap_err();
        assert_eq!(withheld.proof, Proof::EnvironmentWithheldOrEmpty);
        assert_eq!(withheld.errno, None);
        let denied = checked_environment(Some(b""), || Err(libc::EPERM)).unwrap_err();
        assert_eq!(denied.proof, Proof::NativeReadFailed);
        assert_eq!(denied.errno, Some(libc::EPERM));
        let malformed = checked_environment(None, || Ok(false)).unwrap_err();
        assert_eq!(malformed.proof, Proof::MalformedEnvironment);
        assert_eq!(malformed.errno, None);
        assert_eq!(checked_environment(Some(b""), || Ok(false)), Ok(&b""[..]));
        assert_eq!(
            checked_environment(Some(b"LANG=C\0"), || panic!(
                "nonempty env needs no platform exemption"
            )),
            Ok(&b"LANG=C\0"[..])
        );
    }

    #[test]
    fn native_blocker_metadata_names_only_the_verified_incarnation() {
        let pid = std::process::id() as i32;
        let start = process_table_start_micros(pid).unwrap();
        let mut collector = Collector::new();
        collector.record(
            Some(pid),
            Some(start),
            ProbeFailure::policy("env", Proof::EnvironmentWithheldOrEmpty),
        );
        let report = collector.finish().err().unwrap().report;
        let blocker = &report.blockers[0];
        assert!(blocker.metadata_identity_verified);
        assert!(blocker.name.as_ref().is_some_and(|name| !name.is_empty()));
        assert_eq!(
            blocker.platform_binary,
            Some(is_platform_binary(pid).unwrap())
        );
        assert_eq!(blocker.errno, None);
        let mut reused = Collector::new();
        reused.record(
            Some(pid),
            Some(start + 1),
            ProbeFailure::policy("identity", Proof::IdentityChanged),
        );
        assert!(!reused.finish().err().unwrap().report.blockers[0].metadata_identity_verified);
    }
    #[test]
    fn strict_native_descriptor_proof_releases_and_budget_refuses() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        let roots = Prefixes::new(&root);
        let targets = Prefixes::new(&target);
        let own = std::process::id() as i32;
        let held = std::fs::File::create(target.join("debug/deps/held.rlib")).unwrap();
        let holding = strict_process_uses(own, &roots, &targets, &[], &mut || Ok(()));
        drop(held);
        assert_eq!(holding, Ok(true));
        assert_eq!(
            strict_process_uses(own, &roots, &targets, &[], &mut || Ok(())),
            Ok(false)
        );
        assert_eq!(
            strict_process_uses(own, &roots, &targets, &[], &mut || Err(libc::ETIMEDOUT)),
            Err(ProbeFailure::native("budget", libc::ETIMEDOUT))
        );
        writeln!(
            std::io::stdout(),
            "960 native descriptor: held=true released=false budget=ETIMEDOUT"
        )
        .unwrap();
    }

    #[test]
    fn strict_native_mapping_is_held_after_descriptor_closes() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        let path = target.join("debug/deps/mapped.rlib");
        std::fs::write(&path, vec![1u8; 16384]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: read-only private mapping of our disposable regular file.
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        drop(file);
        let uses = strict_process_uses(
            std::process::id() as i32,
            &Prefixes::new(&root),
            &Prefixes::new(&target),
            &[],
            &mut || Ok(()),
        );
        // SAFETY: exactly the mapping made above, before asserting the result.
        assert_eq!(unsafe { libc::munmap(mapping, 16384) }, 0);
        assert_eq!(uses, Ok(true));
        writeln!(
            std::io::stdout(),
            "960 native closed-descriptor mapping: held=true"
        )
        .unwrap();
    }
}
