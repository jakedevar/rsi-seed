// #9649: Shared sibling-binary freshness probe fixing Kaizen #9645 across `agent_tools_s*` tests.
// #9649: Recycled build target directories can hold an older `debug/seed-agent-mcp` or
// #9649: `debug/seed-rpc` binary when `cargo test -p seedd` runs without rebuilding `rsi-common`
// #9649: binaries. Unless `SEED_REQUIRE_SIBLING_BINS=1`, probe the sibling binary first (with a
// #9649: bounded subprocess + pipe-reader deadline AND offline Round-2 behavioral validation)
// #9649: and skip missing or stale binaries cleanly while keeping strict in-process `SEED_VERBS` parity.

#![allow(dead_code)] // #9649: Each integration test binary uses a subset of sibling binary probes.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rsi_common::seed_verbs::{
    AGENT_ARCHIVE_INVALID_REQUEST, AGENT_ISSUE_INVALID_REQUEST, AGENT_JOB_INVALID_REQUEST,
    AGENT_SEND_INVALID_REQUEST, AGENT_WAKE_INVALID_REQUEST, BOUNDARY_MAIL_INVALID_REQUEST,
    SEED_AGENT_MESSAGE_MAX_BYTES, SEED_WAKE_MESSAGE_MAX_BYTES, SeedVerb, SeedVerbKind,
};

// #9649: Environment toggle requiring fresh sibling binaries instead of skipping stale target-pool copies.
pub const ENV_REQUIRE_SIBLING_BINS: &str = "SEED_REQUIRE_SIBLING_BINS";

// #9649: Default bounded timeout for sibling binary freshness probes so a hung binary cannot stall tests.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

// #9649: Offline probe payload distinguishing Round-2+ string-only `action` validation from stale
// #9649: Round-1 binaries that already advertise all 17 verbs but still accept `{"add":null}`.
const S2B_STRING_ONLY_ACTION_PROBE_JSON: &str = r#"{"display_number":2,"blocked_by_display_number":1,"action":{"add":null},"idempotency_key":"probe"}"#;

// #9652: Offline behavioral probe payloads verifying S6b non-object JSON array rejection on
// #9652: `AgentSendMessage` (`rsi_control_send_message`) and `AgentArchiveChild` (`rsi_control_archive_child`).
const S6B_SEND_ARRAY_PROBE_JSON: &str = r#"["01234567","probe","k-probe"]"#;
const S6B_ARCHIVE_ARRAY_PROBE_JSON: &str = r#"["01234567","k-probe"]"#;
// #9652: Offline Round-2 behavioral probe verifying non-echoing unknown-key rejection on `AgentSendMessage`.
const S6B_UNKNOWN_KEY_SENTINEL: &str = "probe_unknown_secret_key_9652";
const S6B_SEND_UNKNOWN_KEY_PROBE_JSON: &str = r#"{"session_id":"01234567","message":"probe","idempotency_key":"k-probe","probe_unknown_secret_key_9652":true}"#;

// #9655: Offline S6c behavioral probes distinguishing fresh 21-verb S6c `seed-rpc` binaries
// #9655: (supporting `ClaimBoundaryMail`, `ConfirmBoundaryMail`, and `--seed boundary-mail-hook`)
// #9655: from stale pre-S6c 19-verb target-pool copies.
const S6C_CLAIM_EXTRA_PROBE_JSON: &str = r#"{"extra":true}"#;
const S6C_CONFIRM_ARRAY_PROBE_JSON: &str = r#"["12345678-1234-4123-8123-123456789abc"]"#;
const S6C_UNKNOWN_KEY_SENTINEL: &str = "probe_unknown_secret_key_9655";
const S6C_CONFIRM_UNKNOWN_KEY_PROBE_JSON: &str =
    r#"{"message_ids":[],"probe_unknown_secret_key_9655":true}"#;
const S6C_HOOK_OFFLINE_PROBE_STDIN: &str =
    r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion"}"#;

// #9661: Offline S4b behavioral probes distinguishing fresh 24-verb / 20-MCP-tool S4b sibling
// #9661: binaries (`AgentScheduleWake`, `AgentListWakes`, `AgentCancelWake`) from stale copies.
const S4B_SCHEDULE_ARRAY_PROBE_JSON: &str = r#"["resume",60,null,null,null,"probe"]"#;
const S4B_UNKNOWN_KEY_SENTINEL: &str = "probe_unknown_secret_key_9661";
const S4B_SCHEDULE_UNKNOWN_KEY_PROBE_JSON: &str = r#"{"mode":"resume","in_seconds":60,"message":"probe","idempotency_key":"drop","probe_unknown_secret_key_9661":true}"#;
const S4B_CANCEL_BOTH_PROBE_JSON: &str =
    r#"{"job_id":"12345678-1234-4123-8123-123456789abc","name":"probe"}"#;

// #9664: Offline S4a behavioral probes distinguishing fresh 28-verb / 24-MCP-tool S4a sibling
// #9664: binaries (`AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, `AgentCancelJob`, and
// #9664: `AgentScheduleWake` `mode: "when"` `when.jobs_terminal`) from stale target-pool copies.
const S4A_UNKNOWN_KEY_SENTINEL: &str = "probe_unknown_secret_key_9664";
const S4A_SUBMIT_FEATURES_PROBE_JSON: &str =
    r#"{"kind":"build","idempotency_key":"k-probe","params":{"features":["evil"]}}"#;
const S4A_SUBMIT_FLAG_SMUGGLE_PROBE_JSON: &str =
    r#"{"kind":"test","idempotency_key":"k-probe","params":{"filters":["--nocapture"]}}"#;
const S4A_SUBMIT_UNKNOWN_KEY_PROBE_JSON: &str =
    r#"{"kind":"build","idempotency_key":"k-probe","probe_unknown_secret_key_9664":true}"#;
const S4A_WAKE_WHEN_UNKNOWN_KEY_PROBE_JSON: &str = r#"{"mode":"when","when":{"jobs_terminal":["12345678-1234-4123-8123-123456789abc"],"probe_unknown_secret_key_9664":true},"message":"probe"}"#;

// #9649: Nonexistent socket path ensuring offline behavioral probes never contact any live daemon.
const NONEXISTENT_PROBE_SOCKET: &str = "/nonexistent-seed-9645-freshness-probe.sock";

// #9649: True when `SEED_REQUIRE_SIBLING_BINS=1` requires strict sibling binary assertions.
pub fn require_sibling_bins() -> bool {
    std::env::var_os(ENV_REQUIRE_SIBLING_BINS).is_some_and(|val| val == "1")
}

