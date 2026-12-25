//! The visual selection (#6585 S9), as neovim keeps it with its default
//! 'selection=inclusive':
//!
//! - A charwise selection takes both ends. The anchor lives in
//!   `VimState::visual_anchor`, the other end is the textarea cursor; the
//!   textarea's own selection (which stops before the cursor) is not used.
//! - The cursor may stand one past a line's last character (`l`, `j`, `$`
//!   reach it); a selection that ends there takes that line's break.
//!   Leaving visual mode steps the cursor back onto a character.
//! - Leaving keeps the selection for `gv` and the `'<` `'>` marks; an
//!   operator also keeps its size for `1v` (`resel_VIsual_*`).

use super::motions::move_cursor_to;
use super::range::{OpRange, Pos, char_len, chars_between};
use super::state::{LastVisual, Resel, VimState, VisualMode};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

fn pos((row, col): (usize, usize)) -> Pos {
    Pos::new(row, col)
}

/// The mode, anchor and cursor of the active selection.
fn ends(textarea: &TextArea<'_>, state: &VimState) -> Option<(VisualMode, Pos, Pos)> {
    let mode = state.visual?;
    let cursor = textarea.cursor_pos();
    let anchor = state.visual_anchor.unwrap_or(cursor);
    Some((mode, pos(anchor), pos(cursor)))
}

/// Whether `$` set the wanted column, so the selection runs to line ends.
fn to_eol(state: &VimState) -> bool {
    state.desired_col == Some(usize::MAX)
}

/// The range between two selection ends: whole lines for `V`; for `v` both
/// ends, the later one up to its line break when it stands past the end.
pub(super) fn range_between(lines: &[String], mode: VisualMode, a: Pos, b: Pos) -> OpRange {
    let (first, last) = if a <= b { (a, b) } else { (b, a) };
    match mode {
        // A block acts on its own columns (`visual_block`); as a range it
        // stands for its lines (`J`, `:`).
        VisualMode::Line | VisualMode::Block => OpRange::Lines {
            first: first.row,
            last: last.row,
            adjusted: false,
        },
        VisualMode::Char => {
            let len = char_len(lines, last.row);
            let end = if last.col < len {
                Pos::new(last.row, last.col + 1)
            } else if last.row + 1 < lines.len() {
                Pos::new(last.row + 1, 0)
            } else {
                Pos::new(last.row, len)
            };
            let start = Pos::new(first.row, first.col.min(char_len(lines, first.row)));
            OpRange::Chars { start, end }
        }
    }
}

/// The active selection as an operator range.
pub(super) fn visual_range(textarea: &TextArea<'_>, state: &VimState) -> Option<OpRange> {
    let (mode, anchor, cursor) = ends(textarea, state)?;
    Some(range_between(textarea.lines(), mode, anchor, cursor))
}

/// A selection as a renderer draws it, inclusive at both ends: `start` and
/// `end` in reading order, a column one past a line's end standing for its
/// line break. A block (#6585 S12) covers `block` columns on every row from
/// `start` to `end` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderSelection {
    pub start: (usize, usize),
    pub end: (usize, usize),
    /// Blockwise: the first and last selected column of every row
    /// (`usize::MAX` after `$`).
    pub block: Option<(usize, usize)>,
}

impl RenderSelection {
    /// A charwise span from `start` to `end`, in either order.
    #[must_use]
    pub fn span(a: (usize, usize), b: (usize, usize)) -> Self {
        Self {
            start: a.min(b),
            end: a.max(b),
            block: None,
        }
    }

    /// The selected columns `from..to` of `row` (`to` may be `usize::MAX`),
    /// or `None` when the row is not selected.
    #[must_use]
    pub fn row_cols(&self, row: usize) -> Option<(usize, usize)> {
        if row < self.start.0 || row > self.end.0 {
            return None;
        }
        let (from, to) = match self.block {
            Some((left, right)) => (left, right.saturating_add(1)),
            None => (
                if row == self.start.0 { self.start.1 } else { 0 },
                if row == self.end.0 {
                    self.end.1 + 1
                } else {
                    usize::MAX
                },
            ),
        };
        (from < to).then_some((from, to))
    }

    /// Whether the character at `row`, `col` is selected.
    #[must_use]
    pub fn contains(&self, row: usize, col: usize) -> bool {
        self.row_cols(row)
            .is_some_and(|(from, to)| col >= from && col < to)
    }
}

impl From<((usize, usize), (usize, usize))> for RenderSelection {
    fn from((a, b): ((usize, usize), (usize, usize))) -> Self {
        Self::span(a, b)
    }
}

