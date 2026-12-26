//! macOS process scan for the reclaim idle check (#89, hub #3055): the
//! shared `rsid-core` holder inventory (hub #6212) walks every process, the
//! same reader the reaper's quarantine proof uses.
//!
//! A process of this uid uses the sandbox when its cwd or executable lies
//! beneath the sandbox root, or when its `CARGO_TARGET_DIR` (resolved against
//! its cwd), one of its open vnode descriptors, or one of its memory mappings
//! lies beneath the target. Another owner's process, and one that exits or
//! turns zombie during the scan, is unrelated. A process of this uid whose
//! inventory cannot be read fails the candidate closed, as on Linux: the one
//! exemption is the platform-binary one the shared reader applies to Apple's
//! own daemons, and a withheld read (`EPERM`) is no longer skipped as it was
//! before the shared reader (hub #6212), it is unproven.

use super::{
    PROCESS_SCAN_RETRY_DELAY, ProcessProbe, ProcessProbeFailure, SandboxReclaimCheck, SkipReason,
    check, current_pass_state, normalize_lexically, settle_process_probe, unreadable_process,
};
use crate::holders_macos as shared;
use crate::libproc_macos::{Prefixes, list_pids};
use nix::libc;
use std::cell::Cell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(super) fn ensure_no_target_process(
    root: &Path,
    target: &Path,
) -> Result<(), (SkipReason, SandboxReclaimCheck)> {
    let by_reason = |reason: SkipReason| (reason, check(reason.as_str()));
    #[cfg(any(test, feature = "test-seam"))]
    let fixture = super::proc_root_override()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    #[cfg(any(test, feature = "test-seam"))]
    let pids = if let Some(dir) = fixture {
        std::fs::read_dir(dir)
            .map_err(|_| unreadable_process(0))?
            .map(|entry| {
                entry
                    .map_err(|_| unreadable_process(0))?
                    .file_name()
                    .to_string_lossy()
                    .parse::<libc::pid_t>()
                    .map_err(|_| unreadable_process(0))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        list_pids().ok_or_else(|| unreadable_process(0))?
    };
    #[cfg(not(any(test, feature = "test-seam")))]
    let pids = list_pids().ok_or_else(|| unreadable_process(0))?;
    let uid = nix::unistd::getuid().as_raw();
    let own = std::process::id();
    let roots = Prefixes::new(root);
    let targets = Prefixes::new(target);
    for pid in pids {
        current_pass_state().checkpoint(0).map_err(by_reason)?;
        // The reclaimer itself owns pinned target descriptors; pid 0 is the kernel.
        if pid <= 0 || pid as u32 == own {
            continue;
        }
        let probed = settle_process_probe(
            || probe_process(pid, uid, &roots, &targets),
            || {
                std::thread::sleep(PROCESS_SCAN_RETRY_DELAY);
                current_pass_state().checkpoint(0)
            },
        );
        match probed {
            Ok(ProcessProbe::Unrelated) => {}
            Ok(ProcessProbe::InUse) => {
                return Err((
                    SkipReason::ActiveOwner,
                    SandboxReclaimCheck::with_subject("process_uses_sandbox", pid.to_string()),
                ));
            }
            Err(ProcessProbeFailure::Unreadable) => return Err(unreadable_process(pid as u32)),
            Err(ProcessProbeFailure::Budget(reason)) => return Err(by_reason(reason)),
        }
    }
    Ok(())
}

fn probe_process(
    pid: libc::pid_t,
    uid: u32,
    roots: &Prefixes,
    targets: &Prefixes,
) -> Result<ProcessProbe, ProcessProbeFailure> {
    let target = Target {
        roots,
        targets,
        unresolved_environment: Cell::new(false),
    };
    let outcome = match shared::scan_process(&shared::Libproc, pid, uid, &target, &mut |_| {
        // The reclaim pass budget bounds the walk; the deadline checkpoint is
        // taken before every descriptor read and every region query.
        current_pass_state()
            .checkpoint(0)
            .map_err(ProcessProbeFailure::Budget)
    }) {
        Ok(outcome) => outcome,
        Err(shared::ScanStop::Fatal(error)) => return Err(error),
        Err(shared::ScanStop::Outcome(outcome)) => outcome,
    };
    // A relative `CARGO_TARGET_DIR` whose cwd the kernel withheld cannot be
    // resolved: the scan fails the process closed rather than pass it as
    // unrelated.
    if target.unresolved_environment.get() {
        return Err(ProcessProbeFailure::Unreadable);
    }
    Ok(match outcome {
        shared::ProcessOutcome::Unrelated | shared::ProcessOutcome::Clear => {
            ProcessProbe::Unrelated
        }
        shared::ProcessOutcome::Held(_) => ProcessProbe::InUse,
        shared::ProcessOutcome::Unproven(_) => return Err(ProcessProbeFailure::Unreadable),
    })
}

/// The two trees the reclaim check cares about: the sandbox root (cwd and
/// executable) and the target (environment value, descriptors and mappings).
struct Target<'a> {
    roots: &'a Prefixes,
    targets: &'a Prefixes,
    /// Set when a relative `CARGO_TARGET_DIR` cannot be resolved because the
    /// cwd read was withheld.
    unresolved_environment: Cell<bool>,
}

impl shared::HolderTarget for Target<'_> {
    fn names_executable(&self, path: &Path) -> bool {
        self.roots.contains(path)
    }
    // The cwd of a live process is beneath the root; a descriptor or a
    // mapping names the target. Checking both trees for every read is
    // stricter than the old scan, which checked the target only for
    // descriptors: a reference into the sandbox root now holds it too.
    fn observes(&self, path: &Path, _identity: Option<shared::Identity>) -> bool {
        self.roots.contains(path) || self.targets.contains(path)
    }
    fn wants_environment(&self) -> bool {
        true
    }
    // The value is compared and dropped; it is never logged or stored.
    fn names_environment_directory(&self, record: &[u8], cwd: Option<&Path>) -> bool {
        let Some(value) = parse_procargs_cargo_target_dir(record) else {
            return false;
        };
        let configured = Path::new(OsStr::from_bytes(&value));
        let configured = if configured.is_absolute() {
            configured.to_path_buf()
        } else {
            let Some(cwd) = cwd else {
                self.unresolved_environment.set(true);
                return false;
            };
            cwd.join(configured)
        };
        self.targets.contains(&normalize_lexically(&configured))
    }
}

