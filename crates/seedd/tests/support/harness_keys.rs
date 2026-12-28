use super::*;
use crate::support::git;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const STORE: &str = "daemon.harness-keys";
const FAKE: &str = "made-up-9680-only-for-loopback";
const SET: &str = "SetHarnessKey";
const CLEAR: &str = "ClearHarnessKey";
const GET: &str = "GetHarnessKeys";

fn set_key(client: &mut Client, key: &str) {
    let result = client
        .call(SET, json!({"route":"openrouter","key":key}))
        .unwrap();
    assert!(!result.to_string().contains(key));
}

fn state(client: &mut Client) -> Value {
    let result = client.call(GET, json!({})).unwrap();
    assert!(!result.to_string().contains(FAKE));
    let row = &result[0];
    assert_eq!(row.as_object().unwrap().len(), 4);
    assert_eq!(row["route"], "openrouter");
    assert_eq!(row["slot"], "openrouter");
    assert_eq!(row["is_set"].as_bool().unwrap(), row["set_at"].is_string());
    row.clone()
}

fn clear(client: &mut Client) {
    let result = client.call(CLEAR, json!({"route":"openrouter"})).unwrap();
    assert!(!result.to_string().contains(FAKE));
    assert_eq!(state(client)["is_set"], false);
}

#[test]
fn operator_only_9680() {
    let tmp = disk_scratch();
    let one = Instance::start_with_env(tmp.path(), "operator", keyed(&ModelServer::start()));
    let mut op = one.client();
    let mut public = Client::keyless(&one.socket);
    assert_eq!(state(&mut op)["is_set"], false);
    set_key(&mut op, "old-made-up-value");
    set_key(&mut op, FAKE);
    let before = fs::read(one.home.join(STORE)).unwrap();
    assert!(String::from_utf8_lossy(&before).contains(FAKE));
    assert!(!String::from_utf8_lossy(&before).contains("old-made-up-value"));
    for (method, params) in [
        (SET, json!({"route":"openrouter","key":"not-the-operator"})),
        (CLEAR, json!({"route":"openrouter"})),
        (GET, json!({})),
    ] {
        assert_eq!(
            refused(&mut public, method, params),
            "operator_key_required"
        );
        assert!(fs::read(one.home.join(STORE)).unwrap() == before);
    }
    clear(&mut op);
}

fn scan(dir: &Path, store: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            scan(&path, store);
        } else if kind.is_file() && path != store {
            let data = fs::read(&path).unwrap();
            assert!(
                !data.windows(FAKE.len()).any(|w| w == FAKE.as_bytes()),
                "leak in {}",
                path.display()
            );
        }
    }
}

