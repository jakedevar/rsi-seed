//! The source inputs of the Rust runner's build stamp (#4147): read by
//! `rsi-repo-guards` (its `build.rs` and `source_stamp`) and by the daemon's
//! Git-object reader (`rsid::agent_jobs::rust_tool`), so the two cannot
//! acquire different lists. It lives here because the daemon keeps no
//! production edge to `rsi-repo-guards` (#451, #4189); the runner links this
//! crate, so its sources are stamp inputs too.
//!
//! The daemon compares a revision's copy of this file with [`SPEC_SOURCE`]
//! byte for byte: any edit here is an input-set change, and the daemon must
//! be redeployed before it can prove a revision carrying the edit.
use std::path::Path;

pub const FILES: &[&str] = &[
    "crates/rsi-common/src/macos_lifecycle.sb",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "crates/rsi-repo-guards/Cargo.toml",
    "crates/rsi-repo-guards/build.rs",
    "crates/rsi-scoped-receipt/Cargo.toml",
];
/// Every `.rs` file below each of these directories is an input.
pub const SOURCE_DIRS: &[&str] = &[
    "crates/rsi-repo-guards/src",
    "crates/rsi-scoped-receipt/src",
];
pub const SPEC_PATH: &str = "crates/rsi-scoped-receipt/src/runner_inputs.rs";
/// Where earlier revisions kept this specification (#4146). A revision with
/// one of these and no [`SPEC_PATH`] selects a different input set.
pub const LEGACY_SPEC_PATHS: &[&str] = &["crates/rsi-repo-guards/src/stamp_inputs.rs"];
/// This file's own text, the specification the daemon was built with.
pub const SPEC_SOURCE: &str = include_str!("runner_inputs.rs");

pub fn includes(path: &Path) -> bool {
    FILES.iter().any(|file| path == Path::new(file))
        || (SOURCE_DIRS.iter().any(|dir| path.starts_with(dir))
            && path.extension().is_some_and(|ext| ext == "rs"))
}

pub fn order(a: &str, b: &str) -> std::cmp::Ordering {
    Path::new(a).cmp(Path::new(b))
}
