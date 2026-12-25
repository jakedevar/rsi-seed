//! The OS half of worker provider filesystem isolation (hub #6613 slice 1).
//!
//! The pure policy, setting and status types are in
//! `rsi_common::worker_fs_isolation`; the process-wide status state is in
//! `rsid-leaf` (`worker_fs_isolation::state`), which re-exports these modules
//! at `rsid_leaf::worker_fs_isolation::{canary, git_roots, host, landlock}`.
//!
//! - [`git_roots`]: the authenticated linked-worktree and build-wrapper roots
//!   (shared with the Codex `workspace-write` roots).
//! - [`host`]: the I/O that gathers a launch's policy inputs (home, cargo, the
//!   ssh config, provider config dir, PATH, the shared guard cache).
//! - [`landlock`]: the Linux renderer (`cfg(target_os = "linux")`; a typed
//!   unsupported error elsewhere).
//! - [`canary`]: the D8 canary the probe runs under the very policy.

pub mod canary;
pub mod git_roots;
pub mod host;
pub mod host_tool;
pub mod landlock;
pub mod sbpl;
#[cfg(target_os = "macos")]
pub mod seatbelt;

#[cfg(test)]
mod private_layout_tests;