#[test]
fn only_store_and_authorization_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    server.expect_key(FAKE);
    let mut one = Instance::start_with_env(tmp.path(), "private", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    set_key(&mut op, FAKE);
    assert_eq!(state(&mut op)["is_set"], true);
    for params in [
        json!({"route":"openrouter","key":format!("{FAKE}\n")}),
        json!({"route":"openrouter","key":[FAKE]}),
        json!({"route":"openrouter","key":FAKE, "unknown":true}),
    ] {
        let err = op.call(SET, params).unwrap_err();
        assert!(!format!("{err:?}").contains(FAKE));
    }
    server.script([Reply::Text("answer")]);
    let id = launch(&mut op, "hello", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    server.script([Reply::EchoError(FAKE)]);
    proceed(&mut op, id, "again");
    settled(&one, &mut op, id, SessionStatus::Failed);
    for event in events(&mut op, id) {
        assert!(!format!("{event:?}").contains(FAKE));
    }
    assert!(!format!("{:?}", server.requests()).contains(FAKE));
    for method in ["GetHealthStatus", "GetDaemonConfig", "ListSessions"] {
        assert!(
            !op.call(method, Value::Null)
                .unwrap()
                .to_string()
                .contains(FAKE)
        );
    }
    let path = one.home.join(STORE);
    scan(&one.home, &path);
    drop(op);
    assert!(one.stop().success());
    assert!(!one.stderr().lines().any(|line| line.contains(FAKE)));
    scan(&one.home, &path);
}

#[test]
fn atomic_private_restart_and_clear_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    server.expect_key(FAKE);
    let mut one = Instance::start_with_env(tmp.path(), "durable", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    let path = one.home.join(STORE);
    set_key(&mut op, "first-fake");
    let old = fs::File::open(&path).unwrap();
    set_key(&mut op, FAKE);
    let metadata = path.metadata().unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_ne!(old.metadata().unwrap().ino(), metadata.ino());
    drop(old);
    let row = state(&mut op);
    drop(op);
    assert!(one.stop().success());
    one.spawn();
    let mut op = one.client();
    assert_eq!(state(&mut op), row);
    server.script([Reply::Text("restored")]);
    let id = launch(&mut op, "hello", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    clear(&mut op);
    scan(&one.home, Path::new(""));
    assert_eq!(
        refused(
            &mut op,
            "ContinueSession",
            json!({"session_id":id,"query":"again"})
        ),
        "harness_credential_missing"
    );
    assert_eq!(server.connections(), 1);
}

#[test]
fn changed_origin_requires_reset_9680() {
    let tmp = disk_scratch();
    let first = ModelServer::start();
    let other = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "origin", keyed(&first));
    let checkout = repository(&one.work.join("checkout"));
    set_key(&mut one.client(), FAKE);
    assert!(one.stop().success());
    one.env = keyed(&other);
    one.spawn();
    let mut op = one.client();
    let params = launch_params("hello", &checkout, Some(MODEL));
    assert_eq!(
        refused(&mut op, "LaunchSession", params),
        "harness_credential_origin_changed"
    );
    assert_eq!((first.connections(), other.connections()), (0, 0));
    set_key(&mut op, INERT_KEY);
    other.script([Reply::Text("new origin")]);
    let id = launch(&mut op, "hello", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    assert_eq!(other.connections(), 1);
}

#[test]
fn tools_cannot_read_or_unfence_store_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    server.expect_key(FAKE);
    let one = Instance::start_with_env(tmp.path(), "fenced", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    set(&mut op, "worker_fs_isolation", json!("off"));
    assert_eq!(
        refused(&mut op, SET, json!({"route":"openrouter","key":FAKE})),
        "harness_fence_required"
    );
    set(&mut op, "worker_fs_isolation", json!("enforce"));
    set_key(&mut op, FAKE);
    assert_eq!(
        refused(
            &mut op,
            "UpdateDaemonConfig",
            json!({"field":"worker_fs_isolation","value":"off"})
        ),
        "harness_fence_required"
    );
    let path = one.home.join(STORE);
    assert!(path.is_file());
    server.script([
        Reply::Tool("read_file", json!({"path":path})),
        Reply::Text("done"),
    ]);
    let id = launch(&mut op, "read file", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    let rows = events(&mut op, id);
    assert!(!tool_result(&rows, "read_file").content.contains(FAKE));
    assert!(!format!("{:?}", server.requests()).contains(FAKE));
}

#[test]
fn missing_then_fixture_turn_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let one = Instance::start_with_env(tmp.path(), "turn", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    let error = op
        .call(
            "LaunchSession",
            launch_params("ping", &checkout, Some(MODEL)),
        )
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "harness_credential_missing");
    assert!(error.message.contains("seed key set openrouter"));
    assert_eq!(server.connections(), 0);
    assert!(sessions(&mut op).is_empty());
    server.expect_key(FAKE);
    set_key(&mut op, FAKE);
    server.script([Reply::Text("pong")]);
    let id = launch(&mut op, "ping", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    assert!(events(&mut op, id).iter().any(|e| e.content == "pong"));
    assert_eq!(server.connections(), 1);
}

#[test]
fn second_route_independent_slot_9680() {
    let tmp = disk_scratch();
    let first = ModelServer::start();
    let other = ModelServer::start();
    let mut env = keyed(&first);
    env.push((
        "SEED_HARNESS_FIXTURE_ALT_URL".into(),
        format!("http://127.0.0.1:{}/api/v1", other.port),
    ));
    let one = Instance::start_with_env(tmp.path(), "slots", env);
    let mut op = one.client();
    let checkout = repository(&one.work.join("checkout"));
    set_key(&mut op, FAKE);
    let rows = op.call(GET, json!({})).unwrap();
    assert_eq!(rows[1]["route"], "alternate");
    assert_ne!(rows[1]["slot"], rows[0]["slot"]);
    assert_eq!(rows[1]["is_set"], false);
    let params = launch_params("hello", &checkout, Some("paper/lantern-9671"));
    assert_eq!(
        refused(&mut op, "LaunchSession", params.clone()),
        "harness_credential_missing"
    );
    op.call(SET, json!({"route":"alternate","key":INERT_KEY}))
        .unwrap();
    clear(&mut op);
    other.script([Reply::Text("independent")]);
    let response = op.call("LaunchSession", params).unwrap();
    let id = response["session_id"].as_str().unwrap().parse().unwrap();
    settled(&one, &mut op, id, SessionStatus::Completed);
    assert_eq!((first.connections(), other.connections()), (0, 1));
}

#[test]
fn file_tools_cannot_reach_the_store_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    server.expect_key(FAKE);
    let one = Instance::start_with_env(tmp.path(), "tools", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let store = one.home.join(STORE);
    // A repository may already hold links that lead out of it.
    std::os::unix::fs::symlink(&store, checkout.join("leak")).unwrap();
    std::os::unix::fs::symlink(&one.home, checkout.join("outside")).unwrap();
    git(&checkout, &["add", "leak", "outside"]);
    git(&checkout, &["commit", "-q", "-m", "links"]);
    let mut op = one.client();
    set_key(&mut op, FAKE);
    let calls = [
        ("read_file", json!({"path":store})),
        ("read_file", json!({"path":"leak"})),
        ("read_file", json!({"path":"outside/daemon.harness-keys"})),
        ("grep", json!({"pattern":"made-up","path":one.home})),
        ("grep", json!({"pattern":"made-up","path":"leak"})),
        ("grep", json!({"pattern":"made-up","path":"outside"})),
        ("grep", json!({"pattern":"made-up"})),
        ("glob", json!({"pattern":"outside/**"})),
        ("list_files", json!({"path":"outside"})),
        (
            "file_edit",
            json!({"path":"leak","old_string":"made-up","new_string":"seen"}),
        ),
        ("write_file", json!({"path":"leak","content":"replaced"})),
    ];
    let count = calls.len();
    let before = fs::read(&store).unwrap();
    server.script(
        calls
            .into_iter()
            .map(|(name, args)| Reply::Tool(name, args))
            .chain([
                Reply::Tool("grep", json!({"pattern":"checkout","path":"README.md"})),
                Reply::Text("done"),
            ]),
    );
    let id = launch(&mut op, "look around", &checkout);
    settled(&one, &mut op, id, SessionStatus::Completed);
    let rows = events(&mut op, id);
    // The last search proves the tools really ran.
    assert!(tool_result(&rows, "grep").content.contains("README.md"));
    for event in &rows {
        assert!(!format!("{event:?}").contains(FAKE));
    }
    assert_eq!(server.requests().len(), count + 2);
    assert!(!format!("{:?}", server.requests()).contains(FAKE));
    assert!(fs::read(&store).unwrap() == before);
}

#[test]
fn store_is_private_and_outside_repositories_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let inside = repository(&tmp.path().join("checkout"));
    let held = Instance::start_with_env(&inside, "held", keyed(&server));
    assert_eq!(
        refused(
            &mut held.client(),
            SET,
            json!({"route":"openrouter","key":FAKE})
        ),
        "harness_key_home_in_repository"
    );
    assert!(!held.home.join(STORE).exists());

    let mut one = Instance::start_with_env(tmp.path(), "plain", keyed(&server));
    // No core dump of a process that reads keys carries its memory.
    assert_eq!(
        fs::read_to_string(format!("/proc/{}/coredump_filter", one.pid()))
            .unwrap()
            .trim(),
        "00000000"
    );
    let checkout = repository(&one.work.join("checkout"));
    set_key(&mut one.client(), FAKE);
    // A writer killed before its rename leaves only the uncommitted file.
    assert!(one.stop().success());
    let pending = one.home.join(format!("{STORE}.pending"));
    fs::write(&pending, "half").unwrap();
    one.spawn();
    let mut op = one.client();
    assert!(!pending.exists());
    assert_eq!(state(&mut op)["is_set"], true);
    fs::set_permissions(one.home.join(STORE), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        refused(
            &mut op,
            "LaunchSession",
            launch_params("hello", &checkout, Some(MODEL))
        ),
        "harness_key_store_unavailable"
    );
    assert_eq!(server.connections(), 0);
}

#[test]
fn key_never_follows_a_redirect_or_a_moved_route_9680() {
    let tmp = disk_scratch();
    let first = ModelServer::start();
    let other = ModelServer::start();
    first.expect_key(FAKE);
    let mut one = Instance::start_with_env(tmp.path(), "moved", keyed(&first));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    set_key(&mut op, FAKE);
    first.script([Reply::Redirect(format!(
        "http://127.0.0.1:{}/api/v1/chat/completions",
        other.port
    ))]);
    let id = launch(&mut op, "hello", &checkout);
    settled(&one, &mut op, id, SessionStatus::Failed);
    assert_eq!((first.connections(), other.connections()), (1, 0));

    drop(op);
    assert!(one.stop().success());
    one.env = keyed(&other);
    one.spawn();
    let mut op = one.client();
    // A session that already ran on the old endpoint is refused too.
    assert_eq!(
        refused(
            &mut op,
            "ContinueSession",
            json!({"session_id":id,"query":"again"})
        ),
        "harness_credential_origin_changed"
    );
    assert_eq!((first.connections(), other.connections()), (1, 0));
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Every call that touches the store is refused by name and says the remedy.
fn assert_home_refused(op: &mut Client, checkout: &Path, remedy: &str) {
    for (method, params) in [
        (SET, json!({"route":"openrouter","key":FAKE})),
        (CLEAR, json!({"route":"openrouter"})),
        (GET, json!({})),
        (
            "LaunchSession",
            launch_params("hello", checkout, Some(MODEL)),
        ),
    ] {
        let error = op.call(method, params).expect_err(method);
        assert_eq!(
            error.data.as_ref().unwrap()["code"],
            "harness_key_home_unsafe",
            "{method}: {error:?}"
        );
        assert!(error.message.contains(remedy), "{method}: {error:?}");
    }
}

#[test]
fn an_open_or_linked_home_is_refused_with_its_remedy_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "open", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    set_key(&mut op, FAKE);
    let before = fs::read(one.home.join(STORE)).unwrap();
    for mode in [0o755, 0o770, 0o707] {
        chmod(&one.home, mode);
        assert_home_refused(&mut op, &checkout, "chmod 700");
        // The mode is the operator's: the daemon never changes it.
        assert_eq!(
            one.home.metadata().unwrap().permissions().mode() & 0o777,
            mode
        );
        assert!(fs::read(one.home.join(STORE)).unwrap() == before);
    }
    chmod(&one.home, 0o700);
    assert_eq!(state(&mut op)["is_set"], true);

    // Swapped for a link while the daemon runs, then linked from the start.
    let real = one.root.join("real-home");
    fs::rename(&one.home, &real).unwrap();
    std::os::unix::fs::symlink(&real, &one.home).unwrap();
    assert_home_refused(&mut op, &checkout, "symbolic link");
    drop(op);
    assert!(one.stop().success());
    one.spawn();
    assert_home_refused(&mut one.client(), &checkout, "symbolic link");
    assert!(fs::read(real.join(STORE)).unwrap() == before);
    assert_eq!(server.connections(), 0);
}

#[test]
fn a_planted_pending_file_does_not_block_the_operator_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let one = Instance::start_with_env(tmp.path(), "planted", keyed(&server));
    let mut op = one.client();
    let pending = one.home.join(format!("{STORE}.pending"));
    let elsewhere = one.root.join("elsewhere");
    fs::write(&elsewhere, "untouched").unwrap();
    fs::write(&pending, "planted").unwrap();
    set_key(&mut op, FAKE);
    std::os::unix::fs::symlink(&elsewhere, &pending).unwrap();
    clear(&mut op);
    assert!(!pending.exists());
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "untouched");
}

