//! Native `code_search`: several searches in one read-only call (#7514).
//!
//! The Harness audit (#7505, table d) found 58% of full-surface turns only
//! navigate, at 1.07 tool calls per turn. This tool lets one call carry up to
//! [`MAX_QUERIES`] queries of four kinds (`text` words, a `symbol`, a `regex`,
//! a `file` name). One walk over the tree evaluates all of them; the answer is
//! one list of file-and-line hits with short excerpts, grouped by file and cut
//! to a byte limit it never exceeds. No model is involved.
//!
//! `text` ranking follows the offline baseline of #7498 (`search.sh`), which
//! put the decisive line at rank 1-2 on all 29 identifier, caller and
//! wrong-scope points: identifier-like words (stopwords dropped), weighted by
//! inverse document frequency, a bonus for a line that defines a word, half the
//! weight of words found elsewhere in the same file, and no answer when the
//! best line covers less than half the query's weight. Two #7498 findings are
//! built in: a `no exact match` line names identifier-like words that occur
//! nowhere (it flagged 5 of 6 unanswerable queries there), and documentation,
//! agent prompt, data and vendored files are down-ranked, since they repeat a query's
//! wording and outranked the code on symptom queries.

use super::grep::{lines, read_searchable};
use super::navigation::{
    Budget, FileGlob, SearchScope, StopReason, clip_at_char_boundary, failure, optional_uint,
    run_blocking, walker,
};
use super::{HarnessTool, ToolContext, ToolExecutionMode};
use crate::types::ToolResult;
use regex::bytes::{Regex, RegexBuilder};
use rsi_common::credential_file_guard::credential_path_refusal;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// Most queries one call may carry.
pub const MAX_QUERIES: usize = 8;
/// Default byte limit of the whole answer.
const DEFAULT_MAX_BYTES: usize = 6_000;
/// Smallest and largest `max_bytes` a call may ask for.
const MIN_MAX_BYTES: usize = 2_000;
const HARD_MAX_BYTES: usize = 16_000;
const DEFAULT_PER_QUERY: usize = 5;
const MAX_PER_QUERY: usize = 20;
const DEFAULT_CONTEXT: usize = 1;
const MAX_CONTEXT: usize = 4;
/// Excerpt lines are clipped to this many bytes.
const MAX_EXCERPT_BYTES: usize = 160;
/// The query text echoed in the summary is clipped to this many bytes.
const MAX_ECHO_BYTES: usize = 48;
/// Room kept for the closing notes, so they never push past the limit.
const FOOTER_RESERVE: usize = 240;
/// `text` queries use at most this many words (#7498: 8).
const MAX_TERMS: usize = 8;
/// Bits in a needle mask.
const MAX_NEEDLES: usize = 64;
/// Lines kept per file and query before ranking: the strongest by distinct
/// words, plus the first few lines of each word, so a rare word survives.
const KEEP_PER_FILE: usize = 32;
const KEEP_PER_NEEDLE: usize = 4;
/// Candidate lines kept per query; past it the query says it is saturated.
const MAX_CANDIDATES: usize = 250_000;
/// At most this many hits per file and query, at least this many lines apart.
const PICKS_PER_FILE: usize = 2;
const MIN_PICK_GAP: usize = 20;
/// A `text` query answers only when its best line covers this share of the
/// query's weight (#7498).
const MIN_COVERAGE: f64 = 0.5;
/// Score multiplier for documentation, agent prompt and data files.
const ASIDE_WEIGHT: f64 = 0.35;
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "where", "which", "what", "when", "how",
    "does", "into", "are", "was", "not", "its", "has", "have", "can", "will", "should", "would",
    "there", "their", "them", "then", "than", "also", "only", "about", "after", "before", "each",
    "every", "some", "any", "all", "use", "used", "uses", "using", "set", "get", "file", "files",
    "code", "line", "lines", "function", "value", "values", "check", "whether", "make", "sure",
    "find", "look", "see",
];
const DEFINITION_KEYWORDS: &[&str] = &[
    "fn", "struct", "enum", "trait", "const", "type", "mod", "static", "def", "class",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Symbol,
    Regex,
    File,
}

impl Kind {
    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("text") => Ok(Self::Text),
            Some("symbol") => Ok(Self::Symbol),
            Some("regex") => Ok(Self::Regex),
            Some("file") => Ok(Self::File),
            Some(other) => Err(format!(
                "invalid_arguments: query kind '{other}' is not one of text, symbol, regex, file"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Symbol => "symbol",
            Self::Regex => "regex",
            Self::File => "file",
        }
    }
}

/// One word of a `text` query and, when it is snake or camel case, its parts
/// of four or more characters (used when the whole word occurs nowhere).
struct Term {
    needle: usize,
    parts: Vec<usize>,
}

struct TextQuery {
    /// Original-case words; index = mask bit.
    needles: Vec<String>,
    needle_res: Vec<Regex>,
    terms: Vec<Term>,
    prefilter: Regex,
    /// Identifier-like query words that must occur exactly (case-sensitive).
    exact: Vec<(String, Regex)>,
}

struct SymbolQuery {
    word: Regex,
    /// The name a definition line declares: the last `::` segment.
    defined: String,
}

enum Matcher {
    Text(TextQuery),
    Symbol(SymbolQuery),
    Regex(Regex),
    File(FileMatcher),
}

