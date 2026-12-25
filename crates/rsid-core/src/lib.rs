//! Leaf types shared by the `rsid` daemon crates: the daemon error type, the
//! working-directory path-safety helpers and the process-control, terminal
//! cause/output and provider-exhaustion primitives. No dependency on `rsid`.

pub mod automatic_watch;
pub mod bounded_read;
pub mod branch_prefix;
pub mod build_slice;
pub mod build_volume;
pub mod cloud_qa_lane_window;
pub mod cohort_recovery;
#[cfg(unix)]
pub mod directory_stream;
pub mod efficiency_publications;
pub mod error;
pub mod fingerprint_files;
pub mod footprint_cap;
pub mod git_worker_identity;
pub mod health_thresholds;
pub mod helper_off;
pub mod hold_usage;
pub mod holders;
#[cfg(target_os = "macos")]
pub mod holders_macos;
pub mod late_wakes;
pub mod launch_build;
#[cfg(target_os = "macos")]
pub mod libproc_macos;
pub mod live_calls;
pub mod loop_stats;
pub mod manager_notice;
pub mod offline;
pub mod origin_authority;
pub mod os_boot;
pub mod package_store_links;
pub mod pass_cost;
pub mod paste_retention_setting;
pub mod path_safety;
pub mod private_state;
pub mod process_control;
pub mod provider_exhaustion;
pub mod qa_target_cap;
pub mod remote_media_retention_setting;
pub mod review_acceptance; // #8688: the strict accepted-receipt predicate.
pub mod review_scope;
pub mod sandbox_git;
pub mod satellite_hub;
pub mod sleep_assertion;
pub mod sleep_hold_controller;
pub mod store_lock;
pub mod store_query;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod target_reclaim;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[path = "target_reclaim_unsupported.rs"]
pub mod target_reclaim;
pub mod terminal_cause;
pub mod terminal_custody_shape;
pub mod terminal_output;
#[cfg(any(test, feature = "test-seam"))]
pub mod test_tracing;
pub mod thermal_guard;
pub mod tool_result_cap;
pub mod turn_launch_record;
pub mod user_manager_identity;
pub mod worker_cpu_quota;
pub mod worker_target_budget;