#[test]
fn a_repository_above_the_home_refuses_the_read_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let one = Instance::start_with_env(tmp.path(), "later-repo", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut op = one.client();
    set_key(&mut op, FAKE);
    git(&one.root, &["init", "-q"]);
    assert_eq!(
        refused(
            &mut op,
            "LaunchSession",
            launch_params("hello", &checkout, Some(MODEL))
        ),
        "harness_key_home_in_repository"
    );
    assert_eq!(server.connections(), 0);
    // The operator can still take the key out.
    clear(&mut op);
}

#[test]
fn a_key_of_a_removed_route_can_still_be_cleared_9680() {
    let tmp = disk_scratch();
    let first = ModelServer::start();
    let other = ModelServer::start();
    let mut env = keyed(&first);
    env.push((
        "SEED_HARNESS_FIXTURE_ALT_URL".into(),
        format!("http://127.0.0.1:{}/api/v1", other.port),
    ));
    let mut one = Instance::start_with_env(tmp.path(), "orphan", env);
    one.client()
        .call(SET, json!({"route":"alternate","key":FAKE}))
        .unwrap();
    assert!(one.stop().success());
    one.env = keyed(&first);
    one.spawn();
    let mut op = one.client();
    let rows = op.call(GET, json!({})).unwrap();
    let rows = rows.as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["route"] == "alternate" && row["is_set"] == true),
        "{rows:?}"
    );
    let after = op.call(CLEAR, json!({"route":"alternate"})).unwrap();
    assert!(!after.to_string().contains("alternate"));
    assert!(
        !fs::read_to_string(one.home.join(STORE))
            .unwrap()
            .contains(FAKE)
    );
    assert_eq!(
        refused(&mut op, CLEAR, json!({"route":"alternate"})),
        "harness_route_unknown"
    );
}

