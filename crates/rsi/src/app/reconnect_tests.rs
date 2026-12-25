//! #5795: a send to a busy session survives a dead daemon connection and is
//! delivered once: every attempt of one draft carries the same message key.

use crate::client::DaemonClient;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

/// Read one request from the next connection; answer it when `answer`,
/// otherwise close the connection with the reply lost.
async fn serve_one(
    listener: &tokio::net::UnixListener,
    session_id: Uuid,
    answer: bool,
) -> serde_json::Value {
    let (stream, _) = listener.accept().await.expect("client");
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let line = lines.next_line().await.expect("request").expect("line");
    let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
    assert_eq!(request["method"], "QueueOperatorMessage");
    if answer {
        let response = serde_json::json!({
            "jsonrpc":"2.0","id":request["id"],
            "result": {
                "id":Uuid::new_v4(),"session_id":session_id,"content":"hello",
                "state":"queued","created_at":"2026-11-07T00:00:00.000000000Z",
                "updated_at":"2026-11-07T00:00:00.000000000Z","delivered_at":null
            }
        });
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("reply");
    }
    request["params"].clone()
}

#[tokio::test]
async fn a_resent_draft_reuses_its_message_key_across_lost_replies() {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .status = rsi_common::types::SessionStatus::Running;
    app.client = DaemonClient::new(socket_path.clone());
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;

    // The first attempt and the client's own resend both lose their reply:
    // the daemon may hold the message, so the send fails visibly and the
    // composer keeps the draft (`continue_session` returns false).
    let (sent, (first, resent)) = tokio::join!(app.continue_session(session_id, "hello"), async {
        let first = serve_one(&listener, session_id, false).await;
        let resent = serve_one(&listener, session_id, false).await;
        (first, resent)
    });
    assert!(!sent);
    assert!(!app.poll.connected, "the TUI shows the lost connection");

    // The bootstrap reconnects (to a restarted daemon: a new socket, so the
    // handshake the lost connection started cannot take these accepts); the
    // operator sends the same draft again.
    let socket_path = directory.path().join("restarted.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("reconnect client");
    app.poll.connected = true;
    let (sent, last) = tokio::join!(
        app.continue_session(session_id, "hello"),
        serve_one(&listener, session_id, true)
    );
    assert!(sent);

    let keys = [&first, &resent, &last].map(|params| params["idempotency_key"].clone());
    assert!(keys[0].is_string(), "{keys:?}");
    assert_eq!(keys[0], keys[1], "the client's resend keeps the key");
    assert_eq!(keys[0], keys[2], "the operator's resend keeps the key");
    assert_eq!(app.operator_messages[&session_id].len(), 1);
    assert!(app.unsent_queue_keys.is_empty());

    // Once delivered, sending the same text again is a new message.
    let (sent, other) = tokio::join!(
        app.continue_session(session_id, "hello"),
        serve_one(&listener, session_id, true)
    );
    assert!(sent);
    assert_ne!(other["idempotency_key"], keys[0]);
}

// #9439: `:pending` with a queued and a retired message keeps the queued ID in the one notice it shows.
#[tokio::test]
async fn pending_command_notice_keeps_the_pending_id_beside_a_retired_row() {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    let pending_id = Uuid::new_v4();
    let retired_id = Uuid::new_v4();
    let row = |id: Uuid, state: &str, retired: Option<&str>| {
        serde_json::json!({
            "id": id, "session_id": session_id, "content": "hello", "state": state,
            "created_at": "2026-11-07T00:00:00.000000000Z",
            "updated_at": "2026-11-07T00:00:00.000000000Z", "delivered_at": null,
            "undeliverable_reason": retired,
        })
    };
    let (shown, ()) = tokio::join!(app.continue_session(session_id, "/pending"), async {
        let (stream, _) = listener.accept().await.expect("client");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let line = lines.next_line().await.expect("request").expect("line");
        let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
        assert_eq!(request["method"], "ListOperatorMessages");
        let response = serde_json::json!({
            "jsonrpc":"2.0","id":request["id"],
            "result": [
                row(pending_id, "queued", None),
                row(retired_id, "undeliverable", Some("target_session_ended_no_successor")),
            ]
        });
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("reply");
    });
    assert!(shown);
    let texts: Vec<_> = app
        .notifications
        .iter()
        .map(|notification| notification.message.clone())
        .collect();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains(&format!("Pending {pending_id} (queued")),
        "{texts:?}"
    );
    assert!(
        texts[0].contains(&format!(
            "Undeliverable {retired_id} (target_session_ended_no_successor)"
        )),
        "{texts:?}"
    );
}

