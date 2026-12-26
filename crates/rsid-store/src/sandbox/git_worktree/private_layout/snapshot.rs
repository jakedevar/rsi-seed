//! #9533. A confined daemon allocates from a read-only donor. No transport,
//! source pin, hard link or lasting donor alternate. #9537 borrows verified
//! objects from the daemon's repository store. The canary still packs its own.
//! A sandbox's source marker is evidence to compare to custody, never an
//! input to a grant, a repository lookup or a publication.

use super::{
    ORIGIN_ROLLING_TRACKING, ProcessLimits, SandboxTreeScope, allocation_git_timeout,
    capture_bounded_with_limits, fenced_ingest::BASE_LIST_BYTES, git_command, git_in,
    harden_command, inherit_hub_config, is_full_object_id, object_store, run_git_text,
};
use crate::error::{DaemonError, Result};
use std::path::Path;

pub(crate) const SOURCE: &str = "seed-source";

fn invalid(detail: &str) -> DaemonError {
    DaemonError::Process(format!("private snapshot: {detail}"))
}

/// Older private sandboxes retain their alternate and pin. For a confined
/// daemon accept that layout only if the recorded donor still holds its
/// pin. Removing a snapshot marker and planting an alternate is not enough.
pub(crate) fn proves_origin(root: &Path, objects: &Path) -> bool {
    if !super::super::daemon_git_hook_installed() {
        return super::alternates_name_origin(root, objects);
    }
    if is_snapshot(root) {
        return names_source(root, objects);
    }
    super::alternates_name_origin(root, objects)
        && super::private_sandbox_hub_objects(&root.join(".git")).as_deref() == Some(objects)
}

