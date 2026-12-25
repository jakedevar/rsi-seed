//! Text objects (#6585 S3): neovim's `iw aw iW aW is as ip ap`, quote
//! objects `i" a" i' a' i` a``, bracket objects `i( a( ib ab i[ a[ i{ a{ iB
//! aB i< a<` and tag objects `it at`, with counts and visual-mode extension.
//!
//! Each object is a port of the matching function in neovim's
//! `textobject.c` (`current_word`, `current_quote`, `current_block`,
//! `current_par`, `current_tagblock`; sentences follow `:h sentence` over
//! the S2 sentence starts). An object resolves to an [`ObjSpan`], the same
//! start/end/inclusive triple neovim hands its operator, so the Range kernel
//! applies `:h exclusive-linewise` to objects exactly as it does to motions.
//!
//! Positions are characters. A position whose column equals the line length
//! is the line's end slot, neovim's NUL: [`Buf::inc`] and [`Buf::dec`] visit
//! it with neovim's return codes.

use super::objects_pairs::{block, tag};
use super::objects_prose::{paragraph, sentence};
use super::range::Pos;

/// What a text object selects, before the Range kernel turns it into an
/// operator range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObjSpan {
    /// Characters from `start` to `end`; `end` is included when `inclusive`.
    Chars {
        start: Pos,
        end: Pos,
        inclusive: bool,
    },
    /// Whole lines `first..=last`.
    Lines { first: usize, last: usize },
}

/// An active visual selection in neovim terms: `anchor` is `VIsual`,
/// `cursor` the (inclusive) cursor end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VisualSel {
    pub anchor: Pos,
    pub cursor: Pos,
    pub linewise: bool,
}

impl VisualSel {
    /// A selection of one character: objects select afresh, as neovim does.
    pub(super) fn is_fresh(&self) -> bool {
        self.anchor == self.cursor
    }
}

/// Resolve text object `obj` (the key after `i` or `a`) at `cursor`.
/// `None` is neovim's failure (beep): the operator is cancelled and a visual
/// selection is left as it was.
pub(super) fn select_object(
    lines: &[String],
    cursor: Pos,
    obj: char,
    inner: bool,
    count: usize,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let buf = Buf::new(lines);
    let count = count.max(1);
    let include = !inner;
    let row = cursor.row.min(buf.last_row());
    let cursor = Pos::new(row, cursor.col.min(buf.len(row)));
    // Extending a selection that runs backwards (cursor before the anchor)
    // is not implemented yet (#6585 S9): fail rather than guess.
    if visual.is_some_and(|v| !v.is_fresh() && v.cursor < v.anchor) {
        return None;
    }
    match obj {
        'w' | 'W' => word(&buf, cursor, count, include, obj == 'W', visual),
        's' => sentence(&buf, lines, cursor, count, include, visual),
        'p' => paragraph(&buf, cursor, count, include, visual),
        '"' | '\'' | '`' => quote(&buf, cursor, count, include, obj, visual),
        '(' | ')' | 'b' => block(&buf, cursor, count, include, ('(', ')'), visual),
        '{' | '}' | 'B' => block(&buf, cursor, count, include, ('{', '}'), visual),
        '[' | ']' => block(&buf, cursor, count, include, ('[', ']'), visual),
        '<' | '>' => block(&buf, cursor, count, include, ('<', '>'), visual),
        't' => tag(&buf, cursor, count, include, visual),
        _ => None,
    }
}

/// The buffer as character rows, with neovim's cursor stepping.
pub(super) struct Buf {
    pub rows: Vec<Vec<char>>,
}

impl Buf {
    pub(super) fn new(lines: &[String]) -> Self {
        let mut rows: Vec<Vec<char>> = lines.iter().map(|l| l.chars().collect()).collect();
        if rows.is_empty() {
            rows.push(Vec::new());
        }
        Self { rows }
    }

    pub(super) fn len(&self, row: usize) -> usize {
        self.rows.get(row).map_or(0, Vec::len)
    }

    pub(super) fn last_row(&self) -> usize {
        self.rows.len() - 1
    }