type SeenRequests = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

/// Serve every connection on `listener` for the rest of the test. A
/// ContinueSession or QueueOperatorMessage is recorded, and answered when the
/// next entry of `script` is `true` (a continue answers null, a queue send its
/// message row); otherwise its connection is closed with the reply lost. Any
/// other request (the bootstrap's own reads) is answered null and not recorded.
fn serve_script(
    listener: tokio::net::UnixListener,
    session_id: Uuid,
    script: Vec<bool>,
) -> (SeenRequests, tokio::task::JoinHandle<()>) {
    serve_steps(
        listener,
        session_id,
        script
            .into_iter()
            .map(|answer| if answer { Step::Answer } else { Step::Lose })
            .collect(),
    )
}

/// What the stub does with one recorded send.
#[derive(Clone)]
enum Step {
    /// Answer it.
    Answer,
    /// Close the connection with the reply lost.
    Lose,
    /// Answer with an error whose message is the given text (the daemon's
    /// refusal of a rotated key is `operator_key_invalid`).
    Refuse(&'static str),
    /// Make the socket file world-writable, then close the connection with the
    /// reply lost: the client's reopen then refuses the unsafe socket.
    ExposeSocketAndLose(std::path::PathBuf),
}

fn serve_steps(
    listener: tokio::net::UnixListener,
    session_id: Uuid,
    script: Vec<Step>,
) -> (SeenRequests, tokio::task::JoinHandle<()>) {
    let seen = SeenRequests::default();
    let recorded = seen.clone();
    let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("client");
            let (recorded, next, script) = (recorded.clone(), next.clone(), script.clone());
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value =
                        serde_json::from_str(&line).expect("request JSON");
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let result = match method.as_str() {
                        "QueueOperatorMessage" | "ContinueSession" => {
                            recorded.lock().unwrap().push(request.clone());
                            let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            match script.get(index).cloned().unwrap_or(Step::Answer) {
                                Step::Answer => {}
                                Step::Lose => return,
                                Step::ExposeSocketAndLose(path) => {
                                    use std::os::unix::fs::PermissionsExt;
                                    std::fs::set_permissions(
                                        path,
                                        std::fs::Permissions::from_mode(0o666),
                                    )
                                    .expect("expose the socket");
                                    return;
                                }
                                Step::Refuse(message) => {
                                    let refusal = serde_json::json!({
                                        "jsonrpc":"2.0","id":request["id"],
                                        "error":{"code":-32600,"message":message}
                                    });
                                    if writer
                                        .write_all(format!("{refusal}\n").as_bytes())
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                            }
                            if method == "ContinueSession" {
                                serde_json::Value::Null
                            } else {
                                serde_json::json!({
                                    "id":Uuid::new_v4(),"session_id":session_id,"content":"hello",
                                    "state":"queued","created_at":"2026-11-07T00:00:00.000000000Z",
                                    "updated_at":"2026-11-07T00:00:00.000000000Z","delivered_at":null
                                })
                            }
                        }
                        _ => serde_json::Value::Null,
                    };
                    let response =
                        serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                    if writer
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (seen, task)
}

fn methods_and_keys(seen: &SeenRequests) -> Vec<(String, String)> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|request| {
            (
                request["method"].as_str().unwrap_or_default().to_owned(),
                request["params"]["idempotency_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

async fn app_on(
    socket_path: std::path::PathBuf,
    status: rsi_common::types::SessionStatus,
) -> (crate::app::App, Uuid) {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .status = status;
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    (app, session_id)
}

/// A send whose reply is lost twice (the client's own resend included) fails
/// visibly and marks the connection lost. That starts the bootstrap, whose
/// handshake builds a NEW client; the test applies that handshake event
/// exactly as the event loop does (`App::apply_bootstrap_event`), so the
/// retry that follows runs on a client built and installed by production code.
async fn lose_the_reply_of(app: &mut crate::app::App, session_id: Uuid, text: &str) {
    assert!(!app.continue_session(session_id, text).await);
    assert!(!app.poll.connected, "the TUI shows the lost connection");
    reconnect_through_the_bootstrap(app).await;
}

async fn reconnect_through_the_bootstrap(app: &mut crate::app::App) {
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), app.bootstrap.recv())
            .await
            .expect("the handshake finishes")
            .expect("the bootstrap channel is open");
        let handshake = matches!(
            event,
            crate::app::bootstrap::BootstrapEvent::Handshake { .. }
        );
        app.apply_bootstrap_event(event);
        if handshake {
            break;
        }
    }
    assert!(app.poll.connected, "the handshake installed its client");
}

fn set_status(
    app: &mut crate::app::App,
    session_id: Uuid,
    status: rsi_common::types::SessionStatus,
) {
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .status = status;
}

#[tokio::test]
async fn a_continue_whose_reply_was_lost_resends_as_a_continue_when_the_row_shows_running() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    // The row now shows Running (the daemon did start the turn); the same text
    // is sent again on the client the handshake installed.
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen.iter().all(|(method, _)| method == "ContinueSession"),
        "{seen:?}"
    );
    assert!(!seen[0].1.is_empty());
    assert!(seen.iter().all(|(_, key)| *key == seen[0].1), "{seen:?}");
    assert!(
        app.operator_messages
            .get(&session_id)
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(
        app.unsent_continue_keys.len(),
        0,
        "the answer cleared the key"
    );
}

/// The other two statuses the busy rule queues for: the held key decides, so
/// neither turns the retry into a queued message under a new key.
#[tokio::test]
async fn a_continue_whose_reply_was_lost_resends_as_a_continue_when_the_row_shows_starting_or_waiting()
 {
    use rsi_common::types::SessionStatus::{Completed, Starting, WaitingApproval};
    for busy in [Starting, WaitingApproval] {
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("stub.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let (mut app, session_id) = app_on(socket_path, Completed).await;
        let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

        lose_the_reply_of(&mut app, session_id, "hello").await;
        set_status(&mut app, session_id, busy);
        assert!(app.continue_session(session_id, "hello").await, "{busy:?}");
        task.abort();

        let seen = methods_and_keys(&seen);
        assert_eq!(seen.len(), 3, "{busy:?}: {seen:?}");
        assert!(
            seen.iter().all(|(method, _)| method == "ContinueSession"),
            "{busy:?}: {seen:?}"
        );
        assert!(!seen[0].1.is_empty());
        assert!(
            seen.iter().all(|(_, key)| *key == seen[0].1),
            "{busy:?}: {seen:?}"
        );
        assert_eq!(app.unsent_continue_keys.len(), 0, "{busy:?}");
    }
}

#[tokio::test]
async fn a_queue_send_whose_reply_was_lost_resends_as_a_queue_send_when_the_row_went_idle() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Running).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    set_status(&mut app, session_id, Completed);
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen.iter()
            .all(|(method, _)| method == "QueueOperatorMessage"),
        "{seen:?}"
    );
    assert!(seen.iter().all(|(_, key)| *key == seen[0].1), "{seen:?}");
    assert_eq!(app.operator_messages[&session_id].len(), 1);
}

