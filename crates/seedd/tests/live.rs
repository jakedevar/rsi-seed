//! #9531. Drive the production daemon under its default fence. Only the
//! dedicated socket reads push lines. The other connection issues RPCs.
mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rsi_common::rpc::{BusEvent, INVALID_PARAMS, INVALID_REQUEST, RpcRequest, RpcResponse};
use rsi_common::types::{ConversationEvent, Session, SessionStatus};
use serde_json::{Value, json};
use support::{Instance, disk_scratch, repository};
use uuid::Uuid;

fn subscribe(instance: &Instance, params: Value) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(&instance.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let request = instance.operator_request("Subscribe", params);
    writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let ack: RpcResponse = serde_json::from_str(&line).unwrap();
    assert_eq!(ack.id, request.id);
    assert_eq!(ack.result, Some(json!({"ok": true})), "{line}");
    reader
}

fn next(reader: &mut BufReader<UnixStream>) -> BusEvent {
    let mut line = String::new();
    assert_ne!(reader.read_line(&mut line).expect("push in time"), 0);
    serde_json::from_str(&line).expect("a BusEvent line")
}

fn launch(instance: &Instance) -> Uuid {
    let checkout = repository(&instance.root.join("checkout"));
    let value = instance
        .client()
        .call(
            "LaunchSession",
            json!({
                "query": "live test", "working_dir": checkout, "tags": ["live"],
                "provider": "Claude", "model": "fake-model"
            }),
        )
        .expect("fenced turn");
    serde_json::from_value(value["session_id"].clone()).unwrap()
}

const PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
printf '%s\n' '{"type":"system","subtype":"init","session_id":"fake-live","model":"fake-model","claude_code_version":"0.0.0-fake"}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"before release"}]}}'
while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
if [ -e "$dir/extra" ]; then cat "$dir/extra"; fi
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"after release"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"fake-live"}'
"#;