/// The selection as a renderer draws it ([`RenderSelection`]); `V` covers
/// whole lines. `None` outside visual mode.
#[must_use]
pub fn visual_selection(textarea: &TextArea<'_>, state: &VimState) -> Option<RenderSelection> {
    let (mode, anchor, cursor) = ends(textarea, state)?;
    let (first, last) = if anchor <= cursor {
        (anchor, cursor)
    } else {
        (cursor, anchor)
    };
    let lines = textarea.lines();
    let clamp = |p: Pos| (p.row, p.col.min(char_len(lines, p.row)));
    Some(match mode {
        VisualMode::Char => RenderSelection::span(clamp(first), clamp(last)),
        VisualMode::Line => {
            RenderSelection::span((first.row, 0), (last.row, char_len(lines, last.row)))
        }
        VisualMode::Block => {
            let b = super::visual_block::Block::between(
                (anchor.row, anchor.col),
                (cursor.row, cursor.col),
                to_eol(state),
            );
            RenderSelection {
                start: (b.top, b.left),
                end: (b.bottom, b.right),
                block: Some((b.left, b.right)),
            }
        }
    })
}

/// Step a normal-mode cursor back onto a character.
fn clamp_cursor(textarea: &mut TextArea<'static>) {
    let (row, col) = textarea.cursor_pos();
    let len = char_len(textarea.lines(), row);
    if len > 0 && col >= len {
        move_cursor_to(textarea, row, len - 1);
    }
}

/// Remember the active selection for `gv` and the marks.
fn save_last(textarea: &TextArea<'_>, state: &mut VimState) {
    if let Some((mode, anchor, cursor)) = ends(textarea, state) {
        state.last_visual = Some(LastVisual {
            mode,
            anchor: (anchor.row, anchor.col),
            cursor: (cursor.row, cursor.col),
            to_eol: to_eol(state),
        });
    }
}

/// Start visual `mode` at the cursor (`v`, `V`). With a count, select
/// [count] times the size of the last visual operation (`1v`); with no
/// operation yet, select [count] characters or lines (`3v`, `3V`).
pub(super) fn enter_visual(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    mode: VisualMode,
    raw_count: Option<usize>,
) {
    textarea.cancel_selection();
    let (row, col) = textarea.cursor_pos();
    state.visual_anchor = Some((row, col));
    let lines = textarea.lines();
    let last_row = lines.len().saturating_sub(1);
    let Some(count) = raw_count.filter(|&c| c > 0) else {
        state.visual = Some(mode);
        return;
    };
    let Some(resel) = state.resel else {
        state.visual = Some(mode);
        let (row, col) = match mode {
            VisualMode::Char | VisualMode::Block => {
                (row, (col + count - 1).min(char_len(lines, row)))
            }
            VisualMode::Line => ((row + count - 1).min(last_row), col),
        };
        move_cursor_to(textarea, row, col);
        return;
    };
    state.visual = Some(resel.mode);
    let row = if resel.lines > 1 {
        (row + resel.lines * count - 1).min(last_row)
    } else {
        row
    };
    let len = char_len(lines, row);
    let col = match (resel.mode, resel.cols) {
        (VisualMode::Line, _) => col.min(len.saturating_sub(1)),
        (VisualMode::Char | VisualMode::Block, None) => {
            state.desired_col = Some(usize::MAX);
            len
        }
        (VisualMode::Char, Some(cols)) if resel.lines <= 1 => (col + cols * count - 1).min(len),
        (VisualMode::Char, Some(cols)) => cols.min(len),
        (VisualMode::Block, Some(cols)) => (col + cols * count).saturating_sub(1).min(len),
    };
    move_cursor_to(textarea, row, col);
}

/// Leave visual mode without touching the text. The selection is kept for
/// `gv` and the marks, and the cursor steps back onto a character.
pub(super) fn exit_visual(textarea: &mut TextArea<'static>, state: &mut VimState) {
    save_last(textarea, state);
    state.visual = None;
    state.visual_anchor = None;
    state.pending_register = None;
    textarea.cancel_selection();
    clamp_cursor(textarea);
}

/// The size `1v` reselects (`resel_VIsual_vcol` and `_line_count`).
fn resel_for(mode: VisualMode, a: Pos, b: Pos, to_eol: bool) -> Resel {
    let (first, last) = if a <= b { (a, b) } else { (b, a) };
    let lines = last.row + 1 - first.row;
    let cols = if to_eol {
        None
    } else if mode == VisualMode::Block {
        Some(a.col.abs_diff(b.col) + 1)
    } else if lines <= 1 {
        Some(last.col.saturating_sub(first.col) + 1)
    } else {
        Some(last.col)
    };
    Resel { mode, lines, cols }
}

