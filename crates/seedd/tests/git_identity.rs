//! A commit in a session's sandbox has the identity it would have in the
//! project's checkout, and nothing else of the checkout's configuration
//! comes with it.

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

/// The identity comes through the user's `includeIf` on the checkout's path
/// and a nested include; the checkout's configuration names programs, and an
/// included file does too. Only the identity reaches the sandbox.
#[test]
fn includes_follow_the_checkout_and_only_the_identity_is_carried() {
    if support::skip_if_already_seatbelt_confined(
        "includes_follow_the_checkout_and_only_the_identity_is_carried",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (daemon, checkout) = started(&base, Some(MACHINE_USER));
    append(
        &daemon.user_home.join(".gitconfig"),
        &format!(
            "[includeIf \"gitdir:{}/\"]\n\tpath = work.inc\n",
            checkout.display()
        ),
    );
    append(
        &daemon.user_home.join("work.inc"),
        "[user]\n\tname = Included Person\n[include]\n\tpath = ~/nested.inc\n\
         [core]\n\thooksPath = /nonexistent/included-hooks\n",
    );
    append(
        &daemon.user_home.join("nested.inc"),
        "[user]\n\temail = included@example.invalid\n",
    );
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

    assert_commit_by(&sandbox, "Included Person <included@example.invalid>");
    let local = git(&sandbox, &["config", "--local", "--list"]).to_lowercase();
    for carried in [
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

/// With no identity anywhere the worker's own fallback applies, as before;
/// a configuration git cannot read refuses the launch, so that the user's
/// global identity is never used in the project's place unnoticed.
#[test]
fn no_identity_keeps_the_fallback_and_an_unreadable_one_refuses_the_launch() {
    if support::skip_if_already_seatbelt_confined(
        "no_identity_keeps_the_fallback_and_an_unreadable_one_refuses_the_launch",
    ) {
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

    append(&daemon.user_home.join("broken.inc"), "[user\n");
    append(
        &daemon.user_home.join(".gitconfig"),
        &format!(
            "{MACHINE_USER}[includeIf \"gitdir:{}/\"]\n\tpath = broken.inc\n",
            checkout.display()
        ),
    );
    let refused = launch(&daemon, &checkout).expect_err("an unreadable identity");
    assert!(refused.contains("commit identity"), "{refused}");
}
