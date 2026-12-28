//! Private-layout sandbox allocation and hardened daemon git (#6635 S2, #7172).

use crate::sandbox::SandboxAllocation;
use crate::sandbox::git_worktree::private_layout::{
    self as private, SandboxLayout, alternates_name_origin, layout_of,
};
use crate::sandbox::git_worktree::{self, resolve_registered_worktree_head};
use rsid_core::sandbox_git::with_default_layout_for_test;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Fixture {
    temp: tempfile::TempDir,
    hub: PathBuf,
    base: PathBuf,
    head: String,
}

fn uuid_free_tempdir() -> tempfile::TempDir {
    let mut base = std::env::temp_dir();
    #[cfg(unix)]
    if rsid_core::sandbox_git::is_sandbox_path(&base) {
        base = PathBuf::from("/tmp");
    }
    let temp = tempfile::tempdir_in(base).unwrap();
    assert!(
        !rsid_core::sandbox_git::is_sandbox_path(temp.path()),
        "the fixture hub path must carry no UUID component: {}",
        temp.path().display()
    );
    temp
}

fn fixture() -> Fixture {
    let temp = uuid_free_tempdir();
    let hub = temp.path().join("hub");
    let base = temp.path().join("sandboxes");
    std::fs::create_dir_all(&hub).unwrap();
    std::fs::create_dir_all(&base).unwrap();
    git(&hub, &["init", "-q", "-b", "rolling", "."]);
    std::fs::write(hub.join("tracked.txt"), "one\n").unwrap();
    git(&hub, &["add", "tracked.txt"]);
    git(&hub, &["commit", "-q", "-m", "one"]);
    let head = git(&hub, &["rev-parse", "HEAD"]);
    Fixture {
        temp,
        hub,
        base,
        head,
    }
}

/// Allocate through the production entry point with the private layout selected.
fn allocate_in_private(
    fixture: &Fixture,
    source: &str,
    branch: Option<&str>,
) -> crate::error::Result<SandboxAllocation> {
    with_default_layout_for_test(SandboxLayout::Private, || {
        git_worktree::allocate(&fixture.base, Uuid::new_v4(), &fixture.hub, source, branch)
    })
}

fn allocate_private(
    fixture: &Fixture,
    branch: Option<&str>,
) -> crate::error::Result<SandboxAllocation> {
    allocate_in_private(fixture, &fixture.head, branch)
}

