//! Sentence and paragraph text objects (#6585 S3): `is as` over the S2
//! sentence starts (`:h sentence`), `ip ap` as a port of neovim's
//! `current_par`.

use super::objects::{Buf, ObjSpan, VisualSel};
use super::range::Pos;
use super::targets::sentence_starts;

/// A run of positions in one paragraph: a sentence's text, or the blanks
/// (line breaks included) between sentences.
#[derive(Debug, Clone, Copy)]
struct Unit {
    first: usize,
    last: usize,
    white: bool,
}

/// `is` / `as`. A paragraph (a run of non-empty lines) splits into
/// alternating sentence and blank units. `is` takes [count] units, so blanks
/// count as a sentence; `as` takes [count] sentences with their trailing
/// blanks, or with the blanks before them when none follow (a sentence that
/// ends its line has none), and on blanks takes the blanks and the next
/// sentence. Counts stay inside the paragraph; an empty line fails.
pub(super) fn sentence(
    buf: &Buf,
    lines: &[String],
    cursor: Pos,
    count: usize,
    include: bool,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    if buf.len(cursor.row) == 0 {
        return None;
    }
    let mut first_row = cursor.row;
    while first_row > 0 && buf.len(first_row - 1) > 0 {
        first_row -= 1;
    }
    let mut last_row = cursor.row;
    while last_row < buf.last_row() && buf.len(last_row + 1) > 0 {
        last_row += 1;
    }
    // Every position of the paragraph, with the line breaks between rows.
    let mut positions = Vec::new();
    for row in first_row..=last_row {
        let end = if row < last_row {
            buf.len(row) + 1
        } else {
            buf.len(row)
        };
        positions.extend((0..end).map(|col| Pos::new(row, col)));
    }
    let blank = |p: Pos| buf.get(p).is_none_or(char::is_whitespace);
    let starts: Vec<usize> = sentence_starts(lines)
        .into_iter()
        .filter_map(|s| positions.iter().position(|p| *p == s))
        .collect();
    let units = split_units(&positions, &starts, blank);
    let at = |p: Pos| positions.iter().position(|q| *q == p);
    let (anchor, from) = match visual {
        Some(v) if !v.is_fresh() => (Some(v.anchor), at(v.cursor)? + 1),
        _ => (None, at(cursor).unwrap_or(positions.len() - 1)),
    };
    let k = units
        .iter()
        .position(|u| u.first <= from && from <= u.last)?;
    let (last, take_leading) = if !include {
        (k + count - 1, false)
    } else if units[k].white || anchor.is_some() {
        (k + 2 * count - 1, false)
    } else {
        let want = k + 2 * count - 1;
        // Trailing blanks must start on the sentence's line.
        let trailing = units
            .get(want)
            .is_some_and(|u| u.white && buf.get(positions[u.first]).is_some());
        if trailing {
            (want, false)
        } else {
            (want - 1, true)
        }
    };
    if last >= units.len() {
        return None;
    }
    let mut start = anchor.unwrap_or(positions[units[k].first]);
    if take_leading && k > 1 && units[k - 1].white {
        // Take the blanks before the sentence (never the paragraph's indent,
        // and never starting on a line break: neovim `find_first_blank`).
        let lead = units[k - 1];
        if let Some(i) = (lead.first..=lead.last).find(|i| buf.get(positions[*i]).is_some()) {
            start = positions[i];
        }
    }
    // The area ends after its last character: on the next line when it ends
    // its line (neovim's `incl`), so the kernel can make it linewise.
    let mut end_idx = units[last].last;
    while end_idx > units[k].first && buf.get(positions[end_idx]).is_none() {
        end_idx -= 1;
    }
    let mut end = positions[end_idx];
    if buf.incl(&mut end) == -1 {
        return Some(ObjSpan::Chars {
            start,
            end: positions[end_idx],
            inclusive: true,
        });
    }
    Some(ObjSpan::Chars {
        start,
        end,
        inclusive: false,
    })
}

fn split_units(positions: &[Pos], starts: &[usize], blank: impl Fn(Pos) -> bool) -> Vec<Unit> {
    let mut bounds = vec![0];
    bounds.extend(starts.iter().copied().filter(|s| *s > 0));
    bounds.push(positions.len());
    let mut units = Vec::new();
    for seg in bounds.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        let text: Vec<usize> = (a..b).filter(|i| !blank(positions[*i])).collect();
        match (text.first(), text.last()) {
            (Some(&f), Some(&l)) => {
                if f > a {
                    units.push(Unit {
                        first: a,
                        last: f - 1,
                        white: true,
                    });
                }
                units.push(Unit {
                    first: f,
                    last: l,
                    white: false,
                });
                if l + 1 < b {
                    units.push(Unit {
                        first: l + 1,
                        last: b - 1,
                        white: true,
                    });
                }
            }
            _ if a < b => units.push(Unit {
                first: a,
                last: b - 1,
                white: true,
            }),
            _ => {}
        }
    }
    units
}