/// End the selection for an operator: its mode and range, the ends kept
/// for `gv` and its size for `1v`.
pub(super) fn take_visual(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
) -> Option<(VisualMode, OpRange)> {
    let (mode, anchor, cursor) = ends(textarea, state)?;
    let range = range_between(textarea.lines(), mode, anchor, cursor);
    state.resel = Some(resel_for(mode, anchor, cursor, to_eol(state)));
    exit_visual(textarea, state);
    Some((mode, range))
}

/// The whole lines the selection touches (the linewise `D X Y C S R`).
pub(super) fn line_range(textarea: &TextArea<'_>, state: &VimState) -> Option<OpRange> {
    let (_, anchor, cursor) = ends(textarea, state)?;
    Some(OpRange::Lines {
        first: anchor.row.min(cursor.row),
        last: anchor.row.max(cursor.row),
        adjusted: false,
    })
}

/// `gv`: select the last selection again; in visual mode swap the current
/// selection with it. Its ends are clamped to the buffer.
pub(super) fn reselect_last(textarea: &mut TextArea<'static>, state: &mut VimState) {
    let Some(last) = state.last_visual else {
        return;
    };
    if state.visual.is_some() {
        save_last(textarea, state);
    }
    textarea.cancel_selection();
    let lines = textarea.lines();
    let last_row = lines.len().saturating_sub(1);
    let clamp = |(row, col): (usize, usize)| {
        let row = row.min(last_row);
        (row, col.min(char_len(lines, row)))
    };
    let anchor = clamp(last.anchor);
    let (row, mut col) = clamp(last.cursor);
    if last.to_eol {
        col = char_len(lines, row);
    }
    state.visual = Some(last.mode);
    state.visual_anchor = Some(anchor);
    state.desired_col = last.to_eol.then_some(usize::MAX);
    move_cursor_to(textarea, row, col);
}

/// `o` (and `O` outside block mode): go to the other end of the selection.
pub(super) fn swap_ends(textarea: &mut TextArea<'static>, state: &mut VimState) {
    let Some((row, col)) = state.visual_anchor else {
        return;
    };
    state.visual_anchor = Some(textarea.cursor_pos());
    state.desired_col = None;
    move_cursor_to(textarea, row, col);
}

/// The selected text, one string per line (`getregion()`): whole lines for
/// `V`; a selection ending on a line break gives an empty last piece.
pub(super) fn selected_lines(textarea: &TextArea<'_>, state: &VimState) -> Vec<String> {
    let lines = textarea.lines();
    if let Some(b) = super::visual_block::active_block(textarea, state) {
        return super::visual_block::pieces(lines, b);
    }
    match visual_range(textarea, state) {
        Some(OpRange::Lines { first, last, .. }) => lines[first..=last].to_vec(),
        Some(OpRange::Chars { start, end }) => chars_between(lines, start, end)
            .split('\n')
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    }
}

/// Where visual `I` (`append` false) or `A` starts typing. Neovim runs them
/// as linewise operators: the anchor's column counts as 0, `I` types at the
/// earlier end, `A` after the later one, except after column 0 or `$`.
pub(super) fn insert_point(textarea: &TextArea<'_>, state: &VimState, append: bool) -> Option<Pos> {
    let (_, anchor, cursor) = ends(textarea, state)?;
    let anchor = Pos::new(anchor.row, 0);
    let (start, end) = if anchor <= cursor {
        (anchor, cursor)
    } else {
        (cursor, anchor)
    };
    let lines = textarea.lines();
    if !append {
        return Some(Pos::new(
            start.row,
            start.col.min(char_len(lines, start.row)),
        ));
    }
    let len = char_len(lines, end.row);
    if len == 0 {
        return Some(Pos::new(end.row, 0));
    }
    let col = end.col.min(len - 1);
    let col = if end.col > 0 && !to_eol(state) {
        col + 1
    } else {
        col
    };
    Some(Pos::new(end.row, col))
}

