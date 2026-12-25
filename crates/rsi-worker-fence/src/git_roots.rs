//! Git and build-wrapper roots a sandboxed provider must write (#1202), moved
//! here from `rsid-providers` `codex/write_roots.rs` for hub #6613 so the
//! Codex `workspace-write` roots and the worker filesystem policy share one
//! authenticated derivation.
//!
//! `workspace-write` makes only the working directory writable. A sandbox
//! worktree keeps its Git administration outside it (`<repo>/.git/worktrees/<id>`
//! for the index, `HEAD`, `FETCH_HEAD`, and the shared `objects`, `refs` and
//! `logs` in the repository's common directory), and the build wrapper keeps
//! its slot state under `SEED_BUILD_SLOT_ROOT`. Without those paths a worker
//! can neither fetch nor commit and `seed-build-rustc` fails `rustc -vV`.
//!
//! That is the *linked* layout. A *private* sandbox (hub #7225) keeps its git
//! state in its own `.git` directory and gets no hub grant but its alternate
//! object store, read-only ([`private_alternate_objects`]).
//!
//! The roots granted are exactly those: never the whole common directory
//! (its `config` and `hooks` stay read-only), never the home directory. The
//! Git pointer files live in the writable workspace, so nothing they say is
//! trusted on its own: the expected common directory comes from the daemon's
//! sandbox custody record (see [`git_write_roots`]).

use std::path::{Path, PathBuf};

/// The environment names the build wrapper state is read from.
const BUILD_SLOT_ROOT_ENV: &str = "SEED_BUILD_SLOT_ROOT";
const SCCACHE_DIR_ENV: &str = "SCCACHE_DIR";
const SCCACHE_SERVER_UDS_ENV: &str = "SCCACHE_SERVER_UDS";

/// Directories of the repository common directory a commit or fetch writes.
const COMMON_WRITE_DIRS: [&str; 3] = ["objects", "refs", "logs"];

/// Writable roots for a linked worktree at `working_dir`: its Git admin
/// directory plus the common `objects`, `refs` and `logs`.
///
/// `trusted_common` is the repository's Git common directory as the daemon's
/// custody row recorded it at allocation (#2746). The workspace's `.git`
/// pointer and the admin directory's own `commondir`/`gitdir` files are
/// writable by the worker, so they only count when they agree with that
/// anchor: the admin directory must sit directly under
/// `<trusted_common>/worktrees`, point back at this workspace's `.git`, and
/// name the trusted common directory. A forged registry elsewhere (inside the
/// workspace or under a granted root) yields nothing. Each common directory is
/// granted only when it is a real directory (not a symlink) that canonicalizes
/// to itself inside the common directory. Empty when the directory is not a
/// linked worktree (a plain `.git` directory is already inside the workspace).
pub fn git_write_roots(working_dir: &Path, trusted_common: &Path) -> Vec<PathBuf> {
    git_write_roots_read_by(working_dir, trusted_common, |path| {
        read_plain(path.parent()?, path.file_name()?.to_str()?, LINK_FILE_LIMIT)
    })
}

const LINK_FILE_LIMIT: u64 = 4096;
const PACKED_REFS_LIMIT: u64 = 8 * 1024 * 1024;

// #8884: no component below `base` is followed or blocked on, so a worker's plant is never read through.
#[cfg(unix)]
fn open_plain(base: &Path, relative: &str) -> Option<std::fs::File> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    let directory = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let plain = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let mut dir = open(base, directory, Mode::empty()).ok()?;
    let (parents, name) = relative.rsplit_once('/').unwrap_or(("", relative));
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        dir = openat(&dir, part, directory | OFlag::O_NOFOLLOW, Mode::empty()).ok()?;
    }
    openat(&dir, name, plain, Mode::empty())
        .ok()
        .map(Into::into)
}

#[cfg(not(unix))]
fn open_plain(base: &Path, relative: &str) -> Option<std::fs::File> {
    let mut path = base.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        if std::fs::symlink_metadata(&path)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
    }
    std::fs::File::open(path).ok()
}

fn read_plain(base: &Path, relative: &str, cap: u64) -> Option<String> {
    use std::io::Read as _;
    let file = open_plain(base, relative)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > cap {
        return None;
    }
    let mut text = String::new();
    file.take(cap + 1).read_to_string(&mut text).ok()?;
    u64::try_from(text.len())
        .is_ok_and(|len| len <= cap)
        .then_some(text)
}

