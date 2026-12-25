use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use cap_std::fs::Dir;
use nix::unistd::{UnlinkatFlags, unlinkat};
use rustix::fs::{AtFlags, Dir as DirStream, FileType, statat};

use super::{CARGO_OUTPUT, FileLock, KEPT, MAX_GIT_SCAN, MAX_SCAN_ENTRIES};
use crate::target_directory as directory;

pub(super) use directory::open_target as open;
pub(super) type Root = File;

pub(super) fn admit(
    path: &Path,
    root: &Root,
    profiles: &[&str],
) -> io::Result<Option<Vec<FileLock>>> {
    let Some(admission) = directory::admission(path, root)? else {
        return Ok(None);
    };
    let mut locks = vec![admission];
    for profile in profiles {
        if let Some(profile) = directory::child(root, profile.as_ref())? {
            let Some(lock) = directory::lock(&profile, ".cargo-lock", false)? else {
                return Ok(None);
            };
            locks.extend(lock);
        }
    }
    Ok(Some(locks))
}

#[cfg(target_os = "linux")]
pub(super) fn process_held(root: &Root) -> bool {
    use std::os::fd::AsRawFd;
    super::held_by_process(Path::new(&format!("/proc/self/fd/{}", root.as_raw_fd())))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn process_held(_: &Root) -> bool {
    false
}

pub(super) fn measure(root: &Root) -> io::Result<Option<u64>> {
    scan(root, MAX_SCAN_ENTRIES, false)
}

fn scan(root: &File, mut remaining: u64, stop_at_git: bool) -> io::Result<Option<u64>> {
    let mut bytes = 0u64;
    let mut stack = vec![DirStream::read_from(root)?];
    while let Some(dir) = stack.last_mut() {
        let Some(entry) = dir.next() else {
            stack.pop();
            continue;
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if stop_at_git => return Err(error.into()),
            Err(_) => continue,
        };
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if remaining == 0 || (stop_at_git && name.to_bytes() == b".git") {
            return Ok(None);
        }
        remaining -= 1;
        match account_entry(dir.fd()?, name, &mut bytes) {
            Ok(Some(child)) => stack.push(child),
            Err(error) if stop_at_git => return Err(error),
            _ => {}
        }
    }
    Ok(Some(bytes))
}

fn account_entry(
    parent: BorrowedFd<'_>,
    name: &CStr,
    bytes: &mut u64,
) -> io::Result<Option<DirStream>> {
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        let child = directory::open_directory_at(parent, OsStr::from_bytes(name.to_bytes()))?;
        return Ok(Some(DirStream::new(child)?));
    }
    *bytes = bytes.saturating_add(stat.st_size as u64);
    Ok(None)
}

pub(super) fn clear_directory(child: &File, keep_cargo_lock: bool) -> io::Result<()> {
    let dir = Dir::from_std_file(child.try_clone()?);
    for entry in dir.entries()? {
        let entry = entry?;
        if keep_cargo_lock && entry.file_name() == ".cargo-lock" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            dir.remove_dir_all(entry.file_name())?;
        } else {
            entry.remove_file()?;
        }
    }
    Ok(())
}

pub(super) fn remove_directory(parent: &File, name: &OsStr, child: File) -> io::Result<()> {
    clear_directory(&child, false)?;
    unlinkat(parent, name, UnlinkatFlags::RemoveDir)?;
    Ok(())
}

pub(super) fn contains_git(child: &File) -> bool {
    !matches!(scan(child, MAX_GIT_SCAN, true), Ok(Some(_)))
}

pub(super) fn remove_contents(root: &Root) -> io::Result<usize> {
    let mut retained = 0;
    for name in directory::names(root)? {
        let name = name?;
        if KEPT.iter().any(|kept| name == *kept) {
            continue;
        }
        if !CARGO_OUTPUT.iter().any(|known| name == *known) {
            retained += 1;
            continue;
        }
        let Some(stat) = directory::stat(root, &name)? else {
            continue;
        };
        if directory::file_type(&stat) == nix::sys::stat::SFlag::S_IFDIR {
            let Ok(Some(child)) = directory::child(root, &name) else {
                retained += 1;
                continue;
            };
            if contains_git(&child) {
                retained += 1;
                continue;
            }
            remove_directory(root, &name, child)?;
        } else {
            unlinkat(root, name.as_os_str(), UnlinkatFlags::NoRemoveDir)?;
        }
    }
    Ok(retained)
}

pub(super) fn remove_build_dirs(root: &Root) -> io::Result<()> {
    for name in directory::names(root)? {
        let name = name?;
        if name != ".rsi-tmp"
            && let Some(child) = directory::child(root, &name)?
        {
            remove_directory(root, &name, child)?;
        }
    }
    Ok(())
}

pub(super) fn reclaim_probe_incremental_with(
    path: &Path,
    held: impl FnOnce(&Root) -> bool,
) -> io::Result<super::OutputReclaim> {
    use super::OutputReclaim;

    let Some(root) = open(path)? else {
        return Ok(OutputReclaim::Absent);
    };
    let mut profiles = Vec::new();
    let mut sessions = Vec::new();
    for profile in ["debug", "release"] {
        if let Some(profile) = directory::child(&root, profile.as_ref())? {
            if let Some(incremental) = directory::child(&profile, "incremental".as_ref())?
                && directory::names(&incremental)?
                    .next()
                    .transpose()?
                    .is_some()
            {
                sessions.push(incremental);
            }
            profiles.push(profile);
        }
    }
    if sessions.is_empty() {
        return Ok(OutputReclaim::Absent);
    }
    let Some(_admission) = directory::admission(path, &root)? else {
        return Ok(OutputReclaim::Busy);
    };
    let mut locks = Vec::new();
    for profile in profiles {
        let Some(lock) = directory::lock(&profile, ".cargo-lock", false)? else {
            return Ok(OutputReclaim::Busy);
        };
        locks.extend(lock);
    }
    if held(&root) {
        return Ok(OutputReclaim::Busy);
    }
    for incremental in &sessions {
        if !directory::beneath(&root, incremental, 2)? {
            return Ok(OutputReclaim::Busy);
        }
    }
    let mut bytes = Some(0u64);
    for incremental in sessions {
        bytes = bytes
            .zip(measure(&incremental)?)
            .map(|(a, b)| a.saturating_add(b));
        clear_directory(&incremental, false)?;
    }
    Ok(OutputReclaim::Reclaimed { bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_keeps_git_files_under_utf8_names_and_unlinks_profile_symlinks() {
        keeps_git_file_and_unlinks_profile_symlink(std::ffi::OsStr::new("repo-ok"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cap_keeps_git_files_under_non_utf8_names_and_unlinks_profile_symlinks() {
        use std::os::unix::ffi::OsStrExt;

        keeps_git_file_and_unlinks_profile_symlink(std::ffi::OsStr::from_bytes(b"repo-\xff"));
    }

    fn keeps_git_file_and_unlinks_profile_symlink(name: &std::ffi::OsStr) {
        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("target");
        let checkout = target.join("doc").join(name);
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), b"gitdir: elsewhere").unwrap();
        let external = fixture.path().join("external");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(external.join("item"), b"keep").unwrap();
        std::os::unix::fs::symlink(&external, target.join("debug")).unwrap();

        let root = crate::target_directory::open_root(&target).unwrap();
        assert_eq!(remove_contents(&root).unwrap(), 1);
        assert_eq!(
            std::fs::read(checkout.join(".git")).unwrap(),
            b"gitdir: elsewhere"
        );
        assert_eq!(std::fs::read(external.join("item")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    }
}
