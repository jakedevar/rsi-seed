//! Search (#6585 S8): neovim's `searchit` / `do_search` (`search.c`) over
//! the engine's buffers. `/` `?` `n` `N` `*` `#` `g*` `g#` `gn` `gN`, counts
//! and offsets (`/e`, `/s-1`, `/+2`, `;`), as normal-mode motions, operator
//! targets and in visual mode.
//!
//! The last search pattern, the substitute state and the histories are
//! global, as neovim's are, so `n` in a form repeats a search made in the file
//! viewer. They are per thread: the TUI runs on one, and each test on its own.

use super::kernel::combine_counts;
use super::motions::move_cursor_to;
use super::pattern::{Pattern, escape_magic};
use super::range::{MotionKind, Pos, Target, apply_op_reg, cancel_operator, char_len, range_for};
use super::state::{VimAction, VimState, VisualMode};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;
use std::cell::RefCell;

/// The history length kept for `/` and `:` (neovim's 'history' is larger;
/// the editors here are short-lived).
const HISTORY: usize = 200;

/// A search offset (`:h search-offset`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Offset {
    /// `[num]`: lines down (a linewise motion).
    pub line: bool,
    /// `e[num]`: relative to the match end; else to its start.
    pub end: bool,
    pub off: i64,
}

/// The global search and substitute state (`spats`, `old_sub`, histories).
#[derive(Debug, Clone, Default)]
pub(super) struct SearchGlobals {
    /// Last used pattern, by a search or a `:s` (neovim's `RE_LAST`).
    pub last: Option<String>,
    /// Last search pattern (`RE_SEARCH`) and last substitute one (`RE_SUBST`).
    pub search: Option<String>,
    pub subst: Option<String>,
    pub forward: bool,
    pub offset: Offset,
    /// Last substitute string (`~`) and flags (`:&&`).
    pub replacement: Option<String>,
    pub sub_flags: String,
    /// `:nohlsearch` turned the highlight off until the next search.
    pub no_hl: bool,
    pub search_history: Vec<String>,
    pub cmd_history: Vec<String>,
}

thread_local! {
    static GLOBALS: RefCell<SearchGlobals> = RefCell::new(SearchGlobals {
        forward: true,
        ..SearchGlobals::default()
    });
}

pub(super) fn with_globals<R>(f: impl FnOnce(&mut SearchGlobals) -> R) -> R {
    GLOBALS.with(|g| f(&mut g.borrow_mut()))
}

/// Forget every pattern, substitute and history entry (tests start clean).
pub fn reset_search_state() {
    with_globals(|g| {
        *g = SearchGlobals {
            forward: true,
            ..SearchGlobals::default()
        }
    });
}

/// The pattern `hlsearch` highlights: the last used one, unless
/// `:nohlsearch` turned it off.
#[must_use]
pub fn hlsearch_pattern() -> Option<String> {
    with_globals(|g| if g.no_hl { None } else { g.last.clone() })
}

/// Add `entry` to a history, moving a repeated entry to the end.
pub(super) fn add_history(history: &mut Vec<String>, entry: &str) {
    if entry.is_empty() {
        return;
    }
    history.retain(|h| h != entry);
    history.push(entry.to_string());
    if history.len() > HISTORY {
        history.remove(0);
    }
}

/// The buffer as one text, with the byte offset of each line.
pub(super) struct Hay {
    pub text: String,
    starts: Vec<usize>,
}

impl Hay {
    pub(super) fn new(lines: &[String]) -> Self {
        let mut starts = Vec::with_capacity(lines.len());
        let mut text = String::new();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            starts.push(text.len());
            text.push_str(line);
        }
        Self { text, starts }
    }

    pub(super) fn rows(&self) -> usize {
        self.starts.len()
    }

    pub(super) fn line_start(&self, row: usize) -> usize {
        self.starts[row]
    }

    pub(super) fn line_end(&self, row: usize) -> usize {
        self.starts
            .get(row + 1)
            .map_or(self.text.len(), |next| next - 1)
    }

    pub(super) fn pos(&self, byte: usize) -> Pos {
        let row = self
            .starts
            .partition_point(|&s| s <= byte)
            .saturating_sub(1);
        let col = self.text[self.starts[row]..byte].chars().count();
        Pos::new(row, col)
    }
}

