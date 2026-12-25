//! Motion half of the Motion/Range kernel (#6585 S2).
//!
//! [`Motion`] names every motion the engine knows; [`eval`] resolves one to a
//! [`Target`] without editing. Normal mode moves the cursor to the target
//! ([`run_normal_motion`]); operator-pending mode hands the target to
//! [`super::range`] ([`run_operator_motion`]), so `d`, `c` and `y` accept every
//! motion, with counts.

use super::edit_ops::{is_case_op, is_edit_op};
use super::marks;
use super::motions::{
    clamp_word_cursor, compute_visual_lines, find_current_visual_line, find_matching_bracket_pos,
    is_bracket, move_cursor_to, move_vertical_with_curswant, move_word,
};
use super::objects::{ObjSpan, select_object};
use super::range::{
    MotionKind, OpRange, Pos, Target, apply_op, apply_op_reg, cancel_operator, char_len,
    first_non_blank, range_for,
};
use super::state::{CharSearch, VimAction, VimState};
use super::targets;
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::{CursorMove, TextArea};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Motion {
    /// `h`
    Left,
    /// `l`
    Right,
    /// `j` (linewise for operators)
    Down,
    /// `k` (linewise for operators)
    Up,
    /// `w` / `W` (bool: WORD)
    WordForward(bool),
    /// `b` / `B`
    WordBackward(bool),
    /// `e` / `E`
    WordEnd(bool),
    /// `ge` / `gE`
    WordEndBackward(bool),
    /// `0`
    LineStart,
    /// `^`
    FirstNonBlank,
    /// `$`
    LineEnd,
    /// `_`
    FirstNonBlankLine,
    /// `|`
    Column,
    /// `G`
    GotoLine,
    /// `gg`
    GotoFirstLine,
    /// `}`
    ParagraphForward,
    /// `{`
    ParagraphBackward,
    /// `)`
    SentenceForward,
    /// `(`
    SentenceBackward,
    /// `%` (with a count: to that percentage of the buffer)
    MatchPair,
    /// `f` / `t` / `F` / `T` with its target character
    CharSearch(CharSearch),
    /// `;` (false) / `,` (true: reversed)
    RepeatCharSearch(bool),
    /// `'{mark}` (`line`: linewise, to the first non-blank) or `` `{mark} ``
    /// (exclusive, to the exact position) (#6585 S11)
    Mark { name: char, line: bool },
}

/// The motion a single key names in normal or operator-pending mode.
/// Prefixed motions (`gg`, `ge`, `f{char}`) are resolved by their callers.
pub(super) fn motion_for_key(key: KeyEvent) -> Option<Motion> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    let KeyCode::Char(ch) = key.code else {
        return None;
    };
    Some(match ch {
        'h' => Motion::Left,
        'l' => Motion::Right,
        'j' => Motion::Down,
        'k' => Motion::Up,
        'w' | 'W' => Motion::WordForward(ch == 'W'),
        'b' | 'B' => Motion::WordBackward(ch == 'B'),
        'e' | 'E' => Motion::WordEnd(ch == 'E'),
        '0' => Motion::LineStart,
        '^' => Motion::FirstNonBlank,
        '$' => Motion::LineEnd,
        '_' => Motion::FirstNonBlankLine,
        '|' => Motion::Column,
        'G' => Motion::GotoLine,
        '}' => Motion::ParagraphForward,
        '{' => Motion::ParagraphBackward,
        ')' => Motion::SentenceForward,
        '(' => Motion::SentenceBackward,
        '%' => Motion::MatchPair,
        ';' => Motion::RepeatCharSearch(false),
        ',' => Motion::RepeatCharSearch(true),
        _ => return None,
    })
}

/// Combine a count typed before an operator with one typed after it
/// (`2d3w` deletes six words). `None` when neither was typed.
pub(super) fn combine_counts(before: Option<usize>, after: Option<usize>) -> Option<usize> {
    match (before, after) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(1).saturating_mul(b.unwrap_or(1))),
    }
}

fn cursor_pos(textarea: &TextArea<'static>) -> Pos {
    let (row, col) = textarea.cursor_pos();
    Pos::new(row, col)
}

/// Run a cursor-moving closure and report where it lands, then put the
/// cursor back. Used for the library-backed word motions.
fn probe(textarea: &mut TextArea<'static>, f: impl FnOnce(&mut TextArea<'static>)) -> Pos {
    let from = cursor_pos(textarea);
    f(textarea);
    let to = cursor_pos(textarea);
    move_cursor_to(textarea, from.row, from.col);
    to
}

/// Row `count - 1` lines below `row`, clamped to the buffer; `None` when a
/// count asks to move down from the last line.
fn rows_down(lines: &[String], row: usize, count: usize) -> Option<usize> {
    let last = lines.len().saturating_sub(1);
    if count > 1 && row >= last {
        return None;
    }
    Some((row + count - 1).min(last))
}