#[tokio::test]
async fn other_text_after_a_lost_continue_goes_by_the_row_status() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    // A different text is a different send: a running row queues it with a key
    // of its own, an idle row continues with a key of its own.
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "something else").await);
    set_status(&mut app, session_id, Completed);
    assert!(app.continue_session(session_id, "third text").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[2].0, "QueueOperatorMessage");
    assert_eq!(seen[3].0, "ContinueSession");
    assert_ne!(seen[2].1, seen[0].1, "{seen:?}");
    assert_ne!(seen[3].1, seen[0].1, "{seen:?}");
    assert_ne!(seen[3].1, seen[2].1, "{seen:?}");
}

const EARLIER_SEND_LINE: &str =
    "An earlier send of this message may have arrived; check the transcript";

fn earlier_send_lines(app: &crate::app::App) -> usize {
    crate::app::app_test_helpers::notification_texts(app)
        .iter()
        .filter(|text| text.as_str() == EARLIER_SEND_LINE)
        .count()
}

/// The text of the toast the footer shows now: the newest active notice at
/// Medium priority or above, the rule `ui::active_transient_notification`
/// draws by (it reads the same id).
fn active_toast_text(app: &crate::app::App) -> Option<String> {
    let id = app.active_transient_notification_id()?;
    app.notifications
        .iter()
        .find(|notification| notification.id == id)
        .map(|notification| notification.message.clone())
}

