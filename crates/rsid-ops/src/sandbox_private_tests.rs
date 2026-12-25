//! Ingest and reclaim of private-layout sandboxes (#6635 S2, #7172).

use super::{
    drop_pins_locked, head_ref, ingest_source_locked, ref_commit, remove_private_sandbox_locked,
};
use crate::sandbox::git_worktree::{self, with_repository_mutation};
use rsid_core::sandbox_git::{
    SandboxLayout, ingest_ref, root_id, source_pin_ref, with_default_layout_for_test,
};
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
    _temp: tempfile::TempDir,
    hub: PathBuf,
    base: PathBuf,
    head: String,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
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
        _temp: temp,
        hub,
        base,
        head,
    }
}

fn private_sandbox(fixture: &Fixture) -> PathBuf {
    with_default_layout_for_test(SandboxLayout::Private, || {
        git_worktree::allocate(
            &fixture.base,
            Uuid::new_v4(),
            &fixture.hub,
            &fixture.head,
            None,
        )
    })
    .expect("private allocation")
    .root
}

fn ref_exists(repo: &Path, reference: &str) -> bool {
    !git(repo, &["for-each-ref", reference]).is_empty()
}

#[test]
fn a_worker_commit_is_ingested_into_the_hub_and_origin_rolling_merges() {
    let fixture = fixture();
    let root = private_sandbox(&fixture);
    std::fs::write(root.join("work.txt"), "work\n").unwrap();
    git(&root, &["add", "work.txt"]);
    git(&root, &["commit", "-q", "-m", "work"]);
    let work = git(&root, &["rev-parse", "HEAD"]);
    assert_eq!(
        ref_commit(&root, "HEAD").unwrap().as_deref(),
        Some(work.as_str())
    );
    assert!(
        head_ref(&root)
            .unwrap()
            .unwrap()
            .starts_with("refs/heads/seed/")
    );
    // The hub lacks the commit until the daemon ingests it by a local fetch.
    let missing = Command::new("git")
        .arg("-C")
        .arg(&fixture.hub)
        .args(["cat-file", "-e", &format!("{work}^{{commit}}")])
        .status()
        .unwrap();
    assert!(!missing.success());
    let reference = with_repository_mutation(&fixture.hub, || {
        ingest_source_locked(&fixture.hub, &root, &work)
    })
    .unwrap();
    assert_eq!(git(&fixture.hub, &["rev-parse", &reference]), work);

    // The hub's rolling moves; the sandbox merges `origin/rolling` as before.
    std::fs::write(fixture.hub.join("hub.txt"), "hub\n").unwrap();
    git(&fixture.hub, &["add", "hub.txt"]);
    git(&fixture.hub, &["commit", "-q", "-m", "hub moves"]);
    git(&root, &["fetch", "-q", "origin"]);
    git(&root, &["merge", "-q", "--no-edit", "origin/rolling"]);
    assert!(root.join("hub.txt").exists() && root.join("work.txt").exists());
    git(
        &root,
        &["merge-base", "--is-ancestor", &fixture.head, "HEAD"],
    );
}