// #9649: Resolve sibling helper binary path next to `CARGO_BIN_EXE_seedd`.
pub fn sibling_bin_path(seedd_bin: &Path, binary_name: &str) -> PathBuf {
    seedd_bin
        .parent()
        .expect("seedd binary has parent dir")
        .join(binary_name)
}

// #9649: Wait for a spawned probe child until `deadline`, killing and reaping it on timeout.
fn wait_until_deadline(
    child: &mut Child,
    deadline: Instant,
    timeout: Duration,
) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("try_wait failed: {err}"));
            }
        }
    }
}

// #9649: Collect pipe reader output over an `mpsc::Receiver` bounded by `deadline` so an
// #9649: orphaned grandchild keeping stdout/stderr pipes open cannot block past `timeout`.
fn recv_pipe_until_deadline<T>(
    rx: mpsc::Receiver<T>,
    deadline: Instant,
    timeout: Duration,
    stream_name: &str,
) -> Result<T, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(remaining).map_err(|_| {
        format!(
            "{stream_name} pipe reader timed out after {}ms",
            timeout.as_millis()
        )
    })
}

// #9649: Run a non-interactive probe command capturing stdout/stderr under a bounded deadline.
fn run_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("spawn failed: {err}"))?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "stdout pipe unavailable".to_string())?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "stderr pipe unavailable".to_string())?;
    let (out_tx, out_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = err_tx.send(buf);
    });
    let status = wait_until_deadline(&mut child, deadline, timeout)?;
    let stdout = recv_pipe_until_deadline(out_rx, deadline, timeout, "stdout")?;
    let stderr = recv_pipe_until_deadline(err_rx, deadline, timeout, "stderr")?;
    Ok((status, stdout, stderr))
}

// #9649: Freshness classification for a sibling `seed-agent-mcp --seed` binary.
#[derive(Debug, PartialEq, Eq)]
pub enum SiblingMcpProbe {
    // #9649: Binary exists, advertises exact `SEED_VERBS` MCP tools, and passes behavioral probe.
    Fresh(PathBuf),
    // #9649: Binary is absent in the current target directory.
    Missing(PathBuf),
    // #9649: Binary exists in a recycled target dir but advertises a stale tool list or failed probe.
    Stale { path: PathBuf, reason: String },
}

// #9649: Probe `mcp_bin --seed` with `tools/list` + offline Round-2 behavioral probe under default timeout.
pub fn probe_sibling_mcp(mcp_bin: &Path, expected_tools: &[&str]) -> SiblingMcpProbe {
    probe_sibling_mcp_with_timeout(mcp_bin, expected_tools, PROBE_TIMEOUT)
}