/// `seedd` on `home`, behind `prefix` (a wrapper command), its stderr kept.
/// #9732: a daemon these tests started. However the test ends, dropping this
/// ends the daemon and whatever wraps it.
struct Daemon {
    child: std::process::Child,
    home: std::path::PathBuf,
}

impl std::ops::Deref for Daemon {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl std::ops::DerefMut for Daemon {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A wrapped daemon is not this child: it dies after its wrapper.
        support::left_on_home(&self.home);
    }
}

fn run_daemon(prefix: &[&str], home: &Path, env: &[(String, String)]) -> Daemon {
    let daemon = env!("CARGO_BIN_EXE_seedd");
    let mut command = std::process::Command::new(prefix.first().copied().unwrap_or(daemon));
    if !prefix.is_empty() {
        command.args(&prefix[1..]).arg(daemon);
    }
    let child = command
        .arg("--home")
        .arg(home)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.parent().unwrap())
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .envs(env.iter().cloned())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    Daemon {
        child,
        home: home.to_owned(),
    }
}

// Killing `bwrap` alone leaves the daemon it started running.
const READ_ONLY_PROC: [&str; 8] = [
    "/usr/bin/bwrap",
    "--die-with-parent",
    "--dev-bind",
    "/",
    "/",
    "--ro-bind",
    "/proc",
    "/proc",
];

