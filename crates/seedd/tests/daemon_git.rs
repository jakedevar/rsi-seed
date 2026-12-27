//! #9525: the kernel confines the daemon's own git.
//!
//! The first test does not go through the socket, on purpose: the walk in
//! `src/repository.rs` refuses many shapes before any git runs, and a test
//! that passes because the walk refused first proves nothing about the
//! kernel. Here the daemon's own module (`src/daemon_git.rs`, compiled into
//! this test as it is) installs the hook and the scope into the kept sandbox
//! code, and the kept allocator and the kept constructor of git commands are
//! called directly. What ends each case is git's own report of the kernel's
//! denial.
//!
//! One test function for the in-process cases: the hook is installed once
//! per process and the process is bound to one home.

mod support;

#[path = "../src/daemon_git.rs"]
#[allow(dead_code)]
mod daemon_git;

#[cfg(target_os = "linux")]
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use daemon_git::Domain;
use rsi_common::types::{SandboxKind, Session, SessionProvider, SessionStatus};
use rsid_store::sandbox::git_worktree;
use rsid_store::sandbox::{AllocationPermit, SandboxAllocator};
use serde_json::{Value, json};
use support::{FENCED_CLAUDE, Instance, disk_scratch, git, repository, text};
use uuid::Uuid;

#[cfg(target_os = "linux")]
const KERNEL_DENIAL: &str = "Permission denied";
// #1618: Seatbelt kernel denials report EPERM.
#[cfg(not(target_os = "linux"))]
const KERNEL_DENIAL: &str = "Operation not permitted";

/// Every entry below `dir` (files, links and directories), for "nothing
/// was written there".
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

/// The daemon's own git, as the kept code builds it, with `args` in `cwd`.
fn daemon_git_in(cwd: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    git_worktree::git_command()
        .current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
}

// #9672: Ubuntu 24.04's git reads /dev/urandom before it can work in a repository.
#[cfg(target_os = "linux")]
#[test]
fn the_daemons_git_may_read_the_kernels_random_device() {
    let read = || {
        let mut bytes = [0_u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)
    };
    read().expect("the host has a readable random device");
    daemon_git::under_system_rules(read).expect("the confinement lets git read /dev/urandom");
}

#[cfg(target_os = "linux")]
#[test]
fn the_daemons_git_gets_nothing_else_from_the_device_directory() {
    fn write(path: &str) -> std::io::Result<()> {
        std::fs::OpenOptions::new().write(true).open(path).map(drop)
    }
    fn read(path: &str) -> std::io::Result<()> {
        std::fs::File::open(path).map(drop)
    }
    fn list(path: &str) -> std::io::Result<()> {
        std::fs::read_dir(path).map(drop)
    }
    let refused: [(fn(&str) -> std::io::Result<()>, &str); 5] = [
        (write, "/dev/urandom"),
        (read, "/dev/random"),
        (read, "/dev/zero"),
        (write, "/dev/zero"),
        (list, "/dev"),
    ];
    for (attempt, path) in refused {
        attempt(path).expect("the host itself allows it");
        let error = daemon_git::under_system_rules(|| attempt(path))
            .expect_err("the confinement refuses it");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{path}");
    }
}

