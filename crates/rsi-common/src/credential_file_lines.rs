//! #7428: file-anchored redaction of credential file content in tool output,
//! and (#7585) matching through terminal colour escapes.
//!
//! A recursive search (`grep -r`, `rg --hidden`, `rg -uu`, `ag --hidden`,
//! `git grep`, the Claude `Grep` tool) reaches a credential file without
//! naming it, so the #7300 name guard cannot refuse it. Only npm and Yarn keys
//! are specific enough to redact anywhere
//! ([`crate::credential_file_guard::redact_registry_credentials`]); the keys
//! of `.netrc` (`password`), `.pypirc` (`password`), `.git-credentials` (URL
//! userinfo) and docker `config.json` (`auth`) are too generic. A search tool
//! names the file each line came from, though, and that name anchors the
//! redaction: every line of a [`crate::credential_file_guard::CREDENTIAL_FILES`]
//! file is replaced whole by [`CREDENTIAL_FILE_LINE_MARKER`], whatever it
//! holds. The npm and Yarn files are the exception ([`KEY_REDACTED_FILES`]):
//! their secrets have specific keys, which the registry patterns replace
//! wherever they appear, and their other lines are kept. The anchors are the
//! output shapes of the search tools:
//!
//! - a path prefix: `PATH:LINE`, `PATH:N:LINE`, `PATH:N:COL:LINE` (grep, rg,
//!   ag, `git grep`, the `Grep` tool), `REV:PATH:LINE` (`git grep REV`), a
//!   context line `PATH-N-LINE` or `PATH-LINE` (`-A`/`-B`/`-C` with or without
//!   line numbers), a function line `PATH=LINE` or `PATH=N=LINE` (`git grep
//!   -p`/`-W`, #7611), a padded number after any of them (`grep -T`), and a
//!   NUL after the path (`grep -Z`, `rg -0`; `\u0000` in JSON-encoded text);
//! - a heading: a line that is a credential file path alone, followed by
//!   `N:LINE`, `N-LINE` or `N=LINE` lines and `--` separators (rg on a
//!   terminal, `rg --heading -n`, ag's groups, `git grep --heading -n`). The
//!   lines under it are redacted until a line of another shape ends the group.
//!
//! The path must start the line and hold no blank. A line with terminal escapes
//! (colour, hyperlinks) is matched with them removed, and a redacted one is
//! returned without them (#7585), so `grep --color=always`, `rg` on a terminal
//! and `rg -i token` (a highlight inside the key) are redacted like plain
//! output. The same passes run over JSON-encoded text, where a line ends at an
//! escaped line end or a closing quote (the store writer's JSON bodies, #7437).
//!
//! Limits, kept explicit: output that does not name the file (`grep -rh`, `rg
//! -I`, `rg --json`, `find -exec cat {} +`) has no anchor, so the shell guard
//! refuses those forms instead ([`crate::credential_search_guard`]). A path
//! with a blank in it is not anchored. A context line printed without a line
//! number (`grep -r -A1`, shape `PATH-LINE`) cannot be told from a longer name
//! (`.netrc-old`), and a `.git-credentials` or `.pgpass` line is one word like
//! a name is, so `PATH-` is always an anchor (#7611): a listing shows such a
//! name as `.netrc-[REDACTED:credential-file]`. A path the search prints
//! relative to the credential directory itself (`./config.json` from inside
//! `~/.docker`) carries no credential name and is not anchored (#7457).
//! #7627: a diff header anchors its section too (`credential_diff_lines`), up to a header or commit past its hunk.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::credential_diff_lines::{DiffLine, DiffSection, LineEncoding, diff_header_section};

/// Replaces a line of a credential file in tool output.
pub const CREDENTIAL_FILE_LINE_MARKER: &str = "[REDACTED:credential-file]";

/// What one output stream carries from one call to the next (#7428): whether
/// the last line was a credential file heading or a line under one, and
/// whether the stream's last, unterminated line was redacted whole (so the
/// rest of that line, when it arrives, is dropped too).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CredentialLineState {
    in_block: bool,
    rest_of_line_redacted: bool,
    diff: Option<DiffSection>,
}

impl CredentialLineState {
    /// Whether the next line may be a line under a credential file heading:
    /// such a line holds no name of its own, so a caller with a cheap
    /// pre-check must still hand it over.
    /// #7627: the same holds inside a credential file's diff section.
    #[must_use]
    pub fn in_credential_block(&self) -> bool {
        self.in_block || self.diff.is_some()
    }

