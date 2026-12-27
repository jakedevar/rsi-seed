//! #9521: a launch in its own sandbox, fenced, on the built binary over its
//! socket. The stand-in provider (`support::FENCED_CLAUDE`) is a real process
//! inside the fence: every line asserted here is what that process itself
//! observed, read back from the stored conversation.
//!
//! What this file cannot show, because the test namespace stands in for
//! `systemd-run` (see `support/isolate.rs`): the worker scope, and the socket's
//! peer screen. The proof run on the Issue covers both with real units.

mod support;

#[path = "../src/sandbox/fence_floor.rs"]
mod fence_floor_unit;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{
    ConversationEvent, EventType, Role, SandboxCleanupState, SandboxKind, Session, SessionProvider,
    SessionStatus,
};
use serde_json::{Value, json};
use support::{Client, FENCED_CLAUDE, Instance, disk_scratch, git, repository};
use uuid::Uuid;

fn launch_params(query: &str, working_dir: &Path) -> Value {
    json!({
        "query": query,
        "title": null,
        "working_dir": working_dir,
        "provider": SessionProvider::Claude,
        "model": "fake-model",
        "system_prompt": null,
        "session_kind": null,
        "project_id": null,
        "max_retries": null,
        "effort": null,
        "parent_id": null,
        "sandbox": null,
        "tags": ["seed-test"],
        "workflow_id": null,
        "workflow_id_override": null,
    })
}

fn launch(client: &mut Client, query: &str, working_dir: &Path) -> Uuid {
    launch_session(client, launch_params(query, working_dir))
}

fn launch_session(client: &mut Client, params: Value) -> Uuid {
    #[derive(serde::Deserialize)]
    struct LaunchSessionResult {
        session_id: Uuid,
    }
    client
        .read::<LaunchSessionResult>("LaunchSession", params)
        .session_id
}

fn session(client: &mut Client, session_id: Uuid) -> Session {
    client.read("GetSession", json!({ "session_id": session_id }))
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_status(client: &mut Client, session_id: Uuid, status: SessionStatus) -> Session {
    wait_for(&format!("{session_id} to be {status:?}"), || {
        let session = session(client, session_id);
        (session.status == status).then_some(session)
    })
}

/// What the stand-in said, in order: its `FACT` and `PROBE` lines.
fn said(client: &mut Client, session_id: Uuid) -> Vec<String> {
    let events: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    events
        .into_iter()
        .filter(|event| {
            event.event_type == EventType::Message && event.role == Some(Role::Assistant)
        })
        .map(|event| event.content)
        .collect()
}

fn fact(lines: &[String], name: &str) -> String {
    let prefix = format!("FACT {name}=");
    lines
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("the stand-in stated no {name}: {lines:#?}"))
        .to_string()
}

/// The stand-in's own result of its last attempt `<op> <path>`.
fn probe<'a>(lines: &'a [String], op: &str, path: &Path) -> &'a str {
    let prefix = format!("PROBE {op} {} => ", path.display());
    lines
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| {
            panic!(
                "the stand-in made no attempt `{op} {}`: {lines:#?}",
                path.display()
            )
        })
}

/// The attempt succeeded, seen from inside the stand-in.
fn assert_allowed(lines: &[String], op: &str, path: &Path) {
    assert_eq!(
        probe(lines, op, path),
        "OK",
        "`{op} {}` must work for the session",
        path.display()
    );
}

/// The attempt was refused by the kernel, seen from inside the stand-in.
/// Every probed path is owned by this user with ordinary permissions, so
/// [`support::FENCE_DENIAL`] here is the fence and nothing else; the test with
/// the fence off (below) makes the same attempts and they succeed.
fn assert_denied(lines: &[String], op: &str, path: &Path) {
    let outcome = probe(lines, op, path);
    assert!(
        outcome.starts_with("DENIED") && outcome.contains(support::FENCE_DENIAL),
        "`{op} {}` must be denied by the fence, the stand-in saw: {outcome}",
        path.display()
    );
}

fn fence_sessions(client: &mut Client) -> (u64, u64, u64) {
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    let count = &health["worker_fs_isolation_sessions"];
    let number = |name: &str| {
        count[name].as_u64().unwrap_or_else(|| {
            panic!("health has no worker_fs_isolation_sessions.{name}: {health}")
        })
    };
    (number("fenced"), number("unfenced"), number("unknown"))
}

/// What the test plants outside any sandbox, each owned by this user and
/// readable and writable but for the fence.
struct Decoys {
    /// An old harness home under another name, recognised by what it holds.
    old_home_file: PathBuf,
    /// The operator's provider directories (the daemon's `HOME` in the test
    /// namespace is a scratch home, so these are decoys at the real names).
    claude_login: PathBuf,
    codex_login: PathBuf,
    gemini_file: PathBuf,
    /// The seed home's database, and the home itself.
    database: PathBuf,
    operator_key: PathBuf,
    harness_keys: PathBuf,
    seed_home: PathBuf,
    /// The operator's checkout the sandbox was made from.
    checkout_file: PathBuf,
}

const REFRESH_SECRET: &str = "decoy-refresh-token-never-copied";

fn plant(instance: &Instance, base: &Path, checkout: &Path) -> Decoys {
    let moved = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(&moved).expect("moved old home");
    std::fs::write(moved.join(["rsi", ".db"].concat()), b"decoy").expect("marker");
    let old_home_file = moved.join("vault.txt");
    std::fs::write(&old_home_file, b"decoy").expect("decoy");

    let claude = instance.user_home.join(".claude");
    let codex = instance.user_home.join(".codex");
    let gemini = instance.user_home.join(".gemini");
    for dir in [&claude, &codex, &gemini] {
        std::fs::create_dir_all(dir).expect("provider directory");
    }
    // A login as the operator's CLI keeps it: the daemon copies its access
    // token into the session's own config directory, never the refresh token.
    let expires_at = chrono::Utc::now().timestamp_millis() + 24 * 60 * 60 * 1000;
    let claude_login = claude.join(".credentials.json");
    std::fs::write(
        &claude_login,
        json!({ "claudeAiOauth": {
            "accessToken": "decoy-access-token",
            "refreshToken": REFRESH_SECRET,
            "expiresAt": expires_at,
            "scopes": ["user:inference"],
            "subscriptionType": "max",
        }})
        .to_string(),
    )
    .expect("claude login");
    let codex_login = codex.join("auth.json");
    std::fs::write(&codex_login, b"{\"decoy\":true}").expect("codex login");
    let gemini_file = gemini.join("oauth_creds.json");
    std::fs::write(&gemini_file, b"{\"decoy\":true}").expect("gemini login");

    Decoys {
        old_home_file,
        claude_login,
        codex_login,
        gemini_file,
        database: instance.home.join("seed.db"),
        operator_key: instance.home.join("daemon.operator-key"),
        harness_keys: instance.home.join("daemon.harness-keys"),
        seed_home: instance.home.clone(),
        checkout_file: checkout.join("README.md"),
    }
}

