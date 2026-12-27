//! Why a session's Seed tool server refused to start. The provider that spawns
//! the server keeps none of its stderr, so the server also leaves the line in
//! the session's temporary directory ([`rsi_common::identity::REFUSAL_RECORD_ARG`]).

use std::io::Read as _;
use std::path::Path;

use rsid_providers::worker_isolation::take_tool_server_refusal;

/// Far more than one refusal line; bounds what a session can put here.
const MAX_BYTES: u64 = 4096;

/// Take the line left for the session whose sandbox is `root`, if any. The
/// session can write at this name, so no link is followed, only a regular file
/// is read and only one bounded line comes back.
pub fn take_refusal(root: &Path) -> Option<String> {
    let file = take_tool_server_refusal(root)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
    let line: String = String::from_utf8_lossy(&bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    (!line.is_empty()).then_some(line)
}
