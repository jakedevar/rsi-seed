//! Exercise the documented check-only path against committed HEAD.

use std::path::Path;
use std::process::Command;

#[test]
fn standalone_export_is_clean() {
    let root = Path::new(rsi_common::manifest_dir!()).join("../..");
    if !root.join("crates/seedd").exists() {
        return; // Standalone protocol split (#9627).
    }
    let output = Command::new("scripts/seed/rehearse-export.sh")
        .current_dir(root)
        .arg("--check-only")
        .output()
        .expect("run the standalone export rehearsal");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
