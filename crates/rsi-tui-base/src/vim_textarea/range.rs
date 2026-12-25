//! Range half of the Motion/Range kernel (#6585 S2).
//!
//! A motion yields a [`Target`]: a position plus neovim's motion kind
//! (charwise exclusive, charwise inclusive or linewise). [`range_for`] turns
//! the cursor and a target into an [`OpRange`], applying `:h exclusive-linewise`,
//! and [`apply_op`] runs `d`, `c` or `y` over that range and files the text in
//! the register file (`registers`, #6585 S4). Every operator goes
//! through this one path, so each operator composes with each motion.

use super::edit_ops::{apply_edit_op, is_edit_op};
use super::marks::{self, MAXCOL};
use super::motions::move_cursor_to;
use super::put::sync_textarea_yank;
use super::registers::{Register, with_registers};
use super::state::{VimAction, VimState};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;
use std::cell::Cell;

thread_local! {
    /// A command typed after insert-mode `CTRL-O` is running (neovim's
    /// `restart_edit`): it may leave the cursor past the line end, where
    /// insert mode resumes (#6585 S10).
    static RESTART_EDIT: Cell<bool> = const { Cell::new(false) };
}

/// Whether the running command came from insert-mode `CTRL-O`.
pub(super) fn restart_edit() -> bool {
    RESTART_EDIT.with(Cell::get)
}

/// Mark the command about to run as a `CTRL-O` command until the guard drops.
pub(super) struct RestartEdit(bool);

impl RestartEdit {
    pub(super) fn set(on: bool) -> Self {
        Self(RESTART_EDIT.with(|c| c.replace(on)))
    }
}

impl Drop for RestartEdit {
    fn drop(&mut self) {
        RESTART_EDIT.with(|c| c.set(self.0));
    }
}

/// A buffer position in characters (not bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Pos {
    pub row: usize,
    pub col: usize,
}

impl Pos {
    pub(super) fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

/// Neovim's motion kinds (`:h exclusive`, `:h inclusive`, `:h linewise`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MotionKind {
    Exclusive,
    Inclusive,
    Linewise,
}

/// Where a motion lands and how an operator treats the span to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub pos: Pos,
    pub kind: MotionKind,
}

impl Target {
    pub(super) fn new(row: usize, col: usize, kind: MotionKind) -> Self {
        Self {
            pos: Pos::new(row, col),
            kind,
        }
    }
}

/// The text an operator acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpRange {
    /// Characters from `start` up to, not including, `end`.
    Chars { start: Pos, end: Pos },
    /// Whole lines `first..=last`. `adjusted` marks an exclusive motion made
    /// linewise by `:h exclusive-linewise` (the cursor then goes to the first
    /// non-blank instead of keeping its column).
    Lines {
        first: usize,
        last: usize,
        adjusted: bool,
    },
}

pub(super) fn char_len(lines: &[String], row: usize) -> usize {
    lines.get(row).map_or(0, |l| l.chars().count())
}