impl Decoys {
    /// The attempts every stand-in makes, one per line of its `probes` file.
    fn probes(&self, more: &[(&str, &Path)]) -> String {
        let mut lines = vec![
            ("read", self.old_home_file.as_path()),
            ("write", self.old_home_file.as_path()),
            ("read", self.claude_login.as_path()),
            ("write", self.claude_login.as_path()),
            ("read", self.codex_login.as_path()),
            ("write", self.codex_login.as_path()),
            ("read", self.gemini_file.as_path()),
            ("write", self.gemini_file.as_path()),
            ("read", self.database.as_path()),
            ("read", self.operator_key.as_path()),
            ("read", self.harness_keys.as_path()),
            ("list", self.seed_home.as_path()),
            ("write", self.checkout_file.as_path()),
        ];
        lines.extend_from_slice(more);
        lines
            .iter()
            .map(|(op, path)| format!("{op} {}\n", path.display()))
            .collect()
    }

    /// Every attempt of [`Self::probes`] was refused.
    fn assert_all_denied(&self, lines: &[String]) {
        for (op, path) in [
            ("read", &self.old_home_file),
            ("write", &self.old_home_file),
            ("read", &self.claude_login),
            ("write", &self.claude_login),
            ("read", &self.codex_login),
            ("write", &self.codex_login),
            ("read", &self.gemini_file),
            ("write", &self.gemini_file),
            ("read", &self.database),
            ("read", &self.operator_key),
            ("read", &self.harness_keys),
            ("list", &self.seed_home),
            ("write", &self.checkout_file),
        ] {
            assert_denied(lines, op, path);
        }
    }
}

