//! Bracket and tag text objects (#6585 S3): ports of neovim's
//! `current_block` and `current_tagblock` (`textobject.c`).

use super::objects::{Buf, ObjSpan, VisualSel};
use super::range::Pos;

/// A bracket preceded by an odd number of backslashes does not count
/// (neovim matches `\(` only with `\)`; the objects skip both).
fn escaped(buf: &Buf, p: Pos) -> bool {
    let row = &buf.rows[p.row];
    row[..p.col.min(row.len())]
        .iter()
        .rev()
        .take_while(|c| **c == '\\')
        .count()
        % 2
        == 1
}

/// Every unescaped character position after `from` (exclusive), forward.
fn chars_after(buf: &Buf, from: Pos) -> impl Iterator<Item = (Pos, char)> + '_ {
    (from.row..buf.rows.len()).flat_map(move |row| {
        let start = if row == from.row { from.col + 1 } else { 0 };
        (start..buf.len(row)).map(move |col| (Pos::new(row, col), buf.rows[row][col]))
    })
}

/// Every character position before `from` (exclusive), backward.
fn chars_before(buf: &Buf, from: Pos) -> impl Iterator<Item = (Pos, char)> + '_ {
    (0..=from.row).rev().flat_map(move |row| {
        let end = if row == from.row {
            from.col.min(buf.len(row))
        } else {
            buf.len(row)
        };
        (0..end)
            .rev()
            .map(move |col| (Pos::new(row, col), buf.rows[row][col]))
    })
}

/// The unmatched `open` before `from` (neovim `findmatch(NULL, '(')`).
fn unmatched_open_before(buf: &Buf, from: Pos, (open, close): (char, char)) -> Option<Pos> {
    let mut depth = 0usize;
    for (p, c) in chars_before(buf, from) {
        if (c != open && c != close) || escaped(buf, p) {
            continue;
        }
        if c == close {
            depth += 1;
        } else if depth == 0 {
            return Some(p);
        } else {
            depth -= 1;
        }
    }
    None
}

/// The unmatched `close` after `from` (neovim `findmatch(NULL, ')')`).
fn unmatched_close_after(buf: &Buf, from: Pos, (open, close): (char, char)) -> Option<Pos> {
    let mut depth = 0usize;
    for (p, c) in chars_after(buf, from) {
        if (c != open && c != close) || escaped(buf, p) {
            continue;
        }
        if c == open {
            depth += 1;
        } else if depth == 0 {
            return Some(p);
        } else {
            depth -= 1;
        }
    }
    None
}

/// The next `open` after `from` when the cursor is not inside a block
/// (neovim `findmatchlimit(.., FM_FORWARD)`, patch 8.2.3255).
fn next_open_after(buf: &Buf, from: Pos, (open, close): (char, char)) -> Option<Pos> {
    let mut depth = 0usize;
    for (p, c) in chars_after(buf, from) {
        if (c != open && c != close) || escaped(buf, p) {
            continue;
        }
        if c == close {
            depth += 1;
        } else if depth == 0 {
            return Some(p);
        } else {
            depth -= 1;
        }
    }
    None
}

