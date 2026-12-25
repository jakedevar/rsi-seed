#![allow(dead_code)]

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process,
    time::{Duration, Instant},
};

pub const PROMPT_BOUND: u64 = 262_144;

pub fn die(message: &str) -> ! {
    eprintln!("{message}");
    process::exit(1);
}

pub fn fixture_bin() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|e| die(&format!("current_exe: {e}")));
    let exe = exe.canonicalize().unwrap_or(exe);
    exe.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| die("fixture binary has no parent directory"))
}

pub fn resolve(path: &str) -> PathBuf {
    let raw = if path.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        PathBuf::from(path)
    };
    raw.canonicalize().unwrap_or_else(|_| {
        if raw.is_absolute() {
            raw
        } else {
            std::env::current_dir().unwrap_or_default().join(raw)
        }
    })
}

pub fn emit(event: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

pub fn read_prompt(label: &str) -> String {
    let mut buf = Vec::new();
    let _ = std::io::stdin()
        .lock()
        .take(PROMPT_BOUND + 1)
        .read_to_end(&mut buf);
    if buf.len() as u64 > PROMPT_BOUND {
        die(&format!("{label} fixture prompt exceeded its bound"));
    }
    String::from_utf8_lossy(&buf).into_owned()
}

pub fn answer_codex_probe(args: &[String], fixture_bin: &Path) {
    if args == ["--version"] {
        println!("codex-cli 0.155.1");
        process::exit(0);
    }
    if args == ["debug", "models", "--bundled"] {
        match std::fs::read_to_string(fixture_bin.join("codex-models.json")) {
            Ok(text) => println!("{text}"),
            Err(e) => die(&format!("codex-models.json: {e}")),
        }
        process::exit(0);
    }
}

pub fn emit_codex_finish(message: &str) {
    emit(&json!({
        "type": "item.completed",
        "item": {"type": "agent_message", "text": message}
    }));
    emit(&json!({
        "type": "turn.completed",
        "usage": {"input_tokens": 20, "cached_input_tokens": 0, "output_tokens": 8}
    }));
}

pub fn has_non_empty_env(name: &str) -> bool {
    rsi_common::identity::env_var(name)
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

#[cfg(unix)]
pub fn rpc(socket_path: &Path, method: &str, params: &Value) -> Value {
    use std::os::unix::net::UnixStream;

    let token =
        rsi_common::identity::env_var(rsi_common::identity::ENV_SESSION_TOKEN).unwrap_or_default();
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        "session_token": token,
    });
    let timeout = Some(Duration::from_secs(15));
    let mut conn = UnixStream::connect(socket_path)
        .unwrap_or_else(|e| die(&format!("fixture could not reach the daemon socket: {e}")));
    let _ = conn.set_read_timeout(timeout);
    let _ = conn.set_write_timeout(timeout);
    let mut frame = request.to_string().into_bytes();
    frame.push(b'\n');
    if let Err(e) = conn.write_all(&frame) {
        die(&format!("fixture could not send its request: {e}"));
    }
    let mut line = String::new();
    if let Err(e) = BufReader::new(conn).read_line(&mut line) {
        die(&format!("fixture could not read its reply: {e}"));
    }
    serde_json::from_str(&line).unwrap_or_else(|e| die(&format!("fixture reply was not JSON: {e}")))
}

#[cfg(not(unix))]
pub fn rpc(_socket_path: &Path, _method: &str, _params: &Value) -> Value {
    die("fixture daemon sockets are Unix-only")
}

pub fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn write_json_atomic(dir: &Path, pending: &str, name: &str, value: &Value) {
    let tmp = dir.join(pending);
    if let Err(e) = std::fs::write(&tmp, value.to_string()) {
        die(&format!("fixture could not write {pending}: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, dir.join(name)) {
        die(&format!("fixture could not publish {name}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_reply_is_readable_after_publication() {
        let dir = tempfile::tempdir().unwrap();
        let reply = json!({"result": {"state": "completed"}});
        write_json_atomic(dir.path(), "reply.pending", "reply.json", &reply);
        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("reply.json")).unwrap()).unwrap();
        assert_eq!(saved, reply);
        assert!(wait_until(Duration::from_millis(100), || dir
            .path()
            .join("reply.json")
            .exists()));
    }
}