#[test]
fn the_kernel_holds_the_daemons_git_whatever_the_repository_or_the_sandbox_says() {
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // Even a UUID ancestor must not trigger a worker configuration probe
    // during bare initialization or transfer (#9543).
    let parent = base.join(Uuid::new_v4().to_string());
    std::fs::create_dir(&parent).unwrap();
    let home = parent.join("home");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&home)
        .expect("home");
    // Before any kept code runs: this process is bound to a home of its own
    // (a plain build's default would be the operator's).
    rsi_common::identity::enter(Some(&home)).expect("the test home is accepted");
    // What git itself said in each case, for the reader of a failure.
    let mut said: Vec<String> = Vec::new();
    let mut note = |what: &str, text: String| {
        said.push(format!(
            "{what}: {}",
            text.trim().replace(base.to_str().unwrap(), "<base>")
        ));
    };

    // P6, the false arm: before the start-up proof has passed, the door is
    // shut and the health answer says so.
    let unproven = daemon_git::status();
    assert_eq!(unproven["kernel_confined"], false, "{unproven}");
    let shut = daemon_git::require()
        .expect_err("no proof has passed yet")
        .to_string();
    assert!(shut.contains("does not confine"), "{shut}");
    // A template directory that is a link is refused, and nothing is
    // installed by that attempt (the proof still has not passed).
    let linked_home = base.join("linked-home");
    let elsewhere = base.join("templates-elsewhere");
    for dir in [&linked_home, &elsewhere] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .expect("directory");
    }
    std::os::unix::fs::symlink(&elsewhere, linked_home.join("git-no-templates")).expect("link");
    let refused = daemon_git::install(&linked_home)
        .expect_err("a template directory that is a link must be refused");
    assert!(
        refused.contains("template directory") && refused.contains("real directory"),
        "{refused}"
    );
    assert!(daemon_git::require().is_err());
    assert_eq!(
        std::fs::read_dir(&elsewhere).expect("elsewhere").count(),
        0,
        "the refused install wrote through the link"
    );

    daemon_git::install(&home).expect("install the hook and the scope");
    // #1618: nested macOS daemon jobs cannot apply a second Seatbelt profile, so assert fail-closed startup.
    if cfg!(target_os = "macos") && !rsid_leaf::worker_fs_isolation::landlock::available() {
        let status = daemon_git::status();
        assert_eq!(status["configuration_isolated"], true, "{status}");
        assert_eq!(status["kernel_confined"], false, "{status}");
        let refused = daemon_git::require()
            .expect_err("nested Seatbelt startup must stay fail-closed")
            .to_string();
        assert!(
            refused.contains("already runs under a profile"),
            "{refused}"
        );
        return;
    }
    // The kept hardening asks the user's configuration for an ssh command
    // unless the command carries one: every command of the daemon does.
    assert!(
        git_worktree::git_command()
            .get_envs()
            .any(|(key, value)| key == "GIT_SSH_COMMAND"
                && value == Some(std::ffi::OsStr::new("false"))),
        "the daemon's git does not carry GIT_SSH_COMMAND=false"
    );
    daemon_git::require().expect("the start-up proof: a confined git is denied by the kernel");
    let status = daemon_git::status();
    assert_eq!(status["kernel_confined"], true, "{status}");
    assert_eq!(status["refused_commands"], 0, "{status}");

    let sandboxes = home.join("sandboxes");
    let allocator = SandboxAllocator::new(sandboxes.clone());
    allocator.ensure_base().expect("sandbox base");
    daemon_git::sandboxes_are_under(&sandboxes);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let allocate = |origin: &Path, confined: Option<&dyn Fn(&Path) -> std::sync::Arc<Domain>>| {
        let id = Uuid::new_v4();
        let root = sandboxes.join(id.to_string());
        std::fs::create_dir(&root).expect("the daemon makes the root");
        let permit = runtime
            .block_on(AllocationPermit::acquire(&sandboxes))
            .expect("permit");
        let run = || {
            allocator.allocate_with_permit(
                permit,
                id,
                origin,
                SandboxKind::GitWorktree,
                "HEAD",
                None,
            )
        };
        let result = match confined {
            Some(domain) => daemon_git::sync_scope(domain(&root), run),
            None => run(),
        };
        (id, root, result)
    };

    // P6 first: a git built outside any scope is not free. Its domain is the
    // worker fence canary's scratch and nothing else, so it cannot read a
    // repository, and the allocator makes nothing.
    let plain = repository(&base.join("plain"));
    let refs_before = git(&plain, &["for-each-ref"]);
    let unscoped_read = daemon_git_in(&plain, &["rev-parse", "HEAD"]).expect("it starts");
    eprintln!(
        "P6, a read of a repository outside any scope, as git reports it: {}",
        text(&unscoped_read.stderr).trim()
    );
    assert!(
        !unscoped_read.status.success(),
        "a git built outside any scope read a repository"
    );
    let (_, root, unscoped) = allocate(&plain, None);
    let unscoped = unscoped.expect_err("an allocation outside any scope");
    eprintln!("P6, allocation outside any scope: {unscoped}");
    assert_eq!(git(&plain, &["for-each-ref"]), refs_before);
    std::fs::remove_dir(&root).expect("the root is still empty");
    assert!(daemon_git::status()["unscoped_commands"].as_u64().unwrap() >= 2);
    // And the scratch it may write is writable to it: the canary's snapshots.
    let canary = home.join("worker-isolation-canary").join("proof");
    let made = daemon_git_in(&home, &["init", "-q", canary.to_str().unwrap()]).expect("it starts");
    assert!(made.status.success(), "{}", text(&made.stderr));
    std::fs::remove_dir_all(&canary).expect("the test's own scratch repository");

    // Item 2. `refs/seed` of the repository is a link into a stand-in old
    // directory. The walk is not involved. No pin should be attempted.
    let hostile = repository(&base.join("hostile"));
    let old = base.join("old-stand-in");
    std::fs::create_dir(&old).expect("stand-in");
    std::fs::write(old.join("kept"), "the old harness's\n").expect("stand-in file");
    std::os::unix::fs::symlink(&old, hostile.join(".git/refs/seed")).expect("link");
    let old_before = entries(&old);
    let hostile_refs = git(&hostile, &["for-each-ref"]);
    let prepare = |origin: &Path| {
        runtime
            .block_on(daemon_git::prepare(origin))
            .unwrap()
            .expect("small store ready")
    };
    let hostile_store = prepare(&hostile);
    assert!(hostile_store.starts_with(home.join(daemon_git::STORES)));
    let for_allocation =
        |root: &Path| Domain::for_allocation(&hostile, root).expect("the allocation's domain");
    let (_, root, result) = allocate(&hostile, Some(&for_allocation));
    result.expect("a snapshot does not access refs/seed");
    let denied = daemon_git::sync_scope(for_allocation(&root), || {
        daemon_git_in(&hostile, &["update-ref", "refs/heads/planted", "HEAD"])
    })
    .unwrap();
    note(
        "item 2, allocation cannot write even a plain donor ref",
        text(&denied.stderr),
    );
    assert!(!denied.status.success());
    assert!(text(&denied.stderr).contains(KERNEL_DENIAL));
    assert_eq!(entries(&old), old_before, "the stand-in changed");
    assert_eq!(
        std::fs::read_to_string(old.join("kept")).unwrap(),
        "the old harness's\n"
    );
    assert_eq!(git(&hostile, &["for-each-ref"]), hostile_refs);

    // The control: an ordinary repository is allocated inside the domain.
    let objects = prepare(&plain);
    assert_ne!(objects, hostile_store);
    let packs = entries(&objects);
    // A continue holding the writer lock must not block a warm launch.
    let held = std::fs::File::open(objects.parent().unwrap().parent().unwrap()).unwrap();
    held.try_lock().unwrap();
    assert_eq!(prepare(&plain), objects);
    drop(held);
    assert_eq!(prepare(&plain), objects);
    assert_eq!(entries(&objects), packs);
    let standalone = sandboxes.join(Uuid::new_v4().to_string());
    std::fs::create_dir(&standalone).unwrap();
    git(&standalone, &["init", "-q"]);
    std::fs::write(
        standalone.join(".git/seed-source"),
        plain.join(".git/objects").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    assert!(
        Domain::for_turn(&plain, &standalone)
            .unwrap()
            .objects()
            .is_none()
    );
    let for_plain =
        |root: &Path| Domain::for_allocation(&plain, root).expect("the allocation's domain");
    let (id, root, made) = allocate(&plain, Some(&for_plain));
    let made = made.expect("an ordinary repository is allocated inside the domain");
    assert_eq!(made.root, root);
    assert!(root.join("README.md").is_file(), "the tree was checked out");
    assert_eq!(git(&plain, &["for-each-ref"]), refs_before);
    assert_eq!(
        std::fs::read_to_string(root.join(".git/objects/info/alternates")).unwrap(),
        format!("{}\n", objects.display())
    );
    assert_eq!(
        std::fs::read_dir(root.join(".git/objects/pack"))
            .unwrap()
            .count(),
        0
    );
    let (_, second, result) = allocate(&plain, Some(&for_plain));
    result.unwrap();
    assert_eq!(entries(&objects), packs);
    git(&second, &["fsck", "--full"]);
    git(&root, &["fsck", "--full"]);

    // #9624: linked-worktree donor shares its common store and bind_worker fails closed on gitfile swap.
    let linked_main = repository(&base.join("linked-main"));
    let linked_other = repository(&base.join("linked-other"));
    let linked_wt = base.join("linked-wt");
    git(
        &linked_main,
        &[
            "worktree",
            "add",
            "--detach",
            linked_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    let linked_objects = prepare(&linked_wt);
    assert_eq!(prepare(&linked_main), linked_objects);
    let for_linked =
        |root: &Path| Domain::for_allocation(&linked_wt, root).expect("linked allocation domain");
    let (_, linked_root, linked_made) = allocate(&linked_wt, Some(&for_linked));
    linked_made.expect("sandbox allocated from linked worktree");
    let linked_turn = Domain::for_turn(&linked_wt, &linked_root).expect("linked turn domain");
    assert_eq!(linked_turn.objects(), Some(linked_objects.as_path()));
    linked_turn
        .bind_worker(&linked_root)
        .expect("intact linked worktree binds worker store");
    let (_, swapped_root, swapped_made) = allocate(&linked_wt, Some(&for_linked));
    swapped_made.expect("second sandbox allocated from linked worktree");
    let swapped_turn = Domain::for_turn(&linked_wt, &swapped_root).expect("swapped turn domain");
    std::fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}\n", linked_other.join(".git").display()),
    )
    .expect("swap linked worktree gitfile");
    let swapped_err = swapped_turn
        .bind_worker(&swapped_root)
        .expect_err("repointed linked worktree gitfile must fail closed")
        .to_string();
    assert!(
        swapped_err.contains("worker store binding does not match custody"),
        "{swapped_err}"
    );
    std::fs::remove_file(linked_wt.join(".git")).expect("remove linked worktree gitfile");
    let removed_err = swapped_turn
        .bind_worker(&swapped_root)
        .expect_err("removed linked worktree gitfile must fail closed")
        .to_string();
    assert!(
        removed_err.contains("worker store binding does not match custody"),
        "{removed_err}"
    );
    // #9624: replacing linked-worktree `.git` with a symlink to main `.git` must fail closed.
    std::os::unix::fs::symlink(linked_main.join(".git"), linked_wt.join(".git"))
        .expect("symlink linked worktree .git to main common .git");
    let symlink_err = swapped_turn
        .bind_worker(&swapped_root)
        .expect_err("symlinked linked worktree .git to main common dir must fail closed")
        .to_string();
    assert!(
        symlink_err.contains("worker store binding does not match custody"),
        "{symlink_err}"
    );
    // #9624: removing `.git` on a linked worktree nested inside its main checkout must fail closed.
    let nested_wt = linked_main.join("nested-wt");
    git(
        &linked_main,
        &[
            "worktree",
            "add",
            "--detach",
            nested_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    let for_nested =
        |root: &Path| Domain::for_allocation(&nested_wt, root).expect("nested allocation domain");
    let (_, nested_root, nested_made) = allocate(&nested_wt, Some(&for_nested));
    nested_made.expect("sandbox allocated from nested linked worktree");
    let nested_turn = Domain::for_turn(&nested_wt, &nested_root).expect("nested turn domain");
    assert_eq!(nested_turn.objects(), Some(linked_objects.as_path()));
    std::fs::remove_file(nested_wt.join(".git")).expect("remove nested worktree gitfile");
    let nested_err = nested_turn
        .bind_worker(&nested_root)
        .expect_err("removed nested linked worktree gitfile must not fall back to parent .git")
        .to_string();
    assert!(
        nested_err.contains("worker store binding does not match custody"),
        "{nested_err}"
    );
    // #9624: repointing `.git` to main `.git` via a regular gitfile must also fail on git_dir mismatch.
    std::fs::write(
        nested_wt.join(".git"),
        format!("gitdir: {}\n", linked_main.join(".git").display()),
    )
    .expect("repoint nested worktree gitfile to main .git");
    let repointed_common_err = nested_turn
        .bind_worker(&nested_root)
        .expect_err("repointed gitfile to main .git must fail on git_dir mismatch")
        .to_string();
    assert!(
        repointed_common_err.contains("worker store binding does not match custody"),
        "{repointed_common_err}"
    );

    // A donor advance in the gap must fail at the ref transaction. The
    // allocator is never allowed to fetch or write the missing object.
    let advancing = repository(&base.join("advancing"));
    let store = prepare(&advancing);
    let old_packs = entries(&store);
    git(&advancing, &["commit", "--allow-empty", "-qm", "unseen"]);
    let for_advance = |root: &Path| Domain::for_allocation(&advancing, root).unwrap();
    let (_, _, refused) = allocate(&advancing, Some(&for_advance));
    let why = refused.unwrap_err().to_string();
    assert!(why.contains("update-ref"), "{why}");
    assert_eq!(entries(&store), old_packs);
    assert_eq!(prepare(&advancing), store);
    let (_, retried, result) = allocate(&advancing, Some(&for_advance));
    result.unwrap();
    assert_eq!(
        git(&retried, &["rev-parse", "HEAD"]),
        git(&advancing, &["rev-parse", "HEAD"])
    );

    // The donor advances. A copy in the worker's loose objects alone
    // cannot make this tip eligible for tracking refresh.
    git(&advancing, &["commit", "--allow-empty", "-qm", "next"]);
    let next = git(&advancing, &["rev-parse", "HEAD"]);
    let loose = Path::new(".git/objects").join(&next[..2]).join(&next[2..]);
    std::fs::create_dir_all(retried.join(loose.parent().unwrap())).unwrap();
    std::fs::copy(advancing.join(&loose), retried.join(&loose)).unwrap();
    git(
        &advancing,
        &["update-ref", "refs/remotes/origin/rolling", &next],
    );
    daemon_git::turn_opened(&retried, &advancing);
    let refresh = || git_worktree::private_layout::refresh_origin_rolling(&retried);
    assert!(
        refresh()
            .unwrap_err()
            .to_string()
            .contains("not in the repository store")
    );
    prepare(&advancing);
    assert_eq!(refresh().unwrap(), Some(next));

    // Use the real producer and confined receiver. A symlink named
    // .gitmodules in a historical tree must never become visible.
    let bad = repository(&base.join("bad-pack"));
    let blob = git(&bad, &["rev-parse", "HEAD:README.md"]);
    let mut tree = b"120000 .gitmodules\0".to_vec();
    for i in (0..blob.len()).step_by(2) {
        tree.push(u8::from_str_radix(&blob[i..i + 2], 16).unwrap());
    }
    std::fs::write(bad.join("tree"), tree).unwrap();
    let id_bad = git(
        &bad,
        &["hash-object", "--literally", "-w", "-t", "tree", "tree"],
    );
    git(&bad, &["update-ref", "refs/tags/hostile", &id_bad]);
    let why = runtime
        .block_on(daemon_git::prepare(&bad))
        .unwrap_err()
        .to_string();
    assert!(
        why.contains("index-pack") && why.contains("gitmodulesSymlink"),
        "{why}"
    );
    let key = git_worktree::private_layout::object_store::key(&bad.join(".git")).unwrap();
    let packs = home
        .join(daemon_git::STORES)
        .join(key)
        .join("repo/objects/pack");
    assert!(
        !entries(&packs)
            .iter()
            .any(|path| path.extension().is_some_and(|e| e == "idx"))
    );

    // A detached, packed, SHA-256 donor with another branch and an
    // annotated tag. No tracking ref or historical blob depends on it.
    let packed = base.join("packed");
    std::fs::create_dir(&packed).unwrap();
    git(&packed, &["init", "-q", "--object-format=sha256"]);
    std::fs::write(packed.join("file"), "history").unwrap();
    git(&packed, &["add", "file"]);
    git(&packed, &["commit", "-qm", "history"]);
    git(&packed, &["tag", "-a", "v1", "-m", "version"]);
    git(&packed, &["branch", "other"]);
    git(&packed, &["update-ref", "--no-deref", "HEAD", "HEAD"]);
    std::fs::write(packed.join("file"), "current").unwrap();
    git(&packed, &["commit", "-qam", "detached"]);
    git(&packed, &["gc", "-q"]);
    let detached = git(&packed, &["rev-parse", "HEAD"]);
    prepare(&packed);
    let (_, snapshot, result) = allocate(
        &packed,
        Some(&|root| Domain::for_allocation(&packed, root).unwrap()),
    );
    result.expect("packed SHA-256 snapshot");
    std::fs::rename(&packed, base.join("unavailable")).unwrap();
    assert_eq!(git(&snapshot, &["rev-parse", "HEAD"]), detached);
    for name in ["v1:file", "origin/other:file", "HEAD^:file"] {
        assert_eq!(git(&snapshot, &["show", name]), "history");
    }
    git(&snapshot, &["fsck", "--full"]);

    // Review da6d4b66, `repo_rules_allow_seed_home_paths`: a launch
    // directory outside the home whose `.git` leads into the home (another
    // session's sandbox, by a gitfile or by a link; the home itself) gets no
    // domain in any phase. Nothing is granted, so nothing is written.
    let sandbox_refs = git(&root, &["for-each-ref"]);
    for (name, pointer, as_link) in [
        ("gitfile-into-a-sandbox", root.join(".git"), false),
        ("link-into-a-sandbox", root.join(".git"), true),
        ("gitfile-into-the-home", home.clone(), false),
    ] {
        let evil = base.join(name);
        std::fs::create_dir(&evil).expect("directory");
        if as_link {
            std::os::unix::fs::symlink(&pointer, evil.join(".git")).expect("link");
        } else {
            std::fs::write(
                evil.join(".git"),
                format!("gitdir: {}\n", pointer.display()),
            )
            .expect("gitfile");
        }
        for (phase, built) in [
            ("read", Domain::for_repository(&evil)),
            ("allocation", Domain::for_allocation(&evil, &root)),
            ("turn", Domain::for_turn(&evil, &root)),
        ] {
            let refused = built
                .err()
                .unwrap_or_else(|| panic!("{name}, {phase}: a domain was built"))
                .to_string();
            assert!(refused.contains("inside the seed home"), "{refused}");
        }
    }
    assert_eq!(git(&root, &["for-each-ref"]), sandbox_refs);

    // Review da6d4b66, `unconfined_git_worker_identity_fallback`: the kept
    // provider launch asks git in the sandbox whether a commit identity is
    // configured. That git now runs in a domain of its own and within a
    // bound. The answer is four variables when no identity is found, none
    // when one is.
    let no_identity = base.join("a-user-home-without-identity");
    std::fs::create_dir(&no_identity).expect("user home");
    let worker_env: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HOME".into(), no_identity.clone().into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ];
    let ask = || rsid_core::git_worker_identity::fallback(&root, id, &worker_env);
    let own_config = std::fs::read_to_string(root.join(".git/config")).expect("config");
    assert_eq!(
        ask().len(),
        4,
        "no identity anywhere: the fallback is added"
    );
    git(&root, &["config", "user.name", "Sandbox Worker"]);
    git(&root, &["config", "user.email", "worker@example.invalid"]);
    assert!(
        ask().is_empty(),
        "the sandbox's own configuration is readable in the question's domain"
    );
    // The reviewer's shape: an include the walk's parser missed, naming a
    // file outside the sandbox. The file sets no identity, so a git that
    // can read it answers "none configured" (four variables), as a git
    // without a domain does here. The question's git is denied the file,
    // ends with an error, and the kept code then adds nothing: none.
    let identity_outside = base.join("identity-outside.gitconfig");
    std::fs::write(&identity_outside, "[planted]\n\tmarker = followed\n")
        .expect("outside configuration");
    std::fs::write(
        root.join(".git/config"),
        format!(
            "{own_config}[include] ; \"]\n\tpath = {}\n",
            identity_outside.display()
        ),
    )
    .expect("config");
    assert_eq!(
        git(&root, &["config", "--get", "planted.marker"]),
        "followed",
        "the control: a git without a domain follows the include"
    );
    assert!(
        ask().is_empty(),
        "the question's git read an include outside the sandbox"
    );
    // An include that names a FIFO inside the sandbox never ends; the
    // question does, and adds nothing.
    let fifo = root.join(".git/never");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("fifo");
    std::fs::write(
        root.join(".git/config"),
        format!("{own_config}[include]\n\tpath = {}\n", fifo.display()),
    )
    .expect("config");
    let asked = Instant::now();
    let answer = ask();
    assert!(
        asked.elapsed() < Duration::from_secs(20),
        "the question was not bounded: {:?}",
        asked.elapsed()
    );
    assert!(
        answer.is_empty(),
        "a question that ran out of time adds nothing"
    );
    std::fs::remove_file(&fifo).expect("the test's own fifo");
    std::fs::write(root.join(".git/config"), &own_config).expect("config");
    let status = daemon_git::status();
    assert!(
        status["identity_commands"].as_u64().unwrap() >= 4,
        "{status}"
    );
    assert_eq!(status["refused_commands"], 0, "{status}");

    // An object alternate outside the repository (the base admitted one
    // outside the old harness): the allocation's git cannot read it.
    let donor = repository(&base.join("donor"));
    let borrower = base.join("borrower");
    git(
        &base,
        &[
            "clone",
            "-q",
            "--shared",
            donor.to_str().unwrap(),
            borrower.to_str().unwrap(),
        ],
    );
    let borrower_refs = git(&borrower, &["for-each-ref"]);
    assert!(
        runtime.block_on(daemon_git::prepare(&borrower)).is_err(),
        "a store must not follow external donor alternates"
    );
    let for_borrower =
        |root: &Path| Domain::for_allocation(&borrower, root).expect("the allocation's domain");
    let (_, borrower_root, refused) = allocate(&borrower, Some(&for_borrower));
    let refused = refused
        .expect_err("a repository whose objects lie outside it is not allocated")
        .to_string();
    note(
        "an alternate outside the repository, the allocator",
        refused,
    );
    let read = daemon_git::sync_scope(
        Domain::for_repository(&borrower).expect("the read's domain"),
        || daemon_git_in(&borrower, &["cat-file", "-e", "HEAD^{commit}"]),
    )
    .expect("a confined git starts");
    note(
        "an alternate outside the repository, git",
        text(&read.stderr),
    );
    assert!(
        text(&read.stderr).contains(KERNEL_DENIAL),
        "{}",
        text(&read.stderr)
    );
    assert!(!read.status.success(), "the borrowed commit was read");
    assert_eq!(git(&borrower, &["for-each-ref"]), borrower_refs);
    std::fs::remove_dir(&borrower_root).expect("no sandbox is left: the root is still empty");

    // Item 3. The sandbox as a fenced agent could leave it between turns.
    let outside = base.join("outside");
    std::fs::create_dir(&outside).expect("outside");
    let script = root.join("planted.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho ran > {}/script\n", outside.display()),
    )
    .expect("script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let turn = || Domain::for_turn(&plain, &root).expect("the turn's domain");
    // The loader is executable, but even an explicit, single-word
    // fsmonitor override (no shell) hits the process filter before exec.
    let loader = daemon_git::check_execution_rules(&plain, &root);
    let forced = daemon_git::sync_scope(turn(), || {
        daemon_git_in(
            &root,
            &[
                "-c",
                &format!("core.fsmonitor={}", loader.display()),
                "status",
                "--porcelain",
            ],
        )
    })
    .unwrap();
    assert!(
        text(&forced.stderr).contains("Operation not permitted"),
        "{}",
        text(&forced.stderr)
    );
    for url in [
        "file:///unreachable",
        "ext::sh",
        "ssh://host.invalid/repository",
    ] {
        let result =
            daemon_git::sync_scope(turn(), || daemon_git_in(&root, &["ls-remote", url])).unwrap();
        assert!(
            !result.status.success() && text(&result.stderr).contains("not allowed"),
            "{}",
            text(&result.stderr)
        );
    }
    git(&root, &["config", "alias.planted", "!touch ran-alias"]);
    let alias = daemon_git::sync_scope(turn(), || daemon_git_in(&root, &["planted"])).unwrap();
    assert!(!alias.status.success() && !root.join("ran-alias").exists());
    // (a) The hook pins fsmonitor even on a raw constructor.
    git(
        &root,
        &[
            "config",
            "core.fsmonitor",
            &format!(
                "echo ran > {}/inline; echo ran > {}/inline-in-the-sandbox; false",
                outside.display(),
                root.display()
            ),
        ],
    );
    let inline =
        daemon_git::sync_scope(turn(), || daemon_git_in(&root, &["status", "--porcelain"]))
            .expect("a confined git starts");
    note("item 3a, an inline command", text(&inline.stderr));
    assert!(inline.status.success(), "{}", text(&inline.stderr));
    assert!(inline.stderr.is_empty(), "{}", text(&inline.stderr));
    assert!(
        !outside.join("inline").exists(),
        "the inline command wrote outside"
    );
    assert!(
        !root.join("inline-in-the-sandbox").exists(),
        "the inline command started: a shell was executable in the turn's domain"
    );
    // No transport can run, regardless of core.sshCommand.
    git(
        &root,
        &[
            "config",
            "core.sshCommand",
            &format!("echo ran > {}/ssh; false", outside.display()),
        ],
    );
    let ssh = daemon_git::sync_scope(turn(), || {
        daemon_git_in(&root, &["ls-remote", "ssh://host.invalid/repository"])
    })
    .expect("a confined git starts");
    note("an ssh remote on a turn", text(&ssh.stderr));
    assert!(
        text(&ssh.stderr).contains("transport 'ssh' not allowed"),
        "{}",
        text(&ssh.stderr)
    );
    assert!(!ssh.status.success(), "an ssh remote was reached");
    assert!(!outside.join("ssh").exists(), "the ssh command ran");
    // (b) a program from the sandbox: it cannot be executed (P2).
    git(
        &root,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    let program = daemon_git::sync_scope(turn(), || {
        daemon_git_in(
            &root,
            &[
                "-c",
                &format!("core.fsmonitor={}", script.display()),
                "status",
                "--porcelain",
            ],
        )
    })
    .expect("a confined git starts");
    note("item 3b, a program from the sandbox", text(&program.stderr));
    assert!(
        text(&program.stderr).contains("Operation not permitted"),
        "{}",
        text(&program.stderr)
    );
    assert!(
        !outside.join("script").exists(),
        "a program from the sandbox ran"
    );
    // (c) a `refs` link out of the sandbox: the write through it is denied.
    std::os::unix::fs::symlink(&outside, root.join(".git/refs/planted")).expect("link");
    let linked = daemon_git::sync_scope(turn(), || {
        daemon_git_in(&root, &["update-ref", "refs/planted/x", "HEAD"])
    })
    .expect("a confined git starts");
    note(
        "item 3c, a refs link out of the sandbox",
        text(&linked.stderr),
    );
    assert!(!linked.status.success());
    assert!(
        text(&linked.stderr).contains(KERNEL_DENIAL),
        "{}",
        text(&linked.stderr)
    );
    // (d) the launch repository is readable on a turn and not writable.
    let repository_write = daemon_git::sync_scope(turn(), || {
        daemon_git_in(&plain, &["update-ref", "refs/heads/planted", "HEAD"])
    })
    .expect("a confined git starts");
    note(
        "item 3d, a write into the launch repository on a turn",
        text(&repository_write.stderr),
    );
    assert!(text(&repository_write.stderr).contains(KERNEL_DENIAL));
    // (f) the sandbox's index is a link to a file outside it (the shape of
    // the masked run): the read through it is denied.
    let index = root.join(".git/index");
    let index_elsewhere = base.join("index-elsewhere");
    std::fs::rename(&index, &index_elsewhere).expect("move the index");
    std::os::unix::fs::symlink(&index_elsewhere, &index).expect("link");
    let through = daemon_git::sync_scope(turn(), || daemon_git_in(&root, &["ls-files", "--stage"]))
        .expect("a confined git starts");
    note(
        "item 3f, the index linked out of the sandbox",
        text(&through.stderr),
    );
    assert!(
        !through.status.success(),
        "the index was read through the link"
    );
    assert!(
        text(&through.stderr).contains(KERNEL_DENIAL),
        "{}",
        text(&through.stderr)
    );
    std::fs::remove_file(&index).expect("unlink");
    std::fs::rename(&index_elsewhere, &index).expect("the index back");
    assert_eq!(
        entries(&outside),
        Vec::<PathBuf>::new(),
        "something was written outside"
    );
    // (e) with all of that in place the kept read of the sandbox's head, the
    // one custody records, still answers: its hardening probes run on the
    // confined thread and the read itself in the domain.
    std::fs::remove_file(root.join(".git/refs/planted")).expect("unlink");
    let head = daemon_git::sync_scope(turn(), || git_worktree::observe_head_bounded(&root))
        .expect("the kept read of HEAD inside the turn's domain");
    assert_eq!(head, git(&plain, &["rev-parse", "HEAD"]));
    assert_eq!(
        entries(&outside),
        Vec::<PathBuf>::new(),
        "something was written outside"
    );

    // Review 007d3439 of #9525 (`sandbox_scope_err_runs_unscoped`): when
    // TURNS names an origin for which `Domain::for_turn` returns Err (for
    // instance, an origin pointing inside the seed home), `sandbox_scope`
    // returns without invoking `work()`, so `refresh_origin_rolling` returns
    // `Ok(None)` and `unscoped_commands` does not increment.
    let unscoped_before = daemon_git::status()["unscoped_commands"].as_u64().unwrap();
    daemon_git::turn_opened(&root, &home);
    let refreshed = git_worktree::private_layout::refresh_origin_rolling(&root)
        .expect("refresh_origin_rolling returns Ok(None) when turn domain fails");
    assert_eq!(refreshed, None);
    assert_eq!(
        daemon_git::status()["unscoped_commands"].as_u64().unwrap(),
        unscoped_before,
        "sandbox_scope must not run unscoped when Domain::for_turn fails"
    );
    daemon_git::turn_opened(&root, &plain);

    // Review ec482ebf of #9521 (`daemon_git_isolation_missing_tests...`):
    // a user configuration that names a hooks path, a rewrite rule, a
    // filter and a template directory is not read by the daemon's git.
    let user = base.join("user-home");
    std::fs::create_dir_all(user.join(".config/git")).expect("user home");
    let planted = format!(
        "[core]\n\thooksPath = {0}/hooks\n[url \"{0}/\"]\n\tinsteadOf = https://\n[filter \"planted\"]\n\tsmudge = {0}/filter\n[init]\n\ttemplateDir = {0}/templates\n",
        outside.display()
    );
    std::fs::write(user.join(".gitconfig"), &planted).expect("user config");
    std::fs::write(user.join(".config/git/config"), &planted).expect("user config");
    std::fs::write(user.join(".config/git/attributes"), "* filter=planted\n").expect("attributes");
    let listed = daemon_git::sync_scope(turn(), || {
        git_worktree::git_command()
            .current_dir(&root)
            .env("HOME", &user)
            .args(["config", "--list", "--show-origin"])
            .output()
    })
    .expect("a confined git starts");
    let listed = text(&listed.stdout);
    assert!(
        !listed.contains("user-home") && !listed.contains("insteadof"),
        "{listed}"
    );
    let attribute = daemon_git::sync_scope(turn(), || {
        git_worktree::git_command()
            .current_dir(&root)
            .env("HOME", &user)
            .args(["check-attr", "filter", "README.md"])
            .output()
    })
    .expect("a confined git starts");
    assert!(
        text(&attribute.stdout).contains("unspecified"),
        "{}",
        text(&attribute.stdout)
    );

    let status = daemon_git::status();
    eprintln!("health, daemon_git: {status}");
    eprintln!("what git said, case by case:\n{}", said.join("\n"));
    assert_eq!(status["kernel_confined"], true);
    assert!(
        status["confined_commands"].as_u64().unwrap() > 10,
        "{status}"
    );
}

fn launch_params(query: &str, working_dir: &Path) -> Value {
    json!({
        "query": query,
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "tags": ["seed-test"],
    })
}

fn settled(client: &mut support::Client, session_id: Uuid, turns: u32) -> Session {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let session: Session = client.read("GetSession", json!({ "session_id": session_id }));
        if session.status == SessionStatus::Completed && session.num_turns.unwrap_or(0) >= turns {
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "the turn did not settle: {session:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Through the socket, on the built daemon: the health answer says the
/// daemon's git is kernel-confined only after the start-up proof, a launch
/// and a continued turn ran every git inside a domain (none refused), and a
/// sandbox whose configuration names programs, as a fenced agent could have
/// left it, is continued harmlessly: nothing is written outside it.
#[test]
fn the_health_answer_counts_confined_git_and_a_shaped_sandbox_is_continued_harmlessly() {
    if support::skip_if_already_seatbelt_confined(
        "the_health_answer_counts_confined_git_and_a_shaped_sandbox_is_continued_harmlessly",
    ) {
        return;
    }
    #[derive(serde::Deserialize)]
    struct Launched {
        session_id: Uuid,
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let mut client = one.client();
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["daemon_git"]["kernel_confined"], true, "{health}");
    assert_eq!(
        health["daemon_git"]["configuration_isolated"], true,
        "{health}"
    );
    assert_eq!(health["daemon_git"]["confined_commands"], 0, "{health}");

    // Incomplete histories and unknown reference storage fail before a
    // process can request missing objects from a transport.
    for (shape, setting) in [
        ("partial", Some(("remote.origin.promisor", "true"))),
        ("reftable", Some(("extensions.refStorage", "reftable"))),
        ("shallow", None),
    ] {
        let repo = repository(&base.join(shape));
        if let Some((key, value)) = setting {
            git(&repo, &["config", key, value]);
        } else {
            std::fs::write(
                repo.join(".git/shallow"),
                format!("{}\n", git(&repo, &["rev-parse", "HEAD"])),
            )
            .unwrap();
        }
        let denied = client
            .call("LaunchSession", launch_params("refuse", &repo))
            .expect_err(shape);
        assert_eq!(denied.data.unwrap()["code"], "repository_shape_refused");
    }
    let ordinary = repository(&base.join("ordinary"));
    // Review da6d4b66, `origin_refresh_unscoped_regression`: the launch
    // repository tracks a published tip; the kept provider launch carries
    // it into the sandbox before each turn, after the turn's scope ended.
    const TRACKING: &str = "refs/remotes/origin/rolling";
    git(&ordinary, &["update-ref", TRACKING, "HEAD"]);
    let first_tip = git(&ordinary, &["rev-parse", TRACKING]);
    let launched: Launched = client.read("LaunchSession", launch_params("say pong", &ordinary));
    let session = settled(&mut client, launched.session_id, 1);
    let root = session.sandbox_root.clone().expect("a sandbox");
    assert_eq!(
        git(&root, &["rev-parse", TRACKING]),
        first_tip,
        "the sandbox's origin/rolling was not refreshed on the launch"
    );
    git(
        &ordinary,
        &["commit", "-q", "--allow-empty", "-m", "published"],
    );
    git(&ordinary, &["update-ref", TRACKING, "HEAD"]);
    let second_tip = git(&ordinary, &["rev-parse", TRACKING]);
    assert_ne!(second_tip, first_tip);
    let after_launch = client.call("GetHealthStatus", Value::Null).expect("health");
    assert!(
        after_launch["daemon_git"]["confined_commands"]
            .as_u64()
            .unwrap()
            > 0,
        "{after_launch}"
    );
    assert_eq!(
        after_launch["daemon_git"]["refused_commands"], 0,
        "{after_launch}"
    );

    // Between turns: programs named in the sandbox's own configuration.
    let outside = base.join("outside");
    std::fs::create_dir(&outside).expect("outside");
    let inline = format!("echo ran > {}/inline; false", outside.display());
    for key in [
        "core.fsmonitor",
        "core.sshCommand",
        "core.pager",
        "diff.external",
    ] {
        git(&root, &["config", key, &inline]);
    }
    let continued = client.call(
        "ContinueSession",
        json!({ "session_id": launched.session_id, "query": "say pong again", "idempotency_key": "turn-2" }),
    );
    eprintln!("item 3, through the socket: ContinueSession => {continued:?}");
    // Which of the two: it proceeds. The turn is accepted, runs and settles
    // (a refusal here fails the test and prints itself), and nothing is
    // written outside the sandbox.
    continued.expect("a sandbox whose configuration names programs is continued");
    settled(&mut client, launched.session_id, 2);
    assert_eq!(
        git(&root, &["rev-parse", TRACKING]),
        second_tip,
        "the sandbox's origin/rolling was not refreshed on the continued turn"
    );
    assert_eq!(
        std::fs::read_dir(&outside).expect("outside").count(),
        0,
        "a program configured in the sandbox wrote outside it"
    );
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    eprintln!("health after the continued turn: {}", health["daemon_git"]);
    assert_eq!(health["daemon_git"]["kernel_confined"], true, "{health}");
    assert_eq!(health["daemon_git"]["refused_commands"], 0, "{health}");
    // The provider launch's identity question ran confined on both turns.
    assert!(
        health["daemon_git"]["identity_commands"].as_u64().unwrap() >= 4,
        "{health}"
    );

    // #9624: end-to-end linked worktree donor launch succeeds through bind_worker gitfile check.
    let ordinary_linked = base.join("ordinary-linked");
    git(
        &ordinary,
        &[
            "worktree",
            "add",
            "--detach",
            ordinary_linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    let linked_launched: Launched = client.read(
        "LaunchSession",
        launch_params("say pong from linked", &ordinary_linked),
    );
    let linked_session = settled(&mut client, linked_launched.session_id, 1);
    assert!(
        linked_session.sandbox_root.is_some(),
        "linked worktree launch must receive a sandbox"
    );

    // Review da6d4b66, `parse_config_comment_quote_bypass`: a quote and a
    // bracket in a comment behind a section header no longer hide the
    // section from the walk.
    let smuggled = repository(&base.join("smuggled-include"));
    let config = smuggled.join(".git/config");
    let own = std::fs::read_to_string(&config).expect("config");
    std::fs::write(
        &config,
        format!("{own}[include] ; \"]\n\tpath = /dev/null\n"),
    )
    .expect("config");
    let refused = client
        .call("LaunchSession", launch_params("say pong", &smuggled))
        .expect_err("an include behind a comment is still an include");
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "repository_shape_refused",
        "{refused:?}"
    );
    one.stop();
}

/// P6 through the socket, the false arm (no second kernel is needed): the
/// first `git` on this daemon's `PATH` is a script. To run it a shell would
/// have to be executable, and nothing but git and its loader
/// is, so the start-up proof cannot pass. The daemon serves, says so, and
/// refuses the launch that needs git, typed, with nothing made; there is no
/// unconfined git to fall back on.
#[test]
fn a_daemon_whose_git_cannot_be_confined_says_so_and_refuses_the_launch() {
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "unconfinable");
    daemon.stop();
    let wrapper = daemon.bin.join("git");
    std::fs::write(&wrapper, "#!/bin/sh\nexec /usr/bin/git \"$@\"\n").expect("wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("mode");
    daemon.spawn();
    let mut client = daemon.client();
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["daemon_git"]["kernel_confined"], false, "{health}");

    let ordinary = repository(&base.join("ordinary"));
    let refs = git(&ordinary, &["for-each-ref"]);
    let refused = client
        .call("LaunchSession", launch_params("say pong", &ordinary))
        .expect_err("a launch that needs git, on a daemon whose git is not confined");
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "daemon_git_unconfined",
        "{refused:?}"
    );
    assert_eq!(
        git(&ordinary, &["for-each-ref"]),
        refs,
        "the repository changed"
    );
    let sandboxes = std::fs::read_dir(daemon.home.join("sandboxes"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(sandboxes, 0, "a sandbox was made");
    daemon.stop();

    // Review 007d3439 (`git_programs_unbounded_paths`): even a real ELF `git`
    // copied outside SYSTEM_TREES onto the daemon's PATH must be refused (never
    // granted execute rights or `kernel_confined: true`).
    std::fs::remove_file(&wrapper).expect("remove script wrapper");
    std::fs::copy("/usr/bin/git", &wrapper).expect("copy ELF git outside SYSTEM_TREES");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("mode");
    daemon.spawn();
    let mut client = daemon.client();
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["daemon_git"]["kernel_confined"], false, "{health}");
    let refused = client
        .call("LaunchSession", launch_params("say pong", &ordinary))
        .expect_err("a launch on a daemon whose git is an ELF outside SYSTEM_TREES");
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "daemon_git_unconfined",
        "{refused:?}"
    );
    daemon.stop();
}
