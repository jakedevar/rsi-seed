//! #7627: a diff names its file only in the header, so the header anchors every line of that section.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::credential_file_guard::{REGISTRY_CREDENTIAL_MARKER, piece_names_credential_file};
use crate::credential_file_lines::{
    CREDENTIAL_FILE_LINE_MARKER, KEY_REDACTED_FILES, TERMINAL_ESCAPE_RE,
};

const DIFF_HEADERS: [&str; 3] = ["diff --git ", "diff --cc ", "diff --combined "];

const DIFF_METADATA: [&str; 15] = [
    "index ",
    "--- ",
    "+++ ",
    "old mode ",
    "new mode ",
    "new file mode ",
    "deleted file mode ",
    "mode ",
    "similarity index ",
    "dissimilarity index ",
    "rename from ",
    "rename to ",
    "copy from ",
    "copy to ",
    "Binary files ",
];

const MARKER_COLUMNS: [char; 8] = [' ', '\t', '|', '+', '-', '<', '>', ':'];

const GRAPH_COLUMNS: [char; 11] = [' ', '\t', '|', '*', '\\', '/', '_', '.', ':', '<', '>'];

static HUNK_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@+(?: -\d+(?:,\d+)?)+ \+\d+(?:,\d+)? @@+").expect("hunk header regex compiles")
});

// #8606: `--abbrev=4` prints ids this short, so the hunk count alone tells a record from patch content.
static COMMIT_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:commit [0-9a-f]{4,64}(?:[ \t(]|$)|From [0-9a-f]{40,64} )")
        .expect("commit line regex compiles")
});

static GRAPH_COMMIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{4,64}(?: |$)").expect("graph commit regex compiles"));

// #7627: `--oneline` has no graph node, so a record there needs a subject to end a section.
static ONELINE_COMMIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{4,64} \S").expect("oneline commit regex compiles"));

// #7627: the Harness tools append this to a cut capture; it is digits only and is no patch line.
static TRUNCATION_NOTICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[truncated: limit \d+ bytes; (?:\d+ bytes total|at least \d+ bytes captured)\]$")
        .expect("truncation notice regex compiles")
});

const AUTH_KEYS: &str = "(?:_authtoken|_auth|_password|npmauthtoken|npmauthident|npmpassword)";

static AUTH_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i){AUTH_KEYS}")).expect("auth key regex compiles"));

// #8606: porcelain keeps a value's unchanged first words beside its key, up to a space.
static OPEN_AUTH_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let empty = r#"["']?[ \t]*[=:]?[ \t]*(?:"[^"]*|'[^']*)?(?:\[-|\{\+)?[ \t]*"#;
    let unfinished = r#"["']?[ \t=:].*[ \t]"#;
    Regex::new(&format!("(?i){AUTH_KEYS}(?:{empty}|{unfinished})$"))
        .expect("open auth value regex compiles")
});

// #7627: the only npm and Yarn diff lines shown; a word diff prints a value with no key beside it.
static SECRET_FREE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let marker = regex::escape(REGISTRY_CREDENTIAL_MARKER);
    let auth_key = format!(r#"["']?(?://[^\s"']*:)?{AUTH_KEYS}["']?(?:[ \t]*[=:])?[ \t]*["']?"#);
    let hidden_value = format!(r"(?:{marker}|\$\{{[a-z0-9_]+(?::?-)?\}}|\$[a-z_][a-z0-9_]*)?");
    // #8606: each setting takes only its own kind of value, so a secret word cannot pose as one.
    let setting = [
        (
            "registry|npmregistryserver|npmpublishregistry",
            r"(?:https?:)?//[a-z0-9._~:/+-]*",
        ),
        ("npmpublishaccess", "public|restricted"),
        ("npmalwaysauth|always-auth", "true|false"),
        ("nodelinker", "node-modules|pnpm|pnp"),
        ("yarnpath", r"[a-z0-9._~/+-]*\.[cm]?js"),
    ]
    .map(|(name, value)| {
        format!(
            r#"["']?(?:@[a-z0-9._~-]+:)?(?:{name})["']?(?:(?:[ \t]*[=:]|[ \t])[ \t]*["']?(?:{value})?["']?)?"#
        )
    })
    .join("|");
    let section_key = r#"npmscopes:|npmregistries:|["']?(?:https?:)?//[a-z0-9._~:/-]*["']?:"#;
    Regex::new(&format!(
        r#"(?i)^(?:[#;][ \t]*)?(?:{auth_key}{hidden_value}["']?|{setting}|{section_key})$"#
    ))
    .expect("secret-free line regex compiles")
});

