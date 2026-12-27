//! #5795: the shared daemon client survives a connection the daemon closed
//! (its 120 s idle close, a restart, a deploy drain) without restarting the
//! TUI, and never sends a write twice when the daemon may have applied it.

use super::*;
use std::future::Future;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};

type Reader = Lines<BufReader<OwnedReadHalf>>;

fn split(stream: UnixStream) -> (Reader, OwnedWriteHalf) {
    let (read, write) = stream.into_split();
    (BufReader::new(read).lines(), write)
}

/// The longest a test waits for the other side. It only keeps a hang from
/// lasting: when it passes, the test fails and names the wait.
const PEER_WAIT: Duration = Duration::from_secs(60);

async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(PEER_WAIT, wait)
        .await
        .unwrap_or_else(|_| panic!("still waiting after {PEER_WAIT:?} for {what}"))
}

async fn accept(listener: &UnixListener) -> UnixStream {
    within("the client to connect", listener.accept())
        .await
        .unwrap()
        .0
}

/// The client's next line, or `None` once it closed the connection.
async fn next_line(lines: &mut Reader) -> Option<String> {
    within("the client to send a line or close", lines.next_line())
        .await
        .unwrap()
}

/// The daemon closes a connection. A sibling test that forks holds a copy of
/// every open socket until its exec (#9752). Dropping this end does not close
/// the connection while a copy is open: the client's write succeeds and it
/// never reconnects. A shutdown closes it whatever copies exist. The returned
/// copy makes that case happen on every run.
#[must_use]
fn daemon_close(stream: UnixStream) -> OwnedFd {
    let inherited = stream.as_fd().try_clone_to_owned().unwrap();
    stream
        .into_std()
        .unwrap()
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    inherited
}

async fn next_request(lines: &mut Reader) -> RpcRequest {
    let line = next_line(lines).await.expect("a request line");
    serde_json::from_str(&line).unwrap()
}