enum FileMatcher {
    Glob(FileGlob),
    Name(String),
}

struct Query {
    kind: Kind,
    raw: String,
    matcher: Matcher,
}

struct Request {
    queries: Vec<Query>,
    glob: Option<FileGlob>,
    scope: SearchScope,
    per_query: usize,
    context: usize,
    max_bytes: usize,
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn literal(text: &str, case_insensitive: bool) -> Result<Regex, String> {
    RegexBuilder::new(&regex::escape(text))
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|error| format!("invalid_pattern: {error}"))
}

/// Words of three or more identifier characters (or numbers of three or more
/// digits), stopwords dropped, deduplicated case-insensitively, at most eight.
fn text_terms(query: &str) -> Vec<String> {
    let token = Regex::new(r"[A-Za-z_][A-Za-z0-9_]{2,}|[0-9]{3,}").expect("static regex");
    let mut seen = std::collections::HashSet::new();
    token
        .find_iter(query.as_bytes())
        .map(|found| String::from_utf8_lossy(found.as_bytes()).into_owned())
        .filter(|word| {
            let lower = word.to_ascii_lowercase();
            !STOPWORDS.contains(&lower.as_str()) && seen.insert(lower)
        })
        .take(MAX_TERMS)
        .collect()
}

/// Identifier-like words (`a::b` paths, snake_case, camelCase) of four or more
/// characters: the ones a `no exact match` line may name.
fn exact_tokens(query: &str) -> Vec<String> {
    let token = Regex::new(
        r"[A-Za-z_][A-Za-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)+|[A-Za-z0-9]*_[A-Za-z0-9_]+|[a-z]+[A-Z][A-Za-z0-9]*",
    )
    .expect("static regex");
    let mut out: Vec<String> = Vec::new();
    for found in token.find_iter(query.as_bytes()) {
        let word = String::from_utf8_lossy(found.as_bytes()).into_owned();
        if word.len() >= 4 && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

/// The snake and camel parts of `word` of four or more characters.
fn word_parts(word: &str) -> Vec<String> {
    let mut split = String::new();
    let mut previous_lower = false;
    for character in word.chars() {
        if character.is_ascii_uppercase() && previous_lower {
            split.push('_');
        }
        previous_lower = character.is_ascii_lowercase();
        split.push(character);
    }
    if !split.contains('_') {
        return Vec::new();
    }
    split
        .split('_')
        .filter(|part| part.len() >= 4)
        .map(str::to_string)
        .collect()
}

/// The mask bit of `word`, added when new and there is room.
fn add_needle(needles: &mut Vec<String>, word: &str) -> Option<usize> {
    if let Some(at) = needles.iter().position(|n| n.eq_ignore_ascii_case(word)) {
        return Some(at);
    }
    (needles.len() < MAX_NEEDLES).then(|| {
        needles.push(word.to_string());
        needles.len() - 1
    })
}

fn text_query(raw: &str) -> Result<TextQuery, String> {
    let mut needles: Vec<String> = Vec::new();
    let mut terms = Vec::new();
    for word in text_terms(raw) {
        let Some(needle) = add_needle(&mut needles, &word) else {
            break;
        };
        let parts = word_parts(&word)
            .iter()
            .filter_map(|part| add_needle(&mut needles, part))
            .filter(|part| *part != needle)
            .collect();
        terms.push(Term { needle, parts });
    }
    if terms.is_empty() {
        return Err(format!(
            "invalid_arguments: text query '{}' has no searchable word (3+ identifier \
             characters, not a stopword)",
            echo(raw)
        ));
    }
    let alternation = needles
        .iter()
        .map(|needle| regex::escape(needle))
        .collect::<Vec<_>>()
        .join("|");
    let prefilter = RegexBuilder::new(&alternation)
        .case_insensitive(true)
        .build()
        .map_err(|error| format!("invalid_pattern: {error}"))?;
    let needle_res = needles
        .iter()
        .map(|needle| literal(needle, true))
        .collect::<Result<_, _>>()?;
    let exact = exact_tokens(raw)
        .into_iter()
        .map(|token| literal(&token, false).map(|re| (token, re)))
        .collect::<Result<_, _>>()?;
    Ok(TextQuery {
        needles,
        needle_res,
        terms,
        prefilter,
        exact,
    })
}

fn symbol_query(raw: &str) -> Result<SymbolQuery, String> {
    let name = raw.trim();
    let starts_word = name.bytes().next().is_some_and(is_ident);
    let ends_word = name.bytes().last().is_some_and(is_ident);
    let pattern = format!(
        "{}{}{}",
        if starts_word { r"(?-u:\b)" } else { "" },
        regex::escape(name),
        if ends_word { r"(?-u:\b)" } else { "" },
    );
    let word = Regex::new(&pattern).map_err(|error| format!("invalid_pattern: {error}"))?;
    let defined = name.rsplit("::").next().unwrap_or(name).to_string();
    Ok(SymbolQuery { word, defined })
}

fn parse_query(value: &serde_json::Value) -> Result<Query, String> {
    let (raw, kind) = match value {
        serde_json::Value::String(text) => (text.as_str(), Kind::Text),
        serde_json::Value::Object(map) => (
            map.get("query")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            Kind::parse(map.get("kind").and_then(serde_json::Value::as_str))?,
        ),
        _ => {
            return Err(
                "invalid_arguments: each query is an object {query, kind} or a string".into(),
            );
        }
    };
    if raw.trim().is_empty() {
        return Err("invalid_arguments: every query needs a non-empty query string".into());
    }
    if let Some(refusal) = credential_path_refusal(raw).filter(|_| kind == Kind::File) {
        return Err(refusal.to_string());
    }
    let matcher = match kind {
        Kind::Text => Matcher::Text(text_query(raw)?),
        Kind::Symbol => Matcher::Symbol(symbol_query(raw)?),
        Kind::Regex => Matcher::Regex(
            RegexBuilder::new(raw)
                .multi_line(true)
                .build()
                .map_err(|error| format!("invalid_pattern: {error}"))?,
        ),
        Kind::File => {
            let trimmed = raw.trim();
            Matcher::File(if trimmed.contains(['*', '?', '[', '{']) {
                FileMatcher::Glob(
                    FileGlob::new(trimmed).map_err(|error| format!("invalid_glob: {error}"))?,
                )
            } else {
                FileMatcher::Name(trimmed.trim_start_matches("./").to_ascii_lowercase())
            })
        }
    };
    Ok(Query {
        kind,
        raw: raw.to_string(),
        matcher,
    })
}

impl Request {
    fn parse(
        args: &serde_json::Value,
        working_dir: &Path,
        policy_max_bytes: usize,
    ) -> Result<Self, ToolResult> {
        let items = args
            .get("queries")
            .and_then(serde_json::Value::as_array)
            .filter(|items| !items.is_empty())
            .ok_or_else(|| failure("invalid_arguments: queries must be a non-empty array"))?;
        if items.len() > MAX_QUERIES {
            return Err(failure(format!(
                "invalid_arguments: at most {MAX_QUERIES} queries per call, got {}",
                items.len()
            )));
        }
        let queries = items
            .iter()
            .map(parse_query)
            .collect::<Result<Vec<_>, _>>()
            // #7514: parser errors quote the query, so a refusal obeys the size limit too.
            .map_err(|error| {
                failure(clip_at_char_boundary(&error, MIN_MAX_BYTES.min(policy_max_bytes)).0)
            })?;
        for field in ["path", "glob"] {
            if let Some(refusal) = args
                .get(field)
                .and_then(serde_json::Value::as_str)
                .and_then(credential_path_refusal)
            {
                return Err(failure(refusal));
            }
        }
        let glob = match args.get("glob").and_then(serde_json::Value::as_str) {
            Some(glob) if !glob.trim().is_empty() => Some(
                FileGlob::new(glob).map_err(|error| failure(format!("invalid_glob: {error}")))?,
            ),
            _ => None,
        };
        let per_query = match optional_uint(args, "per_query").map_err(failure)? {
            None => DEFAULT_PER_QUERY,
            Some(0) => return Err(failure("invalid_arguments: per_query must be at least 1")),
            Some(n) => n.min(MAX_PER_QUERY),
        };
        let context = optional_uint(args, "context")
            .map_err(failure)?
            .unwrap_or(DEFAULT_CONTEXT)
            .min(MAX_CONTEXT);
        let max_bytes = optional_uint(args, "max_bytes")
            .map_err(failure)?
            .unwrap_or(DEFAULT_MAX_BYTES)
            .clamp(MIN_MAX_BYTES, HARD_MAX_BYTES)
            .min(policy_max_bytes);
        let path_arg = args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Ok(Self {
            queries,
            glob,
            scope: SearchScope::resolve(working_dir, path_arg)?,
            per_query,
            context,
            max_bytes,
        })
    }
}

/// Documentation, agent prompt, data and vendored files: they repeat a query's wording
/// without being the code it asks about (#7498), so their hits rank lower.
fn is_aside(display: &str) -> bool {
    let lower = display.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let extension = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    matches!(
        extension,
        "md" | "markdown"
            | "rst"
            | "txt"
            | "adoc"
            | "html"
            | "htm"
            | "json"
            | "jsonl"
            | "lock"
            | "svg"
            | "map"
            | "csv"
            | "tsv"
    ) || name.ends_with(".min.js")
        || lower.split('/').any(|component| {
            matches!(
                component,
                "docs" | "thoughts" | ".claude" | ".agents" | "vendor"
            )
        })
}

/// The identifiers `line` declares (`fn name`, `struct name`, ...).
fn declared_names(line: &[u8]) -> Vec<&[u8]> {
    let mut names = Vec::new();
    for keyword in DEFINITION_KEYWORDS.iter().map(|keyword| keyword.as_bytes()) {
        let mut from = 0;
        while let Some(found) = line[from..]
            .windows(keyword.len())
            .position(|window| window == keyword)
        {
            let at = from + found;
            from = at + 1;
            if at > 0 && is_ident(line[at - 1]) {
                continue;
            }
            let rest = &line[at + keyword.len()..];
            let name_start = rest
                .iter()
                .position(|byte| *byte != b' ' && *byte != b'\t')
                .unwrap_or(rest.len());
            if name_start == 0 {
                continue;
            }
            let name = &rest[name_start..];
            let length = name
                .iter()
                .position(|byte| !is_ident(*byte))
                .unwrap_or(name.len());
            if length > 0 {
                names.push(&name[..length]);
            }
        }
    }
    names
}

/// Whether `line` declares `name` exactly.
fn defines(line: &[u8], name: &str) -> bool {
    declared_names(line).contains(&name.as_bytes())
}

/// Whether `line` holds `word` in its exact case as a whole identifier.
fn has_word(line: &[u8], word: &str) -> bool {
    let word = word.as_bytes();
    if word.is_empty() || line.len() < word.len() {
        return false;
    }
    (0..=line.len() - word.len()).any(|at| {
        &line[at..at + word.len()] == word
            && (at == 0 || !is_ident(line[at - 1]))
            && line
                .get(at + word.len())
                .is_none_or(|byte| !is_ident(*byte))
    })
}

/// A line that opens a definition, for ranking `regex` hits.
fn looks_like_definition(line: &[u8]) -> bool {
    let start = line
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(line.len());
    let mut rest = &line[start..];
    for prefix in [&b"pub"[..], b"async", b"unsafe", b"export", b"extern"] {
        if rest.starts_with(prefix) {
            let mut cut = prefix.len();
            if rest.get(cut) == Some(&b'(') {
                cut += rest[cut..]
                    .iter()
                    .position(|b| *b == b')')
                    .map_or(0, |p| p + 1);
            }
            rest = rest[cut..].trim_ascii_start();
        }
    }
    DEFINITION_KEYWORDS.iter().any(|keyword| {
        rest.starts_with(keyword.as_bytes())
            && rest
                .get(keyword.len())
                .is_some_and(|byte| byte.is_ascii_whitespace())
    })
}

/// Byte offsets where each line starts.
fn line_starts(bytes: &[u8]) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'\n')
                .map(|(at, _)| at + 1),
        )
        .filter(|start| *start < bytes.len())
        .collect()
}

