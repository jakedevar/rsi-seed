//! #9520 outcomes 4 to 6 and the start-up decision of outcome 8, on the built
//! binary over its socket: a launch through the kept path with the stand-in
//! provider, the conversation polled while the turn grows, the settled row,
//! a continued turn, the fence refusal, two daemons side by side, a clean
//! stop with a turn in flight, and a row left running by a daemon that died.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::{ConversationBatchResponse, INVALID_PARAMS, METHOD_NOT_FOUND};
use rsi_common::types::{
    ConversationEvent, EventType, Role, Session, SessionProvider, SessionStatus, UsageStats,
};
use serde_json::{Value, json};
use support::{Client, Instance, StandInGuard, scratch};
use uuid::Uuid;

/// The terminal's launch (`launch_session_with_opts_params`, client.rs:519),
/// with the fields it sends for a plain launch.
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

/// client.rs:1144 (`request_launch_session`).
fn launch(client: &mut Client, query: &str, working_dir: &Path) -> Uuid {
    #[derive(serde::Deserialize)]
    struct LaunchSessionResult {
        session_id: Uuid,
    }
    client
        .read::<LaunchSessionResult>("LaunchSession", launch_params(query, working_dir))
        .session_id
}

/// The operator's explicit choice to run without the fence, over the socket.
fn run_unfenced(client: &mut Client) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert_eq!(config["worker_fs_isolation"], "off");
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation"]["mode"], "off");
}

/// client.rs:1176.
fn session(client: &mut Client, session_id: Uuid) -> Session {
    client.read("GetSession", json!({ "session_id": session_id }))
}

/// The terminal's background poll (client.rs:3475): the events after a cursor.
fn poll(client: &mut Client, session_id: Uuid, since: Option<i32>) -> Vec<ConversationEvent> {
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": session_id, "since_sequence": since }] }),
    );
    assert_eq!(batch.conversations.len(), 1);
    assert_eq!(batch.conversations[0].session_id, session_id);
    batch
        .conversations
        .into_iter()
        .next()
        .expect("entry")
        .events
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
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

fn messages(events: &[ConversationEvent], role: Role) -> Vec<&str> {
    events
        .iter()
        .filter(|event| event.event_type == EventType::Message && event.role == Some(role))
        .map(|event| event.content.as_str())
        .collect()
}