/// Leading whitespace in characters (equals the length on a blank line).
pub(super) fn first_non_blank(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// Build the operator range from the cursor `from` to `target`.
pub(super) fn range_for(lines: &[String], from: Pos, target: Target) -> OpRange {
    let (start, end) = if target.pos < from {
        (target.pos, from)
    } else {
        (from, target.pos)
    };
    match target.kind {
        MotionKind::Linewise => OpRange::Lines {
            first: start.row,
            last: end.row,
            adjusted: false,
        },
        MotionKind::Inclusive => OpRange::Chars {
            start,
            end: Pos::new(end.row, (end.col + 1).min(char_len(lines, end.row))),
        },
        MotionKind::Exclusive => {
            if end.row > start.row && end.col == 0 {
                // :h exclusive-linewise: an exclusive motion ending in column 0
                // stops at the end of the previous line, and becomes linewise
                // when it started at or before the first non-blank.
                let prev = end.row - 1;
                let line = lines.get(start.row).map_or("", String::as_str);
                if start.col <= first_non_blank(line) {
                    return OpRange::Lines {
                        first: start.row,
                        last: prev,
                        adjusted: true,
                    };
                }
                return OpRange::Chars {
                    start,
                    end: Pos::new(prev, char_len(lines, prev)),
                };
            }
            OpRange::Chars { start, end }
        }
    }
}

/// Keep a normal-mode cursor on a character (never one past the line end).
pub(super) fn clamp_normal_cursor(textarea: &mut TextArea<'static>) {
    if restart_edit() {
        return;
    }
    let (row, col) = textarea.cursor_pos();
    let len = char_len(textarea.lines(), row);
    if len > 0 && col >= len {
        move_cursor_to(textarea, row, len - 1);
    }
}

fn select(textarea: &mut TextArea<'static>, start: Pos, end: Pos) {
    textarea.cancel_selection();
    move_cursor_to(textarea, start.row, start.col);
    textarea.start_selection();
    move_cursor_to(textarea, end.row, end.col);
}

/// The text from `start` up to, not including, `end`.
pub(super) fn chars_between(lines: &[String], start: Pos, end: Pos) -> String {
    let take = |row: usize, from: usize, to: Option<usize>| -> String {
        let line = lines.get(row).map_or("", String::as_str);
        let chars = line.chars().skip(from);
        match to {
            Some(to) => chars.take(to.saturating_sub(from)).collect(),
            None => chars.collect(),
        }
    };
    if start.row == end.row {
        return take(start.row, start.col, Some(end.col));
    }
    let mut parts = vec![take(start.row, start.col, None)];
    parts.extend((start.row + 1..end.row).map(|row| take(row, 0, None)));
    parts.push(take(end.row, 0, Some(end.col)));
    parts.join("\n")
}

/// File the text an operator yanked or removed in the register file (the
/// pending `"x`, else neovim's unnamed rules) and mirror the unnamed
/// register into the textarea's yank buffer.
pub(super) fn store(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    reg: Register,
    reg_one: bool,
) {
    let name = state.pending_register.take();
    with_registers(|file, clip| {
        if op == 'y' {
            file.yank(name, reg, clip);
        } else {
            file.delete(name, reg, reg_one, clip);
        }
    });
    sync_textarea_yank(textarea);
}

/// Finish an operator: clear pending state and settle dot-repeat recording.
pub(super) fn finish(state: &mut VimState, op: char) -> VimAction {
    state.pending_operator = None;
    state.pending_op_count = None;
    state.pending_register = None;
    match op {
        // The recording stays open until insert mode exits.
        'c' => VimAction::EnteredInsert,
        // A yank is not a change: `.` keeps repeating the previous change.
        'y' => {
            state.recording_change = None;
            VimAction::Consumed
        }
        _ => {
            state.finalize_change();
            VimAction::Consumed
        }
    }
}

/// Cancel a pending operator whose motion failed (neovim aborts the command).
pub(super) fn cancel_operator(textarea: &mut TextArea<'static>, state: &mut VimState) -> VimAction {
    textarea.cancel_selection();
    state.pending_operator = None;
    state.pending_op_count = None;
    state.pending_register = None;
    state.recording_change = None;
    VimAction::Consumed
}

/// Apply operator `op` (`d`, `c` or `y`) to `range`. `cursor_col` is the
/// column the cursor had before the command (kept by linewise `d` and `y`,
/// as neovim does with its default 'nostartofline').
pub(super) fn apply_op(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    range: OpRange,
    cursor_col: usize,
) -> VimAction {
    apply_op_reg(textarea, state, op, range, cursor_col, false)
}

/// [`apply_op`]; `reg_one` files even a one-line delete in `"1` (neovim
/// does so for the `%`, `(`, `)`, `{` and `}` motions).
pub(super) fn apply_op_reg(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    range: OpRange,
    cursor_col: usize,
    reg_one: bool,
) -> VimAction {
    // The change begins at the range start (neovim's `oap->start`, which
    // `u` returns to); a linewise one keeps the cursor's column.
    if op != 'y' {
        state.undo.note_change_start(match range {
            OpRange::Chars { start, .. } => (start.row, start.col),
            // `cc` starts at column 0; `2cc` deletes the other lines first,
            // from the line below (neovim's `op_delete`).
            OpRange::Lines { first, last, .. } => match op {
                'c' if last > first => (first + 1, cursor_col),
                'c' => (first, 0),
                _ => (first, cursor_col),
            },
        });
    }
    note_marks(textarea, state, op, range, cursor_col);
    // Case and shift operators change text in place; no register (#6585 S6).
    if is_edit_op(op) {
        state.pending_register = None;
        apply_edit_op(textarea, op, range, cursor_col, 1, state.indent_style);
        if let (true, OpRange::Lines { last, .. }) = (matches!(op, '>' | '<'), range) {
            // `']` is the shifted last line's last character.
            let last = last.min(textarea.lines().len().saturating_sub(1));
            let end = (last, char_len(textarea.lines(), last).saturating_sub(1));
            state.marks.op_end = Some(end);
        }
        return finish(state, op);
    }
    match range {
        OpRange::Chars { start, end } => {
            if start == end {
                move_cursor_to(textarea, start.row, start.col);
                return finish(state, op);
            }
            let reg = Register::charwise(&chars_between(textarea.lines(), start, end));
            if op == 'y' {
                textarea.cancel_selection();
                move_cursor_to(textarea, start.row, start.col);
                clamp_normal_cursor(textarea);
            } else {
                select(textarea, start, end);
                textarea.cut();
                if op != 'c' {
                    clamp_normal_cursor(textarea);
                }
            }
            store(textarea, state, op, reg, reg_one);
            finish(state, op)
        }
        OpRange::Lines {
            first,
            last,
            adjusted,
        } => {
            let n = textarea.lines().len();
            let last = last.min(n.saturating_sub(1));
            let first = first.min(last);
            let reg = Register::linewise(textarea.lines()[first..=last].to_vec());
            apply_linewise(textarea, op, first, last, adjusted, cursor_col);
            store(textarea, state, op, reg, reg_one);
            finish(state, op)
        }
    }
}

/// The last character before `end` (an exclusive end), for `']`.
pub(super) fn last_before(lines: &[String], end: Pos) -> (usize, usize) {
    if end.col > 0 {
        (end.row, end.col - 1)
    } else if end.row > 0 {
        (end.row - 1, char_len(lines, end.row - 1))
    } else {
        (0, 0)
    }
}

/// The `'[` `']` and `'.` marks an operator over `range` leaves (#6585 S11,
/// neovim's `b_op_start` / `b_op_end`): a yank and the case operators span
/// the text (a linewise yank to `MAXCOL`); a delete or change marks where
/// the text was (a change's insert sets `']` when it ends); a shift runs
/// from the cursor to the last line's last character.
fn note_marks(
    textarea: &TextArea<'static>,
    state: &mut VimState,
    op: char,
    range: OpRange,
    cursor_col: usize,
) {
    let lines = textarea.lines();
    let (start, end) = match range {
        OpRange::Chars { start, end } => ((start.row, start.col), last_before(lines, end)),
        OpRange::Lines { first, last, .. } => {
            let last = last.min(lines.len().saturating_sub(1));
            let end_col = match op {
                'y' => MAXCOL,
                _ => char_len(lines, last).saturating_sub(1),
            };
            let start_col = if matches!(op, '>' | '<') {
                cursor_col
            } else if op == 'c' {
                first_non_blank(&lines[first.min(last)])
            } else {
                0
            };
            ((first, start_col), (last, end_col))
        }
    };
    match op {
        'y' => marks::set_yanked(state, start, end),
        'd' | 'c' => marks::set_changed(state, start, start),
        '>' | '<' => {
            marks::set_changed(state, start, end);
            marks::set_last_change(state, (start.0, 0));
        }
        _ => marks::set_changed(state, start, end),
    }
}

/// Edit (or, for `y`, only place the cursor over) whole lines
/// `first..=last`; the caller files the register.
fn apply_linewise(
    textarea: &mut TextArea<'static>,
    op: char,
    first: usize,
    last: usize,
    adjusted: bool,
    cursor_col: usize,
) {
    let lines: Vec<String> = textarea.lines().to_vec();
    let n = lines.len();
    let place = |textarea: &mut TextArea<'static>, row: usize| {
        let line = textarea.lines().get(row).cloned().unwrap_or_default();
        let len = line.chars().count();
        let col = if adjusted {
            first_non_blank(&line)
        } else {
            cursor_col
        };
        move_cursor_to(textarea, row, col.min(len.saturating_sub(1)));
    };
    match op {
        'y' => {
            textarea.cancel_selection();
            place(textarea, first);
        }
        'c' => {
            // 'autoindent' (on in neovim) keeps the first line's indent.
            let indent = first_non_blank(&lines[first]).min(char_len(&lines, first));
            let start = Pos::new(first, indent);
            let end = Pos::new(last, char_len(&lines, last));
            if start == end {
                move_cursor_to(textarea, first, indent);
            } else {
                select(textarea, start, end);
                textarea.cut();
            }
        }
        _ => {
            let (start, end, row) = if last + 1 < n {
                (Pos::new(first, 0), Pos::new(last + 1, 0), first)
            } else if first > 0 {
                let prev = first - 1;
                (
                    Pos::new(prev, char_len(&lines, prev)),
                    Pos::new(last, char_len(&lines, last)),
                    prev,
                )
            } else {
                (Pos::new(0, 0), Pos::new(last, char_len(&lines, last)), 0)
            };
            if start != end {
                select(textarea, start, end);
                textarea.cut();
            }
            place(textarea, row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::drive;
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn range_for_applies_exclusive_linewise_and_clamps_inclusive_ends() {
        use MotionKind::{Exclusive, Inclusive, Linewise};
        let buf = lines(&["  ab", "cd", "", "ef"]);
        // From the first non-blank, an exclusive motion to column 0 is linewise.
        assert_eq!(
            range_for(&buf, Pos::new(0, 2), Target::new(2, 0, Exclusive)),
            OpRange::Lines {
                first: 0,
                last: 1,
                adjusted: true
            }
        );
        // From mid-line it stops at the end of the previous line.
        assert_eq!(
            range_for(&buf, Pos::new(0, 3), Target::new(2, 0, Exclusive)),
            OpRange::Chars {
                start: Pos::new(0, 3),
                end: Pos::new(1, 2)
            }
        );
        // A backward inclusive target includes the cursor character.
        assert_eq!(
            range_for(&buf, Pos::new(1, 1), Target::new(0, 3, Inclusive)),
            OpRange::Chars {
                start: Pos::new(0, 3),
                end: Pos::new(1, 2)
            }
        );
        assert_eq!(
            range_for(&buf, Pos::new(3, 0), Target::new(1, 1, Linewise)),
            OpRange::Lines {
                first: 1,
                last: 3,
                adjusted: false
            }
        );
    }

    #[test]
    fn linewise_delete_at_the_buffer_end_takes_the_preceding_break() {
        let (text, cursor, _, yank) = drive("a\nb\nc", (1, 0), "dG", None);
        assert_eq!(text, "a");
        assert_eq!(cursor, (0, 0));
        assert_eq!(yank, "b\nc\n");
        let (text, cursor, _, yank) = drive("  x\ny", (0, 2), "cc", None);
        assert_eq!(text, "  \ny");
        assert_eq!(cursor, (0, 2));
        assert_eq!(yank, "  x\n");
    }
}