fn line_at<'a>(bytes: &'a [u8], starts: &[usize], index: usize) -> &'a [u8] {
    let end = starts.get(index + 1).map_or(bytes.len(), |next| next - 1);
    let line = &bytes[starts[index]..end.max(starts[index])];
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn line_index(starts: &[usize], offset: usize) -> usize {
    starts
        .partition_point(|start| *start <= offset)
        .saturating_sub(1)
}

/// One candidate line of a `text` query.
struct TextCandidate {
    file: u32,
    line: u32,
    mask: u64,
    /// Words the line declares exactly (`fn word`).
    defined: u64,
    /// Words inside a name the line declares (`fn spawn_word_loop`).
    inside: u64,
    /// Words the line holds in their exact case as a whole word.
    exact: u64,
}

/// One scored candidate of the other kinds (`line` is `None` for a file hit).
struct Scored {
    file: u32,
    line: Option<u32>,
    score: f64,
}

#[derive(Default)]
struct QueryState {
    text: Vec<TextCandidate>,
    /// Per file with any word: the file's word mask.
    file_masks: BTreeMap<u32, u64>,
    scored: Vec<Scored>,
    exact_found: Vec<bool>,
    /// `text` only: how many lines hold each word mask, so the summary counts
    /// only lines with a weighted word.
    line_masks: std::collections::HashMap<u64, usize>,
    /// Matching lines (or files), before ranking and caps.
    matched: usize,
    definitions: usize,
    saturated: bool,
}