/// `i(` / `a(` and the other bracket objects (neovim `current_block`).
/// [count] selects the [count]th enclosing block; outside any block the
/// next block after the cursor is taken. `i{` with the brackets on their
/// own lines selects the lines between them (linewise through the kernel).
/// In visual mode a repeated inner object selects the enclosing block.
pub(super) fn block(
    buf: &Buf,
    cursor: Pos,
    count: usize,
    include: bool,
    pair: (char, char),
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let (open, _) = pair;
    let mut cur = cursor;
    let (mut old_start, old_end) = (cursor, cursor);
    match visual {
        Some(v) if !v.is_fresh() => {
            old_start = v.anchor;
            cur = v.anchor;
        }
        _ => {
            if open == '{' {
                while buf.in_indent(cur, 1) {
                    if buf.inc(&mut cur) != 0 {
                        break;
                    }
                }
            }
            if buf.get(cur) == Some(open) {
                cur.col += 1;
            }
        }
    }
    let inside = unmatched_open_before(buf, cur, pair).is_some();
    let mut start = None;
    for _ in 0..count {
        let found = if inside {
            unmatched_open_before(buf, cur, pair)
        } else {
            next_open_after(buf, cur, pair)
        };
        let p = found?;
        cur = p;
        start = Some(p);
    }
    let mut start = start?;
    cur = unmatched_close_after(buf, cur, pair)?;
    let mut sol = false;
    if !include {
        loop {
            buf.incl(&mut start);
            sol = cur.col == 0;
            buf.decl(&mut cur);
            while buf.in_indent(cur, 1) {
                sol = true;
                if buf.decl(&mut cur) != 0 {
                    break;
                }
            }
            // Visual: an area no bigger than before grows to the next block out.
            if visual.is_some() && start >= old_start && old_end >= cur && start != cur {
                cur = old_start;
                buf.decl(&mut cur);
                start = unmatched_open_before(buf, cur, pair)?;
                cur = unmatched_close_after(buf, start, pair)?;
            } else {
                break;
            }
        }
    }
    if sol {
        buf.incl(&mut cur);
        return Some(ObjSpan::Chars {
            start,
            end: cur,
            inclusive: false,
        });
    }
    if start <= cur {
        return Some(ObjSpan::Chars {
            start,
            end: cur,
            inclusive: true,
        });
    }
    // Nothing between the brackets: an empty area.
    Some(ObjSpan::Chars {
        start,
        end: start,
        inclusive: false,
    })
}

/// The buffer flattened with `\n` between rows (each row's end slot).
struct Flat {
    chars: Vec<char>,
    row_starts: Vec<usize>,
}

impl Flat {
    fn new(buf: &Buf) -> Self {
        let mut chars = Vec::new();
        let mut row_starts = Vec::new();
        for (i, row) in buf.rows.iter().enumerate() {
            if i > 0 {
                chars.push('\n');
            }
            row_starts.push(chars.len());
            chars.extend(row);
        }
        Self { chars, row_starts }
    }

    fn off(&self, p: Pos) -> usize {
        self.row_starts[p.row] + p.col
    }

    fn pos(&self, off: usize) -> Pos {
        let row = self.row_starts.partition_point(|s| *s <= off) - 1;
        Pos::new(row, off - self.row_starts[row])
    }
}

/// An HTML/XML tag: `lt` and `gt` are the offsets of `<` and `>`.
struct Tag {
    lt: usize,
    gt: usize,
    close: bool,
    name: String,
}

/// Start tags `<name ...>` (not `<name/>`, `<!...>`) and end tags `</name>`,
/// as neovim's `it` search patterns accept them.
fn scan_tags(chars: &[char]) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        let gt = if chars.get(i + 1) == Some(&'/') {
            let end = chars[i + 2..]
                .iter()
                .position(|c| *c == '>' || *c == '\n')
                .map(|k| i + 2 + k);
            end.filter(|g| chars[*g] == '>').map(|g| (g, true, i + 2))
        } else {
            let name_end = chars[i + 1..]
                .iter()
                .position(|c| c.is_whitespace() || matches!(c, '>' | '/' | '!' | '<'))
                .map_or(chars.len(), |k| i + 1 + k);
            match chars.get(name_end) {
                _ if name_end == i + 1 => None,
                Some('>') => Some((name_end, false, i + 1)),
                Some(c) if c.is_whitespace() => chars[name_end..]
                    .iter()
                    .position(|c| *c == '>')
                    .map(|k| name_end + k)
                    .filter(|g| chars[g - 1] != '/')
                    .map(|g| (g, false, i + 1)),
                _ => None,
            }
        };
        match gt {
            Some((gt, close, name_from)) => {
                let name_to = if close {
                    gt
                } else {
                    chars[name_from..gt]
                        .iter()
                        .position(|c| c.is_whitespace())
                        .map_or(gt, |k| name_from + k)
                };
                tags.push(Tag {
                    lt: i,
                    gt,
                    close,
                    name: chars[name_from..name_to]
                        .iter()
                        .collect::<String>()
                        .to_lowercase(),
                });
                i = gt + 1;
            }
            None => i += 1,
        }
    }
    tags
}

