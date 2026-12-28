pub mod agent_authority_catalog;
pub mod agent_contract;
pub mod agent_control_compact;
pub mod agent_control_examples;
pub mod agent_control_schema;
pub mod agent_coordination;
pub mod agent_daemon_info;
pub mod agent_deploy;
pub mod agent_failure_signatures;
pub mod agent_id_ref;
pub mod agent_issue_review;
pub mod agent_job_compact;
pub mod agent_jobs;
pub mod agent_landing_candidate;
pub mod agent_projects;
pub mod agent_promote_main;
pub mod agent_provider_status;
pub mod agent_publish_source;
pub mod agent_rpc_client;
pub mod agent_session_events;
pub mod agent_status;
pub mod agent_wake_list;
pub mod agent_worker_roster;
pub mod archive_cleanup;
pub mod ask_user_question_notice;
pub mod asset_fs;
pub mod bedrock_model;
pub mod bench;
pub mod bench_experiment;
pub mod bench_overlay;
pub mod bench_profile;
pub mod bench_record;
pub mod bench_runner;
pub mod bench_settings;
pub mod boundary_mail_hook;
pub mod branch_prefix;
#[path = "../build_support/build_identity.rs"]
pub mod build_identity;
pub mod canvas;
pub mod cargo_build_dir;
pub mod child_autonomy;
pub mod claude_catalog;
pub mod claude_hooks;
pub mod closure_review_evidence;
pub mod cloud_qa_lane;
pub mod cloud_spend;
pub mod codegraph;
pub mod cohort_settlement;
pub mod cold_storage;
pub mod command_meta;
pub mod compaction_policy;
pub mod completion_gates;
pub mod coordinator_budget;
mod credential_diff_lines;
pub mod credential_file_guard;
pub mod credential_file_lines;
pub mod credential_guard;
pub mod credential_guard_corpus;
pub mod credential_redaction;
pub mod credential_search_guard;
mod credential_word_diff_scope;
pub mod custody_scan;
pub mod daemon_config_catalog;
pub mod daemon_handoff;
pub mod daemon_message;
pub mod daemon_sources;
pub mod decision;
pub mod decision_report;
pub mod decision_step;
pub mod disk_hold_report;
pub mod disk_reserve;
pub mod dispatch_scope;
pub mod docreg_commands; // #7738: line-anchored assistant docreg commands shared by the TUI and rsid.
pub mod editing_mode;
pub mod egress_policy;
pub mod event_provenance;
pub mod exec_target;
pub mod export_scan; // #6186: the public export refuses registered project names and ticket keys.
pub mod external_report;
pub mod failure_signature;
mod fish_script;
pub mod fleet;
pub mod friction;
pub mod global_dashboard;
pub mod global_manager;
pub mod grant_layers;
pub mod grant_narrowing;
pub mod handoff_schema;
pub mod harness_compaction_reset;
pub mod harness_eval_profile; // #7525: the per-session eval profile a trial worktree declares.
pub mod harness_keys;
pub mod harness_manager;
pub mod harness_manager_presets;
pub mod harness_manager_v2;
pub mod harness_recall; // #7515: the operator switch of the Harness `recall` tool.
pub mod harness_skills;
pub mod harness_source_digest;
pub mod harness_tool_policy;
pub mod health_anomaly;
pub mod health_budget; // #4947: every GetHealthStatus caller deadline and the daemon waits derived from them.
pub mod hook_ask;
#[cfg(feature = "reqwest-client")]
pub mod http_client;
pub mod identity;
pub mod initiatives; // #5435: initiatives over Issues (nesting, links, health updates, rollups).
pub mod input_assets;
pub mod intake_agent;
pub mod issue_closure;
pub mod issue_related;
pub mod issue_workspace;
pub mod kill_guard;
pub mod late_wakes;
pub mod launch_allowlist;
pub mod launch_choice;
pub mod load_guard;
pub mod main_push_consent;
pub mod manager_budget;
pub mod manager_daemon_settings;
pub mod manager_intent_observer;
pub mod manager_issue_worker;
pub mod manager_node_workspace;
pub mod manager_nodes;
pub mod manager_operator_delegation;
pub mod manager_report;
pub mod manager_tier_routing;
pub mod manager_tree;
pub mod manifest_dir;
pub mod mcp;
pub mod mcp_connectors; // #8740: launch MCP connector preview, launch gate and seat runtime read types.
pub mod mcp_project;
pub mod media_metadata; // #1414: metadata removal for RSI Remote image attachments.
pub mod model_control;
pub mod model_generation;
pub mod model_request_front;
pub mod model_role_defaults;
pub mod model_utils;
pub mod old_harness_guard;
pub mod openrouter_spend;
pub mod operator_config;
pub mod operator_restart;
pub mod operator_todo_card;
pub mod operator_todos;
pub mod outbound_guard; // #6864: fail-closed check on every RSI-to-GitHub write.
pub mod plan_targets;
pub mod portfolio_delegation;
pub mod portfolio_nodes;
pub mod project_files;
pub mod prompt_compile;
pub mod prompt_files;
pub mod provider_accounts;
pub mod provider_billing;
pub mod provider_capabilities;
pub mod provider_contract;
pub mod provider_credentials;
pub mod provider_grant;
pub mod provider_launch_overrides;
pub mod provider_launch_switch;
pub mod provider_lifecycle_hooks;
pub mod provider_login;
pub mod provider_profile;
pub mod provider_resources;
pub mod provider_skill_delivery;
pub mod pty_cursor_report;
pub mod python_guard;
pub mod python_policy;
pub mod qa_known_red;
pub mod red_scent; // hub #7221: rolling-base red sightings and the one rule that reads them.
pub mod release_inventory; // #6744: shipped-bin packages read from the gated, built or deployed tree.
pub mod remote_canvas_v2;
pub mod remote_computers_v2;
pub mod remote_control;
pub mod remote_issues_v2;
pub mod seat_mcp; // #8740: runtime-observed MCP servers and tools per seat.

