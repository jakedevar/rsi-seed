//! #9757: run the tests of scripts/seed/land.sh with stock Bash.

use std::path::Path;
use std::process::Command;

#[test]
fn landing_script() {
    let script = Path::new(rsi_common::manifest_dir!()).join("../../scripts/seed/land-test.sh");
    // The protocol-only export carries this crate without the Seed scripts.
    if !script.exists() && !script.with_file_name("verify.json").exists() {
        return;
    }
    let status = Command::new("/bin/bash").arg(&script).status().unwrap();
    assert!(status.success(), "{} failed", script.display());
}