#[derive(Default)]
struct Walk {
    files: Vec<String>,
    states: Vec<QueryState>,
    files_searched: usize,
    skipped_binary: usize,
    skipped_large: usize,
    unreadable: usize,
    skipped_credential: usize,
    stop: Option<StopReason>,
}

impl Walk {
    fn file_index(&mut self, display: &str) -> u32 {
        if self.files.last().map(String::as_str) != Some(display) {
            self.files.push(display.to_string());
        }
        u32::try_from(self.files.len() - 1).unwrap_or(u32::MAX)
    }
}

fn scan_text(query: &TextQuery, state: &mut QueryState, file: u32, bytes: &[u8], starts: &[usize]) {
    for (found, (_, re)) in state.exact_found.iter_mut().zip(&query.exact) {
        if !*found && re.is_match(bytes) {
            *found = true;
        }
    }
    if !query.prefilter.is_match(bytes) {
        return;
    }
    let mut lines: BTreeMap<usize, u64> = BTreeMap::new();
    let mut file_mask = 0u64;
    for (bit, re) in query.needle_res.iter().enumerate() {
        for found in re.find_iter(bytes) {
            *lines.entry(line_index(starts, found.start())).or_default() |= 1 << bit;
            file_mask |= 1 << bit;
        }
    }
    if file_mask == 0 {
        return;
    }
    state.file_masks.insert(file, file_mask);
    for mask in lines.values() {
        *state.line_masks.entry(*mask).or_default() += 1;
    }
    let mut rows: Vec<TextCandidate> = lines
        .into_iter()
        .map(|(index, mask)| {
            let text = line_at(bytes, starts, index);
            let names = declared_names(text);
            let (mut defined, mut inside, mut exact) = (0u64, 0u64, 0u64);
            for (bit, needle) in query.needles.iter().enumerate() {
                if mask & (1 << bit) == 0 {
                    continue;
                }
                if has_word(text, needle) {
                    exact |= 1 << bit;
                }
                let lower = needle.to_ascii_lowercase();
                for name in &names {
                    if *name == needle.as_bytes() {
                        defined |= 1 << bit;
                    } else if name
                        .to_ascii_lowercase()
                        .windows(lower.len())
                        .any(|w| w == lower.as_bytes())
                    {
                        inside |= 1 << bit;
                    }
                }
            }
            TextCandidate {
                file,
                line: u32::try_from(index).unwrap_or(u32::MAX),
                mask,
                defined,
                inside: inside & !defined,
                exact,
            }
        })
        .collect();
    if rows.len() > KEEP_PER_FILE {
        let mut keep = vec![false; rows.len()];
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|at| {
            let row = &rows[*at];
            std::cmp::Reverse((
                row.mask.count_ones() + (row.defined | row.inside).count_ones(),
                u32::MAX - row.line,
            ))
        });
        for at in order.into_iter().take(KEEP_PER_FILE) {
            keep[at] = true;
        }
        for bit in 0..query.needles.len() {
            rows.iter()
                .enumerate()
                .filter(|(_, row)| row.mask & (1 << bit) != 0)
                .take(KEEP_PER_NEEDLE)
                .for_each(|(at, _)| keep[at] = true);
        }
        let mut flags = keep.into_iter();
        rows.retain(|_| flags.next().unwrap_or(false));
    }
    let room = MAX_CANDIDATES.saturating_sub(state.text.len());
    if rows.len() > room {
        state.saturated = true;
        rows.truncate(room);
    }
    state.text.extend(rows);
}