pub mod qa_isolated_retry;
pub mod remote_decision_targets;
pub mod remote_manager_v2;
pub mod remote_pending_decisions;
pub mod remote_read;
pub mod remote_relay_v2;
pub mod report_repo_guard; // #6168: agents publish to the external report repo only through `rsi report-issue`.
pub mod research_schema;
pub mod review_model_family;
pub mod review_policy_paths; // hub #6642 part 2: the landing review path table, shared with the static guards.
pub mod review_report;
pub mod review_thread; // #7297: typed, repository-bound review-thread resolution.
pub mod rolling_health;
pub mod rolling_queue;
pub mod rpc;
pub mod rpc_verb_registry;
pub mod rsi_rpc_args;
#[cfg(feature = "rust-syntax")]
pub mod rust_syntax;
pub mod sandbox_storage;
pub mod satellite;
pub mod satellite_attestation;
pub mod satellite_diagnostics;
pub mod satellite_dispatch;
pub mod satellite_host_tuning;
pub mod satellite_intake;
pub mod satellite_issue_run;
pub mod satellite_issue_snapshot;
pub mod satellite_placement;
pub mod schedule;
pub mod scorecard;
pub mod scratch_adopt;
pub mod scratch_pressure;
pub mod seed_memory; // #9598: inspectable Seed D2 memory types, recall renderer, and personal-layer guard.
pub mod seed_policy; // #9603: P4/D3c narrow constrained turn-policy wire contract (SeedPolicySnapshotV1 -> SeedPolicyPlanV1).
pub mod seed_run_session; // #9681: typed single-session CLI driver (`seed-rpc run-session`).
pub mod seed_verbs; // #9635: closed Seed agent verb catalog (`SEED_VERBS`) and authority catalog renderer.
pub mod session_git_state;
pub mod session_profile; // #9764: typed per-launch session prompt and tool-list profiles.
pub mod session_refs;
pub mod session_token_redaction;
pub mod sleep_hold;
pub mod spill;
pub mod standing_directives;
pub mod statements;
pub mod structured_handoff;
pub mod supervisor_restarts;
pub mod systemd_run_compat;
pub mod tag;
pub mod target_pool;
pub mod todo_command_plan;
pub mod todo_rpc_command;
pub mod topology_agent;
pub mod topology_experiment;
pub mod trash_prune;
pub mod types;
pub mod verdict;
pub mod verification_manifest;
pub mod wake_predicate;
pub mod worker_fs_isolation; // hub #6613: worker provider filesystem isolation (policy, setting, status).
pub mod worker_memory;

pub use agent_contract::{
    ClosureReviewHandoffV1, ContractError, PipelineHandoff, Stage, VerifyHandoff, WorkerReport,
    has_misplaced_handoff_block, parse_closure_review_handoff_v1, parse_pipeline_handoff,
    parse_worker_report, validate_first_line, validate_worker_report_first_line,
};
pub use archive_cleanup::*;
pub use closure_review_evidence::*;
pub use cohort_settlement::*;
pub use event_provenance::parse_canonical_uuid;
pub use handoff_schema::{
    HANDOFF_SCHEMA_VERSION, HandoffFrontmatter, HandoffStatus, Validation as HandoffValidation,
    ValidationError as HandoffValidationError, ValidationMode, validate as validate_handoff,
};
pub use issue_workspace::*;
pub use model_control::*;
pub use prompt_compile::{CompileResult, LayerValidation, OutputContract};
pub use provider_capabilities::*;
pub use research_schema::{
    Confidence, FileRef, Finding, OpenQuestion, RESEARCH_SCHEMA_VERSION, ResearchDoc,
    ResearchSource, Validation as ResearchValidation, ValidationError as ResearchValidationError,
    ValidationMode as ResearchValidationMode, probe_or_fallback, validate_research_json,
    validate_research_json_with_mode,
};
pub use rpc::*;
pub use tag::{TagError, normalize_tag};
pub use types::*;
pub use verification_manifest::{
    Bucket as VerificationBucket, ItemStatus as VerificationItemStatus, ManifestFrontmatter,
    ManifestParseError, ManifestStatus, PhaseManifest, VERIFICATION_MANIFEST_SCHEMA_VERSION,
    VERIFICATION_MANIFEST_SCHEMA_VERSION_V2, Validation as ManifestValidation,
    ValidationError as ManifestValidationError, VerificationItem, VerificationManifest,
    parse as parse_verification_manifest, parse_closure_v2_for_source,
    validate as validate_verification_manifest,
};

pub mod bounded_command;
pub mod goal_tree;
pub mod goal_tree_html;
pub mod host_tuning;
pub mod host_tuning_plan;
pub mod manager_reseat;
pub mod satellite_launch_ceiling;
pub mod satellite_manager_policy;
pub mod satellite_project_grant;
pub mod satellite_qa;
pub mod satellite_receiver_worker;

mod arg_file;
#[cfg(test)]
mod arg_file_tests;
mod exec_stdin;
#[cfg(test)]
mod fish_substitution_tests;
mod shell_input;
#[cfg(test)]
mod shell_stdin_tests;
mod strict_input;
mod zsh_script;

pub mod project_codegraph_indexing;
pub mod project_rolling_sync;

pub mod disk_filesystem;