fn ref_exists(repo: &Path, reference: &str) -> bool {
    !git(repo, &["for-each-ref", reference]).is_empty()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_private_sandbox_owns_its_refs_and_reads_hub_objects_through_alternates() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = &allocation.root;
    let branch = allocation.branch.clone().unwrap();

    assert_eq!(layout_of(root), Some(SandboxLayout::Private));
    assert!(root.join(".git").is_dir());
    assert_eq!(
        git(root, &["symbolic-ref", "HEAD"]),
        format!("refs/heads/{branch}")
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), fixture.head);
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "one\n"
    );
    assert!(git(root, &["status", "--porcelain"]).is_empty());
    assert!(alternates_name_origin(
        root,
        &fixture.hub.join(".git/objects")
    ));
    // The sandbox's branch lives only in the sandbox, and a worker's ref write
    // never reaches the hub.
    assert!(ref_exists(root, &format!("refs/heads/{branch}")));
    assert!(!ref_exists(&fixture.hub, &format!("refs/heads/{branch}")));
    git(
        root,
        &["update-ref", "refs/heads/seed/other", &fixture.head],
    );
    assert!(!ref_exists(&fixture.hub, "refs/heads/seed/other"));
    // The inherited local branch is gone; the hub's tip is `origin/rolling`.
    assert!(!ref_exists(root, "refs/heads/rolling"));
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), fixture.head);
    // The hub pins the allocated source.
    let id = private::root_id(root).unwrap();
    assert_eq!(
        git(&fixture.hub, &["rev-parse", &private::source_pin_ref(id)]),
        fixture.head
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_linked_sandbox_still_allocates_and_reports_the_shared_git_store() {
    let fixture = fixture();
    let allocation = git_worktree::allocate(
        &fixture.base,
        Uuid::new_v4(),
        &fixture.hub,
        &fixture.head,
        None,
    )
    .expect("linked allocation");
    let layout = layout_of(&allocation.root).unwrap();
    assert_eq!(layout, SandboxLayout::Linked);
    assert_eq!(layout.residual(), Some(private::RESIDUAL_SHARED_GIT_STORE));
    assert!(
        git_worktree::observe_worktree_locked(&fixture.hub, &allocation.root)
            .unwrap()
            .registered
    );
    let resolved = resolve_registered_worktree_head(&fixture.hub, &allocation.root)
        .unwrap()
        .expect("registered linked sandbox");
    assert_eq!(resolved.0, fixture.head);
    git_worktree::destroy(&allocation).unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_planted_fsmonitor_and_hooks_path_never_run_during_daemon_git() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).unwrap();
    let root = &allocation.root;
    let marker = fixture.temp.path().join("planted-ran");
    let script = fixture.temp.path().join("planted.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf ran >> '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hooks = fixture.temp.path().join("planted-hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in [
        "reference-transaction",
        "post-checkout",
        "pre-commit",
        "post-merge",
    ] {
        std::fs::copy(&script, hooks.join(hook)).unwrap();
    }
    git(
        root,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    git(root, &["config", "core.hooksPath", hooks.to_str().unwrap()]);

    // The plants are effective: ordinary worker git runs both.
    git(
        root,
        &["update-ref", "refs/heads/seed/probe", &fixture.head],
    );
    std::fs::write(root.join("new.txt"), "x\n").unwrap();
    git(root, &["status", "--porcelain"]);
    assert!(
        marker.exists(),
        "the planted config must be live for the control"
    );
    std::fs::remove_file(&marker).unwrap();
    std::fs::remove_file(root.join("new.txt")).unwrap();

    // A ref write and a status through a hardened command run neither plant.
    for args in [
        vec![
            "update-ref",
            "refs/heads/seed/hardened",
            fixture.head.as_str(),
        ],
        vec!["status", "--porcelain"],
    ] {
        let mut command = Command::new("git");
        command.arg("-C").arg(root).args(&args);
        private::harden_if_sandbox_command(&mut command);
        assert!(command.status().unwrap().success());
    }
    assert!(
        !marker.exists(),
        "a hardened command ran the planted config"
    );

    // Every store-side daemon check leaves the marker absent.
    let observation =
        git_worktree::observe_worktree_ignoring_ignored_locked(&fixture.hub, root).unwrap();
    assert!(observation.clean);
    git_worktree::observe_clean_head_bounded(root).unwrap();
    git_worktree::observe_head_bounded(root).unwrap();
    git_worktree::dirty_paths_bounded(root).unwrap();
    resolve_registered_worktree_head(&fixture.hub, root).unwrap();
    assert!(
        !marker.exists(),
        "a planted fsmonitor or hook ran in daemon git"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn the_hub_gc_keeps_what_a_private_sandbox_needs() {
    let fixture = fixture();
    // The source is reachable from no hub ref but its pin.
    git(&fixture.hub, &["checkout", "-q", "-b", "side"]);
    std::fs::write(fixture.hub.join("side.txt"), "side\n").unwrap();
    git(&fixture.hub, &["add", "side.txt"]);
    git(&fixture.hub, &["commit", "-q", "-m", "side"]);
    let source = git(&fixture.hub, &["rev-parse", "HEAD"]);
    git(&fixture.hub, &["checkout", "-q", "rolling"]);
    let allocation = allocate_in_private(&fixture, &source, None).unwrap();
    git(&fixture.hub, &["branch", "-q", "-D", "side"]);
    git(&fixture.hub, &["reflog", "expire", "--expire=now", "--all"]);
    git(&fixture.hub, &["gc", "-q", "--prune=now"]);
    assert_eq!(git(&allocation.root, &["rev-parse", "HEAD"]), source);
    git(&allocation.root, &["fsck", "--no-dangling"]);
    assert_eq!(
        std::fs::read_to_string(allocation.root.join("side.txt")).unwrap(),
        "side\n"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_failed_private_allocation_leaves_no_root_and_no_pin() {
    let fixture = fixture();
    let error = allocate_private(&fixture, Some("bad..branch")).expect_err("invalid branch");
    assert!(!error.to_string().is_empty());
    assert_eq!(std::fs::read_dir(&fixture.base).unwrap().count(), 0);
    assert!(git(&fixture.hub, &["for-each-ref", "refs/seed/sources"]).is_empty());
}

fn commit_in(root: &Path, name: &str) -> String {
    std::fs::write(root.join(name), "work\n").unwrap();
    git(root, &["add", name]);
    git(root, &["commit", "-q", "-m", name]);
    git(root, &["rev-parse", "HEAD"])
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn an_unlanded_private_commit_is_readable_from_the_hub_once_published() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let commit = commit_in(&allocation.root, "unlanded.txt");
    let probe = |hub: &Path| {
        Command::new("git")
            .arg("-C")
            .arg(hub)
            .args(["rev-parse", "--verify", &format!("{commit}^{{commit}}")])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(
        !probe(&fixture.hub),
        "a private commit starts only in the sandbox"
    );

    let hub = private::publish_to_hub_verified(
        &allocation.root,
        &commit,
        &fixture.hub,
        Default::default(),
    )
    .expect("publish")
    .expect("a private sandbox has a hub");
    assert_eq!(
        std::fs::canonicalize(hub).unwrap(),
        std::fs::canonicalize(&fixture.hub).unwrap()
    );
    assert!(probe(&fixture.hub));
    // A linked sandbox shares the hub's store and has nothing to publish.
    assert!(
        private::publish_to_hub_verified(&fixture.hub, &commit, &fixture.hub, Default::default())
            .expect("hub is no private sandbox")
            .is_none()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_private_clone_keeps_the_hub_remote_url_and_not_its_hooks_path() {
    let fixture = fixture();
    git(
        &fixture.hub,
        &["config", "core.hooksPath", "tools/git-hooks"],
    );
    git(
        &fixture.hub,
        &[
            "config",
            "remote.origin.url",
            "https://example.invalid/rsi.git",
        ],
    );
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let local = git(&allocation.root, &["config", "--local", "--list"]);
    assert!(!local.to_lowercase().contains("core.hookspath"), "{local}");
    assert_eq!(
        git(
            &allocation.root,
            &["config", "--local", "remote.origin.url"]
        ),
        "https://example.invalid/rsi.git"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn the_hub_itself_resolves_as_a_registered_worktree_not_as_a_private_sandbox() {
    // The hub's `.git` is a directory like a private sandbox's; only a sandbox
    // that reads a hub through alternates takes the private identity path.
    let fixture = fixture();
    let (head, dirty) = resolve_registered_worktree_head(&fixture.hub, &fixture.hub)
        .expect("resolve")
        .expect("the hub is its own registered worktree");
    assert_eq!(head, fixture.head);
    assert!(!dirty);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn custody_authenticates_a_private_root_by_its_own_git_and_hub_alternates() {
    use crate::sandbox::custody::CustodyService;
    use crate::store::sandbox_custody::PersistedCustody;

    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = allocation.root.clone();
    let branch = allocation.branch.clone().unwrap();
    let base = std::fs::canonicalize(&fixture.base).unwrap();
    let hub = std::fs::canonicalize(&fixture.hub).unwrap();
    let id = Uuid::parse_str(root.file_name().unwrap().to_str().unwrap()).unwrap();
    let mut session = crate::store::tests::make_test_session();
    session.id = id;
    session.working_dir = hub.clone();
    session.sandbox_root = Some(root.clone());
    session.sandbox_branch = Some(branch.clone());
    // A private root's recorded identity is its own common dir.
    let persisted = PersistedCustody {
        custody_id: Uuid::new_v4(),
        allocation_session_id: id,
        allocation_id: id,
        owner_session_id: id,
        generation: 1,
        canonical_repo_dir: hub.display().to_string(),
        sandbox_root: root.display().to_string(),
        sandbox_branch: branch,
        repository_identity: std::fs::canonicalize(root.join(".git"))
            .unwrap()
            .display()
            .to_string(),
        source_commit: fixture.head.clone(),
    };
    assert_eq!(
        CustodyService::probe_live_fresh_for_test(&session, &persisted, &base),
        Ok(()),
        "a private root has no hub worktree registration"
    );

    // Alternates that stop naming the working dir's hub are refused.
    let other = fixture.temp.path().join("other/.git/objects");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        root.join(".git/objects/info/alternates"),
        format!("{}\n", other.display()),
    )
    .unwrap();
    // The objects are now unreadable too, so either refusal is a refusal.
    assert!(
        CustodyService::probe_live_fresh_for_test(&session, &persisted, &base).is_err(),
        "a private root whose alternates name another store is not admitted"
    );
}

/// One allocated sandbox with the custody tuple the probes read.
struct CustodyRoot {
    fixture: Fixture,
    root: PathBuf,
    base: PathBuf,
    hub: PathBuf,
    branch: String,
    session: rsi_common::types::Session,
    persisted: crate::store::sandbox_custody::PersistedCustody,
}

impl CustodyRoot {
    fn new(layout: SandboxLayout) -> Self {
        let fixture = fixture();
        let allocation = with_default_layout_for_test(layout, || {
            git_worktree::allocate(
                &fixture.base,
                Uuid::new_v4(),
                &fixture.hub,
                &fixture.head,
                None,
            )
        })
        .expect("allocation");
        let root = std::fs::canonicalize(&allocation.root).unwrap();
        let branch = allocation.branch.clone().unwrap();
        let base = std::fs::canonicalize(&fixture.base).unwrap();
        let hub = std::fs::canonicalize(&fixture.hub).unwrap();
        let id = Uuid::parse_str(root.file_name().unwrap().to_str().unwrap()).unwrap();
        let mut session = crate::store::tests::make_test_session();
        session.id = id;
        session.working_dir = hub.clone();
        session.sandbox_root = Some(root.clone());
        session.sandbox_branch = Some(branch.clone());
        // A private root records its own common dir; a linked root the hub's.
        let identity_dir = match layout {
            SandboxLayout::Private => root.join(".git"),
            SandboxLayout::Linked => hub.join(".git"),
        };
        let persisted = crate::store::sandbox_custody::PersistedCustody {
            custody_id: Uuid::new_v4(),
            allocation_session_id: id,
            allocation_id: id,
            owner_session_id: id,
            generation: 1,
            canonical_repo_dir: hub.display().to_string(),
            sandbox_root: root.display().to_string(),
            sandbox_branch: branch.clone(),
            repository_identity: std::fs::canonicalize(identity_dir)
                .unwrap()
                .display()
                .to_string(),
            source_commit: fixture.head.clone(),
        };
        Self {
            fixture,
            root,
            base,
            hub,
            branch,
            session,
            persisted,
        }
    }

    fn live(&self) -> Result<(), rsi_common::types::SandboxCustodyErrorCodeV1> {
        crate::sandbox::custody::CustodyService::probe_live_fresh_for_test(
            &self.session,
            &self.persisted,
            &self.base,
        )
    }

    fn startup(&self) -> Result<(), rsi_common::types::SandboxCustodyErrorCodeV1> {
        crate::sandbox::custody::CustodyService::probe_startup_terminal_for_test(
            &self.root,
            &self.hub,
            &self.branch,
            &self.persisted.repository_identity,
            &self.persisted.source_commit,
        )
    }

    /// The name of the first terminal-reclaim check the root fails.
    fn terminal(&self) -> Option<&'static str> {
        crate::sandbox::custody::CustodyService::terminal_root_git_refusal(
            &self.root,
            &self.hub,
            &self.branch,
            &self.persisted.source_commit,
            &self.persisted.repository_identity,
        )
    }

    fn alternates(&self) -> PathBuf {
        self.root.join(".git/objects/info/alternates")
    }

    /// Every proof refuses with the exact mismatch code; `terminal` names the
    /// check the reclaim path refuses at.
    fn assert_refused_everywhere(&self, terminal: &str, why: &str) {
        use rsi_common::types::SandboxCustodyErrorCodeV1::WorktreeMismatch;
        assert_eq!(self.live(), Err(WorktreeMismatch), "live: {why}");
        assert_eq!(self.startup(), Err(WorktreeMismatch), "startup: {why}");
        assert_eq!(self.terminal(), Some(terminal), "terminal: {why}");
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_private_root_is_published_at_startup_and_reclaimable_by_the_same_proof() {
    let custody = CustodyRoot::new(SandboxLayout::Private);
    assert_eq!(custody.live(), Ok(()));
    assert_eq!(custody.startup(), Ok(()), "startup proof admits the root");
    assert_eq!(custody.terminal(), None, "terminal reclaim admits the root");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_linked_root_keeps_the_hub_registration_proof_at_startup_and_reclaim() {
    let custody = CustodyRoot::new(SandboxLayout::Linked);
    assert_eq!(custody.live(), Ok(()));
    assert_eq!(custody.startup(), Ok(()));
    assert_eq!(custody.terminal(), None);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_linked_root_whose_dot_git_became_a_directory_naming_the_hub_is_refused() {
    use std::process::Command as Cmd;
    let custody = CustodyRoot::new(SandboxLayout::Linked);
    // Swap the `.git` file for a directory carrying the worktree's admin files
    // and a `commondir` naming the hub: git still resolves the hub as the
    // common dir, so only the sandbox's own-git term can refuse it.
    let admin = PathBuf::from(
        std::fs::read_to_string(custody.root.join(".git"))
            .unwrap()
            .trim()
            .strip_prefix("gitdir: ")
            .unwrap(),
    );
    std::fs::remove_file(custody.root.join(".git")).unwrap();
    assert!(
        Cmd::new("cp")
            .arg("-R")
            .arg(&admin)
            .arg(custody.root.join(".git"))
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        custody.root.join(".git/commondir"),
        format!("{}\n", custody.hub.join(".git").display()),
    )
    .unwrap();
    assert_eq!(layout_of(&custody.root), Some(SandboxLayout::Private));
    let common = git(
        &custody.root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    assert_eq!(
        std::fs::canonicalize(common).unwrap().display().to_string(),
        custody.persisted.repository_identity,
        "git itself still sees the hub as the common dir"
    );
    custody.assert_refused_everywhere(
        "private_root_origin_mismatch",
        "the own-git term refuses a hub commondir",
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_private_root_recorded_with_the_hubs_git_as_identity_is_refused() {
    let mut custody = CustodyRoot::new(SandboxLayout::Private);
    custody.persisted.repository_identity = std::fs::canonicalize(custody.hub.join(".git"))
        .unwrap()
        .display()
        .to_string();
    custody.assert_refused_everywhere(
        "git_common_dir_mismatch",
        "identity is the hub's, not the root's own",
    );
}

#[cfg(unix)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn alternates_that_git_reads_but_the_proof_does_not_trust_are_refused() {
    let hub_objects = |custody: &CustodyRoot| custody.hub.join(".git/objects");
    let reachable = |custody: &CustodyRoot| {
        // Git still reads the hub's objects through the planted file.
        git(&custody.root, &["cat-file", "-e", &custody.fixture.head]);
    };

    // Relative to `<root>/.git/objects`: git reads the hub, the daemon's
    // canonicalize would read its own working directory.
    let custody = CustodyRoot::new(SandboxLayout::Private);
    let objects_dir = custody.root.join(".git/objects");
    let mut relative = PathBuf::new();
    for _ in objects_dir.strip_prefix("/").unwrap().components() {
        relative.push("..");
    }
    relative.push(hub_objects(&custody).strip_prefix("/").unwrap());
    std::fs::write(custody.alternates(), format!("{}\n", relative.display())).unwrap();
    reachable(&custody);
    custody.assert_refused_everywhere("private_root_origin_mismatch", "relative alternates");

    // Two lines: the hub and a second store.
    let custody = CustodyRoot::new(SandboxLayout::Private);
    let second = custody.fixture.temp.path().join("second/.git/objects");
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(
        custody.alternates(),
        format!(
            "{}\n{}\n",
            hub_objects(&custody).display(),
            second.display()
        ),
    )
    .unwrap();
    reachable(&custody);
    custody.assert_refused_everywhere("private_root_origin_mismatch", "multi-line alternates");

    // A symlink to a file naming the hub.
    let custody = CustodyRoot::new(SandboxLayout::Private);
    let real = custody.fixture.temp.path().join("real-alternates");
    std::fs::write(&real, format!("{}\n", hub_objects(&custody).display())).unwrap();
    std::fs::remove_file(custody.alternates()).unwrap();
    std::os::unix::fs::symlink(&real, custody.alternates()).unwrap();
    reachable(&custody);
    custody.assert_refused_everywhere("private_root_origin_mismatch", "symlinked alternates");
}

#[cfg(unix)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_planted_fsmonitor_and_hooks_path_in_a_private_root_are_not_executed_by_custody() {
    use std::os::unix::fs::PermissionsExt;
    let custody = CustodyRoot::new(SandboxLayout::Private);
    let temp = custody.fixture.temp.path();
    let marker = temp.join("planted-ran");
    let script = temp.join("planted.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf ran >> '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooks = temp.join("planted-hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in ["reference-transaction", "post-checkout", "post-merge"] {
        std::fs::copy(&script, hooks.join(hook)).unwrap();
    }
    git(
        &custody.root,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    git(
        &custody.root,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    git(
        &custody.root,
        &[
            "config",
            "core.alternateRefsCommand",
            script.to_str().unwrap(),
        ],
    );

    // The control: a plain worker git command runs the plant.
    std::fs::write(custody.root.join("new.txt"), "x\n").unwrap();
    git(&custody.root, &["status", "--porcelain"]);
    assert!(
        marker.exists(),
        "the planted config is live for the control"
    );
    std::fs::remove_file(&marker).unwrap();
    std::fs::remove_file(custody.root.join("new.txt")).unwrap();

    // Every custody probe git command carries the hardening config.
    let command = crate::sandbox::custody::git_command(&custody.root);
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "GIT_CONFIG_COUNT" && value.is_some()),
        "a custody git command in a sandbox is hardened"
    );
    assert!(
        crate::sandbox::custody::git_command(&custody.hub)
            .get_envs()
            .all(|(key, _)| key != "GIT_CONFIG_COUNT"),
        "the hub's own repository is left as it is"
    );

    // The probes admit the root and run neither plant.
    assert_eq!(custody.live(), Ok(()));
    assert_eq!(custody.startup(), Ok(()));
    assert_eq!(custody.terminal(), None);
    assert!(!marker.exists(), "a custody probe ran the planted config");
}

/// The hub moves `origin/rolling` on: a new commit under the hub's tracking ref.
fn advance_hub_origin_rolling(fixture: &Fixture) -> String {
    git(
        &fixture.hub,
        &["commit", "-q", "--allow-empty", "-m", "landed"],
    );
    let tip = git(&fixture.hub, &["rev-parse", "HEAD"]);
    git(
        &fixture.hub,
        &["update-ref", private::ORIGIN_ROLLING_TRACKING, &tip],
    );
    tip
}

/// Hub #7188 F8: an enforced worker cannot `git fetch origin`, so the daemon
/// copies the hub's `origin/rolling` into its private sandbox, from the hub's
/// own tracking ref, and the new commit is readable through the alternates.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn the_daemon_moves_a_private_sandboxes_origin_rolling_forward_from_the_hub_7188() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = &allocation.root;
    // No hub tracking ref yet: nothing to copy, the clone's own value stays.
    assert_eq!(private::refresh_origin_rolling(root).unwrap(), None);
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), fixture.head);
    let tip = advance_hub_origin_rolling(&fixture);
    assert_ne!(tip, fixture.head);
    assert_eq!(
        private::refresh_origin_rolling(root).unwrap().as_deref(),
        Some(tip.as_str())
    );
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), tip);
    assert_eq!(git(root, &["cat-file", "-t", &tip]), "commit");
    // Nothing changed the second time, and the worker's own branch never moved.
    assert_eq!(private::refresh_origin_rolling(root).unwrap(), None);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), fixture.head);
}

/// A sandbox already ahead of the hub's ref (a worker fetched before enforce)
/// is never moved back, and a hub without the pin for this sandbox is not its
/// hub: its ref is not copied.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_refresh_only_moves_forward_and_trusts_only_the_pinned_hub_7188() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = &allocation.root;
    git(
        &fixture.hub,
        &[
            "update-ref",
            private::ORIGIN_ROLLING_TRACKING,
            &fixture.head,
        ],
    );
    let ahead = commit_in(root, "ahead.txt");
    git(
        root,
        &["update-ref", private::ORIGIN_ROLLING_TRACKING, &ahead],
    );
    assert_eq!(private::refresh_origin_rolling(root).unwrap(), None);
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), ahead);
    // Unpin the sandbox in the hub: whatever its alternates say, it is no hub.
    git(
        root,
        &["update-ref", "-d", private::ORIGIN_ROLLING_TRACKING],
    );
    let tip = advance_hub_origin_rolling(&fixture);
    let id = rsid_core::sandbox_git::root_id(root).unwrap();
    git(
        &fixture.hub,
        &[
            "update-ref",
            "-d",
            &rsid_core::sandbox_git::source_pin_ref(id),
        ],
    );
    assert_eq!(private::refresh_origin_rolling(root).unwrap(), None);
    assert!(!ref_exists(root, private::ORIGIN_ROLLING_TRACKING));
    assert_ne!(tip, ahead);
}

/// A worker that made a directory of the ref path a symlink cannot redirect the
/// daemon's ref write out of its sandbox.
#[cfg(unix)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_symlinked_ref_directory_refuses_the_refresh_and_nothing_is_written_through_it_7188() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = &allocation.root;
    advance_hub_origin_rolling(&fixture);
    let outside = fixture.temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let origin_dir = root.join(".git/refs/remotes/origin");
    std::fs::remove_dir_all(&origin_dir).unwrap();
    std::os::unix::fs::symlink(&outside, &origin_dir).unwrap();
    let error = private::refresh_origin_rolling(root).unwrap_err();
    assert!(
        error.to_string().contains("not a plain directory"),
        "{error}"
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

/// A linked sandbox shares the hub's refs: there is nothing to refresh.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_linked_sandbox_has_no_origin_rolling_to_refresh_7188() {
    let fixture = fixture();
    let allocation = git_worktree::allocate(
        &fixture.base,
        Uuid::new_v4(),
        &fixture.hub,
        &fixture.head,
        None,
    )
    .expect("linked allocation");
    advance_hub_origin_rolling(&fixture);
    assert_eq!(layout_of(&allocation.root), Some(SandboxLayout::Linked));
    assert_eq!(
        private::refresh_origin_rolling(&allocation.root).unwrap(),
        None
    );
}

/// Hub #7188 B1: a worker that plants `.git/commondir` naming a sibling
/// sandbox's git directory would steer the daemon's `update-ref` (and the hub
/// fetch) into that sibling. Both fail closed: neither sandbox's
/// `origin/rolling` moves, and the sibling's commit never reaches the hub.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_planted_commondir_refuses_the_refresh_and_the_hub_fetch_7188() {
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    std::fs::write(
        own.root.join(".git/commondir"),
        format!("{}\n", sibling.root.join(".git").display()),
    )
    .unwrap();
    let tip = advance_hub_origin_rolling(&fixture);
    let error = private::refresh_origin_rolling(&own.root).unwrap_err();
    assert!(error.to_string().contains("commondir"), "{error}");
    assert_eq!(
        git(&sibling.root, &["rev-parse", "origin/rolling"]),
        fixture.head
    );
    let error =
        private::publish_to_hub_verified(&own.root, &theirs, &fixture.hub, Default::default())
            .unwrap_err();
    assert!(error.to_string().contains("commondir"), "{error}");
    let held = std::process::Command::new("git")
        .args(["cat-file", "-e", &format!("{theirs}^{{commit}}")])
        .current_dir(&fixture.hub)
        .status()
        .unwrap();
    assert!(
        !held.success(),
        "the sibling's commit never reaches the hub"
    );
    std::fs::remove_file(own.root.join(".git/commondir")).unwrap();
    assert_eq!(
        git(&own.root, &["rev-parse", "origin/rolling"]),
        fixture.head
    );
    assert_ne!(tip, fixture.head);
}

/// Hub #7445 (review #7444): a worker builds a hub of its own inside its
/// sandbox's `.git`, holding a loose `refs/seed/sources/<id>` and alternates
/// naming a sibling sandbox's store, and points its sandbox's alternates at
/// it. The ingest refuses it, typed, before any git runs there: no fetch, no
/// ingest ref, and the returned hub is never the fake one. The same fake hub
/// without the sibling chain, and the real hub checked against another
/// repository, are refused too; the real hub still publishes afterwards.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_worker_built_fake_hub_is_never_fetched_into_7445() {
    use rsid_core::sandbox_git::fake_hub;
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let mine = commit_in(&own.root, "mine.txt");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    let real_alternates = std::fs::read(own.root.join(".git/objects/info/alternates")).unwrap();
    let fake = fake_hub::plant(
        &own.root,
        &fixture.hub,
        Some(&sibling.root.join(".git/objects")),
    );
    // The positive control: plain git in the sandbox now reads the sibling's
    // commit through the fake hub's alternates.
    assert_eq!(git(&own.root, &["cat-file", "-t", &theirs]), "commit");
    for commit in [&mine, &theirs] {
        let error =
            private::publish_to_hub_verified(&own.root, commit, &fixture.hub, Default::default())
                .unwrap_err()
                .to_string();
        assert!(
            error.contains(private::PUBLISH_HUB_NOT_CANONICAL),
            "{error}"
        );
        assert!(
            !fake_hub::ingested(&fake, &own.root),
            "no fetch into the fake hub"
        );
    }

    // Without the sibling chain the fake hub is still not the canonical one.
    std::fs::remove_file(fake.join(".git/objects/info/alternates")).unwrap();
    let error =
        private::publish_to_hub_verified(&own.root, &mine, &fixture.hub, Default::default())
            .unwrap_err()
            .to_string();
    assert!(
        error.contains(private::PUBLISH_HUB_NOT_CANONICAL),
        "{error}"
    );
    assert!(error.contains("is not the canonical repository"), "{error}");
    assert!(!fake_hub::ingested(&fake, &own.root));

    // The real hub, checked against another repository, is refused as well.
    std::fs::write(
        own.root.join(".git/objects/info/alternates"),
        real_alternates,
    )
    .unwrap();
    let error =
        private::publish_to_hub_verified(&own.root, &mine, &sibling.root, Default::default())
            .unwrap_err()
            .to_string();
    assert!(
        error.contains(private::PUBLISH_HUB_NOT_CANONICAL),
        "{error}"
    );
    assert!(!fake_hub::ingested(&fixture.hub, &own.root));

    // The real hub with its canonical repository publishes as before.
    let hub = private::publish_to_hub_verified(&own.root, &mine, &fixture.hub, Default::default())
        .expect("publish")
        .expect("a private sandbox has a hub");
    assert_eq!(hub, std::fs::canonicalize(&fixture.hub).unwrap());
    assert!(fake_hub::ingested(&fixture.hub, &own.root));
}

/// Hub #7263: whether this host can build the ingest fence. Without Landlock
/// no worker can be fenced either, and the pack runs unfenced by design.
fn ingest_fence_available() -> bool {
    let available = rsi_worker_fence::landlock::kernel_abi().is_some_and(|abi| abi >= 3);
    if !available {
        eprintln!("skipped: the host has no Landlock ABI 3, so the ingest packs unfenced");
    }
    available
}

/// Whether `repo` can read `commit` and every object under it.
fn holds_closure(repo: &Path, commit: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-list", "--objects", "--quiet", commit])
        .output()
        .unwrap()
        .status
        .success()
}

/// The scratch repositories the ingest left in the hub (none, ever).
fn scratch_left(fixture: &Fixture) -> Vec<PathBuf> {
    std::fs::read_dir(fixture.hub.join(".git"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rsi-ingest-"))
        })
        .collect()
}

/// The sibling's objects that only its own store holds (not the hub's).
fn private_objects(sibling: &Path, commit: &str, hub_head: &str) -> Vec<String> {
    git(
        sibling,
        &[
            "rev-list",
            "--objects",
            "--no-object-names",
            commit,
            "--not",
            hub_head,
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

/// Control: with the plants removed, the worker's own new commit publishes
/// under the same fence (a refusal is the fence's, not a broken ingest).
fn publishes_own(fixture: &Fixture, own: &Path) {
    let mine = commit_in(own, "mine.txt");
    private::publish_to_hub_verified(own, &mine, &fixture.hub, Default::default())
        .expect("the worker's own commit publishes under the fence")
        .expect("a private sandbox has a hub");
    assert!(holds_closure(&fixture.hub, &mine));
    assert!(scratch_left(fixture).is_empty());
}

fn refused_and_absent(fixture: &Fixture, own: &Path, theirs: &str) {
    assert!(
        holds_closure(own, theirs),
        "the planted store makes the sibling's commit readable to plain git (the attack is real)"
    );
    // The publish refuses (#7368's point-in-time check may name it first).
    private::publish_to_hub_verified(own, theirs, &fixture.hub, Default::default()).unwrap_err();
    // The fence alone refuses too: a plant made after every file check (the
    // race #7263 names) still meets the confined pack.
    let error = pack_into_scratch(
        own,
        &fixture.hub,
        theirs,
        std::slice::from_ref(&fixture.head),
    )
    .err()
    .expect("the fenced pack cannot read the sibling's objects");
    assert!(
        error.to_string().contains("private sandbox ingest"),
        "{error}"
    );
    assert!(
        !holds_closure(&fixture.hub, theirs),
        "the sibling's unpublished commit never reaches the hub"
    );
    assert!(
        scratch_left(fixture).is_empty(),
        "{:?}",
        scratch_left(fixture)
    );
}

/// Hub #7263 vector 2: symlinks in the worker-writable `objects/pack` to a
/// sibling's pack. Plain git in the sandbox reads the sibling's commit through
/// them; the fenced ingest cannot, so the hub never receives it. The worker's
/// own commit still publishes afterwards.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_symlinked_sibling_pack_never_reaches_the_hub_7263() {
    if !ingest_fence_available() {
        return;
    }
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    git(&sibling.root, &["repack", "-a", "-d", "-l", "-q"]);
    let packs = sibling.root.join(".git/objects/pack");
    for entry in std::fs::read_dir(&packs).unwrap().flatten() {
        let name = entry.file_name();
        std::os::unix::fs::symlink(entry.path(), own.root.join(".git/objects/pack").join(&name))
            .unwrap();
    }
    refused_and_absent(&fixture, &own.root, &theirs);

    for entry in std::fs::read_dir(own.root.join(".git/objects/pack"))
        .unwrap()
        .flatten()
    {
        if entry.file_type().unwrap().is_symlink() {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    publishes_own(&fixture, &own.root);
}

/// Hub #7263 vector 2, loose form: every private object of the sibling's
/// commit symlinked at `objects/xx/<rest>` in the worker's store.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn symlinked_sibling_loose_objects_never_reach_the_hub_7263() {
    if !ingest_fence_available() {
        return;
    }
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    let mut planted = Vec::new();
    for oid in private_objects(&sibling.root, &theirs, &fixture.head) {
        let (fan, rest) = oid.split_at(2);
        let target = sibling.root.join(".git/objects").join(fan).join(rest);
        assert!(target.is_file(), "{} is loose", target.display());
        let dir = own.root.join(".git/objects").join(fan);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(rest)).unwrap();
        planted.push(dir.join(rest));
    }
    refused_and_absent(&fixture, &own.root, &theirs);
    for link in planted {
        std::fs::remove_file(link).unwrap();
    }
    publishes_own(&fixture, &own.root);
}

/// Hub #7368's vector at the ingest: the worker's whole `.git/objects` is a
/// symlink to the sibling's store (whose alternates name the same hub, so the
/// hub proof passes). The fence cannot bind the granted store to its path and
/// refuses the ingest.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_symlinked_object_store_refuses_the_fenced_ingest_7263() {
    if !ingest_fence_available() {
        return;
    }
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    let objects = own.root.join(".git/objects");
    std::fs::rename(&objects, own.root.join(".git/objects.moved")).unwrap();
    std::os::unix::fs::symlink(sibling.root.join(".git/objects"), &objects).unwrap();
    refused_and_absent(&fixture, &own.root, &theirs);
    std::fs::remove_file(&objects).unwrap();
    std::fs::rename(own.root.join(".git/objects.moved"), &objects).unwrap();
    publishes_own(&fixture, &own.root);
}

/// Hub #7263 vector 1: the alternates file git reads at use time names a
/// sibling's store (written after every daemon check of the file, the race the
/// check cannot close). The fenced pack follows the line but cannot open the
/// sibling's objects, so no scratch pack carries them.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn an_alternates_line_git_reads_at_use_time_carries_no_sibling_object_7263() {
    if !ingest_fence_available() {
        return;
    }
    let fixture = fixture();
    let own = allocate_private(&fixture, None).expect("private allocation");
    let sibling = allocate_private(&fixture, None).expect("sibling allocation");
    let theirs = commit_in(&sibling.root, "theirs.txt");
    let alternates = own.root.join(".git/objects/info/alternates");
    let original = std::fs::read_to_string(&alternates).unwrap();
    let mut text = original.clone();
    text.push_str(&format!(
        "{}\n",
        sibling.root.join(".git/objects").display()
    ));
    std::fs::write(&alternates, text).unwrap();
    assert!(
        holds_closure(&own.root, &theirs),
        "plain git follows the line"
    );
    let error = pack_into_scratch(
        &own.root,
        &fixture.hub,
        &theirs,
        std::slice::from_ref(&fixture.head),
    )
    .err()
    .expect("the fenced pack cannot read the sibling's objects");
    assert!(error.to_string().contains("pack-objects"), "{error}");
    assert!(!holds_closure(&fixture.hub, &theirs));
    assert!(
        scratch_left(&fixture).is_empty(),
        "{:?}",
        scratch_left(&fixture)
    );

    // Control: without the planted line (git stops at an unreadable copy of
    // any object, even one the worker's own store also holds), the worker's
    // own commit packs under the same fence and the scratch holds it whole.
    std::fs::write(&alternates, original).unwrap();
    let mine = commit_in(&own.root, "mine.txt");
    let scratch = pack_into_scratch(
        &own.root,
        &fixture.hub,
        &mine,
        std::slice::from_ref(&fixture.head),
    )
    .expect("the worker's own objects pack under the fence");
    assert!(holds_closure(scratch.path(), &mine));
}

/// Hub #7263: the fenced read alone, as `publish_to_hub_verified` runs it after its
/// file checks: make the scratch, then pack `head` minus `bases` into it.
fn pack_into_scratch(
    root: &Path,
    hub: &Path,
    head: &str,
    bases: &[String],
) -> crate::error::Result<super::fenced_ingest::Scratch> {
    let scratch = super::fenced_ingest::Scratch::create(root, hub, head)?;
    scratch.pack(head, bases)?;
    Ok(scratch)
}

/// Hub #7467: the locked entry (the archive purge's) runs only under the hub's
/// repository mutation lock and then makes the same ingest; neither entry lets
/// anything but a full hex id reach the refspec (hub #7456).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn the_locked_ingest_needs_the_hub_lock_and_every_ingest_a_full_id_7467() {
    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let commit = commit_in(&allocation.root, "unlanded.txt");
    let bound = private::IngestBound::default();
    let error =
        private::publish_to_hub_verified_locked(&allocation.root, &commit, &fixture.hub, bound)
            .unwrap_err()
            .to_string();
    assert!(
        error.contains("runs only under that repository's mutation lock"),
        "{error}"
    );
    for partial in ["HEAD", &commit[..12], "+refs/heads/x:refs/heads/y"] {
        let error =
            private::publish_to_hub_verified(&allocation.root, partial, &fixture.hub, bound)
                .unwrap_err()
                .to_string();
        assert!(error.contains("not a full commit id"), "{error}");
    }
    let hub = super::super::with_repository_mutation(&fixture.hub, || {
        private::publish_to_hub_verified_locked(&allocation.root, &commit, &fixture.hub, bound)
    })
    .unwrap()
    .expect("a private sandbox has a hub");
    assert_eq!(hub, std::fs::canonicalize(&fixture.hub).unwrap());
    assert!(rsid_core::sandbox_git::fake_hub::holds(
        &fixture.hub,
        &commit
    ));
}

fn thoughts_fixture() -> Fixture {
    let fixture = fixture();
    for (path, text) in [
        ("thoughts/shared/research/a.md", "research\n"),
        ("thoughts/plans/p.md", "plan\n"),
        ("thoughts/shared/reference/r.md", "reference\n"),
    ] {
        let file = fixture.hub.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    git(&fixture.hub, &["add", "thoughts"]);
    git(&fixture.hub, &["commit", "-q", "-m", "thoughts"]);
    Fixture {
        head: git(&fixture.hub, &["rev-parse", "HEAD"]),
        ..fixture
    }
}

fn allocate_scoped_private(
    fixture: &Fixture,
    scope: rsid_core::sandbox_git::SandboxTreeScope,
) -> SandboxAllocation {
    with_default_layout_for_test(SandboxLayout::Private, || {
        git_worktree::allocate_scoped(
            &fixture.base,
            Uuid::new_v4(),
            &fixture.hub,
            &fixture.head,
            None,
            scope,
        )
    })
    .expect("scoped private allocation")
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_without_thoughts_sandbox_keeps_thoughts_out_of_the_tree_and_works_end_to_end_7936() {
    use rsid_core::sandbox_git::SandboxTreeScope;
    let fixture = thoughts_fixture();
    let root = allocate_scoped_private(&fixture, SandboxTreeScope::WithoutThoughts).root;

    assert!(!root.join("thoughts/shared/research/a.md").exists());
    assert!(!root.join("thoughts/plans/p.md").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("thoughts/shared/reference/r.md")).unwrap(),
        "reference\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "one\n"
    );
    let tracked = git(&root, &["ls-files", "thoughts"]);
    assert!(
        tracked.contains("thoughts/shared/research/a.md"),
        "{tracked}"
    );
    assert!(git(&root, &["status", "--porcelain"]).is_empty());

    let observation =
        git_worktree::observe_worktree_ignoring_ignored_locked(&fixture.hub, &root).unwrap();
    assert!(observation.clean, "{:?}", observation.dirty_detail);
    assert!(git_worktree::observe_clean_head_bounded(&root).unwrap().0);
    assert!(git_worktree::dirty_paths_bounded(&root).unwrap().is_empty());

    std::fs::write(root.join("tracked.txt"), "two\n").unwrap();
    git(&root, &["commit", "-q", "-am", "two"]);
    let committed = git(&root, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert!(committed.contains("thoughts/plans/p.md"), "{committed}");
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    assert!(git_worktree::observe_clean_head_bounded(&root).unwrap().0);

    std::fs::write(fixture.hub.join("thoughts/plans/p.md"), "plan two\n").unwrap();
    std::fs::write(fixture.hub.join("other.txt"), "other\n").unwrap();
    git(&fixture.hub, &["add", "thoughts", "other.txt"]);
    git(&fixture.hub, &["commit", "-q", "-m", "upstream"]);
    let hub = fixture.hub.to_str().unwrap();
    git(&root, &["fetch", "-q", hub, "rolling"]);
    git(&root, &["merge", "-q", "--no-edit", "FETCH_HEAD"]);
    assert!(!root.join("thoughts/plans/p.md").exists());
    assert!(root.join("other.txt").exists());
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    assert!(git_worktree::observe_clean_head_bounded(&root).unwrap().0);

    git(&root, &["sparse-checkout", "disable"]);
    assert_eq!(
        std::fs::read_to_string(root.join("thoughts/plans/p.md")).unwrap(),
        "plan two\n"
    );
    assert!(git_worktree::observe_clean_head_bounded(&root).unwrap().0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_file_materialised_under_a_sparse_hole_is_not_a_clean_sandbox_7936() {
    use rsid_core::sandbox_git::SandboxTreeScope;
    let fixture = thoughts_fixture();
    let root = allocate_scoped_private(&fixture, SandboxTreeScope::WithoutThoughts).root;
    let hole = root.join("thoughts/shared/research/a.md");
    std::fs::create_dir_all(hole.parent().unwrap()).unwrap();
    std::fs::write(&hole, "hidden edit\n").unwrap();
    assert!(!git_worktree::observe_clean_head_bounded(&root).unwrap().0);
    let observation =
        git_worktree::observe_worktree_ignoring_ignored_locked(&fixture.hub, &root).unwrap();
    assert!(!observation.clean);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_without_thoughts_sandbox_keeps_the_thoughts_file_a_rust_source_includes_8373() {
    use rsid_core::sandbox_git::SandboxTreeScope;
    let fixture = thoughts_fixture();
    let source = fixture.hub.join("src/lora.rs");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(
        source,
        "const MANIFEST: &str = include_str!(\"../thoughts/shared/research/a.md\");\n",
    )
    .unwrap();
    git(&fixture.hub, &["add", "src/lora.rs"]);
    git(&fixture.hub, &["commit", "-q", "-m", "include"]);
    let fixture = Fixture {
        head: git(&fixture.hub, &["rev-parse", "HEAD"]),
        ..fixture
    };
    let root = allocate_scoped_private(&fixture, SandboxTreeScope::WithoutThoughts).root;

    assert_eq!(
        std::fs::read_to_string(root.join("thoughts/shared/research/a.md")).unwrap(),
        "research\n"
    );
    assert!(!root.join("thoughts/plans/p.md").exists());
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    assert!(git_worktree::observe_clean_head_bounded(&root).unwrap().0);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn a_full_scope_private_sandbox_checks_out_thoughts_7936() {
    use rsid_core::sandbox_git::SandboxTreeScope;
    let fixture = thoughts_fixture();
    let root = allocate_scoped_private(&fixture, SandboxTreeScope::Full).root;
    assert_eq!(
        std::fs::read_to_string(root.join("thoughts/shared/research/a.md")).unwrap(),
        "research\n"
    );
    assert!(!root.join(".git/info/sparse-checkout").exists());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-02"))]
#[test]
fn the_idle_landed_gate_reads_the_hubs_rolling_not_a_private_clones_stale_ref_7900() {
    use crate::sandbox::custody::{git_head_landed_on_rolling, git_head_published_to_origin};

    let fixture = fixture();
    let allocation = allocate_private(&fixture, None).expect("private allocation");
    let root = &allocation.root;
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), fixture.head);

    let landed = commit_in(root, "landed.txt");
    private::publish_to_hub_verified(root, &landed, &fixture.hub, Default::default())
        .expect("publish")
        .expect("a private sandbox has a hub");
    git(
        &fixture.hub,
        &["update-ref", private::ORIGIN_ROLLING_TRACKING, &landed],
    );
    assert_eq!(git(root, &["rev-parse", "origin/rolling"]), fixture.head);
    assert!(
        git_head_landed_on_rolling(root, &fixture.hub),
        "HEAD is on the hub's rolling although the clone's own ref is stale"
    );
    assert!(git_head_published_to_origin(root, &fixture.hub));

    let unlanded = commit_in(root, "unlanded.txt");
    assert_ne!(unlanded, landed);
    assert!(
        !git_head_landed_on_rolling(root, &fixture.hub),
        "a commit the hub does not hold is not landed"
    );
    assert!(!git_head_published_to_origin(root, &fixture.hub));

    private::publish_to_hub_verified(root, &unlanded, &fixture.hub, Default::default())
        .expect("publish")
        .expect("a private sandbox has a hub");
    assert!(
        !git_head_landed_on_rolling(root, &fixture.hub),
        "a commit the hub holds but rolling does not is not landed"
    );
    git(
        &fixture.hub,
        &["update-ref", "refs/remotes/origin/pushed-branch", &unlanded],
    );
    assert!(git_head_published_to_origin(root, &fixture.hub));
}