#[test]
fn pushed_transcript_matches_two_fenced_turns_and_mid_turn_resync() {
    if support::skip_if_already_seatbelt_confined(
        "pushed_transcript_matches_two_fenced_turns_and_mid_turn_resync",
    ) {
        return;
    }
    let tmp = disk_scratch();
    let mut instance = Instance::start(tmp.path(), "live");
    instance.install_provider(PROVIDER);
    // A synthetic registry value. The stored text differs from the provider
    // input, so forwarding the event before insert cannot satisfy this test.
    let extra = json!({"type":"assistant","message":{"role":"assistant","content":[
        {"type":"text","text":"_password=synthetic.test.only"}
    ]}});
    std::fs::write(instance.bin.join("extra"), format!("{extra}\n")).unwrap();
    let mut rpc = instance.client();
    // Neither bad params nor an attributed request may switch protocol.
    let mut attributed = RpcRequest::new("Subscribe", json!({}));
    attributed.session_token = Some("rejected".into());
    assert_eq!(
        rpc.exchange(&attributed).error.unwrap().code,
        INVALID_REQUEST
    );
    assert_eq!(
        rpc.call("Subscribe", json!({"session_id": "bad"}))
            .unwrap_err()
            .code,
        INVALID_PARAMS
    );
    let mut all = subscribe(&instance, json!({}));
    let mut unrelated = subscribe(
        &instance,
        json!({
            "session_id": Uuid::new_v4(),
            "event_types": ["session_created", "session_status_changed", "conversation_event"]
        }),
    );
    let id = launch(&instance);
    let mut pushed = Vec::<ConversationEvent>::new();
    let mut statuses = Vec::new();
    let mut created = false;
    let mut completions = 0;
    let mut late = None;
    let mut snapshot = Vec::new();
    // No read RPC since launch. The first event itself releases the test.
    while completions < 2 {
        let event = next(&mut all);
        match event.event_type.as_str() {
            "session_created" => {
                let row: Session = serde_json::from_value(event.data["session"].clone()).unwrap();
                assert_eq!(row.id, id);
                created = true;
            }
            "session_status_changed" => {
                assert!(created);
                assert_eq!(event.data["session_id"], json!(id));
                let status: SessionStatus =
                    serde_json::from_value(event.data["new_status"].clone()).unwrap();
                statuses.push(status);
                if status == SessionStatus::Completed {
                    completions += 1;
                }
            }
            "conversation_event" => {
                assert!(created);
                assert_eq!(event.data["session_id"], json!(id));
                let row: ConversationEvent =
                    serde_json::from_value(event.data["event"].clone()).unwrap();
                assert!(row.id > 0);
                if row.content == "before release" && late.is_none() {
                    let reader = subscribe(
                        &instance,
                        json!({
                            "session_id":id, "event_types":["conversation_event"]
                        }),
                    );
                    rpc.call("QueueOperatorMessage", json!({
                        "session_id":id, "content":"queued on the socket", "idempotency_key":"live-1"
                    })).unwrap();
                    late = Some((reader, row.id));
                    std::fs::write(instance.bin.join("release"), b"").unwrap();
                } else if row.content == "after release" && snapshot.is_empty() {
                    // Force overlap. This row is now in the late receiver's
                    // stream and must also be durable in the snapshot.
                    snapshot = rpc.read::<Vec<ConversationEvent>>(
                        "GetConversation",
                        json!({"session_id":id}),
                    );
                    assert_eq!(snapshot[pushed.len()].id, row.id);
                }
                pushed.push(row);
            }
            "subscription_reset" => panic!("healthy stream lagged"),
            _ => {}
        }
    }
    assert!(
        statuses.ends_with(&[
            SessionStatus::Completed,
            SessionStatus::Starting,
            SessionStatus::Running,
            SessionStatus::Completed
        ]),
        "{statuses:?}"
    );
    assert_eq!(
        pushed
            .iter()
            .filter(|e| e
                .metadata
                .as_ref()
                .is_some_and(|m| m.get("operator_message_id").is_some()))
            .count(),
        1
    );
    let stored: Value = rpc.read("GetConversation", json!({"session_id":id}));
    assert_eq!(json!(pushed), stored);
    let marker = rsi_common::credential_file_guard::REGISTRY_CREDENTIAL_MARKER;
    assert!(pushed.iter().any(|e| e.content.contains(marker)));

    // The snapshot overlaps the stream. Apply the kept client's append
    // rule and also assert every post-ack row came once, in order.
    let (mut reader, through) = late.unwrap();
    assert!(snapshot.last().unwrap().id > through);
    for expected in pushed.iter().filter(|row| row.id > through) {
        let event = next(&mut reader);
        assert_eq!(event.event_type, "conversation_event");
        let row: ConversationEvent = serde_json::from_value(event.data["event"].clone()).unwrap();
        assert_eq!(row.id, expected.id);
        if row.sequence > snapshot.last().unwrap().sequence {
            snapshot.push(row);
        }
    }
    assert_eq!(json!(snapshot), stored);
    // Clean shutdown interrupts idle subscribers. A session filter must
    // exclude both top-level session_id and nested session.id payloads.
    assert!(instance.stop().success());
    assert!(unrelated.fill_buf().unwrap().is_empty());
}

#[test]
fn a_nonreading_subscriber_lags_without_holding_up_a_turn() {
    if support::skip_if_already_seatbelt_confined(
        "a_nonreading_subscriber_lags_without_holding_up_a_turn",
    ) {
        return;
    }
    let tmp = disk_scratch();
    let mut instance = Instance::start_with_env(
        tmp.path(),
        "slow",
        vec![("SEED_EVENT_BUFFER".into(), "32".into())],
    );
    instance.install_provider(PROVIDER);
    let line = json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"x".repeat(32768)}]}});
    std::fs::write(instance.bin.join("extra"), format!("{line}\n").repeat(96)).unwrap();
    std::fs::write(instance.bin.join("release"), b"").unwrap();
    let mut slow = subscribe(&instance, json!({}));
    let mut fast = subscribe(&instance, json!({"event_types":["session_status_changed"]}));
    drop(subscribe(&instance, json!({})));
    let id = launch(&instance);
    loop {
        let event = next(&mut fast);
        assert_eq!(event.event_type, "session_status_changed");
        assert_eq!(event.data["session_id"], json!(id));
        if event.data["new_status"] == "Completed" {
            break;
        }
    }
    // First read on the stalled socket since its ack, after the turn ended.
    loop {
        let event = next(&mut slow);
        if event.event_type == "subscription_reset" {
            assert!(event.data["missed"].as_u64().unwrap() > 0);
            assert!(
                slow.fill_buf().unwrap().is_empty(),
                "no stale suffix after reset"
            );
            break;
        }
    }
    let events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({"session_id":id}));
    assert_eq!(
        events.iter().filter(|e| e.content.len() == 32768).count(),
        96
    );
    assert!(instance.stop().success());
}

