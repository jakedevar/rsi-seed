use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, renameat};
use nix::sys::stat::{Mode, SFlag, fstatat};
use nix::unistd::{UnlinkatFlags, linkat, unlinkat};
use rsid_core::directory_stream::DirectoryStream;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, FileTimes, Permissions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const PASSES: usize = 3;

// #8898: (device, inode).
type Inode = (u64, u64);

fn directory_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW
}

// #8898: breaks every link from outside `target` (links within it stay); the tree is worker-writable, so no step follows a link.
pub fn privatize_target(target: &Path) -> io::Result<usize> {
    let root = match open(target, directory_flags(), Mode::empty()) {
        Ok(root) => root,
        Err(Errno::ENOENT) => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let replaced = settle(
        || shared_files(&root),
        |inode, paths| privatize(&root, inode, paths),
    )?;
    if replaced > 0 {
        tracing::info!(path = %target.display(), replaced, "gave shared target files private copies");
    }
    Ok(replaced)
}

// #8916: only a walk that saw no shared file proves the tree private, whatever the passes replaced.
fn settle(
    mut walk: impl FnMut() -> io::Result<Vec<(Inode, Vec<PathBuf>)>>,
    mut replace: impl FnMut(Inode, &[PathBuf]) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut replaced = 0;
    for _ in 0..PASSES {
        let shared = walk()?;
        if shared.is_empty() {
            return Ok(replaced);
        }
        for (inode, paths) in shared {
            replaced += replace(inode, &paths)?;
        }
    }
    if !walk()?.is_empty() {
        return Err(io::Error::other("files are still linked from outside it"));
    }
    Ok(replaced)
}

// #8898: a directory removed or swapped for a link under the walk is no longer part of the tree.
fn open_below(root: &OwnedFd, relative: &Path) -> io::Result<Option<OwnedFd>> {
    let mut directory = root.try_clone()?;
    for part in relative.components() {
        directory = match openat(
            directory.as_fd(),
            part.as_os_str(),
            directory_flags(),
            Mode::empty(),
        ) {
            Ok(next) => next,
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
    }
    Ok(Some(directory))
}

#[allow(clippy::unnecessary_cast)]
fn status(directory: &OwnedFd, name: &OsStr) -> io::Result<Option<(Inode, u64, SFlag)>> {
    match fstatat(directory.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some((
            (stat.st_dev as u64, stat.st_ino as u64),
            stat.st_nlink as u64,
            SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT,
        ))),
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// #8898: a link count above the paths found inside the tree means a path outside it holds the inode.
fn shared_files(root: &OwnedFd) -> io::Result<Vec<(Inode, Vec<PathBuf>)>> {
    let mut linked: BTreeMap<Inode, (u64, Vec<PathBuf>)> = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let Some(directory) = open_below(root, &relative)? else {
            continue;
        };
        for entry in DirectoryStream::from_fd(directory.try_clone()?)?.names() {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            match status(&directory, name)? {
                Some((_, _, kind)) if kind == SFlag::S_IFDIR => pending.push(relative.join(name)),
                Some((inode, links, kind)) if kind == SFlag::S_IFREG && links > 1 => {
                    let found = linked.entry(inode).or_insert((links, Vec::new()));
                    found.0 = found.0.max(links);
                    found.1.push(relative.join(name));
                }
                _ => {}
            }
        }
    }
    Ok(linked
        .into_iter()
        .filter(|(_, (links, paths))| *links > paths.len() as u64)
        .map(|(inode, (_, paths))| (inode, paths))
        .collect())
}

fn privatize(root: &OwnedFd, inode: Inode, paths: &[PathBuf]) -> io::Result<usize> {
    let mut private: Option<(OwnedFd, OsString)> = None;
    let mut replaced = 0;
    for path in paths {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            continue;
        };
        let Some(directory) = open_below(root, parent)? else {
            continue;
        };
        if !status(&directory, name)?.is_some_and(|(found, ..)| found == inode) {
            continue;
        }
        let staged = OsString::from(format!(".rsi-unshare-{}", Uuid::new_v4().simple()));
        let made = match &private {
            Some((from, original)) => linkat(
                from.as_fd(),
                original.as_os_str(),
                directory.as_fd(),
                staged.as_os_str(),
                AtFlags::empty(),
            )
            .map(|()| true)
            .map_err(io::Error::from),
            None => copy_beside(&directory, name, inode, &staged),
        };
        let placed = made.and_then(|made| {
            if made {
                renameat(
                    directory.as_fd(),
                    staged.as_os_str(),
                    directory.as_fd(),
                    name,
                )?;
            }
            Ok(made)
        });
        match placed {
            Ok(false) => continue,
            Ok(true) => replaced += 1,
            Err(error) => {
                let _ = unlinkat(
                    directory.as_fd(),
                    staged.as_os_str(),
                    UnlinkatFlags::NoRemoveDir,
                );
                return Err(error);
            }
        }
        if private.is_none() {
            private = Some((directory, name.to_os_string()));
        }
    }
    Ok(replaced)
}

// #8898: `false` when `name` is no longer the inode the walk saw; `io::copy` reflinks where the filesystem can.
fn copy_beside(
    directory: &OwnedFd,
    name: &OsStr,
    inode: Inode,
    staged: &OsStr,
) -> io::Result<bool> {
    let mut source = File::from(openat(
        directory.as_fd(),
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = source.metadata()?;
    if (metadata.dev(), metadata.ino()) != inode || !metadata.is_file() {
        return Ok(false);
    }
    let mut copy = File::from(openat(
        directory.as_fd(),
        staged,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?);
    io::copy(&mut source, &mut copy)?;
    copy.set_permissions(Permissions::from_mode(metadata.mode() & 0o777))?;
    copy.set_times(
        FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn a_target_linked_to_a_pool_ends_with_private_copies_and_keeps_its_own_links() {
        use super::*;
        use std::fs;
        let inode = |path: &Path| fs::symlink_metadata(path).unwrap().ino();
        let fixture = tempfile::tempdir().unwrap();
        let pool = fixture.path().join("pool");
        let target = fixture.path().join("target");
        let deps = target.join("debug/deps");
        fs::create_dir_all(&pool).unwrap();
        fs::create_dir_all(&deps).unwrap();

        let library = pool.join("libfoo.rlib");
        fs::write(&library, "pool library").unwrap();
        fs::set_permissions(&library, Permissions::from_mode(0o750)).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        File::open(&library)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        let seeded = deps.join("libfoo-abc123.rlib");
        let uplifted = target.join("debug/libfoo.rlib");
        fs::hard_link(&library, &seeded).unwrap();
        fs::hard_link(&library, &uplifted).unwrap();

        let own = deps.join("own");
        fs::write(&own, "built here").unwrap();
        fs::hard_link(&own, target.join("debug/own")).unwrap();
        let own_inode = inode(&own);

        let outside = fixture.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::hard_link(&library, outside.join("kept")).unwrap();
        std::os::unix::fs::symlink(&outside, target.join("debug/link")).unwrap();
        std::os::unix::fs::symlink(&library, target.join("debug/file-link")).unwrap();

        assert_eq!(privatize_target(&target).unwrap(), 2);

        for path in [&seeded, &uplifted] {
            let metadata = fs::symlink_metadata(path).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "pool library");
            assert_ne!(metadata.ino(), inode(&library));
            assert_eq!(metadata.mode() & 0o777, 0o750);
            assert_eq!(metadata.modified().unwrap(), old);
        }
        assert_eq!(inode(&seeded), inode(&uplifted));
        assert_eq!(inode(&own), own_inode);
        assert_eq!(inode(&target.join("debug/own")), own_inode);
        assert_eq!(inode(&outside.join("kept")), inode(&library));
        fs::write(&seeded, "rewritten by the worker").unwrap();
        assert_eq!(fs::read_to_string(&library).unwrap(), "pool library");
        assert_eq!(fs::read_dir(&deps).unwrap().count(), 2);
        assert_eq!(privatize_target(&target).unwrap(), 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn an_absent_target_has_nothing_to_replace_and_a_linked_one_is_refused() {
        use super::*;
        let fixture = tempfile::tempdir().unwrap();
        assert_eq!(privatize_target(&fixture.path().join("absent")).unwrap(), 0);
        std::os::unix::fs::symlink(fixture.path(), fixture.path().join("linked")).unwrap();
        privatize_target(&fixture.path().join("linked")).unwrap_err();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn shared_files_that_no_pass_could_replace_are_refused_8916() {
        use super::*;
        let shared = || vec![((1, 2), vec![PathBuf::from("libfoo.rlib")])];

        let mut walks = 0;
        let error = settle(
            || {
                walks += 1;
                Ok(shared())
            },
            |_, _| Ok(0),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "files are still linked from outside it");
        assert_eq!(walks, PASSES + 1);

        let mut walks = 0;
        let replaced = settle(
            || {
                walks += 1;
                Ok(if walks == 1 { shared() } else { Vec::new() })
            },
            |_, _| Ok(1),
        )
        .unwrap();
        assert_eq!((replaced, walks), (1, 2));
    }
}
