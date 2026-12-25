//! `recall`: bounded excerpts of the session's own earlier history (#7515).
//!
//! Two sources, both the calling session's own: the events a context reset
//! dropped ([`RecallArchive`], held by the run) and the session's stored tool
//! outputs (the spill store, #1097). A stored output of another session is
//! refused before any read; material that is gone is `unavailable`, never an
//! empty success.
//!
//! # The status line (the contract a scorer reads, #7664)
//!
//! Every answer the tool gives is a successful tool result whose first line is
//! `[recall status=<status> origin=<origin>]`, so the model and a reader of the
//! transcript see the status first, with no `Error: ` prefix:
//!
//! - `found`: an excerpt or matching lines follow.
//! - `no_match`: the source is there and nothing in it matched.
//! - `unavailable`: the events or the stored output are gone or never existed.
//! - `error`: the arguments cannot be used (`origin=arguments`); the reason
//!   follows.
//!
//! #7718: `refused` covers foreign handles and stored outputs that cannot be opened safely.
//! #7719: JSON parse and schema validation errors use the same status line.
//!
//! The whole answer, status line and continuation note included, stays inside
//! [`MAX_RECALL_BYTES`] or the policy's output limit when that is lower. An
//! answer that was cut ends with a `[recall: ...; continue with {...}]` note
//! holding the call that returns the next part.

use super::spill_access::{StoredOutput, read_own_output, refusal, split_handle};
use super::{HarnessTool, ToolContext, ToolExecutionMode};
use crate::recall::{ArchivedEvent, EventSpan, NotHeld, RECALL_TOOL, RecallArchive};
use crate::types::ToolResult;
use regex::{Regex, RegexBuilder};
use rsi_common::spill::{self, SpillConfig};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// Most bytes one `recall` call returns.
pub const MAX_RECALL_BYTES: usize = 16 * 1024;
/// Most matching lines one search returns.
pub const MAX_RECALL_HITS: usize = 20;
/// Query bound in bytes.
pub const MAX_QUERY_BYTES: usize = 256;
/// Characters of a matching line a search shows.
const HIT_LINE_CHARS: usize = 240;
/// Characters of a bad argument an `error` answer repeats.
const ECHO_CHARS: usize = 64;
/// Closes the last search answer line.
const SEARCH_HINT: &str = "[recall: read a hit in context with {\"events\":\"a:b\"}]";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    events: Option<String>,
    #[serde(default)]
    handle: Option<String>,
    #[serde(default)]
    lines: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
}

pub struct RecallTool {
    archive: Arc<RecallArchive>,
    spill: Arc<SpillConfig>,
}

fn status_line(status: &str, origin: &str) -> String {
    format!("[recall status={status} origin={origin}]")
}

/// An answer: always a successful result that opens with the status line.
pub(super) fn answer(status: &str, origin: &str, body: &str) -> ToolResult {
    let mut output = status_line(status, origin);
    if !body.is_empty() {
        output.push('\n');
        output.push_str(body);
    }
    ToolResult {
        success: true,
        output,
        error_msg: None,
    }
}

pub fn argument_error(reason: &str) -> ToolResult {
    let mut result = answer("error", "arguments", reason);
    result
        .output
        .truncate(floor_boundary(&result.output, MAX_RECALL_BYTES));
    result
}

/// A case-insensitive regex; an invalid one is matched literally.
fn pattern(query: &str) -> Result<Regex, String> {
    let build = |text: &str| RegexBuilder::new(text).case_insensitive(true).build();
    build(query)
        .or_else(|_| build(&regex::escape(query)))
        .map_err(|error| format!("recall: unusable query: {error}"))
}

/// The largest char boundary of `text` at or below `at`.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A bad argument as an `error` answer repeats it: its first characters.
fn echo(input: &str) -> String {
    if input.chars().count() <= ECHO_CHARS {
        return input.to_string();
    }
    let mut cut: String = input.chars().take(ECHO_CHARS).collect();
    cut.push('…');
    cut
}

fn parse_span(spec: &str, what: &str) -> Result<(usize, usize), String> {
    spill::parse_range(spec).map_err(|_| {
        format!(
            "recall: bad {what} '{}' (expected a:b, a:, :b or a, 1-based)",
            echo(spec)
        )
    })
}

