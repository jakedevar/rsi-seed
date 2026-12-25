//! A manifest of every path of a checkout with its `lstat` identity (#5525).
//!
//! #5525: the lander snapshots its checkout around the static guard that runs candidate code (`candidate_static_guards`); `git status` shows no chmod, chown, utimes or xattr change, so
//! the snapshot also carries this manifest: type, mode, owner, inode, link
//! count, size, mtime, ctime and symlink target. No userland call can set
//! ctime, and every one of those calls (and every content write) moves it, so a
//! change is seen even when the candidate puts the old mode or mtime back.
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Every path of `worktree` with its `lstat` identity, one line each in a
/// fixed order; symlinks are recorded, never followed. The root `.git` entry is
/// recorded but not descended when it is a directory (a plain clone, never the
/// lander's linked worktree, whose `.git` is a file): git rewrites its own
/// index there, and `HEAD` and status cover git's state. A path the walk cannot
/// read is an error.
pub fn manifest(worktree: &Path) -> Result<String, String> {
    let unreadable = |path: &Path, error: std::io::Error| {
        format!(
            "cannot read the lander checkout at {}: {error}",
            path.display()
        )
    };
    let mut manifest = String::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let path = worktree.join(&relative);
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| unreadable(&path, e))?;
        let git_dir = relative.as_os_str() == ".git" && metadata.is_dir();
        let target = if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&path).map_err(|e| unreadable(&path, e))?;
            format!(" -> {:?}", target.as_os_str())
        } else {
            String::new()
        };
        let _ = writeln!(
            manifest,
            "{:?} {}{target}",
            relative.as_os_str(),
            identity(&metadata, git_dir)
        );
        if metadata.is_dir() && !git_dir {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&path).map_err(|e| unreadable(&path, e))? {
                names.push(entry.map_err(|e| unreadable(&path, e))?.file_name());
            }
            names.sort();
            pending.extend(names.into_iter().rev().map(|name| relative.join(name)));
        }
    }
    Ok(manifest)
}

/// The snapshot lines only one side has (at most four of each), so a refusal
/// names what changed without printing a whole checkout manifest.
pub fn difference(before: &str, after: &str) -> String {
    use std::collections::BTreeSet;
    let before: BTreeSet<&str> = before.lines().collect();
    let after: BTreeSet<&str> = after.lines().collect();
    let side = |from: &BTreeSet<&str>, other: &BTreeSet<&str>| {
        let lines: Vec<&str> = from.difference(other).copied().collect();
        let shown: Vec<&str> = lines.iter().copied().take(4).collect();
        format!("{} line(s) {shown:?}", lines.len())
    };
    format!(
        "before only {}; after only {}",
        side(&before, &after),
        side(&after, &before)
    )
}

/// One path's identity. `stable_only` drops what git itself changes (sizes and
/// times of its own directory).
#[cfg(unix)]
fn identity(metadata: &std::fs::Metadata, stable_only: bool) -> String {
    use std::os::unix::fs::MetadataExt;
    let stable = format!(
        "mode={:o} uid={} gid={} dev={} ino={}",
        metadata.mode(),
        metadata.uid(),
        metadata.gid(),
        metadata.dev(),
        metadata.ino()
    );
    if stable_only {
        return stable;
    }
    format!(
        "{stable} nlink={} size={} mtime={}.{:09} ctime={}.{:09}",
        metadata.nlink(),
        metadata.size(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

/// One path's identity where no ctime exists: type, read-only bit, size and
/// mtime.
#[cfg(not(unix))]
fn identity(metadata: &std::fs::Metadata, stable_only: bool) -> String {
    let stable = format!(
        "type={:?} readonly={}",
        metadata.file_type(),
        metadata.permissions().readonly()
    );
    if stable_only {
        return stable;
    }
    format!(
        "{stable} size={} mtime={:?}",
        metadata.len(),
        metadata.modified().ok()
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_restored_mode_still_changes_the_manifest_and_the_difference_names_the_path_5525() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        std::os::unix::fs::symlink("a.rs", dir.path().join("src/link")).unwrap();
        let before = manifest(dir.path()).unwrap();
        assert_eq!(before, manifest(dir.path()).unwrap());
        assert!(before.contains("\"src/link\" ") && before.contains(" -> \"a.rs\""));

        std::thread::sleep(std::time::Duration::from_millis(30));
        let file = dir.path().join("src/a.rs");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode & !0o200)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        let after = manifest(dir.path()).unwrap();
        assert_ne!(before, after);
        let shown = difference(&before, &after);
        assert!(
            shown.starts_with("before only 1 line(s)") && shown.contains("src/a.rs"),
            "{shown}"
        );
    }

    #[test]
    fn a_restored_mtime_still_changes_the_manifest_5449() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        let written = std::fs::metadata(&file).unwrap().modified().unwrap();
        let before = manifest(dir.path()).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(30));
        let handle = std::fs::File::options().write(true).open(&file).unwrap();
        handle
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        handle.set_modified(written).unwrap();

        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            written
        );
        let shown = difference(&before, &manifest(dir.path()).unwrap());
        assert!(
            shown.starts_with("before only 1 line(s)") && shown.contains("a.rs"),
            "{shown}"
        );
    }
}
