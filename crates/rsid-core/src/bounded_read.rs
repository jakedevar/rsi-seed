//! Bounded, non-blocking reads of worker-named files (hub #7380, #7394).
//!
//! A path the daemon reads because a worker-writable file names it (an
//! `[include]`, an alternates line, a hub's `packed-refs`, a symlinked `HEAD`)
//! can be `/dev/zero`, a FIFO, a directory or a sparse file of terabytes:
//! `std::fs::read` would stream the first until memory runs out, block on the
//! second forever and allocate the last. These readers open the file
//! non-blocking (unix), check the type with `fstat` on the open handle (so a
//! file swapped in after an `lstat` is caught too) and read through a
//! `cap + 1` limit (so a file that grows or misreports its size, as procfs
//! does, is caught as well). Anything other than a regular file within the
//! cap is an [`std::io::ErrorKind::InvalidData`] error; `NotFound` and the
//! other open errors pass through.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// [`read_regular_bounded`]'s refusal: not a regular file, or over the cap.
fn refuse(path: &Path, reason: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{}: {reason}", path.display()),
    )
}

fn open(path: &Path, cap: u64, follow: bool) -> std::io::Result<(std::fs::File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Opening a FIFO for reading blocks until a writer appears unless
        // O_NONBLOCK is set; it has no effect on a regular file. O_NOFOLLOW
        // makes a symlink in the last component fail the open (ELOOP).
        let mut flags = nix::libc::O_NONBLOCK;
        if !follow {
            flags |= nix::libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }
    #[cfg(not(unix))]
    if !follow && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(refuse(path, "is a symlink, not a regular file"));
    }
    let file = options.open(path).map_err(|error| {
        // ELOOP from O_NOFOLLOW: report it as the typed refusal.
        #[cfg(unix)]
        if !follow && error.raw_os_error() == Some(nix::libc::ELOOP) {
            return refuse(path, "is a symlink, not a regular file");
        }
        error
    })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(refuse(path, "is not a regular file"));
    }
    if metadata.len() > cap {
        return Err(refuse(path, &format!("is over the {cap}-byte cap")));
    }
    Ok((file, metadata.len()))
}

fn read(path: &Path, cap: u64, follow: bool) -> std::io::Result<Vec<u8>> {
    let (file, length) = open(path, cap, follow)?;
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap {
        return Err(refuse(path, &format!("is over the {cap}-byte cap")));
    }
    Ok(bytes)
}

/// Read the regular file at `path` (a symlink is followed to it), at most
/// `cap` bytes, without ever blocking on or streaming from anything else.
///
/// # Errors
/// `InvalidData` for a FIFO, device, directory or a file over `cap`; any open
/// or read error otherwise (`NotFound` for an absent file).
pub fn read_regular_bounded(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    read(path, cap, true)
}

/// [`read_regular_bounded`] that also refuses a symlink in the last component
/// (`InvalidData`), atomically with the open (O_NOFOLLOW on unix), so a FIFO or
/// symlink swapped in after an `lstat` is never opened through.
///
/// # Errors
/// As [`read_regular_bounded`], plus `InvalidData` for a symlink.
pub fn read_regular_bounded_nofollow(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    read(path, cap, false)
}

/// [`read_regular_bounded_nofollow`] as UTF-8 text; invalid UTF-8 is
/// `InvalidData`.
///
/// # Errors
/// As [`read_regular_bounded_nofollow`].
pub fn read_text_bounded_nofollow(path: &Path, cap: u64) -> std::io::Result<String> {
    String::from_utf8(read_regular_bounded_nofollow(path, cap)?)
        .map_err(|_| refuse(path, "is not UTF-8"))
}

/// # Errors
/// As [`read_regular_bounded_nofollow`].
pub fn visit_regular_bounded_nofollow(
    path: &Path,
    cap: u64,
    mut sink: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let (file, _) = open(path, cap, false)?;
    let mut file = file.take(cap.saturating_add(1));
    let mut chunk = [0; 65536];
    let mut total = 0_u64;
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            return Ok(());
        }
        total = total.saturating_add(count as u64);
        if total > cap {
            return Err(refuse(path, &format!("is over the {cap}-byte cap")));
        }
        sink(&chunk[..count]);
    }
}

