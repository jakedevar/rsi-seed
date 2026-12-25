//! Marks (#6585 S11), ported from neovim's `mark.c` (`setmark_pos`,
//! `getmark_buf_fnum`, `mark_adjust_internal`, `mark_col_adjust`) and the
//! mark motions of `normal.c` (`nv_mark`, `nv_gomark`, `nv_cursormark`).
//!
//! - `m{a-z}` sets a mark at the cursor; `m'` / ``m` `` set the previous
//!   context mark; `m[` `m]` `m<` `m>` set those marks.
//! - `'{mark}` goes to the first non-blank of the mark's line (linewise for
//!   an operator); `` `{mark} `` goes to its exact position (exclusive).
//!   Both work in normal, visual and operator-pending mode.
//! - `''` and ``` `` ``` go back to where the last jump started (neovim's
//!   `pcmark`); every jump (`G` `gg` `%` `(` `)` `{` `}` `/` `?` `n` `N` `*`
//!   `#`, the mark motions) leaves the position it started from there.
//! - The marks neovim sets itself: `'[` / `']` (the first and last character
//!   of the text the last operator, put or insert changed or yanked), `'.`
//!   (where the last change was made), `'^` (where insert mode was left) and
//!   `'<` / `'>` (the last visual selection).
//! - Marks follow the text: when lines are inserted or deleted above a mark
//!   it moves with its line; a mark on a deleted line is deleted (`'a`-`'z`)
//!   or moved to the line that took its place (the automatic marks and the
//!   last visual selection, which `gv` uses). A join moves the marks on the
//!   joined lines onto the joined line. As in neovim, text inserted or
//!   deleted inside a line does not move a mark's column.
//!
//! The adjustment works from the buffer itself: the undo history files each
//! change as the rows it replaced (`undo`), and [`sync`] moves the marks for
//! each one. When identical lines make the rows ambiguous, the change is
//! taken to be where the cursor ended up (`dd`, `p` and `o` leave it there).

use super::range::{char_len, first_non_blank};
use super::state::{LastVisual, VimState, VisualMode};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

/// neovim's `MAXCOL`: a linewise mark's column (`']` after `yy`), clamped to
/// the line when it is used. Small enough to add to without overflow.
pub(super) const MAXCOL: usize = usize::MAX / 4;

/// A buffer position (row, column) in characters.
pub(super) type MarkPos = (usize, usize);

/// The marks of one buffer (one surface's text).
#[derive(Debug, Clone, Default)]
pub struct Marks {
    /// `'a`-`'z`.
    named: [Option<MarkPos>; 26],
    /// `''`: where the last jump started (neovim's `w_pcmark`).
    pub(super) pcmark: Option<MarkPos>,
    /// `'.`: where the last change was made (`b_last_change`).
    pub(super) last_change: Option<MarkPos>,
    /// `'[`: the start of the last changed or yanked text (`b_op_start`).
    pub(super) op_start: Option<MarkPos>,
    /// `']`: its end (`b_op_end`).
    pub(super) op_end: Option<MarkPos>,
    /// The automatic marks set since the marks last moved ([`FRESH_START`]
    /// ...): they were set after the change, so it does not move them.
    fresh: u8,
}

const FRESH_START: u8 = 1;
const FRESH_END: u8 = 2;
const FRESH_CHANGE: u8 = 4;
const FRESH_INSERT: u8 = 8;

/// What a `m`, `'` or `` ` `` waits for its mark name to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKey {
    /// `m{a-z}`: set the mark at the cursor.
    Set,
    /// `'{mark}`: to the first non-blank of the mark's line.
    Line,
    /// `` `{mark} ``: to the mark's exact position.
    Exact,
}

/// The rows one change replaced: `before` held rows `start..start +
/// before.len()`, `after` holds them now. `slide` is how many rows the change
/// could also be placed above `start` (identical lines around a pure insert
/// or delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LineShift {
    pub start: usize,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub slide: usize,
    /// Typed in insert mode (a line break there splits the line).
    pub insert: bool,
}

/// A mark name `'` and `` ` `` accept.
pub(super) fn is_jump_name(name: char) -> bool {
    name.is_ascii_lowercase() || matches!(name, '\'' | '`' | '[' | ']' | '<' | '>' | '.' | '^')
}

