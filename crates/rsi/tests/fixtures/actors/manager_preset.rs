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
        die("unsupported manager fixture invocation");
    }

    let prompt = read_prompt("manager");
    let session_id = rsi_common::identity::env_var(rsi_common::identity::ENV_SESSION_ID)
        .unwrap_or_else(|_| "unknown".into());
    emit(&json!({"type": "thread.started", "thread_id": format!("manager-fixture-{session_id}")}));
    if prompt.contains("MANAGER_PRESET_E2E_ACTOR") {
        let request_path = fixture_bin.join("manager-action.json");
        wait_until(Duration::from_secs(90), || request_path.exists());
        if !request_path.exists() {
            die("manager fixture timed out awaiting UI save");
        }
        let socket_path = resolve(
            &rsi_common::identity::env_var(rsi_common::identity::ENV_DAEMON_SOCKET_PATH)
                .unwrap_or_default(),
        );
        if !socket_path.starts_with(&fixture_root)
            || !has_non_empty_env(rsi_common::identity::ENV_SESSION_TOKEN)
        {
            die("manager fixture refused a non-isolated or unattributed socket");
        }

        let params: Value = std::fs::read_to_string(&request_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| die("manager fixture could not parse its action file"));
        let reply = rpc(&socket_path, "AgentManagerControl", &params);
        if let Err(e) = std::fs::write(
            fixture_bin.join("manager-action-result.json"),
            reply.to_string(),
        ) {
            die(&format!("manager fixture could not save its receipt: {e}"));
        }
        if reply.get("error").is_some() {
            die("manager fixture action was refused; inspect its saved receipt");
        }
        let operation_id = reply["result"]["operation_id"].clone();
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            let view = rpc(
                &socket_path,
                "AgentManagerGetAction",
                &json!({"operation_id": operation_id}),
            );
            write_json_atomic(
                &fixture_bin,
                "manager-action-view.pending",
                "manager-action-view.json",
                &view,
            );
            let state = view["result"]["state"].as_str();
            if view.get("error").is_some() || !matches!(state, Some("queued" | "running")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    } else if prompt.contains("Manager preset child fixture") {
        if !wait_until(Duration::from_secs(90), || {
            fixture_bin.join("manager-child.release").exists()
        }) {
            die("manager child fixture timed out awaiting confirmation release");
        }
    }

    emit_codex_finish("scripted manager fixture finished");
}