/// `ip` / `ap` (neovim `current_par`), linewise. `ip` is the paragraph or
/// the run of blank lines under the cursor, and with a count the next
/// [count] such runs; `ap` adds the blank lines after it, or before it when
/// none follow. In visual mode a selection over several lines grows by
/// [count] more paragraphs.
pub(super) fn paragraph(
    buf: &Buf,
    cursor: Pos,
    count: usize,
    include: bool,
    visual: Option<VisualSel>,
) -> Option<ObjSpan> {
    let last = buf.last_row() as i64;
    let white = |r: i64| buf.line_white(r as usize);
    if let Some(v) = visual
        && v.anchor.row != cursor.row
    {
        return extend_paragraph(buf, cursor.row, v.anchor.row, count, include);
    }
    let mut start = cursor.row as i64;
    let white_in_front = white(start);
    while start > 0 {
        if white_in_front != white(start - 1) {
            break;
        }
        start -= 1;
    }
    let mut end = start;
    while end <= last && white(end) {
        end += 1;
    }
    end -= 1;
    let mut i = count as i64;
    if !include && white_in_front {
        i -= 1;
    }
    let mut do_white = false;
    while i > 0 {
        i -= 1;
        if end == last {
            return None;
        }
        if !include {
            do_white = white(end + 1);
        }
        if include || !do_white {
            end += 1;
            while end < last && !white(end + 1) {
                end += 1;
            }
        }
        if i == 0 && white_in_front && include {
            break;
        }
        if include || do_white {
            while end < last && white(end + 1) {
                end += 1;
            }
        }
    }
    if !white_in_front && !white(end) && include {
        while start > 0 && white(start - 1) {
            start -= 1;
        }
    }
    if let Some(v) = visual
        && v.linewise
        && start as usize == cursor.row
    {
        // `Vipip` on one line would select the same area again: grow it.
        return extend_paragraph(buf, cursor.row, cursor.row, count, include);
    }
    Some(ObjSpan::Lines {
        first: start as usize,
        last: end as usize,
    })
}

/// neovim `current_par`'s `extend:` branch, forward: [count] more
/// paragraphs (and, for `ap`, their blank lines) past `cursor_row`.
fn extend_paragraph(
    buf: &Buf,
    cursor_row: usize,
    anchor_row: usize,
    count: usize,
    include: bool,
) -> Option<ObjSpan> {
    let last = buf.last_row();
    let mut row = cursor_row;
    for _ in 0..count {
        if row == last {
            return None;
        }
        let mut prev_white = None;
        for _ in 0..2 {
            row += 1;
            let is_white = buf.line_white(row);
            if prev_white == Some(is_white) {
                row -= 1;
                break;
            }
            while row < last && buf.line_white(row + 1) == is_white {
                row += 1;
            }
            if !include || row == last {
                break;
            }
            prev_white = Some(is_white);
        }
    }
    Some(ObjSpan::Lines {
        first: anchor_row,
        last: row,
    })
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
    fn sentence_objects_split_sentences_and_blanks() {
        let l = lines("One two.  Three four. Five.");
        let at = |col| Pos::new(0, col);
        assert_eq!(
            select_object(&l, at(4), 's', true, 1, None),
            chars((0, 0), (0, 8), false)
        );
        assert_eq!(
            select_object(&l, at(4), 's', false, 1, None),
            chars((0, 0), (0, 10), false)
        );
        // On the blanks: `is` is the blanks, `as` adds the next sentence.
        assert_eq!(
            select_object(&l, at(9), 's', true, 1, None),
            chars((0, 8), (0, 10), false)
        );
        assert_eq!(
            select_object(&l, at(9), 's', false, 1, None),
            chars((0, 8), (0, 21), false)
        );
        // `2is` counts the blanks as one; `as` on the last sentence takes the
        // blank before it.
        assert_eq!(
            select_object(&l, at(4), 's', true, 2, None),
            chars((0, 0), (0, 10), false)
        );
        assert_eq!(
            select_object(&l, at(23), 's', false, 1, None),
            chars((0, 21), (0, 26), true)
        );
        assert_eq!(select_object(&l, at(23), 's', true, 3, None), None);
    }

    #[test]
    fn a_sentence_ending_its_line_ends_on_the_next_line() {
        let l = lines("Foo bar.\nBaz.\n\nQux.");
        assert_eq!(
            select_object(&l, Pos::new(0, 1), 's', false, 1, None),
            chars((0, 0), (1, 0), false)
        );
        assert_eq!(select_object(&l, Pos::new(2, 0), 's', true, 1, None), None);
    }

    #[test]
    fn paragraph_objects_match_current_par() {
        let l = lines("a\nb\n\n\nc\nd\n\ne");
        let at = |row| Pos::new(row, 0);
        let span = |first, last| Some(ObjSpan::Lines { first, last });
        assert_eq!(select_object(&l, at(1), 'p', true, 1, None), span(0, 1));
        assert_eq!(select_object(&l, at(1), 'p', false, 1, None), span(0, 3));
        // On blank lines: `ip` is the blank run, `ap` adds the paragraph.
        assert_eq!(select_object(&l, at(2), 'p', true, 1, None), span(2, 3));
        assert_eq!(select_object(&l, at(2), 'p', false, 1, None), span(2, 5));
        // Counts: `2ip` takes the blank run too, `2ap` two paragraphs.
        assert_eq!(select_object(&l, at(0), 'p', true, 2, None), span(0, 3));
        assert_eq!(select_object(&l, at(0), 'p', false, 2, None), span(0, 6));
        // The last paragraph has no blank lines after: `ap` takes those before.
        assert_eq!(select_object(&l, at(7), 'p', false, 1, None), span(6, 7));
        assert_eq!(select_object(&l, at(7), 'p', true, 2, None), None);
    }

    #[test]
    fn visual_paragraph_objects_extend_the_selection() {
        let l = lines("a\nb\n\nc\n\nd");
        // `vip` then `ip` again: the blank line, then the next paragraph.
        let sel = VisualSel {
            anchor: Pos::new(0, 0),
            cursor: Pos::new(1, 1),
            linewise: true,
        };
        assert_eq!(
            select_object(&l, sel.cursor, 'p', true, 1, Some(sel)),
            Some(ObjSpan::Lines { first: 0, last: 2 })
        );
        assert_eq!(
            select_object(&l, sel.cursor, 'p', false, 1, Some(sel)),
            Some(ObjSpan::Lines { first: 0, last: 3 })
        );
    }
}