pub(super) fn is_snapshot(root: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(root.join(".git").join(SOURCE)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn names_source(root: &Path, objects: &Path) -> bool {
    let git = root.join(".git");
    let Ok(named) =
        rsid_core::bounded_read::read_text_bounded_beneath(&git, Path::new(SOURCE), 16 * 1024)
    else {
        return false;
    };
    if let Some(donor) = named.strip_prefix("store-v1\n") {
        return Path::new(donor) == objects && object_store::matches_store(root, objects);
    }
    Path::new(&named) == objects
        && matches!(std::fs::symlink_metadata(git.join("objects/info/alternates")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn run(
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
    donor: Option<&Path>,
) -> Result<String> {
    let mut command = git_command();
    command.current_dir(cwd).args(args);
    if let Some(objects) = donor {
        let path = std::env::join_paths([objects])
            .map_err(|_| invalid("the object directory contains a path-list separator"))?;
        command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", path);
    }
    harden_command(&mut command);
    let limits = ProcessLimits {
        execution_timeout: allocation_git_timeout(),
        stderr_tail: true,
        max_stdout_bytes: BASE_LIST_BYTES,
        max_stdin_bytes: BASE_LIST_BYTES,
        ..ProcessLimits::default()
    };
    let output = capture_bounded_with_limits(
        &mut command,
        "private snapshot",
        input.map(str::as_bytes),
        limits,
    )?;
    // Git signals fatal defects by exit status. Old tags without taggers
    // (among other historical defects) yield a warning on stderr.
    if !output.status.success() {
        let mut words = args;
        while let ["-c", _, rest @ ..] = words {
            words = rest;
        }
        return Err(invalid(&format!(
            "git {}: {}",
            words.first().unwrap_or(&"snapshot"),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(|_| invalid("non-UTF-8 ref listing"))
}

fn pack(root: &Path, objects: &Path, revisions: &str) -> Result<()> {
    run(
        root,
        &[
            "pack-objects",
            "--revs",
            "--threads=1",
            "--no-progress",
            "--no-write-bitmap-index",
            ".git/objects/pack/pack",
        ],
        Some(revisions),
        Some(objects),
    )?;
    Ok(())
}

// Copy heads as remote-tracking refs, tags as tags and the published rolling
// tip in preference to a local branch of that name. Git reads both loose and
// packed refs. The transaction is NUL-delimited so names cannot add commands.
pub(super) fn refs(origin: &Path, branch: &str, commit: &str) -> Result<(String, String)> {
    let listing = run(
        origin,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
            "refs/tags/",
            ORIGIN_ROLLING_TRACKING,
        ],
        None,
        None,
    )?;
    let mut targets = std::collections::BTreeMap::new();
    targets.insert(format!("refs/heads/{branch}"), commit);
    for line in listing.lines() {
        let Some((id, name)) = line.split_once(' ') else {
            return Err(invalid("invalid ref listing"));
        };
        if !is_full_object_id(id) || id.len() != commit.len() {
            return Err(invalid("invalid ref object id"));
        }
        if let Some(head) = name.strip_prefix("refs/heads/") {
            targets
                .entry(format!("refs/remotes/origin/{head}"))
                .or_insert(id);
        } else if name.starts_with("refs/tags/") || name == ORIGIN_ROLLING_TRACKING {
            targets.insert(name.to_owned(), id);
        } else {
            return Err(invalid("unexpected ref namespace"));
        }
    }
    // A files backend cannot create both a ref and a child of that ref.
    if targets.contains_key(ORIGIN_ROLLING_TRACKING) {
        let below = format!("{ORIGIN_ROLLING_TRACKING}/");
        targets.retain(|name, _| !name.starts_with(&below));
    }
    let mut revisions = String::new();
    let mut transaction = String::new();
    for (name, id) in targets {
        revisions.push_str(id);
        revisions.push('\n');
        transaction.push_str(&format!("create {name}\0{id}\0"));
    }
    Ok((revisions, transaction))
}

pub(super) fn allocate(
    origin: &Path,
    root: &Path,
    branch: &str,
    commit: &str,
    scope: SandboxTreeScope,
) -> Result<()> {
    if !is_full_object_id(commit) || super::root_id(root).is_none() {
        return Err(invalid("expected a full commit id and a UUID sandbox"));
    }
    let common = super::super::repository_identity_path(origin)?;
    let objects = common.join("objects");
    let store = object_store::for_snapshot(root, &objects)?;
    let format = if commit.len() == 64 { "sha256" } else { "sha1" };
    let (revisions, transaction) = refs(origin, branch, commit)?;
    let path = |p: &Path| {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid("non-UTF-8 path"))
    };
    let root_text = path(root)?;
    let origin_text = path(origin)?;
    // The caller exclusively created the empty root. The canary instead
    // supplies a new UUID in private scratch.
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() && std::fs::read_dir(root)?.next().is_none() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(root)?,
        _ => return Err(invalid("destination is not an empty directory")),
    }
    git_in(
        origin,
        &[
            "init",
            "-q",
            &format!("--object-format={format}"),
            &format!("--initial-branch={branch}"),
            "--",
            &root_text,
        ],
    )?;
    if let Some(store) = &store {
        std::fs::write(
            root.join(".git/objects/info/alternates"),
            object_store::alternate(store)?,
        )?;
    } else {
        pack(root, &objects, &revisions)?;
    }
    // Re-resolved HEAD under the allocation lock, and listed the refs
    // afresh. If the donor advanced, Git must find every new target in
    // the store or refuse the transaction. Never use cached ref values.
    run(
        root,
        &["update-ref", "--stdin", "-z"],
        Some(&transaction),
        None,
    )?;
    if store.is_none() {
        // Only the self-contained layout needs a full scan. The store verifies
        // every incoming pack with index-pack --strict before it becomes visible.
        // #1618: disable commit-graph alongside multiPackIndex so snapshot fsck never forks a commit-graph helper under deny process-fork.
        // #9624: match object_store::receive strict fsck policy on the store-less fallback.
        run(
            root,
            &[
                "-c",
                "core.multiPackIndex=false",
                "-c",
                "core.commitGraph=false",
                "-c",
                "fsck.zeroPaddedFilemode=warn",
                "-c",
                "fsck.missingTaggerEntry=warn",
                "-c",
                "fsck.badTimezone=warn",
                "-c",
                "fsck.gitmodulesParse=error",
                "-c",
                "fsck.gitattributesSymlink=error",
                "fsck",
                "--full",
                "--strict",
                "--no-references",
                "--no-reflogs",
                "--no-dangling",
                "--no-progress",
            ],
            None,
            None,
        )?;
    }
    if let Ok(head) = run_git_text(origin, &["symbolic-ref", "-q", "HEAD"], "read donor HEAD")
        && let Some(name) = head.strip_prefix("refs/heads/")
        && name != "HEAD"
        && transaction.contains(&format!("create refs/remotes/origin/{name}\0"))
    {
        git_in(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                &format!("refs/remotes/origin/{name}"),
            ],
        )?;
    }
    git_in(
        root,
        &["config", "--local", "remote.origin.url", &origin_text],
    )?;
    git_in(
        root,
        &[
            "config",
            "--local",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    )?;
    inherit_hub_config(origin, root)?;
    let marker = if store.is_some() {
        format!("store-v1\n{}", path(&objects)?)
    } else {
        path(&objects)?
    };
    std::fs::write(root.join(".git").join(SOURCE), marker)?;
    super::populate(root, commit, scope)
}

/// A new published tip must bring its objects along. The caller supplies
/// the session row's repository, never a path read from the sandbox.
pub(super) fn import_tip(
    root: &Path,
    origin: &Path,
    tip: &str,
    current: Option<&str>,
) -> Result<()> {
    let objects = super::super::repository_identity_path(origin)?.join("objects");
    if !names_source(root, &objects) || !is_full_object_id(tip) {
        return Err(invalid("unproven source or invalid tracking tip"));
    }
    if object_store::matches_store(root, &objects) {
        // Never import a worker-selected revision into the store. A new
        // tracking tip must already have been admitted from the donor.
        let store = object_store::for_snapshot(root, &objects)?
            .ok_or_else(|| invalid("no bound repository store"))?;
        let mut command = git_command();
        command
            .current_dir(root)
            .env("GIT_OBJECT_DIRECTORY", store)
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["cat-file", "-e", &format!("{tip}^{{commit}}")]);
        harden_command(&mut command);
        let limits = ProcessLimits {
            execution_timeout: allocation_git_timeout(),
            ..ProcessLimits::default()
        };
        let result = capture_bounded_with_limits(&mut command, "store tracking tip", None, limits)?;
        return if result.status.success() {
            Ok(())
        } else {
            Err(invalid("tracking tip is not in the repository store"))
        };
    }
    let mut revisions = format!("{tip}\n");
    if let Some(previous) = current {
        if !is_full_object_id(previous) {
            return Err(invalid("invalid previous tracking tip"));
        }
        revisions.push_str(&format!("^{previous}\n"));
    }
    pack(root, &objects, &revisions)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn donor() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git_in(cwd, &["init", "-q", "-b", "main"]).unwrap();
        git_in(
            cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-qm",
                "start",
            ],
        )
        .unwrap();
        let tip = run_git_text(cwd, &["rev-parse", "HEAD"], "fixture").unwrap();
        (dir, tip)
    }

    fn try_copy(origin: &Path, tip: &str) -> Result<std::path::PathBuf> {
        let root = origin.join(uuid::Uuid::new_v4().to_string());
        allocate(origin, &root, "session", tip, SandboxTreeScope::Full)?;
        Ok(root)
    }

    fn copy(origin: &Path, tip: &str) -> std::path::PathBuf {
        try_copy(origin, tip).unwrap()
    }

    #[test]
    fn fsck_warning_does_not_reject_a_snapshot() {
        let (dir, tip) = donor();
        let tag = format!("object {tip}\ntype commit\ntag old\n\nno tagger\n");
        let id = run(
            dir.path(),
            &["hash-object", "--literally", "-t", "tag", "-w", "--stdin"],
            Some(&tag),
            None,
        )
        .unwrap();
        git_in(dir.path(), &["update-ref", "refs/tags/old", id.trim()]).unwrap();
        let root = copy(dir.path(), &tip);
        let check = git_command()
            .current_dir(root)
            .args(["fsck", "--full"])
            .output()
            .unwrap();
        assert!(check.status.success());
        assert!(String::from_utf8_lossy(&check.stderr).contains("missingTaggerEntry"));
    }

    fn import(origin: &Path) -> Result<()> {
        let common = origin.join(".git");
        let tips = object_store::Tips::read(origin, &common)?;
        let empty = tempfile::tempdir().unwrap();
        let bare = empty.path();
        tips.init(bare)?;
        let pack = tips.plan(bare)?.unwrap();
        let (reader, writer) = std::io::pipe()?;
        std::thread::scope(|scope| {
            let receiver = scope.spawn(|| object_store::receive(bare, reader));
            let sent = pack.send(bare, &common.join("objects"), writer);
            receiver.join().unwrap()?;
            sent
        })?;
        assert!(tips.plan(bare)?.is_none());
        Ok(())
    }

    fn tree_entry_with_blob(dir: &Path, entry: &[u8], content: &str) {
        let blob = run(dir, &["hash-object", "-w", "--stdin"], Some(content), None).unwrap();
        let mut tree = entry.to_vec();
        tree.push(0);
        for pair in blob.trim().as_bytes().chunks_exact(2) {
            tree.push(u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap());
        }
        std::fs::write(dir.join("tree"), tree).unwrap();
        let id = run(
            dir,
            &["hash-object", "--literally", "-w", "-t", "tree", "tree"],
            None,
            None,
        )
        .unwrap();
        git_in(dir, &["update-ref", "refs/tags/old", id.trim()]).unwrap();
    }

    fn tree_entry(dir: &Path, entry: &[u8]) {
        tree_entry_with_blob(dir, entry, "blob");
    }

    fn commit_ref(dir: &Path, raw: &[u8]) {
        std::fs::write(dir.join("commit"), raw).unwrap();
        let id = run(
            dir,
            &["hash-object", "--literally", "-w", "-t", "commit", "commit"],
            None,
            None,
        )
        .unwrap();
        git_in(dir, &["update-ref", "refs/tags/old", id.trim()]).unwrap();
    }

    #[test]
    fn strict_store_accepts_zero_padded_modes() {
        let (dir, tip) = donor();
        tree_entry(dir.path(), b"0100644 old");
        import(dir.path()).unwrap();
        copy(dir.path(), &tip);
    }

    #[test]
    fn strict_store_refuses_dotgit() {
        let (dir, tip) = donor();
        tree_entry(dir.path(), b"100644 .git");
        let why = import(dir.path()).unwrap_err().to_string();
        assert!(
            why.contains("index-pack") && why.contains("hasDotgit"),
            "{why}"
        );
        // #9624: store-less fallback must also reject hasDotgit under fsck --strict.
        let fallback_why = try_copy(dir.path(), &tip).unwrap_err().to_string();
        assert!(
            fallback_why.contains("fsck") && fallback_why.contains("hasDotgit"),
            "{fallback_why}"
        );
    }

    #[test]
    fn strict_store_and_snapshot_admit_bad_timezone() {
        // #9624: pin badTimezone admission on both object_store::receive and store-less fsck --strict.
        let (dir, tip) = donor();
        let tree = run_git_text(dir.path(), &["rev-parse", "HEAD^{tree}"], "tree").unwrap();
        let commit = format!(
            "tree {tree}\nparent {tip}\nauthor Test <test@example.org> 1700000000 +051800\n\
             committer Test <test@example.org> 1700000000 +051800\n\nbad tz\n"
        );
        commit_ref(dir.path(), commit.as_bytes());
        import(dir.path()).unwrap();
        copy(dir.path(), &tip);
    }

    #[test]
    fn strict_store_and_snapshot_reject_fsck_diagnostic_matrix() {
        // #9624: verify parity between object_store::receive and store-less snapshot fsck --strict.
        let tree_cases: &[(&str, &[u8], &str)] = &[
            ("hasDot", b"100644 .", "blob"),
            ("hasDotdot", b"100644 ..", "blob"),
            ("fullPathname", b"100644 /abs/path", "blob"),
            (
                "gitmodulesUrl",
                b"100644 .gitmodules",
                "[submodule \"x\"]\n\tpath = x\n\turl = -u./payload\n",
            ),
            (
                "gitmodulesParse",
                b"100644 .gitmodules",
                "[submodule \"broken\n",
            ),
            ("gitattributesSymlink", b"120000 .gitattributes", "target"),
        ];
        for (diagnostic, entry, blob) in tree_cases {
            let (dir, tip) = donor();
            tree_entry_with_blob(dir.path(), entry, blob);
            let store_err = import(dir.path()).unwrap_err().to_string();
            assert!(
                store_err.contains("index-pack") && store_err.contains(diagnostic),
                "{diagnostic} store: {store_err}"
            );
            let snap_err = try_copy(dir.path(), &tip).unwrap_err().to_string();
            assert!(
                snap_err.contains("fsck") && snap_err.contains(diagnostic),
                "{diagnostic} snapshot: {snap_err}"
            );
        }

        // #9624: pin nulInCommit fail-closed rejection on both object_store::receive and store-less fsck.
        let (dir, tip) = donor();
        let tree = run_git_text(dir.path(), &["rev-parse", "HEAD^{tree}"], "tree").unwrap();
        let mut commit = format!(
            "tree {tree}\nparent {tip}\nauthor Test <test@example.org> 1700000000 +0000\n\
             committer Test <test@example.org> 1700000000 +0000\n\nhi"
        )
        .into_bytes();
        commit.push(0);
        commit.extend_from_slice(b"there\n");
        commit_ref(dir.path(), &commit);
        let store_err = import(dir.path()).unwrap_err().to_string();
        assert!(
            store_err.contains("index-pack") && store_err.contains("nulInCommit"),
            "nulInCommit store: {store_err}"
        );
        let snap_err = try_copy(dir.path(), &tip).unwrap_err().to_string();
        assert!(
            snap_err.contains("fsck") && snap_err.contains("nulInCommit"),
            "nulInCommit snapshot: {snap_err}"
        );
    }

    #[test]
    fn many_tag_warnings_fit_both_store_and_snapshot() {
        let (dir, tip) = donor();
        let dir = dir.path();
        let mut paths = String::new();
        for i in 0..1100 {
            let name = format!("old-{i}");
            std::fs::write(
                dir.join(&name),
                format!("object {tip}\ntype commit\ntag {name}\n\nno tagger\n"),
            )
            .unwrap();
            paths.push_str(&format!("{name}\n"));
        }
        let ids = run(
            dir,
            &[
                "hash-object",
                "--literally",
                "-w",
                "-t",
                "tag",
                "--stdin-paths",
            ],
            Some(&paths),
            None,
        )
        .unwrap();
        let mut refs = String::new();
        for (i, id) in ids.lines().enumerate() {
            refs.push_str(&format!("create refs/tags/old-{i} {id}\n"));
        }
        run(dir, &["update-ref", "--stdin"], Some(&refs), None).unwrap();
        let check = git_command()
            .current_dir(dir)
            .args(["fsck", "--full"])
            .output()
            .unwrap();
        assert!(check.status.success() && check.stderr.len() > 65536);
        assert_eq!(
            String::from_utf8_lossy(&check.stderr)
                .matches("missingTaggerEntry")
                .count(),
            1100
        );
        import(dir).unwrap();
        copy(dir, &tip);
    }

    #[test]
    fn published_rolling_displaces_only_conflicting_heads() {
        let (dir, tip) = donor();
        let tracking = "refs/remotes/origin/rolling/topic";
        git_in(dir.path(), &["branch", "rolling/topic"]).unwrap();
        let before = copy(dir.path(), &tip);
        assert_eq!(
            run_git_text(&before, &["rev-parse", tracking], "topic").unwrap(),
            tip
        );
        git_in(dir.path(), &["update-ref", ORIGIN_ROLLING_TRACKING, &tip]).unwrap();
        let after = copy(dir.path(), &tip);
        let listing = run(
            &after,
            &[
                "for-each-ref",
                "--format=%(refname)",
                ORIGIN_ROLLING_TRACKING,
            ],
            None,
            None,
        )
        .unwrap();
        assert_eq!(listing.trim(), ORIGIN_ROLLING_TRACKING);
    }
}