/// Where a cut excerpt continues: the first line not shown whole, how many of
/// its bytes were shown, and its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Resume {
    line: usize,
    offset: usize,
    line_bytes: usize,
}

/// The lines of one text (an event, a stored output) a call asked for.
struct Excerpt<'a> {
    text: &'a str,
    /// 1-based, inclusive.
    start: usize,
    end: usize,
    /// Bytes of line `start` an earlier call already showed.
    offset: usize,
    /// Show only the matching lines, each after its number.
    pattern: Option<&'a Regex>,
}

impl Excerpt<'_> {
    /// Whole lines within `room` bytes, and where the rest continues when the
    /// lines did not all fit. A first line over `room` is cut inside the line,
    /// so a call always returns something and the next one goes on from there.
    fn render(&self, room: usize) -> (String, Option<Resume>) {
        let mut out = String::new();
        let lines = self
            .text
            .lines()
            .enumerate()
            .skip(self.start - 1)
            .take(self.end.saturating_sub(self.start).saturating_add(1));
        for (index, line) in lines {
            let number = index + 1;
            if self.pattern.is_some_and(|pattern| !pattern.is_match(line)) {
                continue;
            }
            let prefix = match self.pattern {
                Some(_) => format!("{number}:"),
                None => String::new(),
            };
            let skip = if number == self.start {
                floor_boundary(line, self.offset)
            } else {
                0
            };
            let rest = &line[skip..];
            // The line and its newline.
            let fits = out.len() + prefix.len() + rest.len() < room;
            if fits || (out.is_empty() && rest.is_empty()) {
                out.push_str(&prefix);
                out.push_str(rest);
                out.push('\n');
                continue;
            }
            let mut offset = skip;
            if out.is_empty() {
                let room = room.saturating_sub(prefix.len() + "…\n".len());
                // At least one character, so every call moves forward.
                let first = rest.chars().next().map_or(0, char::len_utf8);
                let cut = floor_boundary(rest, room).max(first);
                out.push_str(&prefix);
                out.push_str(&rest[..cut]);
                out.push_str("…\n");
                offset += cut;
            }
            return (
                out,
                Some(Resume {
                    line: number,
                    offset,
                    line_bytes: line.len(),
                }),
            );
        }
        (out, None)
    }

    /// The call that returns the part after `resume`, as JSON. `source` is the
    /// `events` or `handle` argument that names the text.
    fn continuation(&self, source: (&str, &str), query: Option<&str>, resume: Resume) -> String {
        let lines = if self.end == usize::MAX {
            format!("{}:", resume.line)
        } else {
            format!("{}:{}", resume.line, self.end)
        };
        // Keys in alphabetical order, the order serde_json writes by default.
        let mut call = serde_json::Map::new();
        call.insert(source.0.to_string(), Value::from(source.1));
        call.insert("lines".to_string(), Value::from(lines));
        if resume.offset > 0 {
            call.insert("offset".to_string(), Value::from(resume.offset));
        }
        if let Some(query) = query {
            call.insert("query".to_string(), Value::from(query));
        }
        Value::Object(call).to_string()
    }

    /// The note that closes an answer cut at `resume`. `what` names the text
    /// and `total` is its line count.
    fn cut_note(
        &self,
        what: &str,
        total: usize,
        source: (&str, &str),
        query: Option<&str>,
        resume: Resume,
    ) -> String {
        let call = self.continuation(source, query, resume);
        if resume.offset > 0 {
            format!(
                "[recall: line {} of {what} is {} bytes, shown up to byte {}; continue with {call}]",
                resume.line, resume.line_bytes, resume.offset
            )
        } else if self.pattern.is_some() {
            format!(
                "[recall: {what} has more matching lines from line {} on; continue with {call}]",
                resume.line
            )
        } else {
            format!(
                "[recall: {what} has {total} lines, showing {}-{}; continue with {call}]",
                self.start,
                resume.line.saturating_sub(1)
            )
        }
    }

    /// Bytes to keep free for the longest note [`Self::cut_note`] can write
    /// for this text.
    fn note_reserve(
        &self,
        what: &str,
        total: usize,
        source: (&str, &str),
        query: Option<&str>,
    ) -> usize {
        let widest = |offset: usize| Resume {
            line: total,
            offset,
            line_bytes: self.text.len(),
        };
        [widest(0), widest(self.text.len().max(1))]
            .into_iter()
            .map(|resume| self.cut_note(what, total, source, query, resume).len())
            .max()
            .unwrap_or(0)
    }
}

