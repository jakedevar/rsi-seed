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

use rsi_common::seed_verbs::{AGENT_ISSUE_INVALID_REQUEST, SeedVerb, SeedVerbKind};

// #9649: Environment toggle requiring fresh sibling binaries instead of skipping stale target-pool copies.
pub const ENV_REQUIRE_SIBLING_BINS: &str = "SEED_REQUIRE_SIBLING_BINS";

// #9649: Default bounded timeout for sibling binary freshness probes so a hung binary cannot stall tests.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

// #9649: Offline probe payload distinguishing Round-2+ string-only `action` validation from stale
// #9649: Round-1 binaries that already advertise all 17 verbs but still accept `{"add":null}`.
const S2B_STRING_ONLY_ACTION_PROBE_JSON: &str = r#"{"display_number":2,"blocked_by_display_number":1,"action":{"add":null},"idempotency_key":"probe"}"#;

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

    let list_req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let mut write_res = writeln!(stdin, "{list_req}");
    if write_res.is_ok() && check_s2b_action {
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
        write_res = writeln!(stdin, "{call_req}");
    }
    if write_res.is_ok() {
        write_res = stdin.flush();
    }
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
        if !list_stdout.contains(verb.method) {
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