fn push_scored(state: &mut QueryState, rows: Vec<Scored>) {
    let room = MAX_CANDIDATES.saturating_sub(state.scored.len());
    if rows.len() > room {
        state.saturated = true;
    }
    state.scored.extend(rows.into_iter().take(room));
}

/// Score the matching lines of a `symbol` or `regex` query in one file:
/// definitions 3, other lines 1; at most [`KEEP_PER_FILE`] kept, definitions
/// first.
fn scan_lines(
    state: &mut QueryState,
    file: u32,
    weight: f64,
    hits: impl Iterator<Item = (usize, bool)>,
) {
    let mut rows: Vec<(usize, bool)> = hits.collect();
    if rows.is_empty() {
        return;
    }
    state.matched += rows.len();
    state.definitions += rows.iter().filter(|(_, def)| *def).count();
    rows.sort_by_key(|(line, def)| (!*def, *line));
    rows.truncate(KEEP_PER_FILE);
    let scored = rows
        .into_iter()
        .map(|(line, def)| Scored {
            file,
            line: Some(u32::try_from(line).unwrap_or(u32::MAX)),
            score: if def { 3.0 } else { 1.0 } * weight,
        })
        .collect();
    push_scored(state, scored);
}

fn file_score(matcher: &FileMatcher, relative: &Path, display: &str) -> Option<f64> {
    match matcher {
        FileMatcher::Glob(glob) => glob.is_match(relative).then_some(2.0),
        FileMatcher::Name(name) => {
            let lower = display.to_ascii_lowercase();
            let file_name = lower.rsplit('/').next().unwrap_or(&lower);
            let stem = file_name.split('.').next().unwrap_or(file_name);
            if file_name == name || stem == name || lower == *name {
                Some(3.0)
            } else if file_name.contains(name.as_str()) {
                Some(2.0)
            } else if lower.contains(name.as_str()) {
                Some(1.0)
            } else {
                None
            }
        }
    }
}