// Format: SGR foreground 32, git's default colour for added text.
const GIT_ADDED_FOREGROUND: u16 = 32;

/// #7627: ordered so that a header naming both kinds takes the stricter one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DiffAnchor {
    WholeLine,
    RegistryKeys,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DiffSection {
    anchor: DiffAnchor,
    in_hunk: bool,
    prefix_chars: usize,
    hunk: HunkLines,
    porcelain: bool,
    detached_value: bool,
}

/// #8606: only a plain or coloured word diff can spell a header or commit as hunk content, so the new side alone is counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HunkLines {
    new: usize,
    removable: usize,
    unified_old: usize,
    unified_new: usize,
    not_unified: bool,
}

impl HunkLines {
    // Format: `@@ -a,b +c,d @@`; a combined diff has one `-` range per parent.
    fn open(&mut self, header: &str) {
        if self.complete() {
            (self.new, self.removable) = (0, 0);
            (self.unified_old, self.unified_new) = (0, 0);
        }
        self.not_unified |= header.starts_with("@@@");
        for range in header.split_whitespace() {
            let lines = range
                .split_once(',')
                .map_or(1, |(_, count)| count.parse().unwrap_or(usize::MAX));
            if range.starts_with('-') {
                self.removable = self.removable.saturating_add(lines);
                self.unified_old = self.unified_old.saturating_add(lines);
            } else if range.starts_with('+') {
                self.new = self.new.saturating_add(lines);
                self.unified_new = self.unified_new.saturating_add(lines);
            }
        }
    }

    // #8606: an empty row, or one ending in removed text, may end no new line; the old side bounds how many do not.
    fn consume(&mut self, row: &str, ends_removed: bool) {
        if row.starts_with("\\ ") {
            return;
        }
        self.consume_unified(row, ends_removed);
        if (ends_removed || row.is_empty() || row.ends_with("-]")) && self.removable > 0 {
            self.removable -= 1;
        } else {
            self.new = self.new.saturating_sub(1);
        }
    }

    // #8612: `diff.suppressBlankEmpty` prints a blank context row empty, and it spends both ranges.
    fn consume_unified(&mut self, row: &str, ends_removed: bool) {
        if self.not_unified || (self.unified_old, self.unified_new) == (0, 0) {
            return;
        }
        let spent = match row.chars().next() {
            Some('-') => Some((1, 0)),
            Some('+') => Some((0, 1)),
            None | Some(' ') if !(ends_removed || ends_in_word_span(row)) => Some((1, 1)),
            _ => None,
        };
        let left = spent.and_then(|(old, new)| {
            Some((
                self.unified_old.checked_sub(old)?,
                self.unified_new.checked_sub(new)?,
            ))
        });
        match left {
            Some(left) => (self.unified_old, self.unified_new) = left,
            None => self.not_unified = true,
        }
    }

    fn complete(self) -> bool {
        self.new == 0 || (!self.not_unified && (self.unified_old, self.unified_new) == (0, 0))
    }
}

// #8612: git closes a plain word-diff span on the row that opens it, so a lone closer is file text.
fn ends_in_word_span(row: &str) -> bool {
    [("[-", "-]"), ("{+", "+}")]
        .into_iter()
        .any(|(open, close)| {
            row.strip_suffix(close)
                .is_some_and(|body| body.contains(open))
        })
}

// #8606: a coloured word diff marks removed text by its colour alone.
fn ends_in_removed_colour(raw: &str) -> bool {
    let (mut colour, mut last, mut at) = (None, None, 0);
    for escape in TERMINAL_ESCAPE_RE.find_iter(raw) {
        if escape.start() > at {
            last = colour;
        }
        at = escape.end();
        colour = foreground_after(escape.as_str(), colour);
    }
    if at < raw.len() {
        last = colour;
    }
    last.is_some_and(|code| code != GIT_ADDED_FOREGROUND)
}

