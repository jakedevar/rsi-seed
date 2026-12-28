//! #9681 repair round (T2): focused fail-first checks for `seed_run_session`:
//! - F3: forced stop (`InterruptSessionNow`) must send `confirmation: "INTERRUPT NOW"`.
//! - Point 5: missing, truncated/offloaded, and unreadable replies must be named
//!   explicitly in JSON (`reply_status`), and a completed session must never
//!   return an exit code other than `0` even if `GetConversation` fails.

use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rsi_common::identity::ENV_TEST_SEAM_BINARY;
use rsi_common::rpc::RpcResponse;
use rsi_common::seed_run_session::{
    EXIT_COMPLETED, EXIT_TIMEOUT, RpcTransport, ValidatedRunSession, execute,
};
use rsi_common::types::{SessionProvider, SessionStatus};
use serde_json::{Value, json};
use uuid::Uuid;

fn temp_project() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("seed-repair-unit-")
        .tempdir_in("/tmp")
        .expect("temp project dir")
}

fn base_req(project_dir: PathBuf, timeout: Duration) -> ValidatedRunSession {
    ValidatedRunSession {
        socket: project_dir.join("s.sock"),
        project_dir,
        prompt: "check".into(),
        provider: SessionProvider::Claude,
        model: None,
        effort: None,
        profile: None,
        timeout,
        poll_interval: Duration::from_millis(20),
        tag: "cli".into(),
        expect_daemon_pid: None,
        reconnect: Duration::from_secs(60),
    }
}

fn healthy() -> Value {
    json!({
        "daemon_pid": 1001,
        "worker_fs_isolation": { "mode": "enforce", "state": "enforcing" },
        "provider_claude_available": true
    })
}

#[test]
fn f3_forced_stop_sends_interrupt_now_with_confirmation() {
    let dir = temp_project();
    let project_dir = dir.path().canonicalize().unwrap();
    let sid = Uuid::new_v4();
    let pid = Uuid::new_v4();

    struct StubbornMock {
        sid: Uuid,
        pid: Uuid,
        project_dir: PathBuf,
        saw_interrupt: bool,
        saw_interrupt_now_with_confirmation: bool,
        interrupt_now_params: Option<Value>,
        settled: bool,
    }

    impl RpcTransport for StubbornMock {
        fn call(
            &mut self,
            method: &str,
            params: Value,
            _timeout: Duration,
        ) -> std::io::Result<RpcResponse> {
            let result = match method {
                "GetHealthStatus" => healthy(),
                "ListProjects" => json!([{ "id": self.pid, "name": "proj", "path": self.project_dir }]),
                "LaunchSession" => json!({ "session_id": self.sid }),
                "GetSession" => {
                    if self.settled {
                        json!({
                            "id": self.sid,
                            "status": "Interrupted",
                            "stop_reason": "operator_interrupted",
                            "provider": "Claude"
                        })
                    } else {
                        json!({
                            "id": self.sid,
                            "status": "Running",
                            "provider": "Claude"
                        })
                    }
                }
                "InterruptSession" => {
                    self.saw_interrupt = true;
                    // Graceful interrupt does not settle it, forcing InterruptSessionNow fallback.
                    Value::Null
                }
                "InterruptSessionNow" => {
                    self.interrupt_now_params = Some(params.clone());
                    if params.get("confirmation").and_then(Value::as_str) != Some("INTERRUPT NOW") {
                        return Ok(RpcResponse::error(
                            Some(json!(1)),
                            rsi_common::rpc::RpcError {
                                code: -32602,
                                message: "missing field `confirmation`".into(),
                                data: None,
                            },
                        ));
                    }
                    self.saw_interrupt_now_with_confirmation = true;
                    self.settled = true;
                    json!({ "cancelled": true })
                }
                "GetConversation" => json!([]),
                other => return Err(std::io::Error::other(format!("unexpected {other}"))),
            };
            Ok(RpcResponse::success(Some(json!(1)), result))
        }
    }

    let req = base_req(project_dir.clone(), Duration::from_millis(60));
    let mut mock = StubbornMock {
        sid,
        pid,
        project_dir,
        saw_interrupt: false,
        saw_interrupt_now_with_confirmation: false,
        interrupt_now_params: None,
        settled: false,
    };

    let (code, out) = execute(&req, &mut mock).expect("timeout execution should return JSON");
    assert_eq!(code, EXIT_TIMEOUT);
    assert!(mock.saw_interrupt, "expected graceful InterruptSession first");
    assert!(
        mock.saw_interrupt_now_with_confirmation,
        "InterruptSessionNow must pass confirmation=\"INTERRUPT NOW\", got params: {:?}",
        mock.interrupt_now_params
    );
    assert_eq!(out.status, SessionStatus::Interrupted);
    assert_eq!(out.reason, "time_limit_exceeded");
    assert!(out.timed_out);
}