#[test]
fn children_are_direct_and_null_selects_roots() {
    // LaunchSession does not take parent_id here. Seed a stopped, private
    // test database to exercise the actual hierarchy, then read via RPC.
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "children");
    assert!(instance.stop().success());
    let [root, other, child, grandchild] = [(); 4].map(|()| Uuid::new_v4());
    {
        let db = rusqlite::Connection::open(instance.home.join("seed.db")).unwrap();
        // The production schema validates UUIDs through store functions.
        rsid_store::store::Store::register_sql_functions(&db).unwrap();
        for (n, (id, parent)) in [
            (other, None),
            (root, None),
            (child, Some(root)),
            (grandchild, Some(child)),
        ]
        .into_iter()
        .enumerate()
        {
            db.execute(
                "INSERT INTO sessions (id, query, working_dir, status, created_at, updated_at, parent_id)
                 VALUES (?1, 'hierarchy', '/tmp', 'Completed', ?2, ?2, ?3)",
                rusqlite::params![
                    id.to_string(),
                    format!("2020-01-01T00:00:0{n}Z"),
                    parent.map(|id| id.to_string())
                ],
            )
            .unwrap();
        }
    }
    instance.spawn();
    let mut rpc = instance.client();
    let mut ids = |parent: Option<Uuid>| {
        let rows: Vec<Session> = rpc.read("ListSessionChildren", json!({"parent_id":parent}));
        rows.into_iter().map(|s| s.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(None), [other, root]);
    assert_eq!(ids(Some(root)), [child]);
    assert_eq!(ids(Some(child)), [grandchild]);
    assert!(ids(Some(other)).is_empty());
    assert!(ids(Some(Uuid::new_v4())).is_empty());
    assert_eq!(
        rpc.call("ListSessionChildren", json!({"parent_id":"bad"}))
            .unwrap_err()
            .code,
        INVALID_PARAMS
    );
    assert!(instance.stop().success());
}

#[test]
fn unknown_live_method_with_valid_subscribe_params_keeps_the_rpc_socket() {
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "unknown-live");
    let mut rpc = instance.client();
    let error = rpc
        .call("SubscribeSession", json!({"event_types": []}))
        .unwrap_err();
    assert_eq!(error.code, rsi_common::rpc::METHOD_NOT_FOUND);
    assert_eq!(
        rpc.call("ListSessionChildren", Value::Null).unwrap(),
        json!([])
    );
    assert!(instance.stop().success());
}

#[test]
fn served_methods_covers_both_dispatch_matches_and_every_listing_answers() {
    use rsi_common::rpc::{DaemonCapabilities, METHOD_NOT_FOUND};

    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "methods");
    let mut rpc = instance.client();
    let raw = rpc.call("GetDaemonCapabilities", Value::Null).unwrap();
    let typed: DaemonCapabilities = serde_json::from_value(raw.clone()).unwrap();
    let names = typed.served_methods.expect("this daemon knows its methods");
    assert_eq!(raw["served_methods"], json!(names));
    assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
    let required = [
        "GetDaemonCapabilities",
        "GetDaemonInfo",
        "GetHealthStatus",
        "GetDaemonConfig",
        "UpdateDaemonConfig",
        "GetUsageStats",
        "GetModelControlStatus",
        "UpdateModelControlPolicy",
        "DiscoverModels",
        "GetModelSegments",
        "GetEfficiencyMetrics",
        "GetSandboxStorageStatus",
        "GetTargetPoolStatus",
        "ListSessions",
        "ListLabels",
        "ListProjects",
        "GetSession",
        "GetConversation",
        "GetConversationsSince",
        "QueueOperatorMessage",
        "ListOperatorMessages",
        "EditOperatorMessage",
        "WithdrawOperatorMessage",
        "LaunchSession",
        "ContinueSession",
        "AnswerQuestion",
        "InterruptSession",
        "InterruptSessionNow",
        "Subscribe",
        "ListSessionChildren",
        "CreateProject",
        "UpdateProject",
        "DeleteProject",
        "UpdateSessionProject",
        "ResolveSessionIdPrefix",
        "ListIssuesPage",
        "GetIssueBoard",
        "GetIssueInProject",
        "ListIssueDependencies",
        "ListIssueEventsV2",
        "ListIssueHandoffs",
        "CreateIssueV2",
        "UpdateIssue",
        "UpdateIssueStatusV2",
        "MoveIssue",
        "ArchiveIssue",
        "RestoreIssue",
        "AddIssueDependency",
        "RemoveIssueDependency",
        "OperatorTodoList",
        "OperatorTodoClose",
        "OperatorTodoReopen",
        "OperatorTodoNote",
        // #9598: Seed D2 memory RPCs routed through `server.rs` -> `crate::memory::METHODS`.
        "SeedMemoryNote",
        "SeedMemoryRecall",
        "SeedMemoryList",
        "SeedMemoryShow",
        "SeedMemoryCorrect",
        "SeedMemoryDelete",
        "GetHarnessKeys",
        "SetHarnessKey",
        "ClearHarnessKey",
        "GoalTreeGet",
        "GoalTreeRun",
        "GoalTreeAnswer",
        "UpdateSessionTitle",
        "TogglePin",
        "ListArchivedSessions",
        "ListDeletedSessions",
    ];
    assert_eq!(
        names.len(),
        required.len(),
        "unexpected RPC inventory: {names:?}"
    );
    for required in required {
        assert!(
            names.iter().any(|name| name == required),
            "missing {required}"
        );
    }
    // Null omits all required write/launch parameters. Invalid params still
    // prove that the server dispatched the name.
    for name in &names {
        if let Err(error) = rpc.call(name, Value::Null) {
            assert_ne!(error.code, METHOD_NOT_FOUND, "advertised {name}");
        }
    }
    for missing in ["subscribe", "GetdaemonCapabilities", "NoSuchMethod"] {
        assert!(!names.iter().any(|name| name == missing));
        assert_eq!(
            rpc.call(missing, Value::Null).unwrap_err().code,
            METHOD_NOT_FOUND
        );
    }
    assert!(instance.stop().success());
}