// Format: `ESC[<n>;<n>m`, with ESC raw or spelled `\u001b`.
fn foreground_after(escape: &str, current: Option<u16>) -> Option<u16> {
    let Some(parameters) = escape
        .split_once('[')
        .and_then(|(_, rest)| rest.strip_suffix('m'))
    else {
        return current;
    };
    let mut colour = current;
    for parameter in parameters.split(';') {
        match parameter.parse::<u16>().unwrap_or(0) {
            0 | 39 => colour = None,
            code @ (30..=37 | 90..=97) => colour = Some(code),
            38 => return Some(38),
            48 => break,
            _ => {}
        }
    }
    colour
}

pub(crate) enum DiffLine {
    Keep,
    Replace(String),
    End,
}

/// #7627: JSON-encoded text spells a line start `\n` and a quote `\"`.
#[derive(Clone, Copy)]
pub(crate) enum LineEncoding {
    Raw,
    Json,
}

/// #7627: `Some` for any diff header; the inner value is `None` when its file anchors nothing.
pub(crate) fn diff_header_section(line: &str) -> Option<Option<DiffSection>> {
    let (prefix_chars, paths) = header_paths(line)?;
    let anchor = paths.split_whitespace().filter_map(path_anchor).min();
    Some(anchor.map(|anchor| DiffSection {
        anchor,
        in_hunk: false,
        prefix_chars,
        hunk: HunkLines::default(),
        porcelain: false,
        detached_value: false,
    }))
}

fn header_paths(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(is_header_prefix);
    let paths = DIFF_HEADERS
        .iter()
        .find_map(|header| rest.strip_prefix(header))?;
    Some((line[..line.len() - rest.len()].chars().count(), paths))
}

fn is_header_prefix(character: char) -> bool {
    !(character.is_alphanumeric() || matches!(character, '"' | '\'' | '`'))
        && (character == '\t' || !character.is_control())
}

