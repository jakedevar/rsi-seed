//! A queued send says what the daemon's answer says about the message, and a
//! replayed answer merges into its row instead of adding another.

use crate::client::DaemonClient;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

fn message_row(
    id: Uuid,
    session_id: Uuid,
    state: &str,
    hold: Option<&str>,
    retired: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "session_id": session_id, "content": "hello", "state": state,
        "created_at": "2026-11-07T00:00:00.000000000Z",
        "updated_at": "2026-11-07T00:00:00.000000000Z", "delivered_at": null,
        "hold_reason": hold, "undeliverable_reason": retired,
    })
}

/// An app with one running session whose queued sends are answered, in order,
/// with `answers` (the last one again for any send after them).
async fn app_with_answers(
    answers: Vec<serde_json::Value>,
) -> (
    crate::app::App,
    Uuid,
    impl std::future::Future<Output = ()>,
    tempfile::TempDir,
) {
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
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    let server = async move {
        let (stream, _) = listener.accept().await.expect("client");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let mut served = 0usize;
        while let Some(line) = lines.next_line().await.expect("request") {
            let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
            assert_eq!(request["method"], "QueueOperatorMessage");
            let answer = answers[served.min(answers.len() - 1)].clone();
            served += 1;
            let response = serde_json::json!({
                "jsonrpc": "2.0", "id": request["id"], "result": answer,
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("reply");
        }
    };
    (app, session_id, server, directory)
}

fn queued_toast(app: &crate::app::App) -> Option<String> {
    let id = app.active_transient_notification_id()?;
    app.notifications
        .iter()
        .find(|notification| notification.id == id)
        .map(|notification| notification.message.clone())
}

/// Send "hello" once; the toast it leaves and the rows now held.
async fn queue_once(
    state: &str,
    hold: Option<&str>,
    retired: Option<&str>,
) -> (Option<String>, Vec<String>) {
    let session = Uuid::new_v4();
    let row = message_row(Uuid::new_v4(), session, state, hold, retired);
    let (mut app, session_id, server, _directory) = app_with_answers(vec![row]).await;
    let sent = tokio::select! {
        sent = app.continue_session(session_id, "hello") => sent,
        () = server => unreachable!("the stub serves until the client leaves"),
    };
    assert!(sent, "{state}: the daemon accepted the queued send");
    let rows = app.operator_messages[&session_id]
        .iter()
        .map(|row| row.state.clone())
        .collect();
    (queued_toast(&app), rows)
}

#[tokio::test]
async fn a_fresh_queued_send_says_not_yet_delivered() {
    let (toast, rows) = queue_once("queued", None, None).await;
    assert_eq!(
        toast.as_deref(),
        Some(
            "Message queued; not yet delivered. The daemon hands it to the agent at its next tool boundary (or next turn)"
        )
    );
    assert_eq!(rows, ["queued"]);
}

#[tokio::test]
async fn a_queued_send_says_what_the_returned_state_says() {
    let cases = [
        (
            "queued",
            Some("redirect_successor_pending"),
            None,
            "Message queued but held: redirect_successor_pending; it is not delivered until the hold clears",
        ),
        (
            "dispatching",
            None,
            None,
            "Message is being handed to the agent; delivery not yet confirmed",
        ),
        (
            "effect_possible",
            None,
            None,
            "Message may have reached the agent; delivery not confirmed",
        ),
        (
            "uncertain",
            None,
            None,
            "Message delivery uncertain; check the transcript before sending it again",
        ),
        ("delivered", None, None, "Message already delivered"),
        (
            "withdrawn",
            None,
            None,
            "Message was withdrawn; it will not be delivered",
        ),
        (
            "undeliverable",
            None,
            Some("target_session_ended_no_successor"),
            "Message undeliverable (target_session_ended_no_successor); it was not delivered",
        ),
        (
            "mystery",
            None,
            None,
            "Message mystery; delivery not confirmed",
        ),
    ];
    for (state, hold, retired, expected) in cases {
        let (toast, rows) = queue_once(state, hold, retired).await;
        assert_eq!(toast.as_deref(), Some(expected), "{state}");
        assert_eq!(rows, [state], "{state}");
    }
}

#[tokio::test]
async fn a_replayed_answer_with_the_same_id_leaves_one_row_in_its_new_state() {
    let session = Uuid::new_v4();
    let id = Uuid::new_v4();
    let (mut app, session_id, server, _directory) = app_with_answers(vec![
        message_row(id, session, "queued", None, None),
        message_row(id, session, "delivered", None, None),
    ])
    .await;
    let (first, second) = tokio::select! {
        sent = async {
            let first = app.continue_session(session_id, "hello").await;
            let rows = app.operator_messages[&session_id].len();
            let second = app.continue_session(session_id, "hello").await;
            ((first, rows), second)
        } => sent,
        () = server => unreachable!("the stub serves until the client leaves"),
    };
    assert_eq!(first, (true, 1));
    assert!(second);
    let rows = &app.operator_messages[&session_id];
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].state, "delivered");
    assert_eq!(
        queued_toast(&app).as_deref(),
        Some("Message already delivered")
    );
    assert_eq!(
        crate::app::app_test_helpers::notification_texts(&app),
        [
            "Message queued; not yet delivered. The daemon hands it to the agent at its next tool boundary (or next turn)",
            "Message already delivered",
        ],
        "the queued line is longer than a bar holds, so the next notice does not take its place"
    );
}

#[tokio::test]
async fn a_queued_answer_with_another_id_adds_a_row() {
    let session = Uuid::new_v4();
    let (mut app, session_id, server, _directory) = app_with_answers(vec![
        message_row(Uuid::new_v4(), session, "queued", None, None),
        message_row(Uuid::new_v4(), session, "queued", None, None),
    ])
    .await;
    tokio::select! {
        () = async {
            assert!(app.continue_session(session_id, "hello").await);
            assert!(app.continue_session(session_id, "hello").await);
        } => {}
        () = server => unreachable!("the stub serves until the client leaves"),
    }
    assert_eq!(app.operator_messages[&session_id].len(), 2);
}