#[test]
fn subscriber_limit_preserves_rpc_and_releases_on_eof() {
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "subscribers");
    let mut streams: Vec<_> = (0..16).map(|_| subscribe(&instance, json!({}))).collect();
    let mut rpc = instance.client();
    let error = rpc.call("Subscribe", json!({})).unwrap_err();
    assert_eq!(error.code, rsi_common::rpc::INTERNAL_ERROR);
    assert_eq!(
        error.data.unwrap(),
        json!({"code":"subscriber_limit","retryable":true})
    );
    assert!(rpc.call("GetDaemonCapabilities", Value::Null).is_ok());

    // The server drops the subscription before closing its half. Observing
    // EOF avoids guessing when a disconnected subscriber releases its slot.
    let mut departing = streams.pop().unwrap();
    departing
        .get_ref()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    assert!(departing.fill_buf().unwrap().is_empty());
    assert_eq!(
        rpc.call("Subscribe", json!({})).unwrap(),
        json!({"ok":true})
    );
    assert!(instance.stop().success());
}

#[test]
fn connection_limit_reaps_finished_tasks_before_admitting_queued_clients() {
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "connections");
    // A reply confirms that each connection has been accepted.
    let mut clients: Vec<_> = (0..64)
        .map(|_| {
            let mut rpc = instance.client();
            rpc.call("GetDaemonCapabilities", Value::Null).unwrap();
            rpc
        })
        .collect();

    let mut waiting = UnixStream::connect(&instance.socket).unwrap();
    let request = RpcRequest::new("GetDaemonCapabilities", Value::Null);
    writeln!(waiting, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    waiting
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    let mut reader = BufReader::new(waiting);
    let error = reader.fill_buf().unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));
    assert!(
        clients[0]
            .call("GetDaemonCapabilities", Value::Null)
            .is_ok()
    );

    // The queued request can proceed only after a slot is reaped. Keep all
    // other slots occupied and reuse the last one across reconnects.
    drop(clients.pop().unwrap());
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let reply: RpcResponse = serde_json::from_str(&line).unwrap();
    assert_eq!(reply.id, request.id);
    assert!(reply.result.is_some());
    drop(reader);
    for _ in 0..8 {
        instance
            .client()
            .call("GetDaemonCapabilities", Value::Null)
            .unwrap();
    }
    assert!(instance.stop().success());
}

fn with_peer_cgroup(root: &std::path::Path) -> (Instance, std::path::PathBuf) {
    std::fs::create_dir(root.join("peers")).unwrap();
    let view = root.join("peers/peer-cgroup");
    std::fs::write(&view, "0::/").unwrap();
    (Instance::start(root, "peers"), view)
}

