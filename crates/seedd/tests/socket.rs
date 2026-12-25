//! #9520: a client connected over the seed's socket does what the operator's
//! terminal does first. Every answer is read into the type the terminal's
//! client reads it into (`crates/rsi-tui-base/src/client.rs` at 2b93d4dd53;
//! the line is named at each read), never into `serde_json::Value` alone.

mod support;

use std::time::{Duration, Instant};

use rsi_common::agent_daemon_info::DaemonInfoV1;
use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::rpc::{
    ConversationBatchResponse, DaemonCapabilities, EfficiencyMetricsGroupBy,
    EfficiencyMetricsResponse, GetEfficiencyMetricsParams, HealthStatusResponse, INVALID_PARAMS,
    INVALID_REQUEST, METHOD_NOT_FOUND, RpcRequest,
};
use rsi_common::sandbox_storage::SandboxBuildCacheReclaimReportWire;
use rsi_common::target_pool::TargetPoolStatus;
use rsi_common::types::{ConversationEvent, Project, Session, SessionLabel, UsageStats};
use serde_json::{Value, json};
use support::{Client, Instance, scratch, seedd_command, text};

/// The terminal's handshake connection, in its order
/// (`perform_handshake`, bootstrap.rs:563-609).
fn handshake(
    client: &mut Client,
) -> (
    DaemonCapabilities,
    DaemonInfoV1,
    HealthStatusResponse,
    Value,
) {
    // client.rs:3682
    let capabilities: DaemonCapabilities = client.read("GetDaemonCapabilities", Value::Null);
    // client.rs:1377
    let info: DaemonInfoV1 = client.read("GetDaemonInfo", json!({}));
    // client.rs:3675
    let health: HealthStatusResponse = client.read("GetHealthStatus", Value::Null);
    // client.rs:4642 (the terminal keeps the raw value)
    let config: Value = client.read("GetDaemonConfig", json!({}));
    (capabilities, info, health, config)
}

fn efficiency_params() -> Value {
    let from = chrono::Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map_or_else(chrono::Utc::now, |start| start.and_utc());
    serde_json::to_value(GetEfficiencyMetricsParams {
        from,
        to: from + chrono::Duration::days(1),
        group_by: EfficiencyMetricsGroupBy::Day,
    })
    .expect("params")
}

/// The terminal's snapshot connection, in its order (`run_snapshot`,
/// bootstrap.rs:660-747), then the storage preview (`run_storage_status`,
/// bootstrap.rs:749-785), each on a connection of its own as the terminal
/// opens them.
fn snapshot(instance: &Instance, config_sync: &[(&str, Value)]) -> Vec<Session> {
    let mut client = instance.client();
    // client.rs:1155
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    // client.rs:3497
    let _projects: Vec<Project> = client.read("ListProjects", Value::Null);
    // client.rs:3920
    let _labels: Vec<SessionLabel> = client.read("ListLabels", Value::Null);
    // client.rs:4647: the terminal reads no body, only success.
    for (field, value) in config_sync {
        client
            .call(
                "UpdateDaemonConfig",
                json!({ "field": field, "value": value }),
            )
            .unwrap_or_else(|error| panic!("config sync of {field}: {}", error.message));
    }
    // client.rs:2597
    let _usage: UsageStats = client.read("GetUsageStats", json!({ "project_id": null }));
    // client.rs:2636
    let _model_control: ModelControlStatusReport =
        client.read("GetModelControlStatus", json!({ "recent_limit": 12 }));
    // client.rs:2617
    let _efficiency: EfficiencyMetricsResponse =
        client.read("GetEfficiencyMetrics", efficiency_params());

    // client.rs:4683, decoded as `decode_sandbox_storage_report` does.
    let storage: SandboxBuildCacheReclaimReportWire = instance.client().read(
        "GetSandboxStorageStatus",
        json!({ "include_proof_detail": true }),
    );
    let storage = storage.validate_wire().expect("a valid storage report");
    assert!(!storage.report().enabled, "no reclaim runs in this daemon");
    assert_eq!(storage.report().candidates_considered, 0);
    assert!(storage.report().filesystem_before.total_bytes > 0);
    // client.rs:4699
    let pools: TargetPoolStatus = instance.client().read("GetTargetPoolStatus", json!({}));
    assert_eq!(pools, TargetPoolStatus::default());
    sessions
}