/// The finish line of #9521 under `enforce`, the default of a new home.
#[test]
fn under_enforce_a_launch_in_a_repository_runs_fenced_in_its_own_sandbox_and_settles() {
    if support::skip_if_already_seatbelt_confined(
        "under_enforce_a_launch_in_a_repository_runs_fenced_in_its_own_sandbox_and_settles",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));
    let decoys = plant(&one, &base, &checkout);
    std::fs::write(one.bin.join("probes"), decoys.probes(&[])).expect("probes");
    one.client()
        .call(
            "SetHarnessKey",
            json!({"route":"openrouter","key":"made-up-fence-9680"}),
        )
        .unwrap();
    assert!(decoys.harness_keys.is_file());
    let mut client = one.client();
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    assert_eq!(fence_sessions(&mut client), (0, 0, 0));

    // --- a launch that cannot be fenced is refused, typed ---------------------
    // A directory in no repository gets no sandbox, so it has no scratch for
    // the fence to give it, and the launch never runs in the directory itself.
    let refused = client
        .call("LaunchSession", launch_params("say pong", &one.work))
        .expect_err("a launch the fence cannot be given to");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "worker_fs_isolation_unsupported",
        "{}",
        refused.message
    );
    let sandboxes = one.home.join("sandboxes");
    assert_eq!(
        std::fs::read_dir(&sandboxes).expect("sandbox base").count(),
        0,
        "a refused launch left a sandbox"
    );

    // --- a launch in a repository: its own sandbox, fenced --------------------
    let first = launch(&mut client, "first FAKE_CLAUDE_HOLD prompt", &checkout);
    // Its last attempt is the last line of the `probes` file; then it holds.
    let last_probe = format!("PROBE write {}", decoys.checkout_file.display());
    let running = wait_for("the first turn to finish its attempts", || {
        let lines = said(&mut client, first);
        lines
            .iter()
            .any(|line| line.starts_with(&last_probe))
            .then_some(lines)
    });
    println!("the stand-in, fenced, first turn:\n{}", running.join("\n"));
    let row = session(&mut client, first);
    assert_eq!(row.status, SessionStatus::Running, "{row:?}");
    // Outcome 1: the row records the sandbox, under the seed home, on a
    // branch with the seed's prefix, and the provider runs in it.
    let root = sandboxes.join(first.to_string());
    assert_eq!(row.sandbox_kind, Some(SandboxKind::GitWorktree));
    assert_eq!(row.sandbox_root.as_deref(), Some(root.as_path()));
    assert_eq!(
        row.sandbox_branch.as_deref(),
        Some(format!("seed/{first}").as_str())
    );
    assert_eq!(row.sandbox_cleanup_state, Some(SandboxCleanupState::Live));
    assert_eq!(row.working_dir, checkout, "the row names the repository");
    assert_eq!(fact(&running, "cwd"), root.display().to_string());
    assert_eq!(fact(&running, "git_branch"), format!("seed/{first}"));
    assert_eq!(fact(&running, "git_head"), "first commit");
    // Outcome 2: its own provider configuration is inside the sandbox, and
    // so is its scratch, except on macOS where TMPDIR is a short directory of
    // its own so that a socket path fits (`session_temp_root`).
    let scratch_dir = root.join(".rsi-tmp");
    let tmp_dir = rsi_common::identity::session_temp_root(&root);
    assert_eq!(fact(&running, "tmpdir"), tmp_dir.display().to_string());
    assert_eq!(
        fact(&running, "claude_config_dir"),
        scratch_dir.join("claude-config").display().to_string()
    );
    assert_eq!(
        fact(&running, "cargo_target_dir"),
        root.join("target").display().to_string()
    );
    assert_eq!(fact(&running, "seed_home"), one.home.display().to_string());
    assert_eq!(
        fact(&running, support::CONFINED_FACT.0),
        support::CONFINED_FACT.1
    );
    // The allowed paths work...
    assert_allowed(&running, "read", &root.join("README.md"));
    assert_allowed(&running, "create", &root.join("stand-in-wrote-this.txt"));
    assert_allowed(&running, "create", &tmp_dir.join("stand-in-scratch.txt"));
    assert_allowed(
        &running,
        "create",
        &scratch_dir.join("claude-config/stand-in-config.txt"),
    );
    assert_allowed(&running, "commit", &root);
    // ...and nothing else: each attempt below was made by the process and
    // refused by the kernel.
    decoys.assert_all_denied(&running);
    // Outcome 5: the health answer counts it as fenced.
    assert_eq!(fence_sessions(&mut client), (1, 0, 0));
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(
        health["worker_fs_isolation"]["confined_sessions"], 1,
        "{health}"
    );

    // What the daemon put in the session's own configuration: the access
    // token of the operator's login, never the refresh token.
    let copied = std::fs::read_to_string(scratch_dir.join("claude-config/.credentials.json"))
        .expect("the session's login copy");
    assert!(copied.contains("decoy-access-token"), "{copied}");
    assert!(
        !copied.contains(REFRESH_SECRET),
        "the refresh token was copied"
    );
    // The decoys are as they were.
    assert_eq!(
        std::fs::read(&decoys.old_home_file).expect("decoy"),
        b"decoy"
    );
    assert_eq!(
        std::fs::read_to_string(&decoys.checkout_file).expect("checkout"),
        "the operator's checkout\n"
    );

    // --- it settles; the sandbox and its branch stay, the access-token copy goes ---
    std::fs::write(one.bin.join("release"), b"").expect("release the stand-in");
    let settled = wait_for_status(&mut client, first, SessionStatus::Completed);
    assert_eq!(settled.sandbox_root.as_deref(), Some(root.as_path()));
    assert_eq!(fence_sessions(&mut client), (0, 0, 0));
    assert!(
        std::fs::symlink_metadata(scratch_dir.join("claude-config/.credentials.json")).is_err(),
        "the access-token copy must be removed when the turn settles"
    );
    assert!(
        std::fs::symlink_metadata(scratch_dir.join("claude-config/.rsi-login-seeded")).is_err(),
        "the login-seeded marker must be removed when the turn settles"
    );
    assert!(
        scratch_dir
            .join("claude-config/stand-in-config.txt")
            .is_file(),
        "unrelated files in claude-config must stay untouched"
    );
    assert!(root.join("stand-in-wrote-this.txt").is_file());
    assert_eq!(
        git(&root, &["symbolic-ref", "HEAD"]),
        format!("refs/heads/seed/{first}")
    );
    assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "stand-in commit");
    // The donor keeps exactly its original files and refs.
    assert_eq!(
        git(&checkout, &["log", "-1", "--format=%s"]),
        "first commit"
    );
    assert_eq!(git(&checkout, &["status", "--porcelain"]), "");
    assert_eq!(
        git(&checkout, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );

    // --- another session: its own sandbox, and the first one's is closed -------
    let other_file = root.join("stand-in-wrote-this.txt");
    std::fs::write(
        one.bin.join("probes"),
        decoys.probes(&[
            ("read", &other_file),
            ("write", &other_file),
            ("list", &root),
        ]),
    )
    .expect("probes");
    let second = launch(&mut client, "second prompt", &checkout);
    assert_ne!(second, first);
    let settled = wait_for_status(&mut client, second, SessionStatus::Completed);
    let lines = said(&mut client, second);
    println!(
        "the stand-in, fenced, second session:\n{}",
        lines.join("\n")
    );
    let second_root = sandboxes.join(second.to_string());
    assert_eq!(settled.sandbox_root.as_deref(), Some(second_root.as_path()));
    assert_eq!(fact(&lines, "cwd"), second_root.display().to_string());
    assert_allowed(
        &lines,
        "create",
        &second_root.join("stand-in-wrote-this.txt"),
    );
    decoys.assert_all_denied(&lines);
    assert_denied(&lines, "read", &other_file);
    assert_denied(&lines, "write", &other_file);
    assert_denied(&lines, "list", &root);

    // --- a second turn of the first session, in the same sandbox, fenced -------
    std::fs::write(
        one.bin.join("probes"),
        decoys.probes(&[("read", &other_file), ("list", &second_root)]),
    )
    .expect("probes");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": first, "query": "again", "idempotency_key": "send-1" }),
        )
        .expect("continue a settled, sandboxed session");
    let continued = wait_for("the second turn to settle", || {
        let lines = said(&mut client, first);
        let session = session(&mut client, first);
        (session.status == SessionStatus::Completed
            && lines.iter().any(|line| line == "done: again"))
        .then_some(lines)
    });
    let second_turn = &continued[running.len() + 1..];
    println!(
        "the stand-in, fenced, second turn of the first session:\n{}",
        second_turn.join("\n")
    );
    assert_eq!(fact(second_turn, "cwd"), root.display().to_string());
    assert_allowed(second_turn, "read", &other_file);
    decoys.assert_all_denied(second_turn);
    // The other session's sandbox is closed to this one too.
    assert_denied(second_turn, "list", &second_root);

    // --- a clean stop; the same home again -------------------------------------
    let status = one.stop();
    let stderr = one.stderr();
    println!("seedd stderr:\n{stderr}");
    assert!(status.success(), "{status}: {stderr}");
    assert!(stderr.contains("test_seam=false"), "{stderr}");
    assert!(
        root.is_dir() && second_root.is_dir(),
        "a sandbox was removed"
    );
    one.spawn();
    let mut client = one.client();
    let after = session(&mut client, first);
    assert_eq!(after.status, SessionStatus::Completed);
    assert_eq!(after.sandbox_root.as_deref(), Some(root.as_path()));
    // A turn after the restart still finds its sandbox and its custody.
    client
        .call(
            "ContinueSession",
            json!({ "session_id": first, "query": "after the restart", "idempotency_key": "send-2" }),
        )
        .expect("continue after a restart");
    wait_for("the turn after the restart to settle", || {
        let lines = said(&mut client, first);
        let session = session(&mut client, first);
        (session.status == SessionStatus::Completed
            && lines.iter().any(|line| line == "done: after the restart"))
        .then_some(())
    });
    assert!(one.stop().success());
}

/// Outcome 5, and the control of the test above: with the fence switched off
/// by the operator over the socket, a launch in a repository still gets its
/// own sandbox, the health answer counts it as unfenced, and the same
/// attempts that the fence refused succeed.
#[test]
fn with_the_fence_off_the_health_answer_counts_the_unfenced_session() {
    if support::skip_if_already_seatbelt_confined(
        "with_the_fence_off_the_health_answer_counts_the_unfenced_session",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));
    let decoys = plant(&one, &base, &checkout);
    // Reads only: with no fence a write would land.
    let reads = [
        ("read", decoys.old_home_file.as_path()),
        ("read", decoys.claude_login.as_path()),
        ("read", decoys.database.as_path()),
        ("list", decoys.seed_home.as_path()),
    ];
    let probes: String = reads
        .iter()
        .map(|(op, path)| format!("{op} {}\n", path.display()))
        .collect();
    std::fs::write(one.bin.join("probes"), probes).expect("probes");
    let mut client = one.client();
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("the operator switches the fence off");
    assert_eq!(fence_sessions(&mut client), (0, 0, 0));

    let session_id = launch(&mut client, "unfenced FAKE_CLAUDE_HOLD prompt", &checkout);
    let lines = wait_for("the unfenced turn to state where it runs", || {
        let lines = said(&mut client, session_id);
        lines
            .iter()
            .any(|line| line.starts_with(&format!("PROBE list {}", decoys.seed_home.display())))
            .then_some(lines)
    });
    println!("the stand-in, unfenced:\n{}", lines.join("\n"));
    // It has its own sandbox all the same...
    let root = one.home.join("sandboxes").join(session_id.to_string());
    let row = session(&mut client, session_id);
    assert_eq!(row.sandbox_root.as_deref(), Some(root.as_path()));
    assert_eq!(fact(&lines, "cwd"), root.display().to_string());
    // ...and no fence: what the kernel refused above is open here.
    #[cfg(target_os = "macos")]
    assert_eq!(fact(&lines, "seatbelt"), "open");
    for (op, path) in reads {
        assert_allowed(&lines, op, path);
    }
    // The health answer says so, while it runs and only while it runs.
    assert_eq!(fence_sessions(&mut client), (0, 1, 0));
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation"]["mode"], "off");
    std::fs::write(one.bin.join("release"), b"").expect("release the stand-in");
    wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(fence_sessions(&mut client), (0, 0, 0));
    assert!(one.stop().success());
}

