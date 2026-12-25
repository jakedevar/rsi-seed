//! The `rsid` daemon's durable state and the modules that sit next to it:
//! the SQLite `store` (schema migrations, every table accessor), runtime
//! `config`, `model_control`, the sandbox custody layer, the
//! credential `vault` and `bedrock` auth. Issue #1021 S4: moved out of `rsid`
//! verbatim; `rsid` re-exports every module at its old path. The event `bus`,
//! the store-free `store_support` leaves (#4548) and the runtime `config` (#7189)
//! live in `rsid-config` below this crate and are re-exported here at their old
//! paths.
//!
//! Nothing here may depend on `rsid` (session, rpc, provider, scheduler, ...).
//!
//! # Authority boundary
//!
//! ```compile_fail
//! let _ = rsid_store::model_control::ModelExecutionCapability {};
//! ```

// A test shard (`--features test-shard-*`) compiles only that shard's tests, so
// every helper, import and fixture used solely by another shard's tests looks
// unused by construction. Those two lints are silenced for the shard-mode test
// unit only; the ordinary lib-test build (the warning-baseline gate) keeps both
// lints, so a helper no shard uses is still reported there (#2666).
#![cfg_attr(
    all(test, feature = "test-shard-mode"),
    allow(dead_code, unused_imports)
)]
// `RuntimeConfig::to_json` is one `serde_json::json!` object literal with one
// entry per runtime setting; its macro expansion depth grows with the entry
// count and the default limit (128) was reached by the 2760 setting.
#![recursion_limit = "256"]

pub use rsid_config::bedrock;
pub use rsid_config::bedrock_setup;
pub use rsid_config::bus;
pub use rsid_config::config;
pub use rsid_config::model_role_warnings;
pub use rsid_config::project_profile;
#[cfg(test)]
mod config_store_tests;
pub use rsid_core::error;
pub use rsid_core::path_safety;
pub use rsid_core::process_control;
pub use rsid_core::provider_exhaustion;
pub use rsid_core::terminal_cause;
pub use rsid_core::terminal_output;

pub mod model_control;
pub mod sandbox;
pub mod store;
pub mod store_support;
#[cfg(any(test, feature = "test-seam"))]
pub mod test_support;
pub mod ticket_budget_ports;
pub use rsid_config::vault;

pub use store::daemon_restart_persistence;
