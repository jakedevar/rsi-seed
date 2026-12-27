//! #9680: the try-it launcher refuses a redirected key file before it starts.
#![cfg(unix)]

use std::process::Command;

#[test]
fn the_launcher_refuses_a_redirected_key_file_9680() {
    let script =
        std::fs::read_to_string(rsi_common::manifest_dir!("/../../scripts/seed/try-it.sh"))
            .unwrap();
    // Run the launcher's own link check, not a copy of it.
    let start = script.find("for path in \"$repo\" \"$sock\"").unwrap();
    let end = start + script[start..].find("\ndone\n").unwrap() + "\ndone\n".len();
    let check = format!(
        "set -eu\ndie() {{ echo \"$*\" >&2; exit 1; }}\nrepo=$1/repo sock=$1/sock home=$1/home\n{}",
        &script[start..end]
    );
    for name in [
        "daemon.operator-key",
        "daemon.harness-keys",
        "daemon.harness-keys.pending",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.path().join("home").join(name)).unwrap();
        let out = Command::new("bash")
            .args(["-c", &check, "check"])
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name} was accepted");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Refusing redirected path"));
    }
}