    /// Whether the last line handed over was unterminated and redacted whole:
    /// a streaming caller drops the rest of that line up to its newline.
    #[must_use]
    pub fn rest_of_line_redacted(&self) -> bool {
        self.rest_of_line_redacted
    }

    /// The stream ended or its unterminated line was finished by the caller.
    pub fn clear_rest_of_line(&mut self) {
        self.rest_of_line_redacted = false;
    }
}

/// A terminal escape: a CSI sequence (SGR colour `ESC[1;31m`, `ESC[K`), an
/// OSC sequence ended by BEL or ST (an OSC 8 hyperlink), or a character-set
/// selection (`ESC(B`, which `tput sgr0` prints), raw or JSON-encoded
/// (`\u001b[31m`).
pub(crate) static TERMINAL_ESCAPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:\x1b|\\u001[bB])",
        r"(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[()][0-9A-Za-z])",
    ))
    .expect("terminal escape regex compiles")
});

/// Whether `text` may hold a terminal escape ([`TERMINAL_ESCAPE_RE`]).
#[must_use]
pub(crate) fn may_hold_terminal_escape(text: &str) -> bool {
    text.contains('\x1b') || text.contains("\\u001")
}

/// `text` without its terminal escapes; borrowed when it has none.
#[must_use]
pub fn strip_terminal_escapes(text: &str) -> Cow<'_, str> {
    if may_hold_terminal_escape(text) {
        TERMINAL_ESCAPE_RE.replace_all(text, "")
    } else {
        Cow::Borrowed(text)
    }
}

/// The replacement for one line.
enum LineRedaction {
    /// A credential file line, replaced after its anchor.
    CredentialFile(String),
    /// A coloured line whose registry value the registry patterns replaced.
    Registry(String),
}

impl LineRedaction {
    fn text(&self) -> &str {
        match self {
            Self::CredentialFile(text) | Self::Registry(text) => text,
        }
    }
}

/// `text` (raw tool output, possibly an unterminated part of a stream) with
/// every credential file line replaced ([`CREDENTIAL_FILE_LINE_MARKER`]), and
/// every coloured line whose registry value `registry` replaces returned
/// without its escapes. `state` carries the heading group across calls.
pub(crate) fn redact_credential_file_lines<'t>(
    text: &'t str,
    state: &mut CredentialLineState,
    registry: fn(&str) -> Cow<'_, str>,
) -> Cow<'t, str> {
    state.rest_of_line_redacted = false;
    let mut out: Option<String> = None;
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let terminated = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let (body, cr) = match body.strip_suffix('\r') {
            Some(body) => (body, "\r"),
            None => (body, ""),
        };
        let replacement = redact_line(body, state, registry, LineEncoding::Raw);
        if !terminated {
            state.rest_of_line_redacted =
                matches!(replacement, Some(LineRedaction::CredentialFile(_)));
        }
        match replacement {
            Some(replacement) => {
                let out = out.get_or_insert_with(|| text[..start].to_string());
                out.push_str(replacement.text());
                out.push_str(cr);
                if terminated {
                    out.push('\n');
                }
            }
            None => {
                if let Some(out) = out.as_mut() {
                    out.push_str(line);
                }
            }
        }
        start += line.len();
    }
    out.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// [`redact_credential_file_lines`] for JSON-encoded text (#7437): a line ends
