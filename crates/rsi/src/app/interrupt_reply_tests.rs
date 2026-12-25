//! The daemon's structured interrupt replies: what the operator reads, whether
//! the local pause is set, and that the session row is read again.

use crate::client::{DaemonClient, OperatorPauseLevel};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

/// What the stub daemon answers to the interrupt request.
enum Reply {
    Result(serde_json::Value),
    Error(serde_json::Value),
}

struct Run {
    methods: Vec<String>,
    toasts: Vec<String>,
    pause: Option<OperatorPauseLevel>,
}

fn error_reply(message: &str, data: serde_json::Value) -> Reply {
    Reply::Error(serde_json::json!({"code": -32602, "message": message, "data": data}))
}

/// Interrupt the first session of a one-session app against a stub socket
/// that answers the interrupt with `reply` and `GetSession` with the row the
/// app already holds; returns the methods the stub saw and what the app shows.
async fn interrupt(hard: bool, reply: Reply) -> Run {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let socket_path = directory.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.client = DaemonClient::new(socket_path);
    app.client.connect().await.expect("connect client");
    app.poll.connected = true;
    app.interrupt_now_confirmation = Some((session_id, std::time::Instant::now()));
    let row = serde_json::to_value(&app.sessions[&session_id].session).expect("session JSON");

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let served = seen.clone();
    let server = async move {
        let (stream, _) = listener.accept().await.expect("client");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.expect("request") {
            let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
            let method = request["method"].as_str().expect("method").to_owned();
            served.lock().expect("seen").push(method.clone());
            let mut response = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
            match (method.as_str(), &reply) {
                ("GetSession", _) => response["result"] = row.clone(),
                (_, Reply::Result(value)) => response["result"] = value.clone(),
                (_, Reply::Error(error)) => response["error"] = error.clone(),
            }
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("reply");
        }
    };
    tokio::select! {
        () = app.interrupt_session_by_id(session_id, hard) => {}
        () = server => unreachable!("the stub serves until the client leaves"),
    }
    let methods = seen.lock().expect("seen").clone();
    Run {
        methods,
        toasts: crate::app::app_test_helpers::notification_texts(&app),
        pause: app.operator_pauses.get(&session_id).copied(),
    }
}

fn short(id: Uuid) -> String {
    id.simple().to_string().chars().take(8).collect()
}

#[tokio::test]
async fn a_confirmed_soft_stop_sets_the_pause_and_reads_nothing_again() {
    let run = interrupt(false, Reply::Result(serde_json::Value::Null)).await;
    assert_eq!(run.methods, ["InterruptSession"]);
    assert_eq!(run.pause, Some(OperatorPauseLevel::Soft));
    assert!(run.toasts.is_empty(), "{:?}", run.toasts);
}

#[tokio::test]
async fn a_confirmed_hard_stop_sets_the_pause_and_reads_nothing_again() {
    let run = interrupt(true, Reply::Result(serde_json::json!({"cancelled": true}))).await;
    assert_eq!(run.methods, ["InterruptSessionNow"]);
    assert_eq!(run.pause, Some(OperatorPauseLevel::Hard));
    assert!(run.toasts.is_empty(), "{:?}", run.toasts);
}

#[tokio::test]
async fn a_gate_timeout_never_sets_the_pause_and_reads_the_session() {
    let data = serde_json::json!({
        "code": "interrupt_gate_timeout",
        "detail": "Interrupt timed out. The operator pause was not recorded",
        "pause_recorded": false,
        "targets": [],
    });
    let run = interrupt(
        false,
        error_reply("interrupt_gate_timeout: Interrupt timed out", data.clone()),
    )
    .await;
    assert_eq!(run.methods, ["InterruptSession", "GetSession"]);
    assert_eq!(run.pause, None);
    assert_eq!(
        run.toasts,
        [
            "Interrupt failed: Interrupt timed out. The operator pause was not recorded. The session may still be running."
        ]
    );

    let hard = interrupt(true, error_reply("interrupt_gate_timeout", data)).await;
    assert_eq!(hard.methods, ["InterruptSessionNow", "GetSession"]);
    assert_eq!(hard.pause, None);
}

