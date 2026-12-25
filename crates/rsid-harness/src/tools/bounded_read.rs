//! #7513: bounded whole-file reads. Under the profile's
//! [`ContextPolicy::BoundedReads`](crate::profile::ContextPolicy::BoundedReads) a
//! `read_file` call with neither `offset` nor `limit` returns a default slice; its
//! result ends with the note [`slice_note`] writes, which names the lines left out
//! and how to request them. [`count_read_backs`] counts, over a transcript, the
//! sliced reads and the later explicit-range reads of a left-out range, the
//! number a paired run weighs against the tokens the slice saved.

use crate::types::{ChatMessage, MessageRole, ToolCall};
use std::collections::HashMap;

const READ_FILE: &str = "read_file";
/// Every slice note starts with this; a numbered file line never does (it starts
/// with its line number), so the note is found without parsing the body.
pub const SLICE_NOTE_PREFIX: &str = "[default slice: lines ";
/// The most lines one explicit-range `read_file` call returns.
const MAX_RANGE_LINES: usize = 2000;

/// The note that ends a sliced whole-file read: lines `next..=total` were left out.
#[must_use]
pub fn slice_note(next: usize, total: usize) -> String {
    format!(
        "{SLICE_NOTE_PREFIX}{next}-{total} were left out ({} of {total} lines). \
         To read them, call read_file with offset={next} and an optional limit \
         (up to {MAX_RANGE_LINES} lines per call).]",
        total + 1 - next
    )
}

/// The left-out range a sliced read's result names, if it carries a slice note.
fn omitted_range(content: &str) -> Option<(usize, usize)> {
    let note = content
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(SLICE_NOTE_PREFIX))?;
    let (range, _) = note.split_once(' ')?;
    let (from, to) = range.split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok()?))
}

fn arguments(call: &ToolCall) -> Option<serde_json::Value> {
    serde_json::from_str(&call.arguments).ok()
}

/// A `read_file` path as the model named it, with `./` prefixes dropped.
fn path_of(args: &serde_json::Value) -> Option<String> {
    let mut path = args.get("path")?.as_str()?;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    (!path.is_empty()).then(|| path.to_string())
}

/// The path and inclusive line range an explicit-range call asks for; `None`
/// for a whole-file read, which is never a read-back.
fn requested_range(args: &serde_json::Value) -> Option<(String, usize, usize)> {
    let number = |key: &str| args.get(key).and_then(serde_json::Value::as_u64);
    let (offset, limit) = (number("offset"), number("limit"));
    if offset.is_none() && limit.is_none() {
        return None;
    }
    let first = usize::try_from(offset.unwrap_or(1)).ok()?.max(1);
    let lines = usize::try_from(limit.unwrap_or(MAX_RANGE_LINES as u64)).ok()?;
    let lines = lines.clamp(1, MAX_RANGE_LINES);
    Some((path_of(args)?, first, first + lines - 1))
}

/// Sliced reads and read-backs in one transcript.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadBacks {
    /// Successful `read_file` results that carried a slice note.
    pub sliced: usize,
    /// Sliced reads whose left-out range a later explicit-range `read_file` of
    /// the same path asked for (each sliced read counts at most once).
    pub read_back: usize,
}

/// Count the sliced reads of `history` and how many of them were read back.
#[must_use]
pub fn count_read_backs(history: &[ChatMessage]) -> ReadBacks {
    let mut calls: HashMap<&str, &ToolCall> = HashMap::new();
    // Left-out ranges not read back yet: (path, first, last).
    let mut pending: Vec<(String, usize, usize)> = Vec::new();
    let mut counts = ReadBacks::default();
    for message in history {
        for call in message
            .tool_calls
            .iter()
            .filter(|call| call.name == READ_FILE)
        {
            calls.insert(call.id.as_str(), call);
            let Some((path, first, last)) = arguments(call).as_ref().and_then(requested_range)
            else {
                continue;
            };
            let before = pending.len();
            pending.retain(|(p, from, to)| !(*p == path && first <= *to && last >= *from));
            counts.read_back += before - pending.len();
        }
        if message.role != MessageRole::Tool || message.is_error {
            continue;
        }
        let Some(call) = (message.tool_call_id.as_deref()).and_then(|id| calls.get(id)) else {
            continue;
        };
        let Some((from, to)) = omitted_range(&message.content) else {
            continue;
        };
        if let Some(path) = arguments(call).as_ref().and_then(path_of) {
            counts.sliced += 1;
            pending.push((path, from, to));
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, args: serde_json::Value) -> ChatMessage {
        ChatMessage {
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: READ_FILE.into(),
                arguments: args.to_string(),
                hosted: false,
                hosted_result: None,
            }],
            ..ChatMessage::assistant("")
        }
    }

    fn result(id: &str, content: &str) -> ChatMessage {
        ChatMessage::tool_result(id, content)
    }

    #[test]
    fn the_note_names_the_left_out_lines_and_how_to_request_them() {
        assert_eq!(
            slice_note(201, 2500),
            "[default slice: lines 201-2500 were left out (2300 of 2500 lines). To read \
             them, call read_file with offset=201 and an optional limit (up to 2000 lines \
             per call).]"
        );
        assert_eq!(
            omitted_range(&format!(
                "1\ta\n[lines 1-200 of 2500]\n{}",
                slice_note(201, 2500)
            )),
            Some((201, 2500))
        );
        assert_eq!(omitted_range("1\ta\n[lines 1-1 of 1]"), None);
    }

    #[test]
    fn a_later_read_of_the_left_out_range_is_one_read_back() {
        let sliced = format!("1\tx\n[lines 1-200 of 900]\n{}", slice_note(201, 900));
        let history = vec![
            call("a", serde_json::json!({"path": "./src/big.rs"})),
            result("a", &sliced),
            // Inside the shown slice, another file and a whole-file reread: none count.
            call(
                "b",
                serde_json::json!({"path": "src/big.rs", "offset": 10, "limit": 50}),
            ),
            result("b", "10\tx"),
            call(
                "c",
                serde_json::json!({"path": "src/other.rs", "offset": 300}),
            ),
            result("c", "300\tx"),
            call("d", serde_json::json!({"path": "src/big.rs"})),
            result("d", &sliced),
            // The left-out range: one read-back for each sliced read it covers.
            call(
                "e",
                serde_json::json!({"path": "src/big.rs", "offset": 190, "limit": 20}),
            ),
            result("e", "190\tx"),
            call(
                "f",
                serde_json::json!({"path": "src/big.rs", "offset": 400}),
            ),
            result("f", "400\tx"),
        ];
        assert_eq!(
            count_read_backs(&history),
            ReadBacks {
                sliced: 2,
                read_back: 2
            }
        );
        // A failed read carries no slice, and an unsliced file has nothing to read back.
        let failed = vec![
            call("a", serde_json::json!({"path": "src/big.rs"})),
            ChatMessage {
                is_error: true,
                ..result("a", &sliced)
            },
            call(
                "b",
                serde_json::json!({"path": "src/big.rs", "offset": 400}),
            ),
        ];
        assert_eq!(count_read_backs(&failed), ReadBacks::default());
    }
}