    /// The character at `p`; `None` on the end-of-line slot.
    pub(super) fn get(&self, p: Pos) -> Option<char> {
        self.rows.get(p.row).and_then(|r| r.get(p.col)).copied()
    }

    /// neovim `inc()`: 0 moved within the line, 2 moved onto the end slot,
    /// 1 moved to the next line, -1 at the end of the buffer (unmoved).
    pub(super) fn inc(&self, p: &mut Pos) -> i8 {
        let len = self.len(p.row);
        if p.col < len {
            p.col += 1;
            return if p.col < len { 0 } else { 2 };
        }
        if p.row < self.last_row() {
            *p = Pos::new(p.row + 1, 0);
            return 1;
        }
        -1
    }

    /// neovim `dec()`: 0 within the line, 1 to the previous line's end slot,
    /// -1 at the start of the buffer.
    pub(super) fn dec(&self, p: &mut Pos) -> i8 {
        if p.col > 0 {
            p.col = (p.col - 1).min(self.len(p.row));
            return 0;
        }
        if p.row > 0 {
            p.row -= 1;
            p.col = self.len(p.row);
            return 1;
        }
        -1
    }

    /// neovim `incl()`: like `inc`, but skips the end slot of a non-empty line.
    pub(super) fn incl(&self, p: &mut Pos) -> i8 {
        let r = self.inc(p);
        if r >= 1 && p.col != 0 {
            return self.inc(p);
        }
        r
    }

    /// neovim `decl()`: like `dec`, but skips the end slot of a non-empty line.
    pub(super) fn decl(&self, p: &mut Pos) -> i8 {
        let r = self.dec(p);
        if r == 1 && p.col != 0 {
            return self.dec(p);
        }
        r
    }

    /// neovim `cls()`: 0 blank (and the end slot), 1 punctuation, 2 keyword;
    /// a WORD folds every non-blank into 1.
    pub(super) fn cls(&self, p: Pos, big: bool) -> u8 {
        match self.get(p) {
            None => 0,
            Some(c) if c.is_whitespace() => 0,
            Some(_) if big => 1,
            Some(c) if c.is_alphanumeric() || c == '_' => 2,
            Some(_) => 1,
        }
    }

    /// neovim `inindent(extra)`: the line's indent reaches `p.col + extra`.
    pub(super) fn in_indent(&self, p: Pos, extra: usize) -> bool {
        let indent = self.rows[p.row]
            .iter()
            .take_while(|c| matches!(c, ' ' | '\t'))
            .count();
        indent >= p.col + extra
    }

    /// neovim `linewhite()`: the line holds only blanks (or nothing).
    pub(super) fn line_white(&self, row: usize) -> bool {
        self.rows[row].iter().all(|c| c.is_whitespace())
    }
}

fn oneleft(p: &mut Pos) -> bool {
    if p.col == 0 {
        return false;
    }
    p.col -= 1;
    true
}

/// neovim `back_in_line()`: to the start of the word or blank run at `p`.
fn back_in_line(buf: &Buf, p: &mut Pos, big: bool) {
    let class = buf.cls(*p, big);
    while p.col > 0 {
        buf.dec(p);
        if buf.cls(*p, big) != class {
            buf.inc(p);
            break;
        }
    }
}

/// neovim `skip_chars()` forward: true when the buffer end was hit.
fn skip_chars(buf: &Buf, p: &mut Pos, class: u8, big: bool) -> bool {
    while buf.cls(*p, big) == class {
        if buf.inc(p) == -1 {
            return true;
        }
    }
    false
}

/// neovim `fwd_word(1, big, eol = true)`.
fn fwd_word(buf: &Buf, p: &mut Pos, big: bool) -> bool {
    let class = buf.cls(*p, big);
    let last_line = p.row == buf.last_row();
    let i = buf.inc(p);
    if i == -1 || (i >= 1 && last_line) {
        return false;
    }
    if i >= 1 {
        return true;
    }
    if class != 0 {
        while buf.cls(*p, big) == class {
            let i = buf.inc(p);
            if i == -1 || i >= 1 {
                return true;
            }
        }
    }
    while buf.cls(*p, big) == 0 {
        if p.col == 0 && buf.len(p.row) == 0 {
            break;
        }
        let i = buf.inc(p);
        if i == -1 || i >= 1 {
            return true;
        }
    }
    true
}

