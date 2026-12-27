#![cfg(target_os = "macos")]

mod support;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{Duration, Instant};

use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::ConversationBatchResponse;
use rsi_common::types::{ConversationEvent, Session, SessionProvider, SessionStatus};
use rsid_core::{libproc_macos, os_boot};
use rsid_store::daemon_restart_persistence::{
    INCARNATION_RESTORED_OS_BOOT_KEY, WATCHDOG_INCARNATION_RESTORED_AT_KEY,
};
use rsid_store::store::Store;
use serde_json::{Value, json};
use support::{Client, Instance, StandInGuard, isolate, run_until_exit, scratch, seedd_command};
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
        "tags": ["seed-recovery-macos"],
        "workflow_id": null,
        "workflow_id_override": null,
    })
}

fn launch(client: &mut Client, query: &str, working_dir: &Path) -> Uuid {
    #[derive(serde::Deserialize)]
    struct LaunchSessionResult {
        session_id: Uuid,
    }
    client
        .read::<LaunchSessionResult>("LaunchSession", launch_params(query, working_dir))
        .session_id
}

fn run_unfenced(client: &mut Client) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

fn session(client: &mut Client, session_id: Uuid) -> Session {
    client.read("GetSession", json!({ "session_id": session_id }))
}

fn poll(client: &mut Client, session_id: Uuid, since: Option<i32>) -> Vec<ConversationEvent> {
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": session_id, "since_sequence": since }] }),
    );
    batch
        .conversations
        .into_iter()
        .next()
        .expect("conversation entry")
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
        let row = session(client, session_id);
        (row.status == status).then_some(row)
    })
}

fn provider_calls(instance: &Instance) -> u32 {
    std::fs::read_to_string(instance.bin.join("calls"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

// #1635: probe macOS process liveness via libproc_macos instead of /proc or setuid /bin/ps.
fn process_alive(pid: i32) -> bool {
    match libproc_macos::process_snapshot(pid) {
        Ok(snap) => !snap.zombie,
        Err(code) => !libproc_macos::exited(code),
    }
}

// #1635: scan live same-UID processes via libproc_macos to prove failed launches leave no stand-in behind.
fn count_matching_stand_ins(bin: &Path) -> usize {
    let claude = bin.join("claude");
    let needle = claude.as_os_str().as_encoded_bytes();
    let my_uid = nix::unistd::geteuid().as_raw();
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let pids = libproc_macos::list_pids().expect("list_pids");
    let mut matches = 0_usize;
    for pid in pids {
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(snap) = libproc_macos::process_snapshot(pid) else {
            continue;
        };
        if snap.uid != my_uid || snap.zombie {
            continue;
        }
        let Ok(raw) = libproc_macos::process_arguments(pid, 2 * 1024 * 1024) else {
            continue;
        };
        if support::procargs_argv_contains(&raw, needle) == Some(true) {
            matches += 1;
        }
    }
    matches
}

fn active_invocation_for(client: &mut Client, session_id: Uuid) -> Uuid {
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    model_control
        .active_invocations
        .iter()
        .find(|entry| entry.record.owner.session_id == Some(session_id))
        .expect("active invocation for session")
        .record
        .id
}

fn health_has_preserved(client: &mut Client, session_id: Uuid, invocation_id: Uuid) -> bool {
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    health["startup_recovery_preserved_sessions"]
        .as_array()
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["session_id"] == json!(session_id)
                    && entry["invocation_id"] == json!(invocation_id)
            })
        })
}

fn set_store_boot_uuid(home: &Path, boot: Uuid) {
    let store = Store::open(&home.join("seed.db")).expect("open seed.db");
    let now = chrono::Utc::now().to_rfc3339();
    let boot_str = boot.to_string();
    for (key, value) in [
        (WATCHDOG_INCARNATION_RESTORED_AT_KEY, now.as_str()),
        (INCARNATION_RESTORED_OS_BOOT_KEY, boot_str.as_str()),
    ] {
        store
            .conn
            .execute(
                "INSERT INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                rusqlite::params![key, value, now],
            )
            .expect("set daemon_settings boot marker");
    }
}