// #9649: Probe `mcp_bin --seed` with `tools/list` + offline client-side validation check for
// #9649: `rsi_control_set_issue_dependency` rejecting `{"add":null}` under an explicit deadline.
pub fn probe_sibling_mcp_with_timeout(
    mcp_bin: &Path,
    expected_tools: &[&str],
    timeout: Duration,
) -> SiblingMcpProbe {
    if !mcp_bin.is_file() {
        return SiblingMcpProbe::Missing(mcp_bin.to_path_buf());
    }
    let deadline = Instant::now() + timeout;
    let check_s2b_action = expected_tools.contains(&"rsi_control_set_issue_dependency");
    // #9652: Run S6b behavioral array-rejection probe when the expected tool list includes S6b tools.
    let check_s6b = expected_tools.contains(&"rsi_control_send_message")
        && expected_tools.contains(&"rsi_control_archive_child");
    // #9661: Run S4b behavioral wake-validation probes when expected tools include S4b wake tools.
    let check_s4b = expected_tools.contains(&"rsi_control_schedule_wake")
        && expected_tools.contains(&"rsi_control_list_wakes")
        && expected_tools.contains(&"rsi_control_cancel_wake");
    // #9664: Run S4a behavioral job & `when.jobs_terminal` probes when expected tools include S4a tools.
    let check_s4a = expected_tools.contains(&"rsi_control_submit_job")
        && expected_tools.contains(&"rsi_control_get_job")
        && expected_tools.contains(&"rsi_control_list_jobs")
        && expected_tools.contains(&"rsi_control_cancel_job");
    let mut child = match Command::new(mcp_bin)
        .arg("--seed")
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
        .env(
            rsi_common::identity::ENV_DAEMON_SOCKET_PATH,
            NONEXISTENT_PROBE_SOCKET,
        )
        .env(rsi_common::identity::ENV_SOCKET, NONEXISTENT_PROBE_SOCKET)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!("spawn failed: {err}"),
            };
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: "stdin pipe unavailable".to_string(),
        };
    };
    let Some(stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: "stdout pipe unavailable".to_string(),
        };
    };
    let stderr_rx = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });

    let (stdout_tx, stdout_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut lines = Vec::new();
        let mut read_res = Ok(());
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_string());
                    }
                }
                Err(err) => {
                    read_res = Err(err);
                    break;
                }
            }
        }
        let _ = stdout_tx.send((read_res, lines));
    });

    // #9652: Buffer all probe frames in one write so fast-exiting fake scripts never hit BrokenPipe.
    let mut probe_payload = format!(
        "{}\n",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    );
    if check_s2b_action {
        // #9649: Behavioral probe: a fresh Round-2+ binary must reject `{"add":null}` offline
        // #9649: with `agent_issue_invalid_request` before touching `NONEXISTENT_PROBE_SOCKET`.
        let action_probe_args: serde_json::Value =
            serde_json::from_str(S2B_STRING_ONLY_ACTION_PROBE_JSON).expect("valid probe JSON");
        let call_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_set_issue_dependency",
                "arguments": action_probe_args,
            }
        });
        probe_payload.push_str(&format!("{call_req}\n"));
    }
    if check_s6b {
        // #9652: Behavioral probe: fresh L28+ binary must reject positional arrays offline on
        // #9652: `rsi_control_send_message` and `rsi_control_archive_child` before touching socket.
        let send_args: serde_json::Value =
            serde_json::from_str(S6B_SEND_ARRAY_PROBE_JSON).expect("valid s6b send probe JSON");
        let arch_args: serde_json::Value = serde_json::from_str(S6B_ARCHIVE_ARRAY_PROBE_JSON)
            .expect("valid s6b archive probe JSON");
        let send_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_send_message",
                "arguments": send_args,
            }
        });
        let arch_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_archive_child",
                "arguments": arch_args,
            }
        });
        // #9652: Behavioral probe: unknown key on `rsi_control_send_message` must be rejected
        // #9652: client-side without echoing the unknown key name (matching RPC freshness probe).
        let unk_args: serde_json::Value = serde_json::from_str(S6B_SEND_UNKNOWN_KEY_PROBE_JSON)
            .expect("valid s6b unknown-key probe JSON");
        let unk_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_send_message",
                "arguments": unk_args,
            }
        });
        probe_payload.push_str(&format!("{send_req}\n{arch_req}\n{unk_req}\n"));
    }
    if check_s4b {
        // #9661: Behavioral probe: fresh S4b binary must reject positional arrays, unknown keys
        // #9661: (non-echoing), and dual-selector cancels client-side before touching socket.
        let sched_arr_args: serde_json::Value =
            serde_json::from_str(S4B_SCHEDULE_ARRAY_PROBE_JSON).expect("valid s4b array probe");
        let sched_unk_args: serde_json::Value =
            serde_json::from_str(S4B_SCHEDULE_UNKNOWN_KEY_PROBE_JSON)
                .expect("valid s4b unknown-key probe");
        let cancel_both_args: serde_json::Value =
            serde_json::from_str(S4B_CANCEL_BOTH_PROBE_JSON).expect("valid s4b cancel probe");
        let s4b_arr_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_schedule_wake",
                "arguments": sched_arr_args,
            }
        });
        let s4b_unk_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_schedule_wake",
                "arguments": sched_unk_args,
            }
        });
        let s4b_cancel_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_cancel_wake",
                "arguments": cancel_both_args,
            }
        });
        probe_payload.push_str(&format!("{s4b_arr_req}\n{s4b_unk_req}\n{s4b_cancel_req}\n"));
    }
    if check_s4a {
        // #9664: Behavioral probe: fresh S4a binary must reject `--features`, leading-`-` filter
        // #9664: flag smuggling, and unknown keys on `rsi_control_submit_job` and `when.*` offline
        // #9664: without echoing unknown keys before touching `NONEXISTENT_PROBE_SOCKET`.
        let feat_args: serde_json::Value =
            serde_json::from_str(S4A_SUBMIT_FEATURES_PROBE_JSON).expect("valid s4a feat probe");
        let flag_args: serde_json::Value =
            serde_json::from_str(S4A_SUBMIT_FLAG_SMUGGLE_PROBE_JSON).expect("valid s4a flag probe");
        let unk_args: serde_json::Value =
            serde_json::from_str(S4A_SUBMIT_UNKNOWN_KEY_PROBE_JSON).expect("valid s4a unk probe");
        let when_unk_args: serde_json::Value =
            serde_json::from_str(S4A_WAKE_WHEN_UNKNOWN_KEY_PROBE_JSON)
                .expect("valid s4a when unk probe");
        let s4a_feat_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_submit_job",
                "arguments": feat_args,
            }
        });
        let s4a_flag_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_submit_job",
                "arguments": flag_args,
            }
        });
        let s4a_unk_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_submit_job",
                "arguments": unk_args,
            }
        });
        let s4a_when_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "rsi_control_schedule_wake",
                "arguments": when_unk_args,
            }
        });
        probe_payload.push_str(&format!(
            "{s4a_feat_req}\n{s4a_flag_req}\n{s4a_unk_req}\n{s4a_when_req}\n"
        ));
    }
    let write_res = stdin
        .write_all(probe_payload.as_bytes())
        .and_then(|()| stdin.flush());
    // #9649: Close stdin immediately after writing probe requests so the child exits on EOF.
    drop(stdin);

    let wait_res = wait_until_deadline(&mut child, deadline, timeout);
    // #9649: Check child timeout/exit BEFORE receiving from pipe channels so an orphaned
    // #9649: grandchild holding stdout/stderr open cannot stall a timed-out probe.
    match wait_res {
        Ok(status) if status.success() => {}
        Ok(status) => {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!("exited with {status}"),
            };
        }
        Err(reason) => {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason,
            };
        }
    }
    let (read_res, lines) = match recv_pipe_until_deadline(stdout_rx, deadline, timeout, "stdout") {
        Ok(pair) => pair,
        Err(reason) => {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason,
            };
        }
    };
    if let Some(rx) = stderr_rx
        && let Err(reason) = recv_pipe_until_deadline(rx, deadline, timeout, "stderr")
    {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason,
        };
    }

    if let Err(err) = write_res {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: format!("write tools/list failed: {err}"),
        };
    }
    if let Err(err) = read_res {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: format!("read tools/list reply failed: {err}"),
        };
    }
    let Some(first_line) = lines.first() else {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: "empty tools/list reply".to_string(),
        };
    };

    let reply: serde_json::Value = match serde_json::from_str(first_line) {
        Ok(value) => value,
        Err(err) => {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!("invalid tools/list JSON: {err}"),
            };
        }
    };
    let Some(tools) = reply["result"]["tools"].as_array() else {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: "missing result.tools array".to_string(),
        };
    };
    let listed: Vec<String> = tools
        .iter()
        .filter_map(|entry| entry["name"].as_str().map(str::to_string))
        .collect();
    let expected: Vec<String> = expected_tools.iter().map(|s| (*s).to_string()).collect();
    if listed != expected {
        return SiblingMcpProbe::Stale {
            path: mcp_bin.to_path_buf(),
            reason: format!(
                "advertised {} MCP tools ({listed:?}) != expected {} ({expected:?})",
                listed.len(),
                expected.len()
            ),
        };
    }

    if check_s2b_action {
        let Some(second_line) = lines.get(1) else {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: "behavioral probe: missing tools/call reply for object `action` check"
                    .to_string(),
            };
        };
        let call_reply: serde_json::Value = match serde_json::from_str(second_line) {
            Ok(value) => value,
            Err(err) => {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!("behavioral probe: invalid tools/call JSON: {err}"),
                };
            }
        };
        let is_client_validation_err = call_reply["id"] == 2
            && call_reply["result"]["isError"] == true
            && call_reply["result"]["content"][0]["text"]
                .as_str()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .is_some_and(|body| body["detail"]["code"] == AGENT_ISSUE_INVALID_REQUEST);
        if !is_client_validation_err {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: binary did not reject object `action` client-side with `{AGENT_ISSUE_INVALID_REQUEST}` (got {call_reply})"
                ),
            };
        }
    }

    if check_s6b {
        // #9652: Verify Round-2 `AgentSendMessage.message` `maxLength == 32768` in `tools/list`
        // #9652: so recycled Round-1 65536/262144-cap target-pool MCP binaries classify as `Stale`.
        let send_max_len = tools
            .iter()
            .find(|entry| entry["name"] == "rsi_control_send_message")
            .and_then(|entry| entry["inputSchema"]["properties"]["message"]["maxLength"].as_u64());
        if send_max_len != Some(SEED_AGENT_MESSAGE_MAX_BYTES as u64) {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `rsi_control_send_message` message maxLength {send_max_len:?} != expected {SEED_AGENT_MESSAGE_MAX_BYTES}"
                ),
            };
        }
        // #9652: Verify S6b client-side array rejection replies for send_message and archive_child.
        let base_idx = usize::from(check_s2b_action) + 1;
        for (offset, expected_id, tool_name, expected_code) in [
            (
                0_usize,
                3_i64,
                "rsi_control_send_message",
                AGENT_SEND_INVALID_REQUEST,
            ),
            (
                1_usize,
                4_i64,
                "rsi_control_archive_child",
                AGENT_ARCHIVE_INVALID_REQUEST,
            ),
        ] {
            let Some(reply_line) = lines.get(base_idx + offset) else {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!("behavioral probe: missing tools/call reply for `{tool_name}`"),
                };
            };
            let call_reply: serde_json::Value = match serde_json::from_str(reply_line) {
                Ok(value) => value,
                Err(err) => {
                    return SiblingMcpProbe::Stale {
                        path: mcp_bin.to_path_buf(),
                        reason: format!("behavioral probe: invalid `{tool_name}` JSON: {err}"),
                    };
                }
            };
            let ok = call_reply["id"] == expected_id
                && call_reply["result"]["isError"] == true
                && call_reply["result"]["content"][0]["text"]
                    .as_str()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .is_some_and(|body| body["detail"]["code"] == expected_code);
            if !ok {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `{tool_name}` did not reject array client-side with `{expected_code}` (got {call_reply})"
                    ),
                };
            }
        }
        // #9652: Verify Round-2 non-echoing unknown-key parse diagnostic on `rsi_control_send_message`.
        let Some(unk_line) = lines.get(base_idx + 2) else {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: "behavioral probe: missing tools/call reply for unknown-key check"
                    .to_string(),
            };
        };
        let unk_reply: serde_json::Value = match serde_json::from_str(unk_line) {
            Ok(value) => value,
            Err(err) => {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!("behavioral probe: invalid unknown-key reply JSON: {err}"),
                };
            }
        };
        let unk_ok = unk_reply["id"] == 5
            && unk_reply["result"]["isError"] == true
            && unk_reply["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| {
                    !text.contains(S6B_UNKNOWN_KEY_SENTINEL)
                        && serde_json::from_str::<serde_json::Value>(text)
                            .ok()
                            .is_some_and(|body| {
                                body["detail"]["code"] == AGENT_SEND_INVALID_REQUEST
                            })
                });
        if !unk_ok {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `rsi_control_send_message` echoed unknown key or skipped client validation (got {unk_reply})"
                ),
            };
        }
    }

    if check_s4b {
        // #9661: Verify S4b `rsi_control_schedule_wake` advertises `message.maxLength == 16384`.
        let wake_max_len = tools
            .iter()
            .find(|entry| entry["name"] == "rsi_control_schedule_wake")
            .and_then(|entry| entry["inputSchema"]["properties"]["message"]["maxLength"].as_u64());
        if wake_max_len != Some(SEED_WAKE_MESSAGE_MAX_BYTES as u64) {
            return SiblingMcpProbe::Stale {
                path: mcp_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `rsi_control_schedule_wake` message maxLength {wake_max_len:?} != expected {SEED_WAKE_MESSAGE_MAX_BYTES}"
                ),
            };
        }
        let s4b_base = 1 + usize::from(check_s2b_action) + (usize::from(check_s6b) * 3);
        for (offset, expected_id, label, check_no_echo) in [
            (0_usize, 6_i64, "rsi_control_schedule_wake array", false),
            (
                1_usize,
                7_i64,
                "rsi_control_schedule_wake unknown-key",
                true,
            ),
            (
                2_usize,
                8_i64,
                "rsi_control_cancel_wake dual-selector",
                false,
            ),
        ] {
            let Some(reply_line) = lines.get(s4b_base + offset) else {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!("behavioral probe: missing tools/call reply for `{label}`"),
                };
            };
            let call_reply: serde_json::Value = match serde_json::from_str(reply_line) {
                Ok(value) => value,
                Err(err) => {
                    return SiblingMcpProbe::Stale {
                        path: mcp_bin.to_path_buf(),
                        reason: format!("behavioral probe: invalid `{label}` JSON: {err}"),
                    };
                }
            };
            let ok = call_reply["id"] == expected_id
                && call_reply["result"]["isError"] == true
                && call_reply["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| {
                        (!check_no_echo || !text.contains(S4B_UNKNOWN_KEY_SENTINEL))
                            && serde_json::from_str::<serde_json::Value>(text)
                                .ok()
                                .is_some_and(|body| {
                                    body["detail"]["code"] == AGENT_WAKE_INVALID_REQUEST
                                })
                    });
            if !ok {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `{label}` failed client validation or echoed unknown key (got {call_reply})"
                    ),
                };
            }
        }
    }

    if check_s4a {
        // #9664: Verify S4a offline flag-smuggling, `--features`, and non-echoing unknown-key
        // #9664: refusals on `rsi_control_submit_job` and `rsi_control_schedule_wake` (`when.*`).
        let s4a_base = 1
            + usize::from(check_s2b_action)
            + (usize::from(check_s6b) * 3)
            + (usize::from(check_s4b) * 3);
        for (offset, expected_id, label, expected_code, check_no_echo) in [
            (
                0_usize,
                9_i64,
                "rsi_control_submit_job features",
                AGENT_JOB_INVALID_REQUEST,
                false,
            ),
            (
                1_usize,
                10_i64,
                "rsi_control_submit_job flag-smuggle",
                AGENT_JOB_INVALID_REQUEST,
                false,
            ),
            (
                2_usize,
                11_i64,
                "rsi_control_submit_job unknown-key",
                AGENT_JOB_INVALID_REQUEST,
                true,
            ),
            (
                3_usize,
                12_i64,
                "rsi_control_schedule_wake when-unknown-key",
                AGENT_WAKE_INVALID_REQUEST,
                true,
            ),
        ] {
            let Some(reply_line) = lines.get(s4a_base + offset) else {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!("behavioral probe: missing tools/call reply for `{label}`"),
                };
            };
            let call_reply: serde_json::Value = match serde_json::from_str(reply_line) {
                Ok(value) => value,
                Err(err) => {
                    return SiblingMcpProbe::Stale {
                        path: mcp_bin.to_path_buf(),
                        reason: format!("behavioral probe: invalid `{label}` JSON: {err}"),
                    };
                }
            };
            let ok = call_reply["id"] == expected_id
                && call_reply["result"]["isError"] == true
                && call_reply["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| {
                        (!check_no_echo || !text.contains(S4A_UNKNOWN_KEY_SENTINEL))
                            && serde_json::from_str::<serde_json::Value>(text)
                                .ok()
                                .is_some_and(|body| body["detail"]["code"] == expected_code)
                    });
            if !ok {
                return SiblingMcpProbe::Stale {
                    path: mcp_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `{label}` failed client validation or echoed unknown key (got {call_reply})"
                    ),
                };
            }
        }
    }

    SiblingMcpProbe::Fresh(mcp_bin.to_path_buf())
}