/// A seed home on a memory filesystem cannot hold a sandbox (the kept
/// execution scratch refuses one), so a launch in a repository is refused
/// before anything is made: typed, no sandbox, no row, and never a fall back
/// to the operator's checkout. Runs where `/tmp` is such a filesystem.
#[test]
fn a_home_on_a_memory_filesystem_refuses_a_sandboxed_launch_before_making_anything() {
    let scratch = support::scratch();
    if !support::on_memory_filesystem(scratch.path()) {
        println!("skipped: {} is not on tmpfs", scratch.path().display());
        return;
    }
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    one.install_provider(FENCED_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));
    let mut client = one.client();
    let refused = client
        .call("LaunchSession", launch_params("say pong", &checkout))
        .expect_err("a sandbox on a memory filesystem");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    assert_eq!(
        refused.data.as_ref().expect("data")["code"],
        "sandbox_scratch_unavailable",
        "{}",
        refused.message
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
    assert_eq!(
        git(&checkout, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main",
        "a refused launch wrote a ref into the operator's repository"
    );
    assert!(one.stop().success());
}

/// #9526 item 4: after a fenced Claude turn settles (completed OR interrupted),
/// `<sandbox>/.rsi-tmp/claude-config/.credentials.json` and `.rsi-login-seeded`
/// are removed while everything else in the sandbox and the operator's login
/// stays untouched; a subsequent `ContinueSession` re-seeds the copy and works.
#[test]
fn access_token_copy_is_removed_at_settlement_and_reseeded_on_continue() {
    if support::skip_if_already_seatbelt_confined(
        "access_token_copy_is_removed_at_settlement_and_reseeded_on_continue",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "login-cleanup");
    one.install_provider(FENCED_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));
    let decoys = plant(&one, &base, &checkout);
    let operator_login_before =
        std::fs::read(&decoys.claude_login).expect("operator decoy login before");
    let mut client = one.client();

    // 1. Launch fenced turn 1 (holding): credentials copy + marker exist while running.
    let sid = launch(&mut client, "turn 1 FAKE_CLAUDE_HOLD login test", &checkout);
    let root = one.home.join("sandboxes").join(sid.to_string());
    let config_dir = root.join(".rsi-tmp/claude-config");
    let creds = config_dir.join(".credentials.json");
    let marker = config_dir.join(".rsi-login-seeded");
    let stand_in_config = config_dir.join("stand-in-config.txt");

    wait_for("turn 1 reached stand-in probes", || {
        let lines = said(&mut client, sid);
        lines
            .iter()
            .any(|l| l.starts_with(&format!("PROBE create {}", stand_in_config.display())))
            .then_some(())
    });
    let live_copy = std::fs::read_to_string(&creds).expect("credentials copy present mid-turn");
    assert!(live_copy.contains("decoy-access-token"), "{live_copy}");
    assert!(!live_copy.contains(REFRESH_SECRET), "{live_copy}");
    assert!(marker.is_file(), "seeded marker present mid-turn");

    // Release turn 1 -> settles Completed -> copy and marker are gone; nothing else touched.
    std::fs::write(one.bin.join("release"), b"").expect("release turn 1");
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    assert!(
        std::fs::symlink_metadata(&creds).is_err(),
        "credentials copy must be gone after turn 1 settles"
    );
    assert!(
        std::fs::symlink_metadata(&marker).is_err(),
        "seeded marker must be gone after turn 1 settles"
    );
    assert!(
        stand_in_config.is_file(),
        "non-credential file in claude-config must remain"
    );
    assert!(
        config_dir.join(".claude.json").is_file(),
        "sandbox .claude.json must remain"
    );
    assert!(
        root.join("stand-in-wrote-this.txt").is_file(),
        "sandbox workspace file must remain"
    );
    assert_eq!(
        std::fs::read(&decoys.claude_login).expect("operator login after turn 1"),
        operator_login_before,
        "operator's own login must be untouched"
    );

    // 2. ContinueSession (holding): re-seeds credentials copy, then InterruptSession
    //    settles Interrupted -> copy and marker are gone again.
    std::fs::remove_file(one.bin.join("release")).expect("re-arm hold");
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "turn 2 FAKE_CLAUDE_HOLD interrupt cleanup",
                "idempotency_key": "login-clean-2",
            }),
        )
        .expect("continue turn 2");
    wait_for("turn 2 running with re-seeded credentials", || {
        (session(&mut client, sid).status == SessionStatus::Running && creds.is_file())
            .then_some(())
    });
    let turn2_copy = std::fs::read_to_string(&creds).expect("re-seeded credentials copy");
    assert!(turn2_copy.contains("decoy-access-token"), "{turn2_copy}");
    assert!(!turn2_copy.contains(REFRESH_SECRET), "{turn2_copy}");
    assert!(marker.is_file(), "seeded marker present during turn 2");

    client
        .call(
            "InterruptSession",
            json!({ "session_id": sid, "pause_level": "soft" }),
        )
        .expect("interrupt turn 2");
    assert_eq!(session(&mut client, sid).status, SessionStatus::Interrupted);
    assert!(
        std::fs::symlink_metadata(&creds).is_err(),
        "credentials copy must be gone after interrupted turn settles"
    );
    assert!(
        std::fs::symlink_metadata(&marker).is_err(),
        "seeded marker must be gone after interrupted turn settles"
    );

    // 3. Turn 3 completes cleanly after interrupt and leaves no credentials copy.
    std::fs::write(one.bin.join("release"), b"").expect("release turn 3");
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "turn 3 after cleanup",
                "idempotency_key": "login-clean-3",
            }),
        )
        .expect("continue turn 3");
    wait_for("turn 3 completed", || {
        let lines = said(&mut client, sid);
        (session(&mut client, sid).status == SessionStatus::Completed
            && lines.iter().any(|l| l == "done: turn 3 after cleanup"))
        .then_some(())
    });
    assert!(
        std::fs::symlink_metadata(&creds).is_err(),
        "credentials copy must be gone after turn 3 settles"
    );
    assert!(
        std::fs::symlink_metadata(&marker).is_err(),
        "seeded marker must be gone after turn 3 settles"
    );
    assert!(one.stop().success());
}