fn write_turns_boot_marker(home: &Path, boot: Uuid) {
    let marker = home.join("turns").join(".macos-boot-uuid");
    std::fs::write(&marker, boot.to_string()).expect("write .macos-boot-uuid");
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600))
        .expect("chmod .macos-boot-uuid");
}

// #1635: out-of-process macOS dead-daemon recovery preserves a live held stand-in after kill_hard and settles daemon_died_turn_cut_off once it exits.
#[test]
fn dead_daemon_startup_recovery_preserves_live_stand_in_and_settles_after_exit() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "dead-daemon");
    let mut client = one.client();
    run_unfenced(&mut client);

    let mut guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let sid = launch(&mut client, "FAKE_CLAUDE_HOLD dead-daemon", &one.work);
    wait_for("held turn running", || {
        (poll(&mut client, sid, None).len() >= 3
            && session(&mut client, sid).status == SessionStatus::Running)
            .then_some(())
    });
    let lost_pid = guard.record_pid();
    let invocation = active_invocation_for(&mut client, sid);
    drop(client);
    one.kill_hard();

    assert!(
        process_alive(lost_pid),
        "held stand-in pid {lost_pid} must outlive kill_hard"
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
    assert_eq!(session(&mut client, sid).status, SessionStatus::Running);
    assert!(
        health_has_preserved(&mut client, sid, invocation),
        "expected preserved startup session in health"
    );
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "blocked while live" }),
        )
        .expect_err("ContinueSession must be refused while dead daemon stand-in is live");
    assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
    assert!(
        process_alive(lost_pid),
        "macOS startup recovery must not kill the surviving stand-in"
    );
    drop(client);
    assert!(one.stop().success());
    assert!(
        one.stderr().contains("could not be confirmed stopped"),
        "{}",
        one.stderr()
    );

    std::fs::write(one.bin.join("release"), b"").expect("release held stand-in");
    wait_for("held stand-in exited", || {
        (!process_alive(lost_pid)).then_some(())
    });
    guard.disarm();

    one.spawn();
    let mut client = one.client();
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
        "expected empty preserved sessions after settlement: {health}"
    );
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    assert!(
        model_control.active_invocations.is_empty(),
        "{model_control:?}"
    );
    assert!(
        one.stderr().contains("settled 1 session(s) left running"),
        "{}",
        one.stderr()
    );

    client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "resume after recovery" }),
        )
        .expect("ContinueSession should succeed after settlement");
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    drop(client);
    assert!(one.stop().success());
}