// #9649: Resolve sibling `seed-agent-mcp` for subprocess parity checks: skip cleanly when absent
// #9649: or stale unless `SEED_REQUIRE_SIBLING_BINS=1`, which panics with an actionable message.
pub fn resolve_sibling_mcp_for_test(seedd_bin: &Path, expected_tools: &[&str]) -> Option<PathBuf> {
    let mcp_bin = sibling_bin_path(seedd_bin, rsi_common::identity::HELPER_AGENT_MCP);
    match probe_sibling_mcp(&mcp_bin, expected_tools) {
        SiblingMcpProbe::Fresh(path) => Some(path),
        SiblingMcpProbe::Missing(path) => {
            if require_sibling_bins() {
                panic!(
                    "sibling {} is missing while {}=1 (build rsi-common bins first): {}",
                    rsi_common::identity::HELPER_AGENT_MCP,
                    ENV_REQUIRE_SIBLING_BINS,
                    path.display()
                );
            }
            eprintln!(
                "skipping sibling {} subprocess check (missing in target dir; set {}=1 to require): {}",
                rsi_common::identity::HELPER_AGENT_MCP,
                ENV_REQUIRE_SIBLING_BINS,
                path.display()
            );
            None
        }
        SiblingMcpProbe::Stale { path, reason } => {
            if require_sibling_bins() {
                panic!(
                    "sibling {} is stale while {}=1 ({reason}); rebuild rsi-common bins: {}",
                    rsi_common::identity::HELPER_AGENT_MCP,
                    ENV_REQUIRE_SIBLING_BINS,
                    path.display()
                );
            }
            eprintln!(
                "skipping stale sibling {} subprocess check ({reason}; set {}=1 to require): {}",
                rsi_common::identity::HELPER_AGENT_MCP,
                ENV_REQUIRE_SIBLING_BINS,
                path.display()
            );
            None
        }
    }
}