fn sessions_of(seen: &SeenRequests) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|request| {
            request["params"]["session_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// B2: the kept key is per session. A's send is lost, then a different send
/// goes to B and is answered; A's unchanged retry still travels under A's
/// original key, as a ContinueSession.
#[tokio::test]
async fn a_send_to_another_session_does_not_drop_the_kept_key() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, a) = app_on(socket_path, Completed).await;
    let b = Uuid::new_v4();
    let mut state = app.sessions[&a].clone();
    state.session.id = b;
    app.sessions.insert(b, state);
    let (seen, task) = serve_script(listener, a, vec![false, false, true, true]);

    lose_the_reply_of(&mut app, a, "hello").await;
    assert!(app.unsent_continue_keys.matches(a, "hello"));
    assert!(app.continue_session(b, "other session").await);
    assert!(
        app.unsent_continue_keys.matches(a, "hello"),
        "B's answered send leaves A's key"
    );
    assert!(!app.unsent_continue_keys.matches(b, "other session"));
    assert!(app.continue_session(a, "hello").await);
    task.abort();

    let sent = methods_and_keys(&seen);
    let sessions = sessions_of(&seen);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(
        sent.iter().all(|(method, _)| method == "ContinueSession"),
        "{sent:?}"
    );
    assert_eq!(sessions[2], b.to_string());
    assert_eq!(sessions[3], a.to_string());
    assert_eq!(sent[0].1, sent[1].1, "the client's own resend");
    assert_eq!(sent[3].1, sent[0].1, "A's retry kept A's original key");
    assert_ne!(sent[2].1, sent[0].1, "B has a key of its own");
    assert_eq!(app.unsent_continue_keys.len(), 0, "answers cleared both");
}

/// Another text for a session that holds a kept key takes a new key and
/// replaces the old one; the old text's retry then has no key left.
#[tokio::test]
async fn another_text_while_a_key_is_held_takes_a_new_key() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    assert!(app.unsent_continue_keys.differs(session_id, "edited"));
    assert!(app.continue_session(session_id, "edited").await);
    task.abort();

    let sent = methods_and_keys(&seen);
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_ne!(sent[2].1, sent[0].1, "{sent:?}");
    assert!(!app.unsent_continue_keys.matches(session_id, "hello"));
}

#[tokio::test]
async fn an_edited_resend_after_a_lost_continue_says_the_earlier_send_may_have_arrived() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    assert_eq!(earlier_send_lines(&app), 0, "the first send says nothing");
    assert!(app.continue_session(session_id, "hello, edited").await);
    task.abort();

    assert_eq!(earlier_send_lines(&app), 1);
    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].0, "ContinueSession");
    assert_ne!(seen[2].1, seen[0].1, "the edited text takes a new key");
    // The send itself went out and was answered; the line is not an error.
    assert!(
        !crate::app::app_test_helpers::notification_texts(&app)
            .iter()
            .any(|text| text.starts_with("Continue failed") && text.contains("edited"))
    );
}

#[tokio::test]
async fn an_edited_send_queued_after_a_lost_continue_says_it_too() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "hello, edited").await);
    task.abort();

    assert_eq!(earlier_send_lines(&app), 1);
    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].0, "QueueOperatorMessage");
    assert_ne!(seen[2].1, seen[0].1, "{seen:?}");
    // The warning is the toast on screen, not shadowed by the later
    // "Message queued" notice; the queue notice is still in the list.
    assert_eq!(
        active_toast_text(&app).as_deref(),
        Some(EARLIER_SEND_LINE),
        "{:?}",
        crate::app::app_test_helpers::notification_texts(&app)
    );
    assert!(
        crate::app::app_test_helpers::notification_texts(&app)
            .iter()
            .any(|text| text.starts_with("Message queued;"))
    );
}