/// at an escaped line end (`\n`, `\r\n`, `\r`) or at an unescaped quote, so a
/// tool result stored as JSON text is redacted like the raw output. Only text
/// that starts as a JSON value (`{`, `[` or `"`) is read so; in raw output a
/// quote is just a character.
pub(crate) fn redact_json_encoded_credential_lines<'t>(
    text: &'t str,
    registry: fn(&str) -> Cow<'_, str>,
) -> Cow<'t, str> {
    if !text.trim_start().starts_with(['{', '[', '"']) {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut state = CredentialLineState::default();
    let mut out: Option<String> = None;
    let mut segment_start = 0;
    let mut index = 0;
    while index <= bytes.len() {
        let boundary = match bytes.get(index) {
            None => Some(0),
            Some(b'"' | b'\n' | b'\r') => Some(1),
            Some(b'\\') => match bytes.get(index + 1) {
                Some(b'n') => Some(2),
                Some(b'r') if bytes.get(index + 2..index + 4) == Some(b"\\n") => Some(4),
                Some(b'r') => Some(2),
                _ => {
                    // An escape pair (`\"`, `\\`, `\t`) is part of the line.
                    index = (index + 2).min(bytes.len());
                    continue;
                }
            },
            Some(_) => None,
        };
        let Some(boundary_len) = boundary else {
            index += 1;
            continue;
        };
        let segment = &text[segment_start..index];
        match redact_line(segment, &mut state, registry, LineEncoding::Json) {
            Some(replacement) => {
                let out = out.get_or_insert_with(|| text[..segment_start].to_string());
                out.push_str(replacement.text());
            }
            None => {
                if let Some(out) = out.as_mut() {
                    out.push_str(segment);
                }
            }
        }
        // #7627: a diff never runs past the JSON string that holds it.
        if bytes.get(index) == Some(&b'"') {
            state.diff = None;
        }
        let end = (index + boundary_len).min(bytes.len());
        if let Some(out) = out.as_mut() {
            out.push_str(&text[index..end]);
        }
        segment_start = end;
        index = end.max(index + 1);
    }
    out.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// The replacement for one line `body` (no line end), or `None` to keep it.
fn redact_line(
    body: &str,
    state: &mut CredentialLineState,
    registry: fn(&str) -> Cow<'_, str>,
    encoding: LineEncoding,
) -> Option<LineRedaction> {
    let visible = strip_terminal_escapes(body);
    if let Some(section) = state.diff.as_mut() {
        match section.line(body, &visible, registry, encoding) {
            DiffLine::Keep => return coloured_registry_line(visible, registry),
            DiffLine::Replace(text) => return Some(LineRedaction::CredentialFile(text)),
            DiffLine::End => state.diff = None,
        }
    }
    if let Some(section) = diff_header_section(&visible) {
        state.in_block = false;
        state.diff = section;
        return None;
    }
    if state.in_block {
        if let Some(lead) = numbered_lead(&visible) {
            return credential_rest(&visible, lead);
        }
        if visible.trim() == "--" {
            return None;
        }
        state.in_block = false;
    }
    if is_credential_heading(&visible) {
        state.in_block = true;
        return None;
    }
    if let Some(lead) = file_anchored_lead(&visible) {
        return credential_rest(&visible, lead);
    }
    coloured_registry_line(visible, registry)
}

fn coloured_registry_line(
    visible: Cow<'_, str>,
    registry: fn(&str) -> Cow<'_, str>,
) -> Option<LineRedaction> {
    match visible {
        Cow::Owned(visible) => match registry(&visible) {
            Cow::Owned(redacted) => Some(LineRedaction::Registry(redacted)),
            Cow::Borrowed(_) => None,
        },
        Cow::Borrowed(_) => None,
    }
}

/// `visible` up to `lead` and the marker, or `None` when nothing follows the
/// lead or it is already the marker.
fn credential_rest(visible: &str, lead: usize) -> Option<LineRedaction> {
    let rest = visible[lead..].trim();
    if rest.is_empty() || rest == CREDENTIAL_FILE_LINE_MARKER {
        return None;
    }
    Some(LineRedaction::CredentialFile(format!(
        "{}{CREDENTIAL_FILE_LINE_MARKER}",
        &visible[..lead]
    )))
}

/// The length of a line-number lead (`12:`, `12-`, `12=`, `12:5:`), if `line`
/// starts with one. `=` is `git grep -p`/`-W`'s function-context separator
/// (#7611); a NUL follows the number under `git grep -z`.
fn numbered_lead(line: &str) -> Option<usize> {
    fn number(bytes: &[u8]) -> Option<usize> {
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        (digits > 0 && matches!(bytes.get(digits), Some(b':' | b'-' | b'=' | b'\0')))
            .then_some(digits + 1)
    }
    let bytes = line.as_bytes();
    let first = number(bytes)?;
    Some(first + number(&bytes[first..]).unwrap_or(0))
}

/// [`numbered_lead`] after optional padding: `grep -T` aligns the number
/// (`PATH-     2-<TAB>LINE`, #7611). 0 when no number follows.
fn padded_numbered_lead(line: &str) -> usize {
    let padding = line.len() - line.trim_start_matches([' ', '\t']).len();
    numbered_lead(&line[padding..]).map_or(0, |lead| padding + lead)
}

/// Whether `line` is a credential file path alone (a search tool's heading),
/// optionally after a `REV:` prefix (`git grep --heading REV`).
fn is_credential_heading(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.contains(char::is_whitespace) {
        return false;
    }
    let path = line.rsplit(':').next().unwrap_or(line);
    names_credential_path(path)
}

/// The JSON image of the NUL that `grep -Z` and `rg -0` print after the path.
const JSON_NUL: &str = "\\u0000";

/// The length of the anchor of a path-prefixed line whose path names a
/// credential file: `PATH:`, `PATH:N:`, `REV:PATH:N:` and `PATH\0` (a match
/// line), `PATH-N-` and `PATH-` (a context line, with or without `-n`),
/// `PATH=` and `PATH=N=` (a `git grep -p`/`-W` function line), each with an
/// optional padded number after it (`grep -T`). The path starts the line (or
/// follows a `REV:` prefix) and holds no blank.
///
/// One pass over the path region: a separator costs a look at the bytes just
/// before it ([`segment_names_credential_path`]), never a rescan of the line,
/// so a long line of `2026-11-22,2026-11-23,...` stays linear (#7613).
fn file_anchored_lead(line: &str) -> Option<usize> {
    let mut segment_start = 0;
    // A control character or quote in the current segment: not a path.
    let mut tainted = false;
    for (index, character) in line.char_indices() {
        let separator_len = match character {
            ':' | '\0' | '=' | '-' => 1,
            '\\' if line[index..].starts_with(JSON_NUL) => JSON_NUL.len(),
            _ if character.is_whitespace() => break,
            _ => {
                tainted |= character.is_control() || matches!(character, '"' | '\'' | '`');
                continue;
            }
        };
        if !tainted && segment_names_credential_path(&line[segment_start..index]) {
            let lead = index + separator_len;
            return Some(lead + padded_numbered_lead(&line[lead..]));
        }
        // `-` and `=` are also path characters (`my-app/.netrc`), so only a
        // `:` or NUL starts a new path.
        if !matches!(character, '-' | '=') {
            segment_start = index + separator_len;
            tainted = false;
        }
    }
    None
}

/// The npm and Yarn config files. Every secret they hold sits under a key
/// specific enough to redact anywhere (`_authToken`, `_auth`, `_password`,
/// `npmAuthToken`, `npmAuthIdent`, `npmPassword`), which the registry patterns
/// do; their other lines (`registry=`, `always-auth`) are kept, so a search
/// still shows which registry a project uses.
/// #7627: inside a diff section only lines known to hold no secret are shown.
pub(crate) const KEY_REDACTED_FILES: &[&str] = &[".npmrc", ".yarnrc", ".yarnrc.yml"];

/// More bytes than any [`crate::credential_file_guard::CREDENTIAL_FILES`]
/// entry and the separator before it, however its characters are encoded.
const PATH_TAIL_BYTES: usize = 128;

/// The last byte (lower case) of every credential file name the pass anchors
/// on, and the path separators a trailing one may hide behind.
static CREDENTIAL_NAME_LAST_BYTES: LazyLock<[bool; 256]> = LazyLock::new(|| {
    let mut last = [false; 256];
    for file in crate::credential_file_guard::CREDENTIAL_FILES {
        if let Some(byte) = file.as_bytes().last() {
            last[usize::from(byte.to_ascii_lowercase())] = true;
        }
    }
    last[usize::from(b'/')] = true;
    last[usize::from(b'\\')] = true;
    last
});

/// [`names_credential_path`] for the text before a separator, at a cost that
/// does not grow with the segment (#7613): its last byte must end a credential
/// file name, and then only its last [`PATH_TAIL_BYTES`] are read, which hold
/// the whole name and the separator before it. The caller has checked the
/// rest of the segment for control characters and quotes.
fn segment_names_credential_path(segment: &str) -> bool {
    // Trimmed here, so a cut tail always ends in the name and is longer than
    // any entry: it can match only as a path suffix, as the whole segment does.
    let segment = segment.trim_end_matches(['/', '\\']);
    let Some(last) = segment.as_bytes().last() else {
        return false;
    };
    if last.is_ascii() && !CREDENTIAL_NAME_LAST_BYTES[usize::from(last.to_ascii_lowercase())] {
        return false;
    }
    let mut start = segment.len().saturating_sub(PATH_TAIL_BYTES);
    while !segment.is_char_boundary(start) {
        start += 1;
    }
    names_credential_path(&segment[start..])
}

/// Whether one path, as a search tool prints it, names a credential file whose
/// lines are replaced whole: no control character or quote, and its last
/// components a [`crate::credential_file_guard::CREDENTIAL_FILES`] entry
/// (`./pkg/.netrc`, `C:\u\.docker\config.json`) other than the npm and Yarn
/// files ([`KEY_REDACTED_FILES`]).
fn names_credential_path(path: &str) -> bool {
    if path.is_empty()
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\'' | '`'))
    {
        return false;
    }
    let path = path.to_lowercase().replace('\\', "/");
    let base = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(&path);
    !KEY_REDACTED_FILES.contains(&base)
        && crate::credential_file_guard::piece_names_credential_file(&path, false)
}

#[cfg(test)]
#[path = "credential_file_lines_tests.rs"]
mod tests;