// #1623: Linux-only /proc/<pid>/cgroup bind-mount peer fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn old_harness_worker_shares_the_restricted_pool_only() {
    use rsi_common::identity::old_harness::{
        DAEMON_UNIT, SLICE_STEM, SLICE_WORKERS, WORKER_UNIT_PREFIX,
    };

    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path());
    // Each reply pins a real socket's admission before we change the peer view.
    let foreign = format!("0::/{SLICE_WORKERS}/{WORKER_UNIT_PREFIX}foreign.scope\n");
    std::fs::write(&view, foreign).unwrap();
    let mut worker = support::Client::keyless(&instance.socket);
    worker.call("GetDaemonCapabilities", Value::Null).unwrap();
    let refusal = worker.call("GetDaemonInfo", Value::Null).unwrap_err();
    assert!(
        refusal
            .message
            .starts_with("worker_scope_operator_rpc_denied")
    );

    // #9621: Verify old-harness DAEMON_UNIT is also admitted into the restricted pool only.
    let old_daemon = format!("0::/{SLICE_STEM}.slice/{DAEMON_UNIT}\n");
    std::fs::write(&view, old_daemon).unwrap();
    let mut old_daemon_peer = support::Client::keyless(&instance.socket);
    old_daemon_peer
        .call("GetDaemonCapabilities", Value::Null)
        .unwrap();
    let daemon_refusal = old_daemon_peer
        .call("GetDaemonInfo", Value::Null)
        .unwrap_err();
    assert!(
        daemon_refusal
            .message
            .starts_with("worker_scope_operator_rpc_denied")
    );

    // #9621: Exactly six more seed workers fit (1 old worker + 1 old daemon + 6 seed workers = 8).
    std::fs::write(&view, "0::/seed-workers.slice/worker.scope").unwrap();
    let mut held = Vec::new();
    for _ in 0..6 {
        let mut peer = support::Client::keyless(&instance.socket);
        peer.call("GetDaemonCapabilities", Value::Null).unwrap();
        held.push(peer);
    }
    let ninth = UnixStream::connect(&instance.socket).unwrap();
    ninth
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(BufReader::new(ninth).fill_buf().unwrap().is_empty());

    std::fs::write(&view, "0::/").unwrap();
    for _ in 0..64 {
        let mut operator = instance.client();
        operator.call("GetDaemonInfo", Value::Null).unwrap();
        held.push(operator);
    }
    worker.call("GetDaemonCapabilities", Value::Null).unwrap();
    old_daemon_peer
        .call("GetDaemonCapabilities", Value::Null)
        .unwrap();
    assert!(instance.stop().success());
}

// #1623: Linux-only /proc/<pid>/cgroup bind-mount peer fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn full_restricted_pool_preserves_operator_health_and_interrupt() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path());
    instance.install_provider(PROVIDER);
    let id = launch(&instance);

    // A reply pins the classification before changing the private cgroup view.
    std::fs::write(&view, "0::/seed-workers.slice/worker.scope").unwrap();
    let mut idle = Vec::new();
    for i in 0..8 {
        if i == 4 {
            std::fs::write(&view, "0::/seed-build.slice/seed-job-test.service").unwrap();
        }
        let mut client = support::Client::keyless(&instance.socket);
        client.call("GetDaemonCapabilities", Value::Null).unwrap();
        assert!(client.call("GetDaemonInfo", Value::Null).is_err());
        idle.push(client);
    }
    let excess = UnixStream::connect(&instance.socket).unwrap();
    excess
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(BufReader::new(excess).fill_buf().unwrap().is_empty());

    // Prove that no restricted connection took even one operator slot.
    std::fs::write(&view, "0::/").unwrap();
    let mut operators = Vec::new();
    for _ in 0..63 {
        let mut client = instance.client();
        client.call("GetDaemonCapabilities", Value::Null).unwrap();
        operators.push(client);
    }
    let start = std::time::Instant::now();
    let mut rpc = instance.client();
    let _: rsi_common::rpc::HealthStatusResponse = rpc.read("GetHealthStatus", Value::Null);
    let params = json!({"session_id": id, "confirmation": "INTERRUPT NOW"});
    assert_eq!(
        rpc.call("InterruptSessionNow", params).unwrap(),
        json!({"cancelled": true})
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(instance.stop().success());
}

// The response echoes the id. Exercise large writes without a large database.
fn large_exchange(instance: &Instance, size: usize) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(&instance.socket).unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    let mut line = br#"{"jsonrpc":"2.0","method":"GetDaemonCapabilities","id":""#.to_vec();
    line.resize(size - 3, b'x');
    line.extend_from_slice(b"\"}\n");
    stream.write_all(&line).unwrap();
    BufReader::new(stream)
}