fn read(instance: &Instance, name: &str) -> String {
    std::fs::read_to_string(instance.bin.join(name))
        .unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn provider_calls(instance: &Instance) -> u32 {
    std::fs::read_to_string(instance.bin.join("calls"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn process_exists(pid: &str) -> bool {
    Path::new("/proc").join(pid.trim()).exists()
}

// #1623: macOS has no /proc; probe process liveness with kill(pid, 0).
#[cfg(not(target_os = "linux"))]
fn process_exists(pid: &str) -> bool {
    let Ok(pid) = pid.trim().parse::<nix::libc::pid_t>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks process existence without delivering a signal.
    let alive = unsafe { nix::libc::kill(pid, 0) == 0 };
    alive || std::io::Error::last_os_error().raw_os_error() == Some(nix::libc::EPERM)
}

// #1639: macOS kill(pid, 0) succeeds for zombies awaiting launchd reap; treat SZOMB as exited while live non-zombies stay alive.
#[cfg(target_os = "macos")]
fn stand_in_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    match rsid_core::libproc_macos::process_snapshot(pid) {
        Ok(snapshot) => !snapshot.zombie,
        Err(code) if rsid_core::libproc_macos::exited(code) => false,
        Err(_) => process_exists(&pid.to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
fn stand_in_pid_alive(pid: i32) -> bool {
    process_exists(&pid.to_string())
}

// #1639: macOS killpg(pgid, 0) succeeds while zombie-only members await launchd reap; confirm no live non-zombie member remains in the group.
#[cfg(target_os = "macos")]
fn stand_in_pgid_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    if matches!(
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None),
        Err(nix::errno::Errno::ESRCH)
    ) {
        return false;
    }
    let Some(pids) = rsid_core::libproc_macos::list_pids() else {
        return true;
    };
    let my_uid = nix::unistd::geteuid().as_raw();
    for member in pids {
        if member <= 1 {
            continue;
        }
        match rsid_core::libproc_macos::process_snapshot(member) {
            Ok(snapshot) if snapshot.pgid == pgid && !snapshot.zombie => return true,
            Ok(_) => {}
            Err(code) if rsid_core::libproc_macos::exited(code) => {}
            Err(code) if code == nix::libc::EPERM => {
                match nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(member))) {
                    Ok(member_pgid) if member_pgid.as_raw() != pgid => {}
                    Err(nix::errno::Errno::ESRCH) => {}
                    _ => match rsid_core::libproc_macos::credentials(member) {
                        Ok(creds) if creds.uid != my_uid || creds.zombie => {}
                        Err(err) if rsid_core::libproc_macos::exited(err) => {}
                        _ => return true,
                    },
                }
            }
            Err(_) => return true,
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn stand_in_pgid_alive(pgid: i32) -> bool {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None).is_ok()
}

#[test]
fn unreadable_build_floor_can_be_repaired_over_the_socket() {
    let root = support::disk_scratch();
    let mut one = Instance::start(root.path(), "one");
    run_unfenced(&mut one.client());
    assert!(one.stop().success());
    let field = "build_min_free_gib";
    rsid_store::store::Store::open_seed(&one.home.join("seed.db"))
        .unwrap()
        .set_daemon_setting(field, "{bad")
        .unwrap();
    one.spawn();
    let mut client = one.client();
    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert!(config.get(field).is_some());
    let refused = client
        .call("LaunchSession", launch_params("blocked", &one.work))
        .unwrap_err();
    for detail in [field, "{bad", "JSON", "restart seedd"] {
        assert!(refused.message.contains(detail), "{refused:?}");
    }
    assert_eq!(provider_calls(&one), 0);
    client
        .call("UpdateDaemonConfig", json!({"field":field, "value":0}))
        .unwrap();
    drop(client);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    let id = launch(&mut client, "recovered", &one.work);
    wait_for_status(&mut client, id, SessionStatus::Completed);
    assert!(one.stop().success());
}

#[test]
fn missing_build_volume_can_be_cleared_over_the_socket() {
    let root = support::disk_scratch();
    let mut one = Instance::start(root.path(), "one");
    let mut client = one.client();
    let volume = one.user_home.join(".cache/builds");
    std::fs::create_dir_all(&volume).unwrap();
    let protected = one.home.join("builds");
    std::fs::create_dir(&protected).unwrap();
    client
        .call(
            "UpdateDaemonConfig",
            json!({"field":"build_volume_dir", "value":protected}),
        )
        .unwrap_err();
    run_unfenced(&mut client);
    let previous = launch(&mut client, "first turn", &one.work);
    wait_for_status(&mut client, previous, SessionStatus::Completed);
    let setting = json!({ "field": "build_volume_dir", "value": volume });
    client.call("UpdateDaemonConfig", setting.clone()).unwrap();
    drop(client);
    assert!(one.stop().success());

    std::fs::remove_dir(&volume).unwrap();
    let reason = volume.canonicalize().unwrap_err().to_string();
    one.spawn();
    let mut client = one.client();
    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert_eq!(config["build_volume_dir"], json!(volume));
    let params = launch_params("new turn", &one.work);
    let refused = client.call("LaunchSession", params.clone()).unwrap_err();
    for detail in ["build_volume_dir", volume.to_str().unwrap(), &reason] {
        assert!(one.stderr().contains(detail), "{}", one.stderr());
        assert!(refused.message.contains(detail), "{refused:?}");
    }
    for action in [
        "usable again",
        "another directory",
        "empty",
        "restart seedd",
    ] {
        assert!(refused.message.contains(action), "{refused:?}");
    }
    let continued = client
        .call(
            "ContinueSession",
            json!({ "session_id": previous, "query": "carry on" }),
        )
        .unwrap_err();
    assert_eq!(continued.message, refused.message);
    assert!(client.call("UpdateDaemonConfig", setting).is_err());
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "build_volume_dir", "value": "" }),
        )
        .unwrap();
    assert_eq!(
        client.call("LaunchSession", params).unwrap_err().message,
        refused.message
    );
    drop(client);
    assert!(one.stop().success());

    one.spawn();
    let mut client = one.client();
    let id = launch(&mut client, "recovered", &one.work);
    wait_for_status(&mut client, id, SessionStatus::Completed);
    assert!(one.stop().success());
}

#[test]
fn a_session_is_launched_polled_settled_and_continued_over_the_socket() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    let mut client = one.client();

    // #9555: requesting a sandbox outside a repository fails before
    // insertion, unlike the same launch with no sandbox request below.
    let mut requested = launch_params("say pong", &one.work);
    requested["sandbox"] = json!({"kind": "GitWorktree", "branch": null});
    let refused = client
        .call("LaunchSession", requested)
        .expect_err("no repository");
    assert_eq!(refused.code, INVALID_PARAMS);
    assert_eq!(refused.data.unwrap()["code"], "launch_option_not_supported");
    assert!(
        refused.message.contains("`sandbox`") && refused.message.contains("repository"),
        "{}",
        refused.message
    );
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(sessions.is_empty());
    assert_eq!(
        std::fs::read_dir(one.home.join("sandboxes"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(provider_calls(&one), 0);

    // --- outcome 5: a new home enforces, and the fence cannot be given here
    // (#9521: this directory is in no repository, so it gets no sandbox and no
    // scratch for the fence), so the launch is refused, typed.
    let refused = client
        .call("LaunchSession", launch_params("say pong", &one.work))
        .expect_err("a launch the fence cannot be given to");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    let code = refused.data.as_ref().expect("data")["code"]
        .as_str()
        .expect("code")
        .to_string();
    assert!(
        code == "worker_fs_isolation_unsupported" || code == "worker_fs_isolation_probe_failed",
        "{code}: {}",
        refused.message
    );
    assert_eq!(
        provider_calls(&one),
        0,
        "a refused launch reached the provider"
    );
    // client.rs:1155: the refused launch left a row, and the row says why.
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, SessionStatus::Failed);
    assert!(
        sessions[0]
            .stop_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("provider_spawn_failed: worker_fs_isolation_")),
        "{:?}",
        sessions[0].stop_reason
    );
    let refused_id = sessions[0].id;
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");

    // --- launches that are refused before anything happens ------------------
    let mut bad = launch_params("x", &one.work);
    bad["sandbox"] = json!({ "kind": "worktree" });
    let refused = client
        .call("LaunchSession", bad)
        .expect_err("unknown sandbox kind `worktree`");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    // #9618: valid SandboxSpec payloads exercise refuse_unsupported_options rather than serde errors.
    let mut bad = launch_params("x", &one.work);
    bad["sandbox"] = json!({ "kind": "None" });
    let refused = client
        .call("LaunchSession", bad)
        .expect_err("unsupported sandbox kind `None`");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    assert_eq!(
        refused.data.expect("data")["code"],
        "launch_option_not_supported"
    );
    assert!(
        refused.message.contains("`sandbox.kind`"),
        "{}",
        refused.message
    );
    // #9618: custom sandbox branch is refused with launch_option_not_supported.
    let mut bad = launch_params("x", &one.work);
    bad["sandbox"] = json!({ "kind": "GitWorktree", "branch": "custom" });
    let refused = client
        .call("LaunchSession", bad)
        .expect_err("unsupported sandbox branch `custom`");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    assert_eq!(
        refused.data.expect("data")["code"],
        "launch_option_not_supported"
    );
    assert!(
        refused.message.contains("`sandbox.branch`"),
        "{}",
        refused.message
    );
    let mut bad = launch_params("x", &one.work);
    bad["provider"] = json!(SessionProvider::Local);
    let refused = client
        .call("LaunchSession", bad)
        .expect_err("a Local launch");
    assert_eq!(
        refused.data.expect("data")["code"],
        "provider_not_supported"
    );
    let mut bad = launch_params("x", &one.work);
    bad["working_dir"] = Value::Null;
    let refused = client.call("LaunchSession", bad).expect_err("no directory");
    assert_eq!(refused.data.expect("data")["code"], "working_dir_required");
    if let Some(user_home) = std::env::var_os("HOME") {
        let old = std::path::PathBuf::from(user_home).join([".r", "si"].concat());
        if old.is_dir() {
            let refused = client
                .call("LaunchSession", launch_params("x", &old))
                .expect_err("a launch inside the old harness's home");
            assert_eq!(
                refused.data.expect("data")["code"],
                "working_dir_is_old_harness_property"
            );
        }
    }
    let mut bad = launch_params("x", &one.work);
    bad["tags"] = json!([]);
    client.call("LaunchSession", bad).expect_err("no tag");
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert_eq!(
        sessions.len(),
        1,
        "a launch refused at ingestion left a row"
    );

    // --- outcome 4: the operator turns the fence off; the launch runs -------
    run_unfenced(&mut client);
    // #1627: guard the held stand-in before launch so a failure before release still ends and reaps it.
    let mut hold_guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let session_id = launch(&mut client, "first FAKE_CLAUDE_HOLD prompt", &one.work);
    assert_ne!(session_id, refused_id);
    // A client polling the conversation sees the turn grow while it runs...
    let growing = wait_for("the first events of the running turn", || {
        let events = poll(&mut client, session_id, None);
        (events.len() >= 3).then_some(events)
    });
    hold_guard.record_pid();
    let running = session(&mut client, session_id);
    assert_eq!(running.status, SessionStatus::Running, "{running:?}");
    assert_eq!(running.claude_session_id.as_deref(), Some("fake-native-1"));
    assert_eq!(
        messages(&growing, Role::Assistant),
        ["PONG from the stand-in provider"]
    );
    let cursor = growing.last().expect("events").sequence;
    assert!(poll(&mut client, session_id, Some(cursor)).is_empty());
    // ...a second turn is refused while the first runs...
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": session_id, "query": "too early", "idempotency_key": "early" }),
        )
        .expect_err("a continue while the turn runs");
    assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
    // ...and then sees it settle.
    std::fs::write(one.bin.join("release"), b"").expect("release the stand-in");
    let settled = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    hold_guard.disarm();
    let rest = poll(&mut client, session_id, Some(cursor));
    assert_eq!(
        messages(&rest, Role::Assistant),
        ["done (call 1): first FAKE_CLAUDE_HOLD prompt"]
    );
    assert_eq!(settled.query, "first FAKE_CLAUDE_HOLD prompt");
    assert_eq!(settled.provider, SessionProvider::Claude);
    assert_eq!(settled.model.as_deref(), Some("fake-model"));
    assert_eq!(settled.num_turns, Some(2));
    assert_eq!(settled.cost_usd, Some(0.0125));
    assert_eq!(settled.working_dir, one.work);
    // client.rs:3445: the single-session read gives the same transcript.
    let first_turn: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    assert_eq!(first_turn.len(), growing.len() + rest.len());
    let kinds: Vec<EventType> = first_turn.iter().map(|event| event.event_type).collect();
    for kind in [
        EventType::Thinking,
        EventType::Message,
        EventType::ToolUse,
        EventType::ToolResult,
    ] {
        assert!(kinds.contains(&kind), "no {kind:?} event in {kinds:?}");
    }
    // The kept adapter built the command; the daemon passed its own home.
    let argv = read(&one, "argv-1.txt");
    assert!(argv.contains("--output-format stream-json"), "{argv}");
    assert!(argv.contains("--model=fake-model"), "{argv}");
    assert!(
        argv.ends_with("-- first FAKE_CLAUDE_HOLD prompt\n"),
        "{argv}"
    );
    assert_eq!(
        read(&one, "seed-home-1.txt"),
        one.home.to_str().expect("utf-8")
    );
    let child_env = read(&one, "env-names-1.txt");
    let old_prefix = ["R", "SI_"].concat();
    assert!(
        !child_env.lines().any(|name| name.starts_with(&old_prefix)),
        "the provider child inherited an old harness variable:\n{child_env}"
    );
    for name in [
        "SEED_HOME",
        "SEED_SOCKET",
        "SEED_SESSION_ID",
        "SEED_PROCESS_OWNERSHIP_NAMESPACE",
    ] {
        assert!(
            child_env.lines().any(|line| line == name),
            "{name} missing:\n{child_env}"
        );
    }
    // #9635: S1 mints a per-turn peer-bound SEED_SESSION_TOKEN for every launched turn.
    assert!(
        child_env.lines().any(|line| line == "SEED_SESSION_TOKEN"),
        "SEED_SESSION_TOKEN must be stamped on launched provider turns:\n{child_env}"
    );

    // --- outcome 6: a second turn in the same session -----------------------
    std::fs::remove_file(one.bin.join("release")).expect("re-arm the hold");
    let continue_params = json!({
        "session_id": session_id,
        "query": "second prompt",
        "idempotency_key": "send-1",
    });
    // client.rs:2365: the terminal reads no body.
    client
        .call("ContinueSession", continue_params.clone())
        .expect("continue a settled session");
    let continued = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    let both: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": session_id }));
    assert_eq!(messages(&both, Role::User), ["second prompt"]);
    assert_eq!(
        messages(&both, Role::Assistant),
        [
            "PONG from the stand-in provider",
            "done (call 1): first FAKE_CLAUDE_HOLD prompt",
            "PONG from the stand-in provider",
            "done (call 2): second prompt",
        ]
    );
    // Stored after the first: one rising sequence, the follow-up in between.
    let sequences: Vec<i32> = both.iter().map(|event| event.sequence).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "{sequences:?}"
    );
    let follow_up = both
        .iter()
        .position(|event| event.role == Some(Role::User) && event.content == "second prompt")
        .expect("the follow-up");
    assert_eq!(follow_up, first_turn.len());
    // The provider resumed its own session.
    let argv = read(&one, "argv-2.txt");
    assert!(
        argv.contains("--resume fake-native-1") || argv.contains("--resume=fake-native-1"),
        "{argv}"
    );
    assert!(argv.ends_with("-- second prompt\n"), "{argv}");
    assert_eq!(
        continued.claude_session_id.as_deref(),
        Some("fake-native-1")
    );
    assert_eq!(continued.num_turns, Some(4));
    assert_eq!(continued.cost_usd, Some(0.025));
    // Part 6 (B1 / F8): replay returns turn_attempt_uncertain with replayed=true and runs nothing.
    let replay = client
        .call("ContinueSession", continue_params)
        .expect_err("a repeated send reports turn_attempt_uncertain");
    let rdata = replay.data.expect("structured data");
    assert_eq!(rdata["code"], "turn_attempt_uncertain");
    assert_eq!(rdata["replayed"], true);
    assert!(Uuid::parse_str(rdata["invocation_id"].as_str().unwrap()).is_ok());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(provider_calls(&one), 2);
    assert_eq!(
        session(&mut client, session_id).status,
        SessionStatus::Completed
    );
    // A session that never reached its provider cannot be resumed.
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": refused_id, "query": "again" }),
        )
        .expect_err("nothing to resume");
    assert_eq!(
        refused.data.expect("data")["code"],
        "continue_without_provider_session"
    );
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": Uuid::new_v4(), "query": "again" }),
        )
        .expect_err("an unknown session");
    assert_eq!(refused.code, INVALID_PARAMS);

    // --- the reads now answer from what the launches recorded ---------------
    // client.rs:2636
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    assert!(
        model_control.active_invocations.is_empty(),
        "{model_control:?}"
    );
    assert!(
        model_control.recent_invocations.len() >= 3,
        "{model_control:?}"
    );
    // client.rs:2597
    let _usage: UsageStats = client.read("GetUsageStats", json!({ "project_id": null }));
    // Still not served, with a session there.
    let refused = client
        .call("RotateSession", json!({ "session_id": session_id }))
        .expect_err("not served");
    assert_eq!(refused.code, METHOD_NOT_FOUND);

    // --- two daemons on two homes, each blind to the other's sessions -------
    let mut two = Instance::start(&base, "two");
    let mut other = two.client();
    let theirs: Vec<Session> = other.read("ListSessions", Value::Null);
    assert!(
        theirs.is_empty(),
        "the second daemon sees the first one's sessions"
    );
    run_unfenced(&mut other);
    let other_id = launch(&mut other, "say ping", &two.work);
    wait_for_status(&mut other, other_id, SessionStatus::Completed);
    for (client, foreign) in [(&mut client, other_id), (&mut other, session_id)] {
        let refused = client
            .call("GetSession", json!({ "session_id": foreign }))
            .expect_err("the other daemon's session");
        assert_eq!(refused.code, INVALID_PARAMS);
        let events: Vec<ConversationEvent> =
            client.read("GetConversation", json!({ "session_id": foreign }));
        assert!(events.is_empty(), "a daemon read the other's conversation");
    }
    let mine: Vec<Session> = client.read("ListSessions", Value::Null);
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().all(|session| session.id != other_id));
    assert_eq!(
        read(&two, "seed-home-1.txt"),
        two.home.to_str().expect("utf-8")
    );

    for instance in [&mut one, &mut two] {
        let status = instance.stop();
        let stderr = instance.stderr();
        println!("seedd stderr ({}):\n{stderr}", instance.root.display());
        assert!(status.success(), "{status}: {stderr}");
        assert!(stderr.contains("test_seam=false"), "{stderr}");
        assert!(!instance.socket.exists());
    }
}

