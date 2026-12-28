//! The daemon's provider adapters and their capability, contract and spend
//! modules (#1021 slice P3): Claude, Codex, the Codex app-server, Antigravity
//! and OpenAI launches, the Codex catalog and plan-window polls, the provider
//! capability registry and CLI contract canary, and the OpenRouter spend cap.
//!
//! A daemon-family crate (`crates/rsid/tests/it/store_crate_seal.rs`): it may
//! depend on `rsid-store`, `rsid-core` and `rsid-ops`, and only family crates
//! may depend on it. `rsid` re-exports every module at its old path with its
//! old visibility. Sealed items (`store_support`, `model_control`,
//! `process_control`, the crate-private `rsid-ops` modules) are spelled by
//! their full path and never re-exported here; the `pub` re-exports of sealed
//! types the modules carried before the move live in `rsid`'s facade.

#![cfg_attr(all(feature = "test-seam", not(test)), allow(dead_code))]

use rsid_core::{error, offline};
use rsid_leaf::{provider_cli, provider_launch_overrides, structured_handoff};
use rsid_ops::{
    openrouter, pioneer, provider_login, provider_preamble, provider_status, session_start_preamble,
};
use rsid_store::{bedrock, bus, config, store, vault};

pub mod agy;
pub mod claude;
pub mod codex;
pub mod codex_app_server;
pub mod codex_live_catalog;
pub mod codex_rate_limits;
pub mod context_pipeline;
pub mod cost_bound;
pub mod custom_provider_launch;
pub mod decisions;
pub mod harness_api;
pub mod harness_tools;
pub mod hook_ask_gate; // #8739: proof before a Claude launch names the permission prompt tool.
pub mod harness_loop; // #9667: the native Harness turn of a daemon without a session manager.
pub mod launch_admission; // #9520: the admission request of a launch, extracted from `rsid`.
#[cfg(test)]
pub(crate) mod launch_config_fixture;
pub mod launch_defaults;
pub mod launch_dispatch;
pub mod monitor; // #8696: provider stream usage, result metadata and token counting.
pub mod openai;
pub mod openrouter_spend;
pub(crate) mod prompt_transport; // #6807: oversized prompts leave argv (E2BIG).
pub mod provider;
pub mod provider_capabilities;
pub mod provider_contract;
pub mod provider_process; // #9522: ProviderProcess + ScriptedProcess seam, moved from `rsid`.
pub mod provider_spawn; // #9512: the provider-spawn chokepoint, moved from `rsid`.
pub mod provider_stream_health;
pub mod python_policy;
pub mod spawn_preflight;
pub mod starting_session; // #9512: the `Starting` session row, moved from `rsid`.
pub mod worker_isolation; // hub #6613: the worker filesystem fence seam of every CLI launch.
