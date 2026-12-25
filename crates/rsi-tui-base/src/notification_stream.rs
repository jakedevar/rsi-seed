//! Background push notification stream from daemon.
//!
//! Opens a second Unix socket connection, sends a `Subscribe` RPC,
//! then reads `BusEvent` JSON lines and forwards them via an mpsc channel.
//! Any loss is reported once to the main event loop; the shared bootstrap
//! coordinator is the sole reconnect owner.

use crate::client::{CONNECT_TIMEOUT, connect_for_home};
use rsi_common::rpc::{BusEvent, RpcRequest};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Handle to the background push notification task.
pub struct NotificationStream {
    rx: mpsc::UnboundedReceiver<NotificationStreamEvent>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Debug)]
pub enum NotificationStreamEvent {
    Bus(BusEvent),
    Lost(NotificationStreamLoss),
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotificationStreamLoss {
    Connect(String),
    Subscribe(String),
    /// The daemon answered `Subscribe` with an error or a "no": the stream
    /// will never deliver, and the terminal falls back to polling.
    Refused(String),
    EstablishedEof,
    EstablishedRead(String),
}

impl NotificationStreamLoss {
    pub fn message(self) -> String {
        match self {
            Self::Connect(error) => format!("daemon notification stream connect failed: {error}"),
            Self::Subscribe(error) => {
                format!("daemon notification stream subscribe failed: {error}")
            }
            Self::Refused(reason) => {
                format!("daemon notification stream refused: {reason}")
            }
            Self::EstablishedEof => "daemon notification stream closed".to_string(),
            Self::EstablishedRead(error) => {
                format!("daemon notification stream read failed: {error}")
            }
        }
    }
}

impl NotificationStream {
    /// Spawn a background task that connects to the daemon and streams push events.
    pub fn spawn(socket_path: &Path) -> Self {
        Self::spawn_for_home(socket_path, crate::client::operator_home(socket_path))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_daemon(client: &crate::client::DaemonClient) -> Self {
        Self::spawn_for_home(client.socket_path(), client.test_operator_home())
    }

    fn spawn_for_home(socket_path: &Path, operator_home: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let path = socket_path.to_path_buf();

        tokio::spawn(async move {
            run_stream(path, operator_home.as_deref(), tx, shutdown_rx).await;
        });

        Self {
            rx,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    /// Receive the next push event. Returns None if the stream is closed.
    pub async fn recv(&mut self) -> Option<NotificationStreamEvent> {
        self.rx.recv().await
    }
}

impl Drop for NotificationStream {
    fn drop(&mut self) {
        // Signal background task to shut down
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Background task: connect once, subscribe, and stream events. Transport loss
/// is handed to the main task exactly once so bootstrap owns reconnection.
async fn run_stream(
    socket_path: PathBuf,
    operator_home: Option<&Path>,
    tx: mpsc::UnboundedSender<NotificationStreamEvent>,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) {
    let outcome = connect_and_stream(&socket_path, operator_home, &tx, &mut shutdown_rx).await;
    if let StreamResult::Lost(loss) = outcome {
        let _ = tx.send(NotificationStreamEvent::Lost(loss));
    }
}

enum StreamResult {
    /// Clean shutdown requested
    Shutdown,
    /// Connection or established stream lost — report to bootstrap once.
    Lost(NotificationStreamLoss),
}

async fn connect_and_stream(
    socket_path: &Path,
    operator_home: Option<&Path>,
    tx: &mpsc::UnboundedSender<NotificationStreamEvent>,
    shutdown_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> StreamResult {
    // Connect
    let stream = match connect_for_home(socket_path, CONNECT_TIMEOUT, operator_home).await {
        Ok(s) => s,
        Err(error) => {
            return StreamResult::Lost(NotificationStreamLoss::Connect(error.to_string()));
        }
    };

    let (reader, mut writer) = stream.into_split();

    // Send Subscribe RPC
    let mut request = RpcRequest::new("Subscribe", serde_json::json!({}));
    request.operator_key = match operator_home
        .map(rsi_common::rpc::read_operator_key)
        .transpose()
    {
        Ok(key) => key,
        Err(error) => {
            return StreamResult::Lost(NotificationStreamLoss::Connect(error.to_string()));
        }
    };
    let json = match serde_json::to_string(&request) {
        Ok(j) => j,
        Err(error) => {
            return StreamResult::Lost(NotificationStreamLoss::Subscribe(error.to_string()));
        }
    };
    if let Err(error) = writer.write_all(format!("{}\n", json).as_bytes()).await {
        return StreamResult::Lost(NotificationStreamLoss::Subscribe(error.to_string()));
    }

    let mut lines = BufReader::new(reader).lines();

    // Read ack response
    let ack_line = tokio::select! {
        result = lines.next_line() => result,
        _ = &mut *shutdown_rx => return StreamResult::Shutdown,
    };
    match ack_line {
        Ok(Some(ack)) => {
            if let Some(loss) = subscribe_refusal(&ack) {
                return StreamResult::Lost(loss);
            }
        }
        Ok(None) => {
            return StreamResult::Lost(NotificationStreamLoss::Subscribe(
                "connection closed before acknowledgement".to_string(),
            ));
        }
        Err(error) => {
            return StreamResult::Lost(NotificationStreamLoss::Subscribe(error.to_string()));
        }
    }

    // Stream events
    loop {
        let line_result = tokio::select! {
            result = lines.next_line() => result,
            _ = &mut *shutdown_rx => return StreamResult::Shutdown,
        };

        match line_result {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<BusEvent>(&line) {
                    if tx.send(NotificationStreamEvent::Bus(event)).is_err() {
                        return StreamResult::Shutdown;
                    }
                }
            }
            Ok(None) => return StreamResult::Lost(NotificationStreamLoss::EstablishedEof),
            Err(error) => {
                return StreamResult::Lost(NotificationStreamLoss::EstablishedRead(
                    error.to_string(),
                ));
            }
        }
    }
}

/// The reason the daemon's answer to `Subscribe` is a refusal: an error
/// object (the one line for an unserved method, else the code and message),
/// or a result that says `ok: false`. Any other answer is an acknowledgement.
fn subscribe_refusal(ack: &str) -> Option<NotificationStreamLoss> {
    let value: serde_json::Value = serde_json::from_str(ack).ok()?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let code = error.get("code").and_then(serde_json::Value::as_i64);
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no message");
        // A restarted daemon still supports push. Reconnect to reread its key.
        if crate::client::is_operator_key_refusal(message) {
            return Some(NotificationStreamLoss::Subscribe(
                "operator authentication failed".into(),
            ));
        }
        return Some(NotificationStreamLoss::Refused(match code {
            Some(code) if code == i64::from(rsi_common::rpc::METHOD_NOT_FOUND) => {
                crate::client::unsupported_feature_line("Subscribe")
            }
            Some(code) => format!("RPC error ({code}): {message}"),
            None => message.to_string(),
        }));
    }
    let said_no = value
        .get("result")
        .and_then(|result| result.get("ok"))
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    said_no.then(|| NotificationStreamLoss::Refused("the daemon's acknowledgement said no".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_messages_name_the_failed_stage() {
        assert_eq!(
            NotificationStreamLoss::Connect("refused".into()).message(),
            "daemon notification stream connect failed: refused"
        );
        assert_eq!(
            NotificationStreamLoss::Subscribe("broken pipe".into()).message(),
            "daemon notification stream subscribe failed: broken pipe"
        );
        assert_eq!(
            NotificationStreamLoss::EstablishedEof.message(),
            "daemon notification stream closed"
        );
        assert_eq!(
            NotificationStreamLoss::EstablishedRead("reset".into()).message(),
            "daemon notification stream read failed: reset"
        );
    }

    #[tokio::test]
    #[allow(clippy::expect_used)] // A missing tempdir is a broken fixture.
    async fn missing_socket_reports_one_connect_loss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut stream = NotificationStream::spawn(&dir.path().join("absent.sock"));
        match stream.recv().await {
            Some(NotificationStreamEvent::Lost(NotificationStreamLoss::Connect(_))) => {}
            other => panic!("expected a connect loss, got {other:?}"),
        }
        assert!(stream.recv().await.is_none());
    }

    /// #1018: a daemon socket that never accepts yields one connect loss within
    /// the shared connect bound, not a stalled stream task.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::expect_used)] // A missed deadline is the failure under test.
    async fn hung_socket_reports_a_connect_loss_within_the_bound() {
        let hung = crate::test_support::hung_socket().await;
        let mut stream = NotificationStream::spawn(&hung.path);
        let started = std::time::Instant::now();
        let event = tokio::time::timeout(CONNECT_TIMEOUT * 3, stream.recv())
            .await
            .expect("the loss arrives within the bound");
        match event {
            Some(NotificationStreamEvent::Lost(NotificationStreamLoss::Connect(_))) => {}
            other => panic!("expected a connect loss, got {other:?}"),
        }
        assert!(started.elapsed() < CONNECT_TIMEOUT + std::time::Duration::from_secs(1));
    }

    #[test]
    fn only_an_error_or_a_no_is_a_refusal_of_subscribe() {
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let empty = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let null = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        for ack in [ok, empty, null, "not json at all"] {
            assert_eq!(subscribe_refusal(ack), None, "{ack}");
        }
        let missing = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found: Subscribe"}}"#;
        assert_eq!(
            subscribe_refusal(missing),
            Some(NotificationStreamLoss::Refused(
                "This daemon does not support subscribe.".into()
            ))
        );
        let other = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"busy"}}"#;
        assert_eq!(
            subscribe_refusal(other),
            Some(NotificationStreamLoss::Refused(
                "RPC error (-32000): busy".into()
            ))
        );
        let no = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":false}}"#;
        assert_eq!(
            subscribe_refusal(no),
            Some(NotificationStreamLoss::Refused(
                "the daemon's acknowledgement said no".into()
            ))
        );
    }

    /// A daemon that answers `Subscribe` with `ack` and then sends `events`.
    #[allow(clippy::expect_used)] // A broken fixture fails the test loudly.
    async fn subscribe_to_a_daemon_that_answers(
        ack: &str,
        events: &str,
    ) -> (NotificationStream, tempfile::TempDir) {
        let dir = crate::test_support::short_socket_dir("rsi-sub-");
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
        let reply = format!("{ack}\n{events}");
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (reader, mut writer) = stream.into_split();
            let mut request = String::new();
            let _ = BufReader::new(reader).read_line(&mut request).await;
            let _ = writer.write_all(reply.as_bytes()).await;
            // Hold the connection open so the end of the stream is no event.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        (NotificationStream::spawn(&socket), dir)
    }

    #[tokio::test]
    async fn subscribe_key_refusal_requests_reconnect_instead_of_disabling_push() {
        for message in ["operator_key_invalid", "operator_key_required"] {
            let ack = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "error": {"code": -32600, "message": message}
            });
            let (mut stream, _dir) = subscribe_to_a_daemon_that_answers(&ack.to_string(), "").await;
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
                .await
                .expect("key refusal arrives");
            assert!(
                matches!(
                    event,
                    Some(NotificationStreamEvent::Lost(
                        NotificationStreamLoss::Subscribe(_)
                    ))
                ),
                "{message}: {event:?}"
            );
            assert!(stream.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn a_refused_subscribe_is_reported_as_a_refusal_not_a_stream() {
        let ack = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found: Subscribe"}}"#;
        let (mut stream, _dir) = subscribe_to_a_daemon_that_answers(ack, "").await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
            .await
            .expect("the refusal arrives");
        match event {
            Some(NotificationStreamEvent::Lost(NotificationStreamLoss::Refused(reason))) => {
                assert_eq!(reason, "This daemon does not support subscribe.");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(stream.recv().await.is_none(), "one report, then the end");
    }

    #[tokio::test]
    async fn an_acknowledgement_that_says_no_is_a_refusal() {
        let ack = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":false}}"#;
        let (mut stream, _dir) = subscribe_to_a_daemon_that_answers(ack, "").await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
            .await
            .expect("the refusal arrives");
        assert!(
            matches!(
                event,
                Some(NotificationStreamEvent::Lost(
                    NotificationStreamLoss::Refused(_)
                ))
            ),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn an_accepted_subscribe_delivers_events_as_before() {
        let ack = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let bus =
            r#"{"event_type":"session_created","timestamp":"2026-12-24T00:00:00Z","data":{}}"#;
        let (mut stream, _dir) = subscribe_to_a_daemon_that_answers(ack, &format!("{bus}\n")).await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv())
            .await
            .expect("the event arrives");
        match event {
            Some(NotificationStreamEvent::Bus(event)) => {
                assert_eq!(event.event_type, "session_created");
            }
            other => panic!("expected a bus event, got {other:?}"),
        }
    }
}