// #8823: a caller that must not follow or block on a planted file passes its own bounded reader.
#[must_use]
pub fn git_write_roots_read_by(
    working_dir: &Path,
    trusted_common: &Path,
    read: impl Fn(&Path) -> Option<String>,
) -> Vec<PathBuf> {
    let (Ok(root), Ok(common)) = (
        std::fs::canonicalize(working_dir),
        std::fs::canonicalize(trusted_common),
    ) else {
        return Vec::new();
    };
    let Some(pointer) = read(&root.join(".git")) else {
        return Vec::new();
    };
    let Some(admin) = pointer.trim().strip_prefix("gitdir:").map(str::trim) else {
        return Vec::new();
    };
    let Ok(admin) = std::fs::canonicalize(admin) else {
        return Vec::new();
    };
    let Ok(registry) = std::fs::canonicalize(common.join("worktrees")) else {
        return Vec::new();
    };
    if registry.parent() != Some(common.as_path()) || admin.parent() != Some(registry.as_path()) {
        return Vec::new();
    }
    let common_matches = read(&admin.join("commondir"))
        .and_then(|text| std::fs::canonicalize(admin.join(text.trim())).ok())
        .is_some_and(|resolved| resolved == common);
    let reverse_matches =
        read(&admin.join("gitdir")).is_some_and(|text| Path::new(text.trim()) == root.join(".git"));
    if !common_matches || !reverse_matches {
        return Vec::new();
    }
    let mut roots = vec![admin];
    roots.extend(COMMON_WRITE_DIRS.iter().filter_map(|name| {
        let path = common.join(name);
        let is_real_dir = std::fs::symlink_metadata(&path)
            .ok()
            .is_some_and(|meta| meta.is_dir());
        let stays_inside = std::fs::canonicalize(&path).ok().as_deref() == Some(path.as_path());
        (is_real_dir && stays_inside).then_some(path)
    }));
    roots
}

/// How the sandbox at a working directory keeps its git state (hub #7225,
/// S3 of #6635), read from the shape of its `.git` without following a symlink.
/// The same rule as `rsid_core::sandbox_git::layout_of`, which the fence crate
/// cannot depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitLayout {
    /// `.git` is a directory the sandbox owns: its own refs, config and hooks,
    /// reading hub objects through one alternates line.
    Private,
    /// `.git` is a pointer file to a worktree admin dir in the hub: the hub's
    /// store is shared (`shared_git_store`).
    Linked,
    /// No usable `.git`.
    None,
}

/// The layout of the sandbox at `working_dir`.
#[must_use]
pub fn git_layout(working_dir: &Path) -> GitLayout {
    match std::fs::symlink_metadata(working_dir.join(".git")) {
        Ok(meta) if meta.file_type().is_dir() => GitLayout::Private,
        Ok(meta) if meta.file_type().is_file() => GitLayout::Linked,
        _ => GitLayout::None,
    }
}

const ALTERNATES_LIMIT: u64 = 16 * 1024;

/// The hub object store a private sandbox may read, or `None`.
///
/// The sandbox's `objects/info/alternates` is worker-writable, so the line is
/// only a candidate: it must be the single line naming `<hub>/.git/objects`
/// (canonical, so a symlink does not widen it) and the hub must hold the
/// daemon's `refs/seed/sources/<sandbox id>` pin for this very sandbox, which a
/// private sandbox can no longer write (nothing in the hub common dir is
/// granted). The id is the sandbox root's final component, a name the worker
/// cannot change. A forged line naming another sandbox's object store, a
/// directory under the operator's home or any path without such a pin grants
/// nothing.
#[must_use]
pub fn private_alternate_objects(working_dir: &Path) -> Option<PathBuf> {
    let root = std::fs::canonicalize(working_dir).ok()?;
    let id = root.file_name()?.to_str()?;
    let id = uuid_like(id)?;
    let text = read_plain(&root, ".git/objects/info/alternates", ALTERNATES_LIMIT)?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let (Some(first), None) = (lines.next(), lines.next()) else {
        return None;
    };
    let objects = std::fs::canonicalize(first.trim()).ok()?;
    let git_dir = objects.parent()?;
    if objects.file_name()? != "objects"
        || git_dir.file_name()? != ".git"
        || git_dir.starts_with(&root)
        || !std::fs::metadata(&objects).ok()?.is_dir()
        || !hub_pins_source(git_dir, id)
    {
        return None;
    }
    Some(objects)
}

/// A lowercase hyphenated UUID, the shape of a sandbox root's name.
fn uuid_like(name: &str) -> Option<&str> {
    let ok = name.len() == 36
        && name.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        });
    ok.then_some(name)
}