// #1635: out-of-process check that a stale <home>/turns boot marker with an unchanged store boot stays preserved, while a genuine simulated boot change settles it.
#[test]
fn same_boot_preservation_versus_simulated_boot_change() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "boot-change");
    let mut client = one.client();
    run_unfenced(&mut client);

    let mut guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let sid = launch(&mut client, "FAKE_CLAUDE_HOLD boot-change", &one.work);
    wait_for("held turn running", || {
        (poll(&mut client, sid, None).len() >= 3
            && session(&mut client, sid).status == SessionStatus::Running)
            .then_some(())
    });
    let pid = guard.record_pid();
    let invocation = active_invocation_for(&mut client, sid);
    drop(client);
    one.kill_hard();

    std::fs::write(one.bin.join("release"), b"").expect("release stand-in");
    wait_for("stand-in exited", || (!process_alive(pid)).then_some(()));
    guard.disarm();
    std::fs::remove_file(one.bin.join("release")).expect("clear release");

    let record_path = one
        .home
        .join("turns")
        .join(format!("{invocation}.macos-provider.json"));
    std::fs::remove_file(&record_path).expect("remove invocation record");

    let current_boot = os_boot::macos_boot_session_uuid().expect("current macOS boot UUID");
    let old_boot = Uuid::new_v4();
    assert_ne!(old_boot, current_boot);

    // #1635: stale <home>/turns boot marker with unchanged store boot must preserve the missing-record session and refresh the turns marker.
    write_turns_boot_marker(&one.home, old_boot);
    set_store_boot_uuid(&one.home, current_boot);
    one.spawn();
    let mut client = one.client();
    assert_eq!(
        session(&mut client, sid).status,
        SessionStatus::Running,
        "stale turns boot marker with unchanged store boot must stay preserved"
    );
    assert!(health_has_preserved(&mut client, sid, invocation));
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "blocked on same boot" }),
        )
        .expect_err("ContinueSession must be refused while preserved");
    assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
    let refreshed = std::fs::read_to_string(one.home.join("turns").join(".macos-boot-uuid"))
        .expect("read refreshed boot marker");
    assert_eq!(refreshed.trim(), current_boot.to_string());
    drop(client);
    assert!(one.stop().success());

    // #1635: refreshed current-boot marker still vetoes a stale store boot marker until both reflect a reboot.
    set_store_boot_uuid(&one.home, old_boot);
    one.spawn();
    let mut client = one.client();
    assert_eq!(
        session(&mut client, sid).status,
        SessionStatus::Running,
        "current-boot turns marker must preserve missing-record session even if store boot is stale"
    );
    assert!(health_has_preserved(&mut client, sid, invocation));
    drop(client);
    assert!(one.stop().success());

    // #1635: simulated OS reboot with both store boot and turns boot marker on old_boot settles daemon_died_turn_cut_off.
    write_turns_boot_marker(&one.home, old_boot);
    set_store_boot_uuid(&one.home, old_boot);
    one.spawn();
    let mut client = one.client();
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
        "expected empty preserved sessions after boot change: {health}"
    );
    let model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    assert!(
        model_control.active_invocations.is_empty(),
        "{model_control:?}"
    );
    let refreshed_after = std::fs::read_to_string(one.home.join("turns").join(".macos-boot-uuid"))
        .expect("read refreshed boot marker after settlement");
    assert_eq!(refreshed_after.trim(), current_boot.to_string());
    drop(client);
    assert!(one.stop().success());
}

