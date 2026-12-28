//! Check the cleanup of `scripts/seed/prove-upgrade.sh` with a terminal on
//! standard input, where `rm` asks before removing a write-protected file.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The script's own `cleanup` function, or `None` in the standalone protocol
/// export, which ships this crate without the Seed scripts.
fn cleanup_function() -> Option<String> {
    let workspace = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !workspace.join("crates/seedd").exists() {
        return None;
    }
    let script = fs::read_to_string(workspace.join("scripts/seed/prove-upgrade.sh"))
        .expect("read scripts/seed/prove-upgrade.sh");
    let start = script.find("\ncleanup() {\n").expect("cleanup function") + 1;
    let length = script[start..].find("\n}\n").expect("end of cleanup") + 3;
    Some(script[start..start + length].to_owned())
}

/// Runs `cleanup` on `root` under a time limit, with a pseudo-terminal as
/// standard input. The stubbed snapshot reports the bundles as unchanged.
fn run_cleanup(cleanup: &str, scratch: &Path, root: &Path) -> Output {
    let harness = scratch.join("harness.sh");
    fs::write(
        &harness,
        format!(
            "set -euo pipefail\n\
             [[ -t 0 ]] || {{ echo 'standard input is not a terminal'; exit 3; }}\n\
             snapshot() {{ echo same; }}\n\
             before=same\n\
             root=$1\n\
             {cleanup}\
             trap cleanup EXIT\n"
        ),
    )
    .expect("write harness");
    let mut child = Command::new("/usr/bin/timeout")
        .args(["-k", "5", "20", "/usr/bin/script", "-qec"])
        .args([r#"/bin/bash -p "$HARNESS" "$ROOT""#, "/dev/null"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/sh")
        .env("HARNESS", &harness)
        .env("ROOT", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run script(1) under timeout");
    // Held open so that a question waits for an answer, as it does at a keyboard.
    let _keyboard = child.stdin.take();
    child.wait_with_output().expect("wait for cleanup")
}

/// Status 124 is the time limit.
fn report(out: &Output) -> String {
    format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn cleanup_removes_a_write_protected_file_without_asking() {
    let Some(cleanup) = cleanup_function() else {
        return;
    };
    let scratch = tempfile::tempdir().expect("scratch");
    let root = scratch.path().join("root");
    fs::create_dir_all(root.join("objects")).expect("create root");
    let object = root.join("objects/blob");
    fs::write(&object, "blob").expect("write object");
    fs::set_permissions(&object, fs::Permissions::from_mode(0o400)).expect("protect object");

    let out = run_cleanup(&cleanup, scratch.path(), &root);

    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("U6 PASS"),
        "{}",
        report(&out)
    );
    assert!(!root.exists(), "{}", report(&out));
}

#[test]
fn cleanup_fails_u6_when_the_root_cannot_be_removed() {
    let Some(cleanup) = cleanup_function() else {
        return;
    };
    let scratch = tempfile::tempdir().expect("scratch");
    let parent = scratch.path().join("locked");
    let root = parent.join("root");
    fs::create_dir_all(&root).expect("create root");
    // A directory cannot be removed from a write-protected parent.
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).expect("protect parent");

    let out = run_cleanup(&cleanup, scratch.path(), &root);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).expect("unprotect parent");

    assert_eq!(out.status.code(), Some(1), "{}", report(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("U6 FAIL"),
        "{}",
        report(&out)
    );
    assert!(root.exists(), "{}", report(&out));
}