async fn reply(write: &mut OwnedWriteHalf, request: &RpcRequest, result: Value) {
    let response = serde_json::json!({"jsonrpc":"2.0", "id": request.id, "result": result});
    write
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn operator_key_requires_a_private_direct_socket_and_never_follows_a_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let nested = dir.path().join("sandboxes");
    std::fs::create_dir(&nested).unwrap();
    let target = nested.join("daemon.sock");
    let listener = UnixListener::bind(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &socket).unwrap();
    let mut client = DaemonClient::for_test_daemon(dir.path());
    assert!(matches!(
        client.connect().await,
        Err(ClientError::OperatorSocket)
    ));
    client.socket_path = target.clone();
    assert!(matches!(
        client.connect().await,
        Err(ClientError::OperatorSocket)
    ));
    std::fs::remove_file(&socket).unwrap();
    std::fs::rename(&target, &socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    client.socket_path = socket;
    assert!(matches!(
        client.connect().await,
        Err(ClientError::OperatorSocket)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

/// A reopen refused for the operator key or socket records the notice whole,
/// so the banner's exact match holds from the first moment; any other reopen
/// failure still reads "daemon unavailable: ...".
#[tokio::test]
async fn a_reopen_refused_for_the_operator_key_or_socket_records_the_bare_notice() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut client = DaemonClient::for_test_daemon(dir.path());

    let missing_key = client.reopen().await.unwrap_err();
    assert!(
        matches!(missing_key, ClientError::OperatorKey),
        "{missing_key:?}"
    );
    assert_eq!(
        client.take_transport_loss().as_deref(),
        Some(OPERATOR_KEY_NOTICE)
    );

    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let open_socket = client.reopen().await.unwrap_err();
    assert!(
        matches!(open_socket, ClientError::OperatorSocket),
        "{open_socket:?}"
    );
    assert_eq!(
        client.take_transport_loss().as_deref(),
        Some(OPERATOR_SOCKET_NOTICE)
    );

    let gone = dir.path().join("gone");
    std::fs::create_dir(&gone).unwrap();
    let mut other = DaemonClient::new(gone.join("daemon.sock"));
    assert!(other.reopen().await.is_err());
    let loss = other.take_transport_loss().unwrap();
    assert!(loss.starts_with("daemon unavailable: "), "{loss}");
}

#[tokio::test]
async fn unreadable_or_stale_operator_key_recovers_on_reconnect() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::test_support::socket_tempdir().unwrap();
    let key = dir.path().join("daemon.operator-key");
    let listener = UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
    std::fs::set_permissions(
        dir.path().join("daemon.sock"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut client = DaemonClient::for_test_daemon(dir.path());
    let missing = client.connect().await.unwrap_err();
    assert!(missing.to_string().contains("daemon.operator-key"));
    drop(accept(&listener).await);
    std::fs::write(&key, [1; 32]).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    client.connect().await.unwrap();
    let stale = async {
        let (mut lines, mut writer) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.operator_key, Some("01".repeat(32).into()));
        let error = serde_json::json!({"jsonrpc":"2.0","id":request.id,
            "error":{"code":-32600,"message":"operator_key_invalid"}});
        writer
            .write_all(format!("{error}\n").as_bytes())
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(
        within(
            "the capabilities read to return",
            client.get_daemon_capabilities()
        ),
        stale
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("daemon.operator-key")
    );
    assert!(!client.is_connected());
    std::fs::write(&key, [2; 32]).unwrap();
    let fresh = async {
        let (mut lines, mut writer) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.operator_key, Some("02".repeat(32).into()));
        reply(&mut writer, &request, serde_json::json!([])).await;
    };
    let (result, ()) = tokio::join!(
        within("the session list to return", client.list_sessions()),
        fresh
    );
    assert!(result.unwrap().is_empty());
}

/// No further connection reaches the daemon (so nothing was resent).
async fn assert_no_more_connections(listener: &UnixListener) {
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "no further connection reached the daemon"
    );
}

fn todo_json(id: uuid::Uuid) -> Value {
    let now = chrono::Utc::now();
    let todo = rsi_common::operator_todos::OperatorTodoV1 {
        id,
        scope: "operator".into(),
        project_id: None,
        todo_key: "k".into(),
        title: "push main".into(),
        how: "prose".into(),
        commands: vec!["true".into()],
        link: None,
        priority: 3,
        added_by: "pm".into(),
        status: rsi_common::operator_todos::OperatorTodoStatusV1::Done,
        evidence: Some("ran".into()),
        evidence_observed: true,
        closed_by: Some("operator".into()),
        created_at: now,
        updated_at: now,
        closed_at: Some(now),
    };
    serde_json::json!({ "todo": todo })
}

/// The operator's to-do report: `seed todo run` held the shared client while
/// its commands ran, the daemon closed the idle connection, and the close
/// failed "Broken pipe". The close now goes out once, on a fresh connection.
#[tokio::test]
async fn todo_close_reopens_a_connection_the_daemon_closed() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();
    // The daemon's idle close.
    let _inherited = daemon_close(accept(&listener).await);

    let todo_id = uuid::Uuid::new_v4();
    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "OperatorTodoClose");
        assert_eq!(request.params["todo_id"], todo_id.to_string());
        reply(&mut write, &request, todo_json(todo_id)).await;
        (lines, write)
    };
    let (closed, _conn) = tokio::join!(
        within(
            "the to-do close to return",
            client.close_operator_todo_with_evidence(
                todo_id,
                rsi_common::operator_todos::OperatorTodoStatusV1::Done,
                Some("ran".into()),
                true,
            )
        ),
        server
    );
    assert_eq!(closed.unwrap().id, todo_id);
    assert!(client.is_connected());
    assert_eq!(client.take_transport_loss(), None);
    assert_no_more_connections(&listener).await;
}

/// The manager-view report: a read whose reply was lost (the daemon closed
/// the connection after reading it, as a restart does) is sent once more on
/// a fresh connection and the view loads.
#[tokio::test]
async fn manager_view_read_is_resent_once_after_a_lost_reply() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();

    let server = async {
        let (mut lines, write) = split(accept(&listener).await);
        let first = next_request(&mut lines).await;
        assert_eq!(first.method, "GetGlobalManagerWorkspace");
        drop((lines, write)); // lost reply
        let (mut lines, mut write) = split(accept(&listener).await);
        let second = next_request(&mut lines).await;
        assert_eq!(second.method, "GetGlobalManagerWorkspace");
        reply(&mut write, &second, serde_json::json!({"loaded": true})).await;
        (lines, write)
    };
    let (result, _conn) = tokio::join!(
        within(
            "the workspace read to return",
            client.request("GetGlobalManagerWorkspace", Value::Null)
        ),
        server
    );
    assert_eq!(result.unwrap(), serde_json::json!({"loaded": true}));
    assert_no_more_connections(&listener).await;
}

