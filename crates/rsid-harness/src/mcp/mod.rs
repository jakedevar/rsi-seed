//! MCP values and pure rules behind the daemon's stdio bridge (#7517).
//!
//! The daemon owns the server processes (`rsid::session::harness::mcp`). What
//! needs no process lives here: the client's value types and redaction
//! ([`stdio`]), the naming and schema rules of an exposed tool ([`naming`]),
//! each server's tool list across re-lists ([`catalog`]) and the tools a
//! re-list adds after launch ([`late`]).
//!
//! #1383: [`client`] is the transport seam.
//! #7517: [`approval`] compares each list with the definitions recorded at approval.

pub mod approval;
pub mod catalog;
pub mod client;
pub mod late;
pub mod naming;
pub mod stdio;