// #9649: Freshness classification for a sibling `seed-rpc --seed` binary.
#[derive(Debug, PartialEq, Eq)]
pub enum SiblingRpcProbe {
    // #9649: Binary exists, advertises all `SEED_VERBS`, matches `--schema`, and passes behavioral probe.
    Fresh(PathBuf),
    // #9649: Binary is absent in the current target directory.
    Missing(PathBuf),
    // #9649: Binary exists in a recycled target dir but lags the current `SEED_VERBS` table or parser.
    Stale { path: PathBuf, reason: String },
}

// #9649: Probe `rpc_bin --seed` via `agent` listing, newest `--schema`, and behavioral check.
pub fn probe_sibling_rpc(rpc_bin: &Path, verbs: &[SeedVerb]) -> SiblingRpcProbe {
    probe_sibling_rpc_with_timeout(rpc_bin, verbs, PROBE_TIMEOUT)
}

// #9649: Probe `rpc_bin --seed` via `agent` listing, newest `--schema`, and offline client-side
// #9649: validation rejecting `{"add":null}` on `AgentSetIssueDependency` under an explicit timeout.
pub fn probe_sibling_rpc_with_timeout(
    rpc_bin: &Path,
    verbs: &[SeedVerb],
    timeout: Duration,
) -> SiblingRpcProbe {
    if !rpc_bin.is_file() {
        return SiblingRpcProbe::Missing(rpc_bin.to_path_buf());
    }
    let mut list_cmd = Command::new(rpc_bin);
    list_cmd
        .args(["--seed", "agent"])
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
    let (list_status, list_stdout_bytes, _) = match run_output_with_timeout(&mut list_cmd, timeout)
    {
        Ok(out) => out,
        Err(reason) => {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!("`--seed agent` {reason}"),
            };
        }
    };
    if !list_status.success() {
        return SiblingRpcProbe::Stale {
            path: rpc_bin.to_path_buf(),
            reason: format!("`--seed agent` exited with {list_status}"),
        };
    }
    let list_stdout = String::from_utf8_lossy(&list_stdout_bytes);
    for verb in verbs {
        if verb.kind == SeedVerbKind::Hook {
            // #9655: Hook-only verbs must NEVER appear in `seed-rpc --seed agent` discovery.
            if list_stdout.contains(verb.method) {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!(
                        "`--seed agent` output must omit hook-only verb `{}`",
                        verb.method
                    ),
                };
            }
        } else if !list_stdout.contains(verb.method) {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!("`--seed agent` output missing `{}`", verb.method),
            };
        }
    }

    let Some(newest) = verbs
        .iter()
        .rev()
        .find(|v| v.kind == SeedVerbKind::AgentControl)
        .or_else(|| verbs.last())
    else {
        return SiblingRpcProbe::Fresh(rpc_bin.to_path_buf());
    };
    let mut schema_cmd = Command::new(rpc_bin);
    schema_cmd
        .args(["--seed", newest.method, "--schema"])
        .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
    let (schema_status, schema_stdout_bytes, _) =
        match run_output_with_timeout(&mut schema_cmd, timeout) {
            Ok(out) => out,
            Err(reason) => {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!("`--seed {} --schema` {reason}", newest.method),
                };
            }
        };
    if !schema_status.success() {
        return SiblingRpcProbe::Stale {
            path: rpc_bin.to_path_buf(),
            reason: format!(
                "`--seed {} --schema` exited with {schema_status}",
                newest.method
            ),
        };
    }
    let env: serde_json::Value = match serde_json::from_slice(&schema_stdout_bytes) {
        Ok(val) => val,
        Err(err) => {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!("invalid `--schema` JSON: {err}"),
            };
        }
    };
    if env["method"] != newest.method || env["parameters"] != newest.parameters() {
        return SiblingRpcProbe::Stale {
            path: rpc_bin.to_path_buf(),
            reason: format!("`--schema` mismatch for `{}`", newest.method),
        };
    }

    if verbs.iter().any(|v| v.method == "AgentSetIssueDependency") {
        // #9649: Behavioral probe: pass a nonexistent `--socket` so a fresh Round-2+ binary fails
        // #9649: client-side validation with `agent_issue_invalid_request`, whereas a stale
        // #9649: Round-1 binary accepts `{"add":null}` and fails trying to open the socket.
        let mut action_cmd = Command::new(rpc_bin);
        action_cmd
            .args([
                "--seed",
                "--socket",
                NONEXISTENT_PROBE_SOCKET,
                "AgentSetIssueDependency",
                "--params",
                S2B_STRING_ONLY_ACTION_PROBE_JSON,
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (probe_status, probe_stdout, _) =
            match run_output_with_timeout(&mut action_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe: {reason}"),
                    };
                }
            };
        let client_rejected = probe_status.code() == Some(1)
            && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                .ok()
                .is_some_and(|body| {
                    body["error"]["code"] == "invalid_input"
                        && body["error"]["reason"] == AGENT_ISSUE_INVALID_REQUEST
                });
        if !client_rejected {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: binary did not reject object `action` client-side with `{AGENT_ISSUE_INVALID_REQUEST}` (status={probe_status})"
                ),
            };
        }
    }

    // #9652: Verify Round-2 `AgentSendMessage` `--schema` advertises `maxLength == 32768` so
    // #9652: recycled Round-1 65536/262144-cap target-pool RPC binaries classify as `Stale`.
    if let Some(send_verb) = verbs.iter().find(|v| v.method == "AgentSendMessage") {
        let mut send_schema_cmd = Command::new(rpc_bin);
        send_schema_cmd
            .args(["--seed", "AgentSendMessage", "--schema"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (schema_status, schema_stdout, _) =
            match run_output_with_timeout(&mut send_schema_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `AgentSendMessage --schema`: {reason}"),
                    };
                }
            };
        let schema_ok = schema_status.success()
            && serde_json::from_slice::<serde_json::Value>(&schema_stdout)
                .ok()
                .is_some_and(|env| {
                    env["method"] == "AgentSendMessage"
                        && env["parameters"] == send_verb.parameters()
                        && env["parameters"]["properties"]["message"]["maxLength"]
                            == SEED_AGENT_MESSAGE_MAX_BYTES
                });
        if !schema_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `AgentSendMessage --schema` does not match Round-2 {SEED_AGENT_MESSAGE_MAX_BYTES}-byte schema"
                ),
            };
        }
        // #9652: Verify Round-2 non-echoing unknown-key parse diagnostic on `AgentSendMessage`.
        let mut unk_cmd = Command::new(rpc_bin);
        unk_cmd
            .args([
                "--seed",
                "--socket",
                NONEXISTENT_PROBE_SOCKET,
                "AgentSendMessage",
                "--params",
                S6B_SEND_UNKNOWN_KEY_PROBE_JSON,
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (unk_status, unk_stdout, _) = match run_output_with_timeout(&mut unk_cmd, timeout) {
            Ok(out) => out,
            Err(reason) => {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!("behavioral probe `AgentSendMessage` unknown-key: {reason}"),
                };
            }
        };
        let unk_ok = unk_status.code() == Some(1)
            && serde_json::from_slice::<serde_json::Value>(&unk_stdout)
                .ok()
                .is_some_and(|body| {
                    body["error"]["code"] == "invalid_input"
                        && body["error"]["reason"] == AGENT_SEND_INVALID_REQUEST
                        && !body["error"]["message"]
                            .as_str()
                            .unwrap_or("")
                            .contains(S6B_UNKNOWN_KEY_SENTINEL)
                });
        if !unk_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: "behavioral probe: `AgentSendMessage` echoed unknown key or skipped client validation".to_string(),
            };
        }
    }

    // #9652: Offline behavioral probe verifying S6b `AgentSendMessage` and `AgentArchiveChild`
    // #9652: reject positional JSON arrays client-side before touching `NONEXISTENT_PROBE_SOCKET`.
    for (method, payload, expected_reason) in [
        (
            "AgentSendMessage",
            S6B_SEND_ARRAY_PROBE_JSON,
            AGENT_SEND_INVALID_REQUEST,
        ),
        (
            "AgentArchiveChild",
            S6B_ARCHIVE_ARRAY_PROBE_JSON,
            AGENT_ARCHIVE_INVALID_REQUEST,
        ),
    ] {
        if !verbs.iter().any(|v| v.method == method) {
            continue;
        }
        let mut s6b_cmd = Command::new(rpc_bin);
        s6b_cmd
            .args([
                "--seed",
                "--socket",
                NONEXISTENT_PROBE_SOCKET,
                method,
                "--params",
                payload,
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (probe_status, probe_stdout, _) = match run_output_with_timeout(&mut s6b_cmd, timeout) {
            Ok(out) => out,
            Err(reason) => {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!("behavioral probe `{method}`: {reason}"),
                };
            }
        };
        let client_rejected = probe_status.code() == Some(1)
            && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                .ok()
                .is_some_and(|body| {
                    body["error"]["code"] == "invalid_input"
                        && body["error"]["reason"] == expected_reason
                });
        if !client_rejected {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `{method}` did not reject array client-side with `{expected_reason}` (status={probe_status})"
                ),
            };
        }
    }

    // #9655: Offline S6c probes: verify `ClaimBoundaryMail` and `ConfirmBoundaryMail` `--schema`
    // #9655: parity, client-side validation (non-empty claim, array confirm, non-echoing unknown key),
    // #9655: and `--seed boundary-mail-hook` subcommand dispatch so pre-S6c binaries classify as `Stale`.
    for hook_method in ["ClaimBoundaryMail", "ConfirmBoundaryMail"] {
        let Some(hook_verb) = verbs.iter().find(|v| v.method == hook_method) else {
            continue;
        };
        let mut hook_schema_cmd = Command::new(rpc_bin);
        hook_schema_cmd
            .args(["--seed", hook_method, "--schema"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (schema_status, schema_stdout, _) =
            match run_output_with_timeout(&mut hook_schema_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `{hook_method} --schema`: {reason}"),
                    };
                }
            };
        let schema_ok = schema_status.success()
            && serde_json::from_slice::<serde_json::Value>(&schema_stdout)
                .ok()
                .is_some_and(|env| {
                    env["method"] == hook_method && env["parameters"] == hook_verb.parameters()
                });
        if !schema_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `{hook_method} --schema` missing or mismatched (pre-S6c binary)"
                ),
            };
        }
    }

    if verbs.iter().any(|v| v.method == "ClaimBoundaryMail") {
        let mut claim_bad_cmd = Command::new(rpc_bin);
        claim_bad_cmd
            .args([
                "--seed",
                "--socket",
                NONEXISTENT_PROBE_SOCKET,
                "ClaimBoundaryMail",
                "--params",
                S6C_CLAIM_EXTRA_PROBE_JSON,
            ])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (probe_status, probe_stdout, _) =
            match run_output_with_timeout(&mut claim_bad_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `ClaimBoundaryMail`: {reason}"),
                    };
                }
            };
        let rejected = probe_status.code() == Some(1)
            && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                .ok()
                .is_some_and(|body| {
                    body["error"]["code"] == "invalid_input"
                        && body["error"]["reason"] == BOUNDARY_MAIL_INVALID_REQUEST
                });
        if !rejected {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `ClaimBoundaryMail` did not reject extra fields with `{BOUNDARY_MAIL_INVALID_REQUEST}` (status={probe_status})"
                ),
            };
        }
    }

    if verbs.iter().any(|v| v.method == "ConfirmBoundaryMail") {
        for (label, payload, check_no_echo) in [
            ("array", S6C_CONFIRM_ARRAY_PROBE_JSON, false),
            ("unknown-key", S6C_CONFIRM_UNKNOWN_KEY_PROBE_JSON, true),
        ] {
            let mut confirm_bad_cmd = Command::new(rpc_bin);
            confirm_bad_cmd
                .args([
                    "--seed",
                    "--socket",
                    NONEXISTENT_PROBE_SOCKET,
                    "ConfirmBoundaryMail",
                    "--params",
                    payload,
                ])
                .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
            let (probe_status, probe_stdout, _) =
                match run_output_with_timeout(&mut confirm_bad_cmd, timeout) {
                    Ok(out) => out,
                    Err(reason) => {
                        return SiblingRpcProbe::Stale {
                            path: rpc_bin.to_path_buf(),
                            reason: format!(
                                "behavioral probe `ConfirmBoundaryMail` ({label}): {reason}"
                            ),
                        };
                    }
                };
            let rejected = probe_status.code() == Some(1)
                && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                    .ok()
                    .is_some_and(|body| {
                        body["error"]["code"] == "invalid_input"
                            && body["error"]["reason"] == BOUNDARY_MAIL_INVALID_REQUEST
                            && (!check_no_echo
                                || !body["error"]["message"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains(S6C_UNKNOWN_KEY_SENTINEL))
                    });
            if !rejected {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `ConfirmBoundaryMail` ({label}) failed client validation or echoed unknown key (status={probe_status})"
                    ),
                };
            }
        }

        // #9655: Verify `seed-rpc --seed boundary-mail-hook --mail-only` routes into the hook
        // #9655: subcommand offline using a `PreToolUse` `AskUserQuestion` event (zero socket I/O).
        let deadline = Instant::now() + timeout;
        let mut child = match Command::new(rpc_bin)
            .args(["--seed", "boundary-mail-hook", "--mail-only"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .env(
                rsi_common::identity::ENV_DAEMON_SOCKET_PATH,
                NONEXISTENT_PROBE_SOCKET,
            )
            .env(rsi_common::identity::ENV_SOCKET, NONEXISTENT_PROBE_SOCKET)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe `--seed boundary-mail-hook`: spawn failed: {err}"
                    ),
                };
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(S6C_HOOK_OFFLINE_PROBE_STDIN.as_bytes());
            let _ = stdin.flush();
        }
        let stdout_rx = child.stdout.take().map(|mut pipe| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
            rx
        });
        let stderr_rx = child.stderr.take().map(|mut pipe| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
            rx
        });
        let status = match wait_until_deadline(&mut child, deadline, timeout) {
            Ok(status) => status,
            Err(reason) => {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!("behavioral probe `--seed boundary-mail-hook`: {reason}"),
                };
            }
        };
        let stdout_bytes = match stdout_rx {
            Some(rx) => match recv_pipe_until_deadline(rx, deadline, timeout, "stdout") {
                Ok(bytes) => bytes,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `--seed boundary-mail-hook`: {reason}"),
                    };
                }
            },
            None => Vec::new(),
        };
        if let Some(rx) = stderr_rx
            && let Err(reason) = recv_pipe_until_deadline(rx, deadline, timeout, "stderr")
        {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!("behavioral probe `--seed boundary-mail-hook`: {reason}"),
            };
        }
        let hook_ok = status.success()
            && serde_json::from_slice::<serde_json::Value>(&stdout_bytes)
                .ok()
                .is_some_and(|v| {
                    v["hookSpecificOutput"]["hookEventName"] == "PreToolUse"
                        && v["hookSpecificOutput"]["permissionDecision"] == "deny"
                });
        if !hook_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `--seed boundary-mail-hook` did not execute hook subcommand (status={status})"
                ),
            };
        }
    }

    // #9661: Offline S4b probes: verify `AgentScheduleWake`, `AgentListWakes`, and
    // #9661: `AgentCancelWake` `--schema` parity plus client-side non-echoing unknown-key,
    // #9661: positional-array, and dual-selector refusals before touching socket.
    for wake_method in ["AgentScheduleWake", "AgentListWakes", "AgentCancelWake"] {
        let Some(wake_verb) = verbs.iter().find(|v| v.method == wake_method) else {
            continue;
        };
        let mut wake_schema_cmd = Command::new(rpc_bin);
        wake_schema_cmd
            .args(["--seed", wake_method, "--schema"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (schema_status, schema_stdout, _) =
            match run_output_with_timeout(&mut wake_schema_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `{wake_method} --schema`: {reason}"),
                    };
                }
            };
        let schema_ok = schema_status.success()
            && serde_json::from_slice::<serde_json::Value>(&schema_stdout)
                .ok()
                .is_some_and(|env| {
                    env["method"] == wake_method && env["parameters"] == wake_verb.parameters()
                });
        if !schema_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `{wake_method} --schema` missing or mismatched (pre-S4b binary)"
                ),
            };
        }
    }

    if verbs.iter().any(|v| v.method == "AgentScheduleWake") {
        for (method, label, payload, check_no_echo) in [
            (
                "AgentScheduleWake",
                "array",
                S4B_SCHEDULE_ARRAY_PROBE_JSON,
                false,
            ),
            (
                "AgentScheduleWake",
                "unknown-key",
                S4B_SCHEDULE_UNKNOWN_KEY_PROBE_JSON,
                true,
            ),
            (
                "AgentCancelWake",
                "dual-selector",
                S4B_CANCEL_BOTH_PROBE_JSON,
                false,
            ),
        ] {
            let mut wake_cmd = Command::new(rpc_bin);
            wake_cmd
                .args([
                    "--seed",
                    "--socket",
                    NONEXISTENT_PROBE_SOCKET,
                    method,
                    "--params",
                    payload,
                ])
                .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
            let (probe_status, probe_stdout, _) =
                match run_output_with_timeout(&mut wake_cmd, timeout) {
                    Ok(out) => out,
                    Err(reason) => {
                        return SiblingRpcProbe::Stale {
                            path: rpc_bin.to_path_buf(),
                            reason: format!("behavioral probe `{method}` ({label}): {reason}"),
                        };
                    }
                };
            let rejected = probe_status.code() == Some(1)
                && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                    .ok()
                    .is_some_and(|body| {
                        body["error"]["code"] == "invalid_input"
                            && body["error"]["reason"] == AGENT_WAKE_INVALID_REQUEST
                            && (!check_no_echo
                                || !body["error"]["message"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains(S4B_UNKNOWN_KEY_SENTINEL))
                    });
            if !rejected {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `{method}` ({label}) failed client validation or echoed unknown key (status={probe_status})"
                    ),
                };
            }
        }
    }

    // #9664: Offline S4a probes: verify `--schema` parity for all 4 job verbs plus client-side
    // #9664: `--features`, leading-`-` filter flag smuggling, and non-echoing unknown-key checks.
    for job_method in [
        "AgentSubmitJob",
        "AgentGetJob",
        "AgentListJobs",
        "AgentCancelJob",
    ] {
        let Some(job_verb) = verbs.iter().find(|v| v.method == job_method) else {
            continue;
        };
        let mut job_schema_cmd = Command::new(rpc_bin);
        job_schema_cmd
            .args(["--seed", job_method, "--schema"])
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
        let (schema_status, schema_stdout, _) =
            match run_output_with_timeout(&mut job_schema_cmd, timeout) {
                Ok(out) => out,
                Err(reason) => {
                    return SiblingRpcProbe::Stale {
                        path: rpc_bin.to_path_buf(),
                        reason: format!("behavioral probe `{job_method} --schema`: {reason}"),
                    };
                }
            };
        let schema_ok = schema_status.success()
            && serde_json::from_slice::<serde_json::Value>(&schema_stdout)
                .ok()
                .is_some_and(|env| {
                    env["method"] == job_method && env["parameters"] == job_verb.parameters()
                });
        if !schema_ok {
            return SiblingRpcProbe::Stale {
                path: rpc_bin.to_path_buf(),
                reason: format!(
                    "behavioral probe: `{job_method} --schema` missing or mismatched (pre-S4a binary)"
                ),
            };
        }
    }

    if verbs.iter().any(|v| v.method == "AgentSubmitJob") {
        for (method, label, payload, expected_reason, check_no_echo) in [
            (
                "AgentSubmitJob",
                "features",
                S4A_SUBMIT_FEATURES_PROBE_JSON,
                AGENT_JOB_INVALID_REQUEST,
                false,
            ),
            (
                "AgentSubmitJob",
                "flag-smuggle",
                S4A_SUBMIT_FLAG_SMUGGLE_PROBE_JSON,
                AGENT_JOB_INVALID_REQUEST,
                false,
            ),
            (
                "AgentSubmitJob",
                "unknown-key",
                S4A_SUBMIT_UNKNOWN_KEY_PROBE_JSON,
                AGENT_JOB_INVALID_REQUEST,
                true,
            ),
            (
                "AgentScheduleWake",
                "when-unknown-key",
                S4A_WAKE_WHEN_UNKNOWN_KEY_PROBE_JSON,
                AGENT_WAKE_INVALID_REQUEST,
                true,
            ),
        ] {
            let mut job_cmd = Command::new(rpc_bin);
            job_cmd
                .args([
                    "--seed",
                    "--socket",
                    NONEXISTENT_PROBE_SOCKET,
                    method,
                    "--params",
                    payload,
                ])
                .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1");
            let (probe_status, probe_stdout, _) =
                match run_output_with_timeout(&mut job_cmd, timeout) {
                    Ok(out) => out,
                    Err(reason) => {
                        return SiblingRpcProbe::Stale {
                            path: rpc_bin.to_path_buf(),
                            reason: format!("behavioral probe `{method}` ({label}): {reason}"),
                        };
                    }
                };
            let rejected = probe_status.code() == Some(1)
                && serde_json::from_slice::<serde_json::Value>(&probe_stdout)
                    .ok()
                    .is_some_and(|body| {
                        body["error"]["code"] == "invalid_input"
                            && body["error"]["reason"] == expected_reason
                            && (!check_no_echo
                                || !body["error"]["message"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains(S4A_UNKNOWN_KEY_SENTINEL))
                    });
            if !rejected {
                return SiblingRpcProbe::Stale {
                    path: rpc_bin.to_path_buf(),
                    reason: format!(
                        "behavioral probe: `{method}` ({label}) failed client validation or echoed unknown key (status={probe_status})"
                    ),
                };
            }
        }
    }

    SiblingRpcProbe::Fresh(rpc_bin.to_path_buf())
}