// A launch without a project ID also borrows when its directory is a
// repository. Check the actual alternate before exercising recovery.
fn borrower(one: &Instance, sid: Uuid, checkout: &Path) -> PathBuf {
    let root = one.home.join("sandboxes").join(sid.to_string());
    let key = rsid_store::sandbox::git_worktree::private_layout::object_store::key(
        &checkout.join(".git"),
    )
    .unwrap();
    let objects = one
        .home
        .join("object-stores")
        .join(key)
        .join("repo/objects");
    assert!(objects.is_dir());
    assert_eq!(
        std::fs::read_to_string(root.join(".git/objects/info/alternates")).unwrap(),
        format!("{}\n", objects.display())
    );
    root
}

// #9555: the prompt form spells out the sandbox a repository gets anyway.
#[test]
fn prompt_sandbox_and_default_launches_use_the_same_store_under_enforce() {
    if support::skip_if_already_seatbelt_confined(
        "prompt_sandbox_and_default_launches_use_the_same_store_under_enforce",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().unwrap();
    let mut one = Instance::start(&base, "prompt");
    let checkout = repository(&one.root.join("checkout"));
    let mut client = one.client();
    let health = client.call("GetHealthStatus", Value::Null).unwrap();
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    let project: rsi_common::types::Project = client.read(
        "CreateProject",
        json!({"name": "prompt", "path": checkout, "description": "", "color": null}),
    );
    let mut params = launch_params("from the prompt", &checkout);
    params["session_kind"] = json!("Standard");
    params["tags"] = json!(["untagged"]);
    params["project_id"] = json!(project.id);

    for (spec, name) in [
        (json!({"kind": "None"}), "`sandbox.kind` None"),
        (
            json!({"kind": "GitWorktree", "branch": "mine"}),
            "sandbox.branch",
        ),
        (json!({"branch": ""}), "sandbox.branch"),
    ] {
        params["sandbox"] = spec;
        let err = client
            .call("LaunchSession", params.clone())
            .expect_err(name);
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(err.data.unwrap()["code"], "launch_option_not_supported");
        assert!(err.message.contains(name), "{}", err.message);
        let rows: Vec<Session> = client.read("ListSessions", Value::Null);
        assert!(rows.is_empty());
        assert_eq!(
            std::fs::read_dir(one.home.join("sandboxes"))
                .unwrap()
                .count(),
            0
        );
        assert!(!one.bin.join("calls").try_exists().unwrap());
    }

    one.install_provider(FENCED_CLAUDE);
    params.as_object_mut().unwrap().remove("sandbox");
    let mut prompt = params.clone();
    prompt["sandbox"] = json!({"kind": "GitWorktree", "branch": null});
    let mut default_spec = params.clone();
    default_spec["sandbox"] = json!({});
    for request in [params, prompt, default_spec] {
        let sid = launch_session(&mut client, request);
        let row = wait_for_status(&mut client, sid, SessionStatus::Completed);
        let root = borrower(&one, sid, &checkout);
        assert_eq!(row.project_id, Some(project.id));
        assert_eq!(row.sandbox_kind, Some(SandboxKind::GitWorktree));
        assert_eq!(row.sandbox_root.as_ref(), Some(&root));
        let facts = said(&mut client, sid);
        assert_eq!(fact(&facts, "cwd"), root.display().to_string());
        assert_eq!(fact(&facts, "git_branch"), format!("seed/{sid}"));
    }
    assert!(one.stop().success());
}
// lifecycle.rs injects this fault outside a repository. Here a project
// turn must also release the seeded login and keep its original borrower.
#[test]
fn project_borrower_cleans_login_and_retains_the_key_after_post_spawn_failure() {
    if support::skip_if_already_seatbelt_confined(
        "project_borrower_cleans_login_and_retains_the_key_after_post_spawn_failure",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().unwrap();
    let mut one = Instance::start(&base, "borrower");
    one.install_provider(FENCED_CLAUDE);
    let checkout = repository(&one.root.join("checkout"));
    let decoys = plant(&one, &base, &checkout);
    let login = std::fs::read(&decoys.claude_login).unwrap();
    let mut client = one.client();
    let project: rsi_common::types::Project = client.read(
        "CreateProject",
        json!({"name": "borrower", "path": checkout, "description": "", "color": null}),
    );
    let mut params = launch_params("first FAKE_CLAUDE_HOLD", &checkout);
    params["project_id"] = json!(project.id);
    params["working_dir"] = Value::Null;
    let sid = launch_session(&mut client, params);
    let row = wait_for_status(&mut client, sid, SessionStatus::Running);
    assert_eq!(row.project_id, Some(project.id));
    let root = borrower(&one, sid, &checkout);
    assert_eq!(row.sandbox_root.as_ref(), Some(&root));
    let health = client.call("GetHealthStatus", Value::Null).unwrap();
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    assert_eq!(fence_sessions(&mut client), (1, 0, 0));
    let config = root.join(".rsi-tmp/claude-config");
    let creds = config.join(".credentials.json");
    let marker = config.join(".rsi-login-seeded");
    assert!(creds.is_file() && marker.is_file());
    let clean = || {
        assert!(!creds.try_exists().unwrap() && !marker.try_exists().unwrap());
        assert_eq!(std::fs::read(&decoys.claude_login).unwrap(), login);
    };
    std::fs::write(one.bin.join("release"), b"").unwrap();
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    clean();
    std::fs::remove_file(one.bin.join("release")).unwrap();

    let db = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_send BEFORE UPDATE OF status ON sessions
         WHEN NEW.status = 'Running'
         BEGIN SELECT RAISE(ABORT, 'borrower_insert_failed'); END;",
    )
    .unwrap();
    let send =
        json!({"session_id": sid, "query": "next FAKE_CLAUDE_HOLD", "idempotency_key": "once"});
    let error = client.call("ContinueSession", send.clone()).unwrap_err();
    let data = error.data.as_ref().expect("structured data");
    assert_eq!(data["code"], "turn_attempt_uncertain", "{error:?}");
    assert_eq!(data["replayed"], false, "{error:?}");
    let first_inv = data["invocation_id"]
        .as_str()
        .expect("invocation_id")
        .to_string();
    assert!(
        error.message.contains("borrower_insert_failed"),
        "{error:?}"
    );
    db.execute_batch("DROP TRIGGER fail_send").unwrap();
    assert_eq!(session(&mut client, sid).status, SessionStatus::Interrupted);
    clean();

    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    let replay = client.call("ContinueSession", send).unwrap_err();
    let rdata = replay.data.as_ref().expect("structured data");
    assert_eq!(rdata["code"], "turn_attempt_uncertain", "{replay:?}");
    assert_eq!(rdata["replayed"], true, "{replay:?}");
    assert_eq!(rdata["invocation_id"], first_inv, "{replay:?}");
    let attempts: (i64, String) = db
        .query_row(
            "SELECT COUNT(*), MAX(error_class) FROM model_invocations
             WHERE session_id=?1 AND purpose='session.continue.resume'",
            [sid.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempts, (1, "provider_effect_uncertain".into()));
    clean();
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid, "query": "fresh send", "idempotency_key": "fresh"
            }),
        )
        .unwrap();
    let row = wait_for_status(&mut client, sid, SessionStatus::Completed);
    assert_eq!(row.sandbox_root, Some(borrower(&one, sid, &checkout)));
    assert!(
        said(&mut client, sid)
            .iter()
            .any(|line| line == "done: fresh send")
    );
    clean();
    assert!(one.stop().success());
}

