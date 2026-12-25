//! Store-free discovery of the daemon's harness checkout (#4094 C1).

use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

pub const SHARED_DIR: &str = ".claude/commands/_shared";
pub const BASE_FILENAME: &str = "worker_preamble.md";

/// Ordered discovery of the daemon's own harness checkout: the operator's
/// `SEED_HARNESS_ROOT`, the build-time main worktree, the daemon's cwd, its
/// executable's directory, then the build directory (#1613). This keeps an installed
/// daemon (`~/.rsi-seed/install/rsid`, started with an arbitrary cwd) resolving the
/// RSI project for `AgentCreateIssue {harness: true}` from any project; none of
/// it depends on a caller's working directory.
///
/// A build dir inside a git linked worktree (a manager sandbox) resolves to the
/// MAIN worktree first, so the root is the stable checkout a project registers
/// and survives the sandbox's reclaim: the build-time embedded `build_main`,
/// else the main worktree read from the build dir's own git metadata.
pub fn discover_harness_root_from(
    env_root: Option<&Path>,
    cwd: Option<&Path>,
    exe_dir: Option<&Path>,
    build_dir: &Path,
    build_main: Option<&Path>,
    registered: Option<&Path>,
    sandbox_base: &Path,
) -> Option<PathBuf> {
    if let Some(p) = env_root {
        if is_harness_root(p) {
            return Some(p.to_path_buf());
        }
        tracing::warn!(
            root = %p.display(),
            "SEED_HARNESS_ROOT is not an RSI harness checkout; falling through to discovery"
        );
    }
    // #7752: a build_main under the sandbox base names a reclaimable checkout, so it is ignored.
    build_main
        .filter(|main| !rsi_common::build_identity::is_under_sandbox_base(main, sandbox_base))
        .and_then(walk_up_for_claude)
        .or_else(|| {
            registered
                .filter(|root| is_harness_root(root))
                .map(Path::to_path_buf)
        })
        .or_else(|| cwd.into_iter().chain(exe_dir).find_map(walk_up_for_claude))
        .or_else(|| {
            let root = walk_up_for_claude(build_dir)?;
            Some(
                main_worktree_of(&root)
                    .filter(|main| is_harness_root(main))
                    .unwrap_or(root),
            )
        })
}

pub fn registered_harness_root<'a>(
    projects: impl IntoIterator<Item = (&'a Path, DateTime<Utc>)>,
    sandbox_base: &Path,
) -> Option<PathBuf> {
    let mut roots: Vec<(PathBuf, DateTime<Utc>)> = projects
        .into_iter()
        .filter(|(path, _)| {
            is_harness_root(path)
                && !rsi_common::build_identity::is_under_sandbox_base(path, sandbox_base)
        })
        .filter_map(|(path, created_at)| Some((path.canonicalize().ok()?, created_at)))
        .filter(|(root, _)| is_main_checkout(root))
        .collect();
    roots.sort();
    roots.dedup_by(|later, earlier| later.0 == earlier.0);
    roots.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    let (root, created_at) = roots.first()?.clone();
    let ignored = &roots[1..];
    if !ignored.is_empty() {
        let ignored: Vec<String> = ignored
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect();
        tracing::warn!(
            chosen = %root.display(),
            ?ignored,
            "#7758: several registered projects are RSI checkouts; the earliest registered is the harness root"
        );
    }
    let tied = ignored.iter().any(|(_, at)| *at == created_at);
    (!tied).then_some(root)
}

fn is_main_checkout(root: &Path) -> bool {
    let dot_git = root.join(".git");
    std::fs::symlink_metadata(&dot_git).is_ok_and(|meta| meta.is_dir())
        && dot_git.join("HEAD").is_file()
        && !dot_git.join("commondir").exists()
}

fn is_harness_root(path: &Path) -> bool {
    let is_home =
        dirs::home_dir().is_some_and(|home| match (path.canonicalize(), home.canonicalize()) {
            (Ok(path), Ok(home)) => path == home,
            _ => path == home,
        });
    !is_home
        && path.join("crates/rsid/Cargo.toml").is_file()
        && path.join(SHARED_DIR).join(BASE_FILENAME).is_file()
}