/// A write whose reply was lost may have been applied, so it is not resent;
/// the caller sees the error, and the next call opens a fresh connection
/// instead of failing on the dead one.
#[tokio::test]
async fn a_write_whose_reply_is_lost_is_sent_once_and_the_next_call_reconnects() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();

    let server = async {
        let (mut lines, write) = split(accept(&listener).await);
        assert_eq!(next_request(&mut lines).await.method, "OperatorTodoClose");
        drop((lines, write));
    };
    let (result, ()) = tokio::join!(
        within(
            "the to-do close to return",
            client.close_operator_todo(
                uuid::Uuid::new_v4(),
                rsi_common::operator_todos::OperatorTodoStatusV1::Done,
            )
        ),
        server
    );
    assert!(
        matches!(result, Err(ClientError::ConnectionClosed)),
        "{result:?}"
    );
    // One closed connection is not an unavailable daemon.
    assert_eq!(client.take_transport_loss(), None);

    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "ListProjects", "the write was not resent");
        reply(&mut write, &request, serde_json::json!([])).await;
        (lines, write)
    };
    let (projects, _conn) = tokio::join!(
        within("the project list to return", client.list_projects()),
        server
    );
    assert!(projects.unwrap().is_empty());
}

/// A connection idle long enough that the daemon may be closing it is
/// replaced before a request is written on it, so no write races the close.
#[tokio::test]
async fn an_idle_connection_is_reopened_before_sending() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket).with_idle_reopen_after(Duration::ZERO);
    client.connect().await.unwrap();
    let (mut idle, _idle_write) = split(accept(&listener).await);

    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "ContinueSession");
        reply(&mut write, &request, Value::Null).await;
        (lines, write)
    };
    let (result, _conn) = tokio::join!(
        within(
            "the continue to return",
            client.continue_session(uuid::Uuid::new_v4(), "hello", uuid::Uuid::new_v4())
        ),
        server
    );
    result.unwrap();
    assert!(
        next_line(&mut idle).await.is_none(),
        "the idle connection carried nothing and was closed"
    );
}

/// A daemon restart: the connection closes and the socket is gone for a
/// while. The request fails, the client reports the daemon unavailable (the
/// TUI shows it), and once the daemon is back the next request reconnects
/// with no TUI restart.
#[tokio::test]
async fn a_failed_reopen_reports_the_daemon_unavailable_and_recovers_on_restart() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket.clone());
    client.connect().await.unwrap();
    let _inherited = daemon_close(accept(&listener).await);
    drop(listener);
    std::fs::remove_file(&socket).unwrap();

    let error = within("the project list to return", client.list_projects())
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Io(_)), "{error:?}");
    let loss = client
        .take_transport_loss()
        .expect("the daemon is unavailable");
    assert!(loss.starts_with("daemon unavailable:"), "{loss}");

    let listener = UnixListener::bind(&socket).unwrap();
    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        reply(&mut write, &request, serde_json::json!([])).await;
        (lines, write)
    };
    let (projects, _conn) = tokio::join!(
        within("the project list to return", client.list_projects()),
        server
    );
    assert!(projects.unwrap().is_empty());
    assert_eq!(client.take_transport_loss(), None);
}

/// A connection the daemon closed before a fire-and-forget request is
/// reopened too; the request reaches the daemon once.
#[tokio::test]
async fn fire_and_forget_reopens_a_closed_connection() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();
    let _inherited = daemon_close(accept(&listener).await);

    let server = async {
        let (mut lines, write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "SaveEspGame");
        (lines, write)
    };
    let (sent, _conn) = tokio::join!(
        within(
            "the fire-and-forget send to return",
            client.fire_and_forget("SaveEspGame", serde_json::json!({}))
        ),
        server
    );
    sent.unwrap();
    assert_no_more_connections(&listener).await;
}

/// An explicit disconnect (the TUI's own lost-connection handling) is not
/// undone behind its back: requests fail until it connects again.
#[tokio::test]
async fn an_explicit_disconnect_stays_disconnected() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();
    let _first = accept(&listener).await;
    client.disconnect();
    let error = within("the project list to return", client.list_projects())
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::NotConnected), "{error:?}");
    assert_no_more_connections(&listener).await;
}

/// #6308: replay is an explicit allowlist, never a name-prefix rule.
#[test]
fn listed_read_verbs_are_replayed() {
    for read in [
        "GetGlobalManagerWorkspace",
        "ListSessions",
        "GetManagerNodeWorkspace",
        // Reads the old `Get*`/`List*` prefix rule missed.
        "OperatorTodoList",
        "MemoryStatus",
        "QueryMemory",
        "MemorySearch",
        "RemoteGetStatus",
    ] {
        assert!(is_replay_safe_read(read), "{read}");
    }
}