/// # Errors
/// As [`read_text_bounded_nofollow`], and `InvalidData` for a redirected parent.
#[cfg(target_os = "linux")]
pub fn read_text_bounded_beneath(
    root: &Path,
    relative: &Path,
    cap: u64,
) -> std::io::Result<String> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let directory = |path: &Path, flags: i32| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH | nix::libc::O_DIRECTORY | flags)
            .open(path)
    };
    let through =
        |held: &std::fs::File| PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
    let plain = || refuse(relative, "is not a plain relative path");
    let mut held = directory(root, 0)?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(plain());
        };
        let next = through(&held).join(name);
        if parts.peek().is_none() {
            return read_text_bounded_nofollow(&next, cap);
        }
        held = directory(&next, nix::libc::O_NOFOLLOW).map_err(|error| {
            match error.raw_os_error() {
                Some(nix::libc::ELOOP | nix::libc::ENOTDIR) => {
                    refuse(&root.join(relative), "has a redirected parent directory")
                }
                _ => error,
            }
        })?;
    }
    Err(plain())
}

/// # Errors
/// As [`read_text_bounded_nofollow`].
#[cfg(not(target_os = "linux"))]
pub fn read_text_bounded_beneath(
    root: &Path,
    relative: &Path,
    cap: u64,
) -> std::io::Result<String> {
    read_text_bounded_nofollow(&root.join(relative), cap)
}

/// # Errors
/// As [`read_text_bounded_beneath`], and `InvalidData` for a path resolving outside `root`.
pub fn read_text_bounded_within(root: &Path, relative: &str, cap: u64) -> std::io::Result<String> {
    let root = root.canonicalize()?;
    let named = root.join(relative);
    let real = match resolve_visible(&named, |path| within(&root, path)) {
        Resolved::At(real) => real,
        Resolved::Absent => return Err(std::io::ErrorKind::NotFound.into()),
        Resolved::Barred => return Err(refuse(&named, "resolves outside its directory")),
    };
    let inside = real
        .strip_prefix(&root)
        .map_err(|_| refuse(&named, "resolves outside its directory"))?;
    read_text_bounded_beneath(&root, inside, cap)
}

// #8883: a path under `root`, or one of the folders walked through to reach it.
#[must_use]
pub fn within(root: &Path, path: &Path) -> bool {
    path.starts_with(root) || root.starts_with(path)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    At(PathBuf),
    Absent,
    Barred,
}

// #8883: links are followed one at a time, so nothing behind a barred step is even looked at.
#[must_use]
pub fn resolve_visible(path: &Path, visible: impl Fn(&Path) -> bool) -> Resolved {
    let parts = |path: &Path| -> Vec<PathBuf> {
        path.components()
            .rev()
            .map(|part| PathBuf::from(part.as_os_str()))
            .collect()
    };
    let mut pending = parts(path);
    let (mut real, mut hops) = (PathBuf::new(), 0);
    while let Some(part) = pending.pop() {
        let name = match part.components().next() {
            Some(Component::Normal(name)) => name,
            Some(Component::ParentDir) => {
                real.pop();
                continue;
            }
            Some(Component::CurDir) | None => continue,
            Some(_) => {
                real.push(&part);
                continue;
            }
        };
        let next = real.join(name);
        if !visible(&next) {
            return Resolved::Barred;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&next) else {
            return Resolved::Absent;
        };
        if !metadata.file_type().is_symlink() {
            real = next;
            continue;
        }
        hops += 1;
        let Ok(target) = std::fs::read_link(&next) else {
            return Resolved::Absent;
        };
        if hops > 40 {
            return Resolved::Absent;
        }
        pending.extend(parts(&target));
    }
    Resolved::At(real)
}

