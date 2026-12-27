//! Token-bound Unix JSON-RPC transport shared by agent control clients.
//!
//! The session token is read only from the inherited environment.  It is not
//! part of a tool schema or caller-provided request payload.

use crate::identity;
#[cfg(unix)]
use crate::rpc::RpcRequest;
use crate::rpc::RpcResponse;
#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::net::{RecvFlags, recv};
use serde_json::Value;
#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

/// The daemon socket of this process, as [`identity::resolve_socket_path`]
/// resolves and checks it (#9517: an override is refused when it is the old
/// daemon's socket, exactly as the home is).
pub fn resolve_socket_path() -> PathBuf {
    identity::resolve_socket_path()
}

pub fn dispatch_from_env(method: &str, params: Value) -> std::io::Result<RpcResponse> {
    dispatch(&resolve_socket_path(), method, params)
}

pub fn dispatch(socket: &Path, method: &str, params: Value) -> std::io::Result<RpcResponse> {
    dispatch_with_timeout(socket, method, params, default_timeout(method))
}

// Settlement may prove and remove hundreds of roots. The daemon owns the run
// through disconnects; this budget lets synchronous clients receive its receipt.
// A landing enqueue with `derive_filters` runs the touched-shard derivation and
// the source probe synchronously (a large diff took longer than 30 s, #2357),
// so it gets a budget that covers them rather than a false transport failure.
fn default_timeout(method: &str) -> Duration {
    Duration::from_secs(match method {
        "AgentApplySourceWorktreeCohort" | "RunDecisionReplay" => 1800,
        "AgentEnqueueLandingSource" | "EnqueueRollingQueueSource" => 300,
        _ => 30,
    })
}

/// The request was fully written, but no complete response arrived within the
/// timeout (#2357). Unlike a connect or write timeout, the daemon may already
/// have processed the call, so the caller must replay it under the same
/// `idempotency_key` rather than treat it as not-done or retry under a new key.
/// Carried inside the returned [`std::io::Error`] (kind `TimedOut`); recover it
/// with [`response_timeout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcResponseTimeout {
    pub method: String,
    pub timeout: Duration,
}

impl RpcResponseTimeout {
    /// Stable machine-readable code for the typed error.
    pub const CODE: &'static str = "rpc_response_timeout";
}

/// An advertised read: an `Agent` Get/List/Audit/Query/Read verb whose schema
/// has no `idempotency_key` (#2622). It changes nothing, so a response timeout
/// is answered by asking again, not by replaying a key it does not have.
fn is_keyless_agent_read(method: &str) -> bool {
    const READ_PREFIXES: [&str; 5] = [
        "AgentGet",
        "AgentList",
        "AgentAudit",
        "AgentQuery",
        "AgentRead",
    ];
    READ_PREFIXES
        .iter()
        .any(|prefix| method.starts_with(prefix))
        && crate::agent_control_schema::agent_control_catalog_v1()
            .iter()
            .find(|descriptor| descriptor.method == method)
            .is_some_and(|descriptor| !descriptor.parameters_json().contains("\"idempotency_key\""))
}

impl std::fmt::Display for RpcResponseTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if is_keyless_agent_read(&self.method) {
            return write!(
                f,
                "{}: {} was sent but no response arrived within {}s. It is a read-only call \
                 with no idempotency_key and changed nothing; ask again. A daemon that is \
                 busy answers with a typed busy refusal rather than silence",
                Self::CODE,
                self.method,
                self.timeout.as_secs()
            );
        }
        write!(
            f,
            "{}: {} was sent but no response arrived within {}s; the call may have \
             completed. Replay it with the same idempotency_key and identical params \
             (an exact replay returns the original receipt), or read the state, before \
             issuing a new decision",
            Self::CODE,
            self.method,
            self.timeout.as_secs()
        )
    }
}

impl std::error::Error for RpcResponseTimeout {}

/// The typed response timeout inside a transport error, if that is what it is.
pub fn response_timeout(error: &std::io::Error) -> Option<&RpcResponseTimeout> {
    error.get_ref()?.downcast_ref::<RpcResponseTimeout>()
}

#[cfg(unix)]
fn response_timeout_error(method: &str, timeout: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        RpcResponseTimeout {
            method: method.to_string(),
            timeout,
        },
    )
}