#[test]
fn a_planted_config_never_runs_during_ingest_or_reclaim() {
    let fixture = fixture();
    let root = private_sandbox(&fixture);
    let marker = fixture._temp.path().join("planted-ran");
    let script = fixture._temp.path().join("planted.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf ran >> '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(
        &root,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    git(
        &root,
        &[
            "config",
            "core.hooksPath",
            fixture._temp.path().to_str().unwrap(),
        ],
    );
    git(
        &root,
        &[
            "config",
            "core.alternateRefsCommand",
            script.to_str().unwrap(),
        ],
    );
    std::fs::copy(&script, fixture._temp.path().join("reference-transaction")).unwrap();
    // The plant is live for ordinary worker git (a ref write fires the hook).
    git(
        &root,
        &["update-ref", "refs/heads/seed/probe", &fixture.head],
    );
    assert!(
        marker.exists(),
        "the planted hook must be live for the control"
    );
    std::fs::remove_file(&marker).unwrap();
    ref_commit(&root, "HEAD").unwrap();
    head_ref(&root).unwrap();
    with_repository_mutation(&fixture.hub, || {
        ingest_source_locked(&fixture.hub, &root, &fixture.head)?;
        remove_private_sandbox_locked(&fixture.hub, &root)
    })
    .unwrap();
    assert!(!marker.exists(), "a planted config ran in daemon git");
    assert!(!root.exists());
}

#[test]
fn reclaim_removes_the_root_and_both_hub_pins() {
    let fixture = fixture();
    let root = private_sandbox(&fixture);
    let id = root_id(&root).unwrap();
    with_repository_mutation(&fixture.hub, || {
        ingest_source_locked(&fixture.hub, &root, &fixture.head).map(|_| ())
    })
    .unwrap();
    assert!(ref_exists(&fixture.hub, &source_pin_ref(id)));
    assert!(ref_exists(&fixture.hub, &ingest_ref(id)));
    with_repository_mutation(&fixture.hub, || {
        remove_private_sandbox_locked(&fixture.hub, &root)
    })
    .unwrap();
    assert!(!root.exists());
    assert!(!ref_exists(&fixture.hub, &source_pin_ref(id)));
    assert!(!ref_exists(&fixture.hub, &ingest_ref(id)));
    // Idempotent for an already-reclaimed id.
    with_repository_mutation(&fixture.hub, || drop_pins_locked(&fixture.hub, id)).unwrap();
}

#[test]
fn a_linked_root_is_never_removed_as_private() {
    let fixture = fixture();
    let linked = git_worktree::allocate(
        &fixture.base,
        Uuid::new_v4(),
        &fixture.hub,
        &fixture.head,
        None,
    )
    .unwrap();
    assert!(remove_private_sandbox_locked(&fixture.hub, &linked.root).is_err());
    assert!(linked.root.exists());
}

#[test]
fn a_successor_allocated_from_a_private_predecessor_clones_the_hub_and_outlives_it() {
    let fixture = fixture();
    let predecessor = private_sandbox(&fixture);
    std::fs::write(predecessor.join("handoff.txt"), "work\n").unwrap();
    git(&predecessor, &["add", "handoff.txt"]);
    git(&predecessor, &["commit", "-q", "-m", "handoff"]);
    let commit = git(&predecessor, &["rev-parse", "HEAD"]);

    let (origin, resolved) =
        super::hub_origin_for_allocation(&predecessor, "HEAD", &fixture.hub).unwrap();
    assert_eq!(resolved, commit);
    assert_eq!(
        std::fs::canonicalize(&origin).unwrap(),
        std::fs::canonicalize(&fixture.hub).unwrap(),
        "the successor's origin is the hub, never the predecessor"
    );
    let successor = with_default_layout_for_test(SandboxLayout::Private, || {
        git_worktree::allocate(&fixture.base, Uuid::new_v4(), &origin, &resolved, None)
    })
    .expect("successor allocation")
    .root;

    // The predecessor goes away; the successor's history survives.
    std::fs::remove_dir_all(&predecessor).unwrap();
    assert_eq!(git(&successor, &["rev-parse", "HEAD"]), commit);
    git(&successor, &["fsck", "--no-dangling"]);
    // A hub origin passes through untouched.
    let (same, source) =
        super::hub_origin_for_allocation(&fixture.hub, &fixture.head, &fixture.hub).unwrap();
    assert_eq!((same, source), (fixture.hub.clone(), fixture.head.clone()));
}

/// Hub #7445 (review #7444): a manager predecessor whose alternates name a hub
/// it built itself (a loose source pin, alternates naming a sibling's store)
/// never makes that hub the successor's allocation origin: the ingest is
/// refused, typed, and nothing is fetched into the fake hub. The real hub,
/// named as the canonical repository, still serves the successor.
#[test]
fn a_successor_never_allocates_from_a_predecessors_fake_hub_7445() {
    use rsid_core::sandbox_git::fake_hub;
    let fixture = fixture();
    let predecessor = private_sandbox(&fixture);
    let sibling = private_sandbox(&fixture);
    std::fs::write(sibling.join("theirs.txt"), "theirs\n").unwrap();
    git(&sibling, &["add", "theirs.txt"]);
    git(&sibling, &["commit", "-q", "-m", "theirs"]);
    std::fs::write(predecessor.join("handoff.txt"), "work\n").unwrap();
    git(&predecessor, &["add", "handoff.txt"]);
    git(&predecessor, &["commit", "-q", "-m", "handoff"]);
    let real_alternates = std::fs::read(predecessor.join(".git/objects/info/alternates")).unwrap();
    let fake = fake_hub::plant(
        &predecessor,
        &fixture.hub,
        Some(&sibling.join(".git/objects")),
    );

    let error = super::hub_origin_for_allocation(&predecessor, "HEAD", &fixture.hub)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(git_worktree::private_layout::PUBLISH_HUB_NOT_CANONICAL),
        "{error}"
    );
    assert!(
        !fake_hub::ingested(&fake, &predecessor),
        "no fetch into the fake hub"
    );
    assert!(!fake_hub::ingested(&fixture.hub, &predecessor));

    std::fs::write(
        predecessor.join(".git/objects/info/alternates"),
        real_alternates,
    )
    .unwrap();
    let (origin, _) = super::hub_origin_for_allocation(&predecessor, "HEAD", &fixture.hub).unwrap();
    assert_eq!(origin, std::fs::canonicalize(&fixture.hub).unwrap());
}

