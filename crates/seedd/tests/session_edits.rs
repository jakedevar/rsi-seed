//! #9549: drive the built daemon over its socket. Only fixture insertion
//! opens the scratch database, while the daemon is stopped.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rsi_common::identity::DB_FILENAME;
use rsi_common::rpc::{INVALID_PARAMS, METHOD_NOT_FOUND, RpcResponse};
use rsi_common::types::{Project, Session, SessionProvider, SessionStatus};
use rsid_store::store::Store;
use serde_json::{Value, json};
use support::{Client, FENCED_CLAUDE, Instance, disk_scratch, repository, scratch};
use uuid::Uuid;

fn client(daemon: &Instance) -> Client {
    let mut rpc = daemon.client();
    let health: Value = rpc.read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    rpc
}

fn get(rpc: &mut Client, id: Uuid) -> Session {
    rpc.read("GetSession", json!({ "session_id": id }))
}

fn rename_and_pin(rpc: &mut Client, id: Uuid, title: &str) -> DateTime<Utc> {
    let reply: Value = rpc.read(
        "UpdateSessionTitle",
        json!({ "session_id": id, "title": title }),
    );
    assert_eq!(reply, json!({ "ok": true }));
    // No polling or intervening request to flush an asynchronous rename.
    assert_eq!(get(rpc, id).title.as_deref(), Some(title));
    let reply: Value = rpc.read("TogglePin", json!({ "session_id": id }));
    let stamp = reply["pinned_at"].as_str().expect("pin timestamp");
    assert_eq!(reply, json!({ "pinned_at": stamp }));
    let pin = stamp.parse::<DateTime<Utc>>().expect("RFC 3339 pin");
    assert_edits(&get(rpc, id), title, pin);
    pin
}

fn assert_edits(row: &Session, title: &str, pin: DateTime<Utc>) {
    assert_eq!(row.title.as_deref(), Some(title));
    assert_eq!(row.pinned_at, Some(pin));
}

fn unpin(rpc: &mut Client, id: Uuid) {
    let reply: Value = rpc.read("TogglePin", json!({ "session_id": id }));
    assert_eq!(reply, json!({ "pinned_at": null }));
    assert_eq!(get(rpc, id).pinned_at, None);
}

fn insert(store: &Store, daemon: &Instance, project: Uuid, status: SessionStatus) -> Uuid {
    insert_at(store, daemon, project, status, Utc::now())
}

// #9615: allow inserting fixture rows at an explicit timestamp for history cutoff coverage.
fn insert_at(
    store: &Store,
    daemon: &Instance,
    project: Uuid,
    status: SessionStatus,
    at: DateTime<Utc>,
) -> Uuid {
    let row: Session = serde_json::from_value(json!({
        "id": Uuid::new_v4(), "status": status, "project_id": project,
        "query": "fixture", "working_dir": daemon.work, "title": "original",
        "created_at": at, "updated_at": at
    }))
    .unwrap();
    store.insert_session(&row).expect("insert scratch session");
    row.id
}

fn project(rpc: &mut Client, name: &str) -> Uuid {
    rpc.read::<Project>("CreateProject", json!({ "name": name }))
        .id
}

#[test]
fn idle_edits_survive_restart() {
    let tmp = scratch();
    let mut daemon = Instance::start(tmp.path(), "idle");
    let project = project(&mut client(&daemon), "idle");
    assert!(daemon.stop().success());
    let id = {
        let store = Store::open(&daemon.home.join(DB_FILENAME)).unwrap();
        insert(&store, &daemon, project, SessionStatus::Completed)
    };
    daemon.spawn();
    let mut rpc = client(&daemon);
    // The old generated-title word and byte limits do not apply to a rename.
    let title = "  an operator can choose a longer title — ".repeat(4);
    let pin = rename_and_pin(&mut rpc, id, &title);
    let check = |rpc: &mut Client| {
        assert_edits(&get(rpc, id), &title, pin);
        let rows: Vec<Session> = rpc.read("ListSessions", Value::Null);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].status, SessionStatus::Completed);
        assert_edits(&rows[0], &title, pin);
    };
    check(&mut rpc);
    let error = rpc
        .call(
            "UpdateSessionTitle",
            json!({ "session_id": id, "title": "bad\0title" }),
        )
        .unwrap_err();
    assert_eq!(error.code, INVALID_PARAMS);
    assert!(error.message.contains("NUL"));
    check(&mut rpc);
    drop(rpc);
    assert!(daemon.stop().success());
    daemon.spawn();
    let mut rpc = client(&daemon);
    check(&mut rpc);
    unpin(&mut rpc, id);
    assert_eq!(get(&mut rpc, id).title.as_deref(), Some(title.as_str()));
    assert!(daemon.stop().success());
}