/// `w` / `W` as an operator target (`:h word`, the `dw` special cases).
fn operator_word_forward(
    textarea: &mut TextArea<'static>,
    op: char,
    count: usize,
    big: bool,
) -> Pos {
    let lines: Vec<String> = textarea.lines().to_vec();
    let from = cursor_pos(textarea);
    let on_non_blank = lines[from.row]
        .chars()
        .nth(from.col)
        .is_some_and(|ch| !ch.is_whitespace());
    if op == 'c' && on_non_blank {
        // `cw` / `cW` on a non-blank change to the end of the word, like `ce`
        // (`:h cw`), even on a one-character word.
        return probe(textarea, |ta| {
            if big {
                let at_end = lines[from.row]
                    .chars()
                    .nth(from.col + 1)
                    .is_none_or(|ch| ch.is_whitespace());
                move_word(ta, CursorMove::WordEnd, count - usize::from(at_end), true);
            } else {
                if let Some(ObjSpan::Chars { end, .. }) =
                    select_object(&lines, from, 'w', true, 1, None)
                {
                    move_cursor_to(ta, end.row, end.col);
                }
                for _ in 1..count {
                    ta.move_data_cursor(CursorMove::WordEnd);
                }
            }
            let (row, col) = ta.cursor_pos();
            if col < ta.lines()[row].chars().count() {
                ta.move_data_cursor(CursorMove::Forward);
            }
        });
    }
    probe(textarea, |ta| {
        for step in 0..count {
            let (row, col) = ta.cursor_pos();
            move_word(ta, CursorMove::WordForward, 1, big);
            if step + 1 == count && ta.cursor_pos().0 > row {
                // The last word moved over ends its line: the operator stops
                // at that line end, not in the next line (`:h word`). From an
                // empty line or a line end it stops at the next line's start.
                let len = ta.lines()[row].chars().count();
                if col < len {
                    move_cursor_to(ta, row, len);
                } else {
                    move_cursor_to(ta, row + 1, 0);
                }
            }
        }
    })
}