/// Where the cursor lands after a linewise yank or case change: the start
/// of the selection with the anchor's column counted as 0.
pub(super) fn linewise_start_col(textarea: &TextArea<'_>, state: &VimState) -> usize {
    match ends(textarea, state) {
        Some((_, anchor, cursor)) if cursor.row < anchor.row => cursor.col,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vim_textarea::tests::make_textarea;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    fn selecting(
        text: &str,
        mode: VisualMode,
        anchor: (usize, usize),
        cursor: (usize, usize),
    ) -> (TextArea<'static>, VimState) {
        let mut ta = make_textarea(text);
        move_cursor_to(&mut ta, cursor.0, cursor.1);
        let state = VimState {
            visual: Some(mode),
            visual_anchor: Some(anchor),
            ..VimState::default()
        };
        (ta, state)
    }

    #[test]
    fn a_charwise_range_takes_both_ends_and_a_line_break_past_the_end() {
        let l = lines("abc\ndef");
        let chars = |s: (usize, usize), e: (usize, usize)| OpRange::Chars {
            start: Pos::new(s.0, s.1),
            end: Pos::new(e.0, e.1),
        };
        let v = VisualMode::Char;
        assert_eq!(
            range_between(&l, v, Pos::new(0, 1), Pos::new(0, 1)),
            chars((0, 1), (0, 2))
        );
        // Either order gives the same range.
        assert_eq!(
            range_between(&l, v, Pos::new(1, 1), Pos::new(0, 2)),
            chars((0, 2), (1, 2))
        );
        // Past the end of a line: its break; of the last line: nothing more.
        assert_eq!(
            range_between(&l, v, Pos::new(0, 0), Pos::new(0, 3)),
            chars((0, 0), (1, 0))
        );
        assert_eq!(
            range_between(&l, v, Pos::new(1, 0), Pos::new(1, 3)),
            chars((1, 0), (1, 3))
        );
        let lines_range = range_between(&l, VisualMode::Line, Pos::new(1, 2), Pos::new(0, 0));
        assert_eq!(
            lines_range,
            OpRange::Lines {
                first: 0,
                last: 1,
                adjusted: false
            }
        );
    }

    #[test]
    fn the_render_range_is_inclusive_and_covers_whole_lines_for_v_line() {
        let (ta, state) = selecting("abc\ndef", VisualMode::Char, (1, 1), (0, 3));
        let ends =
            |ta: &TextArea<'_>, s: &VimState| visual_selection(ta, s).map(|r| (r.start, r.end));
        assert_eq!(ends(&ta, &state), Some(((0, 3), (1, 1))));
        let (ta, state) = selecting("abc\ndefg", VisualMode::Line, (0, 2), (1, 0));
        assert_eq!(ends(&ta, &state), Some(((0, 0), (1, 4))));
        assert_eq!(visual_selection(&ta, &VimState::default()), None);
    }

    #[test]
    fn leaving_keeps_the_selection_and_steps_the_cursor_back() {
        let (mut ta, mut state) = selecting("abc\ndef", VisualMode::Char, (0, 1), (1, 3));
        exit_visual(&mut ta, &mut state);
        assert_eq!(ta.cursor_pos(), (1, 2));
        assert_eq!(state.visual, None);
        let last = state.last_visual.expect("kept");
        assert_eq!((last.anchor, last.cursor), ((0, 1), (1, 3)));
        let rows = |m| super::super::marks::mark_row(&state, m);
        assert_eq!((rows('<'), rows('>')), (Some(0), Some(1)));
        // gv selects it again.
        reselect_last(&mut ta, &mut state);
        assert_eq!(
            (state.visual, state.visual_anchor, ta.cursor_pos()),
            (Some(VisualMode::Char), Some((0, 1)), (1, 3))
        );
    }

    #[test]
    fn an_operator_keeps_the_size_one_v_selects_again() {
        let (mut ta, mut state) = selecting("abcdef\nxy", VisualMode::Char, (0, 1), (0, 3));
        assert!(take_visual(&mut ta, &mut state).is_some());
        assert_eq!(
            state.resel,
            Some(Resel {
                mode: VisualMode::Char,
                lines: 1,
                cols: Some(3)
            })
        );
        move_cursor_to(&mut ta, 0, 0);
        enter_visual(&mut ta, &mut state, VisualMode::Char, Some(1));
        assert_eq!(ta.cursor_pos(), (0, 2));
        assert_eq!(
            resel_for(VisualMode::Char, Pos::new(1, 4), Pos::new(0, 2), false).cols,
            Some(4)
        );
        assert_eq!(
            resel_for(VisualMode::Line, Pos::new(0, 4), Pos::new(2, 0), true).lines,
            3
        );
    }

    #[test]
    fn insert_points_count_the_anchor_column_as_zero() {
        // vjA / vkA / vkI on "abcd\nefgh" (nvim 0.12).
        let (ta, state) = selecting("abcd\nefgh", VisualMode::Char, (0, 2), (1, 1));
        assert_eq!(insert_point(&ta, &state, true), Some(Pos::new(1, 2)));
        assert_eq!(insert_point(&ta, &state, false), Some(Pos::new(0, 0)));
        let (ta, state) = selecting("abcd\nefgh", VisualMode::Char, (1, 2), (0, 2));
        assert_eq!(insert_point(&ta, &state, true), Some(Pos::new(1, 0)));
        assert_eq!(insert_point(&ta, &state, false), Some(Pos::new(0, 2)));
        assert_eq!(linewise_start_col(&ta, &state), 2);
        let (ta, state) = selecting("abcd\nefgh", VisualMode::Char, (0, 2), (0, 3));
        assert_eq!(selected_lines(&ta, &state), vec!["cd".to_string()]);
    }
}