/// One match: `start` up to, not including, `end` (in characters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hit {
    pub start: Pos,
    pub end: Pos,
    /// Byte offsets in the [`Hay`].
    pub bytes: (usize, usize),
    /// Where the whole match starts (before a `\zs`), for its captures.
    pub whole: usize,
}

/// The matches starting in `row`, from `from` (a byte offset in the row, the
/// row start by default), as neovim finds them with 'cpoptions' `c`: each
/// search continues at the end of the previous match, an empty match one
/// character further, and a match that ends in a later line is the row's
/// last.
pub(super) fn row_hits(p: &Pattern, hay: &Hay, row: usize, from: Option<usize>) -> Vec<Hit> {
    let (start, end) = (hay.line_start(row), hay.line_end(row));
    let mut at = from.unwrap_or(start).max(start);
    let mut hits = Vec::new();
    loop {
        let Some(caps) = p.regex.captures_at(&hay.text, at) else {
            break;
        };
        let (s, e, whole) = p.span(&caps);
        if s > end {
            break;
        }
        let hit = Hit {
            start: hay.pos(s),
            end: hay.pos(e),
            bytes: (s, e),
            whole,
        };
        hits.push(hit);
        if hit.end.row > row {
            break;
        }
        at = if e > s {
            e
        } else {
            e + hay.text[e..].chars().next().map_or(1, char::len_utf8)
        };
        if at >= end {
            break;
        }
    }
    hits
}

/// The position before `pos`, skipping line ends (`decl`); `None` at the
/// buffer start.
fn decl(lines: &[String], pos: Pos) -> Option<Pos> {
    if pos.col > 0 {
        return Some(Pos::new(pos.row, pos.col - 1));
    }
    let row = pos.row.checked_sub(1)?;
    Some(Pos::new(row, char_len(lines, row).saturating_sub(1)))
}

/// The position after `pos`, skipping line ends (`incl`); `None` at the end.
fn incl(lines: &[String], pos: Pos) -> Option<Pos> {
    if pos.col + 1 < char_len(lines, pos.row) {
        return Some(Pos::new(pos.row, pos.col + 1));
    }
    (pos.row + 1 < lines.len()).then(|| Pos::new(pos.row + 1, 0))
}

/// The last character of `hit` (its start for an empty match).
fn last_char(lines: &[String], hit: &Hit) -> Pos {
    if hit.end == hit.start {
        return hit.start;
    }
    decl(lines, hit.end).unwrap_or(hit.start)
}

/// A failed search: the message neovim gives.
pub(super) fn not_found(pat: &str) -> String {
    format!("E486: Pattern not found: {pat}")
}

/// `searchit` for one match from `from` (`None`: before the buffer start).
/// `end` compares match ends (the `e` offset, `SEARCH_END`). Returns the
/// match and whether the search wrapped.
fn search_once(
    p: &Pattern,
    hay: &Hay,
    lines: &[String],
    from: Option<Pos>,
    forward: bool,
    end: bool,
    wrap: bool,
) -> Option<(Hit, bool)> {
    let n = hay.rows();
    if forward {
        let Some(from) = from else {
            return (0..n).find_map(|r| row_hits(p, hay, r, None).first().map(|h| (*h, false)));
        };
        let first = row_hits(p, hay, from.row, None).into_iter().find(|h| {
            if end {
                h.end.row > from.row || h.end.col as isize - 1 > from.col as isize
            } else {
                let at_nul = h.start.row == from.row && h.start.col >= char_len(lines, from.row);
                h.start.row > from.row
                    || h.start.col - usize::from(at_nul && h.start.col > 0) > from.col
            }
        });
        if let Some(hit) = first {
            return Some((hit, false));
        }
        let later = (from.row + 1..n).find_map(|r| row_hits(p, hay, r, None).first().copied());
        if let Some(hit) = later {
            return Some((hit, false));
        }
        if !wrap {
            return None;
        }
        return (0..=from.row.min(n - 1))
            .find_map(|r| row_hits(p, hay, r, None).first().map(|h| (*h, true)));
    }
    let from = from.unwrap_or_else(|| Pos::new(n - 1, char_len(lines, n - 1)));
    let row = from.row.min(n - 1);
    let before = row_hits(p, hay, row, None)
        .into_iter()
        .take_while(|h| {
            if end {
                h.end.row == row && (h.end.col as isize - 1) < from.col as isize
            } else {
                h.start.col < from.col
            }
        })
        .last();
    if let Some(hit) = before {
        return Some((hit, false));
    }
    let earlier = (0..row)
        .rev()
        .find_map(|r| row_hits(p, hay, r, None).last().copied());
    if let Some(hit) = earlier {
        return Some((hit, false));
    }
    if !wrap {
        return None;
    }
    (row..n)
        .rev()
        .find_map(|r| row_hits(p, hay, r, None).last().map(|h| (*h, true)))
}

