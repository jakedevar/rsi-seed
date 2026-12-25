//! Pure motion targets over logical lines (#6585 S2): `ge`/`gE`, sentence
//! `(`/`)`, paragraph `{`/`}`, `f`/`t`/`F`/`T` with counts and `;`/`,`.
//! Positions are character columns. Each function returns `None` where
//! neovim fails the motion (which aborts a pending operator).

use super::range::{MotionKind, Pos, Target, char_len, first_non_blank};
use super::state::{CharSearch, CharSearchDir};

/// Neovim's character classes (`cls()` in textobject.c): 0 blank, 1
/// punctuation, 2 keyword. WORD motions fold every non-blank into class 1.
fn class_at(lines: &[String], pos: Pos, big: bool) -> u8 {
    let Some(ch) = lines.get(pos.row).and_then(|l| l.chars().nth(pos.col)) else {
        // The end-of-line slot counts as blank, as NUL does in neovim.
        return 0;
    };
    if ch.is_whitespace() {
        0
    } else if big || !(ch.is_alphanumeric() || ch == '_') {
        1
    } else {
        2
    }
}

/// Step one position back, visiting each line's end-of-line slot. Returns
/// false at the start of the buffer.
fn step_back(lines: &[String], pos: &mut Pos) -> bool {
    if pos.col > 0 {
        pos.col -= 1;
        true
    } else if pos.row > 0 {
        pos.row -= 1;
        pos.col = char_len(lines, pos.row);
        true
    } else {
        false
    }
}

/// `ge` / `gE`: back to the end of the previous word (neovim `bckend_word`).
pub(super) fn word_end_backward(
    lines: &[String],
    from: Pos,
    count: usize,
    big: bool,
) -> Option<Pos> {
    let mut pos = from;
    for _ in 0..count {
        let start_class = class_at(lines, pos, big);
        if !step_back(lines, &mut pos) {
            return (pos != from).then_some(pos);
        }
        if start_class != 0 {
            while class_at(lines, pos, big) == start_class {
                if !step_back(lines, &mut pos) {
                    return Some(pos);
                }
            }
        }
        while class_at(lines, pos, big) == 0 {
            if pos.col == 0 && char_len(lines, pos.row) == 0 {
                break;
            }
            if !step_back(lines, &mut pos) {
                return Some(pos);
            }
        }
    }
    Some(pos)
}

/// Every sentence start in the buffer, sorted (`:h sentence`): the first
/// non-blank after `.`, `!` or `?` (plus any `)`, `]`, `"`, `'`) that is
/// followed by a blank or the line end, each empty line, and each
/// paragraph's first non-blank.
pub(super) fn sentence_starts(lines: &[String]) -> Vec<Pos> {
    let mut starts = Vec::new();
    for (row, line) in lines.iter().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            starts.push(Pos::new(row, 0));
            continue;
        }
        if row == 0 || lines[row - 1].is_empty() {
            let fnb = first_non_blank(line);
            if fnb < chars.len() {
                starts.push(Pos::new(row, fnb));
            }
        }
        for (col, ch) in chars.iter().enumerate() {
            if !matches!(ch, '.' | '!' | '?') {
                continue;
            }
            let mut j = col + 1;
            while j < chars.len() && matches!(chars[j], ')' | ']' | '"' | '\'') {
                j += 1;
            }
            if j < chars.len() && !matches!(chars[j], ' ' | '\t') {
                continue;
            }
            if let Some(next) = next_non_blank(lines, Pos::new(row, j)) {
                starts.push(next);
            }
        }
    }
    starts.sort();
    starts.dedup();
    starts
}

/// First non-blank at or after `pos`, crossing line ends but stopping (with
/// `None`) at an empty line, which is a sentence start of its own.
fn next_non_blank(lines: &[String], mut pos: Pos) -> Option<Pos> {
    loop {
        let line = lines.get(pos.row)?;
        match line.chars().nth(pos.col) {
            Some(ch) if !ch.is_whitespace() => return Some(pos),
            Some(_) => pos.col += 1,
            None => {
                pos = Pos::new(pos.row + 1, 0);
                if lines.get(pos.row).is_none_or(|l| l.is_empty()) {
                    return None;
                }
            }
        }
    }
}

/// `)` / `(`: [count] sentences forward or backward (exclusive).
pub(super) fn sentence_target(
    lines: &[String],
    from: Pos,
    count: usize,
    forward: bool,
) -> Option<Pos> {
    let starts = sentence_starts(lines);
    let last_row = lines.len().saturating_sub(1);
    let buffer_end = Pos::new(last_row, char_len(lines, last_row));
    let mut pos = from;
    for _ in 0..count {
        let next = if forward {
            starts
                .iter()
                .copied()
                .find(|p| *p > pos)
                .unwrap_or(buffer_end)
        } else {
            starts
                .iter()
                .rev()
                .copied()
                .find(|p| *p < pos)
                .unwrap_or(Pos::new(0, 0))
        };
        if next == pos {
            break;
        }
        pos = next;
    }
    (pos != from).then_some(pos)
}

