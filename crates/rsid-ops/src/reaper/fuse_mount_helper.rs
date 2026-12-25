//! The one exemption for an unreadable same-uid task that is not an
//! authenticated platform process (#4551): a setuid-root FUSE mount helper
//! whose mounts prove it holds nothing at or under any root.
//!
//! `fusermount3` (and `fusermount`) is setuid root. Started by our uid (the
//! desktop document portal keeps one for `/run/user/UID/doc` on every host
//! with a portal session), it keeps our real uid while the kernel refuses us
//! its cwd, root, descriptors, maps and mount-namespace link. One such helper
//! outside the exact portal identity (its cgroup was a browser's scope) made
//! every holder inventory incomplete, so no quarantined root was released.
//!
//! Our uid cannot trace or signal-steer a setuid helper's fixed code into the
//! tree, so the only effect it can have on a root is a mount. The exemption is
//! granted only when all of these hold; any other unreadable task still fails
//! closed:
//!
//! - every refused inventory read was a permission denial (checked by the caller);
//! - it leads its thread group and its credentials are exactly real = the
//!   daemon's uid, effective = saved = filesystem = 0;
//! - `comm` is `fusermount3` or `fusermount`, `argv[0]` names the same program,
//!   and the last argument (the mountpoint) is an absolute, normalized path at
//!   or under no root;
//! - its own mountinfo was read and names no root (checked by the caller), and
//!   every mount id in it is a mount of the daemon's namespace: mount ids are
//!   unique among live mounts, so the helper shares the daemon's namespace;
//! - no mount point or mount root in the daemon's mountinfo lies at or under a root.
//!
//! The exempted pid and start time are recorded in the holder proof and in
//! its trusted-platform digest.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Instant as StdInstant;

use super::{
    ProcTaskCredentials, QUARANTINE_PLATFORM_CMDLINE_MAX_BYTES, QuarantineHolderScanLimits,
    QuarantineHolderTarget, decode_proc_mount_path, read_bounded_proc_file,
};