/// The process's `CARGO_TARGET_DIR` value from `KERN_PROCARGS2` (argc, the
/// exec path, argv, then the environment, all NUL-separated).
fn parse_procargs_cargo_target_dir(buffer: &[u8]) -> Option<Vec<u8>> {
    let argc_bytes: [u8; 4] = buffer.get(..4)?.try_into().ok()?;
    let argc = usize::try_from(i32::from_ne_bytes(argc_bytes)).ok()?;
    let mut strings = buffer[4..]
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty());
    // The exec path, then argc arguments.
    for _ in 0..=argc {
        strings.next()?;
    }
    strings.find_map(|variable| {
        variable
            .strip_prefix(b"CARGO_TARGET_DIR=")
            .map(<[u8]>::to_vec)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_inventory_scans_only_registered_processes() {
        let _isolation = super::super::reclaim_test_isolation_for_test();
        let fixture = super::super::install_proc_root_for_test();
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&target)
            .spawn()
            .unwrap();
        assert!(ensure_no_target_process(&root, &target).is_ok());
        fixture.add_process(child.id(), "fixture", &target);
        let verdict = ensure_no_target_process(&root, &target);
        child.kill().ok();
        child.wait().ok();
        assert_eq!(verdict.unwrap_err().0, SkipReason::ActiveOwner);
    }

    #[test]
    fn procargs_parser_reads_only_the_environment() {
        let mut buffer = 2i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/bin/cargo\0\0\0cargo\0CARGO_TARGET_DIR=/argv\0");
        buffer.extend_from_slice(b"HOME=/h\0CARGO_TARGET_DIR=/env/target\0");
        assert_eq!(
            parse_procargs_cargo_target_dir(&buffer),
            Some(b"/env/target".to_vec())
        );
    }

    #[test]
    fn macos_scan_sees_an_open_descriptor_and_a_child_cwd_beneath_the_target() {
        // #1658: serialize real macOS process scans against tests that install proc_root_override.
        let _isolation = super::super::reclaim_test_isolation_for_test();
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();

        // A child process sitting in the target holds it by cwd.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&target)
            .spawn()
            .unwrap();
        let verdict = ensure_no_target_process(&root, &target);
        child.kill().ok();
        child.wait().ok();
        let (reason, _) = verdict.expect_err("a child in the target uses the sandbox");
        assert_eq!(reason, SkipReason::ActiveOwner);

        // With no process inside, the scan admits the target.
        ensure_no_target_process(&root, &target).unwrap();
    }

    #[test]
    fn macos_scan_sees_a_child_holding_a_target_file_with_its_cwd_outside() {
        let _isolation = super::super::reclaim_test_isolation_for_test();
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        let held = target.join("held.rlib");
        std::fs::write(&held, b"x").unwrap();
        // The child's cwd and executable are outside the sandbox root.
        let elsewhere = tempfile::tempdir().unwrap();
        ensure_no_target_process(&root, &target).unwrap();

        // `exec` keeps the descriptor 3 open on the target file in `sleep`.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec /bin/sleep 30 3<\"$1\"", "sh"])
            .arg(&held)
            .current_dir(elsewhere.path())
            .spawn()
            .unwrap();
        // The shell opens the file just after spawn: poll until the scan sees it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let verdict = loop {
            let verdict = ensure_no_target_process(&root, &target);
            if verdict.is_err() || std::time::Instant::now() >= deadline {
                break verdict;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        child.kill().ok();
        child.wait().ok();
        let (reason, check) = verdict.expect_err("a child holding a target file uses the sandbox");
        assert_eq!(reason, SkipReason::ActiveOwner);
        assert_eq!(
            check.token(),
            format!("process_uses_sandbox:{}", child.id())
        );

        // Once it is gone the scan admits the target again.
        ensure_no_target_process(&root, &target).unwrap();
    }
}