/// `searchit` with a count: each match is searched for from the previous
/// one (its last character with `end`).
pub(super) fn searchit(
    p: &Pattern,
    lines: &[String],
    from: Option<Pos>,
    forward: bool,
    end: bool,
    count: usize,
    wrap: bool,
) -> Option<(Hit, bool)> {
    let hay = Hay::new(lines);
    let mut pos = from;
    let mut found = None;
    let mut wrapped = false;
    for _ in 0..count.max(1) {
        let (hit, w) = search_once(p, &hay, lines, pos, forward, end, wrap)?;
        wrapped |= w;
        pos = Some(if end {
            last_char(lines, &hit)
        } else {
            hit.start
        });
        found = Some(hit);
    }
    found.map(|hit| (hit, wrapped))
}

/// Split the text typed after `/` (or `?`) into the pattern and what
/// follows its closing delimiter (`foo/e` → `foo`, `e`).
pub(super) fn split_pattern(text: &str, delim: char) -> (&str, Option<&str>) {
    let mut chars = text.char_indices().peekable();
    let mut in_class = false;
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '[' if !in_class => in_class = text[i + 1..].contains(']'),
            ']' => in_class = false,
            c if c == delim && !in_class => return (&text[..i], Some(&text[i + 1..])),
            _ => {}
        }
    }
    (text, None)
}

/// Parse a search offset; returns it and the rest after it (a `;` chain).
fn parse_offset(text: &str) -> Result<(Offset, &str), String> {
    let mut off = Offset::default();
    let mut rest = text;
    match rest.chars().next() {
        Some('e') => {
            off.end = true;
            rest = &rest[1..];
        }
        Some('s' | 'b') => rest = &rest[1..],
        Some('+' | '-' | '0'..='9') => off.line = true,
        _ => {}
    }
    let sign_len = usize::from(rest.starts_with(['+', '-']));
    let digits = rest[sign_len..]
        .chars()
        .take_while(char::is_ascii_digit)
        .count();
    let num = &rest[sign_len..sign_len + digits];
    if sign_len > 0 || !num.is_empty() {
        let value: i64 = if num.is_empty() {
            1
        } else {
            num.parse()
                .map_err(|_| "E486: offset too large".to_string())?
        };
        off.off = if rest.starts_with('-') { -value } else { value };
    }
    rest = &rest[sign_len + digits..];
    if !rest.is_empty() && !rest.starts_with(';') {
        return Err(format!("E488: Trailing characters: {rest}"));
    }
    Ok((off, rest))
}

/// What a search moved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Found {
    pub target: Target,
    pub wrapped: bool,
    pub forward: bool,
}

/// `do_search` with an already parsed pattern: start at `cursor`, find the
/// [count]th match and apply `offset`.
fn search_with_offset(
    lines: &[String],
    pat: &str,
    cursor: Pos,
    forward: bool,
    offset: Offset,
    count: usize,
) -> Result<Found, String> {
    let tilde = with_globals(|g| g.replacement.clone().unwrap_or_default());
    let p = Pattern::compile(pat, false, &tilde)?;
    // A character offset is undone before searching, so `n` does not find
    // the match the cursor was put beside again.
    let mut from = Some(cursor);
    if !offset.line && offset.off != 0 {
        for _ in 0..offset.off.unsigned_abs() {
            from = from.and_then(|pos| {
                if offset.off > 0 {
                    decl(lines, pos)
                } else {
                    incl(lines, pos)
                }
            });
        }
    }
    if from.is_none() && !forward {
        let last = lines.len() - 1;
        from = Some(Pos::new(last, char_len(lines, last)));
    }
    let (hit, wrapped) = searchit(&p, lines, from, forward, offset.end, count, true)
        .ok_or_else(|| not_found(pat))?;
    let target = if offset.line {
        let row = (hit.start.row as i64 + offset.off).clamp(0, lines.len() as i64 - 1) as usize;
        Target::new(row, 0, MotionKind::Linewise)
    } else {
        let mut pos = if offset.end {
            last_char(lines, &hit)
        } else {
            hit.start
        };
        for _ in 0..offset.off.unsigned_abs() {
            let step = if offset.off > 0 {
                incl(lines, pos)
            } else {
                decl(lines, pos)
            };
            match step {
                Some(next) => pos = next,
                None => break,
            }
        }
        let kind = if offset.end {
            MotionKind::Inclusive
        } else {
            MotionKind::Exclusive
        };
        Target { pos, kind }
    };
    Ok(Found {
        target,
        wrapped,
        forward,
    })
}

