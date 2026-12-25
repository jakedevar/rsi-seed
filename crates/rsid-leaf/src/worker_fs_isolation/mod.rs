//! Worker provider filesystem isolation, the daemon half (hub #6613 slice 1).
//!
//! The pure policy, setting and status types are in
//! `rsi_common::worker_fs_isolation`; the OS half (Landlock renderer, canary,
//! input gathering, Git roots) is the `rsi-worker-fence` leaf, re-exported
//! here at its old paths. [`state`] is the process-wide status the RPC read
//! and the health anomaly report.

pub use rsi_worker_fence::{canary, git_roots, host, host_tool, landlock};
// #1624: expose Seatbelt availability and confinement checks for macOS worker isolation.
#[cfg(target_os = "macos")]
pub use rsi_worker_fence::seatbelt;

pub mod state;

#[cfg(test)]
mod tests {
    #[test]
    fn the_host_tool_fence_is_reachable_at_the_daemon_path() {
        assert_eq!(
            super::host_tool::IN_PROCESS_WITHHELD,
            rsi_worker_fence::host_tool::IN_PROCESS_WITHHELD
        );
        assert!(super::host_tool::IN_PROCESS_WITHHELD.contains(&"/proc"));
    }
}
