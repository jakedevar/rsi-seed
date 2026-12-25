//! `read_output`: exact detail from a spilled tool output (#1097).
//!
//! Large tool results are stored under a handle and the transcript carries a
//! compact stub. This tool reads the stored text back on demand (a line range
//! and/or a grep), so no information is lost and no earlier message is ever
//! rewritten.

use super::spill_access::{read_own_output, refusal, split_handle};
use super::{HarnessTool, ToolContext, ToolExecutionMode, truncation::truncate_text};
use crate::types::ToolResult;
use rsi_common::spill::{self, SpillConfig};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const READ_OUTPUT_TOOL: &str = "read_output";

/// Most bytes one `read_output` call returns; ask for a narrower range or a
/// grep for more.
const MAX_READ_OUTPUT_BYTES: usize = 24 * 1024;

const WINDOW_NOTE_BYTES: usize = 160;

pub struct ReadOutputTool {
    config: Arc<SpillConfig>,
}

impl ReadOutputTool {
    pub fn new(config: Arc<SpillConfig>) -> Self {
        Self { config }
    }

    fn read(&self, args: &Value, session_id: Option<Uuid>, limit: usize) -> ToolResult {
        let fail = |message: String| ToolResult {
            success: false,
            output: String::new(),
            error_msg: Some(message),
        };
        let Some(handle) = args.get("handle").and_then(Value::as_str) else {
            return fail(
                "read_output requires a string 'handle' (from a [rsi-spill ...] stub)".into(),
            );
        };
        let grep = args.get("grep").and_then(Value::as_str);
        let range = match args
            .get("range")
            .and_then(Value::as_str)
            .map(spill::parse_range)
        {
            Some(Err(message)) => return fail(message),
            Some(Ok(range)) => Some(range),
            None => None,
        };
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .map(|at| usize::try_from(at).unwrap_or(usize::MAX));
        let handle = handle.trim();
        let Some((key, seq)) = split_handle(handle) else {
            return fail(format!("bad handle '{handle}' (expected <session>/<n>)"));
        };
        let what = format!("stored output {handle}");
        let stored = match read_own_output(&self.config.root, key, seq, session_id) {
            Ok(stored) => stored,
            Err(access) => return refusal(READ_OUTPUT_TOOL, &what, access),
        };
        match spill::show_text(&String::from_utf8_lossy(&stored.bytes), grep, range) {
            Err(message) => fail(message),
            Ok(text) if text.is_empty() => ToolResult {
                success: true,
                output: "(no lines matched)".into(),
                error_msg: None,
            },
            Ok(text) => ToolResult {
                success: true,
                output: bound(&text, offset, limit),
                error_msg: None,
            },
        }
    }
}

/// Keep whole lines within `limit`; say how to continue when cut.
// #7967: a line over the limit has no boundary to cut at, so it is paged by byte offset.
fn bound(text: &str, offset: Option<usize>, limit: usize) -> String {
    let start = text.floor_char_boundary(offset.unwrap_or(0));
    if start == text.len() {
        return format!("(no text at offset {start}; the selection ends there)");
    }
    let bounded = truncate_text(&text[start..], limit, false);
    if !bounded.truncated {
        return bounded.content;
    }
    if offset.is_none() && bounded.retained_bytes > 0 {
        let shown = bounded.content[..bounded.retained_bytes].lines().count();
        let total = text.lines().count();
        return format!(
            "{}[read_output: showing {shown} of {total} lines; narrow with range or grep]",
            &bounded.content[..bounded.retained_bytes]
        );
    }
    let end = text.floor_char_boundary(start + limit.saturating_sub(WINDOW_NOTE_BYTES));
    format!(
        "{}\n[read_output: bytes {start}..{end} of {}; continue with offset {end}]",
        &text[start..end],
        text.len()
    )
}

#[async_trait::async_trait]
impl HarnessTool for ReadOutputTool {
    fn name(&self) -> &str {
        READ_OUTPUT_TOOL
    }

    fn description(&self) -> &str {
        "Read the full text of a spilled tool output. A large tool result appears in the \
transcript as a stub starting `[rsi-spill <handle>]`; pass that handle here to fetch exact \
detail. Optional `grep` (regex) returns matching lines prefixed `N:`; optional `range` \
(`a:b`, `a:`, `:b` or `a`, 1-based inclusive) returns those lines. A line too long for one \
call comes back in parts; repeat the call with the `offset` the part's last line names."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","properties":{"handle":{"type":"string","description":"The handle from the [rsi-spill <handle>] stub, e.g. 1a2b3c4d/7"},"grep":{"type":"string","description":"Regex; return only matching lines, prefixed with their line number"},"range":{"type":"string","description":"Line range a:b (1-based, inclusive)"},"offset":{"type":"integer","minimum":0,"description":"Byte offset into the selected text, to continue a line too long for one call"}},"required":["handle"]}"#
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::ParallelSafe
    }

    async fn execute(&self, args: Value, _working_dir: &Path) -> ToolResult {
        self.read(&args, None, MAX_READ_OUTPUT_BYTES)
    }

    async fn execute_with_context(&self, args: Value, context: &ToolContext) -> ToolResult {
        self.read(
            &args,
            context.session_id,
            MAX_READ_OUTPUT_BYTES.min(context.policy.max_output_bytes),
        )
    }
}

#[cfg(test)]
#[path = "read_output_tests.rs"]
mod tests;
