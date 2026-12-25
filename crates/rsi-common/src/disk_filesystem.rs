//! Filesystem identity and available capacity at the path receiving data.

use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSample {
    /// Capacity pool key, not the device identity used for hard links.
    pub filesystem_id: u64,
    pub free_bytes: u64,
}

/// Resolve an uncreated target through its nearest existing ancestor. Only
/// NotFound permits climbing: permission and I/O failures remain unknown.
pub fn sample(path: &Path) -> io::Result<DiskSample> {
    sample_path(path, false)
}

pub fn sample_existing_directory(path: &Path) -> io::Result<DiskSample> {
    sample_path(path, true)
}

/// #9130: the path whose filesystem receives `path`, the nearest existing ancestor, resolved the way `sample` does.
pub fn receiving_path(path: &Path) -> io::Result<&Path> {
    resolve_existing(path, false)
}

fn resolve_existing(path: &Path, require_directory: bool) -> io::Result<&Path> {
    // #9470: a relative climb would resolve against the process working directory.
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "disk path must be absolute",
        ));
    }
    let mut existing = path;
    loop {
        match std::fs::metadata(existing) {
            Ok(metadata) if require_directory && !metadata.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "expected a filesystem directory",
                ));
            }
            Ok(_) => return Ok(existing),
            Err(error) if !require_directory && error.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn sample_path(path: &Path, require_directory: bool) -> io::Result<DiskSample> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        probe_with_identity(path, require_directory, |path| {
            let device = std::fs::metadata(path)?.dev();
            #[cfg(target_os = "linux")]
            let uuid = btrfs_uuid(path)?;
            #[cfg(not(target_os = "linux"))]
            let uuid = None;
            Ok((device, uuid))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = require_directory;
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk path must be absolute",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem disk admission is unsupported on this platform",
        ))
    }
}

#[cfg(unix)]
fn probe_with_identity(
    path: &Path,
    require_directory: bool,
    identity: impl Fn(&Path) -> io::Result<(u64, Option<[u8; 16]>)>,
) -> io::Result<DiskSample> {
    let existing = resolve_existing(path, require_directory)?;
    let before = identity(existing)?;
    let stats = rustix::fs::statvfs(existing)?;
    if before != identity(existing)? {
        return Err(io::Error::other("filesystem changed during disk probe"));
    }
    Ok(DiskSample {
        filesystem_id: capacity_id(before.0, before.1),
        free_bytes: (stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64),
    })
}

#[cfg(unix)]
fn capacity_id(device: u64, btrfs_uuid: Option<[u8; 16]>) -> u64 {
    let Some(uuid) = btrfs_uuid else {
        return device;
    };
    use sha2::{Digest, Sha256};
    // Keep the existing u64 journal/wire key, stable across daemon restarts.
    // Domain separation avoids treating a UUID as a raw device number; keep
    // the result SQLite-signed-integer safe and distinct from the MAX sentinel.
    let mut hash = Sha256::new();
    hash.update(b"rsi.capacity.btrfs.v1\0");
    hash.update(uuid);
    let digest = hash.finalize();
    (u64::from_le_bytes(digest[..8].try_into().unwrap()) & (u64::MAX >> 2)) | (1 << 62)
}

/// Linux UAPI: include/uapi/linux/btrfs.h, BTRFS_IOC_FS_INFO.
/// The zeroed tail includes input flags: request only the original filesystem UUID.
#[cfg(target_os = "linux")]
#[repr(C)]
struct BtrfsFsInfo {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    tail: [u8; 992],
}

#[cfg(target_os = "linux")]
fn btrfs_uuid(path: &Path) -> io::Result<Option<[u8; 16]>> {
    use rustix::fs::{Mode, OFlags, fstatfs, open, statfs};
    use rustix::ioctl::{Updater, opcode};

    const BTRFS_SUPER_MAGIC: u32 = 0x9123_683e;
    if statfs(path)?.f_type as u32 != BTRFS_SUPER_MAGIC {
        return Ok(None);
    }
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    if fstatfs(&fd)?.f_type as u32 != BTRFS_SUPER_MAGIC {
        return Err(io::Error::other("filesystem changed during btrfs probe"));
    }
    let mut info = BtrfsFsInfo {
        max_id: 0,
        num_devices: 0,
        fsid: [0; 16],
        tail: [0; 992],
    };
    const FS_INFO: rustix::ioctl::Opcode = opcode::read::<BtrfsFsInfo>(0x94, 31);
    // SAFETY: FS_INFO is the Linux read-only BTRFS_IOC_FS_INFO request. The
    // repr(C), 1024-byte buffer matches its UAPI layout, is fully initialized
    // (including flags/reserved bytes), and stays borrowed through the call.
    unsafe {
        rustix::ioctl::ioctl(&fd, Updater::<FS_INFO, _>::new(&mut info))?;
    }
    if info.fsid == [0; 16] {
        return Err(io::Error::other("btrfs capacity UUID is unavailable"));
    }
    // Errors on known btrfs stay unknown; falling back to a subvolume's
    // st_dev here would silently split reservations for one capacity pool.
    Ok(Some(info.fsid))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn a_missing_build_volume_is_not_sampled_as_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert_eq!(
            super::sample(&missing).unwrap().filesystem_id,
            super::sample(dir.path()).unwrap().filesystem_id
        );
        assert_eq!(
            super::sample_existing_directory(&missing)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn sibling_btrfs_subvolumes_share_capacity_identity() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        let identity = |path: &std::path::Path| {
            let device = if path == left { 101 } else { 202 };
            Ok((device, Some([7; 16])))
        };
        let first = super::probe_with_identity(&left, false, identity).unwrap();
        let second = super::probe_with_identity(&right, false, identity).unwrap();
        assert_eq!(first.filesystem_id, second.filesystem_id);
        assert!(first.free_bytes > 0);
        assert!(second.free_bytes > 0);
    }

    #[cfg(unix)]
    #[test]
    fn capacity_identity_preserves_devices_and_distinguishes_btrfs_pools() {
        assert_eq!(super::capacity_id(101, None), 101);
        assert_eq!(super::capacity_id(202, None), 202);
        let first = super::capacity_id(101, Some([7; 16]));
        let other = super::capacity_id(101, Some([8; 16]));
        assert_ne!(first, other);
        assert!(i64::try_from(first).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn identity_failure_or_mount_change_leaves_capacity_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let failure = super::probe_with_identity(dir.path(), false, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(
            failure.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let calls = std::cell::Cell::new(0);
        let changed = super::probe_with_identity(dir.path(), false, |_| {
            calls.set(calls.get() + 1);
            Ok((101, Some([calls.get(); 16])))
        });
        assert_eq!(
            changed.unwrap_err().to_string(),
            "filesystem changed during disk probe"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn btrfs_fs_info_matches_linux_uapi_layout() {
        assert_eq!(std::mem::size_of::<super::BtrfsFsInfo>(), 1024);
        assert_eq!(std::mem::offset_of!(super::BtrfsFsInfo, fsid), 16);
        assert_eq!(std::mem::offset_of!(super::BtrfsFsInfo, tail), 32);
    }

    #[cfg(unix)]
    #[test]
    fn an_uncreated_target_uses_its_receiving_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let existing = super::sample(dir.path()).unwrap();
        let future = super::sample(&dir.path().join("new/target")).unwrap();
        assert_eq!(future.filesystem_id, existing.filesystem_id);
        assert!(future.free_bytes > 0);
        assert!(super::sample(std::path::Path::new("relative/target")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_receiving_path_is_invalid_input_9470() {
        let error = super::receiving_path(std::path::Path::new("relative/receiving")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