/// neovim `end_word(1, big, stop = true, empty = true)`.
fn end_word(buf: &Buf, p: &mut Pos, big: bool) -> bool {
    let class = buf.cls(*p, big);
    if buf.inc(p) == -1 {
        return false;
    }
    if buf.cls(*p, big) == class && class != 0 {
        if skip_chars(buf, p, class, big) {
            return false;
        }
    } else if class == 0 {
        while buf.cls(*p, big) == 0 {
            if p.col == 0 && buf.len(p.row) == 0 {
                return true;
            }
            if buf.inc(p) == -1 {
                return false;
            }
        }
        if skip_chars(buf, p, buf.cls(*p, big), big) {
            return false;
        }
    }
    buf.dec(p);
    true
}

/// `iw` / `aw` / `iW` / `aW` (neovim `current_word`). With a count, blank
/// runs count as words for `iw`; `aw` takes trailing blanks, or leading
/// ones (never indent) when there are none.
fn word(
    buf: &Buf,
    cursor: Pos,
    mut count: usize,
    include: bool,
    big: bool,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let mut cur = cursor;
    let mut start = visual.map_or(cursor, |v| v.anchor);
    let mut inclusive = true;
    let mut include_white = false;
    if visual.is_none_or(|v| v.is_fresh()) {
        back_in_line(buf, &mut cur, big);
        start = cur;
        if (buf.cls(cur, big) == 0) == include {
            if !end_word(buf, &mut cur, big) {
                return None;
            }
        } else {
            fwd_word(buf, &mut cur, big);
            if cur.col == 0 {
                buf.decl(&mut cur);
            } else {
                oneleft(&mut cur);
            }
            include_white = include;
        }
        count -= 1;
    }
    while count > 0 {
        inclusive = true;
        if buf.incl(&mut cur) == -1 {
            return None;
        }
        if include != (buf.cls(cur, big) == 0) {
            if !fwd_word(buf, &mut cur, big) && count > 1 {
                return None;
            }
            if !oneleft(&mut cur) {
                inclusive = false;
            }
        } else if !end_word(buf, &mut cur, big) {
            return None;
        }
        count -= 1;
    }
    if include_white && (buf.cls(cur, big) != 0 || (cur.col == 0 && !inclusive)) {
        // No trailing blanks: take the blanks before the word, never indent.
        let mut pos = start;
        if oneleft(&mut pos) {
            back_in_line(buf, &mut pos, big);
            if buf.cls(pos, big) == 0 && pos.col > 0 {
                start = pos;
            }
        }
    }
    if cur < start {
        // An empty last line has no word to take.
        return Some(ObjSpan::Chars {
            start,
            end: start,
            inclusive: false,
        });
    }
    Some(ObjSpan::Chars {
        start,
        end: cur,
        inclusive,
    })
}

/// neovim `find_next_quote()`; `escape` skips a backslash-escaped character.
fn find_next_quote(line: &[char], mut col: usize, quote: char, escape: bool) -> Option<usize> {
    loop {
        let c = *line.get(col)?;
        if escape && c == '\\' {
            col += 1;
            if col >= line.len() {
                return None;
            }
        } else if c == quote {
            return Some(col);
        }
        col += 1;
    }
}

/// neovim `find_prev_quote()`: the previous unescaped quote, or column 0.
fn find_prev_quote(line: &[char], mut col: usize, quote: char, escape: bool) -> usize {
    while col > 0 {
        col -= 1;
        let mut n = 0;
        if escape {
            while col > n && line[col - n - 1] == '\\' {
                n += 1;
            }
        }
        if n % 2 == 1 {
            col -= n;
        } else if line[col] == quote {
            break;
        }
    }
    col
}