/// A `/` or `?` command typed on the command line: `text` is what follows
/// the `/`. Saves the pattern, direction and offset for `n`, adds the line to
/// the history and searches from `cursor`.
pub(super) fn run_typed_search(
    lines: &[String],
    text: &str,
    forward: bool,
    cursor: Pos,
    count: usize,
) -> Result<Found, String> {
    with_globals(|g| add_history(&mut g.search_history, text));
    let delim = if forward { '/' } else { '?' };
    let (pat, rest) = split_pattern(text, delim);
    let pat = if pat.is_empty() {
        with_globals(|g| g.last.clone()).ok_or("E35: No previous regular expression")?
    } else {
        pat.to_string()
    };
    let (offset, chain) = match rest {
        // `//` alone keeps the previous offset; a new pattern drops it.
        None if text.is_empty() => (with_globals(|g| g.offset), ""),
        None => (Offset::default(), ""),
        Some(rest) => parse_offset(rest)?,
    };
    with_globals(|g| {
        g.last = Some(pat.clone());
        g.search = Some(pat.clone());
        g.forward = forward;
        g.offset = offset;
        g.no_hl = false;
    });
    let found = search_with_offset(lines, &pat, cursor, forward, offset, count)?;
    // `/foo/;/bar`: search again from where the first one landed.
    if let Some(next) = chain.strip_prefix(';') {
        let mut it = next.chars();
        let dir = it.next().ok_or("E386: Expected '?' or '/' after ';'")?;
        if dir != '/' && dir != '?' {
            return Err("E386: Expected '?' or '/' after ';'".to_string());
        }
        return run_typed_search(lines, it.as_str(), dir == '/', found.target.pos, 1);
    }
    Ok(found)
}

/// `n` (`reverse` false) and `N`: the last pattern, its offset and direction.
pub(super) fn search_next(
    lines: &[String],
    cursor: Pos,
    reverse: bool,
    count: usize,
) -> Result<Found, String> {
    let (pat, forward, offset) = with_globals(|g| {
        g.no_hl = false;
        (g.last.clone(), g.forward, g.offset)
    });
    let pat = pat.ok_or("E35: No previous regular expression")?;
    search_with_offset(lines, &pat, cursor, forward != reverse, offset, count)
}

