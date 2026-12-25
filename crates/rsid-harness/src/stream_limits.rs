//! Bounds at the untrusted streaming boundary (#5975 slice 3).
//!
//! Limits apply per wire record, independently of transport chunk size. Completed
//! records can still form arbitrarily long legitimate model output. No transport
//! chunk is copied wholesale, and an incomplete record is never rescanned.

use crate::errors::{DetailCode, ProviderError, ProviderErrorClass};
use serde_json::Value;
use std::io::{self, Write};

/// Maximum raw Chat Completions SSE line, excluding LF (including CR): 1 MiB.
pub(crate) const MAX_CHAT_SSE_LINE_BYTES: usize = 1024 * 1024;
/// A hosted web_fetch PDF arrives whole in one content_block_start data line:
/// https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-fetch-tool#streaming
/// Size above the documented 128 MB request/PDF ceiling (checked 2026-11-03):
/// https://platform.claude.com/docs/en/build-with-claude/pdf-support#check-pdf-requirements
/// 256 MiB also leaves room for 4/3 base64 expansion and the JSON envelope.
pub(crate) const MAX_ANTHROPIC_SSE_LINE_BYTES: usize = 256 * 1024 * 1024;
/// Error objects have a separate classifier budget; hosted documents are not errors.
pub(crate) const MAX_STREAM_ERROR_BYTES: usize = 1024 * 1024;
/// Maximum Responses raw SSE line and concatenated decoded data payload: 16 MiB.
pub(crate) const MAX_RESPONSES_EVENT_BYTES: usize = 16 * 1024 * 1024;
/// A tiny chat delta must not amplify a sparse wire index into an enormous Vec.
pub(crate) const MAX_INDEXED_TOOL_CALLS: usize = 1024;
/// Match serde_json's wire-parser recursion budget before serializing Values.
const MAX_JSON_DEPTH: usize = 128;

pub(crate) fn limit_error() -> ProviderError {
    // A deterministic size refusal must not rebill the same request. Reuse
    // slice 2's closed vocabulary; never include the offending input.
    ProviderError {
        class: ProviderErrorClass::BadRequest,
        http_status: None,
        retry_after_ms: None,
        detail_code: DetailCode::StreamRequestRejected,
        error_type: None,
        safe_phrase: None,
    }
}

/// Reserve geometrically without allowing allocator growth beyond the cap.
fn reserve(buffer: &mut Vec<u8>, additional: usize, limit: usize) {
    let needed = buffer.len() + additional;
    if needed > buffer.capacity() {
        let capacity = needed.next_power_of_two().min(limit);
        buffer.reserve_exact(capacity - buffer.len());
    }
}

/// Frame raw lines excluding LF, including any optional CR, at a reader's cap.
pub(crate) struct SseLines {
    pending: Vec<u8>,
    max_line_bytes: usize,
    #[cfg(test)]
    scanned: usize,
}

impl SseLines {
    pub(crate) fn new(max_line_bytes: usize) -> Self {
        Self {
            pending: Vec::new(),
            max_line_bytes,
            #[cfg(test)]
            scanned: 0,
        }
    }

    /// Consume only new bytes, scanning at most the remaining allowance plus
    /// one byte (which may be LF). Decide before copying, decoding or parsing.
    /// Raw byte carry provides incremental UTF-8 decoding across chunk splits:
    /// the complete line has exactly whole-input from_utf8_lossy semantics.
    /// Lossy replacement can allocate three times a raw line, so a reader whose
    /// bound exceeds the Chat bound decodes strictly above it (#5997).
    pub(crate) fn next(&mut self, input: &mut &[u8]) -> Result<Option<Vec<u8>>, ProviderError> {
        let room = self.max_line_bytes - self.pending.len();
        let window = &input[..input.len().min(room + 1)];
        let newline = window.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(window.len());
        #[cfg(test)]
        {
            self.scanned += newline.map_or(window.len(), |pos| pos + 1);
        }
        if count > room {
            return Err(limit_error());
        }
        reserve(&mut self.pending, count, self.max_line_bytes);
        self.pending.extend_from_slice(&window[..count]);
        *input = &input[count + usize::from(newline.is_some())..];
        Ok(newline.map(|_| std::mem::take(&mut self.pending)))
    }
}