/// A queued edited resend that the daemon answered ends the held continue key:
/// the warning was shown once, and the next queued send does not repeat it.
#[tokio::test]
async fn an_answered_queued_edited_send_clears_the_held_continue_key_and_the_warning_is_not_repeated()
 {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (_seen, task) = serve_script(listener, session_id, vec![false, false, true, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    assert!(app.unsent_continue_keys.matches(session_id, "hello"));
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "hello, edited").await);
    assert_eq!(earlier_send_lines(&app), 1);
    assert_eq!(
        app.unsent_continue_keys.len(),
        0,
        "the answered queue send cleared the held continue key"
    );

    assert!(app.continue_session(session_id, "a third text").await);
    task.abort();
    assert_eq!(
        earlier_send_lines(&app),
        1,
        "the later queued send does not warn again"
    );
}

/// The stale key must not route the original text back to ContinueSession while
/// the session is still running: after the queued edit was answered, the same
/// text as the lost continue is a fresh send and queues like any other.
#[tokio::test]
async fn the_original_text_after_an_answered_queued_edit_queues_instead_of_reusing_the_stale_key() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "hello, edited").await);
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[2].0, "QueueOperatorMessage");
    assert_eq!(seen[3].0, "QueueOperatorMessage", "{seen:?}");
    assert_ne!(seen[3].1, seen[0].1, "not the stale continue key: {seen:?}");
}

/// A ninth session's normal, answered continue must not evict the oldest of
/// the eight keys other sessions hold for sends whose outcome is unknown.
#[tokio::test]
async fn an_answered_continue_from_a_ninth_session_keeps_all_eight_held_keys() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, ninth) = app_on(socket_path, Completed).await;
    let (_seen, task) = serve_script(listener, ninth, vec![true]);
    let held: Vec<Uuid> = (0..crate::app::unsent_continue_keys::MAX_KEPT)
        .map(|_| Uuid::new_v4())
        .collect();
    for session in &held {
        app.unsent_continue_keys
            .keep(*session, "lost", Uuid::new_v4());
    }

    assert!(app.continue_session(ninth, "an answered send").await);
    task.abort();

    assert!(
        held.iter()
            .all(|session| app.unsent_continue_keys.matches(*session, "lost")),
        "the oldest held key survived the ninth session's answered send"
    );
    assert_eq!(
        app.unsent_continue_keys.len(),
        crate::app::unsent_continue_keys::MAX_KEPT
    );
}

#[tokio::test]
async fn a_queued_send_with_no_earlier_key_shows_the_queue_notice_as_the_toast() {
    use rsi_common::types::SessionStatus::Running;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Running).await;
    let (_seen, task) = serve_script(listener, session_id, vec![true]);

    assert!(app.continue_session(session_id, "queue me").await);
    task.abort();

    assert!(
        active_toast_text(&app)
            .as_deref()
            .is_some_and(|text| text.starts_with("Message queued;"))
    );
}

#[tokio::test]
async fn an_unchanged_resend_after_a_lost_continue_says_nothing_and_reuses_the_key() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    lose_the_reply_of(&mut app, session_id, "hello").await;
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    assert_eq!(earlier_send_lines(&app), 0);
    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen.iter().all(|(_, key)| *key == seen[0].1), "{seen:?}");
}

#[tokio::test]
async fn a_fresh_send_with_no_pending_key_says_nothing() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (_seen, task) = serve_script(listener, session_id, vec![true, true, true]);

    assert!(app.continue_session(session_id, "first").await);
    // An answered send leaves no key behind: the next, different text is fresh.
    assert!(app.continue_session(session_id, "second").await);
    set_status(&mut app, session_id, Running);
    assert!(app.continue_session(session_id, "third").await);
    task.abort();

    assert_eq!(earlier_send_lines(&app), 0);
}

/// The daemon answered a retry with its refusal of a rotated operator key. The
/// client reports it as `OperatorKey` (it never reaches the App as an RPC
/// error), which drops the connection and sends nothing again; whether the
/// refused send had been applied is not known, so the held key stays and the
/// retry after the reconnect carries it.
#[tokio::test]
async fn a_held_continue_key_survives_an_operator_key_refusal_and_the_retry_reuses_it() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_steps(
        listener,
        session_id,
        vec![
            Step::Lose,
            Step::Lose,
            Step::Refuse("operator_key_invalid"),
            Step::Answer,
        ],
    );

    lose_the_reply_of(&mut app, session_id, "hello").await;
    assert!(app.unsent_continue_keys.matches(session_id, "hello"));
    assert!(!app.continue_session(session_id, "hello").await);
    assert!(!app.poll.connected, "the refusal starts the reconnect");
    assert!(
        app.unsent_continue_keys.matches(session_id, "hello"),
        "the refusal did not answer the earlier send: its key is still held"
    );
    reconnect_through_the_bootstrap(&mut app).await;
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert!(
        seen.iter().all(|(method, _)| method == "ContinueSession"),
        "{seen:?}"
    );
    assert!(!seen[0].1.is_empty());
    assert!(seen.iter().all(|(_, key)| *key == seen[0].1), "{seen:?}");
    assert_eq!(app.unsent_continue_keys.len(), 0, "the answer cleared it");
}