#[test]
fn stopping_a_wrapped_daemon_leaves_no_process_9732() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "wrapped", keyed(&server));
    assert!(one.stop().success());
    let mut daemon = run_daemon(&READ_ONLY_PROC, &one.home, &one.env);
    wait_for("the socket", || {
        support::check_launcher(&mut daemon);
        std::os::unix::net::UnixStream::connect(&one.socket).ok()
    });
    drop(daemon);
    support::assert_no_process_on_home(&one.home);
}

#[test]
fn a_daemon_that_cannot_filter_core_dumps_refuses_keys_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "dumps", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    set_key(&mut one.client(), FAKE);
    assert!(one.stop().success());
    // The same home, with `/proc` read-only: the filter cannot be written.
    let mut daemon = run_daemon(&READ_ONLY_PROC, &one.home, &one.env);
    wait_for("the socket", || {
        support::check_launcher(&mut daemon);
        std::os::unix::net::UnixStream::connect(&one.socket).ok()
    });
    let mut op = one.client();
    for (method, params) in [
        (SET, json!({"route":"openrouter","key":FAKE})),
        (
            "LaunchSession",
            launch_params("hello", &checkout, Some(MODEL)),
        ),
    ] {
        assert_eq!(
            refused(&mut op, method, params),
            "harness_key_core_dumps_unprotected"
        );
    }
    // Removing the key stays possible.
    clear(&mut op);
    assert_eq!(server.connections(), 0);
    drop(daemon);
}

#[test]
fn a_stored_key_without_isolation_names_both_ways_out_9680() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "unfenced-start", keyed(&server));
    let store = one.home.join(STORE);
    set_key(&mut one.client(), FAKE);
    let held = fs::read(&store).unwrap();
    clear(&mut one.client());
    set(&mut one.client(), "worker_fs_isolation", json!("off"));
    assert!(one.stop().success());
    // A key file that arrived while isolation was off, as a restored copy would.
    fs::write(&store, held).unwrap();
    chmod(&store, 0o600);
    let mut daemon = run_daemon(&[], &one.home, &one.env);
    let status = wait_for("the daemon to refuse", || daemon.try_wait().unwrap());
    assert!(!status.success());
    let mut said = String::new();
    std::io::Read::read_to_string(&mut daemon.stderr.take().unwrap(), &mut said).unwrap();
    for part in [
        "enforce",
        "DELETE FROM daemon_settings",
        &format!("rm '{}'", store.display()),
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!said.contains(FAKE));
    // The first way out, as the message gives it.
    rusqlite::Connection::open(one.home.join("seed.db"))
        .unwrap()
        .execute(
            "DELETE FROM daemon_settings WHERE key='worker_fs_isolation'",
            [],
        )
        .unwrap();
    one.spawn();
    assert_eq!(state(&mut one.client())["is_set"], true);
}