#[test]
fn a_client_does_over_the_socket_what_the_terminal_does_first() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");

    // --- the handshake ---------------------------------------------------
    let mut client = one.client();
    let (capabilities, info, health, config) = handshake(&mut client);
    // Only what is served is advertised.
    assert!(capabilities.incremental_polling && capabilities.batch_fetch);
    assert!(capabilities.health_status && capabilities.push_notifications);
    let advertised = serde_json::to_value(&capabilities).expect("capabilities");
    for flag in [
        "satellite_session_read",
        "memory_search",
        "workflows",
        "stall_detection",
        "retry_management",
        "app_server_protocol",
        "lifecycle_hooks",
        "tool_permissions",
        "context_offload",
        "scheduler",
        "sandbox",
    ] {
        assert_eq!(
            advertised[flag], false,
            "{flag} is advertised and not served"
        );
    }
    assert_eq!(info.build_sha.len(), 40, "{}", info.build_sha);
    assert!(info.schema_version > 0);
    assert!(info.disk_free.data_dir_free_bytes.is_some());
    assert_eq!(info.supervisor_mode.as_deref(), Some("none"));
    assert_eq!(health.daemon_pid, Some(one.pid()));
    assert!(health.health_degraded.is_none());
    assert!(health.provider_claude_available, "the stand-in is on PATH");
    assert!(!health.provider_harness_available && !health.provider_local_available);
    // The fence as it really is, on the health answer, the info answer and
    // the configuration: a new home enforces.
    let raw_health = client.call("GetHealthStatus", Value::Null).expect("health");
    let raw_info = client.call("GetDaemonInfo", json!({})).expect("info");
    assert_eq!(raw_health["worker_fs_isolation"]["mode"], "enforce");
    assert_eq!(raw_info["worker_fs_isolation"]["mode"], "enforce");
    assert_eq!(config["worker_fs_isolation"], "enforce");
    assert!(
        config["worker_fs_isolation_status"]
            .as_str()
            .is_some_and(|line| line.contains("enforce")),
        "{}",
        config["worker_fs_isolation_status"]
    );

    // --- the snapshot, with the terminal's optional config sync ------------
    let sessions = snapshot(&one, &[("editing_mode", json!("vim"))]);
    assert!(sessions.is_empty(), "a new home has no session");

    // --- reading -----------------------------------------------------------
    let missing = uuid::Uuid::new_v4();
    let refused = client
        .call("GetSession", json!({ "session_id": missing }))
        .expect_err("an unknown session");
    assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
    // client.rs:3445
    let events: Vec<ConversationEvent> =
        client.read("GetConversation", json!({ "session_id": missing }));
    assert!(events.is_empty());
    // client.rs:3475
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": missing, "since_sequence": 3 }] }),
    );
    assert_eq!(batch.conversations.len(), 1);
    assert_eq!(batch.conversations[0].session_id, missing);

    // --- every other method: the typed refusal, at once ---------------------
    for method in [
        "MemoryStatus",
        "GetProjectWorkflow",
        "RotateSession",
        "NoSuchMethod",
    ] {
        let asked = Instant::now();
        let refused = client.call(method, json!({})).expect_err("not served");
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{method} was slow"
        );
        assert_eq!(
            refused.code, METHOD_NOT_FOUND,
            "{method}: {}",
            refused.message
        );
        assert_eq!(refused.message, format!("Method not found: {method}"));
    }
    // A call that claims a session's authority is refused, not served as the
    // operator's: this daemon issues no session tokens.
    let tokened: RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 9001, "method": "ListSessions", "params": null,
        "session_token": "made-up",
    }))
    .expect("request");
    let refused = client
        .exchange(&tokened)
        .error
        .expect("a tokened call is refused");
    assert_eq!(refused.code, INVALID_REQUEST, "{}", refused.message);
    assert!(refused.message.starts_with("session_token_not_supported"));
    // A line that is not a request is answered, and the connection lives on.
    let garbage: Value = {
        use std::io::{BufRead, BufReader, Write};
        let mut raw = std::os::unix::net::UnixStream::connect(&one.socket).expect("connect");
        raw.write_all(b"this is not json\n").expect("write");
        let mut line = String::new();
        BufReader::new(&raw).read_line(&mut line).expect("reply");
        serde_json::from_str(&line).expect("json reply")
    };
    assert_eq!(garbage["error"]["code"], INVALID_PARAMS);

    // --- UpdateDaemonConfig: stored, refused by family, refused by path -----
    let stored: Value = client.read("GetDaemonConfig", json!({}));
    assert_eq!(stored["editing_mode"], "vim");
    let refused = client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_scope_cpu_weight", "value": 50 }),
        )
        .expect_err("a refused family");
    assert_eq!(refused.code, INVALID_PARAMS);
    assert_eq!(
        refused.data.expect("data")["code"],
        "config_field_not_supported"
    );
    let refused = client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "no_such_field", "value": 1 }),
        )
        .expect_err("an unknown field");
    assert_eq!(refused.code, INVALID_PARAMS);
    assert!(
        refused.message.contains("Unknown config field"),
        "{}",
        refused.message
    );
    if let Some(user_home) = std::env::var_os("HOME") {
        let old = std::path::PathBuf::from(user_home)
            .join([".r", "si"].concat())
            .join("build-volume");
        let refused = client
            .call(
                "UpdateDaemonConfig",
                json!({ "field": "build_volume_dir", "value": old }),
            )
            .expect_err("a path in the old harness's property");
        assert_eq!(refused.code, INVALID_PARAMS, "{}", refused.message);
        assert!(
            refused.message.contains("old harness"),
            "{}",
            refused.message
        );
    }
    // A batch is all or nothing: one bad field refuses the good one too.
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "updates": [
                { "field": "editing_mode", "value": "standard" },
                { "field": "no_such_field", "value": 1 },
            ]}),
        )
        .expect_err("a batch with an unknown field");
    let after: Value = client.read("GetDaemonConfig", json!({}));
    assert_eq!(
        after["editing_mode"], "vim",
        "a refused batch changed a field"
    );

    // --- a clean stop -------------------------------------------------------
    let status = one.stop();
    let stderr = one.stderr();
    println!("seedd stderr:\n{stderr}");
    assert!(status.success(), "{status}: {stderr}");
    assert!(!one.socket.exists(), "the socket was left behind");
    assert!(stderr.contains("test_seam=false"), "{stderr}");
    assert!(stderr.contains("seedd stopping: SIGTERM"), "{stderr}");
    assert!(
        stderr.contains(&format!("home={} ", one.home.display())),
        "{stderr}"
    );
    // Invariant (b): the old harness's variables are dropped, none is read.
    let old_prefix = ["R", "SI_"].concat();
    assert!(
        stderr.contains(&format!(
            "old_harness_env_removed=[{old_prefix}SESSION_ID,{old_prefix}SESSION_TOKEN,{old_prefix}SOCKET]"
        )),
        "{stderr}"
    );
    let read = stderr
        .lines()
        .find(|line| line.starts_with("seedd env: "))
        .expect("env line");
    assert!(read.contains("refused=[]"), "{read}");
    assert!(!read.contains(&old_prefix), "{read}");
    // Invariant (a): the state is in the seed home, under the seed's names.
    assert!(one.home.join("seed.db").is_file());
    assert!(!one.home.join(["rsi", ".db"].concat()).exists());

    // --- the same home again: what was stored is still there ----------------
    one.spawn();
    let mut client = one.client();
    let (_, _, _, config) = handshake(&mut client);
    assert_eq!(config["editing_mode"], "vim", "a stored setting was lost");
    assert_eq!(config["worker_fs_isolation"], "enforce");
    assert!(one.stop().success());
}

