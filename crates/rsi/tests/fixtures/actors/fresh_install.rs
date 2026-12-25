#[path = "common.rs"]
mod common;

use common::*;
use serde_json::json;
use std::{io::BufRead, sync::mpsc, time::Duration};

fn main() {
    rsi_common::identity::enter_process();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!("2.1.0 (Claude Code)");
        return;
    }

    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lines = stdin.lock();
        loop {
            let mut line = String::new();
            match lines.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut prompt_len = 0usize;
    while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(500)) {
        prompt_len += chunk.chars().count();
        if prompt_len as u64 > PROMPT_BOUND {
            die("claude fixture prompt exceeded its bound");
        }
    }

    let sid = "fresh-install-fixture-session";
    let usage = json!({
        "input_tokens": 12, "output_tokens": 6,
        "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0
    });
    emit(&json!({
        "type": "system", "subtype": "init", "session_id": sid,
        "model": "claude-sonnet-5-5", "tools": [], "cwd": "."
    }));
    emit(&json!({
        "type": "assistant", "session_id": sid,
        "message": {
            "id": "msg_fixture", "role": "assistant", "model": "claude-sonnet-5-5",
            "content": [{"type": "text", "text": "scripted fresh-install fixture ready"}],
            "usage": usage
        }
    }));
    emit(&json!({
        "type": "result", "subtype": "success", "is_error": false,
        "result": "scripted fresh-install fixture ready", "session_id": sid,
        "total_cost_usd": 0, "duration_ms": 1, "num_turns": 1, "usage": usage
    }));
    std::process::exit(0);
}