fn walk(request: &Request, budget: &Budget) -> Walk {
    let scope = &request.scope;
    let root_is_file = scope.root.is_file();
    let mut walk = Walk {
        states: request
            .queries
            .iter()
            .map(|query| QueryState {
                exact_found: match &query.matcher {
                    Matcher::Text(text) => vec![false; text.exact.len()],
                    _ => Vec::new(),
                },
                ..QueryState::default()
            })
            .collect(),
        ..Walk::default()
    };
    let wants_content = request.queries.iter().any(|query| query.kind != Kind::File);
    for entry in walker(&scope.root).build() {
        if let Some(reason) = budget.stop_reason() {
            walk.stop = Some(reason);
            break;
        }
        let Ok(entry) = entry else {
            walk.unreadable += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let relative = path.strip_prefix(&scope.root).unwrap_or(path);
        if let Some(glob) = &request.glob
            && !root_is_file
            && !glob.is_match(relative)
        {
            continue;
        }
        if credential_path_refusal(&path.to_string_lossy()).is_some() {
            walk.skipped_credential += 1;
            continue;
        }
        let display = scope.display(path);
        let weight = if is_aside(&display) {
            ASIDE_WEIGHT
        } else {
            1.0
        };
        for (query, at) in request.queries.iter().zip(0..) {
            if let Matcher::File(matcher) = &query.matcher
                && let Some(score) = file_score(matcher, relative, &display)
            {
                let file = walk.file_index(&display);
                let state = &mut walk.states[at];
                state.matched += 1;
                push_scored(
                    state,
                    vec![Scored {
                        file,
                        line: None,
                        score: score * weight,
                    }],
                );
            }
        }
        if !wants_content {
            continue;
        }
        let bytes = match read_searchable(path) {
            Ok(bytes) => bytes,
            Err(skip) => {
                match skip {
                    super::grep::Skip::Binary => walk.skipped_binary += 1,
                    super::grep::Skip::Large => walk.skipped_large += 1,
                    super::grep::Skip::Unreadable => walk.unreadable += 1,
                }
                continue;
            }
        };
        walk.files_searched += 1;
        let starts = line_starts(&bytes);
        let file = walk.file_index(&display);
        for (query, at) in request.queries.iter().zip(0..) {
            let state = &mut walk.states[at];
            match &query.matcher {
                Matcher::Text(text) => scan_text(text, state, file, &bytes, &starts),
                Matcher::Symbol(symbol) => {
                    if !symbol.word.is_match(&bytes) {
                        continue;
                    }
                    let mut seen = std::collections::BTreeSet::new();
                    for found in symbol.word.find_iter(&bytes) {
                        seen.insert(line_index(&starts, found.start()));
                    }
                    let hits = seen.into_iter().map(|index| {
                        (
                            index,
                            defines(line_at(&bytes, &starts, index), &symbol.defined),
                        )
                    });
                    scan_lines(state, file, weight, hits);
                }
                Matcher::Regex(re) => {
                    if !re.is_match(&bytes) {
                        continue;
                    }
                    let hits = lines(&bytes)
                        .enumerate()
                        .filter(|(_, line)| re.is_match(line))
                        .map(|(index, line)| (index, looks_like_definition(line)));
                    scan_lines(state, file, weight, hits);
                }
                Matcher::File(_) => {}
            }
        }
    }
    walk
}

fn idf(files: usize, df: usize) -> f64 {
    let (n, d) = (files as f64, df as f64);
    ((n - d + 0.5) / (d + 0.5) + 1.0).ln()
}

/// Rank a `text` query's candidates (#7498 `search.sh`); `None` when the best
/// line covers less than [`MIN_COVERAGE`] of the query's weight.
fn rank_text(query: &TextQuery, state: &QueryState, walk: &Walk) -> (usize, Option<Vec<Scored>>) {
    let mut df = vec![0usize; query.needles.len()];
    for mask in state.file_masks.values() {
        for (bit, count) in df.iter_mut().enumerate() {
            *count += usize::from(mask & (1 << bit) != 0);
        }
    }
    let mut weights = vec![0.0f64; query.needles.len()];
    for term in &query.terms {
        if df[term.needle] > 0 {
            weights[term.needle] = idf(walk.files_searched, df[term.needle]);
        } else {
            for part in term.parts.iter().filter(|part| df[**part] > 0) {
                weights[*part] = idf(walk.files_searched, df[*part]);
            }
        }
    }
    let weigh = |mask: u64| -> f64 {
        (0..weights.len())
            .filter(|bit| mask & (1 << bit) != 0)
            .map(|bit| weights[bit])
            .sum()
    };
    let matched = state
        .line_masks
        .iter()
        .filter(|(mask, _)| weigh(**mask) > 0.0)
        .map(|(_, count)| count)
        .sum();
    let total: f64 = weights.iter().sum();
    if total <= 0.0 {
        return (matched, None);
    }
    let mut best_coverage = 0.0f64;
    let mut ranked = Vec::new();
    for row in &state.text {
        let held = weigh(row.mask);
        if held <= 0.0 {
            continue;
        }
        let file_mask = state.file_masks.get(&row.file).copied().unwrap_or(0);
        let elsewhere = weigh(file_mask & !row.mask);
        best_coverage = best_coverage.max((held + elsewhere) / total);
        let aside = if is_aside(&walk.files[row.file as usize]) {
            ASIDE_WEIGHT
        } else {
            1.0
        };
        ranked.push(Scored {
            file: row.file,
            line: Some(row.line),
            score: (held
                + weigh(row.defined)
                + 0.5 * (weigh(row.inside) + weigh(row.exact) + elsewhere))
                * aside,
        });
    }
    (matched, (best_coverage >= MIN_COVERAGE).then_some(ranked))
}

/// Best first, then at most [`PICKS_PER_FILE`] per file, [`MIN_PICK_GAP`]
/// lines apart, `limit` in all.
fn pick(mut rows: Vec<Scored>, walk: &Walk, limit: usize) -> Vec<(u32, Option<u32>)> {
    rows.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| walk.files[left.file as usize].cmp(&walk.files[right.file as usize]))
            .then_with(|| left.line.cmp(&right.line))
    });
    let mut taken: BTreeMap<u32, Vec<Option<u32>>> = BTreeMap::new();
    let mut picks = Vec::new();
    for row in rows {
        if picks.len() == limit {
            break;
        }
        let earlier = taken.entry(row.file).or_default();
        if earlier.len() >= PICKS_PER_FILE
            || earlier.iter().any(|line| match (line, row.line) {
                (Some(a), Some(b)) => a.abs_diff(b) < MIN_PICK_GAP as u32,
                _ => true,
            })
        {
            continue;
        }
        earlier.push(row.line);
        picks.push((row.file, row.line));
    }
    picks
}

struct Outcome {
    summary: String,
    picks: Vec<(u32, Option<u32>)>,
}

fn echo(raw: &str) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let (kept, dropped) = clip_at_char_boundary(&flat, MAX_ECHO_BYTES);
    if dropped == 0 {
        kept.to_string()
    } else {
        format!("{kept}...")
    }
}