#[test]
fn operator_key_is_private_and_rotation_does_not_follow_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let scratch = scratch();
    let base = scratch.path().canonicalize().unwrap();
    let mut one = Instance::start(&base, "one");
    let path = one.home.join("daemon.operator-key");
    let first = std::fs::read(&path).unwrap();
    assert_eq!(first.len(), 32);
    assert!(one.stop().success());

    let target = base.join("untouched");
    std::fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    one.spawn();
    let meta = path.symlink_metadata().unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(meta.len(), 32);
    assert!(std::fs::read(&target).unwrap() == first);
    assert!(std::fs::read(path).unwrap() != first);
}

/// One daemon per home, and a socket path this daemon will not take.
#[test]
fn a_second_daemon_on_the_same_home_and_a_symlinked_socket_are_refused() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    let second = seedd_command("/usr/bin:/bin")
        .args(["--home", one.home.to_str().expect("utf-8")])
        .output()
        .expect("spawn the second daemon");
    let stderr = text(&second.stderr);
    assert!(!second.status.success(), "{stderr}");
    assert!(stderr.contains("already serves the home"), "{stderr}");
    // The first is untouched and still answers.
    let _: DaemonCapabilities = one.client().read("GetDaemonCapabilities", Value::Null);
    assert!(one.stop().success());

    // A socket path that is a symlink is refused whatever it points at.
    let linked = base.join("linked");
    std::fs::create_dir_all(&linked).expect("home");
    std::os::unix::fs::symlink(base.join("nowhere.sock"), linked.join("daemon.sock"))
        .expect("symlink");
    let refused = seedd_command("/usr/bin:/bin")
        .args(["--home", linked.to_str().expect("utf-8")])
        .output()
        .expect("spawn");
    let stderr = text(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(stderr.contains("symbolic link"), "{stderr}");
    assert!(
        std::fs::symlink_metadata(linked.join("daemon.sock"))
            .expect("still there")
            .file_type()
            .is_symlink()
    );
}