#[tokio::test]
async fn an_unconfirmed_stop_with_a_recorded_pause_sets_it_and_never_claims_a_stop() {
    let session = Uuid::new_v4();
    let invocation = Uuid::new_v4();
    let data = serde_json::json!({
        "code": "provider_stop_unconfirmed",
        "detail": "Pause recorded. Stop unconfirmed",
        "pause_recorded": true,
        "targets": [{"session_id": session, "invocation_id": invocation,
            "state": "unknown", "reason": "Pause recorded. Stop unconfirmed"}],
    });
    let run = interrupt(
        false,
        error_reply("provider_stop_unconfirmed", data.clone()),
    )
    .await;
    assert_eq!(run.methods, ["InterruptSession", "GetSession"]);
    assert_eq!(run.pause, Some(OperatorPauseLevel::Soft));
    assert_eq!(
        run.toasts,
        [format!(
            "Stop NOT confirmed (pause recorded): Pause recorded. Stop unconfirmed. Targets: session {} (invocation {}) unknown.",
            short(session),
            short(invocation)
        )]
    );

    let hard = interrupt(true, error_reply("provider_stop_unconfirmed", data)).await;
    assert_eq!(hard.methods, ["InterruptSessionNow", "GetSession"]);
    assert_eq!(hard.pause, Some(OperatorPauseLevel::Hard));
}

#[tokio::test]
async fn an_unconfirmed_stop_with_a_pending_pause_write_leaves_the_local_pause_unset() {
    let data = serde_json::json!({
        "code": "provider_stop_unconfirmed",
        "detail": "Pause write still pending. Stop unconfirmed",
        "pause_recorded": null,
        "targets": [{"session_id": null, "invocation_id": null,
            "state": "unknown", "reason": "Pause write still pending. Stop unconfirmed"}],
    });
    let run = interrupt(false, error_reply("provider_stop_unconfirmed", data)).await;
    assert_eq!(run.methods, ["InterruptSession", "GetSession"]);
    assert_eq!(run.pause, None);
    assert_eq!(
        run.toasts,
        [
            "Stop NOT confirmed (pause not yet confirmed): Pause write still pending. Stop unconfirmed. Targets: session unknown unknown."
        ]
    );
    assert!(!run.toasts[0].contains("recorded)"), "{:?}", run.toasts);
}

#[tokio::test]
async fn a_preserved_startup_session_sets_the_pause_and_says_to_interrupt_to_recover() {
    let data = serde_json::json!({
        "code": "startup_recovery_preserved",
        "detail": "worker slice cgroup directory is unreadable",
        "pause_recorded": true,
    });
    let run = interrupt(false, error_reply("startup_recovery_preserved", data)).await;
    assert_eq!(run.methods, ["InterruptSession", "GetSession"]);
    assert_eq!(run.pause, Some(OperatorPauseLevel::Soft));
    assert_eq!(
        run.toasts,
        [
            "Held for recovery: worker slice cgroup directory is unreadable. Interrupt the session to recover it"
        ]
    );
}

#[tokio::test]
async fn any_other_interrupt_error_keeps_the_plain_line_and_reads_nothing_again() {
    let data = serde_json::json!({"code": "session_not_running",
        "detail": "no active turn", "pause_recorded": false});
    let run = interrupt(
        false,
        error_reply("session_not_running: no active turn", data),
    )
    .await;
    assert_eq!(run.methods, ["InterruptSession"]);
    assert_eq!(run.pause, None);
    assert_eq!(
        run.toasts,
        ["Interrupt failed: RPC error (-32602): session_not_running: no active turn"]
    );
}