#[test]
fn mutating_verbs_are_never_replayed() {
    for write in [
        "OperatorTodoClose",
        "OperatorTodoNote",
        "OperatorTodoReopen",
        "ContinueSession",
        "LaunchSession",
        "QueueOperatorMessage",
        "ResolveTopologyAttempt",
        "RemoteSetConfig",
        // A future side-effecting verb that merely looks like a read.
        "GetAndClearSomething",
        "ListAndPruneSomething",
        "",
    ] {
        assert!(!is_replay_safe_read(write), "{write}");
    }
}

/// A `Get*`/`List*` method the client calls must be decided: replayed
/// (`REPLAY_SAFE_READS`) or deliberately not (`GET_LIST_NOT_REPLAYED`). The
/// old prefix rule decided it silently.
#[test]
fn every_get_list_method_has_a_replay_decision() {
    let source = include_str!("client.rs");
    let mut undecided = std::collections::BTreeSet::new();
    for prefix in ["\"Get", "\"List"] {
        for (at, _) in source.match_indices(prefix) {
            let rest = &source[at + 1..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(rest.len());
            let name = &rest[..end];
            let upper_next = name
                .chars()
                .nth(prefix.len() - 1)
                .is_some_and(|c| c.is_ascii_uppercase());
            if rest[end..].starts_with('"') && upper_next {
                let decided =
                    REPLAY_SAFE_READS.contains(&name) || GET_LIST_NOT_REPLAYED.contains(&name);
                if !decided {
                    undecided.insert(name.to_string());
                }
            }
        }
    }
    assert!(
        undecided.is_empty(),
        "decide replay for these client methods (add to REPLAY_SAFE_READS only if the daemon handler mutates nothing): {undecided:?}"
    );
    for listed in REPLAY_SAFE_READS {
        assert!(!GET_LIST_NOT_REPLAYED.contains(listed), "{listed}");
    }
}

/// #6308: connecting to a socket that never accepts (full listen backlog)
/// returns within the bound instead of stalling the caller.
#[tokio::test]
async fn connect_to_an_unresponsive_socket_returns_within_the_bound() {
    let hung = crate::test_support::hung_socket().await;
    let socket = hung.path.clone();

    let bound = Duration::from_millis(300);
    let mut client = DaemonClient::new(socket).with_connect_timeout(bound);
    let started = std::time::Instant::now();
    let outcome = within("the connect to return", client.connect()).await;
    let elapsed = started.elapsed();
    assert!(outcome.is_err(), "a full backlog cannot connect");
    assert!(
        elapsed < bound + Duration::from_secs(1),
        "connect took {elapsed:?} against a {bound:?} bound"
    );
    assert!(!client.is_connected());
}

/// The bound is applied by the connect helper itself, whatever the platform
/// does with a full backlog (an immediate error or a hang).
#[tokio::test]
async fn connect_bounded_reports_timed_out_for_a_hung_connect() {
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        bound_connect(
            std::future::pending::<std::io::Result<()>>(),
            Duration::from_millis(50),
        ),
    )
    .await
    .expect("the bound fires");
    assert!(started.elapsed() < Duration::from_secs(2));
    match outcome {
        Err(ClientError::Io(error)) => assert_eq!(error.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("{other:?}"),
    }
}

/// #5801: a ContinueSession whose reply is lost is resent by the client with
/// the key it was given, and the same key passed again (the operator's retry,
/// which the App keeps across reconnects) goes out unchanged, so the daemon
/// (which dedupes on the key) runs the continuation once.
#[tokio::test]
async fn a_lost_continue_reply_is_retried_with_the_key_it_was_given() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket);
    client.connect().await.unwrap();
    let session = uuid::Uuid::new_v4();
    let key = uuid::Uuid::new_v4();

    let server = async {
        let mut keys = Vec::new();
        // The daemon applies the request, then the connection dies unanswered.
        let (mut lines, write) = split(accept(&listener).await);
        keys.push(next_request(&mut lines).await.params["idempotency_key"].clone());
        drop((lines, write));
        // The client's own resend is lost too.
        let (mut lines, write) = split(accept(&listener).await);
        keys.push(next_request(&mut lines).await.params["idempotency_key"].clone());
        drop((lines, write));
        keys
    };
    let (first, mut keys) = tokio::join!(
        within(
            "the continue to return",
            client.continue_session(session, "hello", key)
        ),
        server
    );
    let error = first.unwrap_err();
    assert!(error.outcome_unknown(), "{error}");

    // The operator retries with the key the App kept and the reply arrives.
    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        reply(&mut write, &request, Value::Null).await;
        request.params["idempotency_key"].clone()
    };
    let (retry, retry_key) = tokio::join!(
        within(
            "the continue to return",
            client.continue_session(session, "hello", key)
        ),
        server
    );
    retry.unwrap();
    keys.push(retry_key);
    assert!(keys.iter().all(|sent| *sent == key.to_string()), "{keys:?}");
}