fn is_keyword(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// `*` `#` `g*` `g#` (`nv_ident`): the keyword under or after the cursor on
/// its line, else the non-blank word there, searched for as a pattern (in
/// `\<` `\>` unless `whole` is false). The cursor goes to the word start
/// first, so the word itself is skipped.
pub(super) fn search_word(
    lines: &[String],
    cursor: Pos,
    forward: bool,
    whole: bool,
    count: usize,
) -> Result<Found, String> {
    let chars: Vec<char> = lines[cursor.row].chars().collect();
    let from = cursor.col.min(chars.len());
    let (start, keyword) = match (from..chars.len()).find(|&i| is_keyword(chars[i])) {
        Some(i) => (i, true),
        None => (
            (from..chars.len())
                .find(|&i| !chars[i].is_whitespace())
                .ok_or("E348: No string under cursor")?,
            false,
        ),
    };
    let same = |c: char| {
        if keyword {
            is_keyword(c)
        } else {
            !c.is_whitespace() && !is_keyword(c)
        }
    };
    let mut first = start;
    while first > 0 && same(chars[first - 1]) {
        first -= 1;
    }
    let last = (start..chars.len())
        .take_while(|&i| same(chars[i]))
        .last()
        .unwrap_or(start);
    let word: String = chars[first..=last].iter().collect();
    let mut pat = escape_magic(&word);
    if !forward {
        pat = pat.replace('?', "\\?");
    }
    if whole && is_keyword(chars[first]) {
        pat = format!("\\<{pat}");
    }
    if whole && is_keyword(chars[last]) {
        pat.push_str("\\>");
    }
    with_globals(|g| {
        add_history(&mut g.search_history, &pat);
        g.last = Some(pat.clone());
        g.search = Some(pat.clone());
        g.forward = forward;
        g.offset = Offset::default();
        g.no_hl = false;
    });
    search_with_offset(
        lines,
        &pat,
        Pos::new(cursor.row, first),
        forward,
        Offset::default(),
        count,
    )
}

/// `gn` / `gN` (`current_search`): the [count]th match from the cursor, a
/// match under the cursor included. Returns its start and last character.
pub(super) fn current_search(
    lines: &[String],
    cursor: Pos,
    forward: bool,
    count: usize,
) -> Result<(Pos, Pos), String> {
    let pat = with_globals(|g| {
        g.no_hl = false;
        g.last.clone()
    })
    .ok_or("E35: No previous regular expression")?;
    let tilde = with_globals(|g| g.replacement.clone().unwrap_or_default());
    let p = Pattern::compile(&pat, false, &tilde)?;
    // First step back (forward: by match ends) without wrapping, then
    // search the other way, so a match at the cursor is found.
    let back = searchit(&p, lines, Some(cursor), !forward, forward, 1, false);
    let from = match back {
        Some((hit, _)) if forward => Some(last_char(lines, &hit)),
        Some((hit, _)) => Some(hit.start),
        None => None,
    };
    let (hit, _) =
        searchit(&p, lines, from, forward, !forward, count, true).ok_or_else(|| not_found(&pat))?;
    Ok((hit.start, last_char(lines, &hit)))
}

/// Where a finished search leaves the engine: the cursor moves, an operator
/// acts on the span to it (filed in `"1`, as neovim does for search
/// motions), and visual mode extends the selection.
pub(super) fn apply_search(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    origin: Pos,
    result: Result<Found, String>,
) -> VimAction {
    let found = match result {
        Ok(found) => found,
        Err(message) => {
            state.message = Some(message);
            state.beep();
            move_cursor_to(textarea, origin.row, origin.col);
            if state.pending_operator.is_some() {
                return cancel_operator(textarea, state);
            }
            return VimAction::Consumed;
        }
    };
    state.message = found.wrapped.then(|| {
        if found.forward {
            "search hit BOTTOM, continuing at TOP".to_string()
        } else {
            "search hit TOP, continuing at BOTTOM".to_string()
        }
    });
    // A search is a jump: `''` returns to where it started (#6585 S11).
    super::marks::set_pcmark(state, (origin.row, origin.col));
    state.desired_col = None;
    if let Some(op) = state.pending_operator {
        move_cursor_to(textarea, origin.row, origin.col);
        let range = range_for(textarea.lines(), origin, found.target);
        return apply_op_reg(textarea, state, op, range, origin.col, true);
    }
    let pos = found.target.pos;
    let len = char_len(textarea.lines(), pos.row);
    move_cursor_to(textarea, pos.row, pos.col.min(len.saturating_sub(1)));
    VimAction::Consumed
}

/// `gn` / `gN` in normal, operator-pending or visual mode.
pub(super) fn run_gn(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    forward: bool,
    raw_count: Option<usize>,
) -> VimAction {
    let lines: Vec<String> = textarea.lines().to_vec();
    let (row, col) = textarea.cursor_pos();
    let count = combine_counts(raw_count, None).unwrap_or(1);
    let (start, last) = match current_search(&lines, Pos::new(row, col), forward, count) {
        Ok(span) => span,
        Err(message) => {
            state.message = Some(message);
            state.beep();
            if state.pending_operator.is_some() {
                return cancel_operator(textarea, state);
            }
            return VimAction::Consumed;
        }
    };
    let end = Pos::new(last.row, (last.col + 1).min(char_len(&lines, last.row)));
    if let Some(op) = state.pending_operator {
        let range = super::range::OpRange::Chars { start, end };
        return apply_op_reg(textarea, state, op, range, start.col, false);
    }
    // The selection takes both ends of the match (#6585 S9).
    let anchor = match state.visual_anchor {
        Some((r, c)) if state.visual.is_some() => Pos::new(r, c),
        _ if forward => start,
        _ => last,
    };
    let cursor = if forward { last } else { start };
    state.visual = Some(state.visual.unwrap_or(VisualMode::Char));
    state.visual_anchor = Some((anchor.row, anchor.col));
    textarea.cancel_selection();
    move_cursor_to(textarea, cursor.row, cursor.col);
    VimAction::Consumed
}

/// Match spans per row for highlighting `pattern` (character columns; a
/// match running into later lines is cut at its start line's end).
#[must_use]
pub fn search_matches(lines: &[String], pattern: &str) -> Vec<(usize, usize, usize)> {
    if lines.is_empty() {
        return Vec::new();
    }
    let tilde = with_globals(|g| g.replacement.clone().unwrap_or_default());
    let Ok(p) = Pattern::compile(pattern, false, &tilde) else {
        return Vec::new();
    };
    let hay = Hay::new(lines);
    let mut spans = Vec::new();
    for row in 0..hay.rows() {
        for hit in row_hits(&p, &hay, row, None) {
            let end = if hit.end.row > row {
                char_len(lines, row)
            } else {
                hit.end.col
            };
            spans.push((row, hit.start.col, end));
        }
    }
    spans
}

/// `n` (`reverse` false) or `N` from outside the vim grammar (Standard
/// editing's F3 / Shift-F3).
pub fn search_again(textarea: &mut TextArea<'static>, state: &mut VimState, reverse: bool) {
    let lines: Vec<String> = textarea.lines().to_vec();
    let (row, col) = textarea.cursor_pos();
    let origin = Pos::new(row, col);
    let result = search_next(&lines, origin, reverse, 1);
    apply_search(textarea, state, origin, result);
}

/// Run a search motion (`n`, `*`, ...) from the cursor with [count].
pub(super) fn run_search_motion(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    raw_count: Option<usize>,
    search: impl FnOnce(&[String], Pos, usize) -> Result<Found, String>,
) -> VimAction {
    let lines: Vec<String> = textarea.lines().to_vec();
    let (row, col) = textarea.cursor_pos();
    let origin = Pos::new(row, col);
    let result = search(&lines, origin, raw_count.unwrap_or(1).max(1));
    apply_search(textarea, state, origin, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    #[test]
    fn row_hits_continue_at_each_match_end_and_stop_at_a_multiline_match() {
        let p = Pattern::compile("aa", false, "").unwrap();
        let hay = Hay::new(&lines("aaaaa"));
        let starts: Vec<usize> = row_hits(&p, &hay, 0, None)
            .iter()
            .map(|h| h.start.col)
            .collect();
        assert_eq!(starts, vec![0, 2]);
        let p = Pattern::compile("o\\nb", false, "").unwrap();
        let hay = Hay::new(&lines("foo\nbar"));
        let hits = row_hits(&p, &hay, 0, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (hits[0].start, hits[0].end),
            (Pos::new(0, 2), Pos::new(1, 1))
        );
        assert_eq!(hay.pos(hay.line_start(1)), Pos::new(1, 0));
    }

    #[test]
    fn searchit_wraps_and_offsets_parse_as_neovim_writes_them() {
        let p = Pattern::compile("x", false, "").unwrap();
        let buf = lines("x a\nb x");
        let (hit, wrapped) =
            searchit(&p, &buf, Some(Pos::new(1, 2)), true, false, 1, true).unwrap();
        assert_eq!((hit.start, wrapped), (Pos::new(0, 0), true));
        assert!(searchit(&p, &buf, Some(Pos::new(1, 2)), true, false, 1, false).is_none());
        assert_eq!(split_pattern("a\\/b[/]/e", '/'), ("a\\/b[/]", Some("e")));
        let (off, rest) = parse_offset("e-2;/x").unwrap();
        assert_eq!(
            (off, rest),
            (
                Offset {
                    line: false,
                    end: true,
                    off: -2
                },
                ";/x"
            )
        );
        assert_eq!(
            parse_offset("+").unwrap().0,
            Offset {
                line: true,
                end: false,
                off: 1
            }
        );
        assert!(parse_offset("q").is_err());
        let mut history = vec!["a".to_string(), "b".to_string()];
        add_history(&mut history, "a");
        assert_eq!(history, vec!["b".to_string(), "a".to_string()]);
    }
}