/// Invariant (f) on the built binary: the exit status, and nothing created.
#[test]
fn the_binary_refuses_an_old_harness_home_before_it_opens_anything() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let path = "/usr/bin:/bin";
    let old_database = ["rsi", ".db"].concat();
    let old_home_name = [".r", "si"].concat();
    let refuse = |home: &std::path::Path| {
        // Without `--check`: this is the daemon asked to serve that home.
        let refused = seedd_command(path)
            .args(["--home", home.to_str().expect("utf-8")])
            .output()
            .expect("spawn seedd");
        let stderr = text(&refused.stderr);
        assert_eq!(
            refused.status.code(),
            Some(78),
            "{}: {stderr}",
            home.display()
        );
        assert!(stderr.contains("refusing to start"), "{stderr}");
    };

    // An old home under another name, recognised by what it holds.
    let moved = base.join("moved");
    std::fs::create_dir_all(&moved).expect("moved old home");
    std::fs::write(moved.join(&old_database), b"").expect("marker");
    refuse(&moved);
    refuse(&moved.join("inside"));
    refuse(&base);
    let mut left: Vec<_> = std::fs::read_dir(&moved)
        .expect("moved")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [old_database.as_str()],
        "the refused home was written to"
    );

    // The old home by its place under the user's home, whatever it holds.
    if let Some(user_home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let old = user_home.join(&old_home_name);
        refuse(&old);
        refuse(&old.join("sandboxes/x"));
        refuse(&user_home);
    }

    // A clean home is accepted, and `--check` creates nothing.
    let clean = base.join("clean");
    let accepted = seedd_command(path)
        .args(["--check", "--home", clean.to_str().expect("utf-8")])
        .output()
        .expect("spawn seedd");
    let stderr = text(&accepted.stderr);
    assert!(accepted.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!("home={} ", clean.display())),
        "{stderr}"
    );
    assert!(!clean.exists(), "`--check` created the home");
}

/// Outcome 5: the worker fence reaches the daemon binary in two helper modes
/// (through `/proc/<pid>/exe`, inside the worker's scope). A daemon binary
/// that does not serve them fails every enforced launch at its canary. Here
/// each mode is reached and refuses a malformed call by its own usage, which
/// only the kept helper prints; neither binds a home or opens anything.
#[test]
fn the_binary_serves_the_two_helper_modes_of_the_worker_fence() {
    let scratch = scratch();
    for (mode, usage) in [
        ("--worker-fence-exec", "--worker-fence-exec 200"),
        ("--scoped-env-exec", "--scoped-env-exec -- <program>"),
    ] {
        let helper = seedd_command("/usr/bin:/bin")
            .current_dir(scratch.path())
            .arg(mode)
            .output()
            .expect("spawn seedd");
        let stderr = text(&helper.stderr);
        assert_eq!(helper.status.code(), Some(2), "{mode}: {stderr}");
        assert!(stderr.contains(usage), "{mode}: {stderr}");
        assert!(
            !stderr.contains("seedd identity"),
            "{mode} bound a home: {stderr}"
        );
    }
    // With a program, the scoped-environment helper execs it with only the
    // carried variables.
    let run = seedd_command("/usr/bin:/bin")
        .env("SEED_SCOPED_ENV_GREETING", "carried")
        .args(["--scoped-env-exec", "--", "/usr/bin/env"])
        .output()
        .expect("spawn seedd");
    assert!(run.status.success(), "{}", text(&run.stderr));
    assert_eq!(text(&run.stdout), "GREETING=carried\n");
}