#[test]
fn point5_missing_truncated_and_unavailable_reply_named_in_json() {
    let dir = temp_project();
    let project_dir = dir.path().canonicalize().unwrap();
    let pid = Uuid::new_v4();
    let req = base_req(project_dir.clone(), Duration::from_secs(10));

    struct ScriptedTransport {
        steps: VecDeque<std::io::Result<RpcResponse>>,
    }

    impl RpcTransport for ScriptedTransport {
        fn call(
            &mut self,
            method: &str,
            _params: Value,
            _timeout: Duration,
        ) -> std::io::Result<RpcResponse> {
            self.steps
                .pop_front()
                .unwrap_or_else(|| Err(std::io::Error::other(format!("unexpected {method}"))))
        }
    }

    let ok = |v: Value| Ok(RpcResponse::success(Some(json!(1)), v));

    // 1) Completed session with no assistant reply -> reply_status == "missing"
    let sid_missing = Uuid::new_v4();
    let mut t_missing = ScriptedTransport {
        steps: VecDeque::from([
            ok(healthy()),
            ok(json!([{ "id": pid, "name": "proj", "path": project_dir }])),
            ok(json!({ "session_id": sid_missing })),
            ok(json!({ "id": sid_missing, "status": "Completed", "provider": "Claude" })),
            ok(json!([])),
        ]),
    };
    let (code, out) = execute(&req, &mut t_missing).expect("missing reply still completes");
    assert_eq!(code, EXIT_COMPLETED);
    let val = serde_json::to_value(&out).unwrap();
    assert_eq!(val["reply_status"], "missing", "json: {val}");
    assert!(val["last_reply"].is_null(), "json: {val}");

    // 2) Completed session with offloaded/truncated assistant reply -> reply_status == "truncated"
    let sid_trunc = Uuid::new_v4();
    let mut t_trunc = ScriptedTransport {
        steps: VecDeque::from([
            ok(healthy()),
            ok(json!([{ "id": pid, "name": "proj", "path": project_dir }])),
            ok(json!({ "session_id": sid_trunc })),
            ok(json!({ "id": sid_trunc, "status": "Completed", "provider": "Claude" })),
            ok(json!([
                {
                    "id": 1,
                    "session_id": sid_trunc,
                    "sequence": 1,
                    "event_type": "Message",
                    "role": "Assistant",
                    "created_at": "2026-12-27T00:00:01Z",
                    "content": "summary of long reply",
                    "tool_name": null,
                    "offload_id": "offload-9681"
                }
            ])),
        ]),
    };
    let (code, out) = execute(&req, &mut t_trunc).expect("truncated reply still completes");
    assert_eq!(code, EXIT_COMPLETED);
    let val = serde_json::to_value(&out).unwrap();
    assert_eq!(val["reply_status"], "truncated", "json: {val}");
    assert_eq!(val["last_reply"], "summary of long reply", "json: {val}");

    // 3) Completed session where GetConversation fails -> STILL exit 0 with reply_status == "unavailable"
    let sid_unavail = Uuid::new_v4();
    let mut t_unavail = ScriptedTransport {
        steps: VecDeque::from([
            ok(healthy()),
            ok(json!([{ "id": pid, "name": "proj", "path": project_dir }])),
            ok(json!({ "session_id": sid_unavail })),
            ok(json!({ "id": sid_unavail, "status": "Completed", "provider": "Claude" })),
            Err(std::io::Error::other("simulated GetConversation failure")),
        ]),
    };
    let (code, out) = execute(&req, &mut t_unavail)
        .expect("completed session must never fail exit code if GetConversation errors");
    assert_eq!(code, EXIT_COMPLETED);
    let val = serde_json::to_value(&out).unwrap();
    assert_eq!(val["status"], "Completed", "json: {val}");
    assert_eq!(val["reply_status"], "unavailable", "json: {val}");
    assert!(val["last_reply"].is_null(), "json: {val}");
}

