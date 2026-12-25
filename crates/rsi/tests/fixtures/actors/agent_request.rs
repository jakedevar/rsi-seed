#[path = "common.rs"]
mod common;

use common::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn main() {
    rsi_common::identity::enter_process();
    let fixture_bin = fixture_bin();
    let fixture_root = fixture_bin
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    answer_codex_probe(&args, &fixture_bin);
    if args.first().map(String::as_str) != Some("exec") {
        die("unsupported agent fixture invocation");
    }

    let prompt = read_prompt("agent");
    let session_id = rsi_common::identity::env_var(rsi_common::identity::ENV_SESSION_ID)
        .unwrap_or_else(|_| "unknown".into());
    emit(&json!({"type": "thread.started", "thread_id": format!("agent-fixture-{session_id}")}));
    if prompt.contains("AGENT_PROJECT_E2E_ACTOR") {
        let socket_path = resolve(
            &rsi_common::identity::env_var(rsi_common::identity::ENV_DAEMON_SOCKET_PATH)
                .unwrap_or_default(),
        );
        let tmp_root = resolve("/tmp");
        let isolated_tmp = socket_path.parent().is_some_and(|parent| {
            parent.parent() == Some(tmp_root.as_path())
                && parent
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("rsi-"))
        });
        if !socket_path.starts_with(&fixture_root) && !isolated_tmp {
            die("agent fixture refused a non-isolated socket");
        }
        if !has_non_empty_env(rsi_common::identity::ENV_SESSION_TOKEN) {
            die("agent fixture refused an unattributed session");
        }
        let deadline = Instant::now() + Duration::from_secs(240);
        let mut served = 0;
        while Instant::now() < deadline && served < 4 {
            let request_path = fixture_bin.join(format!("agent-request-{served}.json"));
            if !request_path.exists() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let body: Value = std::fs::read_to_string(&request_path)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_else(|| die("agent fixture could not parse its request file"));
            let reply = rpc(
                &socket_path,
                body["method"].as_str().unwrap_or_default(),
                &body["params"],
            );
            write_json_atomic(
                &fixture_bin,
                &format!("agent-result-{served}.tmp"),
                &format!("agent-result-{served}.json"),
                &reply,
            );
            served += 1;
        }
    }

    emit_codex_finish("scripted agent fixture finished");
}