/// `}` / `{`: [count] paragraphs (neovim `findpar`). Only truly empty lines
/// are boundaries. Forward onto a non-empty last line lands on its last
/// character, inclusive.
pub(super) fn paragraph_target(
    lines: &[String],
    row: usize,
    count: usize,
    forward: bool,
) -> Option<Target> {
    let n = lines.len();
    let mut curr = row.min(n.saturating_sub(1));
    for k in 0..count {
        let remaining = count - k - 1;
        let mut did_skip = false;
        let mut first = true;
        loop {
            let empty = lines[curr].is_empty();
            if !empty {
                did_skip = true;
            }
            if !first && did_skip && empty {
                break;
            }
            first = false;
            let at_edge = if forward { curr + 1 >= n } else { curr == 0 };
            if at_edge {
                if remaining > 0 {
                    return None;
                }
                break;
            }
            curr = if forward { curr + 1 } else { curr - 1 };
        }
    }
    let len = char_len(lines, curr);
    if forward && curr + 1 == n && len > 0 {
        Some(Target::new(curr, len - 1, MotionKind::Inclusive))
    } else {
        Some(Target::new(curr, 0, MotionKind::Exclusive))
    }
}

/// [count] character searches on the cursor line: the [count]th match of the
/// character, then one short of it for `t`/`T`. `repeat` (`;`/`,`) skips the
/// match a `t`/`T` is already standing next to. Fails unless [count] matches
/// exist. Forward searches are inclusive, backward ones exclusive.
pub(super) fn char_search_target(
    lines: &[String],
    from: Pos,
    search: &CharSearch,
    count: usize,
    repeat: bool,
) -> Option<Target> {
    let chars: Vec<char> = lines.get(from.row)?.chars().collect();
    let col = from.col;
    let forward = matches!(
        search.direction,
        CharSearchDir::ForwardTo | CharSearchDir::ForwardTill
    );
    let till = matches!(
        search.direction,
        CharSearchDir::ForwardTill | CharSearchDir::BackwardTill
    );
    let candidates: Box<dyn Iterator<Item = usize>> = if forward {
        Box::new(col + 1..chars.len())
    } else {
        Box::new((0..col.min(chars.len())).rev())
    };
    let adjacent = |i: usize| if forward { i == col + 1 } else { i + 1 == col };
    let hit = candidates
        .filter(|&i| chars[i] == search.ch)
        .filter(|&i| !(repeat && till && adjacent(i)))
        .nth(count.saturating_sub(1))?;
    let col = match (till, forward) {
        (false, _) => hit,
        (true, true) => hit - 1,
        (true, false) => hit + 1,
    };
    let kind = match search.direction {
        CharSearchDir::ForwardTo | CharSearchDir::ForwardTill => MotionKind::Inclusive,
        _ => MotionKind::Exclusive,
    };
    Some(Target::new(from.row, col, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn word_end_backward_follows_neovim_classes() {
        let buf = lines(&["foo bar", "", "a.b c"]);
        assert_eq!(
            word_end_backward(&buf, Pos::new(0, 4), 1, false),
            Some(Pos::new(0, 2))
        );
        assert_eq!(
            word_end_backward(&buf, Pos::new(2, 0), 1, false),
            Some(Pos::new(1, 0))
        );
        assert_eq!(
            word_end_backward(&buf, Pos::new(2, 2), 1, false),
            Some(Pos::new(2, 1))
        );
        assert_eq!(
            word_end_backward(&buf, Pos::new(2, 2), 1, true),
            Some(Pos::new(1, 0))
        );
        assert_eq!(word_end_backward(&buf, Pos::new(0, 0), 1, false), None);
    }

    #[test]
    fn sentence_and_paragraph_targets() {
        let buf = lines(&["One. Two!) Three?"]);
        assert_eq!(
            sentence_target(&buf, Pos::new(0, 0), 1, true),
            Some(Pos::new(0, 5))
        );
        assert_eq!(
            sentence_target(&buf, Pos::new(0, 0), 2, true),
            Some(Pos::new(0, 11))
        );
        assert_eq!(
            sentence_target(&buf, Pos::new(0, 7), 1, false),
            Some(Pos::new(0, 5))
        );
        assert_eq!(sentence_target(&buf, Pos::new(0, 0), 1, false), None);
        let buf = lines(&["a", "", "bc"]);
        assert_eq!(
            paragraph_target(&buf, 0, 1, true),
            Some(Target::new(1, 0, MotionKind::Exclusive))
        );
        assert_eq!(
            paragraph_target(&buf, 1, 1, true),
            Some(Target::new(2, 1, MotionKind::Inclusive))
        );
        assert_eq!(paragraph_target(&buf, 0, 3, true), None);
        assert_eq!(
            paragraph_target(&buf, 2, 1, false),
            Some(Target::new(1, 0, MotionKind::Exclusive))
        );
    }

    #[test]
    fn char_search_counts_and_repeat_skip() {
        let buf = lines(&["abab"]);
        let search = |direction, ch| CharSearch { direction, ch };
        let f = search(CharSearchDir::ForwardTo, 'b');
        let t = search(CharSearchDir::ForwardTill, 'b');
        let big_f = search(CharSearchDir::BackwardTo, 'a');
        assert_eq!(
            char_search_target(&buf, Pos::new(0, 0), &f, 2, false),
            Some(Target::new(0, 3, MotionKind::Inclusive))
        );
        assert_eq!(
            char_search_target(&buf, Pos::new(0, 0), &t, 2, false),
            Some(Target::new(0, 2, MotionKind::Inclusive))
        );
        // `;` after `t` skips the match it already stands before.
        assert_eq!(
            char_search_target(&buf, Pos::new(0, 0), &t, 1, true),
            Some(Target::new(0, 2, MotionKind::Inclusive))
        );
        assert_eq!(
            char_search_target(&buf, Pos::new(0, 3), &big_f, 1, false),
            Some(Target::new(0, 2, MotionKind::Exclusive))
        );
        assert_eq!(char_search_target(&buf, Pos::new(0, 0), &f, 3, false), None);
    }
}