/// Outcome 1: on a termination signal the daemon stops the provider it
/// started and settles its session. Outcome 8: a row left running by a daemon
/// that died is settled at the next start, but only once its provider's
/// worker scope is provably gone.
#[test]
fn a_turn_in_flight_is_settled_by_a_clean_stop_and_after_a_dead_daemon() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    let mut client = one.client();
    run_unfenced(&mut client);

    // --- a clean stop with a turn in flight ---------------------------------
    // #1627: guard the held stand-in before launch so an early failure still ends and reaps it.
    let mut stop_guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let stopped_id = launch(&mut client, "FAKE_CLAUDE_HOLD until stopped", &one.work);
    wait_for("the turn to be running", || {
        (poll(&mut client, stopped_id, None).len() >= 3).then_some(())
    });
    let provider_pid = stop_guard.record_pid().to_string();
    assert!(process_exists(&provider_pid), "the stand-in is not running");
    drop(client);
    let status = one.stop();
    let stderr = one.stderr();
    assert!(status.success(), "{status}: {stderr}");
    assert!(!one.socket.exists(), "the socket was left behind");
    wait_for("the stopped daemon's provider to be gone", || {
        (!process_exists(&provider_pid)).then_some(())
    });
    stop_guard.disarm();

    one.spawn();
    let mut client = one.client();
    let settled = session(&mut client, stopped_id);
    assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
    assert_eq!(settled.stop_reason.as_deref(), Some("daemon_stopping"));
    let kept = poll(&mut client, stopped_id, None);
    assert!(
        kept.len() >= 3,
        "the stored events of the stopped turn were lost"
    );
    // The interrupted session resumes its provider session when continued.
    std::fs::write(one.bin.join("release"), b"").expect("release");
    client
        .call(
            "ContinueSession",
            json!({ "session_id": stopped_id, "query": "carry on" }),
        )
        .expect("continue an interrupted session");
    wait_for_status(&mut client, stopped_id, SessionStatus::Completed);
    std::fs::remove_file(one.bin.join("release")).expect("re-arm the hold");

    // --- a daemon that dies with a turn in flight ---------------------------
    // #1627: guard the held stand-in before launch so a failure after kill_hard still ends and reaps it.
    let mut lost_guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let lost_id = launch(&mut client, "FAKE_CLAUDE_HOLD until killed", &one.work);
    wait_for("the turn to be running", || {
        (poll(&mut client, lost_id, None).len() >= 3).then_some(())
    });
    let lost_pid = lost_guard.record_pid();
    // client.rs:2636: the running turn's invocation names its worker scope.
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    let invocation = model_control
        .active_invocations
        .iter()
        .find(|invocation| invocation.record.owner.session_id == Some(lost_id))
        .expect("the running turn's invocation")
        .record
        .id;
    drop(client);
    one.kill_hard();

    #[cfg(not(target_os = "macos"))]
    {
        let _ = lost_pid;
        // While a worker scope of that invocation exists, the provider may still
        // be writing: the row is left running. The test daemon's slice in the
        // harness namespace (`support/isolate.rs`) is a directory of plain files,
        // so the scope is one too.
        let scope = one
            .root
            .join("cgroup-view/seed.slice/seed-workers.slice")
            .join(format!("seed-worker-{invocation}-{}.scope", Uuid::new_v4()));
        std::fs::create_dir_all(&scope).expect("stand-in scope");
        one.spawn();
        let mut client = one.client();
        assert_eq!(session(&mut client, lost_id).status, SessionStatus::Running);
        let refused = client
            .call(
                "ContinueSession",
                json!({ "session_id": lost_id, "query": "hello?" }),
            )
            .expect_err("a continue of a session that may still be running");
        assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
        drop(client);
        assert!(one.stop().success());
        assert!(
            one.stderr().contains("could not be confirmed stopped"),
            "{}",
            one.stderr()
        );

        // Once the scope is gone the row is settled with the kept decision.
        std::fs::remove_dir(&scope).expect("the scope ends");
        one.spawn();
        let mut client = one.client();
        let settled = session(&mut client, lost_id);
        assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
        assert_eq!(
            settled.stop_reason.as_deref(),
            Some("daemon_died_turn_cut_off")
        );
        let model_control: ModelControlStatusReport =
            client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
        assert!(
            model_control.active_invocations.is_empty(),
            "{model_control:?}"
        );
        assert!(one.stderr().contains("settled 1 session(s) left running"));

        // The stand-in of the dead daemon is this test's to end: nothing in this
        // step kills a process the running daemon did not start.
        std::fs::write(one.bin.join("release"), b"").expect("release");
        assert!(one.stop().success());
    }

    // #1633: on macOS there are no cgroups; recovery must keep the row Running while the recorded provider is alive and settle once it ends.
    #[cfg(target_os = "macos")]
    {
        let lost_pid_str = lost_pid.to_string();
        assert!(
            process_exists(&lost_pid_str),
            "the held stand-in should outlive kill_hard on macOS"
        );
        let record_path = one
            .home
            .join("turns")
            .join(format!("{invocation}.macos-provider.json"));
        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(&record_path).expect("macOS provider identity record"),
        )
        .expect("parse macOS provider record");
        assert_eq!(record["pid"], json!(lost_pid));

        one.spawn();
        let mut client = one.client();
        assert_eq!(session(&mut client, lost_id).status, SessionStatus::Running);
        let refused = client
            .call(
                "ContinueSession",
                json!({ "session_id": lost_id, "query": "hello?" }),
            )
            .expect_err("a continue of a session whose provider is still alive");
        assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
        let health = client.call("GetHealthStatus", Value::Null).expect("health");
        assert!(
            health["startup_recovery_preserved_sessions"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| {
                    entry["session_id"] == json!(lost_id)
                        && entry["invocation_id"] == json!(invocation)
                })),
            "expected preserved startup session in health: {health}"
        );
        assert!(
            process_exists(&lost_pid_str),
            "macOS startup recovery must not kill the surviving stand-in"
        );
        drop(client);
        assert!(one.stop().success());
        assert!(
            one.stderr().contains("could not be confirmed stopped"),
            "{}",
            one.stderr()
        );

        std::fs::write(one.bin.join("release"), b"").expect("release the dead daemon's stand-in");
        wait_for("the dead daemon's stand-in to exit", || {
            (!process_exists(&lost_pid_str)).then_some(())
        });
        lost_guard.disarm();

        one.spawn();
        let mut client = one.client();
        let settled = session(&mut client, lost_id);
        assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
        assert_eq!(
            settled.stop_reason.as_deref(),
            Some("daemon_died_turn_cut_off")
        );
        let model_control: ModelControlStatusReport =
            client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
        assert!(
            model_control.active_invocations.is_empty(),
            "{model_control:?}"
        );
        assert!(one.stderr().contains("settled 1 session(s) left running"));
        drop(client);
        assert!(one.stop().success());

        // #1633: prove a recycled pid/pgid with a different start time is not mistaken for the dead daemon's provider.
        assert_recycled_pid_with_different_start_time_is_not_mistaken_for_provider_1633(&base);
        // #1633: prove forced record_spawned failure stops and reaps the child and refuses symlinked <home>/turns.
        assert_record_spawned_failure_fails_closed_with_no_child_left_1633(&base);
        // #1633: prove Starting/missing current invocation is preserved even with a prior turn's record, then cleared via InterruptSessionNow.
        assert_starting_and_missing_current_invocation_preserved_then_recovered_by_interrupt_now_1633(
            &base,
        );
    }
}

