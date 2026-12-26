#![cfg(unix)]

use std::io::{BufRead as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;

use rsi_common::rpc::{METHOD_NOT_FOUND, RpcError, RpcRequest, RpcResponse};

const BIN: &str = env!("CARGO_BIN_EXE_seed-rpc");

fn spawn_mock_daemon(
    response: RpcResponse,
) -> Option<(tempfile::TempDir, PathBuf, thread::JoinHandle<()>)> {
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => panic!("create tempdir: {err}"),
    };
    let socket = dir.path().join("daemon.sock");
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping seed-rpc socket test: Unix socket bind denied by host sandbox");
            return None;
        }
        Err(err) => panic!("bind mock daemon socket: {err}"),
    };
    let handle = thread::spawn(move || {
        let (mut stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(err) => panic!("accept seed-rpc connection: {err}"),
        };
        let mut line = String::new();
        {
            let mut reader = std::io::BufReader::new(&mut stream);
            if let Err(err) = reader.read_line(&mut line) {
                panic!("read request line: {err}");
            }
        }
        let request: RpcRequest = match serde_json::from_str(line.trim()) {
            Ok(request) => request,
            Err(err) => panic!("request should be valid JSON-RPC: {err}; line={line}"),
        };
        assert_eq!(request.method, "ListSessions");
        let response_json = match serde_json::to_string(&response) {
            Ok(json) => json,
            Err(err) => panic!("serialize mock response: {err}"),
        };
        if let Err(err) = writeln!(stream, "{response_json}") {
            panic!("write mock response: {err}");
        }
    });
    Some((dir, socket, handle))
}

#[test]
fn list_sessions_returns_json_response() {
    let response = RpcResponse::success(Some(serde_json::json!(1)), serde_json::json!([]));
    let Some((_dir, socket, handle)) = spawn_mock_daemon(response) else {
        return;
    };

    let output = match Command::new(BIN)
        .env("SEED_DAEMON_SOCKET_PATH", &socket)
        .arg("--")
        .arg("ListSessions")
        .output()
    {
        Ok(output) => output,
        Err(err) => panic!("spawn seed-rpc: {err}"),
    };
    if let Err(err) = handle.join() {
        panic!("mock daemon thread panicked: {err:?}");
    }

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = match serde_json::from_slice(&output.stdout) {
        Ok(parsed) => parsed,
        Err(err) => panic!("stdout should be JSON: {err}"),
    };
    assert!(parsed.get("result").is_some());
}

#[test]
fn rpc_errors_exit_nonzero() {
    let response = RpcResponse::error(
        Some(serde_json::json!(1)),
        RpcError {
            code: METHOD_NOT_FOUND,
            message: "Method not found: ListSessions".to_string(),
            data: None,
        },
    );
    let Some((_dir, socket, handle)) = spawn_mock_daemon(response) else {
        return;
    };

    let output = match Command::new(BIN)
        .env("SEED_DAEMON_SOCKET_PATH", &socket)
        .arg("ListSessions")
        .output()
    {
        Ok(output) => output,
        Err(err) => panic!("spawn seed-rpc: {err}"),
    };
    if let Err(err) = handle.join() {
        panic!("mock daemon thread panicked: {err:?}");
    }

    assert_eq!(output.status.code(), Some(2));
    let parsed: serde_json::Value = match serde_json::from_slice(&output.stdout) {
        Ok(parsed) => parsed,
        Err(err) => panic!("stdout should be JSON: {err}"),
    };
    assert!(parsed.get("error").is_some());
}

#[test]
fn pipeline_verify_refuses_user_default_socket() {
    // #9517: outside the old harness's property. A test job keeps its temporary directory on the old
    // build volume, and a binary whose `HOME` lies there refuses to start (exit 78).
    let home = match tempfile::Builder::new()
        .prefix("seed-rpc-cli-")
        .tempdir_in("/tmp")
    {
        Ok(dir) => dir,
        Err(err) => panic!("create temp home: {err}"),
    };
    let output = match Command::new(BIN)
        .env("HOME", home.path())
        .env("CLAUDE_AGENT_ROLE", "pipeline-verify")
        .env_remove("SEED_DAEMON_SOCKET_PATH")
        .env_remove("SEED_SOCKET")
        .arg("ListSessions")
        .output()
    {
        Ok(output) => output,
        Err(err) => panic!("spawn seed-rpc: {err}"),
    };

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("refusing to dispatch pipeline-verify RPCs"));
}

