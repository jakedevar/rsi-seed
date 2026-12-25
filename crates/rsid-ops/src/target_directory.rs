use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstatat};
use rustix::fs::Dir;

use crate::release_target::FileLock;

pub fn open_root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(path)
}

pub fn open_target(path: &Path) -> io::Result<Option<File>> {
    match open_root(path) {
        Ok(file) => Ok(Some(file)),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(nix::libc::ENOENT | nix::libc::ENOTDIR | nix::libc::ELOOP)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub fn open_directory_at(parent: BorrowedFd<'_>, name: &OsStr) -> nix::Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    openat(parent, name, flags, Mode::empty())
}

pub fn child(parent: &File, name: &OsStr) -> io::Result<Option<File>> {
    match open_directory_at(parent.as_fd(), name) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn names(dir: &File) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
    Ok(Dir::read_from(dir)?.filter_map(|entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error.into())),
        };
        let name = entry.file_name().to_bytes();
        (!matches!(name, b"." | b"..")).then(|| Ok(OsStr::from_bytes(name).to_owned()))
    }))
}

pub fn stat(dir: &File, name: &OsStr) -> io::Result<Option<FileStat>> {
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn file_type(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

pub fn identity(stat: &FileStat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

pub fn mtime(stat: &FileStat) -> i128 {
    i128::from(stat.st_mtime) * 1_000_000_000 + i128::from(stat.st_mtime_nsec)
}

fn same_directory(dir: &File, record: &Metadata) -> io::Result<bool> {
    let held = dir.metadata()?;
    Ok(record.is_dir() && (record.dev(), record.ino()) == (held.dev(), held.ino()))
}

pub fn admission(path: &Path, root: &File) -> io::Result<Option<FileLock>> {
    let Some(Some(held)) = lock(root, crate::release_target::ADMISSION_LOCK, true)? else {
        return Ok(None);
    };
    let record = match std::fs::symlink_metadata(path) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(same_directory(root, &record)?.then_some(held))
}

pub fn beneath(root: &File, dir: &File, levels: usize) -> io::Result<bool> {
    let root = root.metadata()?;
    let mut ancestor = dir.try_clone()?;
    for _ in 0..levels {
        ancestor = open_directory_at(ancestor.as_fd(), OsStr::new(".."))?.into();
    }
    same_directory(&ancestor, &root)
}

pub fn lock(dir: &File, name: &str, create: bool) -> io::Result<Option<Option<FileLock>>> {
    let mut flags = OFlag::O_RDWR | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    if create {
        flags |= OFlag::O_CREAT;
    }
    let file = match openat(dir, name, flags, Mode::from_bits_truncate(0o666)) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) if !create => return Ok(Some(None)),
        Err(Errno::ELOOP | Errno::EISDIR) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let held = file.metadata()?;
    if !held.is_file() || !crate::shared_target_prune::try_lock_exclusive(&file)? {
        return Ok(None);
    }
    let lock = FileLock::new(file);
    let named = stat(dir, name.as_ref())?;
    Ok(named
        .filter(|entry| identity(entry) == (held.dev(), held.ino()))
        .map(|_| Some(lock)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_requires_the_named_target_and_holds_its_lock() {
        let fixture = crate::test_support::disk_backed_tempdir("trim-admission");
        let target = fixture.path().join("target");
        let other = fixture.path().join("other");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&other).unwrap();
        let root = open_target(&target).unwrap().unwrap();
        assert!(admission(&other, &root).unwrap().is_none());
        let held = admission(&target, &root).unwrap().unwrap();
        let record = held.metadata().unwrap();
        let named = stat(&root, crate::release_target::ADMISSION_LOCK.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(identity(&named), (record.dev(), record.ino()));
        assert!(admission(&target, &root).unwrap().is_none());
        drop(held);
        assert!(admission(&target, &root).unwrap().is_some());
    }
}