const FUSE_MOUNT_HELPER_PROGRAMS: [&[u8]; 2] = [b"fusermount3", b"fusermount"];
const FUSE_MOUNT_HELPER_PRIVILEGED_UID: u32 = 0;
const COMM_MAX_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FuseMountHelperVerdict {
    /// Not named as a FUSE mount helper: the ordinary fail-closed rule applies.
    NotAHelper,
    /// Named as one, but a condition failed; the reason joins the refusal.
    Refused(&'static str),
    Exempt,
}

/// Decide whether a permission-denied, same-uid task is an exempt FUSE mount
/// helper. `task_mountinfo` is the task's own mountinfo, already proved to
/// name no root.
#[allow(clippy::too_many_arguments)]
pub(super) fn prove_unreadable_fuse_mount_helper(
    proc_root: &Path,
    task_root: &Path,
    tgid: i32,
    pid: i32,
    credentials: ProcTaskCredentials,
    self_uid: u32,
    task_mountinfo: &[u8],
    tree: &dyn QuarantineHolderTarget,
    limits: QuarantineHolderScanLimits,
    deadline: StdInstant,
) -> crate::error::Result<FuseMountHelperVerdict> {
    use FuseMountHelperVerdict::{Exempt, NotAHelper, Refused};
    let comm = match read_bounded_proc_file(&task_root.join("comm"), COMM_MAX_BYTES) {
        Ok(Some(comm)) => comm,
        _ => return Ok(NotAHelper),
    };
    let comm = comm.strip_suffix(b"\n").unwrap_or(&comm);
    if !FUSE_MOUNT_HELPER_PROGRAMS.contains(&comm) {
        return Ok(NotAHelper);
    }
    let privileged = FUSE_MOUNT_HELPER_PRIVILEGED_UID;
    if tgid != pid
        || self_uid == privileged
        || credentials
            != (ProcTaskCredentials {
                real: self_uid,
                effective: privileged,
                saved: privileged,
                filesystem: privileged,
            })
    {
        return Ok(Refused(
            "not a single setuid-root task started by the daemon's uid",
        ));
    }
    let Some(mountpoint) = mountpoint_argument(task_root, comm) else {
        return Ok(Refused(
            "argv does not name the helper and an absolute normalized mountpoint",
        ));
    };
    if tree.names_path(&mountpoint) {
        return Ok(Refused("its mountpoint argument is at or under a root"));
    }
    let Some(task_mounts) = mount_ids(task_mountinfo, limits, deadline, None)? else {
        return Ok(Refused("its mountinfo is malformed"));
    };
    let daemon_mountinfo = match read_bounded_proc_file(
        &proc_root.join("self/mountinfo"),
        limits.max_mountinfo_bytes,
    ) {
        Ok(Some(mountinfo)) => mountinfo,
        _ => return Ok(Refused("the daemon's mountinfo is unreadable")),
    };
    let mut names_root = false;
    let Some(daemon_mounts) = mount_ids(
        &daemon_mountinfo,
        limits,
        deadline,
        Some(&mut |root: &Path, mountpoint: &Path| {
            // Both calls run: a shared inventory records every path it is shown.
            names_root |= tree.names_path(root) | tree.names_path(mountpoint);
        }),
    )?
    else {
        return Ok(Refused("the daemon's mountinfo is malformed"));
    };
    if names_root {
        return Ok(Refused("a mount lies at or under a root"));
    }
    if task_mounts.is_empty() || !task_mounts.is_subset(&daemon_mounts) {
        return Ok(Refused("its mount namespace is not the daemon's"));
    }
    Ok(Exempt)
}

/// The last argument of a helper whose `argv[0]` names `program`, when it is an
/// absolute path made of normal components only.
fn mountpoint_argument(task_root: &Path, program: &[u8]) -> Option<PathBuf> {
    let cmdline = read_bounded_proc_file(
        &task_root.join("cmdline"),
        QUARANTINE_PLATFORM_CMDLINE_MAX_BYTES,
    )
    .ok()??;
    let mut arguments = cmdline.strip_suffix(b"\0")?.split(|byte| *byte == 0);
    let argv0 = arguments.next()?;
    if argv0.rsplit(|byte| *byte == b'/').next()? != program {
        return None;
    }
    let mountpoint = Path::new(OsStr::from_bytes(arguments.last()?));
    let mut components = mountpoint.components();
    (components.next() == Some(Component::RootDir)
        && components.all(|component| matches!(component, Component::Normal(_))))
    .then(|| mountpoint.to_path_buf())
}

/// The mount ids of a mountinfo, showing each record's root and mount point to
/// `paths`; `None` when a record is malformed.
fn mount_ids(
    mountinfo: &[u8],
    limits: QuarantineHolderScanLimits,
    deadline: StdInstant,
    mut paths: Option<&mut dyn FnMut(&Path, &Path)>,
) -> crate::error::Result<Option<HashSet<u64>>> {
    let mut ids = HashSet::new();
    let mut records = 0_usize;
    for line in mountinfo.split(|byte| *byte == b'\n') {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::QuarantineProofDeferred);
        }
        if line.is_empty() {
            continue;
        }
        records += 1;
        if records > limits.max_mountinfo_records {
            return Ok(None);
        }
        let mut fields = line.split(|byte| *byte == b' ');
        let id = fields
            .next()
            .and_then(|id| std::str::from_utf8(id).ok())
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|id| id.parse::<u64>().ok());
        let (Some(id), Some(root), Some(mountpoint)) = (id, fields.nth(2), fields.next()) else {
            return Ok(None);
        };
        if let Some(paths) = paths.as_mut() {
            let (Ok(root), Ok(mountpoint)) = (
                decode_proc_mount_path(root),
                decode_proc_mount_path(mountpoint),
            ) else {
                return Ok(None);
            };
            if !root.starts_with(b"/") || !mountpoint.starts_with(b"/") {
                return Ok(None);
            }
            paths(
                Path::new(OsStr::from_bytes(&root)),
                Path::new(OsStr::from_bytes(&mountpoint)),
            );
        }
        ids.insert(id);
    }
    Ok(Some(ids))
}

#[cfg(test)]
#[path = "fuse_mount_helper_tests.rs"]
mod tests;