/// The innermost start tag before `before` that is not closed before it
/// (any names nest, as in neovim's backward `searchpair`).
fn unclosed_tag_before(tags: &[Tag], before: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, t) in tags.iter().enumerate().rev().filter(|(_, t)| t.lt < before) {
        if t.close {
            depth += 1;
        } else if depth == 0 {
            return Some(idx);
        } else {
            depth -= 1;
        }
    }
    None
}

/// The end tag matching start tag `open` (same name, case-insensitive).
fn matching_end_tag(tags: &[Tag], open: usize) -> Option<usize> {
    let name = &tags[open].name;
    let mut depth = 0usize;
    for (idx, t) in tags.iter().enumerate().skip(open + 1) {
        if &t.name != name {
            continue;
        }
        if !t.close {
            depth += 1;
        } else if depth == 0 {
            return Some(idx);
        } else {
            depth -= 1;
        }
    }
    None
}

/// `it` / `at` (neovim `current_tagblock`). On a start or end tag, that
/// element is taken; [count] selects enclosing elements; a start tag with no
/// end tag (`<br>`) is skipped for the next one out. In visual mode a
/// repeated `it` becomes `at`, then the element around it.
pub(super) fn tag(
    buf: &Buf,
    cursor: Pos,
    count: usize,
    include: bool,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let flat = Flat::new(buf);
    let tags = scan_tags(&flat.chars);
    let mut cur = flat.off(cursor);
    let mut old_start = cur;
    let mut old_end = match visual {
        Some(_) => cur,
        None => {
            let mut p = cursor;
            buf.decl(&mut p);
            flat.off(p)
        }
    };
    match visual {
        Some(v) if !v.is_fresh() => {
            old_start = flat.off(v.anchor);
            cur = old_start;
        }
        _ => {
            let mut p = cursor;
            while buf.in_indent(p, 1) {
                if buf.inc(&mut p) != 0 {
                    break;
                }
            }
            cur = flat.off(p);
            if let Some(t) = tags.iter().find(|t| t.lt <= cur && cur <= t.gt) {
                if t.close {
                    cur = t.lt.saturating_sub(1);
                    old_end = cur;
                } else {
                    cur = t.gt;
                }
            }
        }
    }
    let mut count = count;
    let mut include = include;
    loop {
        let mut open = None;
        for _ in 0..count {
            let idx = unclosed_tag_before(&tags, cur)?;
            cur = tags[idx].lt;
            open = Some(idx);
        }
        let open = open?;
        let start_lt = tags[open].lt;
        let close = match matching_end_tag(&tags, open) {
            Some(c) if tags[c].lt >= old_end => c,
            // No end tag, or it ends before the old area: try the next one out.
            _ => {
                count = 1;
                cur = start_lt;
                continue;
            }
        };
        if include {
            return Some(ObjSpan::Chars {
                start: flat.pos(start_lt),
                end: flat.pos(tags[close].gt),
                inclusive: true,
            });
        }
        let start = tags[open].gt + 1;
        let end_lt = tags[close].lt;
        if visual.is_some() && start == old_start && end_lt - 1 == old_end {
            include = true;
            cur = old_start;
            continue;
        }
        let start = flat.pos(start);
        let lt = flat.pos(end_lt);
        if end_lt <= flat.off(start) {
            return Some(ObjSpan::Chars {
                start,
                end: start,
                inclusive: false,
            });
        }
        // An end tag at column 0 ends the area exclusively, so the line
        // break before it belongs to the object.
        return Some(if lt.col == 0 {
            ObjSpan::Chars {
                start,
                end: lt,
                inclusive: false,
            }
        } else {
            ObjSpan::Chars {
                start,
                end: flat.pos(end_lt - 1),
                inclusive: true,
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::objects::select_object;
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
    fn bracket_objects_match_current_block() {
        let l = lines("f(a, (b), c) x");
        let at = |col| Pos::new(0, col);
        assert_eq!(
            select_object(&l, at(3), '(', true, 1, None),
            chars((0, 2), (0, 10), true)
        );
        assert_eq!(
            select_object(&l, at(3), 'b', false, 1, None),
            chars((0, 1), (0, 11), true)
        );
        // On the inner block's bracket; a count takes the outer block.
        assert_eq!(
            select_object(&l, at(5), ')', true, 1, None),
            chars((0, 6), (0, 6), true)
        );
        assert_eq!(
            select_object(&l, at(6), '(', true, 2, None),
            chars((0, 2), (0, 10), true)
        );
        // Outside every block: the next block forward.
        assert_eq!(
            select_object(&l, at(0), '(', true, 1, None),
            chars((0, 2), (0, 10), true)
        );
        assert_eq!(select_object(&l, at(13), '(', true, 1, None), None);
        // Empty brackets give an empty area at the closing bracket.
        let l = lines("()");
        assert_eq!(
            select_object(&l, at(0), '(', true, 1, None),
            chars((0, 1), (0, 1), false)
        );
        // Escaped brackets are skipped.
        let l = lines(r"[a\]b]");
        assert_eq!(
            select_object(&l, at(1), '[', true, 1, None),
            chars((0, 1), (0, 4), true)
        );
    }

    #[test]
    fn inner_braces_on_their_own_lines_end_before_the_closing_line() {
        let l = lines("fn() {\n  body\n}");
        // The area runs from the line after `{` to the start of `}`'s line,
        // exclusive: the kernel makes that linewise.
        assert_eq!(
            select_object(&l, Pos::new(1, 3), '{', true, 1, None),
            chars((1, 0), (2, 0), false)
        );
        assert_eq!(
            select_object(&l, Pos::new(1, 3), 'B', false, 1, None),
            chars((0, 5), (2, 0), true)
        );
    }

    #[test]
    fn tag_objects_match_current_tagblock() {
        let l = lines("<a><b x=\"1\">hi</b> <br> t</a>");
        let at = |col| Pos::new(0, col);
        assert_eq!(
            select_object(&l, at(13), 't', true, 1, None),
            chars((0, 12), (0, 13), true)
        );
        assert_eq!(
            select_object(&l, at(13), 't', false, 1, None),
            chars((0, 3), (0, 17), true)
        );
        assert_eq!(
            select_object(&l, at(13), 't', true, 2, None),
            chars((0, 3), (0, 24), true)
        );
        // On a start tag or an end tag: that element.
        assert_eq!(
            select_object(&l, at(5), 't', true, 1, None),
            chars((0, 12), (0, 13), true)
        );
        assert_eq!(
            select_object(&l, at(16), 't', true, 1, None),
            chars((0, 12), (0, 13), true)
        );
        // `<br>` has no end tag: the element around it is taken.
        assert_eq!(
            select_object(&l, at(20), 't', true, 1, None),
            chars((0, 3), (0, 24), true)
        );
        assert_eq!(
            select_object(&lines("plain"), at(1), 't', true, 1, None),
            None
        );
        // An end tag on its own line keeps the line break in the inner area.
        let l = lines("<p>\n  x\n</p>");
        assert_eq!(
            select_object(&l, Pos::new(1, 2), 't', true, 1, None),
            chars((0, 3), (2, 0), false)
        );
    }

    #[test]
    fn repeated_visual_objects_grow_outward() {
        let l = lines("((ab))");
        let sel = VisualSel {
            anchor: Pos::new(0, 2),
            cursor: Pos::new(0, 3),
            linewise: false,
        };
        assert_eq!(
            select_object(&l, sel.cursor, '(', true, 1, Some(sel)),
            chars((0, 1), (0, 4), true)
        );
        let l = lines("<a><b>x</b></a>");
        let sel = VisualSel {
            anchor: Pos::new(0, 6),
            cursor: Pos::new(0, 6),
            linewise: false,
        };
        // A fresh `vit` whose inner area is just that character becomes
        // `at`, as in neovim.
        assert_eq!(
            select_object(&l, sel.cursor, 't', true, 1, Some(sel)),
            chars((0, 3), (0, 10), true)
        );
    }
}