/// Resolve `motion` from the cursor. `op` is the pending operator, if any;
/// `raw_count` is `None` when no count was typed.
pub(super) fn eval(
    textarea: &mut TextArea<'static>,
    state: &VimState,
    motion: Motion,
    raw_count: Option<usize>,
    op: Option<char>,
) -> Option<Target> {
    use MotionKind::{Exclusive, Inclusive, Linewise};
    let count = raw_count.unwrap_or(1).max(1);
    let from = cursor_pos(textarea);
    let lines: Vec<String> = textarea.lines().to_vec();
    let n = lines.len();
    let len = char_len(&lines, from.row);
    // `G` and `gg` go to the wanted column (curswant), not the current one.
    let want_col = state.desired_col.unwrap_or(from.col);
    let target = match motion {
        Motion::Left => {
            if from.col == 0 {
                return None;
            }
            Target::new(from.row, from.col.saturating_sub(count), Exclusive)
        }
        Motion::Right => {
            let limit = if op.is_some() {
                len
            } else {
                len.saturating_sub(1)
            };
            Target::new(from.row, (from.col + count).min(limit), Exclusive)
        }
        Motion::Down => {
            if from.row + 1 >= n {
                return None;
            }
            Target::new((from.row + count).min(n - 1), from.col, Linewise)
        }
        Motion::Up => {
            if from.row == 0 {
                return None;
            }
            Target::new(from.row.saturating_sub(count), from.col, Linewise)
        }
        Motion::WordForward(big) => {
            let pos = match op {
                Some(op) => operator_word_forward(textarea, op, count, big),
                None => probe(textarea, |ta| {
                    move_word(ta, CursorMove::WordForward, count, big);
                    if big {
                        clamp_word_cursor(ta);
                    }
                }),
            };
            Target {
                pos,
                kind: Exclusive,
            }
        }
        Motion::WordBackward(big) => Target {
            pos: probe(textarea, |ta| {
                move_word(ta, CursorMove::WordBack, count, big)
            }),
            kind: Exclusive,
        },
        Motion::WordEnd(big) => Target {
            pos: probe(textarea, |ta| {
                move_word(ta, CursorMove::WordEnd, count, big)
            }),
            kind: Inclusive,
        },
        Motion::WordEndBackward(big) => Target {
            pos: targets::word_end_backward(&lines, from, count, big)?,
            kind: Inclusive,
        },
        Motion::LineStart => Target::new(from.row, 0, Exclusive),
        Motion::FirstNonBlank => {
            Target::new(from.row, first_non_blank(&lines[from.row]), Exclusive)
        }
        Motion::LineEnd => {
            let row = rows_down(&lines, from.row, count)?;
            Target::new(row, char_len(&lines, row).saturating_sub(1), Inclusive)
        }
        Motion::FirstNonBlankLine => {
            let row = rows_down(&lines, from.row, count)?;
            Target::new(row, first_non_blank(&lines[row]), Linewise)
        }
        Motion::Column => Target::new(from.row, (count - 1).min(len), Exclusive),
        Motion::GotoLine => {
            let row = raw_count.map_or(n - 1, |c| c.max(1) - 1).min(n - 1);
            Target::new(row, want_col, Linewise)
        }
        Motion::GotoFirstLine => Target::new((count - 1).min(n - 1), want_col, Linewise),
        Motion::ParagraphForward => targets::paragraph_target(&lines, from.row, count, true)?,
        Motion::ParagraphBackward => targets::paragraph_target(&lines, from.row, count, false)?,
        Motion::SentenceForward => Target {
            pos: targets::sentence_target(&lines, from, count, true)?,
            kind: Exclusive,
        },
        Motion::SentenceBackward => Target {
            pos: targets::sentence_target(&lines, from, count, false)?,
            kind: Exclusive,
        },
        Motion::MatchPair => match raw_count {
            Some(percent) => {
                if percent > 100 {
                    return None;
                }
                let row = (percent * n).div_ceil(100).max(1) - 1;
                Target::new(row.min(n - 1), from.col, Linewise)
            }
            None => {
                // The first bracket under or after the cursor on this line.
                let chars: Vec<char> = lines[from.row].chars().collect();
                let start = from.col.min(chars.len().saturating_sub(1));
                let at = (start..chars.len()).find(|&i| is_bracket(chars[i]))?;
                let (row, col) = find_matching_bracket_pos(&lines, from.row, at)?;
                Target::new(row, col, Inclusive)
            }
        },
        Motion::CharSearch(search) => {
            targets::char_search_target(&lines, from, &search, count, false)?
        }
        Motion::Mark { name, line } => {
            let (row, col) = marks::checked(&lines, marks::mark_pos(state, name)?)?;
            if line {
                Target::new(row, marks::line_target(&lines, row), Linewise)
            } else {
                Target::new(row, col, Exclusive)
            }
        }
        Motion::RepeatCharSearch(reverse) => {
            let last = state.last_char_search?;
            let search = if reverse {
                CharSearch {
                    direction: last.direction.reverse(),
                    ch: last.ch,
                }
            } else {
                last
            };
            targets::char_search_target(&lines, from, &search, count, true)?
        }
    };
    Some(target)
}

/// neovim's jump motions (`:h jump-motions`): they leave the position they
/// started from in the `''` mark (#6585 S11). The search motions set it in
/// `search::apply_search`.
pub(super) fn is_jump(motion: Motion) -> bool {
    matches!(
        motion,
        Motion::GotoLine
            | Motion::GotoFirstLine
            | Motion::ParagraphForward
            | Motion::ParagraphBackward
            | Motion::SentenceForward
            | Motion::SentenceBackward
            | Motion::MatchPair
            | Motion::Mark { .. }
    )
}

/// Motions that fail (beep) when they cannot move: `l` at the line end, `w`
/// on the buffer's last character, `b` at its start.
pub(super) fn fails_in_place(motion: Motion) -> bool {
    matches!(
        motion,
        Motion::Right
            | Motion::WordForward(_)
            | Motion::WordBackward(_)
            | Motion::WordEnd(_)
            | Motion::WordEndBackward(_)
    )
}

/// Whether `j` (`down`) or `k` cannot move from `from`: the cursor is on the
/// buffer's last (first) row, counting wrapped visual rows when the surface
/// wraps.
fn at_vertical_edge(
    textarea: &TextArea<'static>,
    from: (usize, usize),
    wrap_width: Option<usize>,
    down: bool,
) -> bool {
    let lines = textarea.lines();
    match wrap_width.filter(|&w| w > 0) {
        Some(width) => {
            let rows = compute_visual_lines(lines, width);
            let idx = find_current_visual_line(&rows, from.0, from.1);
            if down {
                idx + 1 >= rows.len()
            } else {
                idx == 0
            }
        }
        None => {
            if down {
                from.0 + 1 >= lines.len()
            } else {
                from.0 == 0
            }
        }
    }
}