/// #9521, the review of #9520 (`isolate_flag_writes_before_identity_and_stubs_scope`):
/// the daemon binary carries no test flag. `--isolate` wrote a scratch root
/// before the home was checked, and `--stub-systemd-run` ran every provider
/// in the daemon's own cgroup, where the socket takes it for the operator.
/// Both are refused as unknown arguments now and nothing is created; the
/// namespace the tests need is made by the harness (`support/isolate.rs`).
#[test]
fn the_binary_has_no_flag_that_writes_a_scratch_root_or_stubs_the_worker_scope() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let root = base.join("isolate-root");
    std::fs::create_dir_all(&root).expect("scratch root");
    let clean = base.join("clean-home");
    let (root_arg, clean_arg) = (
        root.to_str().expect("utf-8"),
        clean.to_str().expect("utf-8"),
    );
    for flags in [
        vec!["--isolate", root_arg],
        vec!["--isolate", root_arg, "--stub-systemd-run"],
        vec!["--stub-systemd-run"],
    ] {
        // `--check` so that a binary which still takes the flags exits too.
        let run = seedd_command("/usr/bin:/bin")
            .args(["--check", "--home", clean_arg])
            .args(&flags)
            .output()
            .expect("spawn seedd");
        let stderr = text(&run.stderr);
        assert_eq!(run.status.code(), Some(2), "{flags:?}: {stderr}");
        assert!(stderr.contains("unknown argument"), "{flags:?}: {stderr}");
        assert!(
            !stderr.contains("seedd identity"),
            "{flags:?} bound a home: {stderr}"
        );
    }
    assert_eq!(
        std::fs::read_dir(&root).expect("scratch root").count(),
        0,
        "a refused flag wrote into the directory it named"
    );
    assert!(!clean.exists(), "a refused flag created the home");
}

/// `UpdateDaemonConfig` refuses `value` for `field` as a path of the old
/// harness.
fn refuse_old_harness_setting(client: &mut Client, field: &str, value: Value) {
    let refused = client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": field, "value": value }),
        )
        .expect_err("a path in the old harness's property");
    assert_eq!(refused.code, INVALID_PARAMS, "{field}: {}", refused.message);
    assert!(
        refused.message.contains("old harness"),
        "{field} = {value}: {}",
        refused.message
    );
}

/// #9521, the review of #9520 (`config_path_filter_bypass_url_and_json_string`),
/// first half: a setting cannot carry a path of the old harness past the
/// filter by holding `://`.
#[test]
fn a_setting_cannot_carry_an_old_harness_path_past_the_filter() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    let mut client = one.client();

    // A fixed root of the old harness (its build volume), in a path that
    // holds `://` and behind a URL scheme.
    let build_root = ["/srv/", "rsi", "-build"].concat();
    for (field, value) in [
        ("build_volume_dir", format!("{build_root}/a://b")),
        ("cold_archive_dir", format!("{build_root}/a://b")),
        ("build_volume_dir", format!("file://{build_root}/x")),
        // #9521 repair round (W5): a host in the URL, a percent-encoded
        // character, the home as a variable, a path behind `=`.
        (
            "build_volume_dir",
            format!("file://localhost{build_root}/x"),
        ),
        (
            "build_volume_dir",
            format!("file://{}/x", build_root.replace('-', "%2D")),
        ),
        (
            "cold_archive_dir",
            format!("${{HOME}}/{}/archive", [".r", "si"].concat()),
        ),
        ("build_volume_dir", format!("dir={build_root}/y")),
    ] {
        refuse_old_harness_setting(&mut client, field, json!(value));
    }

    // Nothing of it was stored, and a harmless setting still is.
    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert!(
        !config.to_string().contains("a://b"),
        "a refused path was stored"
    );
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "editing_mode", "value": "vim" }),
        )
        .expect("a setting that names no path");
    assert!(one.stop().success());
}

/// The second half: nor by being a JSON-encoded list. The directory named is
/// inside an old home under another name, recognised by what it holds (the
/// fixed roots were refused in this form too, by the fence's own rules).
#[test]
fn a_json_encoded_list_cannot_carry_an_old_harness_path_past_the_filter() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "one");
    let mut client = one.client();

    let moved = base.join("elsewhere").join("moved");
    std::fs::create_dir_all(moved.join("tools")).expect("moved old home");
    std::fs::write(moved.join(["rsi", ".db"].concat()), b"").expect("marker");
    let list = json!([{ "path": moved.join("tools"), "access": "ro" }]);
    // The form `worker_fs_isolation_extra_paths` takes beside a real array...
    refuse_old_harness_setting(
        &mut client,
        "worker_fs_isolation_extra_paths",
        json!(serde_json::to_string(&list).expect("encoded list")),
    );
    // ...and the real array.
    refuse_old_harness_setting(&mut client, "worker_fs_isolation_extra_paths", list);

    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert!(
        !config.to_string().contains(moved.to_str().expect("utf-8")),
        "a refused path was stored"
    );
    assert!(one.stop().success());
}