/// The position of mark `name`, `None` when it is not set.
pub(super) fn mark_pos(state: &VimState, name: char) -> Option<MarkPos> {
    let marks = &state.marks;
    match name {
        'a'..='z' => marks.named[name as usize - 'a' as usize],
        '\'' | '`' => marks.pcmark,
        '[' => marks.op_start,
        ']' => marks.op_end,
        '.' => marks.last_change,
        '^' => state.insert_exit,
        '<' | '>' => {
            let last = state.last_visual?;
            let (first, end) = if last.anchor <= last.cursor {
                (last.anchor, last.cursor)
            } else {
                (last.cursor, last.anchor)
            };
            let (top_left, bottom_right) = (
                (first.0, last.anchor.1.min(last.cursor.1)),
                (end.0, last.anchor.1.max(last.cursor.1)),
            );
            Some(match (name, last.mode) {
                // A block's marks are its corners (#6585 S12).
                ('<', VisualMode::Block) => top_left,
                (_, VisualMode::Block) if last.to_eol => (end.0, MAXCOL),
                (_, VisualMode::Block) => bottom_right,
                ('<', VisualMode::Line) => (first.0, 0),
                ('<', _) => first,
                (_, VisualMode::Line) => (end.0, MAXCOL),
                _ if last.to_eol => (end.0, MAXCOL),
                _ => end,
            })
        }
        _ => None,
    }
}

/// The row of mark `name` for an ex range (`:'a,'bs/x/y/`).
pub(super) fn mark_row(state: &VimState, name: char) -> Option<usize> {
    mark_pos(state, name).map(|(row, _)| row)
}

/// `m{name}` at `pos`: false for a name `m` does not accept.
pub(super) fn set_mark(state: &mut VimState, name: char, pos: MarkPos) -> bool {
    let marks = &mut state.marks;
    match name {
        'a'..='z' => marks.named[name as usize - 'a' as usize] = Some(pos),
        '\'' | '`' => marks.pcmark = Some(pos),
        '[' => marks.op_start = Some(pos),
        ']' => marks.op_end = Some(pos),
        '<' | '>' => {
            // neovim moves that end of the last selection (a charwise one
            // when there was none).
            let mut last = state.last_visual.unwrap_or(LastVisual {
                mode: VisualMode::Char,
                anchor: pos,
                cursor: pos,
                to_eol: false,
            });
            let anchor_first = last.anchor <= last.cursor;
            if (name == '<') == anchor_first {
                last.anchor = pos;
            } else {
                last.cursor = pos;
            }
            state.last_visual = Some(last);
        }
        _ => return false,
    }
    true
}

/// Delete mark `name` (`:delmarks`).
pub(super) fn delete_mark(state: &mut VimState, name: char) {
    let marks = &mut state.marks;
    match name {
        'a'..='z' => marks.named[name as usize - 'a' as usize] = None,
        '[' => marks.op_start = None,
        ']' => marks.op_end = None,
        '.' => marks.last_change = None,
        '^' => state.insert_exit = None,
        '<' | '>' => state.last_visual = None,
        '\'' | '`' => marks.pcmark = None,
        _ => {}
    }
}

/// A jump starts at `from` (neovim's `setpcmark`).
pub(super) fn set_pcmark(state: &mut VimState, from: MarkPos) {
    state.marks.pcmark = Some(from);
}

/// An operator, put or insert changed (or yanked) `start..=end`: the `'[`
/// and `']` marks, and `'.` at the start.
pub(super) fn set_changed(state: &mut VimState, start: MarkPos, end: MarkPos) {
    set_yanked(state, start, end);
    set_last_change(state, start);
}

/// A yank of `start..=end`: `'[` and `']` only.
pub(super) fn set_yanked(state: &mut VimState, start: MarkPos, end: MarkPos) {
    state.marks.op_start = Some(start);
    state.marks.op_end = Some(end);
    state.marks.fresh |= FRESH_START | FRESH_END;
}

/// Where the last change was made (`'.`), when it is not the `'[` mark.
pub(super) fn set_last_change(state: &mut VimState, pos: MarkPos) {
    state.marks.last_change = Some(pos);
    state.marks.fresh |= FRESH_CHANGE;
}

/// Insert mode was left at `pos` (`'^`).
pub(super) fn set_insert_exit(state: &mut VimState, pos: MarkPos) {
    state.insert_exit = Some(pos);
    state.marks.fresh |= FRESH_INSERT;
}

/// Clamp a mark to the buffer for a jump: `None` when its line is gone
/// (neovim's E19). The column stays where it is for an operator; the
/// caller clamps a cursor.
pub(super) fn checked(lines: &[String], pos: MarkPos) -> Option<MarkPos> {
    (pos.0 < lines.len()).then(|| (pos.0, pos.1.min(char_len(lines, pos.0))))
}