/// A reopen after a lost reply refuses the socket (it became unsafe between the
/// two attempts). The first attempt was written, so the key stays held and the
/// retry after the reconnect carries it.
#[tokio::test]
async fn a_held_continue_key_survives_an_operator_socket_failure_and_the_retry_reuses_it() {
    use rsi_common::types::SessionStatus::Completed;
    use std::os::unix::fs::PermissionsExt;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join(rsi_common::identity::SOCKET_FILENAME);
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let private = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(&socket_path, private.clone()).expect("socket mode");
    let key = directory.path().join("daemon.operator-key");
    std::fs::write(&key, [1; 32]).expect("operator key");
    std::fs::set_permissions(&key, private.clone()).expect("key mode");
    let (mut app, session_id) = app_on(socket_path.clone(), Completed).await;
    app.client = DaemonClient::for_test_daemon(directory.path());
    app.client.connect().await.expect("connect with the key");
    let (seen, task) = serve_steps(
        listener,
        session_id,
        vec![Step::ExposeSocketAndLose(socket_path.clone()), Step::Answer],
    );

    assert!(!app.continue_session(session_id, "hello").await);
    assert!(
        !app.poll.connected,
        "the socket failure starts the reconnect"
    );
    assert!(
        app.unsent_continue_keys.matches(session_id, "hello"),
        "the first attempt was written: its key is still held"
    );
    std::fs::set_permissions(&socket_path, private).expect("socket mode");
    reconnect_through_the_bootstrap(&mut app).await;
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(!seen[0].1.is_empty());
    assert_eq!(seen[0].1, seen[1].1, "{seen:?}");
    assert_eq!(app.unsent_continue_keys.len(), 0, "the answer cleared it");
}

/// An edited queued send the daemon refused accepted nothing, so it says
/// nothing about the earlier continue whose reply was lost: its key stays
/// held, and going back to the original text retries that continue under it.
#[tokio::test]
async fn a_refused_queued_edit_keeps_the_held_continue_key_and_reverting_retries_it() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;
    let (seen, task) = serve_steps(
        listener,
        session_id,
        vec![
            Step::Lose,
            Step::Lose,
            Step::Refuse("the queue is full"),
            Step::Answer,
        ],
    );

    lose_the_reply_of(&mut app, session_id, "hello").await;
    set_status(&mut app, session_id, Running);
    assert!(!app.continue_session(session_id, "hello, edited").await);
    assert!(
        app.unsent_continue_keys.matches(session_id, "hello"),
        "the refused queue send did not answer the earlier continue"
    );
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[2].0, "QueueOperatorMessage", "{seen:?}");
    assert_eq!(seen[3].0, "ContinueSession", "{seen:?}");
    assert_eq!(
        seen[3].1, seen[0].1,
        "the retry reuses the held key: {seen:?}"
    );
    assert_eq!(app.unsent_continue_keys.len(), 0, "the answer cleared it");
}

// The kept keys outlive the terminal: a new App over the same state directory
// reads them back from the state file, as any start does.

const HELLO_SHA256: &str =
    "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn kept_in_the_state_file() -> Vec<crate::state::unconfirmed_sends::UnconfirmedSend> {
    crate::state::unconfirmed_sends::load(chrono::Utc::now())
}

fn state_file_text() -> String {
    std::fs::read_to_string(crate::state::unconfirmed_sends::path()).expect("the state file")
}