#[test]
fn maximum_frame_and_larger_reply_fit_the_socket_deadlines() {
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "large");
    let size = 32 * 1024 * 1024;
    let mut reader = large_exchange(&instance, size);
    let mut reply = String::new();
    assert!(reader.read_line(&mut reply).unwrap() > size);
    assert!(
        serde_json::from_str::<RpcResponse>(&reply)
            .unwrap()
            .result
            .is_some()
    );
    assert!(instance.stop().success());
}

#[test]
fn trickling_frame_and_blocked_reply_expire_and_do_not_delay_stop() {
    let tmp = support::scratch();
    let mut instance = Instance::start(tmp.path(), "stuck");
    let mut stalled = large_exchange(&instance, 2 * 1024 * 1024);
    assert!(!stalled.fill_buf().unwrap().is_empty()); // write has begun
    let mut partial = UnixStream::connect(&instance.socket).unwrap();
    partial
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    partial.write_all(b"{").unwrap();
    std::thread::sleep(Duration::from_secs(6));
    partial.write_all(b" ").unwrap(); // must not restart the 10 s clock
    std::thread::sleep(Duration::from_secs(6));
    assert!(BufReader::new(partial).fill_buf().unwrap().is_empty());
    let mut prefix = Vec::new();
    stalled.read_until(b'\n', &mut prefix).unwrap();
    assert!(
        !prefix.ends_with(b"\n"),
        "stalled write finished after deadline"
    );

    let mut blocked = large_exchange(&instance, 2 * 1024 * 1024);
    assert!(!blocked.fill_buf().unwrap().is_empty());
    let start = std::time::Instant::now();
    assert!(instance.stop().success());
    assert!(start.elapsed() < Duration::from_secs(5));
}

// #1623: Linux-only /proc/<pid>/cgroup bind-mount peer fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn blanks_and_refusals_cannot_renew_a_restricted_connection() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path());
    instance.install_provider(support::FENCED_CLAUDE);
    let mut rpc = instance.client();
    rpc.call("GetDaemonInfo", Value::Null).unwrap();
    let mut events = subscribe(&instance, json!({"event_types": ["session_created"]}));

    std::fs::write(&view, "0::/seed-workers.slice/worker.scope").unwrap();
    let mut peer = BufReader::new(UnixStream::connect(&instance.socket).unwrap());
    peer.get_ref()
        .set_read_timeout(Some(Duration::from_secs(19)))
        .unwrap();
    let denied = serde_json::to_string(&RpcRequest::new("GetDaemonInfo", Value::Null)).unwrap();
    let mut refuse = || {
        writeln!(peer.get_mut(), "\n{denied}").unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        let response: RpcResponse = serde_json::from_str(&line).unwrap();
        assert!(response.error.is_some());
    };
    refuse();
    std::thread::sleep(Duration::from_secs(15));
    refuse();
    assert!(
        peer.fill_buf().unwrap().is_empty(),
        "renewed for another 30 s"
    );

    // Neither an ordinary operator connection nor a quiet stream expires.
    std::fs::write(&view, "0::/").unwrap();
    rpc.call("GetDaemonInfo", Value::Null).unwrap();
    let id = launch(&instance);
    assert_eq!(next(&mut events).data["session"]["id"], json!(id));
    assert!(instance.stop().success());
}

#[cfg(target_os = "linux")]
const PRESERVED: &str = "startup_recovery_preserved_sessions";