pub(crate) fn append_event(data: &mut String, fragment: &str) -> Result<(), ProviderError> {
    if fragment.len() > MAX_RESPONSES_EVENT_BYTES - data.len() {
        return Err(limit_error());
    }
    let needed = data.len() + fragment.len();
    if needed > data.capacity() {
        data.reserve_exact(needed.next_power_of_two().min(MAX_RESPONSES_EVENT_BYTES) - data.len());
    }
    data.push_str(fragment);
    Ok(())
}

/// Bound a classifier's input before serializing or scanning any strings. This
/// also protects direct callers of the public Value classifiers. Node/key/raw
/// string bytes share `limit`; encoded JSON has its own `limit` byte budget.
/// Checking lengths first matters: serde's string serializer scans for escapes
/// before its first write, so a capped writer alone would still scan a huge str.
pub(crate) fn bounded_json(value: &Value, limit: usize) -> Result<String, ProviderError> {
    fn charge(left: &mut usize, count: usize) -> Result<(), ProviderError> {
        *left = left.checked_sub(count).ok_or_else(limit_error)?;
        Ok(())
    }
    fn check(value: &Value, left: &mut usize, depth: usize) -> Result<(), ProviderError> {
        if depth > MAX_JSON_DEPTH {
            return Err(limit_error());
        }
        charge(left, 1)?;
        match value {
            Value::String(text) => charge(left, text.len())?,
            Value::Array(values) => {
                if values.len() > *left {
                    return Err(limit_error());
                }
                for value in values {
                    check(value, left, depth + 1)?;
                }
            }
            Value::Object(values) => {
                if values.len() > *left {
                    return Err(limit_error());
                }
                for (key, value) in values {
                    charge(left, key.len())?;
                    check(value, left, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    struct BoundedWriter {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl Write for BoundedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.limit - self.bytes.len() {
                return Err(io::Error::other("stream_error"));
            }
            reserve(&mut self.bytes, bytes.len(), self.limit);
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut remaining = limit;
    check(value, &mut remaining, 0)?;
    let mut writer = BoundedWriter {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut writer, value).map_err(|_| limit_error())?;
    String::from_utf8(writer.bytes).map_err(|_| limit_error())
}

/// Slack over the request's own output allowance: encrypted reasoning blobs and
/// JSON escaping are not token-proportional (#5993).
const STREAM_OUTPUT_SLACK_BYTES: usize = 8 * 1024 * 1024;
/// Generous bytes per output token. Real text is about 4; escaped JSON tool
/// arguments and base64 reasoning blobs stay well under 16.
const STREAM_BYTES_PER_OUTPUT_TOKEN: usize = 16;
/// Ceiling when the request names no `max_output_tokens`.
pub const DEFAULT_STREAM_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
/// Fixed cost of one accumulated entry (tool call, reasoning block), so a
/// stream of empty entries is bounded in count as well as in text.
const STREAM_ENTRY_OVERHEAD_BYTES: usize = 128;

/// Aggregate output one stream may accumulate across all its wire records
/// (#5993). Per-record bounds (slice 3) cap one record; an honest provider stops
/// at `max_output_tokens`, but a broken or hostile one can send valid small
/// records forever. Charged for every accumulated content, reasoning and
/// tool-argument byte plus a fixed overhead per entry; hosted result documents
/// are not output tokens and stay governed by their per-record bound. Refusal is
/// the fixed [`limit_error`] code, never the offending data.
///
/// Memory note: the per-record bounds are pre-parse byte bounds. Parsing a
/// legal record of `[0,0,...]` or `[{},{},...]` into a `serde_json::Value`
/// costs roughly 16-30x its bytes (hundreds of MiB for a 16 MiB Responses event
/// or Bedrock frame, and Bedrock parses the envelope and the decoded event), so
/// worst-case resident memory per stream is that multiple of the largest
/// record bound plus this aggregate budget, not the byte bound alone.
#[derive(Debug, Clone, Copy)]
pub struct StreamBudget {
    left: usize,
}

impl Default for StreamBudget {
    fn default() -> Self {
        Self {
            left: DEFAULT_STREAM_OUTPUT_BYTES,
        }
    }
}

impl StreamBudget {
    /// Derive the cap from the request's `max_output_tokens` with generous slack.
    pub fn for_max_output_tokens(max_output_tokens: Option<u32>) -> Self {
        match max_output_tokens {
            Some(tokens) => Self {
                left: (tokens as usize)
                    .saturating_mul(STREAM_BYTES_PER_OUTPUT_TOKEN)
                    .saturating_add(STREAM_OUTPUT_SLACK_BYTES),
            },
            None => Self::default(),
        }
    }

    /// Charge `count` accumulated bytes.
    pub(crate) fn charge(&mut self, count: usize) -> Result<(), ProviderError> {
        self.left = self.left.checked_sub(count).ok_or_else(limit_error)?;
        Ok(())
    }

    /// Charge one new accumulated entry plus its initial bytes.
    pub(crate) fn charge_entry(&mut self, count: usize) -> Result<(), ProviderError> {
        self.charge(count.saturating_add(STREAM_ENTRY_OVERHEAD_BYTES))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stream_budget_derives_from_max_output_tokens_and_refuses_with_the_fixed_code() {
        let mut budget = StreamBudget::for_max_output_tokens(Some(100));
        let allowance = 100 * STREAM_BYTES_PER_OUTPUT_TOKEN + STREAM_OUTPUT_SLACK_BYTES;
        budget.charge(allowance).unwrap();
        let error = budget.charge(1).unwrap_err();
        assert_eq!(error.detail_code, "stream_request_rejected");
        // An absent request limit and an overflowing one stay finite.
        assert_eq!(
            StreamBudget::for_max_output_tokens(None).left,
            DEFAULT_STREAM_OUTPUT_BYTES
        );
        assert!(StreamBudget::for_max_output_tokens(Some(u32::MAX)).left < usize::MAX);
        // An empty entry still costs, so entry floods are bounded in count.
        let mut budget = StreamBudget::for_max_output_tokens(Some(0));
        let entries = STREAM_OUTPUT_SLACK_BYTES / STREAM_ENTRY_OVERHEAD_BYTES;
        for _ in 0..entries {
            budget.charge_entry(0).unwrap();
        }
        assert!(budget.charge_entry(0).is_err());
    }

    #[test]
    fn fragmented_lines_scan_once_and_reject_before_growth() {
        let mut lines = SseLines::new(MAX_CHAT_SSE_LINE_BYTES);
        for _ in 0..MAX_CHAT_SSE_LINE_BYTES {
            assert!(lines.next(&mut &b"x"[..]).unwrap().is_none());
        }
        let capacity = lines.pending.capacity();
        assert!(lines.next(&mut &b"x"[..]).is_err());
        assert_eq!(lines.pending.capacity(), capacity);
        assert_eq!(lines.pending.len(), MAX_CHAT_SSE_LINE_BYTES);
        assert_eq!(lines.scanned, MAX_CHAT_SSE_LINE_BYTES + 1);
        assert!(capacity <= MAX_CHAT_SSE_LINE_BYTES);
        assert_eq!(
            lines.next(&mut &b"\n"[..]).unwrap().unwrap().len(),
            MAX_CHAT_SSE_LINE_BYTES
        );

        let mut lines = SseLines::new(MAX_CHAT_SSE_LINE_BYTES);
        let huge = vec![b'x'; MAX_CHAT_SSE_LINE_BYTES * 8];
        assert!(lines.next(&mut huge.as_slice()).is_err());
        assert_eq!(lines.scanned, MAX_CHAT_SSE_LINE_BYTES + 1);
        assert_eq!(lines.pending.capacity(), 0);
    }

    #[test]
    fn json_budget_checks_raw_and_encoded_size_and_depth() {
        for value in [
            serde_json::json!({"unknown": "x".repeat(MAX_STREAM_ERROR_BYTES + 1)}),
            serde_json::json!({"message": "\u{0}".repeat(MAX_STREAM_ERROR_BYTES / 6)}),
            Value::Array(vec![Value::Null; MAX_STREAM_ERROR_BYTES]),
        ] {
            assert!(bounded_json(&value, MAX_STREAM_ERROR_BYTES).is_err());
        }
        let mut nested = Value::Null;
        for _ in 0..MAX_JSON_DEPTH + 2 {
            nested = Value::Array(vec![nested]);
        }
        assert!(bounded_json(&nested, MAX_STREAM_ERROR_BYTES).is_err());
        assert_eq!(
            bounded_json(&serde_json::json!({"code":503}), MAX_STREAM_ERROR_BYTES).unwrap(),
            "{\"code\":503}"
        );
    }
}
