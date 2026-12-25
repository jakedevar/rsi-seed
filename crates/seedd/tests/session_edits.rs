//! #9549: drive the built daemon over its socket. Only fixture insertion
//! opens the scratch database, while the daemon is stopped.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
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
    let now = Utc::now();
    let row: Session = serde_json::from_value(json!({
        "id": Uuid::new_v4(), "status": status, "project_id": project,
        "query": "fixture", "working_dir": daemon.work, "title": "original",
        "created_at": now, "updated_at": now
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
    daemon.install_provider(FENCED_CLAUDE);
    let dir = repository(&daemon.root.join("checkout"));
    let mut rpc = client(&daemon);
    let launched: Value = rpc.read(
        "LaunchSession",
        json!({
            "query": "live edit FAKE_CLAUDE_HOLD", "working_dir": dir,
            "provider": SessionProvider::Claude, "model": "fake-model", "tags": ["seed-test"]
        }),
    );
    let id = serde_json::from_value(launched["session_id"].clone()).unwrap();
    wait_for(&mut rpc, id, |row| {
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
    assert_eq!(get(&mut rpc, id).status, SessionStatus::Running);
    std::fs::write(daemon.bin.join("release"), "").unwrap();
    let settled = wait_for(&mut rpc, id, |row| row.status == SessionStatus::Completed);
    assert_edits(&settled, title, pin);
    drop(rpc);
    assert!(daemon.stop().success());
    daemon.spawn();
    let row = get(&mut client(&daemon), id);
    assert_eq!(row.status, SessionStatus::Completed);
    assert_edits(&row, title, pin);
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