/// The terminal started again: a new App, which reads the state files as any
/// start does, on the same daemon socket, with `session_id` in its list in
/// `status`.
async fn app_started_again_on(
    socket_path: std::path::PathBuf,
    session_id: Uuid,
    status: rsi_common::types::SessionStatus,
) -> crate::app::App {
    let (mut app, placeholder) = app_on(socket_path, status).await;
    let mut state = app.sessions.remove(&placeholder).expect("session");
    state.session.id = session_id;
    app.sessions.insert(session_id, state);
    app
}

#[tokio::test]
async fn an_unchanged_continue_after_the_terminal_is_started_again_travels_under_its_first_key() {
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path.clone(), Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    assert!(!app.continue_session(session_id, "hello").await);
    let kept = kept_in_the_state_file();
    assert_eq!(kept.len(), 1, "{kept:?}");
    drop(app);

    // The row shows Running by now. The kept key decides the way, not the row.
    let mut app = app_started_again_on(socket_path, session_id, Running).await;
    assert!(app.unsent_continue_keys.matches(session_id, "hello"));
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen.iter().all(|(method, _)| method == "ContinueSession"),
        "{seen:?}"
    );
    assert!(!seen[0].1.is_empty());
    assert!(
        seen.iter().all(|(_, key)| *key == seen[0].1),
        "the same key before and after the restart: {seen:?}"
    );
    assert_eq!(kept[0].idempotency_key.to_string(), seen[0].1);
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        ["Session resuming..."]
    );
    assert_eq!(app.unsent_continue_keys.len(), 0);
    assert!(
        kept_in_the_state_file().is_empty(),
        "the answer took the entry out of the file"
    );
}

#[tokio::test]
async fn an_unchanged_queued_send_after_the_terminal_is_started_again_travels_under_its_first_key()
{
    use rsi_common::types::SessionStatus::{Completed, Running};
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path.clone(), Running).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    assert!(!app.continue_session(session_id, "hello").await);
    let kept = kept_in_the_state_file();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        kept[0].way,
        crate::state::unconfirmed_sends::SendWay::Queue,
        "{kept:?}"
    );
    drop(app);

    // The row went idle. An idle row would continue; the kept key says the
    // text went out as a queued message.
    let mut app = app_started_again_on(socket_path, session_id, Completed).await;
    assert_eq!(app.unsent_queue_keys.len(), 1);
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen.iter()
            .all(|(method, _)| method == "QueueOperatorMessage"),
        "{seen:?}"
    );
    assert!(!seen[0].1.is_empty());
    assert!(
        seen.iter().all(|(_, key)| *key == seen[0].1),
        "the same key before and after the restart: {seen:?}"
    );
    assert_eq!(kept[0].idempotency_key.to_string(), seen[0].1);
    assert_eq!(app.operator_messages[&session_id].len(), 1);
    let texts = crate::app::app_test_helpers::notification_texts(&app);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].starts_with("Message queued;"), "{texts:?}");
    assert!(app.unsent_queue_keys.is_empty());
    assert!(
        kept_in_the_state_file().is_empty(),
        "the answer took the entry out of the file"
    );
}

#[tokio::test]
async fn a_changed_text_after_the_terminal_is_started_again_takes_a_new_key_and_says_so() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path.clone(), Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    assert!(!app.continue_session(session_id, "hello").await);
    drop(app);

    let mut app = app_started_again_on(socket_path, session_id, Completed).await;
    assert!(
        app.unsent_continue_keys
            .differs(session_id, "hello, edited")
    );
    assert!(app.continue_session(session_id, "hello, edited").await);
    task.abort();

    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [EARLIER_SEND_LINE, "Session resuming..."]
    );
    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].0, "ContinueSession");
    assert!(!seen[2].1.is_empty());
    assert_ne!(seen[2].1, seen[0].1, "the edited text takes a new key");
    assert!(kept_in_the_state_file().is_empty());
}