fn resolve(query: &Query, state: &QueryState, walk: &Walk, per_query: usize) -> Outcome {
    let mut notes: Vec<String> = Vec::new();
    if let Matcher::Text(text) = &query.matcher {
        let missing: Vec<&str> = text
            .exact
            .iter()
            .zip(&state.exact_found)
            .filter(|(_, found)| !**found)
            .map(|((token, _), _)| token.as_str())
            .collect();
        if !missing.is_empty() {
            notes.push(format!("no exact match: {}", missing.join(" ")));
        }
    }
    let (matched, ranked) = match &query.matcher {
        Matcher::Text(text) => rank_text(text, state, walk),
        _ => (
            state.matched,
            Some(
                state
                    .scored
                    .iter()
                    .map(|row| Scored {
                        file: row.file,
                        line: row.line,
                        score: row.score,
                    })
                    .collect(),
            ),
        ),
    };
    let picks = match ranked {
        Some(rows) => pick(rows, walk, per_query),
        None => {
            if matched > 0 {
                notes.push("no confident match (no line holds half the query's words)".into());
            }
            Vec::new()
        }
    };
    let unit = if query.kind == Kind::File {
        "files"
    } else {
        "lines"
    };
    let mut counts = if matched == 0 {
        match query.kind {
            Kind::Symbol => "no exact match".to_string(),
            _ => "no match".to_string(),
        }
    } else {
        format!("{} shown of {} matching {unit}", picks.len(), matched)
    };
    if query.kind == Kind::Symbol && state.definitions > 0 {
        let _ = write!(counts, ", {} defining", state.definitions);
    }
    if state.saturated {
        counts.push_str(", candidate cap reached: narrow it");
    }
    notes.insert(0, counts);
    Outcome {
        summary: format!(
            "{} \"{}\": {}",
            query.kind.label(),
            echo(&query.raw),
            notes.join("; ")
        ),
        picks,
    }
}

fn clip_line(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let (kept, dropped) = clip_at_char_boundary(&text, MAX_EXCERPT_BYTES);
    if dropped == 0 {
        kept.to_string()
    } else {
        format!("{kept} ...")
    }
}

/// One file's block: its path (with `[n]` tags of file-name queries that
/// matched it), then each hit as `line:[n] text` with `line- text` excerpt
/// lines around it, `--` between separate windows. `context` 0 gives
/// pointers only.
fn render_file(
    request: &Request,
    display: &str,
    file_tags: &[usize],
    hits: &BTreeMap<usize, Vec<usize>>,
    context: usize,
) -> String {
    let mut block = display.to_string();
    if !file_tags.is_empty() {
        let tags: Vec<String> = file_tags.iter().map(|tag| tag.to_string()).collect();
        let _ = write!(block, " [{}]", tags.join(","));
    }
    block.push('\n');
    if hits.is_empty() {
        return block;
    }
    let bytes = read_searchable(&request.scope.base.join(display)).unwrap_or_default();
    let starts = line_starts(&bytes);
    let last = starts.len().saturating_sub(1);
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for line in hits.keys() {
        let low = line.saturating_sub(context);
        let high = (line + context).min(last);
        match windows.last_mut() {
            Some(window) if low <= window.1 + 1 => window.1 = window.1.max(high),
            _ => windows.push((low, high)),
        }
    }
    for (number, (low, high)) in windows.into_iter().enumerate() {
        if number > 0 {
            block.push_str("--\n");
        }
        for index in low..=high {
            let text = if index < starts.len() {
                clip_line(line_at(&bytes, &starts, index))
            } else {
                String::new()
            };
            match hits.get(&index) {
                Some(tags) => {
                    let tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
                    let _ = writeln!(block, "{}:[{}] {text}", index + 1, tags.join(","));
                }
                None => {
                    let _ = writeln!(
                        block,
                        "{}-{}{text}",
                        index + 1,
                        if text.is_empty() { "" } else { " " }
                    );
                }
            }
        }
    }
    block
}