fn clip(line: &str) -> String {
    let line = line.trim_end();
    if line.chars().count() <= HIT_LINE_CHARS {
        return line.to_string();
    }
    let mut cut: String = line.chars().take(HIT_LINE_CHARS).collect();
    cut.push('…');
    cut
}

impl RecallTool {
    pub fn new(archive: Arc<RecallArchive>, spill: Arc<SpillConfig>) -> Self {
        Self { archive, spill }
    }

    fn recall(&self, args: Value, session_id: Option<Uuid>, limit: usize) -> ToolResult {
        let mut result = self
            .answer_for(args, session_id, limit)
            .unwrap_or_else(|reason| argument_error(&reason));
        // Every bounded part is sized to fit; this holds the limit for an
        // answer that repeats an over-long argument, and its status line stays.
        if result.output.len() > limit {
            let cut = floor_boundary(&result.output, limit);
            result.output.truncate(cut);
        }
        result
    }

    fn answer_for(
        &self,
        args: Value,
        session_id: Option<Uuid>,
        limit: usize,
    ) -> Result<ToolResult, String> {
        let args: RecallArgs = serde_json::from_value(args)
            .map_err(|error| format!("invalid recall arguments: {error}"))?;
        let query = args
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());
        if query.is_some_and(|query| query.len() > MAX_QUERY_BYTES) {
            return Err(format!("recall: query over {MAX_QUERY_BYTES} bytes"));
        }
        let lines = args.lines.as_deref();
        if args.offset.is_some() && lines.is_none() {
            return Err("recall: `offset` continues one line; pass it with `lines`".to_string());
        }
        let offset = args.offset.unwrap_or(0);
        match (&args.handle, &args.events) {
            (Some(_), Some(_)) => Err("recall: pass `handle` or `events`, not both".to_string()),
            (Some(handle), None) => {
                self.stored_output(handle, query, lines, offset, session_id, limit)
            }
            (None, Some(events)) => self.events(events, query, lines, offset, limit),
            (None, None) => match query {
                Some(query) if lines.is_none() => self.search(query, None, limit),
                Some(_) => Err("recall: `lines` needs `handle` or one event".to_string()),
                None => Err("recall needs `query`, `events` or `handle`".to_string()),
            },
        }
    }

    /// A stored output of this session, by handle.
    fn stored_output(
        &self,
        handle: &str,
        query: Option<&str>,
        lines: Option<&str>,
        offset: usize,
        session_id: Option<Uuid>,
        limit: usize,
    ) -> Result<ToolResult, String> {
        let handle = handle.trim();
        let Some((key, seq)) = split_handle(handle) else {
            return Err(format!(
                "recall: bad handle '{}' (expected the <session>/<n> of an [rsi-spill ...] stub)",
                echo(handle)
            ));
        };
        let what = format!("stored output {handle}");
        let (start, end) = match lines {
            Some(spec) => parse_span(spec, "lines")?,
            None => (1, usize::MAX),
        };
        let regex = query.map(pattern).transpose()?;
        let StoredOutput { bytes, meta } =
            match read_own_output(&self.spill.root, key, seq, session_id) {
                Ok(output) => output,
                Err(access) => return Ok(refusal(RECALL_TOOL, &what, access)),
            };
        let text = String::from_utf8_lossy(&bytes);
        let origin = match meta {
            Some(meta) => format!("{what} ({meta})"),
            None => what.clone(),
        };
        let excerpt = Excerpt {
            text: &text,
            start,
            end,
            offset,
            pattern: regex.as_ref(),
        };
        let total = text.lines().count();
        let source = ("handle", handle);
        let taken = status_line("found", &origin).len()
            + 1
            + excerpt.note_reserve(&what, total, source, query);
        let (mut body, cut) = excerpt.render(limit.saturating_sub(taken));
        if body.is_empty() {
            let why = match query {
                Some(_) => "No line matched.".to_string(),
                None => format!("No such lines: this stored output has {total} lines."),
            };
            return Ok(answer("no_match", &origin, &why));
        }
        if let Some(resume) = cut {
            body.push_str(&excerpt.cut_note(&what, total, source, query, resume));
        }
        Ok(answer("found", &origin, &body))
    }

    /// A range of archived events, or a search inside it.
    fn events(
        &self,
        spec: &str,
        query: Option<&str>,
        lines: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<ToolResult, String> {
        let (first, last) = parse_span(spec, "events")?;
        let (first, last) = (first as u64, last as u64);
        let origin = if first == last {
            format!("event {first}")
        } else if last == u64::MAX {
            format!("events {first}-")
        } else {
            format!("events {first}-{last}")
        };
        let found = match self.archive.read(first, last) {
            Ok(found) => found,
            Err(reason) => return Ok(answer("unavailable", &origin, &not_held(reason))),
        };
        let span = EventSpan {
            first: found[0].event,
            last: found[found.len() - 1].event,
        };
        if let Some(query) = query {
            if lines.is_some() {
                return Err("recall: pass `lines` or `query` with `events`, not both".into());
            }
            return self.search(query, Some(span), limit);
        }
        let line_range = match lines {
            Some(_) if found.len() > 1 => {
                return Err("recall: `lines` reads inside one event; name a single event".into());
            }
            Some(spec) => Some(parse_span(spec, "lines")?),
            None => None,
        };
        Ok(render_events(
            &found,
            line_range,
            offset,
            last.min(span.last),
            limit,
        ))
    }

    /// Matching lines across the held events.
    fn search(
        &self,
        query: &str,
        within: Option<EventSpan>,
        limit: usize,
    ) -> Result<ToolResult, String> {
        let Some(held) = self.archive.held() else {
            let reason = self
                .archive
                .read(1, u64::MAX)
                .err()
                .unwrap_or(NotHeld::Empty);
            return Ok(answer("unavailable", "events", &not_held(reason)));
        };
        let scope = within.unwrap_or(held);
        let origin = format!("events {}-{}", scope.first, scope.last);
        let (hits, mut omitted) = self
            .archive
            .search(&pattern(query)?, within, MAX_RECALL_HITS);
        if hits.is_empty() {
            return Ok(answer(
                "no_match",
                &origin,
                "No archived line matched. Recall searches only what a compaction dropped: \
                 the conversation above and the files themselves are not in it.",
            ));
        }
        let more = |omitted: usize| {
            format!("[recall: {omitted} more matching lines; narrow the query or pass `events`]\n")
        };
        let taken =
            status_line("found", &origin).len() + 1 + more(usize::MAX).len() + SEARCH_HINT.len();
        let room = limit.saturating_sub(taken);
        let mut body = String::new();
        for (index, hit) in hits.iter().enumerate() {
            let line = format!("{} line {}: {}\n", hit.origin, hit.line, clip(&hit.text));
            if body.len() + line.len() > room {
                omitted += hits.len() - index;
                if index == 0 {
                    // A found answer shows at least its first hit, cut to fit.
                    let cut = floor_boundary(&line, room.saturating_sub("…\n".len()));
                    body.push_str(&line[..cut]);
                    body.push_str("…\n");
                    omitted -= 1;
                }
                break;
            }
            body.push_str(&line);
        }
        if omitted > 0 {
            body.push_str(&more(omitted));
        }
        body.push_str(SEARCH_HINT);
        Ok(answer("found", &origin, &body))
    }
}