fn commit_in(root: &Path, name: &str) -> String {
    std::fs::write(root.join(name), format!("{name}\n")).unwrap();
    git(root, &["add", name]);
    git(root, &["commit", "-q", "-m", name]);
    git(root, &["rev-parse", "HEAD"])
}

/// Both daemon ingests of the merge queue, operator land and archive purge:
/// the unlocked one the queue calls and the locked one the purge calls.
fn queue_and_purge_ingests(hub: &Path, root: &Path, commit: &str) -> [String; 2] {
    let unlocked = super::ingest_source(hub, root, commit)
        .expect_err("the queue ingest is refused")
        .to_string();
    let locked = with_repository_mutation(hub, || ingest_source_locked(hub, root, commit))
        .expect_err("the purge ingest is refused")
        .to_string();
    [unlocked, locked]
}

/// Hub #7467 (review #7466), variant 1: worker A appends sibling B's store as a
/// second alternates line, then its landing is enqueued (or `rsi land`, or its
/// archive purged). The queue and purge ingests are refused, typed, and the hub
/// never holds B's unpublished commit; A's own commit still ingests.
#[test]
fn a_sibling_store_named_in_the_alternates_never_reaches_the_hub_7467() {
    use git_worktree::private_layout::PUBLISH_HUB_NOT_CANONICAL;
    use rsid_core::sandbox_git::fake_hub;
    let fixture = fixture();
    let (own, sibling) = (private_sandbox(&fixture), private_sandbox(&fixture));
    let theirs = commit_in(&sibling, "secret.txt");
    let alternates = own.join(".git/objects/info/alternates");
    let real = std::fs::read(&alternates).unwrap();
    fake_hub::plant_sibling_alternates(&own, &sibling);
    assert!(fake_hub::holds(&own, &theirs), "the attack is real");

    for error in queue_and_purge_ingests(&fixture.hub, &own, &theirs) {
        assert!(error.contains(PUBLISH_HUB_NOT_CANONICAL), "{error}");
    }
    // A successor fork of A is refused too, never cloned from A directly.
    let error = super::hub_origin_for_allocation(&own, "HEAD", &fixture.hub)
        .expect_err("a successor fork refuses the doubled alternates")
        .to_string();
    assert!(error.contains(PUBLISH_HUB_NOT_CANONICAL), "{error}");
    assert!(
        !fake_hub::holds(&fixture.hub, &theirs),
        "the hub took B's commit"
    );
    assert!(!fake_hub::ingested(&fixture.hub, &own));

    std::fs::write(&alternates, real).unwrap();
    let mine = commit_in(&own, "mine.txt");
    let reference = super::ingest_source(&fixture.hub, &own, &mine).unwrap();
    assert_eq!(git(&fixture.hub, &["rev-parse", &reference]), mine);
    assert!(!fake_hub::holds(&fixture.hub, &theirs));
}

