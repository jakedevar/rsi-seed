//! Daemon modules below the session manager that use the store but no module
//! of the session cycle (#1021 slice P1).
//!
//! A daemon-family crate (`crates/rsid/tests/it/store_crate_seal.rs`): it may
//! depend on `rsid-store` and `rsid-core`, and only family crates may depend on
//! it. `rsid` re-exports every module at its old path (`rsid::integration`,
//! `crate::app_server_control`, ...) with its old visibility, so no call site
//! changed. Several items here are `pub` only because `rsid` calls them across
//! the crate boundary; `rsid` keeps the crate-private ones crate-private
//! (`app_server_control`, `prompt_files`, ...), and the seal test treats this
//! crate's modules that `rsid` re-exports `pub(crate)` as sealed.

// With `test-seam` but without `cfg(test)` (this crate built as a dependency of
// `rsid`'s tests) a seam replaces a production path, such as the CLI login probe
// runner or the trusted repo-guard lookup, so the replaced helpers look unused by
// construction. That build never ships (build.rs refuses the seam in release);
// the plain `lib` and `lib test` builds keep the lint.
#![cfg_attr(all(feature = "test-seam", not(test)), allow(dead_code))]

use rsid_core::{error, offline};
use rsid_leaf::{cold_archive_lifecycle, lander_env_policy, profiling, provider_cli};
use rsid_store::{bedrock, bus, config, sandbox, store, vault};

pub mod agent_issue_validation;
/// Daemon-global AppServer control plane (C-P2-15). `rsid` re-exports it
/// crate-private: no crate outside the daemon family may name a control-plane
/// capability or fenced request.
pub mod app_server_control;
/// The bounded control worker that commits the plane's in-memory seals to
/// durable storage (C-P2-15). Re-exported crate-private for the same reason.
pub mod app_server_seal_worker;
pub mod auto_resume_launch; // #7738: one session per auto-resume command across TUI clients and restarts.
pub mod build_budget;
pub mod codex_home; // #687: the one `CODEX_HOME` resolution (moved below `codex`, #4200).
pub mod cold_compact;
pub mod crate_size_growth; // #2384 S4: the compaction helper at a supervised restart.
pub mod daemon_lifecycle; // #3480: daemon start/stop journal behind `daemon_restart_loop`.
pub mod decision_reads;
pub mod deploy_drain;
pub mod deploy_staging_prune;
/// The Dream consolidation scheduler (#6891: moved from `rsid`, re-exported at
/// its old path). It reads `rsid`'s memory LLM router through [`memory_llm`].
pub mod dreamer;
pub mod executed_tests; // hub #5635: per-package executed-test evidence of a landing-gate run.
pub mod gate_diagnostics;
pub mod harness_defaults;
pub mod harness_project; // #5232: the harness project, shared by AgentCreateIssue and the scorecard.
pub mod host_pressure; // #2562: the shared thermal + disk-pressure admission predicate.
pub mod initiatives; // #5435: initiatives over Issues (store, RPCs and the agent verbs).
pub mod initiatives_due; // #5437: manager-owned initiatives whose health update is overdue.
pub mod instance_guard;
pub mod integration;
pub mod issue_review;
pub mod launch_config; // #4257: the session launch request, below providers and topology.
pub mod manager_chores; // #8643: weekly chores kept on the RSI manager seat.
pub mod manager_seat_checkout; // #8637: where a new manager seat's checkout starts.
pub mod manager_wake; // #2494: when the manager coordinator runs a pass.
pub mod mcp_config;
pub mod mcp_connector_tree; // #8740: the git tree a sandboxed worker is cut from, for its declared connectors.
pub mod mcp_connectors; // #8740: launch MCP connector preview, launch gate and seat runtime read.
pub mod mcp_project; // #7516: project-declared MCP servers, approved by exact definition.
pub mod mcp_tool_approval; // #7517: the tool definitions recorded at each server's approval.
pub mod memory;
pub mod memory_llm; // #6891: the memory LLM target and the router port the dreamer reads.
pub mod observation_text; // #6891: transcript text and the observation prompt and parser.
pub mod openrouter;
pub mod operator_config;
pub mod paste_retention; // #86: retention for UploadPasteImage images.
pub mod pioneer;
pub mod portfolio_rotation; // #7552: a portfolio seat passes itself (AgentReserveSuccessor).
pub mod pre_merge_receipt; // #8688: landing admission from typed Issue review receipts.
pub mod process_probe;
pub mod process_recovery;
pub mod process_scope;
/// Read-only, project-root-scoped file reads and the capability-style writes
/// behind the operator-only project-file RPCs (hub #3012, #3103). Moved from
/// `rsid` (#6421); `rsid` re-exports it crate-private.
pub mod project_files;
pub mod project_workflow;
/// The operator prompt-file store `~/.rsi-seed/prompts` behind the operator-only
/// prompt-file RPCs (hub #3040).
pub mod prompt_files;
pub mod provider_login;
pub mod provider_preamble;
pub mod provider_status;
#[cfg(unix)]
#[cfg_attr(
    all(target_os = "macos", not(any(test, feature = "test-seam"))),
    allow(dead_code)
)]
pub mod reaper;
#[cfg(not(unix))]
#[path = "reaper/unsupported.rs"]
pub mod reaper;
#[cfg(any(target_os = "macos", all(test, unix)))]
pub mod recovery_attestation;
pub mod release_target;
pub mod remote_media; // #1414: RSI Remote image attachments, stored under the #86 retention.
pub mod repo_guard_call; // #361: the Python-free repository guards (released migrations, renumber) as a bounded child process.
pub mod repo_maintenance; // #677: the daemon maintains the shared git repository.
pub mod sandbox_private; // #7172: ingest and reclaim of private-layout sandboxes.
pub mod sandbox_purge_quarantine;
mod sccache_cap; // #5502: the one sccache server that owns the shared agent cache.
pub mod scorecard;
pub mod seed_instructions; // #9599: editable, logged, reversible local Seed instruction slots (P5/D3c).
pub mod seed_policy_runner; // #9603: P4/D3c constrained OS subprocess runner for local Seed turn policy.
pub mod session_start_preamble;
pub mod shared_target_prune;
pub mod shared_target_reclaim;
pub mod shell_env;
pub mod signal_sender;
pub mod skill_delivery;
pub mod sleep_hold; // #5232: the weekly scorecard read (GetWeeklyScorecard, AgentGetScorecard).
pub mod spawn_directive;
pub mod startup_process_identity;
#[cfg(unix)]
pub mod startup_recovery;
pub mod store_worker;
pub mod stray_target_reclaim;
#[cfg(unix)]
pub mod target_directory;
pub mod target_pool;
/// Shared fixtures for daemon unit tests; `rsid`'s tests reach them through the
/// `test-seam` feature of its dev-dependency.
#[cfg(any(test, feature = "test-seam"))]
pub mod test_support;
pub mod ticket_budget;
pub mod tool_spec;
pub mod wake_policy;
pub mod watch_notice; // #782: what a terminal watch tells its owner.
pub mod worker_test_cache;
pub mod worktree_content_digest;
