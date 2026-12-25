//! Hub #7368: a private sandbox's `.git` is worker-writable, and creating a
//! symlink needs no read access to its target. A worker that made
//! `.git/objects`, `.git/refs/heads/rsi` or one loose object a symlink into a
//! sibling sandbox would let the unfenced daemon read that sibling's refs and
//! objects as the worker's own, so `AgentPublishSource` would push (and the hub
//! ingest) a commit the fence hides from the worker. The daemon therefore reads
//! a private sandbox's git state only through plain directories and files: these
//! checks walk each path component with `lstat` and refuse a symlink anywhere.
//!
//! They are point-in-time checks (a symlink planted after them still races the
//! git child that follows); the durable fix is a daemon-owned object store or a
//! fenced daemon git child (#7263).

use std::path::Path;

/// The most `objects/` entries [`refuse_symlinked_object_store`] walks; a store
/// with more is refused rather than walked without bound (git's own auto-gc
/// packs at 6,700 loose objects).
const OBJECT_STORE_ENTRY_CAP: usize = 1 << 20;

/// Refuse when any existing component of `relative` (a `/`-separated path
/// below `base`, `base` itself trusted) is a symlink, or a component other than
/// the last is not a directory. A missing component ends the walk: there is
/// nothing below it to read through. `base` is the daemon's own choice (a
/// private sandbox's `.git`, checked with [`super::layout_of`]).
///
/// # Errors
/// The first offending path, named.
pub fn refuse_symlinked_components(base: &Path, relative: &str) -> Result<(), String> {
    let parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut path = base.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let last = index + 1 == parts.len();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a symlink", path.display()));
            }
            Ok(meta) if !last && !meta.is_dir() => {
                return Err(format!("{} is not a plain directory", path.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("{} cannot be inspected: {error}", path.display())),
        }
    }
    Ok(())
}

/// Refuse when the object store of the git directory `git_dir` (its
/// `objects/`) is a symlink, or holds a symlink where git reads objects: a
/// fan-out directory or loose object, `pack/` or a pack file, `info/` or a file
/// in it. Entries deeper than that are never read by git as objects and are
/// not walked. An absent `objects/` passes (git reads nothing there).
///
/// # Errors
/// The first symlink found, a non-directory `objects`, or a store with more
/// than [`OBJECT_STORE_ENTRY_CAP`] entries.
pub fn refuse_symlinked_object_store(git_dir: &Path) -> Result<(), String> {
    let objects = git_dir.join("objects");
    match std::fs::symlink_metadata(&objects) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("{} is a symlink", objects.display()));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(format!("{} is not a plain directory", objects.display()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "{} cannot be inspected: {error}",
                objects.display()
            ));
        }
    }
    let mut walked = 0_usize;
    let mut visit = |dir: &Path, descend: bool| -> Result<Vec<std::path::PathBuf>, String> {
        let unreadable =
            |error: std::io::Error| format!("{} cannot be listed: {error}", dir.display());
        let mut subdirs = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            walked += 1;
            if walked > OBJECT_STORE_ENTRY_CAP {
                return Err(format!(
                    "{} holds more than {OBJECT_STORE_ENTRY_CAP} entries; run `git gc` in the sandbox",
                    objects.display()
                ));
            }
            // `DirEntry::file_type` never follows a symlink.
            let kind = entry.file_type().map_err(unreadable)?;
            if kind.is_symlink() {
                return Err(format!("{} is a symlink", entry.path().display()));
            }
            if descend && kind.is_dir() {
                subdirs.push(entry.path());
            }
        }
        Ok(subdirs)
    };
    for subdir in visit(&objects, true)? {
        visit(&subdir, false)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn plain_paths_pass_and_a_symlinked_component_or_leaf_is_refused_7368() {
        let temp = tempfile::tempdir().unwrap();
        let git = temp.path().join(".git");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::create_dir_all(elsewhere.join("topic")).unwrap();
        std::fs::write(git.join("refs/heads/main"), "x\n").unwrap();
        refuse_symlinked_components(&git, "refs/heads/main").unwrap();
        // A missing component is nothing to read through.
        refuse_symlinked_components(&git, "refs/heads/topic/absent").unwrap();

        symlink(elsewhere.join("topic"), git.join("refs/heads/topic")).unwrap();
        let error = refuse_symlinked_components(&git, "refs/heads/topic/x").unwrap_err();
        assert!(error.ends_with("refs/heads/topic is a symlink"), "{error}");
        symlink(git.join("refs/heads/main"), git.join("refs/heads/link")).unwrap();
        let error = refuse_symlinked_components(&git, "refs/heads/link").unwrap_err();
        assert!(error.ends_with("refs/heads/link is a symlink"), "{error}");
        let error = refuse_symlinked_components(&git, "refs/heads/main/below").unwrap_err();
        assert!(error.ends_with("is not a plain directory"), "{error}");
    }

    #[test]
    fn an_object_store_with_a_symlinked_root_fanout_object_or_pack_is_refused_7368() {
        let temp = tempfile::tempdir().unwrap();
        let sibling = temp.path().join("sibling/.git/objects");
        std::fs::create_dir_all(sibling.join("ab")).unwrap();
        std::fs::write(sibling.join("ab/cdef"), "object").unwrap();
        let fresh = |name: &str| {
            let git = temp.path().join(name).join(".git");
            for dir in ["objects/info", "objects/pack", "objects/12"] {
                std::fs::create_dir_all(git.join(dir)).unwrap();
            }
            std::fs::write(git.join("objects/12/3456"), "object").unwrap();
            std::fs::write(git.join("objects/info/alternates"), "/hub/.git/objects\n").unwrap();
            git
        };
        let plain = fresh("plain");
        refuse_symlinked_object_store(&plain).unwrap();
        refuse_symlinked_object_store(&temp.path().join("absent/.git")).unwrap();

        let whole = temp.path().join("whole/.git");
        std::fs::create_dir_all(&whole).unwrap();
        symlink(&sibling, whole.join("objects")).unwrap();
        let error = refuse_symlinked_object_store(&whole).unwrap_err();
        assert!(error.ends_with("objects is a symlink"), "{error}");

        let fanout = fresh("fanout");
        symlink(sibling.join("ab"), fanout.join("objects/ab")).unwrap();
        let error = refuse_symlinked_object_store(&fanout).unwrap_err();
        assert!(error.ends_with("objects/ab is a symlink"), "{error}");

        let loose = fresh("loose");
        std::fs::create_dir_all(loose.join("objects/ab")).unwrap();
        symlink(sibling.join("ab/cdef"), loose.join("objects/ab/cdef")).unwrap();
        let error = refuse_symlinked_object_store(&loose).unwrap_err();
        assert!(error.ends_with("objects/ab/cdef is a symlink"), "{error}");

        let pack = fresh("pack");
        symlink(
            sibling.join("ab/cdef"),
            pack.join("objects/pack/pack-1.pack"),
        )
        .unwrap();
        let error = refuse_symlinked_object_store(&pack).unwrap_err();
        assert!(error.ends_with("pack-1.pack is a symlink"), "{error}");
    }
}
