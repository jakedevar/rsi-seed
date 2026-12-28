//! #9521, repair round (review 6d777bc2): what the daemon refuses before it
//! makes or writes anything, on the built binary.
//!
//! - A launch whose directory is outside the old harness's property while its
//!   repository is inside it (`sandbox_git_dir_writes_old_harness`).
//! - A sandbox base that leaves the seed home (`sandbox_base_escapes_seed_home`).
//! - A daemon started inside its own worker slice
//!   (`fence_abi_floor_and_peer_screen_self_cgroup`).

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{Session, SessionProvider, SessionStatus};
use serde_json::{Value, json};
use support::{
    FENCED_CLAUDE, Instance, disk_scratch, git, repository, run_until_exit, scratch, seedd_command,
    text,
};
use uuid::Uuid;

fn launch_params(query: &str, working_dir: &Path) -> Value {
    json!({
        "query": query,
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "tags": ["seed-test"],
    })
}

/// Every file below `dir`, for "nothing was written there".
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// The blocker. A stand-in old checkout (a repository inside a directory
/// that holds an old home's marker) is reached five ways from a directory
/// outside it. Before the fix the launch went ahead and the allocator wrote
/// `refs/seed/sources/<session>` into the old repository.
#[test]
fn a_launch_whose_repository_is_kept_in_the_old_harness_is_refused_before_anything_is_written() {
    if support::skip_if_already_seatbelt_confined(
        "a_launch_whose_repository_is_kept_in_the_old_harness_is_refused_before_anything_is_written",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let mut client = one.client();

    // The stand-in old checkout.
    let old_home = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(&old_home).expect("old home");
    std::fs::write(old_home.join(["rsi", ".db"].concat()), b"").expect("marker");
    let old = repository(&old_home.join("checkout"));
    let old_git = old.join(".git");

    // 1. A linked worktree of it, placed outside.
    let linked = base.join("linked-worktree");
    git(
        &old,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "outside",
            linked.to_str().expect("utf-8"),
        ],
    );
    // 2. A directory whose `.git` is a gitfile naming it.
    let gitfile = base.join("gitfile");
    std::fs::create_dir_all(&gitfile).expect("gitfile dir");
    std::fs::write(
        gitfile.join(".git"),
        format!("gitdir: {}\n", old_git.display()),
    )
    .expect("gitfile");
    // 3. A directory whose `.git` is a link to it.
    let link = base.join("link");
    std::fs::create_dir_all(&link).expect("link dir");
    std::os::unix::fs::symlink(&old_git, link.join(".git")).expect("link");
    // 4. A repository of its own whose `refs/seed` is a link into it.
    let refs_linked = repository(&base.join("refs-linked"));
    let planted = old_git.join("planted");
    std::fs::create_dir_all(&planted).expect("planted");
    std::os::unix::fs::symlink(&planted, refs_linked.join(".git/refs/seed")).expect("refs link");
    // 5. A repository of its own that borrows its objects (`alternates`).
    let borrower = base.join("borrower");
    git(
        &base,
        &[
            "clone",
            "-q",
            "-s",
            old.to_str().expect("utf-8"),
            borrower.to_str().expect("utf-8"),
        ],
    );

    let refs_before = git(&old, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let files_before = files(&old_git);
    let mut went_ahead = Vec::new();
    for (shape, dir) in [
        ("a linked worktree", &linked),
        ("a gitfile", &gitfile),
        ("a link at .git", &link),
        ("a linked refs directory", &refs_linked),
        ("borrowed objects", &borrower),
    ] {
        match client.call("LaunchSession", launch_params("say pong", dir)) {
            Ok(result) => went_ahead.push(format!("{shape}: launched {result}")),
            Err(refused) => {
                let code = refused.data.as_ref().map(|data| data["code"].clone());
                if refused.code != INVALID_PARAMS
                    || code != Some(json!("working_dir_is_old_harness_property"))
                {
                    went_ahead.push(format!("{shape}: refused otherwise: {}", refused.message));
                }
            }
        }
    }
    assert!(
        went_ahead.is_empty(),
        "not refused as the old harness's property:\n{}\nrefs of the old repository now:\n{}\nfiles under its planted directory: {:?}",
        went_ahead.join("\n"),
        git(&old, &["for-each-ref", "--format=%(refname)"]),
        files(&planted),
    );
    // Nothing was written: no ref, no file, no sandbox, no row.
    assert_eq!(
        git(&old, &["for-each-ref", "--format=%(refname) %(objectname)"]),
        refs_before,
        "the old repository gained or lost a ref"
    );
    assert_eq!(
        files(&old_git),
        files_before,
        "the old git directory changed"
    );
    assert_eq!(
        std::fs::read_dir(one.home.join("sandboxes"))
            .expect("sandbox base")
            .count(),
        0,
        "a refused launch left a sandbox"
    );
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(
        sessions.is_empty(),
        "a refused launch left a row: {sessions:?}"
    );

    // The control: an ordinary repository still launches, fenced, and settles.
    let ordinary = repository(&base.join("ordinary"));
    #[derive(serde::Deserialize)]
    struct Launched {
        session_id: Uuid,
    }
    let launched: Launched = client.read("LaunchSession", launch_params("say pong", &ordinary));
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let session: Session =
            client.read("GetSession", json!({ "session_id": launched.session_id }));
        if session.status == SessionStatus::Completed {
            assert!(session.sandbox_root.is_some(), "{session:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the ordinary launch did not settle: {session:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(
        health["worker_fs_isolation"]["confined_launches"], 1,
        "{health}"
    );
    assert!(one.stop().success());
}

/// W2. The sandbox base is the kept resolver's (`SEED_SANDBOX_BASE`); one
/// that leaves the seed home by `..` or through a link is refused at start,
/// before a directory is made or its mode changed.
#[test]
fn a_sandbox_base_that_leaves_the_seed_home_is_refused_before_anything_is_made() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");

    // By `..`.
    let home = base.join("dotdot").join("seed-home");
    let outside = base.join("dotdot").join("outside");
    let run = run_until_exit(
        seedd_command("/usr/bin:/bin")
            .args(["--home", home.to_str().expect("utf-8")])
            .env(
                "SEED_SANDBOX_BASE",
                home.join("..").join("outside").to_str().expect("utf-8"),
            ),
        Duration::from_secs(15),
    )
    .expect("a daemon whose sandbox base leaves its home must not start");
    let stderr = text(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(stderr.contains("sandbox base"), "{stderr}");
    assert!(!outside.exists(), "the base outside the home was made");

    // Through a link at the default place.
    let home = base.join("linked").join("seed-home");
    let target = base.join("linked").join("target");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&target).expect("target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::os::unix::fs::symlink(&target, home.join("sandboxes")).expect("link");
    let run = run_until_exit(
        seedd_command("/usr/bin:/bin").args(["--home", home.to_str().expect("utf-8")]),
        Duration::from_secs(15),
    )
    .expect("a daemon whose sandbox base is a link must not start");
    let stderr = text(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(stderr.contains("sandbox base"), "{stderr}");
    assert_eq!(
        std::fs::metadata(&target)
            .expect("target")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "the directory behind the link had its mode changed"
    );
    assert_eq!(std::fs::read_dir(&target).expect("target").count(), 0);
}

/// W1, second half. A daemon that finds itself inside the seed's worker slice
/// would take every peer of its socket for the operator (the kept peer
/// screen compares a peer with the daemon's own placement), so it refuses to
/// start there. The test gives the daemon that view of its own cgroup.
// #1623: Linux-only /proc/self/cgroup bind-mount test; macOS has no /proc cgroups.
#[cfg(target_os = "linux")]
#[test]
fn a_daemon_inside_its_own_worker_slice_refuses_to_start() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let home = base.join("seed-home");
    let own = std::fs::read_to_string("/proc/self/cgroup").expect("own cgroup");
    let inside = format!(
        "{}/{}/{}/{}{}-{}.scope\n",
        own.trim_end(),
        rsi_common::identity::SLICE_PARENT,
        rsi_common::identity::SLICE_WORKERS,
        rsi_common::identity::WORKER_UNIT_PREFIX,
        Uuid::nil(),
        Uuid::nil(),
    );
    let mut command = seedd_command("/usr/bin:/bin");
    command.args(["--home", home.to_str().expect("utf-8")]);
    support::isolate::isolate_with(&mut command, &base, false, Some(&inside))
        .expect("the private namespace");
    let run = run_until_exit(&mut command, Duration::from_secs(15))
        .expect("a daemon inside its worker slice must not start");
    let stderr = text(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(stderr.contains("worker slice"), "{stderr}");
    assert!(!home.join("daemon.sock").exists(), "it listened: {stderr}");
}

/// Round 3 (review b1ee156d, `repository_reftable_writes_old_harness` and its
/// warnings). The walk before the allocator admits only a repository of the
/// kind it was written for; what it does not understand is refused, not
/// passed. Before the fix the reftable shapes, the unknown extension, the
/// include, the hooks path and the first of two origins all launched.
#[test]
fn a_repository_of_a_kind_the_walk_does_not_know_is_refused_before_anything_is_written() {
    if support::skip_if_already_seatbelt_confined(
        "a_repository_of_a_kind_the_walk_does_not_know_is_refused_before_anything_is_written",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let mut client = one.client();

    let old_home = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(old_home.join("hooks")).expect("old home");
    std::fs::write(old_home.join(["rsi", ".db"].concat()), b"").expect("marker");
    let old = repository(&old_home.join("checkout"));

    const SHAPE: &str = "repository_shape_refused";
    const FOREIGN: &str = "working_dir_is_old_harness_property";
    let mut cases: Vec<(&str, PathBuf, &[&str])> = Vec::new();

    // Reference storage other than loose files: plain, and with its
    // directory linked into the old harness (the blocker of round 2).
    let reftable = base.join("reftable");
    std::fs::create_dir_all(&reftable).expect("dir");
    git(&reftable, &["init", "-q", "--ref-format=reftable"]);
    std::fs::write(reftable.join("README.md"), "x\n").expect("file");
    git(&reftable, &["add", "README.md"]);
    git(&reftable, &["commit", "-q", "-m", "first commit"]);
    cases.push(("reftable storage", reftable.clone(), &[SHAPE]));
    let linked_reftable = base.join("reftable-linked");
    git(
        &base,
        &[
            "clone",
            "-q",
            "--ref-format=reftable",
            reftable.to_str().expect("utf-8"),
            linked_reftable.to_str().expect("utf-8"),
        ],
    );
    let planted_tables = old_home.join("planted-reftable");
    std::fs::rename(linked_reftable.join(".git/reftable"), &planted_tables).expect("move tables");
    std::os::unix::fs::symlink(&planted_tables, linked_reftable.join(".git/reftable"))
        .expect("link tables");
    cases.push((
        "reftable storage linked into the old harness",
        linked_reftable,
        &[SHAPE, FOREIGN],
    ));

    // All local values, including the first of multiple remotes, are checked.
    let shape = &[SHAPE][..];
    let foreign = &[FOREIGN][..];
    for (name, settings, expected) in [
        ("extension", "[extensions] seedunknown = true", shape),
        ("include", "[include] path = {old}/gitconfig", foreign),
        (
            "escaped-backslash",
            "[test]\n value = ends\\\\\n[include]\n path = extra.inc",
            shape,
        ),
        ("hooks", "[core] hooksPath = {old}/hooks", foreign),
        (
            "origins",
            "[remote \"origin\"]\n url = {old}/checkout\n url = https://example.invalid/x.git",
            foreign,
        ),
        (
            "rewritten",
            "[url \"{old}/checkout/\"] insteadOf = https://example.invalid/",
            foreign,
        ),
    ] {
        let dir = repository(&base.join(name));
        std::fs::write(
            dir.join(".git/config"),
            settings.replace("{old}", old_home.to_str().unwrap()),
        )
        .unwrap();
        cases.push((name, dir, expected));
    }

    // A loose-object directory linked into the old harness.
    let objects = repository(&base.join("objects-linked"));
    let fan_out = std::fs::read_dir(objects.join(".git/objects"))
        .expect("objects")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.file_name().is_some_and(|name| name.len() == 2))
        .expect("a loose object directory");
    let planted_objects = old_home.join("planted-objects");
    std::fs::rename(&fan_out, &planted_objects).expect("move objects");
    std::os::unix::fs::symlink(&planted_objects, &fan_out).expect("link objects");
    cases.push((
        "a linked loose-object directory",
        objects,
        &[SHAPE, FOREIGN],
    ));

    // A link at `.git` that leads to a gitfile, and a `.git` that is no repository.
    let link_to_gitfile = base.join("link-to-gitfile");
    std::fs::create_dir_all(link_to_gitfile.join("inner")).expect("dir");
    std::fs::write(
        link_to_gitfile.join("inner/pointer"),
        format!("gitdir: {}\n", old.join(".git").display()),
    )
    .expect("gitfile");
    std::os::unix::fs::symlink(
        link_to_gitfile.join("inner/pointer"),
        link_to_gitfile.join(".git"),
    )
    .expect("link");
    cases.push((
        "a link at .git that leads to a gitfile",
        link_to_gitfile,
        &[SHAPE, FOREIGN],
    ));
    let decoy = repository(&base.join("decoy-parent")).join("inner");
    std::fs::create_dir_all(decoy.join(".git/objects")).expect("decoy");
    cases.push(("a .git that is no repository", decoy, &[SHAPE]));

    let files_before = files(&old_home);
    let mut wrong = Vec::new();
    for (name, dir, expected) in &cases {
        match client.call("LaunchSession", launch_params("say pong", dir)) {
            Ok(result) => wrong.push(format!("{name}: launched {result}")),
            Err(refused) => {
                let code = refused
                    .data
                    .as_ref()
                    .and_then(|data| data["code"].as_str())
                    .unwrap_or_default()
                    .to_string();
                if refused.code != INVALID_PARAMS || !expected.contains(&code.as_str()) {
                    wrong.push(format!("{name}: refused otherwise: {}", refused.message));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "not refused as expected:\n{}\nfiles of the old home now: {:#?}",
        wrong.join("\n"),
        files(&old_home),
    );
    assert_eq!(
        files(&old_home),
        files_before,
        "the old home gained or lost a file"
    );
    assert_eq!(
        std::fs::read_dir(one.home.join("sandboxes"))
            .expect("sandbox base")
            .count(),
        0,
        "a refused launch left a sandbox"
    );
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(sessions.is_empty(), "a refused launch left a row");
    assert!(one.stop().success());
}

/// Round 3, item 2: the daemon gives git no way around the walk. Every
/// `GIT_*` variable it inherited is removed before anything is resolved, and
/// its identity line says which.
#[test]
fn the_daemon_sheds_every_git_variable_it_inherited() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let run = seedd_command("/usr/bin:/bin")
        .args([
            "--check",
            "--home",
            base.join("seed-home").to_str().expect("utf-8"),
        ])
        .env("GIT_DIR", "relative/elsewhere/.git")
        .env("GIT_COMMON_DIR", "relative/elsewhere/.git")
        .env("GIT_OBJECT_DIRECTORY", "objects-elsewhere")
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", "more-objects")
        .env("GIT_WORK_TREE", ".")
        .env("GIT_CONFIG_GLOBAL", "some-config")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_NAMESPACE", "ns")
        .output()
        .expect("spawn seedd");
    let stderr = text(&run.stderr);
    assert!(run.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "git_env_removed=[GIT_ALTERNATE_OBJECT_DIRECTORIES,GIT_COMMON_DIR,GIT_CONFIG_COUNT,GIT_CONFIG_GLOBAL,GIT_DIR,GIT_NAMESPACE,GIT_OBJECT_DIRECTORY,GIT_WORK_TREE]"
        ),
        "{stderr}"
    );
}

/// Launch in `dir` and wait for the session to settle `Completed`.
fn launches_and_settles(client: &mut support::Client, what: &str, dir: &Path) -> Session {
    #[derive(serde::Deserialize)]
    struct Launched {
        session_id: Uuid,
    }
    let launched: Launched = client.read("LaunchSession", launch_params("say pong", dir));
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let session: Session =
            client.read("GetSession", json!({ "session_id": launched.session_id }));
        if session.status == SessionStatus::Completed {
            assert!(session.sandbox_root.is_some(), "{what}: {session:?}");
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: the launch did not settle: {session:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Round 4 (review ed09d636, `core_worktree_top_mismatch_writes_old_harness`).
/// A clean repository whose `core.worktree` names a parent directory makes
/// git report that parent as the top of the tree; the walk had examined the
/// inner repository, and the allocator then discovered the parent's own
/// repository, which belongs to the old harness, and wrote its ref there.
/// Then the controls: ordinary shapes must still launch.
#[test]
fn a_repository_whose_work_tree_is_set_elsewhere_is_refused_and_ordinary_shapes_launch() {
    if support::skip_if_already_seatbelt_confined(
        "a_repository_whose_work_tree_is_set_elsewhere_is_refused_and_ordinary_shapes_launch",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let mut client = one.client();

    let old_home = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(&old_home).expect("old home");
    std::fs::write(old_home.join(["rsi", ".db"].concat()), b"").expect("marker");
    let old = repository(&old_home.join("checkout"));
    // `outer` is outside the old harness and its repository is the old one.
    let outer = base.join("outer");
    git(
        &old,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "outer",
            outer.to_str().expect("utf-8"),
        ],
    );
    // `outer/sub` is a clean repository of its own that calls `outer` its tree.
    let sub = repository(&outer.join("sub"));
    git(&sub, &["config", "core.worktree", "../.."]);

    let refs_before = git(&old, &["for-each-ref", "--format=%(refname)"]);
    let files_before = files(&old.join(".git"));
    let outcome = client.call("LaunchSession", launch_params("say pong", &sub));
    let refs_after = git(&old, &["for-each-ref", "--format=%(refname)"]);
    // First what matters: the old repository gained nothing, whatever the
    // launch answered.
    assert_eq!(
        refs_after, refs_before,
        "the old repository gained a ref; the launch answered {outcome:?}"
    );
    match outcome {
        Ok(result) => panic!(
            "the launch went ahead ({result}); refs of the old repository now:\n{refs_after}"
        ),
        Err(refused) => {
            assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
            assert_eq!(
                refused.data.as_ref().expect("data")["code"],
                "repository_shape_refused",
                "{}",
                refused.message
            );
        }
    }
    assert_eq!(refs_after, refs_before, "the old repository gained a ref");
    assert_eq!(files(&old.join(".git")), files_before);
    assert_eq!(
        std::fs::read_dir(one.home.join("sandboxes"))
            .expect("sandbox base")
            .count(),
        0
    );

    // Controls. A linked worktree of an ordinary repository.
    let ordinary = repository(&base.join("ordinary"));
    let linked = base.join("ordinary-linked");
    git(
        &ordinary,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().expect("utf-8"),
        ],
    );
    launches_and_settles(
        &mut client,
        "a linked worktree of an ordinary repository",
        &linked,
    );
    // A repository that has a submodule.
    let library = repository(&base.join("library"));
    let with_submodule = repository(&base.join("with-submodule"));
    git(
        &with_submodule,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            library.to_str().expect("utf-8"),
            "lib",
        ],
    );
    git(&with_submodule, &["commit", "-q", "-m", "add a submodule"]);
    launches_and_settles(
        &mut client,
        "a repository with a submodule",
        &with_submodule,
    );
    assert!(one.stop().success());
}

#[path = "../src/repository.rs"]
#[allow(dead_code)]
mod admission;
#[path = "../src/daemon_git.rs"]
#[allow(dead_code, unused_imports)]
mod daemon_git;

fn install_config_reader() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    // A static is never dropped, so the directory goes when the process ends.
    extern "C" fn remove_home() {
        if let Some(home) = HOME.get() {
            let _ = std::fs::remove_dir_all(home.path());
        }
    }
    HOME.get_or_init(|| {
        // Not TMPDIR: it can lie in the old harness's build directory.
        let home = disk_scratch();
        // SAFETY: the handler only reads the static and removes files.
        assert_eq!(unsafe { nix::libc::atexit(remove_home) }, 0);
        daemon_git::install(home.path()).unwrap();
        daemon_git::require().unwrap();
        home
    });
}

fn check_configs(configs: &[&str], refusal: Option<(&str, &str)>) {
    if support::skip_if_already_seatbelt_confined("repository config admission") {
        return;
    }
    install_config_reader();
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().unwrap();
    let old = base.join("old");
    std::fs::create_dir(&old).unwrap();
    std::fs::write(old.join(["rsi", ".db"].concat()), "").unwrap();
    let dir = repository(&base.join("checkout"));
    std::fs::write(dir.join(".git/info/identity.inc"), "[invalid").unwrap();
    let domain = daemon_git::Domain::for_repository(&dir).unwrap();
    for config in configs {
        std::fs::write(
            dir.join(".git/config"),
            config.replace("{base}", base.to_str().unwrap()),
        )
        .unwrap();
        let result = daemon_git::sync_scope(domain.clone(), || {
            admission::check(&dir, |_| {
                assert!(refusal.is_none(), "identity was reached for {config}");
                Ok(())
            })
        });
        if let Some((code, detail)) = refusal {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(code) && error.contains(detail), "{error}");
        } else {
            assert_eq!(result.unwrap().unwrap().0, dir);
        }
    }
}

#[test]
fn config_comment_ending_in_backslash() {
    check_configs(
        &[
            "[test]\n# \\\n[include]\n path = info/identity.inc\n",
            "[test]\n x = 1 ; \\\n[include]\n path = info/identity.inc\n",
        ],
        Some((
            "repository_shape_refused",
            "reads configuration from elsewhere ([include])",
        )),
    );
}

#[test]
fn config_quotes_inside_a_value() {
    check_configs(
        &["[remote \"origin\"]\n url = {base}/o\"l\"d/checkout\n"],
        Some((
            "working_dir_is_old_harness_property",
            "a remote of the repository",
        )),
    );
}

#[test]
fn config_escape_in_a_quoted_subsection() {
    check_configs(
        &["[url \"{base}/o\\ld/a.b\"]\n insteadOf = project:\n"],
        Some((
            "working_dir_is_old_harness_property",
            "a rewritten remote of the repository",
        )),
    );
}

#[test]
fn config_unusual_valid_files_are_admitted() {
    check_configs(
        &[
            "\u{feff}[core]\r\n repositoryFormatVersion = \"0\" ; version\r\n",
            "[core] repositoryFormatVersion = 1\n[extensions] objectFormat = s\"ha\"1 # format\n",
            "[test \"a.b]c\"]\n bare\n empty =\n multi = one\\ntwo\n continued = one\\\ntwo",
        ],
        None,
    );
}

#[test]
fn config_syntax_error_reports_gits_reason() {
    check_configs(
        &["[test]\n value = \"unfinished\n"],
        Some(("repository_shape_refused", "bad config line 2")),
    );
}

#[test]
fn a_gitfile_names_the_directory_git_resolves() {
    if support::skip_if_already_seatbelt_confined("gitfile admission") {
        return;
    }
    install_config_reader();
    let scratch = disk_scratch();
    let root = repository(&scratch.path().join("checkout"));
    std::fs::rename(root.join(".git"), root.join("git\ndata")).unwrap();
    std::fs::write(root.join(".git"), "gitdir: git\ndata\n").unwrap();
    let domain = daemon_git::Domain::for_repository(&root).unwrap();
    let checkout = daemon_git::sync_scope(domain, || admission::check(&root, |_| Ok(()))).unwrap();
    assert_eq!(checkout.unwrap().0, root);
}

fn check_borrowed_objects(name: &str, quoted: bool, indirect: bool) {
    if support::skip_if_already_seatbelt_confined("object alternates") {
        return;
    }
    install_config_reader();
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().unwrap();
    let dir = repository(&base.join("checkout"));
    let domain = daemon_git::Domain::for_repository(&dir).unwrap();
    let check = || daemon_git::sync_scope(domain.clone(), || admission::check(&dir, |_| Ok(())));
    assert_eq!(check().unwrap().unwrap().0, dir);

    // The only copy of HEAD is now in a stand-in old home.
    let objects = dir.join(".git/objects");
    let old = base.join(name);
    std::fs::rename(&objects, &old).unwrap();
    std::fs::write(old.join(["rsi", ".db"].concat()), "").unwrap();
    std::fs::create_dir_all(objects.join("info")).unwrap();
    let line = if quoted {
        format!("\"{}\"", old.display())
    } else {
        old.display().to_string()
    };
    let source = if indirect {
        let middle = dir.join(".git/middle/objects");
        std::fs::create_dir_all(middle.join("info")).unwrap();
        std::fs::write(objects.join("info/alternates"), "../middle/objects\n").unwrap();
        middle
    } else {
        objects
    };
    // The old parser took the quotes literally and stripped trailing spaces.
    std::fs::create_dir_all(source.join(line.trim_end())).unwrap();
    std::fs::write(source.join("info/alternates"), format!("{line}\n")).unwrap();
    let read = ["cat-file", "-e", "HEAD^{commit}"];
    git(&dir, &read);
    let confined = daemon_git::sync_scope(domain.clone(), || {
        rsid_store::sandbox::git_worktree::git_command()
            .current_dir(&dir)
            .args(read)
            .output()
            .unwrap()
    });
    assert!(
        !confined.status.success(),
        "confined Git read the borrowed commit"
    );
    let denial = if cfg!(target_os = "linux") {
        "Permission denied"
    } else {
        "Operation not permitted"
    };
    assert!(text(&confined.stderr).contains(denial), "{confined:?}");

    let error = check().unwrap_err().to_string();
    assert!(
        error.contains("working_dir_is_old_harness_property"),
        "{error}"
    );
}

#[test]
fn quoted_alternate() {
    check_borrowed_objects("old", true, false);
}

#[test]
fn trailing_space_alternate() {
    check_borrowed_objects("old ", false, false);
}

#[test]
fn plain_alternate() {
    check_borrowed_objects("old", false, false);
}

#[test]
fn indirect_alternate() {
    check_borrowed_objects("old", true, true);
}

#[test]
fn alternate_must_stay_in_the_repository() {
    if support::skip_if_already_seatbelt_confined("external alternate") {
        return;
    }
    install_config_reader();
    let scratch = disk_scratch();
    let dir = repository(&scratch.path().join("checkout"));
    let domain = daemon_git::Domain::for_repository(&dir).unwrap();
    let check = || daemon_git::sync_scope(domain.clone(), || admission::check(&dir, |_| Ok(())));
    let file = dir.join(".git/objects/info/alternates");
    let inside = dir.join(".git/other/objects");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::write(&file, "../other/objects\n").unwrap();
    assert_eq!(check().unwrap().unwrap().0, dir);

    let outside = scratch.path().join("outside");
    std::fs::write(&file, format!("{}\n", outside.display())).unwrap();
    for exists in [false, true] {
        if exists {
            std::fs::create_dir(&outside).unwrap();
        }
        let error = check().unwrap_err().to_string();
        assert!(error.contains("repository_shape_refused"), "{error}");
    }
}