// #9649: Resolve sibling `seed-rpc` for subprocess parity checks: skip cleanly when absent
// #9649: or stale unless `SEED_REQUIRE_SIBLING_BINS=1`, which panics with an actionable message.
pub fn resolve_sibling_rpc_for_test(seedd_bin: &Path, verbs: &[SeedVerb]) -> Option<PathBuf> {
    let rpc_bin = sibling_bin_path(seedd_bin, rsi_common::identity::HELPER_RPC);
    match probe_sibling_rpc(&rpc_bin, verbs) {
        SiblingRpcProbe::Fresh(path) => Some(path),
        SiblingRpcProbe::Missing(path) => {
            if require_sibling_bins() {
                panic!(
                    "sibling {} is missing while {}=1 (build rsi-common bins first): {}",
                    rsi_common::identity::HELPER_RPC,
                    ENV_REQUIRE_SIBLING_BINS,
                    path.display()
                );
            }
            eprintln!(
                "skipping sibling {} subprocess check (missing in target dir; set {}=1 to require): {}",
                rsi_common::identity::HELPER_RPC,
                ENV_REQUIRE_SIBLING_BINS,
                path.display()
            );
            None
        }
        SiblingRpcProbe::Stale { path, reason } => {
            if require_sibling_bins() {
                panic!(
                    "sibling {} is stale while {}=1 ({reason}); rebuild rsi-common bins: {}",
                    rsi_common::identity::HELPER_RPC,
                    ENV_REQUIRE_SIBLING_BINS,
                    path.display()
                );
            }
            eprintln!(
                "skipping stale sibling {} subprocess check ({reason}; set {}=1 to require): {}",
                rsi_common::identity::HELPER_RPC,
                ENV_REQUIRE_SIBLING_BINS,
                path.display()
            );
            None
        }
    }
}