/// Like [`dispatch`], with one timeout budget for connect, write and read
/// (#1049: the tool-boundary hook must never wait long on the daemon).
/// Missing/refused sockets are retried during a deploy gap. Once connected,
/// requests are never replayed: a write/read failure may follow a committed RPC.
/// Platforms without Unix sockets return [`std::io::ErrorKind::Unsupported`].
pub fn dispatch_with_timeout(
    socket: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> std::io::Result<RpcResponse> {
    if timeout.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "daemon RPC timeout must be nonzero",
        ));
    }
    #[cfg(unix)]
    {
        dispatch_unix(socket, method, params, timeout, None)
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, method, params);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "daemon RPC transport requires Unix sockets on this platform",
        ))
    }
}

/// Read and validate the 32-byte operator key from stdin for launcher/CLI use.
/// Agent sessions are refused so a worker can never present an operator key.
#[cfg(unix)]
pub fn read_launcher_operator_key(
    input: impl std::io::Read,
) -> std::io::Result<crate::rpc::AgentTransportBearer> {
    if [identity::ENV_SESSION_TOKEN, identity::ENV_SESSION_ID]
        .iter()
        .any(|name| identity::env_var_os(name).is_some())
    {
        return Err(std::io::Error::other(
            "agent session cannot present an operator key",
        ));
    }
    crate::rpc::operator_key_from(input)
}

/// Dispatch one operator RPC using a previously read launcher operator key and
/// an explicit timeout budget, verifying the private 0600 non-symlink socket.
#[cfg(unix)]
pub fn dispatch_with_operator_key(
    socket: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    key: &crate::rpc::AgentTransportBearer,
) -> std::io::Result<RpcResponse> {
    if timeout.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "daemon RPC timeout must be nonzero",
        ));
    }
    if [identity::ENV_SESSION_TOKEN, identity::ENV_SESSION_ID]
        .iter()
        .any(|name| identity::env_var_os(name).is_some())
    {
        return Err(std::io::Error::other(
            "agent session cannot present an operator key",
        ));
    }
    dispatch_unix(socket, method, params, timeout, Some(key.clone()))
}

/// Only the launcher's explicit stdin mode supplies a key. The ordinary
/// client, hooks and MCP transport never look for an operator credential.
#[cfg(unix)]
pub fn dispatch_for_launcher(
    socket: &Path,
    method: &str,
    params: Value,
    input: impl std::io::Read,
) -> std::io::Result<RpcResponse> {
    let key = read_launcher_operator_key(input)?;
    dispatch_with_operator_key(socket, method, params, default_timeout(method), &key)
}

#[cfg(unix)]
fn dispatch_unix(
    socket: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    operator_key: Option<crate::rpc::AgentTransportBearer>,
) -> std::io::Result<RpcResponse> {
    let started = Instant::now();
    // #9615: verify private 0600 non-symlink socket before and after connect whenever sending an operator key.
    let mut stream = connect_with_retry(socket, started, timeout, operator_key.is_some())?;
    let request = RpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(Value::Number(1.into())),
        method: method.to_string(),
        params,
        operator_key,
        session_token: crate::identity::env_var(identity::ENV_SESSION_TOKEN)
            .ok()
            .filter(|value| !value.is_empty())
            .map(Into::into),
    };
    let mut request_json = serde_json::to_vec(&request)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    request_json.push(b'\n');
    let mut pending = request_json.as_slice();
    while !pending.is_empty() {
        stream.set_write_timeout(Some(remaining(started, timeout)?))?;
        match stream.write(pending) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => pending = &pending[written..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    read_response(&stream, method, started, timeout)
}

#[cfg(unix)]
fn read_response(
    stream: &UnixStream,
    method: &str,
    started: Instant,
    timeout: Duration,
) -> std::io::Result<RpcResponse> {
    let time_left =
        || remaining(started, timeout).map_err(|_| response_timeout_error(method, timeout));
    let mut socket = [PollFd::new(stream, PollFlags::IN)];
    let mut response = Vec::new();
    let mut buf = [0; 4096];
    loop {
        time_left()?;
        // #1428: Darwin can reject SO_RCVTIMEO after peer close while reply bytes are still readable.
        let read = match recv(stream, &mut buf, RecvFlags::DONTWAIT) {
            Ok((read, _)) => read,
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => {
                let wait = time_left()?.min(Duration::from_millis(i32::MAX as u64));
                let wait = Timespec::try_from(wait).expect("poll timeout fits in a timespec");
                match poll(&mut socket, Some(&wait)) {
                    Ok(_) | Err(Errno::INTR) => continue,
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        };
        if read == 0 {
            break;
        }
        if let Some(newline) = buf[..read].iter().position(|byte| *byte == b'\n') {
            response.extend_from_slice(&buf[..=newline]);
            break;
        }
        response.extend_from_slice(&buf[..read]);
    }
    if response.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed connection without a response",
        ));
    }
    serde_json::from_slice(&response)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

#[cfg(unix)]
fn remaining(started: Instant, timeout: Duration) -> std::io::Result<Duration> {
    timeout
        .checked_sub(started.elapsed())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "daemon RPC timeout expired")
        })
}