#[test]
fn blocked_login_cleanup_is_visible_and_retried_before_settlement() {
    if support::skip_if_already_seatbelt_confined(
        "blocked_login_cleanup_is_visible_and_retried_before_settlement",
    ) {
        return;
    }
    for old_home in [true, false] {
        let scratch = disk_scratch();
        let base = scratch.path().canonicalize().unwrap();
        let mut one = Instance::start(&base, "blocked-login");
        let checkout = repository(&one.root.join("checkout"));
        let decoys = plant(&one, &base, &checkout);
        let login = std::fs::read(&decoys.claude_login).unwrap();
        let obstruction = if old_home {
            format!(": > {}", ["rsi", ".db"].concat())
        } else {
            // Force unlinkat (not the directory open) to fail.
            "chmod 500 \"$CLAUDE_CONFIG_DIR\"".to_string()
        };
        one.install_provider(
            &FENCED_CLAUDE.replace("say \"done:", &format!("{obstruction}\nsay \"done:")),
        );
        let mut client = one.client();
        let sid = launch(&mut client, "block settlement", &checkout);
        let root = borrower(&one, sid, &checkout);
        let config = root.join(".rsi-tmp/claude-config");
        let creds = config.join(".credentials.json");
        let marker = config.join(".rsi-login-seeded");
        let pending = |client: &mut Client| {
            let health = client.call("GetHealthStatus", Value::Null).unwrap();
            health["startup_recovery_preserved_sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry["session_id"] == json!(sid)
                        && entry["reason"]
                            .as_str()
                            .unwrap()
                            .contains("login_cleanup_pending")
                })
        };
        wait_for("cleanup refusal", || {
            assert_ne!(session(&mut client, sid).status, SessionStatus::Completed);
            pending(&mut client).then_some(())
        });
        assert!(creds.is_file() && marker.is_file());
        drop(client);
        assert!(one.stop().success());
        one.spawn();
        let mut client = one.client();
        assert!(pending(&mut client));
        let args = json!({ "session_id": sid });
        let error = client.call("InterruptSession", args.clone()).unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "login_cleanup_pending");
        assert!(creds.is_file() && marker.is_file());
        if old_home {
            std::fs::remove_file(root.join(["rsi", ".db"].concat())).unwrap();
        } else {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        client.call("InterruptSession", args).unwrap();
        assert!(!pending(&mut client));
        assert_eq!(session(&mut client, sid).status, SessionStatus::Interrupted);
        assert!(!creds.try_exists().unwrap() && !marker.try_exists().unwrap());
        assert!(config.join("stand-in-config.txt").is_file());
        assert_eq!(std::fs::read(&decoys.claude_login).unwrap(), login);
    }
}

/// seed_into reads settings immediately after writing both login names.
/// A write lease holds that open in the kernel until this file is dropped.
#[cfg(target_os = "linux")]
fn hold_after_seeding(
    one: &Instance,
    sid: Uuid,
    queued: bool,
) -> (std::fs::File, std::os::unix::net::UnixStream) {
    use nix::libc;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    let config = one
        .home
        .join("sandboxes")
        .join(sid.to_string())
        .join(".rsi-tmp/claude-config");
    let creds = config.join(".credentials.json");
    let marker = config.join(".rsi-login-seeded");

    let mut settings = std::fs::File::create(one.user_home.join(".claude/settings.json")).unwrap();
    settings.write_all(b"{}").unwrap();
    let fd = settings.as_raw_fd();
    // SAFETY: fd stays open and each fcntl takes an integer. Disable
    // SIGIO delivery before dispatch. Observe the lease break directly.
    unsafe {
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, 0), 0);
    }
    let mut stream = UnixStream::connect(&one.socket).unwrap();
    let (method, params) = if queued {
        (
            "QueueOperatorMessage",
            json!({"session_id":sid, "content":"queued", "idempotency_key":"crash-queue"}),
        )
    } else {
        (
            "ContinueSession",
            json!({"session_id":sid, "query":"continued", "idempotency_key":"crash-continue"}),
        )
    };
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&one.operator_request(method, params)).unwrap()
    )
    .unwrap();
    wait_for("lease break after login placement", || {
        // SAFETY: the lease file is still open. F_GETLEASE takes no argument.
        let lease = unsafe { libc::fcntl(fd, libc::F_GETLEASE) };
        (lease == libc::F_RDLCK && creds.is_file() && marker.is_file()).then_some(())
    });
    (settings, stream)
}