// #1633: regression check that macOS startup recovery settles when a dead provider's pid/pgid was recycled by an unrelated process with a different start time.
#[cfg(target_os = "macos")]
fn assert_recycled_pid_with_different_start_time_is_not_mistaken_for_provider_1633(base: &Path) {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    struct DecoyGuard(Child);

    impl Drop for DecoyGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(self.0.try_wait(), Ok(Some(_)) | Err(_)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    let mut recycled = Instance::start(base, "recycled");
    let mut client = recycled.client();
    run_unfenced(&mut client);

    let mut guard = StandInGuard::arm(&recycled.bin, provider_calls(&recycled) + 1);
    let sid = launch(&mut client, "FAKE_CLAUDE_HOLD recycled pid", &recycled.work);
    wait_for("the recycled-pid turn to be running", || {
        (poll(&mut client, sid, None).len() >= 3).then_some(())
    });
    let dead_pid = guard.record_pid();
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    let invocation = model_control
        .active_invocations
        .iter()
        .find(|entry| entry.record.owner.session_id == Some(sid))
        .expect("the recycled-pid turn's invocation")
        .record
        .id;
    drop(client);
    recycled.kill_hard();

    let dead_pid_str = dead_pid.to_string();
    std::fs::write(recycled.bin.join("release"), b"").expect("release stand-in");
    wait_for("the original stand-in to exit", || {
        (!process_exists(&dead_pid_str)).then_some(())
    });
    guard.disarm();

    let mut decoy_cmd = Command::new("/bin/sleep");
    decoy_cmd
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the decoy into its own process group.
    unsafe {
        decoy_cmd.pre_exec(|| {
            if nix::libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut decoy = DecoyGuard(decoy_cmd.spawn().expect("spawn unrelated sleep decoy"));
    let decoy_pid = i32::try_from(decoy.0.id()).expect("decoy pid fits i32");
    let (decoy_pgid, decoy_start) = wait_for("decoy process identity", || {
        support::stand_in_process_identity_for_test(decoy_pid)
    });
    assert_eq!(decoy_pgid, decoy_pid, "decoy should lead its own pgid");

    let record_path = recycled
        .home
        .join("turns")
        .join(format!("{invocation}.macos-provider.json"));
    let mut record: Value = serde_json::from_str(
        &std::fs::read_to_string(&record_path).expect("read macOS provider record"),
    )
    .expect("parse macOS provider record");
    assert_eq!(record["pid"], json!(dead_pid));
    // #1633: simulate PID and PGID reuse by pointing the dead provider's record at the live decoy with an earlier start time.
    record["pid"] = json!(decoy_pid);
    record["pgid"] = json!(decoy_pid);
    record["started_micros"] = json!(decoy_start.saturating_sub(1));
    std::fs::write(
        &record_path,
        serde_json::to_vec(&record).expect("serialize rewritten record"),
    )
    .expect("rewrite macOS provider record");

    recycled.spawn();
    let mut client = recycled.client();
    let settled = session(&mut client, sid);
    assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
    assert_eq!(
        settled.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    assert!(
        model_control.active_invocations.is_empty(),
        "{model_control:?}"
    );
    assert!(
        decoy.0.try_wait().expect("poll decoy").is_none(),
        "unrelated process reusing pid {decoy_pid} must stay alive and untouched"
    );
    drop(client);
    assert!(recycled.stop().success());
    drop(decoy);
}

// #1633: integration check that planted non-dir or symlinked <home>/turns fails LaunchSession and leaves zero provider children behind.
#[cfg(target_os = "macos")]
fn assert_record_spawned_failure_fails_closed_with_no_child_left_1633(base: &Path) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let count_matching_stand_ins = |bin: &Path| -> usize {
        let claude = bin.join("claude");
        let needle = claude.as_os_str().as_encoded_bytes();
        let my_uid = nix::unistd::geteuid().as_raw();
        let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
        let pids = rsid_core::libproc_macos::list_pids().expect("list_pids");
        let mut matches = 0_usize;
        for pid in pids {
            if pid <= 1 || pid == self_pid {
                continue;
            }
            let Ok(snap) = rsid_core::libproc_macos::process_snapshot(pid) else {
                continue;
            };
            if snap.uid != my_uid || snap.zombie {
                continue;
            }
            let Ok(raw) = rsid_core::libproc_macos::process_arguments(pid, 2 * 1024 * 1024) else {
                continue;
            };
            if support::procargs_argv_contains(&raw, needle) == Some(true) {
                matches += 1;
            }
        }
        matches
    };

    let mut inst = Instance::start(base, "record-fail");
    let mut client = inst.client();
    run_unfenced(&mut client);

    // #1633: startup recovery refreshes <home>/turns/.macos-boot-uuid before any turn can be admitted.
    let turns_dir = inst.home.join("turns");
    let boot_marker = turns_dir.join(".macos-boot-uuid");
    let current_boot = rsid_core::os_boot::macos_boot_session_uuid().expect("macOS boot UUID");
    assert_eq!(
        std::fs::read_to_string(&boot_marker)
            .expect("startup recovery should refresh .macos-boot-uuid")
            .trim(),
        current_boot.to_string(),
        "startup recovery must refresh <home>/turns/.macos-boot-uuid before admitting turns"
    );
    std::fs::remove_file(&boot_marker).expect("remove boot marker before planting non-dir");
    std::fs::remove_dir(&turns_dir).expect("remove turns dir before planting non-dir");

    std::fs::write(&turns_dir, b"planted-non-dir").expect("plant non-dir turns");
    let _ = client
        .call(
            "LaunchSession",
            launch_params("FAKE_CLAUDE_HOLD non-dir turns", &inst.work),
        )
        .expect_err("LaunchSession must fail closed when <home>/turns is not a directory");
    if let Ok(pid) = std::fs::read_to_string(inst.bin.join("pid-1.txt")) {
        assert!(
            !process_exists(&pid),
            "unrecorded provider pid {pid} must not survive failed record_spawned"
        );
    }
    assert_eq!(
        count_matching_stand_ins(&inst.bin),
        0,
        "no stand-in provider process may remain after non-dir <home>/turns failure"
    );

    std::fs::remove_file(inst.home.join("turns")).expect("remove planted non-dir");
    let target = base.join("record-fail-symlink-target");
    std::fs::create_dir_all(&target).expect("create symlink target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
        .expect("chmod symlink target");
    symlink(&target, inst.home.join("turns")).expect("plant symlinked turns");
    let _ = client
        .call(
            "LaunchSession",
            launch_params("FAKE_CLAUDE_HOLD symlink turns", &inst.work),
        )
        .expect_err("LaunchSession must fail closed when <home>/turns is a symlink");
    assert_eq!(
        std::fs::read_dir(&target)
            .expect("read symlink target")
            .count(),
        0,
        "no provider record may be written through a symlinked <home>/turns"
    );
    assert_eq!(
        count_matching_stand_ins(&inst.bin),
        0,
        "no stand-in provider process may remain after symlinked <home>/turns failure"
    );

    drop(client);
    assert!(inst.stop().success());
}

// #1633: integration check that a Starting row missing its current invocation record is preserved despite a prior turn's record, then cleared via InterruptSessionNow.
#[cfg(target_os = "macos")]
fn assert_starting_and_missing_current_invocation_preserved_then_recovered_by_interrupt_now_1633(
    base: &Path,
) {
    use std::os::unix::fs::PermissionsExt;

    let mut inst = Instance::start(base, "no-rec-exit");
    let mut client = inst.client();
    run_unfenced(&mut client);

    let sid = launch(&mut client, "turn 1 clean", &inst.work);
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    let inv1_str: String = rusqlite::Connection::open(inst.home.join("seed.db"))
        .expect("open seed.db")
        .query_row(
            "SELECT model_invocation_id FROM sessions WHERE id = ?1",
            [sid.to_string()],
            |row| row.get(0),
        )
        .expect("read turn 1 invocation");
    let inv1_record_path = inst
        .home
        .join("turns")
        .join(format!("{inv1_str}.macos-provider.json"));
    let inv1_record_bytes =
        std::fs::read(&inv1_record_path).expect("turn 1 macOS provider record should exist");

    let turn1_event_count = poll(&mut client, sid, None).len();
    let mut guard2 = StandInGuard::arm(&inst.bin, provider_calls(&inst) + 1);
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "FAKE_CLAUDE_HOLD turn 2 missing record",
            }),
        )
        .expect("start turn 2");
    wait_for("turn 2 running with recorded pid", || {
        let pid_ready = std::fs::read_to_string(inst.bin.join("pid-2.txt"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .is_some_and(|pid| pid > 1);
        (pid_ready
            && poll(&mut client, sid, None).len() >= turn1_event_count + 3
            && session(&mut client, sid).status == SessionStatus::Running)
            .then_some(())
    });
    let pid2 = guard2.record_pid();
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    let inv2 = model_control
        .active_invocations
        .iter()
        .find(|entry| entry.record.owner.session_id == Some(sid))
        .expect("turn 2 active invocation")
        .record
        .id;
    drop(client);
    inst.kill_hard();

    let pid2_str = pid2.to_string();
    std::fs::write(inst.bin.join("release"), b"").expect("release turn 2 stand-in");
    wait_for("turn 2 stand-in exited", || {
        (!process_exists(&pid2_str)).then_some(())
    });
    guard2.disarm();
    std::fs::remove_file(inst.bin.join("release")).expect("clear release");

    let inv2_record_path = inst
        .home
        .join("turns")
        .join(format!("{inv2}.macos-provider.json"));
    std::fs::remove_file(&inv2_record_path).expect("delete current invocation record");
    std::fs::write(&inv1_record_path, &inv1_record_bytes).expect("restore prior turn record");
    std::fs::set_permissions(&inv1_record_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod prior turn record");
    {
        let store =
            rsid_store::store::Store::open(&inst.home.join("seed.db")).expect("open seed.db");
        store
            .conn
            .execute(
                "UPDATE sessions SET status = 'Starting' WHERE id = ?1",
                [sid.to_string()],
            )
            .expect("mark session Starting");
    }

    inst.spawn();
    let mut client = inst.client();
    assert_eq!(
        session(&mut client, sid).status,
        SessionStatus::Starting,
        "Starting row with missing current invocation record must be preserved even when prior turn record exists"
    );
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert!(
        health["startup_recovery_preserved_sessions"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["session_id"] == json!(sid) && entry["invocation_id"] == json!(inv2)
            })),
        "expected preserved Starting session in health: {health}"
    );
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "blocked while preserved" }),
        )
        .expect_err("ContinueSession must be refused while Starting row is preserved");
    assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
    assert!(
        inst.stderr().contains("could not be confirmed stopped"),
        "{}",
        inst.stderr()
    );

    let cleared = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": sid, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow must recover preserved no-record session when no live process exists");
    assert_eq!(cleared, json!({ "cancelled": true }));
    let settled = session(&mut client, sid);
    assert_eq!(settled.status, SessionStatus::Interrupted, "{settled:?}");
    assert_eq!(
        settled.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert!(
        health["startup_recovery_preserved_sessions"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "startup_recovery_preserved_sessions should be empty after InterruptSessionNow: {health}"
    );
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    assert!(
        model_control.active_invocations.is_empty(),
        "{model_control:?}"
    );

    client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "turn 3 after InterruptSessionNow" }),
        )
        .expect("ContinueSession should succeed after InterruptSessionNow");
    wait_for_status(&mut client, sid, SessionStatus::Completed);

    drop(client);
    assert!(inst.stop().success());
}