// #1623: Linux-only /proc/<pid>/cgroup bind-mount peer fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn keyless_peer_gets_two_reads() {
    let tmp = disk_scratch();
    let (instance, view) = with_peer_cgroup(tmp.path());
    let methods = instance
        .client()
        .read::<rsi_common::rpc::DaemonCapabilities>("GetDaemonCapabilities", Value::Null)
        .served_methods
        .unwrap();
    for required in [
        "Subscribe",
        "LaunchSession",
        "InterruptSessionNow",
        "ListProjects",
        "GetHealthStatus",
        "GetDaemonCapabilities",
    ] {
        assert!(methods.iter().any(|m| m == required), "{required}");
    }
    for (group, scope) in [
        ("0::/", rsid_leaf::rpc_peer_scope::PeerScope::Unrestricted),
        (
            "0::/seed-workers.slice/seed-worker-x.scope",
            rsid_leaf::rpc_peer_scope::PeerScope::Worker,
        ),
        (
            "0::/seed-build.slice/seed-job-test.service",
            rsid_leaf::rpc_peer_scope::PeerScope::Job,
        ),
    ] {
        std::fs::write(&view, group).unwrap();
        let mut client = support::Client::keyless(&instance.socket);
        for token in [None, Some("not-issued")] {
            for method in &methods {
                let mut request = RpcRequest::new(method.as_str(), Value::Null);
                request.session_token = token.map(Into::into);
                let answer = client.exchange(&request);
                // #9635: Only TOKENLESS GetHealthStatus/GetDaemonCapabilities are Access::Public;
                // #9635: tokened requests are checked against peer scope + TokenRegistry.
                if token.is_none()
                    && matches!(method.as_str(), "GetHealthStatus" | "GetDaemonCapabilities")
                {
                    assert!(
                        answer.error.is_none(),
                        "{group} {method}: {:?}",
                        answer.error
                    );
                    assert!(answer.result.unwrap().get(PRESERVED).is_none());
                } else {
                    let error = answer
                        .error
                        .unwrap_or_else(|| panic!("{group} served {method}"));
                    let expected = if token.is_some() {
                        match scope {
                            rsid_leaf::rpc_peer_scope::PeerScope::Unrestricted => {
                                "tokened_unrestricted_refused".to_owned()
                            }
                            rsid_leaf::rpc_peer_scope::PeerScope::Worker => {
                                "agent_verb_unknown_session_token".to_owned()
                            }
                            rsid_leaf::rpc_peer_scope::PeerScope::Job => {
                                "session_token_from_job_scope".to_owned()
                            }
                        }
                    } else if scope != rsid_leaf::rpc_peer_scope::PeerScope::Unrestricted {
                        rsid_leaf::rpc_peer_scope::PeerScope::refusal(&request)
                            .error
                            .unwrap()
                            .data
                            .unwrap()["code"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    } else {
                        "operator_key_required".to_owned()
                    };
                    assert_eq!(error.data.unwrap()["code"], expected, "{group} {method}");
                }
            }
        }
        let answer = client.exchange(&instance.operator_request("GetHealthStatus", Value::Null));
        if scope == rsid_leaf::rpc_peer_scope::PeerScope::Unrestricted {
            assert!(answer.result.unwrap()[PRESERVED].is_array());
        } else {
            assert_eq!(
                answer.error.unwrap().message,
                "operator_key_from_agent_scope"
            );
        }
    }
}

// #1623: Linux-only /proc/<pid>/cgroup bind-mount peer fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn old_harness_unit_with_key_refused() {
    use rsi_common::identity::old_harness as old;
    let tmp = disk_scratch();
    let (instance, view) = with_peer_cgroup(tmp.path());
    for group in [
        format!(
            "0::/{}/{}foreign.scope",
            old::SLICE_WORKERS,
            old::WORKER_UNIT_PREFIX
        ),
        format!(
            "0::/{}/{}other.service",
            old::SLICE_BUILD,
            old::JOB_UNIT_PREFIX
        ),
        // #9621: Old-harness DAEMON_UNIT carrying operator key is refused as agent scope.
        format!("0::/{}.slice/{}", old::SLICE_STEM, old::DAEMON_UNIT),
    ] {
        std::fs::write(&view, group).unwrap();
        let mut client = instance.client();
        for method in ["GetHealthStatus", "Subscribe", "LaunchSession"] {
            let error = client.call(method, Value::Null).unwrap_err();
            assert_eq!(error.data.unwrap()["code"], "operator_key_from_agent_scope");
        }
    }
}

// #1623: Linux-only /proc cgroup bind-mount fixture; macOS peer scope uses launchd coalitions.
#[cfg(target_os = "linux")]
#[test]
fn same_unit_seam_needs_key() {
    use rsi_common::identity::old_harness as old;
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path());
    assert!(instance.stop().success());
    let own = format!(
        "0::/{}/{}same.service\n",
        old::SLICE_BUILD,
        old::JOB_UNIT_PREFIX
    );
    std::fs::write(&view, &own).unwrap();
    instance.spawn_with_cgroup(Some(&own));
    let mut client = instance.client();
    client.call("GetDaemonInfo", Value::Null).unwrap();
    // Reuse the very same socket. A previous frame grants nothing.
    let mut request = RpcRequest::new("GetDaemonInfo", Value::Null);
    assert_eq!(
        client.exchange(&request).error.unwrap().message,
        "operator_key_required"
    );
    request.method = "GetHealthStatus".into();
    assert!(
        client
            .exchange(&request)
            .result
            .unwrap()
            .get(PRESERVED)
            .is_none()
    );
}

