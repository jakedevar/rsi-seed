//! #9681: End-to-end check for `scripts/seed/smoke-session.sh` (statement 7):
//! stand-in mode, one session, expects the stand-in's reply, and leaves no
//! temporary root, socket, or daemon behind.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use sha2::{Digest, Sha256};
use support::disk_scratch;
use uuid::Uuid;

fn workspace_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!())
        .ancestors()
        .nth(2)
        .expect("workspace root is two levels above crates/seedd")
        .to_path_buf()
}

fn stage_bundle(scratch: &Path) -> PathBuf {
    let bundle = scratch.join("bundle");
    fs::create_dir_all(&bundle).expect("create bundle dir");
    let seedd_src = PathBuf::from(env!("CARGO_BIN_EXE_seedd"));
    let target_dir = seedd_src
        .parent()
        .expect("seedd binary has a parent directory");
    let required = ["seedd", "seed-rpc"];
    let optional = ["seed-agent-mcp", "seed-turn-shim", "seed"];
    let mut sums = String::new();

    for name in required {
        let src = if name == "seedd" {
            seedd_src.clone()
        } else {
            target_dir.join(name)
        };
        assert!(
            src.is_file(),
            "missing required helper binary `{name}` at {}",
            src.display()
        );
        let dst = bundle.join(name);
        fs::copy(&src, &dst).unwrap_or_else(|err| panic!("copy {name}: {err}"));
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        let digest = hex::encode(Sha256::digest(fs::read(&dst).expect("read staged binary")));
        sums.push_str(&format!("{digest}  {name}\n"));
    }
    for name in optional {
        let src = target_dir.join(name);
        if src.is_file() {
            let dst = bundle.join(name);
            fs::copy(&src, &dst).unwrap_or_else(|err| panic!("copy {name}: {err}"));
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
            let digest = hex::encode(Sha256::digest(fs::read(&dst).expect("read staged binary")));
            sums.push_str(&format!("{digest}  {name}\n"));
        }
    }
    fs::write(bundle.join("SHA256SUMS"), sums).expect("write SHA256SUMS");
    bundle.canonicalize().expect("canonical bundle dir")
}

#[test]
fn smoke_session_passes_in_standin_mode_and_cleans_up() {
    let scratch = disk_scratch();
    let bundle = stage_bundle(scratch.path());
    let runs_dir = scratch.path().join("smoke-runs");
    fs::create_dir_all(&runs_dir).expect("create runs_dir");
    fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let script = workspace_root().join("scripts/seed/smoke-session.sh");
    let out = Command::new(&script)
        .arg(&bundle)
        .env_remove("SEED_HOME")
        .env_remove("SEED_SOCKET")
        .env_remove("SEED_DAEMON_SOCKET_PATH")
        .env_remove("SEED_SANDBOX_BASE")
        .env_remove("SEED_SESSION_TOKEN")
        .env_remove("SEED_SESSION_ID")
        .env("SEED_RUN_TMPDIR", &runs_dir)
        .env("LANG", "C.UTF-8")
        .output()
        .expect("run scripts/seed/smoke-session.sh");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "smoke-session.sh failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    let json: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("smoke-session stdout not JSON ({err}): {stdout}"));
    Uuid::parse_str(json["session_id"].as_str().expect("session_id")).expect("valid uuid");
    assert_eq!(json["status"], "Completed");
    assert_eq!(json["reason"], "completed");
    assert_eq!(json["timed_out"], false);
    assert_eq!(json["last_reply"], "PONG from the stand-in provider");

    let leftovers: Vec<_> = fs::read_dir(&runs_dir)
        .expect("read runs_dir")
        .map(|e| e.expect("entry").path())
        .collect();
    assert!(
        leftovers.is_empty(),
        "smoke-session.sh left temp files behind: {leftovers:?}"
    );
}