// #1627: a forced failure after kill_hard must end and reap the held stand-in before scratch drops.
#[test]
fn a_forced_failure_after_kill_hard_leaves_no_held_stand_in_1627() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let observed_pid = std::sync::atomic::AtomicI32::new(0);
    let bin = base.join("one/bin");

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut one = Instance::start(&base, "one");
        let mut client = one.client();
        run_unfenced(&mut client);

        let mut guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
        let session_id = launch(&mut client, "FAKE_CLAUDE_HOLD forced failure", &one.work);
        wait_for("the held turn to be running", || {
            (poll(&mut client, session_id, None).len() >= 3).then_some(())
        });
        let pid = guard.record_pid();
        assert!(
            guard.has_recorded_identity(),
            "guard did not capture the live stand-in identity"
        );
        observed_pid.store(pid, std::sync::atomic::Ordering::SeqCst);
        assert!(
            process_exists(&pid.to_string()),
            "the held stand-in is not running"
        );
        drop(client);
        one.kill_hard();
        assert!(
            process_exists(&pid.to_string()),
            "the held stand-in should outlive kill_hard until the guard drops"
        );
        panic!("forced failure after kill_hard");
    }));

    assert!(outcome.is_err(), "expected the forced failure panic");
    let pid = observed_pid.load(std::sync::atomic::Ordering::SeqCst);
    assert!(pid > 1, "guard did not record a stand-in pid");
    assert!(
        bin.join("release").exists(),
        "guard did not write the release file on drop"
    );
    // #1639: poll up to 5s every 20ms for the killed stand-in and its group to exit; macOS zombies awaiting launchd reap count as exited.
    let deadline = Instant::now() + Duration::from_secs(5);
    while (stand_in_pid_alive(pid) || stand_in_pgid_alive(pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !stand_in_pid_alive(pid),
        "held stand-in pid {pid} survived panic unwind after kill_hard"
    );
    assert!(
        !stand_in_pgid_alive(pid),
        "held stand-in process group {pid} survived panic unwind after kill_hard"
    );

    // #1627: verify pid/pgid <= 1, mismatched identity, and runner-group refusals.
    assert_stand_in_guard_refusals_1627(&base);
}