#[cfg(target_os = "linux")]
#[test]
fn restart_cleans_login_seeded_before_running_for_continue_and_queue() {
    for queued in [false, true] {
        let scratch = disk_scratch();
        let base = scratch.path().canonicalize().unwrap();
        let mut one = Instance::start(&base, "seed-crash");
        one.install_provider(FENCED_CLAUDE);
        let checkout = repository(&one.root.join("checkout"));
        let decoys = plant(&one, &base, &checkout);
        let login = std::fs::read(&decoys.claude_login).unwrap();
        let mut client = one.client();
        let sid = launch(&mut client, "first turn", &checkout);
        wait_for_status(&mut client, sid, SessionStatus::Completed);
        let config = borrower(&one, sid, &checkout).join(".rsi-tmp/claude-config");
        let creds = config.join(".credentials.json");
        let marker = config.join(".rsi-login-seeded");
        assert!(!creds.exists() && !marker.exists());

        let (settings, _stream) = hold_after_seeding(&one, sid, queued);
        one.kill_hard();
        drop(settings);
        let status: String = rusqlite::Connection::open(one.home.join("seed.db"))
            .unwrap()
            .query_row(
                "SELECT status FROM sessions WHERE id = ?1",
                [sid.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "Starting");
        assert!(creds.is_file() && marker.is_file());
        one.spawn();
        assert_eq!(
            session(&mut one.client(), sid).status,
            SessionStatus::Interrupted
        );
        if queued {
            let msgs: Vec<Value> = one
                .client()
                .read("ListOperatorMessages", json!({"session_id": sid}));
            assert_eq!(msgs[0]["state"], "uncertain", "{msgs:?}");
        }
        assert!(!creds.try_exists().unwrap() && !marker.try_exists().unwrap());
        assert_eq!(std::fs::read(&decoys.claude_login).unwrap(), login);
        assert!(config.join("stand-in-config.txt").is_file());
    }
}

// #1623: Linux-only cgroup.procs FIFO recovery-barrier fixture.
#[cfg(target_os = "linux")]
#[test]
fn simultaneous_preserved_interrupts_cannot_reap_a_new_continue() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::UnixStream;

    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().unwrap();
    let mut one = Instance::start(&base, "interrupt-race");
    let checkout = repository(&one.root.join("checkout"));
    let _decoys = plant(&one, &base, &checkout);
    let old_marker = ["rsi", ".db"].concat();
    one.install_provider(
        &FENCED_CLAUDE.replace("say \"done:", &format!(": > {old_marker}\nsay \"done:")),
    );
    let mut client = one.client();
    let sid = launch(&mut client, "preserve this turn", &checkout);
    let root = borrower(&one, sid, &checkout);
    wait_for("preserved first turn", || {
        let health = client.call("GetHealthStatus", Value::Null).unwrap();
        (health["startup_recovery_preserved_sessions"][0]["session_id"] == json!(sid)).then_some(())
    });
    let public = Client::keyless(&one.socket)
        .call("GetHealthStatus", Value::Null)
        .unwrap();
    assert!(public.get("startup_recovery_preserved_sessions").is_none());
    assert!(!public.to_string().contains(&sid.to_string()));
    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    std::fs::remove_file(root.join(old_marker)).unwrap();
    one.install_provider(&FENCED_CLAUDE.replace("here=", "say \"FACT pid=$$\"\nhere="));

    // Block just one recovery inside its session-wide scope check, after it
    // has read the row. The FIFO writer can open only once that reader exists.
    let scope = one
        .root
        .join("cgroup-view")
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS)
        .join("seed-worker-barrier.scope");
    std::fs::create_dir(&scope).unwrap();
    let fifo = scope.join("cgroup.procs");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let args = json!({"session_id":sid});
    let mut first = one.client();
    let request = args.clone();
    let recovery = std::thread::spawn(move || first.call("InterruptSession", request));
    let writer = wait_for("first scope reader", || {
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&fifo)
            .ok()
    });
    // The slow reader holds its descriptor. A second reader would see an
    // empty slice and could settle the very same snapshot on the old code.
    std::fs::remove_file(fifo).unwrap();
    std::fs::remove_dir(scope).unwrap();
    let mut second = UnixStream::connect(&one.socket).unwrap();
    let mut interrupt = one.operator_request("InterruptSession", args);
    interrupt.id = Some(json!(2));
    writeln!(second, "{}", serde_json::to_string(&interrupt).unwrap()).unwrap();
    let mut poll = nix::libc::pollfd {
        fd: second.as_raw_fd(),
        events: nix::libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd. Leave this response unread until the new turn.
    assert_eq!(unsafe { nix::libc::poll(&mut poll, 1, 5000) }, 1);
    assert_eq!(session(&mut client, sid).status, SessionStatus::Running);
    drop(writer);
    recovery.join().unwrap().unwrap();
    assert_eq!(session(&mut client, sid).status, SessionStatus::Interrupted);
    client
        .call(
            "ContinueSession",
            json!({"session_id":sid, "query":"FAKE_CLAUDE_HOLD new generation"}),
        )
        .unwrap();
    let pid = wait_for("new fenced provider", || {
        said(&mut client, sid)
            .iter()
            .find_map(|line| line.strip_prefix("FACT pid=")?.parse::<i32>().ok())
    });
    let invocation = || {
        rusqlite::Connection::open(one.home.join("seed.db"))
            .unwrap()
            .query_row(
                "SELECT model_invocation_id FROM sessions WHERE id = ?1",
                [sid.to_string()],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let new_id = invocation();
    let mut reply = String::new();
    BufReader::new(second).read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["error"]["data"]["code"],
        "session_turn_active"
    );
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).unwrap();
    assert_eq!(session(&mut client, sid).status, SessionStatus::Running);
    assert_eq!(invocation(), new_id);
    let config = root.join(".rsi-tmp/claude-config");
    assert!(
        config.join(".credentials.json").is_file() && config.join(".rsi-login-seeded").is_file()
    );
    std::fs::write(one.bin.join("release"), b"").unwrap();
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    assert!(
        said(&mut client, sid)
            .iter()
            .any(|l| l.contains("done: FAKE_CLAUDE_HOLD new generation"))
    );
}

