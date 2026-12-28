//! Only the checkout-local commit identity is copied into a sandbox.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rsi_common::types::{Session, SessionProvider, SessionStatus};
use serde_json::json;
use support::{FENCED_CLAUDE, Instance, disk_scratch, git, repository};
use uuid::Uuid;

const MACHINE_USER: &str = "[user]\n\tname = Machine User\n\temail = private@example.invalid\n";

fn launch(daemon: &Instance, checkout: &Path) -> Result<Uuid, String> {
    let launched = daemon.client().call(
        "LaunchSession",
        json!({
            "query": "commit", "title": null, "working_dir": checkout,
            "provider": SessionProvider::Claude, "model": "fake-model",
            "system_prompt": null, "session_kind": null, "project_id": null,
            "max_retries": null, "effort": null, "parent_id": null,
            "sandbox": null, "tags": ["seed-test"], "workflow_id": null,
            "workflow_id_override": null,
        }),
    );
    launched
        .map(|value| serde_json::from_value(value["session_id"].clone()).expect("session id"))
        .map_err(|error| error.message)
}

/// Run the stand-in's one turn (it commits in its sandbox) and return the
/// session and its sandbox.
fn committed(daemon: &Instance, checkout: &Path) -> (Uuid, PathBuf) {
    let id = launch(daemon, checkout)
        .unwrap_or_else(|error| panic!("launch: {error}\n{}", daemon.stderr()));
    let mut client = daemon.client();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let session: Session = client.read("GetSession", json!({ "session_id": id }));
        if session.status == SessionStatus::Completed {
            let root = session.sandbox_root.expect("a sandboxed session");
            assert_eq!(
                git(&root, &["log", "-1", "--format=%s"]),
                "stand-in commit",
                "{}",
                daemon.stderr()
            );
            return (id, root);
        }
        assert!(
            Instant::now() < deadline,
            "the turn did not settle: {session:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Author and committer of the sandbox's last commit must both be `who`.
fn assert_commit_by(sandbox: &Path, who: &str) {
    assert_eq!(
        git(sandbox, &["log", "-1", "--format=%an <%ae>|%cn <%ce>"]),
        format!("{who}|{who}")
    );
}

fn started(base: &Path, global: Option<&str>) -> (Instance, PathBuf) {
    let daemon = Instance::start(base, "one");
    daemon.install_provider(FENCED_CLAUDE);
    if let Some(global) = global {
        std::fs::write(daemon.user_home.join(".gitconfig"), global).expect("global config");
    }
    (daemon, repository(&base.join("checkout")))
}

fn append(path: &Path, text: &str) {
    let before = std::fs::read_to_string(path).unwrap_or_default();
    std::fs::write(path, format!("{before}{text}")).expect("configuration");
}

#[test]
fn a_sandbox_commit_has_the_identity_of_the_projects_checkout() {
    if support::skip_if_already_seatbelt_confined(
        "a_sandbox_commit_has_the_identity_of_the_projects_checkout",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, Some(MACHINE_USER));
    git(&checkout, &["config", "user.name", "Project Person"]);
    git(
        &checkout,
        &["config", "user.email", "project@example.invalid"],
    );
    git(&checkout, &["config", "user.useConfigOnly", "true"]);

    let (_, sandbox) = committed(&daemon, &checkout);

    assert_commit_by(&sandbox, "Project Person <project@example.invalid>");
    assert_eq!(
        git(&sandbox, &["config", "--local", "user.useconfigonly"]),
        "true"
    );
}

#[test]
fn global_identity_and_checkout_programs_are_not_copied() {
    if support::skip_if_already_seatbelt_confined(
        "global_identity_and_checkout_programs_are_not_copied",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, Some(MACHINE_USER));
    let planted = base.join("planted");
    let program = planted.display();
    append(
        &checkout.join(".git/config"),
        &format!(
            "[core]\n\thooksPath = {program}\n\tfsmonitor = {program}\n\
             [credential]\n\thelper = !{program}\n\
             [filter \"planted\"]\n\tclean = {program}\n\tsmudge = {program}\n\
             \tprocess = {program}\n\
             [user]\n\tsigningKey = PLANTED\n\
             [commit]\n\tgpgSign = true\n\
             [gpg]\n\tprogram = {program}\n"
        ),
    );

    let (_, sandbox) = committed(&daemon, &checkout);

    assert_commit_by(&sandbox, "Machine User <private@example.invalid>");
    let local = git(&sandbox, &["config", "--local", "--list"]).to_lowercase();
    for carried in [
        "user.",
        "hookspath",
        "fsmonitor",
        "credential.",
        "filter.",
        "signingkey",
        "gpg",
        "include",
        "planted",
    ] {
        assert!(
            !local.lines().any(|line| line
                .split_once('=')
                .is_some_and(|(key, _)| key.contains(carried))),
            "{carried} reached the sandbox:\n{local}"
        );
    }
}

#[test]
fn no_identity_keeps_the_worker_fallback() {
    if support::skip_if_already_seatbelt_confined("no_identity_keeps_the_worker_fallback") {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, None);

    let (id, sandbox) = committed(&daemon, &checkout);

    let short = &id.to_string()[..8];
    assert_commit_by(
        &sandbox,
        &format!("rsi worker {short} <seed-worker-{short}@rsi.invalid>"),
    );
    let local = git(&sandbox, &["config", "--local", "--list"]);
    assert!(!local.contains("user."), "{local}");
}

#[test]
fn a_linked_worktree_uses_the_shared_local_identity() {
    if support::skip_if_already_seatbelt_confined(
        "a_linked_worktree_uses_the_shared_local_identity",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, Some(MACHINE_USER));
    git(&checkout, &["worktree", "add", "--detach", "../linked"]);
    append(
        &checkout.join(".git/config"),
        "[user]\n name = Shared\n email = shared@example.invalid\n useConfigOnly\n",
    );

    let (_, sandbox) = committed(&daemon, &base.join("linked"));
    assert_commit_by(&sandbox, "Shared <shared@example.invalid>");
    assert_eq!(
        git(
            &sandbox,
            &["config", "--local", "--bool", "user.useConfigOnly"]
        ),
        "true"
    );
}

#[test]
fn invalid_identity_refuses_launch_before_store_or_sandbox_creation() {
    if support::skip_if_already_seatbelt_confined(
        "invalid_identity_refuses_launch_before_store_or_sandbox_creation",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, Some(MACHINE_USER));
    let config = checkout.join(".git/config");
    let original = std::fs::read_to_string(&config).expect("local config");
    for (setting, reason) in [
        ("name", "user.name"),
        ("email", "user.email"),
        ("useConfigOnly = maybe", "boolean"),
    ] {
        std::fs::write(&config, format!("{original}[user]\n {setting}\n")).unwrap();
        let refused = launch(&daemon, &checkout).expect_err("invalid local identity");
        assert!(refused.contains(reason), "{setting}: {refused}");
        for dir in ["object-stores", "sandboxes"] {
            assert_eq!(
                std::fs::read_dir(daemon.home.join(dir)).unwrap().count(),
                0,
                "{dir}"
            );
        }
    }
}
