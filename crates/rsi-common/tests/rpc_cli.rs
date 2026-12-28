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
    // #9664: S4a expands Seed MCP tools to 24 (adding bounded jobs runner verbs).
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
            "rsi_control_send_message",
            "rsi_control_archive_child",
            "rsi_control_schedule_wake",
            "rsi_control_list_wakes",
            "rsi_control_cancel_wake",
            "rsi_control_submit_job",
            "rsi_control_get_job",
            "rsi_control_list_jobs",
            "rsi_control_cancel_job",
        ]
    );

    let refused = exchange(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "rsi_control_status", "arguments": {}}
    }));
    assert_eq!(refused["result"]["isError"], true);

    // #9655: Hook-only boundary mail verbs are never exposed as MCP tools.
    for (id, hook_name) in [(301, "ClaimBoundaryMail"), (302, "ConfirmBoundaryMail")] {
        let hook_refused = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": hook_name, "arguments": {}}
        }));
        assert_eq!(hook_refused["result"]["isError"], true, "{hook_name}");
    }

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

    // #9652: Verify S6b `rsi_control_send_message` and `rsi_control_archive_child` reject arrays locally.
    for (id, name, args, want_code) in [
        (
            32,
            "rsi_control_send_message",
            serde_json::json!(["01234567", "hello", "k1"]),
            rsi_common::seed_verbs::AGENT_SEND_INVALID_REQUEST,
        ),
        (
            33,
            "rsi_control_archive_child",
            serde_json::json!(["01234567", "k1"]),
            rsi_common::seed_verbs::AGENT_ARCHIVE_INVALID_REQUEST,
        ),
    ] {
        let bad_s6b = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }));
        assert_eq!(bad_s6b["result"]["isError"], true, "{name}");
        let body: serde_json::Value = serde_json::from_str(
            bad_s6b["result"]["content"][0]["text"]
                .as_str()
                .expect("tool error text"),
        )
        .expect("parse tool error");
        assert_eq!(body["detail"]["code"], want_code, "{name}");
    }

    // #9652: Verify `seed-rpc --seed Agent{SendMessage,ArchiveChild} --validate` reject arrays offline.
    for (method, raw_json, want_reason) in [
        (
            "AgentSendMessage",
            r#"["01234567","hello","k1"]"#,
            rsi_common::seed_verbs::AGENT_SEND_INVALID_REQUEST,
        ),
        (
            "AgentArchiveChild",
            r#"["01234567","k1"]"#,
            rsi_common::seed_verbs::AGENT_ARCHIVE_INVALID_REQUEST,
        ),
    ] {
        let out = Command::new(BIN)
            .args(["--seed", method, "--params", raw_json, "--validate"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .output()
            .expect("run seed-rpc s6b --validate");
        assert_eq!(out.status.code(), Some(1), "{method}");
        let err_json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse s6b validate error");
        assert_eq!(err_json["error"]["reason"], want_reason, "{method}");
    }

    // #9661: Verify S4b `rsi_control_{schedule,list,cancel}_wake` reject arrays/unknown keys locally without echoing.
    for (id, name, args) in [
        (
            34,
            "rsi_control_schedule_wake",
            serde_json::json!(["resume", 10, null, null, null, "hi"]),
        ),
        (
            35,
            "rsi_control_schedule_wake",
            serde_json::json!({"in_seconds": 10, "message": "hi", "idempotency_key": "k1", "sentinel_key_9661": true}),
        ),
        (36, "rsi_control_cancel_wake", serde_json::json!({})),
    ] {
        let bad_s4b = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }));
        assert_eq!(bad_s4b["result"]["isError"], true, "{name}");
        let raw_text = bad_s4b["result"]["content"][0]["text"]
            .as_str()
            .expect("tool error text");
        assert!(
            !raw_text.contains("sentinel_key_9661"),
            "{name} must not echo unknown key"
        );
        let body: serde_json::Value = serde_json::from_str(raw_text).expect("parse tool error");
        assert_eq!(
            body["detail"]["code"],
            rsi_common::seed_verbs::AGENT_WAKE_INVALID_REQUEST,
            "{name}"
        );
    }

    // #9664: Verify S4a `rsi_control_{submit,get,list,cancel}_job` reject flag smuggling and unknown keys locally without echoing.
    for (id, name, args) in [
        (
            37,
            "rsi_control_submit_job",
            serde_json::json!({"kind": "build", "idempotency_key": "k1", "params": {"features": ["foo"], "sentinel_key_9664": true}}),
        ),
        (
            38,
            "rsi_control_submit_job",
            serde_json::json!({"kind": "test", "idempotency_key": "k2", "params": {"filters": ["--nocapture"]}}),
        ),
        (39, "rsi_control_cancel_job", serde_json::json!({})),
    ] {
        let bad_s4a = exchange(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }));
        assert_eq!(bad_s4a["result"]["isError"], true, "{name}");
        let raw_text = bad_s4a["result"]["content"][0]["text"]
            .as_str()
            .expect("tool error text");
        assert!(
            !raw_text.contains("sentinel_key_9664"),
            "{name} must not echo unknown key"
        );
        let body: serde_json::Value = serde_json::from_str(raw_text).expect("parse tool error");
        assert_eq!(
            body["detail"]["code"],
            rsi_common::seed_verbs::AGENT_JOB_INVALID_REQUEST,
            "{name}"
        );
    }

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