/// The main worktree of the git checkout rooted at `start` (a directory holding
/// `.git`, never an ancestor: a test or nested tree must not escape upward), mapped through a linked worktree's `.git` file
/// (`gitdir: <main>/.git/worktrees/<name>`, whose `commondir` names the main
/// `.git`) to the parent of the common dir. `None` outside a repo, for a bare
/// common dir, or when the metadata is unreadable. Pure file reads, so it is
/// portable and needs no git binary.
pub fn main_worktree_of(start: &Path) -> Option<PathBuf> {
    let top = start;
    let dot_git = top.join(".git");
    if dot_git.is_dir() {
        return Some(top.to_path_buf());
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = Path::new(text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim());
    let gitdir = top.join(gitdir);
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(rel) => gitdir.join(rel.trim()),
        // `<main>/.git/worktrees/<name>` -> `<main>/.git`.
        Err(_) => gitdir.parent()?.parent()?.to_path_buf(),
    };
    let common = std::fs::canonicalize(&common).ok()?;
    if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

pub fn walk_up_for_claude(start: &Path) -> Option<PathBuf> {
    let mut cur: Option<&Path> = Some(start);
    while let Some(p) = cur {
        if is_harness_root(p) {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory holding `.git` is its own main worktree, and nothing above it
    /// is consulted.
    #[test]
    fn main_worktree_of_a_checkout_is_the_checkout_itself() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join(".git")).expect("git dir");
        assert_eq!(main_worktree_of(dir.path()), Some(dir.path().to_path_buf()));
    }

    /// A linked worktree maps through its `.git` file and `commondir` to the
    /// main checkout; a directory outside any repo has none.
    #[test]
    fn main_worktree_of_a_linked_worktree_is_the_main_checkout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("main");
        let common = main.join(".git");
        let admin = common.join("worktrees/linked");
        std::fs::create_dir_all(&admin).expect("admin dir");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        let linked = dir.path().join("linked");
        std::fs::create_dir(&linked).expect("linked dir");
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("git file");
        let resolved = main_worktree_of(&linked).expect("main worktree");
        assert_eq!(
            std::fs::canonicalize(resolved).expect("canonical"),
            std::fs::canonicalize(&main).expect("canonical main")
        );
        assert_eq!(main_worktree_of(dir.path()), None);
    }

    /// The walk-up finds the harness root where the rsid manifest and the
    /// shared preamble both exist.
    #[test]
    fn walk_up_for_claude_finds_the_directory_holding_the_harness_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("harness");
        std::fs::create_dir_all(root.join("crates/rsid")).expect("rsid dir");
        std::fs::write(root.join("crates/rsid/Cargo.toml"), "").expect("manifest");
        std::fs::create_dir_all(root.join(SHARED_DIR)).expect("shared dir");
        std::fs::write(root.join(SHARED_DIR).join(BASE_FILENAME), "").expect("preamble");
        let nested = root.join("crates/rsid");
        assert_eq!(walk_up_for_claude(&nested), Some(root.clone()));
    }

    fn harness_checkout(root: &Path) -> PathBuf {
        std::fs::create_dir_all(root.join("crates/rsid")).expect("rsid dir");
        std::fs::write(root.join("crates/rsid/Cargo.toml"), "").expect("manifest");
        std::fs::create_dir_all(root.join(SHARED_DIR)).expect("shared dir");
        std::fs::write(root.join(SHARED_DIR).join(BASE_FILENAME), "").expect("preamble");
        std::fs::create_dir_all(root.join(".git/objects/info")).expect("git dir");
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/rolling\n").expect("HEAD");
        std::fs::canonicalize(root).expect("canonical checkout")
    }

    struct Layout {
        _dir: tempfile::TempDir,
        base: PathBuf,
        registered: PathBuf,
        clone: PathBuf,
        unrelated: PathBuf,
        nowhere: PathBuf,
    }

    fn layout() -> Layout {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("sandboxes");
        let registered = harness_checkout(&dir.path().join("rsi"));
        let clone = harness_checkout(&base.join("78ad0d89-2fc6-4690-892d-86ed31393fd8"));
        let unrelated = harness_checkout(&dir.path().join("unrelated"));
        std::fs::write(
            clone.join(".git/objects/info/alternates"),
            format!("{}\n", unrelated.join(".git/objects").display()),
        )
        .expect("alternates");
        let nowhere = dir.path().join("nowhere");
        std::fs::create_dir(&nowhere).expect("nowhere");
        Layout {
            base: std::fs::canonicalize(&base).expect("canonical base"),
            _dir: dir,
            registered,
            clone,
            unrelated,
            nowhere,
        }
    }

    #[test]
    fn a_sandbox_build_embeds_no_build_main_and_the_runtime_resolves_the_registered_root_7752() {
        let l = layout();
        let build_main =
            |common: &Path| rsi_common::build_identity::build_main_worktree(common, &l.base);
        assert_eq!(build_main(&l.clone.join(".git")), None);
        assert_eq!(
            build_main(&l.registered.join(".git")),
            Some(l.registered.clone())
        );
        assert_eq!(build_main(&l.registered.join("bare.git")), None);

        let registered = registered_harness_root(
            [(l.registered.as_path(), at(0)), (l.clone.as_path(), at(-1))],
            &l.base,
        );
        assert_eq!(registered, Some(l.registered.clone()));
        let discover = |main: Option<&Path>, registered: Option<&Path>| {
            discover_harness_root_from(None, None, None, &l.nowhere, main, registered, &l.base)
        };
        assert_eq!(
            discover(Some(&l.clone), registered.as_deref()),
            Some(l.registered.clone())
        );
        assert_eq!(
            discover(Some(&l.registered), None),
            Some(l.registered.clone())
        );
        assert_eq!(discover(Some(&l.clone), None), None);
    }

    #[test]
    fn an_unrelated_rsi_checkout_outside_the_base_is_never_selected_7752() {
        let l = layout();
        let discover = |registered: Option<&Path>| {
            discover_harness_root_from(
                None,
                None,
                None,
                &l.nowhere,
                Some(&l.clone),
                registered,
                &l.base,
            )
        };
        assert_eq!(discover(Some(&l.registered)), Some(l.registered.clone()));
        assert_eq!(discover(None), None);
        assert_eq!(
            registered_harness_root(
                [
                    (l.registered.as_path(), at(0)),
                    (l.registered.as_path(), at(5))
                ],
                &l.base
            ),
            Some(l.registered.clone())
        );
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_790_000_000 + seconds, 0).expect("timestamp")
    }

    #[test]
    fn the_earliest_registered_rsi_checkout_wins_over_a_later_sibling_7758() {
        let l = layout();
        assert_eq!(
            registered_harness_root(
                [
                    (l.unrelated.as_path(), at(60)),
                    (l.registered.as_path(), at(0))
                ],
                &l.base
            ),
            Some(l.registered.clone())
        );
        assert_eq!(
            registered_harness_root(
                [
                    (l.registered.as_path(), at(0)),
                    (l.unrelated.as_path(), at(60))
                ],
                &l.base
            ),
            Some(l.registered.clone())
        );
    }

    #[test]
    fn a_later_sibling_registration_neither_suppresses_nor_changes_discovery_7758() {
        let l = layout();
        let discover = |projects: &[(&Path, DateTime<Utc>)]| {
            let registered = registered_harness_root(projects.iter().copied(), &l.base);
            discover_harness_root_from(
                None,
                None,
                None,
                &l.nowhere,
                Some(&l.clone),
                registered.as_deref(),
                &l.base,
            )
        };
        let alone = discover(&[(l.registered.as_path(), at(0))]);
        assert_eq!(alone, Some(l.registered.clone()));
        let with_sibling = discover(&[
            (l.registered.as_path(), at(0)),
            (l.unrelated.as_path(), at(60)),
            (l.clone.as_path(), at(-60)),
        ]);
        assert_eq!(with_sibling, alone);
    }

    #[test]
    fn rsi_checkouts_registered_at_the_same_instant_select_no_root_7758() {
        let l = layout();
        assert_eq!(
            registered_harness_root(
                [
                    (l.registered.as_path(), at(0)),
                    (l.unrelated.as_path(), at(0))
                ],
                &l.base
            ),
            None
        );
        assert_eq!(
            registered_harness_root(
                [
                    (l.registered.as_path(), at(0)),
                    (l.unrelated.as_path(), at(60)),
                    (l.clone.as_path(), at(60)),
                ],
                &l.base
            ),
            Some(l.registered.clone())
        );
    }

    #[test]
    fn only_a_main_git_checkout_qualifies_as_the_registered_root_7758() {
        let l = layout();
        let markers_only = l.nowhere.join("markers-only");
        harness_checkout(&markers_only);
        std::fs::remove_dir_all(markers_only.join(".git")).expect("drop .git");

        let main = harness_checkout(&l.nowhere.join("main"));
        let admin = main.join(".git/worktrees/linked");
        std::fs::create_dir_all(&admin).expect("admin dir");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        let linked = l.nowhere.join("linked");
        harness_checkout(&linked);
        std::fs::remove_dir_all(linked.join(".git")).expect("drop .git");
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("git file");

        let headless = harness_checkout(&l.nowhere.join("headless"));
        std::fs::remove_file(headless.join(".git/HEAD")).expect("drop HEAD");

        for refused in [&markers_only, &linked, &headless] {
            assert_eq!(
                registered_harness_root([(refused.as_path(), at(-60))], &l.base),
                None,
                "{}",
                refused.display()
            );
        }
        assert_eq!(
            registered_harness_root(
                [
                    (markers_only.as_path(), at(-60)),
                    (linked.as_path(), at(-30)),
                    (l.registered.as_path(), at(0)),
                ],
                &l.base
            ),
            Some(l.registered.clone())
        );
    }
}