// #1635: out-of-process check that <home>/turns symlink, non-dir, and bad-mode are refused at startup and runtime without writing through links or leaking stand-ins.
#[test]
fn turns_dir_rejects_symlink_non_dir_and_bad_mode_without_writing_through_link() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");

    for kind in ["symlink", "nondir", "badmode"] {
        let root = base.join(format!("start-{kind}"));
        let work = root.join("work");
        let bin = root.join("bin");
        let home = root.join("seed-home");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
            .expect("chmod home");
        let turns = home.join("turns");
        let symlink_target = base.join(format!("start-{kind}-target"));
        match kind {
            "symlink" => {
                std::fs::create_dir_all(&symlink_target).expect("symlink target");
                std::fs::set_permissions(&symlink_target, std::fs::Permissions::from_mode(0o700))
                    .expect("chmod target");
                symlink(&symlink_target, &turns).expect("plant symlink turns");
            }
            "nondir" => {
                std::fs::write(&turns, b"not-a-directory").expect("plant non-dir turns");
            }
            "badmode" => {
                std::fs::create_dir_all(&turns).expect("create badmode turns");
                std::fs::set_permissions(&turns, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod badmode turns");
            }
            _ => unreachable!(),
        }

        let path = format!("{}:/usr/bin:/bin", bin.display());
        let mut command = seedd_command(&path);
        command.args(["--home", home.to_str().expect("utf-8 home")]);
        isolate::isolate(&mut command, &root, true).expect("isolate");
        let output = run_until_exit(&mut command, Duration::from_secs(20))
            .expect("seedd must exit promptly when <home>/turns is invalid");
        let stderr = support::text(&output.stderr);
        assert!(
            !output.status.success(),
            "{kind}: seedd must refuse to start:\n{stderr}"
        );
        assert!(
            !home.join("daemon.sock").exists(),
            "{kind}: refused seedd must not bind daemon.sock"
        );
        assert!(
            stderr.contains("seedd start-up recovery failed")
                && stderr.contains("could not be confirmed stopped"),
            "{kind}: unexpected stderr:\n{stderr}"
        );
        if kind == "symlink" {
            assert_eq!(
                std::fs::read_dir(&symlink_target)
                    .expect("read target")
                    .count(),
                0,
                "seedd must write nothing through a symlinked <home>/turns at startup"
            );
        }
        if kind == "badmode" {
            assert_eq!(
                std::fs::read_dir(&turns)
                    .expect("read badmode turns")
                    .count(),
                0,
                "seedd must write nothing into a bad-mode <home>/turns at startup"
            );
        }
    }

    // #1637: keep a post-Instance::drop bin fallback guard so a timeout or panic during negative launches cannot orphan a stand-in.
    let mut bin_guard = StandInGuard::arm_bin(&base.join("runtime-turns").join("bin"));
    let mut inst = Instance::start(&base, "runtime-turns");
    let mut client = inst.client();
    run_unfenced(&mut client);

    let turns = inst.home.join("turns");
    let boot_marker = turns.join(".macos-boot-uuid");
    let current_boot = os_boot::macos_boot_session_uuid().expect("current macOS boot UUID");
    assert_eq!(
        std::fs::read_to_string(&boot_marker)
            .expect("read boot marker")
            .trim(),
        current_boot.to_string()
    );
    std::fs::remove_file(&boot_marker).expect("remove boot marker");
    std::fs::remove_dir(&turns).expect("remove clean turns dir");

    let rt_target = base.join("runtime-symlink-target");
    std::fs::create_dir_all(&rt_target).expect("create rt_target");
    std::fs::set_permissions(&rt_target, std::fs::Permissions::from_mode(0o700))
        .expect("chmod rt_target");
    symlink(&rt_target, &turns).expect("plant runtime symlink turns");
    // #1637: arm StandInGuard before negative LaunchSession so unexpected launch success or failed assertions clean up FAKE_CLAUDE_HOLD.
    let mut symlink_guard = StandInGuard::arm(&inst.bin, provider_calls(&inst) + 1);
    let err = client
        .call(
            "LaunchSession",
            launch_params("FAKE_CLAUDE_HOLD runtime symlink turns", &inst.work),
        )
        .expect_err("LaunchSession must fail closed when <home>/turns is a symlink");
    assert!(
        err.message.contains(&format!(
            "macos provider records directory {} is a symlink; could not be confirmed stopped",
            turns.display()
        )) && (err.message.contains("macos_provider_record_failed")
            || err.data.as_ref().and_then(|data| data["code"].as_str())
                == Some("login_cleanup_pending")),
        "expected symlink <home>/turns refusal, got: {err:?}"
    );
    assert_eq!(
        std::fs::read_dir(&rt_target)
            .expect("read rt_target")
            .count(),
        0,
        "LaunchSession must write nothing through a symlinked <home>/turns"
    );
    assert_eq!(
        count_matching_stand_ins(&inst.bin),
        0,
        "no stand-in may survive symlinked <home>/turns launch failure"
    );
    symlink_guard.disarm();
    std::fs::remove_file(&turns).expect("remove symlink turns");

    std::fs::write(&turns, b"runtime-non-dir").expect("plant runtime non-dir");
    // #1637: arm StandInGuard before negative LaunchSession so unexpected launch success or failed assertions clean up FAKE_CLAUDE_HOLD.
    let mut nondir_guard = StandInGuard::arm(&inst.bin, provider_calls(&inst) + 1);
    let err = client
        .call(
            "LaunchSession",
            launch_params("FAKE_CLAUDE_HOLD runtime non-dir turns", &inst.work),
        )
        .expect_err("LaunchSession must fail closed when <home>/turns is not a directory");
    assert!(
        err.message.contains(&format!(
            "macos provider records path {} is not a directory; could not be confirmed stopped",
            turns.display()
        )) && (err.message.contains("macos_provider_record_failed")
            || err.data.as_ref().and_then(|data| data["code"].as_str())
                == Some("login_cleanup_pending")),
        "expected non-dir <home>/turns refusal, got: {err:?}"
    );
    assert_eq!(
        count_matching_stand_ins(&inst.bin),
        0,
        "no stand-in may survive non-dir <home>/turns launch failure"
    );
    nondir_guard.disarm();
    std::fs::remove_file(&turns).expect("remove non-dir turns");

    std::fs::create_dir_all(&turns).expect("create runtime bad-mode turns");
    std::fs::set_permissions(&turns, std::fs::Permissions::from_mode(0o755))
        .expect("chmod runtime bad-mode turns");
    // #1637: arm StandInGuard before negative LaunchSession so unexpected launch success or failed assertions clean up FAKE_CLAUDE_HOLD.
    let mut badmode_guard = StandInGuard::arm(&inst.bin, provider_calls(&inst) + 1);
    let err = client
        .call(
            "LaunchSession",
            launch_params("FAKE_CLAUDE_HOLD runtime bad-mode turns", &inst.work),
        )
        .expect_err("LaunchSession must fail closed when <home>/turns has mode 0755");
    assert!(
        err.message.contains(&format!(
            "macos provider records directory {} has mode 0755, expected 0700; could not be confirmed stopped",
            turns.display()
        )) && (err.message.contains("macos_provider_record_failed")
            || err.data.as_ref().and_then(|data| data["code"].as_str())
                == Some("login_cleanup_pending")),
        "expected bad-mode <home>/turns refusal, got: {err:?}"
    );
    assert_eq!(
        std::fs::read_dir(&turns)
            .expect("read bad-mode turns")
            .count(),
        0,
        "LaunchSession must write nothing into a bad-mode <home>/turns"
    );
    assert_eq!(
        count_matching_stand_ins(&inst.bin),
        0,
        "no stand-in may survive bad-mode <home>/turns launch failure"
    );
    badmode_guard.disarm();

    drop(client);
    assert!(inst.stop().success());
    bin_guard.disarm();
}