/// Hub #7467 (review #7466), variant 2: worker A symlinks its `.git/objects` to
/// sibling B's store and its branch ref file to B's branch ref, so daemon git
/// in A's tree would resolve B's tip with no SHA known to A. The ref reads the
/// operator land and purge use refuse the symlinked ref, the queue and purge
/// ingests refuse the symlinked store, and the hub never holds B's commit.
#[test]
fn a_symlinked_store_and_branch_ref_never_carry_a_siblings_tip_7467() {
    use rsid_core::sandbox_git::fake_hub;
    let fixture = fixture();
    let (own, sibling) = (private_sandbox(&fixture), private_sandbox(&fixture));
    let theirs = commit_in(&sibling, "secret.txt");
    let own_branch = head_ref(&own).unwrap().unwrap();
    assert_eq!(
        fake_hub::plant_symlinked_store_and_ref(&own, &sibling),
        theirs
    );
    assert_eq!(
        git(&own, &["rev-parse", "HEAD"]),
        theirs,
        "the attack is real"
    );

    for read in [
        ref_commit(&own, "HEAD").map(drop),
        ref_commit(&own, &own_branch).map(drop),
        head_ref(&own).map(drop),
    ] {
        let error = read.expect_err("a symlinked ref is refused").to_string();
        assert!(error.contains("is a symlink"), "{error}");
    }
    let error = super::hub_origin_for_allocation(&own, "HEAD", &fixture.hub)
        .expect_err("a successor fork refuses the symlinked ref")
        .to_string();
    assert!(error.contains("is a symlink"), "{error}");
    for error in queue_and_purge_ingests(&fixture.hub, &own, &theirs) {
        // The chain check names the symlinked store first (#7187); the #7368
        // symlink refusal and the fence stand behind it.
        assert!(
            error.contains(git_worktree::private_layout::PUBLISH_HUB_NOT_CANONICAL),
            "{error}"
        );
    }
    assert!(
        !fake_hub::holds(&fixture.hub, &theirs),
        "the hub took B's commit"
    );
    assert!(!fake_hub::ingested(&fixture.hub, &own));
}

/// Hub #7439: the queue/land/purge ingest and the successor allocation
/// (`hub_origin_for_allocation`) carry git's fsck and one publication's bound.
/// A malformed commit is refused `ingest_malformed` and an over-bound one
/// `ingest_too_large`; neither reaches the hub. Without the test bound the
/// well-formed commit ingests.
#[test]
fn the_queue_purge_and_successor_ingests_are_fsck_checked_and_bounded_7439() {
    use git_worktree::private_layout::{
        INGEST_MALFORMED, INGEST_TOO_LARGE, IngestBound, hold_ingest_bound_for_test,
    };
    use rsid_core::sandbox_git::fake_hub;
    let fixture = fixture();
    let bad = private_sandbox(&fixture);
    let malformed = fake_hub::commit_malformed(&bad);
    for error in queue_and_purge_ingests(&fixture.hub, &bad, &malformed) {
        assert!(error.contains(INGEST_MALFORMED), "{error}");
    }
    let error = super::hub_origin_for_allocation(&bad, "HEAD", &fixture.hub)
        .expect_err("a successor fork of a malformed commit is refused")
        .to_string();
    assert!(error.contains(INGEST_MALFORMED), "{error}");
    assert!(!fake_hub::holds(&fixture.hub, &malformed));

    let big = private_sandbox(&fixture);
    let commit = commit_in(&big, "work.txt");
    let tiny = IngestBound {
        max_objects: 1,
        max_bytes: u64::MAX,
    };
    {
        let _held = hold_ingest_bound_for_test(&big, tiny);
        for error in queue_and_purge_ingests(&fixture.hub, &big, &commit) {
            assert!(error.contains(INGEST_TOO_LARGE), "{error}");
        }
        let error = super::hub_origin_for_allocation(&big, "HEAD", &fixture.hub)
            .expect_err("an over-bound successor fork is refused")
            .to_string();
        assert!(error.contains(INGEST_TOO_LARGE), "{error}");
    }
    assert!(!fake_hub::holds(&fixture.hub, &commit));
    super::ingest_source(&fixture.hub, &big, &commit).unwrap();
    assert!(fake_hub::holds(&fixture.hub, &commit));
}

/// Hub #7456: the commit reaches a refspec and a revision list only as a full
/// hex id, on every ingest path.
#[test]
fn an_ingest_names_only_a_full_commit_id_7456() {
    let fixture = fixture();
    let root = private_sandbox(&fixture);
    for commit in ["HEAD", "--all", &fixture.head[..12], "+refs/heads/x"] {
        for error in queue_and_purge_ingests(&fixture.hub, &root, commit) {
            assert!(error.contains("not a full commit id"), "{commit}: {error}");
        }
    }
}