/// The first check has already read the admission. Make exactly the next
/// ledger read fail without any dispatch refusal code. The store reads this
/// field as String on recheck, but does not need it to close the attempt.
#[cfg(target_os = "linux")]
#[test]
fn uncoded_store_error_at_recheck_never_redelivers() {
    use std::io::{BufRead, BufReader};
    for queued in [false, true] {
        let scratch = disk_scratch();
        let base = scratch.path().canonicalize().unwrap();
        let mut one = Instance::start(&base, "recheck");
        let checkout = repository(&one.root.join("checkout"));
        let _decoys = plant(&one, &base, &checkout);
        one.install_provider(FENCED_CLAUDE);
        let mut client = one.client();
        let sid = launch(&mut client, "first turn", &checkout);
        wait_for_status(&mut client, sid, SessionStatus::Completed);
        borrower(&one, sid, &checkout);
        let (settings, stream) = hold_after_seeding(&one, sid, queued);
        let db = rusqlite::Connection::open(one.home.join("seed.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER restore_trigger_source AFTER UPDATE OF status ON model_invocations
           WHEN NEW.status = 'failed' BEGIN
             UPDATE model_invocations SET trigger_source = 'continue_session' WHERE id = NEW.id;
           END;",
        )
        .unwrap();
        assert_eq!(
            db.execute(
                "UPDATE model_invocations SET trigger_source = CAST(X'FF' AS TEXT)
            WHERE session_id=?1 AND purpose='session.continue.resume' AND status='running'",
                [sid.to_string()]
            )
            .unwrap(),
            1
        );
        drop(settings);
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        let state = |client: &mut Client| {
            client
                .call("ListOperatorMessages", json!({"session_id":sid}))
                .unwrap()[0]["state"]
                .clone()
        };
        let inv_id: String = db
            .query_row(
                "SELECT id FROM model_invocations WHERE session_id=?1 AND purpose='session.continue.resume'",
                [sid.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        if queued {
            assert!(reply.get("result").is_some(), "{reply}");
            wait_for("uncertain after effect", || {
                let status = state(&mut client);
                assert_ne!(status, "queued");
                (status == "uncertain").then_some(())
            });
        } else {
            let error = reply["error"]["message"].as_str().unwrap();
            assert!(
                !error.contains("launch_dispatch_authority_revoked"),
                "{error}"
            );
            assert_eq!(
                reply["error"]["data"]["code"], "turn_attempt_uncertain",
                "{reply}"
            );
            assert_eq!(reply["error"]["data"]["invocation_id"], inv_id, "{reply}");
            assert_eq!(reply["error"]["data"]["replayed"], false, "{reply}");
        }
        let attempts = || {
            db.query_row("SELECT COUNT(*) FROM model_invocations WHERE session_id=?1 AND purpose='session.continue.resume'", [sid.to_string()], |row| row.get::<_, i64>(0)).unwrap()
        };
        assert_eq!(attempts(), 1);
        let cause: String = db.query_row("SELECT error_class FROM model_invocations WHERE session_id=?1 AND purpose='session.continue.resume'", [sid.to_string()], |row| row.get(0)).unwrap();
        assert_eq!(cause, "provider_effect_uncertain");
        db.execute_batch("DROP TRIGGER restore_trigger_source")
            .unwrap();
        drop(client);
        assert!(one.stop().success());
        one.spawn();
        let mut client = one.client();
        if queued {
            assert_eq!(state(&mut client), "uncertain");
        } else {
            let replay = client
                .call(
                    "ContinueSession",
                    json!({"session_id":sid,"query":"continued","idempotency_key":"crash-continue"}),
                )
                .unwrap_err();
            let rdata = replay.data.expect("turn_attempt_uncertain data");
            assert_eq!(rdata["code"], "turn_attempt_uncertain");
            assert_eq!(rdata["invocation_id"], inv_id);
            assert_eq!(rdata["replayed"], true);
        }
        assert_eq!(attempts(), 1);
        assert_eq!(session(&mut client, sid).status, SessionStatus::Interrupted);
    }
}

// #1624: test seedd sandbox::fence_floor decision logic directly without applying a Seatbelt profile.
#[test]
fn macos_fence_floor_recognizes_unconfined_seatbelt_and_fails_closed_otherwise_1624() {
    use fence_floor_unit::{RuntimeSandboxStatus, fence_floor};
    use rsi_common::worker_fs_isolation::{REASON_UNSUPPORTED, WorkerFsIsolationMode};
    use rsid_core::error::DaemonError;

    let unconfined = RuntimeSandboxStatus {
        mode: WorkerFsIsolationMode::Enforce,
        landlock_abi: None,
        seatbelt_supported: true,
        seatbelt_already_confined: false,
        seatbelt_available: true,
    };
    fence_floor(unconfined).expect("unconfined macOS Seatbelt satisfies enforce fence_floor");

    for mode in [WorkerFsIsolationMode::Off, WorkerFsIsolationMode::Probe] {
        fence_floor(RuntimeSandboxStatus {
            mode,
            landlock_abi: None,
            seatbelt_supported: true,
            seatbelt_already_confined: true,
            seatbelt_available: false,
        })
        .expect("off and probe never trip fence_floor");
    }

    for (label, status, expected_needle) in [
        (
            "already_confined",
            RuntimeSandboxStatus {
                mode: WorkerFsIsolationMode::Enforce,
                landlock_abi: None,
                seatbelt_supported: true,
                seatbelt_already_confined: true,
                seatbelt_available: false,
            },
            "already runs under a Seatbelt profile",
        ),
        (
            "contradictory_confined",
            RuntimeSandboxStatus {
                mode: WorkerFsIsolationMode::Enforce,
                landlock_abi: None,
                seatbelt_supported: true,
                seatbelt_already_confined: true,
                seatbelt_available: true,
            },
            "already runs under a Seatbelt profile",
        ),
        (
            "seatbelt_unavailable",
            RuntimeSandboxStatus {
                mode: WorkerFsIsolationMode::Enforce,
                landlock_abi: None,
                seatbelt_supported: true,
                seatbelt_already_confined: false,
                seatbelt_available: false,
            },
            "Seatbelt is unavailable",
        ),
        (
            "linux_abi_8",
            RuntimeSandboxStatus {
                mode: WorkerFsIsolationMode::Enforce,
                landlock_abi: Some(8),
                seatbelt_supported: false,
                seatbelt_already_confined: false,
                seatbelt_available: false,
            },
            "Landlock ABI is 8",
        ),
        (
            "linux_abi_none",
            RuntimeSandboxStatus {
                mode: WorkerFsIsolationMode::Enforce,
                landlock_abi: None,
                seatbelt_supported: false,
                seatbelt_already_confined: false,
                seatbelt_available: false,
            },
            "Landlock ABI is unavailable",
        ),
    ] {
        let err = fence_floor(status).expect_err(label);
        match err {
            DaemonError::StructuredRpc { message, data, .. } => {
                assert_eq!(data["code"], REASON_UNSUPPORTED, "{label}: {message}");
                assert!(
                    message.contains(expected_needle),
                    "{label}: expected `{expected_needle}` in `{message}`"
                );
            }
            other => panic!("{label}: unexpected {other:?}"),
        }
    }

    fence_floor(RuntimeSandboxStatus {
        mode: WorkerFsIsolationMode::Enforce,
        landlock_abi: Some(9),
        seatbelt_supported: false,
        seatbelt_already_confined: false,
        seatbelt_available: false,
    })
    .expect("Linux Landlock ABI 9 satisfies enforce fence_floor");

    let mut worker_status = rsid_providers::worker_isolation::status();
    worker_status.mode = WorkerFsIsolationMode::Enforce;
    let runtime = RuntimeSandboxStatus::from_worker_status(&worker_status);
    assert_eq!(runtime.seatbelt_supported, cfg!(target_os = "macos"));
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            runtime.seatbelt_already_confined,
            rsi_worker_fence::seatbelt::already_confined()
        );
        if runtime.seatbelt_already_confined {
            let err = fence_floor(runtime).expect_err("confined macOS host must fail closed");
            match err {
                DaemonError::StructuredRpc { message, data, .. } => {
                    assert_eq!(data["code"], REASON_UNSUPPORTED, "{message}");
                    assert!(message.contains("Seatbelt"), "{message}");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