/// The first non-blank of `row` (where `'{mark}` lands).
pub(super) fn line_target(lines: &[String], row: usize) -> usize {
    first_non_blank(&lines[row]).min(char_len(lines, row).saturating_sub(1))
}

/// Move every mark for the changes the undo history filed since the last
/// call. Each command and each insert session ends with this.
pub(super) fn sync(textarea: &TextArea<'static>, state: &mut VimState) {
    let shifts = state.undo.take_shifts();
    let hint = textarea.cursor_pos().0;
    for shift in &shifts {
        adjust(state, shift, hint);
    }
    state.marks.fresh = 0;
}

/// Where a mark on `row` (column `col`) is after one change; `None` when its
/// line was deleted. A `nodel` mark (the automatic marks, the last visual
/// selection, neovim's `one_adjust_nodel`) moves to the line that took the
/// deleted line's place instead.
type Mapper<'a> = dyn Fn(MarkPos, bool) -> Option<MarkPos> + 'a;

fn adjust(state: &mut VimState, shift: &LineShift, hint: usize) {
    let m = shift.before.len();
    let n = shift.after.len();
    if m == n {
        // Lines changed in place: marks keep their line and column.
        return;
    }
    // A pure insert or delete among identical lines: place it where the
    // cursor is, as far up as the lines allow.
    let mut start = shift.start;
    if (m == 0 || n == 0) && shift.slide > 0 {
        start = hint.clamp(shift.start - shift.slide, shift.start);
    }
    // New lines with the cursor below them were split off the line they
    // were typed in (`i<CR>` in column 0): that line's marks stay on it, as
    // neovim's `open_line` leaves them. Lines opened above (`O`, `P`) have
    // the cursor on them and push the marks down.
    if m == 0 && shift.insert && hint >= start + n {
        start += 1;
    }
    let joined = (n == 1 && m >= 2)
        .then(|| join_starts(&shift.before, &shift.after[0]))
        .flatten();
    let map = |(row, col): MarkPos, nodel: bool| -> Option<MarkPos> {
        if row < start {
            return Some((row, col));
        }
        if row >= start + m {
            return Some(((row + n).saturating_sub(m), col));
        }
        let i = row - start;
        if n == 0 {
            return nodel.then_some((start, col));
        }
        if i == 0 {
            return Some((row, col));
        }
        if let Some(starts) = &joined {
            // The marks of a joined line move onto the joined line.
            let (at, lead) = starts[i];
            let col = if col < lead {
                at.saturating_sub(1)
            } else {
                at + (col - lead)
            };
            return Some((start, col));
        }
        if i == m - 1 {
            // The last line's tail ends the last new line.
            let old_len = char_len(&shift.before, i);
            let new_len = char_len(&shift.after, n - 1);
            let col = (col + new_len).saturating_sub(old_len);
            return Some((start + n - 1, col));
        }
        if i < n - 1 {
            return Some((row, col));
        }
        nodel.then_some((start + n - 1, col))
    };
    apply(state, &map);
}

fn apply(state: &mut VimState, map: &Mapper<'_>) {
    let marks = &mut state.marks;
    for slot in &mut marks.named {
        *slot = slot.and_then(|pos| map(pos, false));
    }
    marks.pcmark = marks.pcmark.and_then(|pos| map(pos, true));
    let fresh = marks.fresh;
    for (slot, bit) in [
        (&mut marks.last_change, FRESH_CHANGE),
        (&mut marks.op_start, FRESH_START),
        (&mut marks.op_end, FRESH_END),
        (&mut state.insert_exit, FRESH_INSERT),
    ] {
        if fresh & bit == 0 {
            *slot = slot.and_then(|pos| map(pos, true));
        }
    }
    if let Some(last) = state.last_visual.as_mut() {
        if let (Some(anchor), Some(cursor)) = (map(last.anchor, true), map(last.cursor, true)) {
            last.anchor = anchor;
            last.cursor = cursor;
        }
    }
}