fn path_anchor(word: &str) -> Option<DiffAnchor> {
    let word = word.trim_matches('"').to_lowercase().replace('\\', "/");
    let path = word.rsplit([':', '=']).next()?;
    if !piece_names_credential_file(path, false) {
        return None;
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    Some(if KEY_REDACTED_FILES.contains(&base) {
        DiffAnchor::RegistryKeys
    } else {
        DiffAnchor::WholeLine
    })
}

impl DiffSection {
    /// #7627: `line` has no terminal escapes and no line end; `raw` is the same line with them.
    pub(crate) fn line(
        &mut self,
        raw: &str,
        line: &str,
        registry: fn(&str) -> Cow<'_, str>,
        encoding: LineEncoding,
    ) -> DiffLine {
        if TRUNCATION_NOTICE_RE.is_match(line) {
            return DiffLine::Keep;
        }
        if self.ends_at(line) {
            return DiffLine::End;
        }
        if !self.in_hunk {
            let metadata = line.trim_start_matches(GRAPH_COLUMNS);
            if metadata.is_empty() || DIFF_METADATA.iter().any(|word| metadata.starts_with(word)) {
                return DiffLine::Keep;
            }
        }
        let content = line.trim_start_matches(MARKER_COLUMNS);
        let marked = line
            .char_indices()
            .nth(self.prefix_chars)
            .map_or("", |(at, _)| &line[at..]);
        if let Some(header) = HUNK_HEADER_RE.find(content)
            && (!self.in_hunk || marked.starts_with("@@"))
        {
            self.in_hunk = true;
            self.hunk.open(header.as_str());
            self.detached_value = false;
            return self.hunk_header(line, line.len() - content.len() + header.end(), registry);
        }
        let detached = self.detached_value;
        if self.in_hunk {
            self.hunk.consume(marked, ends_in_removed_colour(raw));
            // #7627: porcelain ends a file line with `~`.
            let line_end = marked.trim_end() == "~";
            self.porcelain |= line_end;
            self.detached_value =
                !line_end && (detached || opens_auth_value(content, self.porcelain, encoding));
        }
        let separator_only = content
            .chars()
            .all(|c| matches!(c, '~' | '/' | '\\' | '*' | '_' | '.'));
        if separator_only
            || content
                .trim_start_matches('\\')
                .starts_with(" No newline at end of file")
            || (self.anchor == DiffAnchor::RegistryKeys
                && !detached
                && is_secret_free(line, registry, encoding))
        {
            return DiffLine::Keep;
        }
        let lead: usize = line
            .chars()
            .take(self.prefix_chars + 2)
            .take_while(|c| MARKER_COLUMNS.contains(c))
            .map(char::len_utf8)
            .sum();
        if line[lead..].trim() == CREDENTIAL_FILE_LINE_MARKER {
            return DiffLine::Keep;
        }
        DiffLine::Replace(format!("{}{CREDENTIAL_FILE_LINE_MARKER}", &line[..lead]))
    }

    // #7627: the text after `@@` is a line of the file, and no registry pattern reads past the numbers.
    fn hunk_header(
        &self,
        line: &str,
        head_len: usize,
        registry: fn(&str) -> Cow<'_, str>,
    ) -> DiffLine {
        let context = line[head_len..].trim();
        if context.is_empty()
            || context == CREDENTIAL_FILE_LINE_MARKER
            || (self.anchor == DiffAnchor::RegistryKeys
                && matches!(registry(context), Cow::Borrowed(_))
                && is_secret_free(context, registry, LineEncoding::Raw))
        {
            return DiffLine::Keep;
        }
        DiffLine::Replace(format!(
            "{} {CREDENTIAL_FILE_LINE_MARKER}",
            &line[..head_len]
        ))
    }

    // #7627: this section's content starts at its marker column or later, never before it.
    fn ends_at(&self, line: &str) -> bool {
        boundary_column(line).is_some_and(|column| {
            column < self.prefix_chars || (column == self.prefix_chars && self.hunk.complete())
        })
    }
}

/// #7627: where a file header or commit record starts; a graph record starts at its `*`.
fn boundary_column(line: &str) -> Option<usize> {
    if let Some((column, _)) = header_paths(line) {
        return Some(column);
    }
    let rest = line.trim_start_matches(GRAPH_COLUMNS);
    let lead = &line[..line.len() - rest.len()];
    let node = lead.chars().position(|c| c == '*');
    let short_record = if node.is_some() {
        &GRAPH_COMMIT_RE
    } else {
        &ONELINE_COMMIT_RE
    };
    (COMMIT_LINE_RE.is_match(rest) || short_record.is_match(rest))
        .then(|| node.unwrap_or_else(|| lead.chars().count()))
}

// #8606: once porcelain is known, any chunk after an auth key in the same file line is its value.
fn opens_auth_value(content: &str, porcelain: bool, encoding: LineEncoding) -> bool {
    let content = match encoding {
        LineEncoding::Raw => Cow::Borrowed(content),
        LineEncoding::Json => Cow::Owned(content.replace("\\\"", "\"").replace("\\t", "\t")),
    };
    OPEN_AUTH_VALUE_RE.is_match(&content) || (porcelain && AUTH_KEY_RE.is_match(&content))
}

fn is_secret_free(line: &str, registry: fn(&str) -> Cow<'_, str>, encoding: LineEncoding) -> bool {
    let redacted = match encoding {
        LineEncoding::Raw => registry(line).into_owned(),
        LineEncoding::Json => {
            let encoded = format!("\\n{line}");
            let redacted = registry(&encoded);
            let Some(redacted) = redacted.strip_prefix("\\n") else {
                return false;
            };
            redacted.replace("\\\"", "\"")
        }
    };
    let setting = redacted.trim_start_matches(MARKER_COLUMNS);
    let setting = setting
        .strip_prefix("[-")
        .or_else(|| setting.strip_prefix("{+"))
        .unwrap_or(setting)
        .trim_end();
    setting.is_empty() || SECRET_FREE_LINE_RE.is_match(setting)
}

#[cfg(test)]
#[path = "credential_diff_lines_tests.rs"]
mod tests;