/// True when the hub's `refs/seed/sources/<id>` exists, loose or packed.
fn hub_pins_source(hub_git_dir: &Path, id: &str) -> bool {
    let name = format!("refs/seed/sources/{id}");
    let loose = open_plain(hub_git_dir, &name)
        .is_some_and(|file| file.metadata().is_ok_and(|meta| meta.is_file()));
    loose
        || read_plain(hub_git_dir, "packed-refs", PACKED_REFS_LIMIT)
            .is_some_and(|text| text.lines().any(|line| line.ends_with(&format!(" {name}"))))
}

/// Writable roots for the build wrapper state the stamped environment names:
/// the slot root (created when missing, since the wrapper needs it before its
/// first compile) and the shared compiler-cache directory when one is in use.
///
/// #8056: only the daemon prepares the cache on the configured build volume.
pub fn build_write_roots(env_value: impl Fn(&str) -> Option<PathBuf>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(slot_root) = env_value(BUILD_SLOT_ROOT_ENV).filter(|path| path.is_absolute()) {
        let _ = std::fs::create_dir_all(&slot_root);
        if slot_root.is_dir() {
            roots.push(slot_root);
        }
    }
    if let Some(cache) = env_value(SCCACHE_DIR_ENV).filter(|path| path.is_absolute()) {
        let socket_inside = env_value(SCCACHE_SERVER_UDS_ENV)
            .is_none_or(|socket| socket.is_absolute() && socket.parent() == Some(cache.as_path()));
        if socket_inside && cache == rsi_common::identity::data_dir().join("agent-sccache") {
            let _ = std::fs::create_dir_all(&cache);
        }
        if socket_inside && std::fs::symlink_metadata(&cache).is_ok_and(|meta| meta.is_dir()) {
            roots.push(cache);
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository with one linked worktree laid out the way `git worktree add` does.
    struct Fixture {
        _dir: tempfile::TempDir,
        common: PathBuf,
        worktree: PathBuf,
        admin: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let common = base.join("repo/.git");
        let admin = common.join("worktrees/abc");
        let worktree = base.join("sandboxes/abc");
        for name in COMMON_WRITE_DIRS {
            std::fs::create_dir_all(common.join(name)).unwrap();
        }
        std::fs::create_dir_all(common.join("hooks")).unwrap();
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        Fixture {
            _dir: dir,
            common,
            worktree,
            admin,
        }
    }

    #[test]
    fn linked_worktree_gets_its_admin_dir_and_common_write_dirs_only() {
        let fx = fixture();
        let roots = git_write_roots(&fx.worktree, &fx.common);
        assert_eq!(
            roots,
            vec![
                fx.admin.clone(),
                fx.common.join("objects"),
                fx.common.join("refs"),
                fx.common.join("logs"),
            ]
        );
        assert!(!roots.contains(&fx.common));
        assert!(!roots.contains(&fx.common.join("hooks")));
    }

    #[test]
    fn plain_git_directory_or_missing_pointer_grants_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(git_write_roots(dir.path(), dir.path()).is_empty());
        let bare = tempfile::tempdir().unwrap();
        assert!(git_write_roots(bare.path(), bare.path()).is_empty());
    }

    #[test]
    fn pointer_to_another_worktrees_admin_dir_grants_nothing() {
        let fx = fixture();
        let other = fx.worktree.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", fx.admin.display()),
        )
        .unwrap();
        assert!(git_write_roots(&other, &fx.common).is_empty());
    }

    #[test]
    fn forged_commondir_or_admin_outside_a_registry_grants_nothing() {
        let fx = fixture();
        std::fs::write(fx.admin.join("commondir"), "../../../..\n").unwrap();
        assert!(git_write_roots(&fx.worktree, &fx.common).is_empty());

        let elsewhere = fx.worktree.parent().unwrap().join("loose-admin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("commondir"), "..\n").unwrap();
        std::fs::write(
            elsewhere.join("gitdir"),
            format!("{}\n", fx.worktree.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            fx.worktree.join(".git"),
            format!("gitdir: {}\n", elsewhere.display()),
        )
        .unwrap();
        assert!(git_write_roots(&fx.worktree, &fx.common).is_empty());
    }

    /// #2746: a registry forged entirely inside the workspace (consistent
    /// `commondir`/`gitdir`, the workspace `.git` pointing at it, and an
    /// `objects` symlink to an external directory) grants nothing, while the
    /// genuine worktree from custody still gets its roots.
    #[test]
    fn fully_forged_registry_in_the_workspace_grants_nothing() {
        let fx = fixture();
        let external = fx.worktree.parent().unwrap().join("external");
        std::fs::create_dir_all(&external).unwrap();
        let fake_common = fx.worktree.join("fake");
        let fake_admin = fake_common.join("worktrees/id");
        std::fs::create_dir_all(&fake_admin).unwrap();
        std::fs::create_dir_all(fake_common.join("refs")).unwrap();
        std::fs::create_dir_all(fake_common.join("logs")).unwrap();
        std::os::unix::fs::symlink(&external, fake_common.join("objects")).unwrap();
        std::fs::write(fake_admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            fake_admin.join("gitdir"),
            format!("{}\n", fx.worktree.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            fx.worktree.join(".git"),
            format!("gitdir: {}\n", fake_admin.display()),
        )
        .unwrap();
        assert!(git_write_roots(&fx.worktree, &fx.common).is_empty());
        // Without the custody anchor the forged registry would be accepted.
        let accepted = git_write_roots(&fx.worktree, &fake_common);
        assert!(!accepted.contains(&external));
        assert!(!accepted.contains(&fake_common.join("objects")));
    }

    #[test]
    fn symlinked_common_write_dir_is_not_granted() {
        let fx = fixture();
        let external = fx.worktree.parent().unwrap().join("external");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::remove_dir_all(fx.common.join("objects")).unwrap();
        std::os::unix::fs::symlink(&external, fx.common.join("objects")).unwrap();
        let roots = git_write_roots(&fx.worktree, &fx.common);
        assert_eq!(
            roots,
            vec![
                fx.admin.clone(),
                fx.common.join("refs"),
                fx.common.join("logs"),
            ]
        );
    }

    #[test]
    fn a_registry_under_a_granted_root_is_not_the_custody_registry() {
        let fx = fixture();
        // refs is writable once granted; a registry nested there is forged.
        let nested = fx.common.join("refs");
        let admin = nested.join("worktrees/z");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", fx.worktree.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            fx.worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        assert!(git_write_roots(&fx.worktree, &fx.common).is_empty());
    }

    #[test]
    fn build_roots_follow_the_stamped_environment() {
        let dir = tempfile::tempdir().unwrap();
        let slots = dir.path().join("build-slots");
        let cache = dir.path().join("sccache");
        std::fs::create_dir(&cache).unwrap();
        let roots = build_write_roots(|name| match name {
            "SEED_BUILD_SLOT_ROOT" => Some(slots.clone()),
            "SCCACHE_DIR" => Some(cache.clone()),
            _ => None,
        });
        assert_eq!(roots, vec![slots.clone(), cache]);
        assert!(slots.is_dir(), "the slot root is created for the wrapper");
        assert!(build_write_roots(|_| None).is_empty());
        assert!(build_write_roots(|_| Some(PathBuf::from("relative"))).is_empty());
    }

    #[test]
    fn a_prepared_external_cache_grants_only_its_directory_8056() {
        let dir = tempfile::tempdir().unwrap();
        let slots = dir.path().join("build-slots");
        let volume = dir.path().join("build-volume");
        std::fs::create_dir(&volume).unwrap();
        let cache = volume.join("agent-sccache");
        let socket = cache.join("server.sock");
        let env = |name: &str| match name {
            "SEED_BUILD_SLOT_ROOT" => Some(slots.clone()),
            "SCCACHE_DIR" => Some(cache.clone()),
            "SCCACHE_SERVER_UDS" => Some(socket.clone()),
            _ => None,
        };
        assert_eq!(build_write_roots(env), vec![slots.clone()]);
        std::fs::create_dir(&cache).unwrap();
        assert_eq!(build_write_roots(env), vec![slots, cache]);
    }

    /// #2745: a socket outside the cache directory is never granted by widening
    /// to its parent; the cache is left out of the roots instead.
    #[test]
    fn socket_outside_the_cache_dir_does_not_grant_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("agent-sccache");
        let socket = dir.path().join("agent-sccache.sock");
        let roots = build_write_roots(|name| match name {
            "SCCACHE_DIR" => Some(cache.clone()),
            "SCCACHE_SERVER_UDS" => Some(socket.clone()),
            _ => None,
        });
        assert!(roots.is_empty());
        assert!(!cache.exists());
    }

    #[cfg(unix)]
    #[derive(Debug, Clone, Copy)]
    enum Plant {
        Fifo,
        SymlinkToTheRealBytes,
        SymlinkToDevZero,
        Oversized,
    }

    #[cfg(unix)]
    const PLANTS: [Plant; 4] = [
        Plant::Fifo,
        Plant::SymlinkToTheRealBytes,
        Plant::SymlinkToDevZero,
        Plant::Oversized,
    ];

    #[cfg(unix)]
    fn plant(path: &Path, kind: Plant) {
        let kept = path.with_extension("kept");
        std::fs::rename(path, &kept).unwrap();
        match kind {
            Plant::Fifo => nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap(),
            Plant::SymlinkToTheRealBytes => std::os::unix::fs::symlink(&kept, path).unwrap(),
            Plant::SymlinkToDevZero => std::os::unix::fs::symlink("/dev/zero", path).unwrap(),
            Plant::Oversized => std::fs::File::create(path)
                .unwrap()
                .set_len(1 << 40)
                .unwrap(),
        }
    }

    #[cfg(unix)]
    fn unplant(path: &Path) {
        std::fs::remove_file(path).unwrap();
        std::fs::rename(path.with_extension("kept"), path).unwrap();
    }

    #[cfg(unix)]
    fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(f());
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the read returns promptly")
    }

    #[cfg(unix)]
    #[test]
    fn planted_link_files_grant_no_linked_roots_and_never_block_8884() {
        let fx = fixture();
        let honest = git_write_roots(&fx.worktree, &fx.common);
        assert_eq!(honest.len(), 4);
        for path in [
            fx.worktree.join(".git"),
            fx.admin.join("commondir"),
            fx.admin.join("gitdir"),
        ] {
            for kind in PLANTS {
                plant(&path, kind);
                let (worktree, common) = (fx.worktree.clone(), fx.common.clone());
                let roots = promptly(move || git_write_roots(&worktree, &common));
                assert_eq!(roots, Vec::<PathBuf>::new(), "{path:?} {kind:?}");
                unplant(&path);
                assert_eq!(git_write_roots(&fx.worktree, &fx.common), honest);
            }
        }
    }

    #[cfg(unix)]
    fn private_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let id = "1b0c6d7e-55d4-4d8e-9a43-8f2a4c1d0e11";
        let sandbox = base.join("sandboxes").join(id);
        let objects = base.join("hub/.git/objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::create_dir_all(sandbox.join(".git/objects/info")).unwrap();
        std::fs::write(
            sandbox.join(".git/objects/info/alternates"),
            format!("{}\n", objects.display()),
        )
        .unwrap();
        std::fs::write(
            base.join("hub/.git/packed-refs"),
            format!("{} refs/seed/sources/{id}\n", "a".repeat(40)),
        )
        .unwrap();
        (dir, sandbox, objects)
    }

    #[cfg(unix)]
    #[test]
    fn planted_alternates_or_hub_pins_grant_no_object_store_and_never_block_8884() {
        let (_dir, sandbox, objects) = private_fixture();
        assert_eq!(private_alternate_objects(&sandbox), Some(objects.clone()));
        for path in [
            sandbox.join(".git/objects/info/alternates"),
            objects.parent().unwrap().join("packed-refs"),
        ] {
            for kind in PLANTS {
                plant(&path, kind);
                let root = sandbox.clone();
                let granted = promptly(move || private_alternate_objects(&root));
                assert_eq!(granted, None, "{path:?} {kind:?}");
                unplant(&path);
                assert_eq!(private_alternate_objects(&sandbox), Some(objects.clone()));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_component_is_never_read_through_8884() {
        let (_dir, sandbox, objects) = private_fixture();
        for relative in [".git", ".git/objects", ".git/objects/info"] {
            let path = sandbox.join(relative);
            let kept = path.with_extension("kept");
            std::fs::rename(&path, &kept).unwrap();
            std::os::unix::fs::symlink(&kept, &path).unwrap();
            assert_eq!(private_alternate_objects(&sandbox), None, "{relative}");
            unplant(&path);
            assert_eq!(private_alternate_objects(&sandbox), Some(objects.clone()));
        }
        let hub = objects.parent().unwrap();
        let id = sandbox.file_name().unwrap().to_str().unwrap();
        std::fs::remove_file(hub.join("packed-refs")).unwrap();
        let sources = hub.join("refs/seed/sources");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join(id), "a".repeat(40)).unwrap();
        assert_eq!(private_alternate_objects(&sandbox), Some(objects.clone()));
        let kept = hub.join("refs/seed/kept");
        std::fs::rename(&sources, &kept).unwrap();
        std::os::unix::fs::symlink(&kept, &sources).unwrap();
        assert_eq!(private_alternate_objects(&sandbox), None);
    }
}
