//! The macOS binding of the shared holder-inventory reader: the libproc
//! [`Inventory`] over the portable decision logic in [`crate::holders`]
//! (#1127). Everything above the reads — the per-read errno verdicts, the
//! `trusted_platform_process` exemption, the region walk and the uid
//! matching — lives in [`crate::holders`] and is unit-tested on every
//! platform through a fake `Inventory`; this module only names the kernel
//! reads.

use crate::libproc_macos::{
    credentials, executable, fd_vnode, is_platform_binary, is_vnode, list_fds, process_arguments,
    region_at, working_directory,
};
use nix::libc;
use std::path::PathBuf;

pub use crate::holders::{
    Credentials, Descriptor, HolderTarget, Identity, Inventory, Pace, ProcessOutcome, Read, Region,
    ScanStop, Through, UnprovenRead, VnodeRef, exited, next_region_address, scan_process,
    trusted_platform_process,
};

/// The libproc reader.
pub struct Libproc;

impl Inventory for Libproc {
    fn credentials(&self, pid: libc::pid_t) -> Result<Credentials, i32> {
        credentials(pid)
    }

    fn working_directory(&self, pid: libc::pid_t) -> Result<VnodeRef, i32> {
        working_directory(pid)
    }

    fn executable(&self, pid: libc::pid_t) -> Result<Option<PathBuf>, i32> {
        executable(pid)
    }

    fn list_fds(&self, pid: libc::pid_t) -> Result<Vec<Descriptor>, i32> {
        list_fds(pid).map(|fds| {
            fds.iter()
                .map(|fd| Descriptor {
                    fd: fd.proc_fd,
                    vnode: is_vnode(fd),
                })
                .collect()
        })
    }

    fn fd_vnode(&self, pid: libc::pid_t, fd: i32) -> Result<Option<VnodeRef>, i32> {
        fd_vnode(pid, fd)
    }

    fn region_at(&self, pid: libc::pid_t, address: u64) -> Result<Option<Region>, i32> {
        region_at(pid, address)
    }

    fn platform_binary(&self, pid: libc::pid_t) -> Result<bool, i32> {
        is_platform_binary(pid)
    }

    fn arguments(&self, pid: libc::pid_t) -> Result<Vec<u8>, i32> {
        process_arguments(pid, usize::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binding answers for this very process: the reads the portable
    /// decision logic depends on name their result for a process the kernel
    /// holds nothing back for. Also the macOS package's own test on the
    /// changed path (a changed_package_zero_tests refusal otherwise).
    #[test]
    fn the_libproc_binding_reads_the_current_process() {
        let pid = std::process::id() as libc::pid_t;
        let reader = Libproc;

        let own = reader.credentials(pid).expect("own credentials");
        // SAFETY: `geteuid` and `getuid` take no arguments and cannot fail.
        let (euid, ruid) = unsafe { (libc::geteuid(), libc::getuid()) };
        assert_eq!(own.uid, euid);
        assert_eq!(own.ruid, ruid);
        assert!(!own.zombie);

        let executable = reader.executable(pid).expect("own executable");
        assert!(
            executable.is_some_and(|path| path.is_absolute()),
            "a live process names its executable"
        );

        let cwd = reader
            .working_directory(pid)
            .expect("own working directory");
        assert!(!cwd.path.as_os_str().is_empty());

        let fds = reader.list_fds(pid).expect("own descriptors");
        for descriptor in &fds {
            assert!(descriptor.fd >= 0);
            if descriptor.vnode {
                reader.fd_vnode(pid, descriptor.fd).expect("own fd vnode");
            }
        }

        assert!(
            reader
                .region_at(pid, 0)
                .expect("own first region")
                .is_some(),
            "a live process maps at least one region"
        );
        // The test binary is ad-hoc signed, never an Apple platform binary.
        assert!(!reader.platform_binary(pid).expect("own code signature"));
        assert!(!reader.arguments(pid).expect("own arguments").is_empty());
    }
}