// #9635: Verify the built `seed-agent-mcp --seed` binary advertises strictly `SEED_VERBS` MCP
// #9635: tools, rejects legacy tools without touching the socket, and forwards catalog calls.
#[test]
fn seed_agent_mcp_seed_mode_lists_only_seed_verbs_and_forwards_catalog() {
    use std::process::Stdio;

    const MCP_BIN: &str = env!("CARGO_BIN_EXE_seed-agent-mcp");
    let dir = tempfile::tempdir().expect("create tempdir");
    let socket = dir.path().join("daemon.sock");
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping seed-agent-mcp socket test: Unix socket bind denied");
            return;
        }
        Err(err) => panic!("bind mock daemon socket: {err}"),
    };
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept seed-agent-mcp");
        let mut line = String::new();
        {
            let mut reader = std::io::BufReader::new(&mut stream);
            reader.read_line(&mut line).expect("read request");
        }
        let req: RpcRequest = serde_json::from_str(line.trim()).expect("valid rpc request");
        assert_eq!(req.method, "AgentGetAuthorityCatalog");
        let resp = RpcResponse::success(
            req.id,
            serde_json::json!({
                "schema_version": 1,
                "roles": ["worker"],
                "pending": false,
            }),
        );
        writeln!(stream, "{}", serde_json::to_string(&resp).unwrap()).expect("write response");
    });

    let mut child = Command::new(MCP_BIN)
        .arg("--seed")
        .env("SEED_DAEMON_SOCKET_PATH", &socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn seed-agent-mcp --seed");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("stdout"));
    let mut exchange = |req: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{req}").expect("write mcp req");
        stdin.flush().expect("flush mcp req");
        let mut reply = String::new();
        stdout.read_line(&mut reply).expect("read mcp reply");
        serde_json::from_str(reply.trim()).expect("parse mcp reply")
    };

    let init = exchange(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}));
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    let list = exchange(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let tool_names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("tool name"))
        .collect();
    let expected: Vec<&str> = rsi_common::seed_verbs::mcp_tools()
        .filter_map(|verb| verb.tool_name)
        .collect();
    assert_eq!(tool_names, expected);
    // #9649: S2b expands Seed MCP tools to 15 (adding dependency, issue events, archive, and restore).
    assert_eq!(
        tool_names,
        vec![
            "rsi_control_authority_catalog",
            "rsi_control_get_issue",
            "rsi_control_list_issues",
            "rsi_control_create_issue",
            "rsi_control_update_issue",
            "rsi_control_update_issue_status",
            "rsi_control_get_status",
            "rsi_control_read_session_events",
            "rsi_control_spawn_child",
            "rsi_control_continue_child",
            "rsi_control_halt",
            "rsi_control_set_issue_dependency",
            "rsi_control_list_issue_events",
            "rsi_control_archive_issue",
            "rsi_control_restore_issue",
        ]
    );

    let refused = exchange(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "rsi_control_status", "arguments": {}}
    }));
    assert_eq!(refused["result"]["isError"], true);

    // #9649: Verify `rsi_control_set_issue_dependency` rejects serde enum map `{"add": null}` locally.
    let bad_action = exchange(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 31,
        "method": "tools/call",
        "params": {
            "name": "rsi_control_set_issue_dependency",
            "arguments": {
                "display_number": 2,
                "blocked_by_display_number": 1,
                "action": {"add": null},
                "idempotency_key": "k1"
            }
        }
    }));
    assert_eq!(bad_action["result"]["isError"], true);

    // #9649: Verify `seed-rpc --seed AgentSetIssueDependency --validate` also rejects `{"add": null}`.
    let bad_cli = Command::new(BIN)
        .args([
            "--seed",
            "AgentSetIssueDependency",
            "--params",
            r#"{"display_number":2,"blocked_by_display_number":1,"action":{"add":null},"idempotency_key":"k1"}"#,
            "--validate",
        ])
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .output()
        .expect("run seed-rpc --validate");
    assert_eq!(bad_cli.status.code(), Some(1));
    let bad_cli_json: serde_json::Value =
        serde_json::from_slice(&bad_cli.stdout).expect("parse validate error");
    assert_eq!(
        bad_cli_json["error"]["reason"],
        rsi_common::seed_verbs::AGENT_ISSUE_INVALID_REQUEST
    );

    let called = exchange(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "rsi_control_authority_catalog", "arguments": {}}
    }));
    assert_eq!(called["result"]["isError"], false);

    drop(stdin);
    let status = child.wait().expect("wait seed-agent-mcp");
    assert!(status.success());
    server.join().expect("mock daemon thread");
}