fn not_held(reason: NotHeld) -> String {
    match reason {
        NotHeld::Empty => "Nothing is archived: no reset has dropped history in this run, so \
                           what you need is still in the conversation above or was never said."
            .to_string(),
        NotHeld::Evicted { first_held } => format!(
            "These events are no longer available: the archive keeps the newest history and \
             now starts at event {first_held}."
        ),
        NotHeld::EarlierRun { first_held } => format!(
            "These events are no longer available: an earlier run of this session archived \
             them and this run's archive starts at event {first_held}."
        ),
        NotHeld::NotArchived { last } => {
            format!("No such event: the newest archived event is {last}.")
        }
        NotHeld::Unrestored => "These events are no longer available: they could not be \
                                restored from this session's stored history."
            .to_string(),
    }
}

/// Whole events in order, the answer within `limit`; a first event that does
/// not fit is cut by lines, and the closing note holds the call that continues.
fn render_events(
    found: &[ArchivedEvent],
    line_range: Option<(usize, usize)>,
    offset: usize,
    asked_last: u64,
    limit: usize,
) -> ToolResult {
    let (first, last) = (found[0].event, found[found.len() - 1].event);
    let stopped = |event: u64| {
        format!(
            "[recall: stopped before event {event}; continue with \
             {{\"events\":\"{event}:{asked_last}\"}}]"
        )
    };
    // The status line names the events shown, at most all of them.
    let head = status_line("found", &format!("events {first}-{last}")).len() + 1;
    let stop_reserve = if found.len() > 1 {
        stopped(last).len()
    } else {
        0
    };
    let (start, end) = line_range.unwrap_or((1, usize::MAX));
    let mut body = String::new();
    let mut shown_last = first;
    for (index, event) in found.iter().enumerate() {
        let excerpt = Excerpt {
            text: &event.text,
            start,
            end,
            offset,
            pattern: None,
        };
        let total = event.text.lines().count();
        let what = format!("event {}", event.event);
        let number = event.event.to_string();
        let source = ("events", number.as_str());
        let header = format!("--- {} ---\n", event.origin());
        let reserve = if index == 0 {
            stop_reserve.max(excerpt.note_reserve(&what, total, source, None))
        } else {
            stop_reserve
        };
        let room = limit.saturating_sub(head + body.len() + header.len() + reserve);
        let (kept, cut) = excerpt.render(room);
        if index > 0 && cut.is_some() {
            body.push_str(&stopped(event.event));
            break;
        }
        body.push_str(&header);
        body.push_str(&kept);
        shown_last = event.event;
        if let Some(resume) = cut {
            body.push_str(&excerpt.cut_note(&what, total, source, None, resume));
            break;
        }
        if line_range.is_some() && kept.is_empty() {
            body.push_str(&format!("(event {} has {total} lines)\n", event.event));
        }
    }
    let origin = if shown_last == first {
        format!("event {shown_last}")
    } else {
        format!("events {first}-{shown_last}")
    };
    answer("found", &origin, body.trim_end())
}