// #1627: unit coverage proving StandInGuard refuses unsafe pids, unsafe pgids, mismatched identity, and the runner's process group.
fn assert_stand_in_guard_refusals_1627(base: &Path) {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    struct ChildCleanup {
        child: Child,
        stop_file: Option<PathBuf>,
    }

    impl Drop for ChildCleanup {
        fn drop(&mut self) {
            if let Some(stop_file) = &self.stop_file {
                let _ = std::fs::write(stop_file, b"");
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let runner_pid = nix::unistd::getpid().as_raw();
    let runner_pgid = nix::unistd::getpgrp().as_raw();

    // #1627: require both start_time and argv to be readable and match; fail closed if either is missing or mismatches.
    assert!(support::stand_in_identity_matches(
        Some(100),
        Some(100),
        Some(true),
    ));
    assert!(!support::stand_in_identity_matches(
        Some(100),
        Some(101),
        Some(true),
    ));
    assert!(!support::stand_in_identity_matches(
        Some(100),
        Some(100),
        Some(false),
    ));
    assert!(!support::stand_in_identity_matches(
        None,
        Some(100),
        Some(true),
    ));
    assert!(!support::stand_in_identity_matches(
        Some(100),
        None,
        Some(true),
    ));
    assert!(!support::stand_in_identity_matches(
        Some(100),
        Some(100),
        None,
    ));

    // #1627: verify signal-planning refusals for pid <= 1, pgid <= 1, runner pid/pgid, and drifted current pgid.
    let sim_runner_pid = 2000;
    let sim_runner_pgid = 1500;
    let safe_pid = 3000;
    let other_pgid = 3001;
    for bad_pid in [-1, 0, 1] {
        assert_eq!(
            support::plan_stand_in_signal(
                bad_pid,
                Some(safe_pid),
                Some(safe_pid),
                true,
                sim_runner_pid,
                sim_runner_pgid,
            ),
            support::StandInSignalAction::Skip,
            "pid {bad_pid} must never be signaled"
        );
    }
    for bad_pgid in [None, Some(-1), Some(0), Some(1)] {
        assert_eq!(
            support::plan_stand_in_signal(
                safe_pid,
                bad_pgid,
                Some(safe_pid),
                true,
                sim_runner_pid,
                sim_runner_pgid,
            ),
            support::StandInSignalAction::Skip,
            "recorded pgid {bad_pgid:?} must never be signaled"
        );
        assert_eq!(
            support::plan_stand_in_signal(
                safe_pid,
                Some(safe_pid),
                bad_pgid,
                true,
                sim_runner_pid,
                sim_runner_pgid,
            ),
            support::StandInSignalAction::Skip,
            "current pgid {bad_pgid:?} must never be signaled"
        );
    }
    assert_eq!(
        support::plan_stand_in_signal(
            sim_runner_pid,
            Some(sim_runner_pgid),
            Some(sim_runner_pgid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::Skip,
        "runner pid must never be signaled"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            sim_runner_pgid,
            Some(sim_runner_pgid),
            Some(sim_runner_pgid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::Skip,
        "runner process-group leader must never be signaled"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(sim_runner_pgid),
            Some(sim_runner_pgid),
            false,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::Skip,
        "unverified target in runner pgid must never be signaled"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(sim_runner_pgid),
            Some(sim_runner_pgid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::KillPid(safe_pid),
        "runner pgid must never receive killpg; fall back to plain kill only on verified pid"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(sim_runner_pid),
            Some(sim_runner_pid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::KillPid(safe_pid),
        "runner pid as pgid must never receive killpg"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(safe_pid),
            Some(other_pgid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::KillPid(safe_pid),
        "drifted current pgid must skip killpg and fall back to plain kill on verified pid"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(safe_pid),
            Some(other_pgid),
            false,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::Skip,
        "drifted current pgid with unverified identity must skip all signals"
    );
    assert_eq!(
        support::plan_stand_in_signal(
            safe_pid,
            Some(safe_pid),
            Some(safe_pid),
            true,
            sim_runner_pid,
            sim_runner_pgid,
        ),
        support::StandInSignalAction::KillProcessGroup(safe_pid),
        "verified dedicated stand-in process group should receive killpg"
    );

    #[cfg(target_os = "macos")]
    {
        // #1627: macOS KERN_PROCARGS2 parsing must match argv only, never inherited environment variables.
        let needle = b"/private/tmp/seedd-t-x/one/bin/claude";
        let mut argv_hit = 2i32.to_ne_bytes().to_vec();
        argv_hit.extend_from_slice(b"/bin/sh\0\0\0\0");
        argv_hit.extend_from_slice(b"/bin/sh\0/private/tmp/seedd-t-x/one/bin/claude\0");
        argv_hit.extend_from_slice(b"PATH=/usr/bin\0\0");
        assert_eq!(
            support::procargs_argv_contains(&argv_hit, needle),
            Some(true)
        );

        let mut env_only = 2i32.to_ne_bytes().to_vec();
        env_only.extend_from_slice(b"/bin/sleep\0\0");
        env_only.extend_from_slice(b"/bin/sleep\060\0");
        env_only.extend_from_slice(b"CLAUDE=/private/tmp/seedd-t-x/one/bin/claude\0\0");
        assert_eq!(
            support::procargs_argv_contains(&env_only, needle),
            Some(false)
        );

        let mut truncated = 2i32.to_ne_bytes().to_vec();
        truncated.extend_from_slice(b"/bin/sh\0\0/bin/sh\0");
        assert_eq!(support::procargs_argv_contains(&truncated, needle), None);
    }

    let bin = base.join("refusal/bin");
    std::fs::create_dir_all(&bin).expect("refusal bin dir");

    // #1627: a guard fed pid <= 1 rejects it in record_pid and drop without capturing identity or signaling.
    for bad_pid in ["1", "0", "-1"] {
        std::fs::write(bin.join("pid-1.txt"), bad_pid).expect("write bad pid");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = StandInGuard::arm(&bin, 1);
            let _ = guard.record_pid();
        }));
        assert!(panicked.is_err(), "record_pid must reject pid {bad_pid}");
        let unrecorded = StandInGuard::arm(&bin, 1);
        assert!(!unrecorded.has_recorded_identity());
        drop(unrecorded);
    }
    let bad_recorded = StandInGuard::with_recorded_for_test(&bin, 1, Some(1), Some(1));
    drop(bad_recorded);

    // #1627: a guard fed the runner's own pid/pgid captures no stand-in identity and refuses to signal.
    std::fs::write(bin.join("pid-2.txt"), runner_pid.to_string()).expect("write runner pid");
    let mut runner_guard = StandInGuard::arm(&bin, 2);
    assert_eq!(runner_guard.record_pid(), runner_pid);
    assert!(
        !runner_guard.has_recorded_identity(),
        "runner process does not match stand-in argv and must not be captured"
    );
    drop(runner_guard);
    let runner_identity = support::stand_in_process_identity_for_test(runner_pid);
    let runner_recorded = StandInGuard::with_recorded_for_test(
        &bin,
        runner_pid,
        Some(runner_pgid),
        runner_identity.map(|(_, start)| start),
    );
    drop(runner_recorded);

    // #1627: a guard fed an unrelated process (mismatched argv) or pgid <= 1 refuses to signal even when start_time matches.
    let mut sleeper = ChildCleanup {
        child: Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn unrelated sleep"),
        stop_file: None,
    };
    let sleep_pid = i32::try_from(sleeper.child.id()).expect("sleep pid fits i32");
    let (sleep_pgid, sleep_start) = wait_for("sleep process identity", || {
        support::stand_in_process_identity_for_test(sleep_pid)
    });
    std::fs::write(bin.join("pid-3.txt"), sleep_pid.to_string()).expect("write sleep pid");
    let mut sleep_guard = StandInGuard::arm(&bin, 3);
    assert_eq!(sleep_guard.record_pid(), sleep_pid);
    assert!(
        !sleep_guard.has_recorded_identity(),
        "unrelated process must not be captured as stand-in"
    );
    drop(sleep_guard);
    assert!(
        sleeper.child.try_wait().expect("poll sleep").is_none(),
        "guard signaled an unrelated process via record_pid/resolve_unrecorded"
    );
    let recycled_before_record =
        StandInGuard::with_recorded_for_test(&bin, sleep_pid, Some(sleep_pgid), Some(sleep_start));
    drop(recycled_before_record);
    assert!(
        sleeper.child.try_wait().expect("poll sleep").is_none(),
        "guard signaled a process with matching start_time but mismatched argv"
    );
    let bad_pgid_guard =
        StandInGuard::with_recorded_for_test(&bin, sleep_pid, Some(1), Some(sleep_start));
    drop(bad_pgid_guard);
    assert!(
        sleeper.child.try_wait().expect("poll sleep").is_none(),
        "guard signaled a process when recorded pgid <= 1"
    );
    drop(sleeper);

    // #1627: a verified stand-in in the runner's own pgid refuses killpg and mismatched/missing start_time, falling back to plain kill only when full identity matches.
    if runner_pid > 1 && runner_pgid > 1 {
        let claude_script = bin.join("claude");
        std::fs::write(
            &claude_script,
            "#!/bin/sh\nprintf '%s' \"$$\" > \"$1/pid-4.txt\"\nwhile [ ! -e \"$1/stop-helper\" ]; do [ -d \"$1\" ] || exit 1; sleep 0.05; done\n",
        )
        .expect("write helper claude");
        std::fs::set_permissions(&claude_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod helper claude");
        let stop_file = bin.join("stop-helper");
        use support::staged::StagedCommand;
        let mut helper = ChildCleanup {
            child: Command::new(&claude_script)
                .arg(&bin)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn_staged()
                .expect("spawn helper claude in runner pgid"),
            stop_file: Some(stop_file),
        };
        let helper_pid = i32::try_from(helper.child.id()).expect("helper pid fits i32");
        wait_for("helper pid file", || {
            let pid = std::fs::read_to_string(bin.join("pid-4.txt"))
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())?;
            (pid == helper_pid).then_some(())
        });
        let (helper_pgid, helper_start) = wait_for("helper process identity", || {
            support::stand_in_process_identity_for_test(helper_pid)
        });
        assert_eq!(
            helper_pgid, runner_pgid,
            "helper must inherit the runner's own pgid for this refusal test"
        );

        let missing_start =
            StandInGuard::with_recorded_for_test(&bin, helper_pid, Some(helper_pgid), None);
        drop(missing_start);
        assert!(
            helper.child.try_wait().expect("poll helper").is_none(),
            "guard signaled a stand-in whose start_time was unreadable"
        );

        let wrong_start = StandInGuard::with_recorded_for_test(
            &bin,
            helper_pid,
            Some(helper_pgid),
            Some(helper_start.wrapping_add(1)),
        );
        drop(wrong_start);
        assert!(
            helper.child.try_wait().expect("poll helper").is_none(),
            "guard signaled a stand-in whose start_time did not match"
        );

        let mut own_pgid_guard = StandInGuard::arm(&bin, 4);
        assert_eq!(own_pgid_guard.record_pid(), helper_pid);
        assert!(
            own_pgid_guard.has_recorded_identity(),
            "verified stand-in in runner pgid should be recorded"
        );
        drop(own_pgid_guard);
        // #1639: bound helper reaping with try_wait so a failed plain-kill fallback fails cleanly instead of hanging.
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = helper.child.try_wait().expect("poll helper") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "verified stand-in in runner pgid did not exit within 5s after plain kill fallback"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            !status.success(),
            "verified stand-in in runner pgid should be stopped via plain kill fallback"
        );
    }
}
