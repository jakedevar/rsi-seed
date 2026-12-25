//! Usage: cargo run -p rsi-common --example credential_guard_corpus -- [REPO_ROOT]
//! Format: one `credential-file<TAB>line` or `other<TAB>line` per refused corpus line, then `key=value` totals.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let root = std::env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    rsi_common::credential_guard_corpus::run(&root)
}