fn render(request: &Request, walk: &Walk) -> String {
    let outcomes: Vec<Outcome> = request
        .queries
        .iter()
        .zip(&walk.states)
        .map(|(query, state)| resolve(query, state, walk, request.per_query))
        .collect();
    let mut out = format!(
        "code_search: {} queries, {} files searched\n",
        request.queries.len(),
        walk.files_searched
    );
    for (number, outcome) in outcomes.iter().enumerate() {
        let _ = writeln!(out, "[{}] {}", number + 1, outcome.summary);
    }
    // Files in rank order: every query's first hit, then every second hit, ...
    let mut order: Vec<u32> = Vec::new();
    let mut file_tags: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut line_tags: BTreeMap<u32, BTreeMap<usize, Vec<usize>>> = BTreeMap::new();
    let deepest = outcomes.iter().map(|o| o.picks.len()).max().unwrap_or(0);
    for rank in 0..deepest {
        for (number, outcome) in outcomes.iter().enumerate() {
            let Some((file, line)) = outcome.picks.get(rank) else {
                continue;
            };
            if !order.contains(file) {
                order.push(*file);
            }
            match line {
                None => file_tags.entry(*file).or_default().push(number + 1),
                Some(line) => line_tags
                    .entry(*file)
                    .or_default()
                    .entry(*line as usize)
                    .or_default()
                    .push(number + 1),
            }
        }
    }
    let empty = BTreeMap::new();
    let budget = request.max_bytes.saturating_sub(FOOTER_RESERVE);
    let mut shown = 0;
    for file in &order {
        let display = &walk.files[*file as usize];
        let tags = file_tags.get(file).map(Vec::as_slice).unwrap_or_default();
        let hits = line_tags.get(file).unwrap_or(&empty);
        let full = render_file(request, display, tags, hits, request.context);
        let block = if out.len() + full.len() <= budget || request.context == 0 {
            full
        } else {
            render_file(request, display, tags, hits, 0)
        };
        if out.len() + block.len() > budget {
            break;
        }
        out.push_str(&block);
        shown += 1;
    }
    if shown < order.len() {
        let _ = writeln!(
            out,
            "[size limit {} bytes: {} of {} files shown; raise max_bytes (at most \
             {HARD_MAX_BYTES}), lower per_query or narrow the queries]",
            request.max_bytes,
            shown,
            order.len()
        );
    }
    if walk.stop == Some(StopReason::TimedOut) {
        let _ = writeln!(
            out,
            "[stopped: search time limit reached after {} files; narrow path or glob]",
            walk.files_searched
        );
    }
    let mut skipped = Vec::new();
    for (count, label) in [
        (walk.skipped_binary, "binary"),
        (walk.skipped_large, "over 10 MiB"),
        (walk.unreadable, "unreadable"),
        (walk.skipped_credential, "credential config (never read)"),
    ] {
        if count > 0 {
            skipped.push(format!("{count} {label}"));
        }
    }
    if !skipped.is_empty() {
        let _ = writeln!(out, "[skipped: {}]", skipped.join(", "));
    }
    out.truncate(out.trim_end_matches('\n').len());
    // The limit is a promise: an oversized header or notes are clipped too.
    let (kept, dropped) = clip_at_char_boundary(&out, request.max_bytes);
    if dropped > 0 {
        let (kept, _) = clip_at_char_boundary(kept, request.max_bytes.saturating_sub(4));
        return format!("{kept}\n...");
    }
    out
}

pub struct CodeSearchTool;

impl CodeSearchTool {
    async fn run(
        &self,
        args: serde_json::Value,
        working_dir: &Path,
        max_output_bytes: usize,
        cancel: &CancellationToken,
    ) -> ToolResult {
        let request = match Request::parse(&args, working_dir, max_output_bytes) {
            Ok(request) => request,
            Err(refusal) => return refusal,
        };
        let outcome = run_blocking(cancel, move |budget| {
            let walk = walk(&request, budget);
            render(&request, &walk)
        })
        .await;
        match outcome {
            Ok(output) => ToolResult {
                success: true,
                output,
                error_msg: None,
            },
            Err(failed) => failed,
        }
    }
}

#[async_trait::async_trait]
impl HarnessTool for CodeSearchTool {
    fn name(&self) -> &str {
        "code_search"
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::ParallelSafe
    }

    fn description(&self) -> &str {
        "Run up to 8 searches in one call and get one ranked, size-limited list of file:line \
         hits with short excerpts, grouped by file. Prefer it to several grep/glob calls when \
         locating code. Query kinds: text (default; words, ranked by rarity, definitions first, \
         docs and prompt files down-ranked), symbol (an identifier or a::b path, whole-word, \
         definitions first, then uses such as callers), regex (Rust regex per line), file (a \
         file-name fragment or glob). Each query gets a summary line; `no exact match` names \
         identifiers that occur nowhere. Hit lines read `line:[query numbers] text`, excerpt \
         lines `line- text`. Honors .gitignore and skips binary files."
    }

    fn parameters_json(&self) -> &str {
        r#"{
  "type": "object",
  "required": ["queries"],
  "properties": {
    "queries": {
      "type": "array",
      "minItems": 1,
      "maxItems": 8,
      "description": "The searches to run together.",
      "items": {
        "type": "object",
        "required": ["query"],
        "properties": {
          "query": {
            "type": "string",
            "description": "Words, an identifier, a regular expression or a file-name fragment, per kind."
          },
          "kind": {
            "type": "string",
            "enum": ["text", "symbol", "regex", "file"],
            "description": "text (default), symbol, regex or file."
          }
        }
      }
    },
    "path": {
      "type": "string",
      "description": "File or directory to search, relative to the working directory. Defaults to the working directory."
    },
    "glob": {
      "type": "string",
      "description": "Only search files matching this glob: '*.rs' matches names at any depth, 'src/**/*.ts' matches paths from the search root."
    },
    "per_query": {
      "type": "integer",
      "minimum": 1,
      "description": "Hits shown per query, at most two per file. Default 5, at most 20."
    },
    "context": {
      "type": "integer",
      "minimum": 0,
      "description": "Excerpt lines before and after each hit. Default 1, at most 4; 0 gives pointers only."
    },
    "max_bytes": {
      "type": "integer",
      "minimum": 2000,
      "description": "Byte limit of the whole answer. Default 6000, at most 16000."
    }
  }
}"#
    }

    async fn execute(&self, args: serde_json::Value, working_dir: &Path) -> ToolResult {
        self.run(args, working_dir, HARD_MAX_BYTES, &CancellationToken::new())
            .await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> ToolResult {
        self.run(
            args,
            &context.working_dir,
            context.policy.max_output_bytes,
            &context.cancel,
        )
        .await
    }
}

#[cfg(test)]
#[path = "code_search_tests.rs"]
mod tests;