/// #1380: `served_methods` is read from the raw capabilities answer. When the
/// answer has the list it decides what is refused; a method it does not name
/// is refused without a request.
#[tokio::test]
async fn a_capabilities_answer_with_served_methods_decides_what_is_refused() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket.clone());
    client.connect().await.unwrap();
    assert!(
        !client.method_refused("ListSessions"),
        "nothing is known before the answer"
    );

    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "GetDaemonCapabilities");
        let mut answer = serde_json::to_value(DaemonCapabilities::default()).unwrap();
        answer["served_methods"] = serde_json::json!(["ListSessions"]);
        reply(&mut write, &request, answer).await;
        (lines, write)
    };
    let (capabilities, _conn) = tokio::join!(
        within(
            "the capabilities read to return",
            client.get_daemon_capabilities()
        ),
        server
    );
    capabilities.unwrap();

    assert!(!client.method_refused("ListSessions"));
    assert!(client.method_refused("ListSessionChildren"));
    assert!(client.method_refused("RotateSession"));
    assert!(!crate::served_methods::DaemonFeature::RotateSession.offered(&socket));
    crate::served_methods::forget_served_methods(&socket);
}

/// #1380: an answer with no list says nothing; what the client remembered from
/// method-not-found answers stays the only fallback.
#[tokio::test]
async fn a_capabilities_answer_without_served_methods_leaves_the_remembered_refusals() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket.clone());
    client.connect().await.unwrap();

    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        let answer = serde_json::to_value(DaemonCapabilities::default()).unwrap();
        reply(&mut write, &request, answer).await;
        let request = next_request(&mut lines).await;
        assert_eq!(request.method, "ListSessionChildren");
        let error = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request.id,
            "error": {"code": rsi_common::rpc::METHOD_NOT_FOUND, "message": "Method not found"},
        });
        write
            .write_all(format!("{error}\n").as_bytes())
            .await
            .unwrap();
        (lines, write)
    };
    let asked = async {
        within(
            "the capabilities read to return",
            client.get_daemon_capabilities(),
        )
        .await
        .unwrap();
        assert!(!client.method_refused("ListSessionChildren"));
        assert!(crate::served_methods::DaemonFeature::RotateSession.offered(client.socket_path()));
        let refused = within(
            "the child list to return",
            client.list_session_children(None),
        )
        .await;
        assert!(refused.is_err_and(|error| error.is_method_not_found()));
    };
    let (_, _conn) = tokio::join!(asked, server);
    assert!(client.method_refused("ListSessionChildren"));
    assert!(!client.method_refused("ListSessions"));
    forget_refused_methods(&socket);
}

/// #1380: a connection reopened after the daemon closed it may reach a
/// replaced daemon, so what the client remembered as refused is asked again.
#[tokio::test]
async fn a_reopened_connection_forgets_the_refused_methods() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket.clone()).with_idle_reopen_after(Duration::ZERO);
    client.connect().await.unwrap();
    let (_idle, _idle_write) = split(accept(&listener).await);
    remember_refused_method(&socket, "ListSessionChildren");
    assert!(client.method_refused("ListSessionChildren"));

    let server = async {
        let (mut lines, mut write) = split(accept(&listener).await);
        let request = next_request(&mut lines).await;
        reply(&mut write, &request, serde_json::json!([])).await;
        (lines, write)
    };
    let (projects, _conn) = tokio::join!(
        within("the project list to return", client.list_projects()),
        server
    );
    projects.unwrap();
    assert!(!client.method_refused("ListSessionChildren"));
}

/// #1380: a connection that stays open keeps what it learned.
#[tokio::test]
async fn an_open_connection_keeps_the_refused_methods() {
    let dir = crate::test_support::socket_tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut client = DaemonClient::new(socket.clone());
    client.connect().await.unwrap();
    let (mut lines, mut write) = split(accept(&listener).await);
    remember_refused_method(&socket, "ListSessionChildren");
    let server = async {
        let request = next_request(&mut lines).await;
        reply(&mut write, &request, serde_json::json!([])).await;
    };
    let (projects, ()) = tokio::join!(
        within("the project list to return", client.list_projects()),
        server
    );
    projects.unwrap();
    assert!(client.method_refused("ListSessionChildren"));
    forget_refused_methods(&socket);
}
