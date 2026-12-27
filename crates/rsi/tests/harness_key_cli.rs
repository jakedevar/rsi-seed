#![cfg(unix)]
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixListener};
use std::process::{Command, Stdio};

#[test]
fn key_command_reads_only_stdin_9680() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let operator = home.join("daemon.operator-key");
    std::fs::write(&operator, [7_u8; 32]).unwrap();
    let socket = home.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    for path in [operator, socket] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let server = std::thread::spawn(move || {
        for method in ["SetHarnessKey", "SetHarnessKey", "ClearHarnessKey"] {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], method);
            assert!(req["operator_key"].is_string());
            assert_eq!(req["params"]["route"], "sample");
            if method == "SetHarnessKey" {
                assert!(req["params"]["key"] == "made-up-stdin-9680");
            } else {
                assert!(req["params"].get("key").is_none());
            }
            writeln!(stream.get_mut(),"{}",json!({"jsonrpc":"2.0","id":req["id"],"result":[{"route":"sample","slot":"example","is_set":false,"set_at":null}]})).unwrap();
        }
    });
    for action in ["set", "set", "clear"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_seed"));
        command
            .env_clear()
            .env("HOME", &home)
            .env("SEED_HOME", &home)
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .args(["key", action, "sample"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if action == "set" {
            writeln!(child.stdin.take().unwrap(), "made-up-stdin-9680").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        for data in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(data).contains("made-up-stdin-9680"));
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    server.join().unwrap();
}