#[test]
fn old_key_refused_after_restart() {
    let tmp = disk_scratch();
    let mut instance = Instance::start(tmp.path(), "rotate");
    let stale = instance.operator_request("GetDaemonInfo", Value::Null);
    assert!(instance.client().exchange(&stale).result.is_some());
    assert!(instance.stop().success());
    instance.spawn();
    let mut client = instance.client();
    assert_eq!(
        client.exchange(&stale).error.unwrap().message,
        "operator_key_invalid"
    );
    client.call("GetDaemonInfo", Value::Null).unwrap();
}

#[test]
fn key_and_token_refused() {
    let tmp = disk_scratch();
    let (instance, view) = with_peer_cgroup(tmp.path());
    for group in ["0::/", "0::/seed-workers.slice/seed-worker-x.scope"] {
        std::fs::write(&view, group).unwrap();
        let mut client = instance.client();
        for method in ["GetHealthStatus", "Subscribe", "ContinueSession"] {
            let mut request = instance.operator_request(method, Value::Null);
            request.session_token = Some("session".into());
            assert_eq!(
                client.exchange(&request).error.unwrap().message,
                "credential_conflict"
            );
        }
    }
}

// #9621: Linux live socket test proving restricted peers hit too_large + EOF above MAX_RESTRICTED_RPC_FRAME while operators succeed.
#[cfg(target_os = "linux")]
#[test]
fn restricted_peer_frame_cap_refuses_too_large_while_operator_succeeds() {
    use rsid_leaf::rpc_peer_scope::MAX_RESTRICTED_RPC_FRAME;

    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path());

    // #9621: Restricted peer at exact cap succeeds; one byte over cap receives too_large and EOF.
    std::fs::write(&view, "0::/seed-workers.slice/worker.scope").unwrap();
    let mut at_cap_reader = large_exchange(&instance, MAX_RESTRICTED_RPC_FRAME);
    let mut ok_reply = String::new();
    assert!(at_cap_reader.read_line(&mut ok_reply).unwrap() > MAX_RESTRICTED_RPC_FRAME);
    assert!(
        serde_json::from_str::<RpcResponse>(&ok_reply)
            .unwrap()
            .result
            .is_some()
    );
    drop(at_cap_reader);

    let mut over_cap_reader = large_exchange(&instance, MAX_RESTRICTED_RPC_FRAME + 1);
    let mut err_reply = String::new();
    assert!(over_cap_reader.read_line(&mut err_reply).unwrap() > 0);
    let response: RpcResponse = serde_json::from_str(&err_reply).unwrap();
    let error = response.error.expect("too_large error response");
    assert_eq!(error.code, INVALID_PARAMS);
    assert_eq!(error.message, "too_large");
    assert_eq!(error.data.unwrap()["code"], "too_large");
    assert!(
        over_cap_reader.fill_buf().unwrap().is_empty(),
        "expected EOF after too_large refusal"
    );

    // #9621: Unrestricted operator client still succeeds above MAX_RESTRICTED_RPC_FRAME.
    std::fs::write(&view, "0::/").unwrap();
    let mut op_stream = UnixStream::connect(&instance.socket).unwrap();
    op_stream
        .set_write_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    op_stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    let mut op_req = instance.operator_request("GetDaemonInfo", Value::Null);
    op_req.id = Some(json!("x".repeat(MAX_RESTRICTED_RPC_FRAME + 1024)));
    let op_wire = format!("{}\n", serde_json::to_string(&op_req).unwrap());
    assert!(op_wire.len() > MAX_RESTRICTED_RPC_FRAME);
    op_stream.write_all(op_wire.as_bytes()).unwrap();
    let mut op_reader = BufReader::new(op_stream);
    let mut op_reply = String::new();
    assert!(op_reader.read_line(&mut op_reply).unwrap() > MAX_RESTRICTED_RPC_FRAME);
    let op_response: RpcResponse = serde_json::from_str(&op_reply).unwrap();
    assert!(
        op_response.result.is_some(),
        "operator frame above restricted cap failed: {op_reply}"
    );

    assert!(instance.stop().success());
}

#[cfg(target_os = "linux")]
#[test]
fn the_live_stand_in_ends_with_its_directory_9732() {
    support::assert_hold_ends_with_its_directory("claude", PROVIDER, &["hold"], &[]);
}
