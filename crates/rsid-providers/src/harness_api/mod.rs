//! The direct-API (Harness) HTTP adapter: provider resolution, credentials, the
//! Anthropic, OpenAI and OpenAI Responses transports, SSE and Bedrock stream
//! readers, retry and HTTP timeouts. Moved out of `rsid`'s `session::harness`
//! by #1021 slice R2 (#4546); `rsid` re-exports each module at its old
//! `crate::session::harness::` path. The `types` and `compatible_table` facades
//! stay in `rsid`: they re-export sealed `store_support` items (seal rule 3).

pub mod api_key;
mod bedrock_stream;
pub mod bounded_body;
pub mod decisions;
pub mod egress;
pub mod errors;
mod live_credential_key;
pub mod live_models;
pub mod mcp_http;
pub mod models;
pub mod net;
pub mod provider;
pub mod providers;
pub mod retry;
pub mod sse;
mod types;

#[cfg(test)]
mod effort_routes_tests;