#[tokio::test]
async fn a_kept_key_past_its_ten_minutes_is_not_used_when_the_terminal_is_started_again() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path.clone(), Completed).await;
    let (seen, task) = serve_script(listener, session_id, vec![false, false, true]);

    assert!(!app.continue_session(session_id, "hello").await);
    drop(app);

    // Nine minutes after the send a start still reads the key.
    let now = chrono::Utc::now();
    let (continues, _) =
        super::unsent_continue_keys::kept_before_this_start(now + chrono::Duration::minutes(9));
    assert!(continues.matches(session_id, "hello"));

    // A start eleven minutes after the send reads none: the unchanged text
    // is a new send, and no line speaks of an earlier one.
    let mut app = app_started_again_on(socket_path, session_id, Completed).await;
    let (continues, queued) =
        super::unsent_continue_keys::kept_before_this_start(now + chrono::Duration::minutes(11));
    assert_eq!(continues.len(), 0);
    assert!(queued.is_empty());
    app.unsent_continue_keys = continues;
    app.unsent_queue_keys = queued;
    assert!(app.continue_session(session_id, "hello").await);
    task.abort();

    let seen = methods_and_keys(&seen);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].0, "ContinueSession");
    assert!(!seen[2].1.is_empty());
    assert_ne!(seen[2].1, seen[0].1, "{seen:?}");
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        ["Session resuming..."]
    );
}

#[tokio::test]
async fn the_key_is_in_the_state_file_before_the_send_goes_out_with_the_digest_and_not_the_text() {
    use rsi_common::types::SessionStatus::Completed;
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("stub.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let (mut app, session_id) = app_on(socket_path, Completed).await;

    // The stub reads the state file when the request arrives, then answers.
    let (sent, (request, kept, file)) =
        tokio::join!(app.continue_session(session_id, "hello"), async {
            let (stream, _) = listener.accept().await.expect("client");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines.next_line().await.expect("request").expect("line");
            let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
            let kept = kept_in_the_state_file();
            let file = state_file_text();
            let response = serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":null});
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("reply");
            (request, kept, file)
        });

    assert!(sent);
    assert_eq!(request["method"], "ContinueSession");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].session_id, session_id);
    assert_eq!(
        Some(kept[0].idempotency_key.to_string().as_str()),
        request["params"]["idempotency_key"].as_str()
    );
    assert_eq!(
        kept[0].way,
        crate::state::unconfirmed_sends::SendWay::Continue
    );
    let left = kept[0].expires_at - chrono::Utc::now();
    assert!(
        left > chrono::Duration::minutes(9) && left <= chrono::Duration::minutes(10),
        "the entry runs out ten minutes after the send: {left:?}"
    );
    assert!(file.contains(HELLO_SHA256), "{file}");
    assert_eq!(
        file.matches("hello").count(),
        0,
        "the text is not in the file: {file}"
    );

    // The daemon answered: the entry left the file, which stays private.
    assert!(kept_in_the_state_file().is_empty());
    assert!(state_file_text().contains("\"sends\": []"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(crate::state::unconfirmed_sends::path())
            .expect("the state file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_state_file_that_is_not_the_terminals_own_is_not_read_at_start_and_the_next_send_replaces_it()
 {
    use rsi_common::types::SessionStatus::Completed;
    let session = Uuid::new_v4();
    let with_a_command = format!(
        "{{\"version\":1,\"sends\":[{{\"session_id\":\"{session}\",\"text_sha256\":\"{HELLO_SHA256}\",\
         \"idempotency_key\":\"{}\",\"way\":\"continue\",\"expires_at\":\"{}\",\
         \"command\":\"touch /tmp/x\"}}]}}",
        Uuid::new_v4(),
        (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339()
    );
    for broken in ["not json at all", "", with_a_command.as_str()] {
        let path = crate::state::unconfirmed_sends::path();
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
        std::fs::write(&path, broken).expect("the file");

        // The terminal starts, and holds no key from that file.
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("stub.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let mut app = app_started_again_on(socket_path, session, Completed).await;
        assert_eq!(app.unsent_continue_keys.len(), 0, "{broken:?}");
        assert!(app.unsent_queue_keys.is_empty(), "{broken:?}");
        assert!(kept_in_the_state_file().is_empty(), "{broken:?}");

        // The next send whose answer is lost writes the file anew.
        let (seen, task) = serve_script(listener, session, vec![false, false]);
        assert!(!app.continue_session(session, "hello").await);
        task.abort();
        let kept = kept_in_the_state_file();
        assert_eq!(kept.len(), 1, "{broken:?}: {kept:?}");
        assert_eq!(
            kept[0].idempotency_key.to_string(),
            methods_and_keys(&seen)[0].1,
            "{broken:?}"
        );
        assert_eq!(
            state_file_text().matches("command").count(),
            0,
            "{broken:?}"
        );
    }
}