/// `i"` / `a"` and the `'` and `` ` `` variants (neovim `current_quote`).
/// One line only. On a quote, the pairing is counted from the line start;
/// between quotes, the nearest quote before the cursor opens the string;
/// before the first quote, the next quoted string is taken. `a"` adds the
/// trailing blanks, or the leading ones when there are none; `2i"` keeps the
/// quotes but no blanks. In visual mode a repeated `i"` takes the quotes.
fn quote(
    buf: &Buf,
    cursor: Pos,
    count: usize,
    include: bool,
    q: char,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let row = cursor.row;
    let line = &buf.rows[row];
    let at = |i: usize| line.get(i).copied();
    let mut col_start = cursor.col;
    let col_end;
    let vis_empty = visual.is_none_or(|v| v.is_fresh());
    let mut inside_quotes = false;
    let mut selected_quote = false;
    if let Some(v) = visual.filter(|_| !vis_empty) {
        if v.anchor.row != row {
            return None;
        }
        let first = v.anchor.col;
        inside_quotes = first > 0
            && at(first - 1) == Some(q)
            && at(cursor.col).is_some()
            && at(cursor.col + 1) == Some(q);
        selected_quote = line
            .get(first..=cursor.col.min(line.len().saturating_sub(1)))
            .is_some_and(|s| s.contains(&q));
    }
    if !vis_empty && at(col_start) == Some(q) {
        // Already selecting and on a quote: take the next quoted string.
        col_start = find_next_quote(line, col_start + 1, q, false)?;
        match find_next_quote(line, col_start + 1, q, true) {
            Some(end) => col_end = end,
            None => {
                col_end = col_start;
                col_start = cursor.col;
            }
        }
    } else if at(col_start) == Some(q) || !vis_empty {
        let first_col = if vis_empty {
            col_start
        } else {
            find_next_quote(line, col_start, q, false)?
        };
        // Which quotes pair up is decided from the start of the line.
        let mut from = 0;
        loop {
            let open = find_next_quote(line, from, q, false)?;
            if open > first_col {
                return None;
            }
            let close = find_next_quote(line, open + 1, q, true)?;
            if open <= first_col && first_col <= close {
                col_start = open;
                col_end = close;
                break;
            }
            from = close + 1;
        }
    } else {
        col_start = find_prev_quote(line, col_start, q, true);
        if at(col_start) != Some(q) {
            // No quote before the cursor: the next quoted string.
            col_start = find_next_quote(line, col_start, q, false)?;
        }
        col_end = find_next_quote(line, col_start + 1, q, true)?;
    }
    let mut col_end = col_end;
    if include {
        let white = |c: Option<char>| matches!(c, Some(' ' | '\t'));
        if white(at(col_end + 1)) {
            while white(at(col_end + 1)) {
                col_end += 1;
            }
        } else {
            while col_start > 0 && white(at(col_start - 1)) {
                col_start -= 1;
            }
        }
    }
    if !include && count < 2 && (vis_empty || !inside_quotes) {
        col_start += 1;
    }
    let start = match visual {
        Some(v)
            if !vis_empty
                && (selected_quote
                    || !(inside_quotes
                        || (at(v.anchor.col) != Some(q)
                            && (v.anchor.col == 0 || at(v.anchor.col - 1) != Some(q))))) =>
        {
            v.anchor
        }
        _ => Pos::new(row, col_start),
    };
    // The closing quote is excluded unless the quotes are taken.
    let take_close = include || count > 1 || (!vis_empty && inside_quotes);
    let end = if take_close { col_end + 1 } else { col_end };
    Some(ObjSpan::Chars {
        start,
        end: Pos::new(row, end),
        inclusive: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    fn chars(start: (usize, usize), end: (usize, usize), inclusive: bool) -> Option<ObjSpan> {
        Some(ObjSpan::Chars {
            start: Pos::new(start.0, start.1),
            end: Pos::new(end.0, end.1),
            inclusive,
        })
    }

    #[test]
    fn buf_steps_visit_the_end_slot_with_neovim_codes() {
        let buf = Buf::new(&lines("ab\n\nc"));
        let mut p = Pos::new(0, 1);
        assert_eq!(buf.inc(&mut p), 2);
        assert_eq!(p, Pos::new(0, 2));
        assert_eq!(buf.inc(&mut p), 1);
        assert_eq!(p, Pos::new(1, 0));
        let mut p = Pos::new(2, 1);
        assert_eq!(buf.inc(&mut p), -1);
        let mut p = Pos::new(1, 0);
        assert_eq!(buf.decl(&mut p), 0);
        assert_eq!(p, Pos::new(0, 1));
        let mut p = Pos::new(0, 1);
        assert_eq!(buf.incl(&mut p), 1);
        assert_eq!(p, Pos::new(1, 0));
    }

    #[test]
    fn word_objects_match_current_word() {
        let l = lines("foo bar  baz");
        let at = |col| Pos::new(0, col);
        assert_eq!(
            select_object(&l, at(5), 'w', true, 1, None),
            chars((0, 4), (0, 6), true)
        );
        assert_eq!(
            select_object(&l, at(5), 'w', false, 1, None),
            chars((0, 4), (0, 8), true)
        );
        // On blanks, iw is the blank run and aw adds the next word.
        assert_eq!(
            select_object(&l, at(7), 'w', true, 1, None),
            chars((0, 7), (0, 8), true)
        );
        assert_eq!(
            select_object(&l, at(7), 'w', false, 1, None),
            chars((0, 7), (0, 11), true)
        );
        // The last word takes the blanks before it.
        assert_eq!(
            select_object(&l, at(10), 'w', false, 1, None),
            chars((0, 7), (0, 11), true)
        );
        // Counts: iw counts blank runs as words.
        assert_eq!(
            select_object(&l, at(0), 'w', true, 3, None),
            chars((0, 0), (0, 6), true)
        );
        assert_eq!(
            select_object(&l, at(0), 'w', false, 2, None),
            chars((0, 0), (0, 8), true)
        );
        // WORDs span punctuation.
        let l = lines("a.b c");
        assert_eq!(
            select_object(&l, at(0), 'w', true, 1, None),
            chars((0, 0), (0, 0), true)
        );
        assert_eq!(
            select_object(&l, at(0), 'W', true, 1, None),
            chars((0, 0), (0, 2), true)
        );
    }

    #[test]
    fn quote_objects_match_current_quote() {
        let l = lines(r#"x "a b" y "c""#);
        let at = |col| Pos::new(0, col);
        assert_eq!(
            select_object(&l, at(4), '"', true, 1, None),
            chars((0, 3), (0, 6), false)
        );
        assert_eq!(
            select_object(&l, at(4), '"', false, 1, None),
            chars((0, 2), (0, 8), false)
        );
        assert_eq!(
            select_object(&l, at(4), '"', true, 2, None),
            chars((0, 2), (0, 7), false)
        );
        // Before the first quote: the next string.
        assert_eq!(
            select_object(&l, at(0), '"', true, 1, None),
            chars((0, 3), (0, 6), false)
        );
        // Between strings, the closing quote before the cursor opens a string.
        assert_eq!(
            select_object(&l, at(8), '"', true, 1, None),
            chars((0, 7), (0, 10), false)
        );
        // On a closing quote the pairing is counted from the line start.
        assert_eq!(
            select_object(&l, at(12), '"', true, 1, None),
            chars((0, 11), (0, 12), false)
        );
        // A trailing string takes the blanks before it.
        assert_eq!(
            select_object(&l, at(11), '"', false, 1, None),
            chars((0, 9), (0, 13), false)
        );
        // Escaped quotes do not close; no quote at all fails.
        let l = lines(r#""a\"b""#);
        assert_eq!(
            select_object(&l, at(1), '"', true, 1, None),
            chars((0, 1), (0, 5), false)
        );
        assert_eq!(
            select_object(&lines("abc"), at(1), '`', true, 1, None),
            None
        );
    }

    #[test]
    fn repeated_visual_inner_quote_takes_the_quotes() {
        let l = lines(r#"x "abc" y"#);
        let first = select_object(&l, Pos::new(0, 4), '"', true, 1, None);
        assert_eq!(first, chars((0, 3), (0, 6), false));
        let visual = VisualSel {
            anchor: Pos::new(0, 3),
            cursor: Pos::new(0, 5),
            linewise: false,
        };
        assert_eq!(
            select_object(&l, visual.cursor, '"', true, 1, Some(visual)),
            chars((0, 2), (0, 7), false)
        );
    }
}