// #1635: out-of-process check that an active invocation missing its provider record is preserved, InterruptSessionNow refuses while a live process exists, and releases once clear.
#[test]
fn missing_invocation_record_is_preserved_and_released_by_interrupt_session_now() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "missing-record");
    let mut client = one.client();
    run_unfenced(&mut client);

    let sid = launch(&mut client, "turn 1 clean", &one.work);
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    let inv1_str: String = {
        let store = Store::open(&one.home.join("seed.db")).expect("open seed.db");
        store
            .conn
            .query_row(
                "SELECT model_invocation_id FROM sessions WHERE id = ?1",
                [sid.to_string()],
                |row| row.get(0),
            )
            .expect("read turn 1 invocation")
    };
    let inv1_record_path = one
        .home
        .join("turns")
        .join(format!("{inv1_str}.macos-provider.json"));
    let inv1_record_bytes = std::fs::read(&inv1_record_path).expect("turn 1 macOS provider record");

    let turn1_events = poll(&mut client, sid, None).len();
    let mut guard2 = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "FAKE_CLAUDE_HOLD turn 2 missing record",
            }),
        )
        .expect("start turn 2");
    wait_for("turn 2 running", || {
        let pid_ready = std::fs::read_to_string(one.bin.join("pid-2.txt"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .is_some_and(|pid| pid > 1);
        (pid_ready
            && poll(&mut client, sid, None).len() >= turn1_events + 3
            && session(&mut client, sid).status == SessionStatus::Running)
            .then_some(())
    });
    let pid2 = guard2.record_pid();
    let inv2 = active_invocation_for(&mut client, sid);
    drop(client);
    one.kill_hard();

    std::fs::write(one.bin.join("release"), b"").expect("release turn 2 stand-in");
    wait_for("turn 2 stand-in exited", || {
        (!process_alive(pid2)).then_some(())
    });
    guard2.disarm();
    std::fs::remove_file(one.bin.join("release")).expect("clear release");

    let inv2_record_path = one
        .home
        .join("turns")
        .join(format!("{inv2}.macos-provider.json"));
    std::fs::remove_file(&inv2_record_path).expect("delete current invocation record");
    std::fs::write(&inv1_record_path, &inv1_record_bytes).expect("restore prior turn record");
    std::fs::set_permissions(&inv1_record_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod prior turn record");

    one.spawn();
    let mut client = one.client();
    assert_eq!(
        session(&mut client, sid).status,
        SessionStatus::Running,
        "active invocation missing its record must stay preserved even when a prior turn record exists"
    );
    assert!(health_has_preserved(&mut client, sid, inv2));
    let refused = client
        .call(
            "ContinueSession",
            json!({ "session_id": sid, "query": "blocked while missing record" }),
        )
        .expect_err("ContinueSession must be refused while preserved");
    assert_eq!(refused.data.expect("data")["code"], "session_turn_active");
    assert!(
        one.stderr().contains("could not be confirmed stopped"),
        "{}",
        one.stderr()
    );

    let cleared = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": sid, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow must release preserved missing-record session when no live process exists");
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
        "expected empty preserved sessions after InterruptSessionNow: {health}"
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
            json!({ "session_id": sid, "query": "turn 3 after release" }),
        )
        .expect("ContinueSession should succeed after InterruptSessionNow");
    wait_for_status(&mut client, sid, SessionStatus::Completed);

    // #1635: confirm InterruptSessionNow refuses while a live provider process still exists, then releases once it exits.
    let mut live_guard = StandInGuard::arm(&one.bin, provider_calls(&one) + 1);
    let live_sid = launch(
        &mut client,
        "FAKE_CLAUDE_HOLD live before interrupt",
        &one.work,
    );
    wait_for("live session running", || {
        (poll(&mut client, live_sid, None).len() >= 3
            && session(&mut client, live_sid).status == SessionStatus::Running)
            .then_some(())
    });
    let live_pid = live_guard.record_pid();
    let live_inv = active_invocation_for(&mut client, live_sid);
    drop(client);
    one.kill_hard();

    one.spawn();
    let mut client = one.client();
    assert_eq!(
        session(&mut client, live_sid).status,
        SessionStatus::Running
    );
    assert!(health_has_preserved(&mut client, live_sid, live_inv));
    let blocked = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": live_sid, "confirmation": "INTERRUPT NOW" }),
        )
        .expect_err("InterruptSessionNow must refuse while live stand-in still exists");
    assert_eq!(
        blocked.data.expect("data")["code"],
        "startup_recovery_preserved"
    );
    assert!(process_alive(live_pid));

    std::fs::write(one.bin.join("release"), b"").expect("release live stand-in");
    wait_for("live stand-in exited", || {
        (!process_alive(live_pid)).then_some(())
    });
    live_guard.disarm();

    let released = client
        .call(
            "InterruptSessionNow",
            json!({ "session_id": live_sid, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow must release preserved session once live stand-in exited");
    assert_eq!(released, json!({ "cancelled": true }));
    let live_settled = session(&mut client, live_sid);
    assert_eq!(
        live_settled.status,
        SessionStatus::Interrupted,
        "{live_settled:?}"
    );
    assert_eq!(
        live_settled.stop_reason.as_deref(),
        Some("daemon_died_turn_cut_off")
    );
    drop(client);
    assert!(one.stop().success());
}