// #9655: Verify `seed-rpc --seed` validates `ClaimBoundaryMail`/`ConfirmBoundaryMail` offline
// #9655: and `seed-rpc --seed boundary-mail-hook` executes Claim -> stdout -> Confirm end-to-end.
#[test]
fn seed_rpc_seed_mode_validates_and_runs_boundary_mail_hook() {
    use std::process::Stdio;

    let msg_id = uuid::Uuid::new_v4();
    for (method, ok_json, bad_json) in [
        ("ClaimBoundaryMail", "{}", r#"{"session_id":"x"}"#),
        (
            "ConfirmBoundaryMail",
            &format!(r#"{{"message_ids":["{msg_id}"]}}"#),
            &format!(r#"["{msg_id}"]"#),
        ),
    ] {
        let ok = Command::new(BIN)
            .args(["--seed", method, "--params", ok_json, "--validate"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .output()
            .expect("run seed-rpc s6c ok validate");
        assert_eq!(ok.status.code(), Some(0), "{method} ok");

        let bad = Command::new(BIN)
            .args(["--seed", method, "--params", bad_json, "--validate"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .output()
            .expect("run seed-rpc s6c bad validate");
        assert_eq!(bad.status.code(), Some(1), "{method} bad");
        let err_json: serde_json::Value =
            serde_json::from_slice(&bad.stdout).expect("parse s6c validate error");
        assert_eq!(
            err_json["error"]["reason"],
            rsi_common::seed_verbs::BOUNDARY_MAIL_INVALID_REQUEST,
            "{method}"
        );
    }

    let dir = tempfile::tempdir().expect("create tempdir");
    let socket = dir.path().join("daemon.sock");
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping seed-rpc boundary-mail-hook socket test: Unix socket bind denied");
            return;
        }
        Err(err) => panic!("bind mock daemon socket: {err}"),
    };
    let server = thread::spawn(move || {
        // #9655: Connection 1 handles ClaimBoundaryMail; connection 2 handles ConfirmBoundaryMail.
        let (mut claim_stream, _) = listener.accept().expect("accept claim");
        let mut claim_line = String::new();
        {
            let mut reader = std::io::BufReader::new(&mut claim_stream);
            reader.read_line(&mut claim_line).expect("read claim");
        }
        let claim_req: RpcRequest = serde_json::from_str(claim_line.trim()).expect("claim rpc");
        assert_eq!(claim_req.method, "ClaimBoundaryMail");
        assert_eq!(claim_req.params, serde_json::Value::Null);
        let claim_resp = RpcResponse::success(
            claim_req.id,
            serde_json::json!({
                "messages": [{
                    "message_id": msg_id,
                    "sender_role": "operator",
                    "queued_relay": false,
                    "text": "hello from hook test"
                }]
            }),
        );
        writeln!(
            claim_stream,
            "{}",
            serde_json::to_string(&claim_resp).unwrap()
        )
        .expect("write claim resp");

        let (mut confirm_stream, _) = listener.accept().expect("accept confirm");
        let mut confirm_line = String::new();
        {
            let mut reader = std::io::BufReader::new(&mut confirm_stream);
            reader.read_line(&mut confirm_line).expect("read confirm");
        }
        let confirm_req: RpcRequest =
            serde_json::from_str(confirm_line.trim()).expect("confirm rpc");
        assert_eq!(confirm_req.method, "ConfirmBoundaryMail");
        assert_eq!(
            confirm_req.params["message_ids"],
            serde_json::json!([msg_id])
        );
        let confirm_resp =
            RpcResponse::success(confirm_req.id, serde_json::json!({"confirmed": 1}));
        writeln!(
            confirm_stream,
            "{}",
            serde_json::to_string(&confirm_resp).unwrap()
        )
        .expect("write confirm resp");
    });

    let mut hook = Command::new(BIN)
        .args(["--seed", "boundary-mail-hook", "--mail-only"])
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .env("SEED_DAEMON_SOCKET_PATH", &socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn seed-rpc --seed boundary-mail-hook");
    {
        let mut stdin = hook.stdin.take().expect("hook stdin");
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Bash",
                "session_id": "prov-1",
                "transcript_path": "/tmp/prov-1.jsonl"
            })
        )
        .expect("write hook stdin");
    }
    let output = hook.wait_with_output().expect("wait hook");
    assert_eq!(output.status.code(), Some(0));
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse hook stdout");
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    let ctx = parsed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext");
    assert!(ctx.contains("[message from operator, delivered at a tool boundary]"));
    assert!(ctx.contains("hello from hook test"));
    server.join().expect("mock daemon thread");
}

// A provider keeps none of its tool server's stderr, so a refusal also goes to the file the launch names.
#[test]
fn a_tool_server_that_refuses_to_start_records_why() {
    use rsi_common::identity::{self, old_harness};
    use std::process::Stdio;

    const MCP_BIN: &str = env!("CARGO_BIN_EXE_seed-agent-mcp");
    let dir = tempfile::tempdir().expect("create tempdir");
    let socket = dir.path().join("daemon.sock");
    let _listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping refusal record test: Unix socket bind denied");
            return;
        }
        Err(err) => panic!("bind daemon socket: {err}"),
    };
    // A directory with an old home's marker: no seed program may use it.
    let old = dir.path().join("old");
    std::fs::create_dir(&old).expect("old home");
    std::fs::write(old.join(old_harness::HOME_MARKERS[0]), "").expect("marker");
    let refused = |variable: &str, record: &std::path::Path| {
        let mut child = Command::new(MCP_BIN)
            .args(["--seed", identity::REFUSAL_RECORD_ARG])
            .arg(record)
            .env_clear()
            .env("HOME", dir.path())
            .env(identity::ENV_TEST_SEAM_BINARY, "1")
            .env(identity::ENV_DAEMON_SOCKET_PATH, &socket)
            .env(variable, &old)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn seed-agent-mcp");
        // A server that refused at entry has closed its input already.
        let _ = writeln!(
            child.stdin.take().expect("stdin"),
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"rsi_control_get_status","arguments":{{}}}}}}"#
        );
        let output = child.wait_with_output().expect("wait for seed-agent-mcp");
        assert_eq!(
            output.status.code(),
            Some(identity::HOME_REFUSAL_EXIT_CODE),
            "{variable}"
        );
        String::from_utf8(output.stderr).expect("utf-8 stderr")
    };

    // Refused at process entry, and at the first call.
    for (variable, file) in [("HOME", "entry"), (identity::ENV_SESSION_TOKEN, "call")] {
        let record = dir.path().join(file);
        let stderr = refused(variable, &record);
        assert!(stderr.contains("refusing to start"), "{stderr}");
        assert_eq!(
            std::fs::read_to_string(&record).expect("refusal record"),
            stderr,
            "{variable}"
        );
    }

    // The session can write beside the record, so a planted link is not followed.
    let victim = dir.path().join("victim");
    std::fs::write(&victim, "kept").expect("victim");
    let planted = dir.path().join("planted");
    std::os::unix::fs::symlink(&victim, &planted).expect("link");
    refused("HOME", &planted);
    assert_eq!(std::fs::read_to_string(&victim).expect("victim"), "kept");
}