/// When `new` is the lines of `before` joined (`J` or `gJ`), where each
/// joined line's text starts in it and how much leading white space the
/// join removed from that line (neovim's `mark_col_adjust` in `do_join`).
/// Entry 0 is the first line. `None` when `new` is not such a join.
fn join_starts(before: &[String], new: &str) -> Option<Vec<(usize, usize)>> {
    let new: Vec<char> = new.chars().collect();
    let mut starts = vec![(0, 0); before.len()];
    let mut end = new.len();
    for i in (1..before.len()).rev() {
        let full: Vec<char> = before[i].chars().collect();
        let lead = full.iter().take_while(|c| c.is_whitespace()).count();
        let ends_with =
            |part: &[char], end: usize| part.len() <= end && new[end - part.len()..end] == *part;
        let (at, removed) = if ends_with(&full, end) {
            (end - full.len(), 0)
        } else if ends_with(&full[lead..], end) {
            (end - (full.len() - lead), lead)
        } else {
            return None;
        };
        starts[i] = (at, removed);
        end = at;
        // The space `J` put between the lines.
        if end > 0 && new[end - 1] == ' ' {
            let prev: Vec<char> = before[i - 1].chars().collect();
            let keeps_space =
                prev.last() == Some(&' ') || (i - 1 > 0 && prev.iter().all(|c| c.is_whitespace()));
            if !keeps_space {
                end -= 1;
            }
        }
    }
    let first: Vec<char> = before[0].chars().collect();
    (new[..end] == *first).then_some(starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    fn shift(start: usize, before: &str, after: &str) -> LineShift {
        let split = |t: &str| {
            if t.is_empty() { Vec::new() } else { lines(t) }
        };
        LineShift {
            start,
            before: split(before),
            after: split(after),
            slide: 0,
            insert: false,
        }
    }

    #[test]
    fn deleted_lines_delete_named_marks_and_move_the_automatic_ones() {
        let mut state = VimState::default();
        set_mark(&mut state, 'a', (1, 2));
        set_mark(&mut state, 'b', (3, 1));
        set_changed(&mut state, (1, 0), (1, 0));
        adjust(&mut state, &shift(1, "xyz", ""), 1);
        assert_eq!(mark_pos(&state, 'a'), None);
        assert_eq!(mark_pos(&state, 'b'), Some((2, 1)));
        assert_eq!(mark_pos(&state, '['), Some((1, 0)));
        // Inserted lines push the marks below them down.
        adjust(&mut state, &shift(0, "", "n1\nn2"), 0);
        assert_eq!(mark_pos(&state, 'b'), Some((4, 1)));
        // A change in place keeps line and column.
        adjust(&mut state, &shift(4, "abc", "XYZW"), 4);
        assert_eq!(mark_pos(&state, 'b'), Some((4, 1)));
    }

    #[test]
    fn joins_move_the_marks_of_joined_lines_onto_the_join() {
        assert_eq!(
            join_starts(&lines("abc\n  def"), "abc def"),
            Some(vec![(0, 0), (4, 2)])
        );
        assert_eq!(
            join_starts(&lines("abc\ndef\nghi"), "abc def ghi"),
            Some(vec![(0, 0), (4, 0), (8, 0)])
        );
        assert_eq!(
            join_starts(&lines("abc\n  def"), "abc  def"),
            Some(vec![(0, 0), (3, 0)])
        );
        assert_eq!(join_starts(&lines("abc\ndef"), "zzz"), None);
        let mut state = VimState::default();
        set_mark(&mut state, 'a', (1, 4));
        set_mark(&mut state, 'b', (1, 1));
        adjust(&mut state, &shift(0, "abc\n  def", "abc def"), 0);
        assert_eq!(mark_pos(&state, 'a'), Some((0, 6)));
        assert_eq!(mark_pos(&state, 'b'), Some((0, 3)));
    }

    #[test]
    fn ambiguous_deletes_follow_the_cursor_and_names_are_checked() {
        let mut state = VimState::default();
        set_mark(&mut state, 'a', (2, 0));
        let mut s = shift(2, "a", "");
        s.slide = 2;
        adjust(&mut state, &s, 1);
        assert_eq!(mark_pos(&state, 'a'), Some((1, 0)));
        assert!(!set_mark(&mut state, 'A', (0, 0)));
        assert!(is_jump_name('^') && is_jump_name('z') && !is_jump_name('A'));
        set_mark(&mut state, '<', (3, 1));
        set_mark(&mut state, '>', (5, 2));
        assert_eq!(mark_pos(&state, '<'), Some((3, 1)));
        assert_eq!(mark_pos(&state, '>'), Some((5, 2)));
        assert_eq!(checked(&lines("ab"), (0, MAXCOL)), Some((0, 2)));
        assert_eq!(checked(&lines("ab"), (1, 0)), None);
        delete_mark(&mut state, 'a');
        assert_eq!(mark_pos(&state, 'a'), None);
    }
}
