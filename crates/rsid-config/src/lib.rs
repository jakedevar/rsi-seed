//! Daemon modules below the SQLite store (#1021 E19 T2, #4548): the event
//! `bus`, the `store_support` leaf definitions (types, limits and pure
//! helpers the store and config need) and the store-free `model_control`
//! registry and source validator (#6129), and the runtime `config` with the
//! settings pieces it reads (`vault_settings`, `cold_archive_settings`,
//! `bedrock_route`, #7189). `rsid-store` re-exports each at its old path
//! (`rsid_store::bus`, `rsid_store::config`, `rsid_store::store_support::*`), so
//! #8202: call sites keep their paths; `vault`, `bedrock` and `bedrock_setup` live here too.
//!
//! Nothing here may depend on `rsid-store` or any crate above it; it uses
//! `rsi-common`, `rsid-core` and `rsi-codegraph` only.

#![recursion_limit = "256"]

use rsid_core::error;

pub mod bedrock;
pub mod bedrock_route;
pub mod bedrock_setup;
pub mod bus;
pub mod cold_archive_settings;
pub mod config;
pub mod consult_source;
pub mod model_control;
pub mod model_retry;
pub mod model_role_warnings;
pub mod pinned_remote;
pub mod project_profile;
pub mod row_mappers;
pub mod runtime_values;
pub mod sandbox_source;
pub mod settlement_declaration;
pub mod sleep_hold_settings;
pub mod store_support;
pub mod vault;
pub mod vault_settings;