#[cfg(unix)]
fn connect_with_retry(
    socket: &Path,
    started: Instant,
    timeout: Duration,
    verify_private_socket: bool,
) -> std::io::Result<UnixStream> {
    let mut backoff = Duration::from_millis(25);
    loop {
        remaining(started, timeout)?;
        // #9615: before connecting with an operator key, fail closed immediately on symlink or non-0600 sockets; retry only missing or refused sockets.
        let before = if verify_private_socket {
            match crate::rpc::private_socket_id(socket) {
                Ok(id) => Some(id),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::thread::sleep(backoff.min(remaining(started, timeout)?));
                    backoff = (backoff * 2).min(Duration::from_millis(250));
                    continue;
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        match UnixStream::connect(socket) {
            Ok(stream) => {
                // #9615: re-verify the socket identity after connect before writing an operator key.
                if let Some(before) = before
                    && crate::rpc::private_socket_id(socket)? != before
                {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                return Ok(stream);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                std::thread::sleep(backoff.min(remaining(started, timeout)?));
                backoff = (backoff * 2).min(Duration::from_millis(250));
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::BufRead as _;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    /// A fresh test directory under `/tmp` so `<dir>/daemon.sock` fits
    /// `sun_path` (104 bytes on macOS) even when the sandbox `TMPDIR` is long
    /// (#176). Removed on drop; production socket paths are unchanged.
    fn socket_tempdir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("rsi-")
            .tempdir_in("/tmp")
            .unwrap();
        // macOS `sun_path` is 104 bytes; leave room for `/daemon.sock`.
        assert!(
            dir.path().as_os_str().len() + "/daemon.sock".len() < 104,
            "socket dir {} too long for sun_path",
            dir.path().display()
        );
        dir
    }

    fn read_request(stream: &UnixStream) -> Value {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut request)
            .unwrap();
        serde_json::from_str(&request).unwrap()
    }

    #[test]
    fn reads_buffered_response_after_peer_close() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        writeln!(
            peer,
            "{}",
            json!({"jsonrpc":"2.0", "id":1, "result":{"ready":true}})
        )
        .unwrap();
        drop(peer);

        let response = read_response(
            &client,
            "AgentGetStatus",
            Instant::now(),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(response.result, Some(json!({"ready":true})));
    }

    #[test]
    fn truncated_response_at_eof_is_invalid_data() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(br#"{"jsonrpc":"2.0","id":1,"result":"#)
            .unwrap();
        drop(peer);

        let err = read_response(
            &client,
            "AgentGetStatus",
            Instant::now(),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn dispatch_retries_when_socket_appears_after_300ms() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let server_socket = socket.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            let listener = UnixListener::bind(server_socket).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&stream);
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0", "id":1, "result":{"ready":true}})
            )
            .unwrap();
            request
        });
        let response = dispatch(&socket, "AgentGetStatus", json!({"probe":true})).unwrap();
        assert_eq!(response.result, Some(json!({"ready":true})));
        let request = server.join().unwrap();
        assert_eq!(request["method"], "AgentGetStatus");
        assert_eq!(request["params"], json!({"probe":true}));
        assert!(request.get("operator_key").is_none());
    }

    #[test]
    fn dispatch_retries_refused_stale_socket() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        drop(UnixListener::bind(&socket).unwrap());
        assert_eq!(
            UnixStream::connect(&socket).unwrap_err().kind(),
            std::io::ErrorKind::ConnectionRefused
        );
        let server_socket = socket.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            std::fs::remove_file(&server_socket).unwrap();
            let listener = UnixListener::bind(server_socket).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&stream);
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0", "id":1, "result":"ready"})
            )
            .unwrap();
        });
        let response =
            dispatch_with_timeout(&socket, "AgentGetStatus", json!({}), Duration::from_secs(2))
                .unwrap();
        assert_eq!(response.result, Some(json!("ready")));
        server.join().unwrap();
    }

    #[test]
    fn missing_socket_expires_within_hook_budget() {
        let dir = socket_tempdir();
        let budget = crate::boundary_mail_hook::CONFIRM_TIMEOUT;
        let started = Instant::now();
        let err = dispatch_with_timeout(
            &dir.path().join("missing.sock"),
            "ConfirmBoundaryMail",
            json!({}),
            budget,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= budget);
        assert!(started.elapsed() < budget + Duration::from_millis(500));
    }

    #[test]
    fn invalid_socket_path_fails_without_retry() {
        let started = Instant::now();
        let err = dispatch_with_timeout(
            Path::new("invalid\0socket"),
            "AgentGetStatus",
            json!({}),
            Duration::from_secs(30),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn response_timeout_uses_budget_left_after_connect_retry() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let server_socket = socket.clone();
        let done = Arc::new(AtomicBool::new(false));
        let server_done = Arc::clone(&done);
        // The server never blocks on a client that gave up: a blocking
        // `accept()` here hung the whole test run when a stalled host let the
        // client's budget expire before the socket appeared (#194).
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            let listener = UnixListener::bind(server_socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && !server_done.load(Ordering::SeqCst) =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return false,
                }
            };
            // An accepted socket may inherit the listener's non-blocking mode.
            stream.set_nonblocking(false).unwrap();
            read_request(&stream);
            // Keep the socket open until the client's whole-call budget is spent.
            while !server_done.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            true
        });
        let budget = Duration::from_millis(1200);
        let started = Instant::now();
        let err = dispatch_with_timeout(&socket, "AgentGetStatus", json!({}), budget).unwrap_err();
        let elapsed = started.elapsed();
        done.store(true, Ordering::SeqCst);
        let connected = server.join().unwrap();
        assert!(
            connected,
            "client gave up before the server bound (host stalled?): {err}"
        );
        assert!(
            response_timeout(&err).is_some(),
            "expected a response timeout after connecting, got {err:?}"
        );
        assert!(
            elapsed >= budget && elapsed < budget + Duration::from_millis(250),
            "elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn trickling_response_cannot_extend_deadline() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&stream);
            for _ in 0..30 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        let started = Instant::now();
        let err = dispatch_with_timeout(
            &socket,
            "AgentGetStatus",
            json!({}),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(
            response_timeout(&err)
                .expect("typed response timeout")
                .timeout,
            Duration::from_millis(200)
        );
        assert!(started.elapsed() < Duration::from_millis(600));
        server.join().unwrap();
    }

    #[test]
    fn slow_response_is_a_typed_replayable_timeout() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            assert_eq!(read_request(&stream)["method"], "AgentEnqueueLandingSource");
            thread::sleep(Duration::from_millis(600));
            drop(stream);
        });
        let err = dispatch_with_timeout(
            &socket,
            "AgentEnqueueLandingSource",
            json!({}),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let typed = response_timeout(&err).expect("typed response timeout");
        assert_eq!(typed.method, "AgentEnqueueLandingSource");
        let text = err.to_string();
        assert!(text.starts_with("rpc_response_timeout: AgentEnqueueLandingSource"));
        assert!(text.contains("may have completed"));
        assert!(text.contains("same idempotency_key"));
        server.join().unwrap();
    }

    #[test]
    fn keyless_read_timeout_does_not_advise_an_idempotency_replay() {
        for method in ["AgentAuditSourceWorktreeCohort", "AgentGetStatus"] {
            let text = RpcResponseTimeout {
                method: method.into(),
                timeout: Duration::from_secs(30),
            }
            .to_string();
            assert!(text.starts_with(&format!("rpc_response_timeout: {method}")));
            assert!(!text.contains("idempotency_key and identical"), "{text}");
            assert!(!text.contains("Replay it"), "{text}");
            assert!(text.contains("read-only"), "{text}");
        }
        // A keyed mutation keeps the replay advice.
        let apply = RpcResponseTimeout {
            method: "AgentApplySourceWorktreeCohort".into(),
            timeout: Duration::from_secs(1800),
        }
        .to_string();
        assert!(apply.contains("same idempotency_key"), "{apply}");
    }

    #[test]
    fn connect_timeout_is_not_a_response_timeout() {
        let dir = socket_tempdir();
        let err = dispatch_with_timeout(
            &dir.path().join("missing.sock"),
            "AgentGetStatus",
            json!({}),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(response_timeout(&err).is_none());
    }

    #[test]
    fn request_is_not_replayed_after_server_closes_connection() {
        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            assert_eq!(read_request(&stream)["method"], "AgentSendMessage");
            drop(stream);
            listener
        });
        let err = dispatch_with_timeout(
            &socket,
            "AgentSendMessage",
            json!({}),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    // #9615: launcher operator-key dispatch must succeed on a private 0600 socket and deliver the key.
    #[test]
    fn dispatch_for_launcher_accepts_private_0600_socket() {
        use std::os::unix::fs::PermissionsExt;

        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let raw_key = [0x5au8; 32];
        let expected_key = hex::encode(raw_key);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&stream);
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0", "id":1, "result":{"ok":true}})
            )
            .unwrap();
            request
        });
        let response = dispatch_for_launcher(
            &socket,
            "GetHealthStatus",
            json!({"probe":true}),
            std::io::Cursor::new(raw_key),
        )
        .unwrap();
        assert_eq!(response.result, Some(json!({"ok":true})));
        let request = server.join().unwrap();
        assert_eq!(request["method"], "GetHealthStatus");
        assert_eq!(request["params"], json!({"probe":true}));
        assert_eq!(request["operator_key"], expected_key);
    }

    // #9615: launcher operator-key dispatch must refuse endpoint symlinks and non-0600 sockets
    // #9615: immediately with PermissionDenied without connecting or sending any bytes.
    #[test]
    fn dispatch_for_launcher_refuses_symlink_and_non_0600_sockets() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = socket_tempdir();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link.sock");
        symlink(&socket, &link).unwrap();
        let raw_key = [0xa5u8; 32];

        // #9615: symlink pointing to a 0600 listener must fail closed before connect.
        let started = Instant::now();
        let err = dispatch_for_launcher(
            &link,
            "GetHealthStatus",
            json!({}),
            std::io::Cursor::new(raw_key),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        // #9615: group- or world-accessible socket modes (0660 / 0666) must fail closed before connect.
        for mode in [0o660, 0o666] {
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(mode)).unwrap();
            let started = Instant::now();
            let err = dispatch_for_launcher(
                &socket,
                "GetHealthStatus",
                json!({}),
                std::io::Cursor::new(raw_key),
            )
            .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "mode {mode:#o}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "mode {mode:#o} retried instead of failing closed"
            );
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "mode {mode:#o} accepted a connection"
            );
        }
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn landing_enqueue_gets_a_derivation_sized_timeout() {
        for method in ["AgentEnqueueLandingSource", "EnqueueRollingQueueSource"] {
            assert_eq!(default_timeout(method), Duration::from_secs(300));
        }
    }

    #[test]
    fn settlement_apply_gets_a_cohort_sized_timeout_only() {
        assert_eq!(
            default_timeout(crate::decision_report::METHOD_REPLAY),
            Duration::from_secs(1800)
        );
        assert_eq!(
            default_timeout("AgentApplySourceWorktreeCohort"),
            Duration::from_secs(1800)
        );
        assert_eq!(
            default_timeout("AgentAuditSourceWorktreeCohort"),
            Duration::from_secs(30)
        );
        assert_eq!(default_timeout("AgentGetStatus"), Duration::from_secs(30));
    }

    #[test]
    fn zero_timeout_is_invalid_on_every_platform() {
        let err = dispatch_with_timeout(
            Path::new("daemon.sock"),
            "AgentGetStatus",
            json!({}),
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(not(unix))]
    #[test]
    fn rpc_entry_points_report_unsupported_transport() {
        let socket = Path::new("daemon.sock");
        for result in [
            dispatch_from_env("AgentGetStatus", json!({})),
            dispatch(socket, "AgentGetStatus", json!({})),
            dispatch_with_timeout(socket, "AgentGetStatus", json!({}), Duration::from_secs(1)),
        ] {
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        }
    }
}