fn wait_for(rpc: &mut Client, id: Uuid, ready: impl Fn(&Session) -> bool) -> Session {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let row = get(rpc, id);
        if ready(&row) {
            return row;
        }
        assert!(
            row.status != SessionStatus::Failed && Instant::now() < deadline,
            "{row:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn live_edits_survive_settlement_and_restart() {
    if support::skip_if_already_seatbelt_confined("live_edits_survive_settlement_and_restart") {
        return;
    }
    let tmp = disk_scratch();
    let mut daemon = Instance::start(tmp.path(), "live");
    // #9615: emit explicit assistant and result usage counters so settlement writes non-null token fields.
    let provider = FENCED_CLAUDE
        .replace(
            "case \"$prompt\" in *FAKE_CLAUDE_HOLD*)",
            "printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"id\":\"msg-live-1\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"usage recorded\"}],\"usage\":{\"input_tokens\":120,\"cache_creation_input_tokens\":10,\"cache_read_input_tokens\":30,\"output_tokens\":45}}}'\ncase \"$prompt\" in *FAKE_CLAUDE_HOLD*)",
        )
        .replace(
            "\"total_cost_usd\":0.01,\"result\":\"done\"",
            "\"total_cost_usd\":0.01,\"result\":\"done\",\"usage\":{\"input_tokens\":120,\"cache_creation_input_tokens\":10,\"cache_read_input_tokens\":30,\"output_tokens\":45}",
        );
    assert!(provider.contains("\"id\":\"msg-live-1\""));
    assert!(provider.contains("\"result\":\"done\",\"usage\":"));
    daemon.install_provider(&provider);
    let dir = repository(&daemon.root.join("checkout"));
    let mut rpc = client(&daemon);
    let live_project = project(&mut rpc, "live-target");
    let post_project = project(&mut rpc, "post-target");
    let launched: Value = rpc.read(
        "LaunchSession",
        json!({
            "query": "live edit FAKE_CLAUDE_HOLD", "working_dir": dir,
            "provider": SessionProvider::Claude, "model": "fake-model", "tags": ["seed-test"]
        }),
    );
    let id = serde_json::from_value(launched["session_id"].clone()).unwrap();
    let running_before = wait_for(&mut rpc, id, |row| {
        row.status == SessionStatus::Running
            && row
                .sandbox_root
                .as_ref()
                .is_some_and(|root| root.join("stand-in-wrote-this.txt").is_file())
    });
    let health: Value = rpc.read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation_sessions"]["fenced"], 1);
    let title = "Renamed while running";
    let pin = rename_and_pin(&mut rpc, id, title);
    // #9615: exercise live UpdateSessionProject alongside title and pin edits while running.
    let project_reply: Value = rpc.read(
        "UpdateSessionProject",
        json!({ "session_id": id, "project_id": live_project }),
    );
    assert_eq!(project_reply, json!({ "ok": true }));
    let running_after = get(&mut rpc, id);
    assert_edits(&running_after, title, pin);
    assert_eq!(running_after.project_id, Some(live_project));
    assert_eq!(running_after.status, SessionStatus::Running);
    assert_eq!(running_after.model.as_deref(), Some("fake-model"));
    assert_eq!(running_after.working_dir, dir);
    assert_eq!(running_after.sandbox_root, running_before.sandbox_root);
    assert_eq!(running_after.sandbox_branch, running_before.sandbox_branch);
    assert_eq!(
        running_after.claude_session_id,
        running_before.claude_session_id
    );

    std::fs::write(daemon.bin.join("release"), "").unwrap();
    let settled = wait_for(&mut rpc, id, |row| row.status == SessionStatus::Completed);
    assert_edits(&settled, title, pin);
    assert_eq!(settled.project_id, Some(live_project));
    // #9615: verify turn-written fields settled intact alongside the live operator edits.
    let assert_turn_fields = |row: &Session| {
        assert_eq!(row.status, SessionStatus::Completed);
        assert_eq!(row.model.as_deref(), Some("fake-model"));
        assert_eq!(row.working_dir, dir);
        assert_eq!(row.sandbox_root, running_before.sandbox_root);
        assert_eq!(row.sandbox_branch, running_before.sandbox_branch);
        assert_eq!(row.input_tokens, Some(160));
        assert_eq!(row.output_tokens, Some(45));
        assert_eq!(row.total_input_tokens, Some(160));
        assert_eq!(row.total_prompt_tokens, Some(160));
        assert_eq!(row.total_output_tokens, Some(45));
        assert_eq!(row.total_cache_creation_tokens, Some(10));
        assert_eq!(row.total_cache_read_tokens, Some(30));
        assert_eq!(row.num_turns, Some(1));
        assert_eq!(row.cost_usd, Some(0.01));
        assert_eq!(row.duration_ms, Some(7));
    };
    assert_turn_fields(&settled);

    // #9615: post-settlement title, pin, and project edits must keep turn-written fields intact too.
    unpin(&mut rpc, id);
    let settled_title = "Renamed after settlement";
    let settled_pin = rename_and_pin(&mut rpc, id, settled_title);
    let post_project_reply: Value = rpc.read(
        "UpdateSessionProject",
        json!({ "session_id": id, "project_id": post_project }),
    );
    assert_eq!(post_project_reply, json!({ "ok": true }));
    let edited_settled = get(&mut rpc, id);
    assert_edits(&edited_settled, settled_title, settled_pin);
    assert_eq!(edited_settled.project_id, Some(post_project));
    assert_turn_fields(&edited_settled);

    drop(rpc);
    assert!(daemon.stop().success());
    daemon.spawn();
    let row = get(&mut client(&daemon), id);
    assert_edits(&row, settled_title, settled_pin);
    assert_eq!(row.project_id, Some(post_project));
    assert_turn_fields(&row);
    assert!(daemon.stop().success());
}

// Client::call always includes params, even for Value::Null.
fn without_params(daemon: &Instance, method: &str) -> Vec<Session> {
    let mut socket = UnixStream::connect(&daemon.socket).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = serde_json::to_value(daemon.operator_request(method, Value::Null)).unwrap();
    request["id"] = json!(1);
    request.as_object_mut().unwrap().remove("params");
    writeln!(socket, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let reply: RpcResponse = serde_json::from_str(&line).unwrap();
    assert_eq!(reply.id, Some(json!(1)));
    assert!(reply.error.is_none(), "{line}");
    serde_json::from_value(reply.result.unwrap()).unwrap()
}

fn assert_rows(rows: &[Session], status: SessionStatus, expected: &[(Uuid, Uuid)]) {
    assert_eq!(rows.len(), expected.len());
    for &(id, project) in expected {
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .expect("expected session");
        assert_eq!(row.status, status);
        assert_eq!(row.project_id, Some(project));
        assert_eq!(row.usage_limit_hold_until, None);
    }
}

#[test]
fn history_lists_and_edits_preserve_status_and_project() {
    use SessionStatus::{Archived, Completed, Deleted};

    let tmp = scratch();
    let mut daemon = Instance::start(tmp.path(), "history");
    let mut rpc = client(&daemon);
    let projects = [project(&mut rpc, "one"), project(&mut rpc, "two")];
    drop(rpc);
    assert!(daemon.stop().success());
    let [archived, deleted, idle] = {
        let store = Store::open(&daemon.home.join(DB_FILENAME)).unwrap();
        [Archived, Deleted, Completed].map(|status| {
            projects.map(|project| (insert(&store, &daemon, project, status), project))
        })
    };
    daemon.spawn();
    let mut rpc = client(&daemon);
    for (method, status, expected) in [
        ("ListArchivedSessions", Archived, archived),
        ("ListDeletedSessions", Deleted, deleted),
    ] {
        assert_rows(&without_params(&daemon, method), status, &expected);
        for params in [Value::Null, json!({}), json!({ "project_id": null })] {
            let rows: Vec<Session> = rpc.read(method, params);
            assert_rows(&rows, status, &expected);
        }
        for (id, project) in expected {
            let title = format!("{status:?} in {project}");
            let pin = rename_and_pin(&mut rpc, id, &title);
            let rows: Vec<Session> = rpc.read(method, json!({ "project_id": project }));
            assert_rows(&rows, status, &[(id, project)]);
            assert_edits(&rows[0], &title, pin);
            unpin(&mut rpc, id);
            let row = get(&mut rpc, id);
            assert_eq!(row.status, status);
            assert_eq!(row.title.as_deref(), Some(title.as_str()));
        }
        let none: Vec<Session> = rpc.read(method, json!({ "project_id": Uuid::new_v4() }));
        assert!(none.is_empty());
        for malformed in [
            json!({ "project_id": "bad-uuid" }),
            json!({ "project_id": 5 }),
            json!({ "project": projects[0] }),
            json!([null]),
            json!("all"),
        ] {
            let error = rpc.call(method, malformed).unwrap_err();
            assert_eq!(error.code, INVALID_PARAMS, "{method}: {error:?}");
        }
    }
    let visible: Vec<Session> = rpc.read("ListSessions", Value::Null);
    assert_rows(&visible, Completed, &idle);
    assert!(daemon.stop().success());
}

#[test]
fn edit_refusals_and_unserved_methods() {
    let tmp = scratch();
    let mut daemon = Instance::start(tmp.path(), "errors");
    let mut rpc = client(&daemon);
    let missing = Uuid::new_v4();
    let params = json!({ "session_id": missing });
    for (method, args) in [
        (
            "UpdateSessionTitle",
            json!({ "session_id": missing, "title": "x" }),
        ),
        ("TogglePin", params.clone()),
    ] {
        let error = rpc.call(method, args).unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.message, format!("Session not found: {missing}"));
    }
    for (method, args) in [
        ("UpdateSessionTitle", params.clone()),
        (
            "UpdateSessionTitle",
            json!({ "session_id": missing, "title": 7 }),
        ),
        ("TogglePin", json!({ "session_id": "bad-uuid" })),
        ("TogglePin", Value::Null),
    ] {
        let error = rpc.call(method, args).unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
        assert!(error.message.starts_with("Invalid parameter:"));
    }
    for method in [
        "MarkPendingArchive",
        "ArchiveSession",
        "UnarchiveSession",
        "DeleteSession",
        "UndeleteSession",
        "PurgeSession",
    ] {
        let error = rpc.call(method, params.clone()).unwrap_err();
        assert_eq!(error.code, METHOD_NOT_FOUND, "{method}: {error:?}");
        assert_eq!(error.message, format!("Method not found: {method}"));
    }
    assert!(daemon.stop().success());
}

// #9615: ListArchivedSessions enforces the 7-day lookback cutoff while ListDeletedSessions has no cutoff.
#[test]
fn archived_list_enforces_seven_day_cutoff_while_deleted_has_no_cutoff() {
    use SessionStatus::{Archived, Deleted};

    let tmp = scratch();
    let mut daemon = Instance::start(tmp.path(), "cutoff");
    let proj = project(&mut client(&daemon), "cutoff");
    assert!(daemon.stop().success());
    let now = Utc::now();
    let recent = now - ChronoDuration::days(6);
    let stale = now - ChronoDuration::days(8);
    let (recent_archived, stale_archived, recent_deleted, stale_deleted) = {
        let store = Store::open(&daemon.home.join(DB_FILENAME)).unwrap();
        (
            insert_at(&store, &daemon, proj, Archived, recent),
            insert_at(&store, &daemon, proj, Archived, stale),
            insert_at(&store, &daemon, proj, Deleted, recent),
            insert_at(&store, &daemon, proj, Deleted, stale),
        )
    };
    daemon.spawn();
    let mut rpc = client(&daemon);

    // #9615: stale archived row exists in storage but is excluded from ListArchivedSessions.
    assert_eq!(get(&mut rpc, stale_archived).status, Archived);
    for params in [Value::Null, json!({ "project_id": proj })] {
        let archived_rows: Vec<Session> = rpc.read("ListArchivedSessions", params.clone());
        assert_rows(&archived_rows, Archived, &[(recent_archived, proj)]);

        let deleted_rows: Vec<Session> = rpc.read("ListDeletedSessions", params);
        assert_rows(
            &deleted_rows,
            Deleted,
            &[(recent_deleted, proj), (stale_deleted, proj)],
        );
        assert_eq!(deleted_rows[0].id, recent_deleted);
        assert_eq!(deleted_rows[1].id, stale_deleted);
    }
    assert!(daemon.stop().success());
}

// #9615: concurrent TogglePin calls on one session serialize into distinct alternating states matching storage.
#[test]
fn concurrent_toggle_pin_serializes_distinct_states() {
    let tmp = scratch();
    let mut daemon = Instance::start(tmp.path(), "concurrent-pin");
    let proj = project(&mut client(&daemon), "concurrent-pin");
    assert!(daemon.stop().success());
    let id = {
        let store = Store::open(&daemon.home.join(DB_FILENAME)).unwrap();
        insert(&store, &daemon, proj, SessionStatus::Completed)
    };
    daemon.spawn();
    let mut rpc = client(&daemon);
    assert_eq!(get(&mut rpc, id).pinned_at, None);

    let run_wave = |count: usize| -> Vec<Option<DateTime<Utc>>> {
        let clients: Vec<Client> = (0..count).map(|_| daemon.client()).collect();
        let barrier = Barrier::new(count);
        std::thread::scope(|scope| {
            let handles: Vec<_> = clients
                .into_iter()
                .map(|mut c| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let reply: Value = c.read("TogglePin", json!({ "session_id": id }));
                        match &reply["pinned_at"] {
                            Value::Null => None,
                            Value::String(ts) => {
                                Some(ts.parse::<DateTime<Utc>>().expect("RFC 3339 pin"))
                            }
                            other => panic!("unexpected pinned_at: {other:?}"),
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("toggle thread"))
                .collect()
        })
    };

    // #9615: two concurrent toggles from unpinned must return one Some and one None, ending unpinned.
    let pair = run_wave(2);
    assert_eq!(pair.iter().filter(|state| state.is_some()).count(), 1);
    assert_eq!(pair.iter().filter(|state| state.is_none()).count(), 1);
    assert_eq!(get(&mut rpc, id).pinned_at, None);

    // #9615: three concurrent toggles from unpinned must return two Some and one None, ending pinned to a returned stamp.
    let triple = run_wave(3);
    let pinned_stamps: Vec<DateTime<Utc>> = triple.iter().flatten().copied().collect();
    assert_eq!(pinned_stamps.len(), 2);
    assert_eq!(triple.iter().filter(|state| state.is_none()).count(), 1);
    let persisted = get(&mut rpc, id).pinned_at.expect("persisted pin");
    assert!(
        pinned_stamps.contains(&persisted),
        "persisted {persisted} not in returned stamps {pinned_stamps:?}"
    );

    // #9615: two concurrent toggles from pinned must return one None and one Some matching the final persisted pin.
    let from_pinned = run_wave(2);
    let returned_some: Vec<DateTime<Utc>> = from_pinned.iter().flatten().copied().collect();
    assert_eq!(returned_some.len(), 1);
    assert_eq!(
        from_pinned.iter().filter(|state| state.is_none()).count(),
        1
    );
    assert_eq!(get(&mut rpc, id).pinned_at, Some(returned_some[0]));
    assert!(daemon.stop().success());
}