/// A daemon on a real socket that answers until the first `GetSession` and then
/// stops listening. `clean` removes its socket as a stop does; a hard-killed
/// daemon leaves it behind.
fn daemon_that_goes_away(socket: PathBuf, clean: bool) {
    let listener = UnixListener::bind(&socket).expect("bind fake daemon socket");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept");
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let request: Value = serde_json::from_str(&line).expect("request");
            let method = request["method"].as_str().expect("method");
            let result = match method {
                "GetHealthStatus" => healthy(),
                "ListProjects" => json!([]),
                "CreateProject" => json!({ "id": Uuid::new_v4() }),
                "LaunchSession" => json!({ "session_id": Uuid::new_v4() }),
                _ => json!({ "status": "Running" }),
            };
            let reply = RpcResponse::success(Some(json!(1)), result);
            writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).expect("reply");
            if method == "GetSession" {
                break;
            }
        }
        if clean {
            std::fs::remove_file(&socket).expect("remove socket");
        }
    });
}

/// Run `seed-rpc run-session` against that daemon with a ten-minute time limit.
/// Returns its exit code and JSON once it ends by itself.
fn run_until_it_ends(clean: bool, extra: &[&str], config: &str) -> (Option<i32>, Value) {
    // A short prefix: the socket path has to fit `sun_path`.
    // Not TMPDIR: it can lie in the old harness's build directory, which Seed refuses.
    let dir = tempfile::Builder::new()
        .prefix("g")
        .tempdir_in("/var/tmp")
        .unwrap();
    let project_dir = dir.path().canonicalize().unwrap();
    let socket = project_dir.join("s");
    std::fs::write(project_dir.join("c"), config).unwrap();
    daemon_that_goes_away(socket.clone(), clean);
    let mut client = Command::new(env!("CARGO_BIN_EXE_seed-rpc"))
        .env_clear()
        .env(ENV_TEST_SEAM_BINARY, "1")
        .args(["run-session", "--operator-key-stdin", "--prompt", "wait"])
        .args(["--timeout", "600"])
        .arg("--socket")
        .arg(&socket)
        .arg("--project-dir")
        .arg(&project_dir)
        .arg("--config")
        .arg(project_dir.join("c"))
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn seed-rpc");
    client.stdin.take().unwrap().write_all(&[7; 32]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = client.kill();
            let _ = client.wait();
            panic!("the client still waits for a daemon that is gone (clean={clean})");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = client.wait_with_output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code(), json)
}

#[test]
fn client_ends_when_its_pinned_daemon_is_gone() {
    for clean in [true, false] {
        let (code, out) = run_until_it_ends(clean, &["--expect-daemon-pid", "1001"], "{}");
        assert_eq!(code, Some(1), "clean={clean}: {out}");
        assert_eq!(out["reason"], "daemon_gone", "clean={clean}: {out}");
        assert_eq!(out["status"], "Running", "clean={clean}: {out}");
        assert_eq!(out["timed_out"], false, "clean={clean}: {out}");
    }
}

// Without a pinned daemon another may take over the socket, so the wait is the
// configured one.
#[test]
fn client_without_a_pinned_daemon_stops_reconnecting_after_reconnect_secs() {
    let (code, out) = run_until_it_ends(true, &[], r#"{"reconnect_secs": 1}"#);
    assert_eq!(code, Some(1), "{out}");
    assert_eq!(out["reason"], "daemon_gone", "{out}");
}

#[test]
fn a_briefly_refused_connect_does_not_end_the_run() {
    struct Busy {
        refusals: u32,
        sid: Uuid,
    }
    impl RpcTransport for Busy {
        fn call(&mut self, method: &str, _: Value, _: Duration) -> std::io::Result<RpcResponse> {
            let result = match method {
                "GetHealthStatus" => healthy(),
                "CreateProject" => json!({ "id": Uuid::new_v4() }),
                "LaunchSession" => json!({ "session_id": self.sid }),
                "GetSession" => json!({ "status": "Completed" }),
                _ => json!([]),
            };
            Ok(RpcResponse::success(Some(json!(1)), result))
        }

        fn daemon_listening(&mut self) -> bool {
            self.refusals = self.refusals.saturating_sub(1);
            self.refusals == 0
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut req = base_req(dir.path().canonicalize().unwrap(), Duration::from_secs(30));
    req.expect_daemon_pid = Some(1001);
    let mut busy = Busy {
        refusals: 4,
        sid: Uuid::new_v4(),
    };

    let (code, out) = execute(&req, &mut busy).expect("JSON result");
    assert_eq!(code, EXIT_COMPLETED, "{}", out.reason);
    assert_eq!(busy.refusals, 0);
}
