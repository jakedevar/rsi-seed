//! Pure conversation values, transformations and tools for the daemon's direct-API harness.
//!
//! Runtime ownership, provider admission and every tool that needs daemon authority
//! (process custody, the store, agent controls, memory) remain in `rsid`.
//! This crate has no dependency on the daemon or its sealed store/core crates.

pub mod agent_loop;
pub mod arguments;
pub mod bedrock_stream;
pub mod cache_hygiene;
pub mod compact_controls;
pub mod compaction;
pub mod compaction_reset;
pub mod compaction_shadow;
pub mod compaction_shadow_capture;
pub mod context_triggers;
pub mod control_scope;
pub mod effort_trace;
pub mod errors;
pub mod eviction;
pub mod front;
pub mod history;
pub mod hosted_fallback;
pub mod idle;
pub mod instruction_files;
pub mod launch_events;
pub mod ledger;
pub mod mcp;
pub mod normalize;
pub mod paths;
pub mod ports;
pub mod profile;
pub mod providers;
pub mod recall;
pub mod recall_session;
pub mod retry;
pub mod route_capabilities;
pub mod skills;
pub mod sse;
pub mod stream;
mod stream_limits;
pub use stream_limits::{DEFAULT_STREAM_OUTPUT_BYTES, StreamBudget};
pub mod tool_bridge;
pub mod tool_reveal;
pub mod tool_search;
pub mod tools;
pub mod types;

#[cfg(test)]
mod test_support;