// #8883: whether `relative` is a regular file that stays in the tree; a link out answers no.
#[must_use]
pub fn file_within(root: &Path, relative: &str) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    matches!(
        resolve_visible(&root.join(relative), |path| within(&root, path)),
        Resolved::At(real) if real.starts_with(&root) && real.is_file()
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::time::Duration;

    /// Run `f` on a thread and fail, rather than hang, when it does not
    /// return within a generous limit.
    pub(crate) fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(f());
        });
        receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the bounded read returns promptly")
    }

    #[test]
    fn bounded_reads_accept_regular_files_and_refuse_oversize_and_directories() {
        let temp = tempfile::tempdir().unwrap();
        let small = temp.path().join("small");
        std::fs::write(&small, b"ok").unwrap();
        assert_eq!(read_regular_bounded(&small, 2).unwrap(), b"ok");
        assert_eq!(read_text_bounded_nofollow(&small, 2).unwrap(), "ok");
        assert_eq!(
            read_regular_bounded(&small, 1).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_regular_bounded(&temp.path().join("absent"), 64)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let sparse = temp.path().join("sparse");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        for read in [read_regular_bounded, read_regular_bounded_nofollow] {
            assert_eq!(
                read(&sparse, 1 << 20).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            assert_eq!(
                read(temp.path(), 1 << 20).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dev_zero_and_a_fifo_are_refused_promptly_7394() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        for path in [Path::new("/dev/zero").to_path_buf(), fifo] {
            for read in [read_regular_bounded, read_regular_bounded_nofollow] {
                let named = path.clone();
                let kind = promptly(move || read(&named, 8 << 20).unwrap_err().kind());
                assert_eq!(kind, ErrorKind::InvalidData, "{}", path.display());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_refuses_a_symlink_that_follow_reads_through_7394() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::write(&target, b"refs").unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(read_regular_bounded(&link, 64).unwrap(), b"refs");
        assert_eq!(
            read_regular_bounded_nofollow(&link, 64).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        let zero = temp.path().join("zero");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        let kind = promptly(move || read_regular_bounded(&zero, 64).unwrap_err().kind());
        assert_eq!(kind, ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn within_follows_only_inner_links_and_beneath_follows_none_8883() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(root.join("real/file"), "inner").unwrap();
        std::fs::write(outside.join("file"), "host").unwrap();
        std::os::unix::fs::symlink("real/file", root.join("inner")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        assert_eq!(
            read_text_bounded_within(&root, "inner", 64).unwrap(),
            "inner"
        );
        assert_eq!(
            read_text_bounded_beneath(&root, Path::new("real/file"), 64).unwrap(),
            "inner"
        );
        let escaped = read_text_bounded_within(&root, "out/file", 64).unwrap_err();
        assert_eq!(escaped.kind(), ErrorKind::InvalidData);
        #[cfg(target_os = "linux")]
        assert_eq!(
            read_text_bounded_beneath(&root, Path::new("out/file"), 64)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        let mut seen = Vec::new();
        visit_regular_bounded_nofollow(&root.join("real/file"), 5, |chunk| {
            seen.extend_from_slice(chunk);
        })
        .unwrap();
        assert_eq!(seen, b"inner");
        assert_eq!(
            visit_regular_bounded_nofollow(&root.join("real/file"), 4, |_| {})
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_answers_the_same_whether_its_target_exists_8883() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, host) = (base.join("root"), base.join("host"));
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir(&host).unwrap();
        std::fs::write(root.join("real/file"), "inner").unwrap();
        std::fs::write(host.join("file"), "host").unwrap();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link(Path::new("real/file"), "inner");
        link(&host.join("file"), "present");
        link(&host.join("missing"), "absent");
        link(&host.join("..").join("root/real/file"), "round-trip");
        assert!(file_within(&root, "inner"));
        assert!(file_within(&root, "real/file"));
        for planted in ["present", "absent", "round-trip"] {
            assert!(!file_within(&root, planted), "{planted}");
            assert_eq!(
                read_text_bounded_within(&root, planted, 64)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData,
                "{planted}"
            );
        }
        assert_eq!(
            read_text_bounded_within(&root, "missing", 64)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }
}