/// Move the cursor by `motion` in normal (or visual) mode.
pub(super) fn run_normal_motion(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    motion: Motion,
    raw_count: Option<usize>,
    wrap_width: Option<usize>,
) -> VimAction {
    let count = raw_count.unwrap_or(1).max(1) as isize;
    let from = textarea.cursor_pos();
    match motion {
        // j/k keep the wanted column and follow wrapped rows. On the last
        // (first) visual row they fail, which stops a macro (#6585 S11);
        // a long wrapped line still moves row by row (#6721).
        Motion::Down | Motion::Up => {
            let down = motion == Motion::Down;
            if at_vertical_edge(textarea, from, wrap_width, down) {
                state.beep();
                return VimAction::Consumed;
            }
            let step = if down { count } else { -count };
            move_vertical_with_curswant(textarea, state, step, wrap_width, false);
            return VimAction::Consumed;
        }
        _ => {}
    }
    match eval(textarea, state, motion, raw_count, None) {
        Some(target) => {
            let len = char_len(textarea.lines(), target.pos.row);
            let to = (target.pos.row, target.pos.col.min(len.saturating_sub(1)));
            if to == from && fails_in_place(motion) {
                state.beep();
            }
            if is_jump(motion) {
                marks::set_pcmark(state, from);
            }
            move_cursor_to(textarea, to.0, to.1);
        }
        None => state.beep(),
    }
    // `$` keeps the cursor at line ends for later j/k; `G` and `gg` keep the
    // wanted column (neovim's 'nostartofline'); others reset it.
    if !matches!(motion, Motion::GotoLine | Motion::GotoFirstLine) {
        state.desired_col = (motion == Motion::LineEnd).then_some(usize::MAX);
    }
    VimAction::Consumed
}

/// Apply `op` over `motion` from the cursor; a failed motion cancels it.
pub(super) fn run_operator_motion(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    motion: Motion,
    raw_count: Option<usize>,
) -> VimAction {
    let from = cursor_pos(textarea);
    let Some(target) = eval(textarea, state, motion, raw_count, Some(op)) else {
        // neovim's `dh` in column 0 does nothing without a beep; every other
        // failed motion beeps (and stops a macro).
        if motion != Motion::Left {
            state.beep();
        }
        return cancel_operator(textarea, state);
    };
    if is_jump(motion) {
        marks::set_pcmark(state, (from.row, from.col));
    }
    state.desired_col = None;
    let range = range_for(textarea.lines(), from, target);
    // Neovim files deletes over these motions in "1 even within one line.
    let reg_one = matches!(
        motion,
        Motion::ParagraphForward
            | Motion::ParagraphBackward
            | Motion::SentenceForward
            | Motion::SentenceBackward
    ) || (motion == Motion::MatchPair && raw_count.is_none());
    apply_op_reg(textarea, state, op, range, from.col, reg_one)
}

/// `dd` / `cc` / `yy` and `S`: [count] whole lines from the cursor.
pub(super) fn run_line_operator(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    raw_count: Option<usize>,
) -> VimAction {
    let from = cursor_pos(textarea);
    let count = raw_count.unwrap_or(1).max(1);
    let n = textarea.lines().len();
    let mut col = from.col;
    if is_edit_op(op) {
        // `nv_lineop`: a count cannot go down from the last line, and the
        // case operators start at the first non-blank (`guu`, `g~~`).
        if count > 1 && from.row + 1 >= n {
            return cancel_operator(textarea, state);
        }
        if is_case_op(op) {
            col = first_non_blank(&textarea.lines()[from.row]);
        }
    }
    let last = (from.row + count - 1).min(n.saturating_sub(1));
    state.desired_col = None;
    let range = OpRange::Lines {
        first: from.row,
        last,
        adjusted: false,
    };
    apply_op(textarea, state, op, range, col)
}

#[cfg(test)]
mod tests {
    use super::super::tests::drive;
    use super::*;

    #[test]
    fn counts_multiply_and_modified_keys_are_not_motions() {
        assert_eq!(combine_counts(None, None), None);
        assert_eq!(combine_counts(Some(2), Some(3)), Some(6));
        assert_eq!(combine_counts(Some(2), None), Some(2));
        assert_eq!(combine_counts(None, Some(4)), Some(4));
        let plain = KeyEvent::new(KeyCode::Char('E'), KeyModifiers::SHIFT);
        assert_eq!(motion_for_key(plain), Some(Motion::WordEnd(true)));
        let ctrl = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(motion_for_key(ctrl), None);
        let alt = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT);
        assert_eq!(motion_for_key(alt), None);
    }

    #[test]
    fn failed_motions_abort_the_operator() {
        // dj on the last line, d3$ past the end and cfz without a match.
        for (text, start, keys) in [
            ("a\nb", (1, 0), "dj"),
            ("ab", (0, 0), "d3$"),
            ("foo", (0, 0), "cfz"),
        ] {
            let (after, cursor, action, _) = drive(text, start, keys, None);
            assert_eq!(after, text, "{keys}");
            assert_eq!(cursor, start, "{keys}");
            assert_eq!(action, VimAction::Consumed, "{keys}");
        }
    }
}