#[async_trait::async_trait]
impl HarnessTool for RecallTool {
    fn name(&self) -> &str {
        RECALL_TOOL
    }

    fn description(&self) -> &str {
        "Read back this session's own earlier history after a context reset or compaction. `query` \
(regex, case-insensitive) searches the conversation a reset or compaction dropped and returns matching lines with \
their event numbers; `events` (`a:b`, 1-based inclusive) reads those events; `handle` reads a \
stored tool output (the handle of an `[rsi-spill <handle>]` stub), optionally filtered by \
`query`; `lines` (`a:b`) narrows one event or one stored output. Each answer starts with \
`[recall status=... origin=...]`: `found`, `no_match`, `unavailable` when the material is \
gone, `refused` when the stored output cannot be opened safely for this session, or `error` when the \
arguments cannot be used. An answer that was cut ends with the call that continues it. It \
returns what was said or observed then; check the file or run the command again when it may \
have changed since."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"properties":{"query":{"type":"string","description":"Regex (case-insensitive) to search for; alone it searches every archived event"},"events":{"type":"string","description":"Event range a:b (1-based, inclusive) or one event number"},"handle":{"type":"string","description":"Stored-output handle from an [rsi-spill <handle>] stub, in <session>/<n> form"},"lines":{"type":"string","description":"Line range a:b inside one event or one stored output"},"offset":{"type":"integer","minimum":0,"description":"With `lines`: bytes of its first line to skip. Use the value a cut answer names to read the rest of a long line"}}}"#
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::ParallelSafe
    }

    async fn execute(&self, args: Value, _working_dir: &Path) -> ToolResult {
        self.recall(args, None, MAX_RECALL_BYTES)
    }

    async fn execute_with_context(&self, args: Value, context: &ToolContext) -> ToolResult {
        self.recall(
            args,
            context.session_id,
            MAX_RECALL_BYTES.min(context.policy.max_output_bytes),
        )
    }
}

#[cfg(test)]
#[path = "recall_tests.rs"]
mod tests;
