//! Store-free daemon modules split out of `rsid` (#1021 slice L1).
//!
//! Each module here reaches no daemon authority: no `Store`, no model-control
//! capability, no process-group control. They depend only on `rsi-common`,
//! `rsi-graph` and third-party crates, so an edit in `rsid` never rebuilds this
//! crate. `rsid` re-exports every module at its old path (`rsid::dotenv`,
//! `crate::structured_handoff`, ...), so no call site changed.

pub mod api_route_selection;
pub mod build_failure;
pub mod checkout_manifest; // #5525: lstat identity of every lander checkout path.
pub mod cloud_spend;
pub mod cold_archive_lifecycle; // #2384 review (#205): the fence between pass threads and a restart.
pub mod command_frontmatter;
pub mod dotenv;
pub mod graph_exec;
pub mod harness_paths; // #994: the store-free harness checkout walk, below rsid (crate size).
pub mod lander_env;
pub mod lander_env_policy; // #3391: the allowlisted environment of the lander and its gate children.
pub mod launch_breadcrumbs;
pub mod log_rotation;
pub mod main_push_grants; // #5985: the grants behind a closed main-push to-do.
pub mod memory_query;
pub mod overlapped_pool; // #6390: ordered worker pool behind the lander's overlapped test runs.
pub mod process_memory;
pub mod profiling;
pub mod project_cache;
pub mod prompt_post_process;
pub mod provider_cli;
pub mod provider_launch_overrides;
pub mod rpc_peer_scope; // hub #6678: worker-scope peers lose the operator-only RPC surface.
pub mod sccache_owner; // #5502: one sccache server owns the shared agent cache directory.
pub mod shared_reading; // #4946: a slow reading on its own thread, shared by concurrent callers.
pub mod shell_read_only;
pub mod structured_handoff;
pub mod toolchain; // The toolchain a project pins and the program that resolves it.
pub mod turn_controller;
pub mod worker_fs_isolation; // hub #6613: worker provider filesystem fence (Landlock), canary and status.
