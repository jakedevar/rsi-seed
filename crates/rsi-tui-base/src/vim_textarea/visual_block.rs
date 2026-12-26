//! Blockwise visual mode (`CTRL-Q` where enabled), matched against neovim
//! 0.12 (#6585 S12). The surface owner decides whether `CTRL-V` pastes.
//!
//! The block is the rectangle between the anchor and the cursor: their rows,
//! and the columns from the smaller to the larger of their columns, or to
//! every line's end after `$`. Columns count characters (a tab or a wide
//! character is one column; neovim counts screen columns).
//!
//! - `d x X` / `y Y` take the block's columns from each line into a
//!   blockwise register; `D` takes each line to its end. `p` / `P` put a
//!   blockwise register column by column on successive lines, padding short
//!   lines with spaces.
//! - `c s` / `C` delete the block, `I` / `A` insert before or after it; the
//!   text typed on the first line goes into every line of the block when
//!   insert mode ends, unless it broke the line. `I` and `c` skip lines that
//!   end before the block; `A` pads them, `$A` appends at each line's end.
//! - `r` `~` `u` `U` `g?` `>` `<` `CTRL-A` `CTRL-X` act on the block's columns.
//! - `o` goes to the opposite corner, `O` to the other corner on the same
//!   line; `gv` selects the block again, `$` included.
//! - `.` repeats a block change on a block of the same size from the cursor.

use super::addsub::add_sub_visual;
use super::edit_ops::{replace_rows, swap_char};
use super::marks;
use super::motions::move_cursor_to;
use super::range::{char_len, clamp_normal_cursor, finish, first_non_blank, store};
use super::registers::{RegKind, Register, with_registers};
use super::state::{ChangeRecord, ChangeRecording, VimAction, VimState, VisualMode, VisualRedo};
use super::visual_edit::VisualEdit;
use super::visual_select::take_visual;
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;

/// A block: rows `top..=bottom`, columns `left..=right` (`right` is
/// [`EOL`] when the block runs to every line's end).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Block {
    pub top: usize,
    pub bottom: usize,
    pub left: usize,
    pub right: usize,
}

/// The right edge of a block that runs to the line ends (`$`).
const EOL: usize = usize::MAX;

impl Block {
    pub(super) fn between(a: (usize, usize), b: (usize, usize), to_eol: bool) -> Self {
        Self {
            top: a.0.min(b.0),
            bottom: a.0.max(b.0),
            left: a.1.min(b.1),
            right: if to_eol { EOL } else { a.1.max(b.1) },
        }
    }

    fn to_eol(self) -> bool {
        self.right == EOL
    }

    fn width(self) -> usize {
        self.right.saturating_sub(self.left).saturating_add(1)
    }

    /// The selected columns `from..to` of a line `len` characters long, or
    /// `None` when the line ends before the block.
    fn cols(self, len: usize) -> Option<(usize, usize)> {
        (len > self.left).then(|| (self.left, len.min(self.right.saturating_add(1))))
    }
}

/// How a blockwise insert puts its text in the other lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockInsertKind {
    /// `I`: before the block, on lines that reach its left column.
    Insert,
    /// `A`: after the block, padding short lines (`$A`: at each line end).
    Append,
    /// `c` / `C`: where the block was, on lines that reach it.
    Change,
}

/// A blockwise insert waiting for insert mode to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInsert {
    kind: BlockInsertKind,
    top: usize,
    bottom: usize,
    left: usize,
    /// The column typing started at on the top line.
    col: usize,
    to_eol: bool,
    /// Lines in the buffer and characters on the top line when it started.
    lines_before: usize,
    len_before: usize,
}

/// The active selection as a block, in blockwise visual mode.
pub(super) fn active_block(textarea: &TextArea<'_>, state: &VimState) -> Option<Block> {
    if state.visual != Some(VisualMode::Block) {
        return None;
    }
    let cursor = textarea.cursor_pos();
    let anchor = state.visual_anchor.unwrap_or(cursor);
    Some(Block::between(
        anchor,
        cursor,
        state.desired_col == Some(usize::MAX),
    ))
}

fn chars(line: &str) -> Vec<char> {
    line.chars().collect()
}

/// The block's text, one piece per line (`getregion()`). A line that ends
/// before the block gives blanks as wide as the block (nothing after `$`,
/// or when it ends exactly at the block).
pub(super) fn pieces(lines: &[String], b: Block) -> Vec<String> {
    (b.top..=b.bottom.min(lines.len().saturating_sub(1)))
        .map(|row| {
            let line = chars(&lines[row]);
            match b.cols(line.len()) {
                Some((from, to)) => line[from..to].iter().collect(),
                None if line.len() < b.left && !b.to_eol() => " ".repeat(b.width()),
                None => String::new(),
            }
        })
        .collect()
}

fn block_register(lines: &[String], b: Block) -> Register {
    let pieces = pieces(lines, b);
    let width = if b.to_eol() {
        pieces.iter().map(|p| p.chars().count()).max().unwrap_or(0)
    } else {
        b.width()
    };
    Register {
        kind: RegKind::Block(width),
        lines: pieces,
    }
}

/// Rewrite every line of the block with `edit` (its characters, the selected
/// columns `from..to`); returns whether the text changed.
fn rewrite(
    textarea: &mut TextArea<'static>,
    b: Block,
    mut edit: impl FnMut(&mut Vec<char>, usize, usize),
) -> bool {
    let lines = textarea.lines();
    let bottom = b.bottom.min(lines.len().saturating_sub(1));
    let old = &lines[b.top..=bottom];
    let new: Vec<String> = old
        .iter()
        .map(|line| {
            let mut c = chars(line);
            if let Some((from, to)) = b.cols(c.len()) {
                edit(&mut c, from, to);
            }
            c.into_iter().collect()
        })
        .collect();
    if new.as_slice() == old {
        return false;
    }
    replace_rows(textarea, b.top, bottom, &new);
    true
}

/// Put the cursor on the block's top-left corner, on a character.
fn to_corner(textarea: &mut TextArea<'static>, b: Block) {
    move_cursor_to(textarea, b.top, b.left);
    clamp_normal_cursor(textarea);
}

/// The block's last row and column, for `']`.
fn end_mark(textarea: &TextArea<'_>, b: Block) -> marks::MarkPos {
    let row = b.bottom.min(textarea.lines().len().saturating_sub(1));
    let len = char_len(textarea.lines(), row);
    (row, b.right.min(len.saturating_sub(1)))
}

/// Record a block change for `.`: its keys, count and the block's size.
fn record(state: &mut VimState, keys: Vec<KeyEvent>, count: Option<usize>, b: Block) {
    if state.replaying {
        return;
    }
    state.recording_change = Some(ChangeRecording {
        register: state.pending_register,
        count,
        keys,
        visual: Some(VisualRedo {
            mode: VisualMode::Block,
            lines: b.bottom + 1 - b.top,
            cols: if b.to_eol() { EOL } else { b.width() },
        }),
        ..ChangeRecording::default()
    });
}

fn ch(c: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(c))
}

/// Delete (`d`), yank (`y`) or change (`c`) the block.
fn operate(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    b: Block,
) -> VimAction {
    let reg = block_register(textarea.lines(), b);
    if op == 'y' {
        marks::set_yanked(state, (b.top, b.left), end_mark(textarea, b));
        to_corner(textarea, b);
        store(textarea, state, op, reg, false);
        return finish(state, op);
    }
    state.undo.note_change_start((b.top, b.left));
    rewrite(textarea, b, |c, from, to| {
        c.drain(from..to);
    });
    store(textarea, state, op, reg, false);
    marks::set_changed(state, (b.top, b.left), (b.bottom, b.left));
    if op == 'c' {
        return start_insert(textarea, state, b, BlockInsertKind::Change);
    }
    to_corner(textarea, b);
    finish(state, op)
}

/// Start typing for a blockwise `I`, `A`, `c` or `C`; the text goes into the
/// other lines when insert mode ends ([`finish_block_insert`]).
fn start_insert(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    b: Block,
    kind: BlockInsertKind,
) -> VimAction {
    let len = char_len(textarea.lines(), b.top);
    let col = match kind {
        BlockInsertKind::Append if b.to_eol() => len,
        BlockInsertKind::Append => b.right + 1,
        _ => b.left,
    };
    if len < col {
        let padded = format!("{}{}", textarea.lines()[b.top], " ".repeat(col - len));
        replace_rows(textarea, b.top, b.top, &[padded]);
    }
    move_cursor_to(textarea, b.top, col);
    state.block_insert = Some(Box::new(BlockInsert {
        kind,
        top: b.top,
        bottom: b.bottom.min(textarea.lines().len().saturating_sub(1)),
        left: b.left,
        col,
        to_eol: b.to_eol(),
        lines_before: textarea.lines().len(),
        len_before: char_len(textarea.lines(), b.top),
    }));
    VimAction::EnteredInsert
}

/// Insert mode ended: put the text typed on the block's first line into its
/// other lines (neovim's `op_insert`). Nothing happens when the typing
/// broke or joined lines or left the first line. `I` and `A` leave the
/// cursor on the block's top-left corner.
pub(super) fn finish_block_insert(textarea: &mut TextArea<'static>, state: &mut VimState) {
    let Some(bi) = state.block_insert.take() else {
        return;
    };
    let lines = textarea.lines();
    let cursor = textarea.cursor_pos();
    let len = char_len(lines, bi.top);
    if lines.len() != bi.lines_before || cursor.0 != bi.top || len <= bi.len_before {
        return;
    }
    let text: String = lines[bi.top]
        .chars()
        .skip(bi.col)
        .take(len - bi.len_before)
        .collect();
    let old = &lines[bi.top + 1..=bi.bottom.max(bi.top)];
    let new: Vec<String> = old
        .iter()
        .map(|line| {
            let mut c = chars(line);
            let at = match bi.kind {
                BlockInsertKind::Append if bi.to_eol => c.len(),
                BlockInsertKind::Append => bi.col,
                _ if c.len() < bi.col => return line.clone(),
                _ => bi.col,
            };
            c.resize(c.len().max(at), ' ');
            c.splice(at..at, text.chars());
            c.into_iter().collect()
        })
        .collect();
    if bi.bottom > bi.top && new.as_slice() != old {
        replace_rows(textarea, bi.top + 1, bi.bottom, &new);
    }
    match bi.kind {
        BlockInsertKind::Change => move_cursor_to(textarea, cursor.0, cursor.1),
        _ => {
            move_cursor_to(textarea, bi.top, bi.left);
            clamp_normal_cursor(textarea);
        }
    }
}

/// `r` `~` `u` `U` `g?` `>` `<` `CTRL-A` `CTRL-X` (and `g` forms) on the
/// block; `count` shift widths or the amount. Returns whether text changed.
pub(super) fn apply_edit(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    edit: VisualEdit,
    b: Block,
    count: usize,
) -> bool {
    let count = count.max(1);
    state.undo.note_change_start((b.top, b.left));
    let changed = match edit {
        VisualEdit::Replace(r) => rewrite(textarea, b, |c, from, to| c[from..to].fill(r)),
        VisualEdit::Case(op) => rewrite(textarea, b, |c, from, to| {
            for x in &mut c[from..to] {
                *x = swap_char(op, *x);
            }
        }),
        VisualEdit::Shift(op) => {
            let amount = usize::from(state.indent_style.width.max(1)) * count;
            rewrite(textarea, b, |c, from, _| {
                let blanks = c[from..].iter().take_while(|x| **x == ' ' || **x == '\t');
                let have = blanks.count();
                let keep = if op == '>' {
                    have + amount
                } else {
                    have.saturating_sub(amount)
                };
                c.splice(from..from + have, std::iter::repeat_n(' ', keep));
            })
        }
        VisualEdit::AddSub {
            subtract,
            progressive,
        } => {
            let mut amount = count as u64;
            rewrite(textarea, b, |c, from, to| {
                let line: String = c.iter().collect();
                if let Some(out) = add_sub_visual(&line, from, to - from, subtract, amount) {
                    *c = chars(&out);
                    if progressive {
                        amount += count as u64;
                    }
                }
            })
        }
        VisualEdit::Join(_) => false,
    };
    if changed {
        marks::set_changed(state, (b.top, b.left), end_mark(textarea, b));
    }
    to_corner(textarea, b);
    changed
}

/// A visual-mode edit on the selection when it is a block: leave visual mode,
/// edit the block and record it for `.`. `None` for any other selection.
pub(super) fn visual_edit(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    edit: VisualEdit,
    count: usize,
) -> Option<VimAction> {
    if matches!(edit, VisualEdit::Join(_)) {
        return None;
    }
    let b = active_block(textarea, state)?;
    take_visual(textarea, state);
    record(state, edit.keys(), Some(count), b);
    if apply_edit(textarea, state, edit, b, count) {
        state.finalize_change();
    } else {
        state.recording_change = None;
    }
    Some(VimAction::Consumed)
}

/// The blockwise visual keys that differ from the charwise ones: `d x X D y
/// Y c s C I A p P O`. `None` leaves the key to the visual-mode handler.
pub(super) fn handle_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    raw_count: Option<usize>,
) -> Option<VimAction> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    let KeyCode::Char(c) = key.code else {
        return None;
    };
    let b = active_block(textarea, state)?;
    if c == 'O' {
        // The other corner on the same line.
        let (row, col) = textarea.cursor_pos();
        let (arow, acol) = state.visual_anchor.unwrap_or((row, col));
        state.visual_anchor = Some((arow, col));
        state.desired_col = None;
        move_cursor_to(textarea, row, acol);
        return Some(VimAction::Consumed);
    }
    let eol = Block { right: EOL, ..b };
    let (op, b, keys) = match c {
        'd' | 'x' | 'X' => ('d', b, 'd'),
        'D' => ('d', eol, 'd'),
        'y' | 'Y' => ('y', b, 'y'),
        'c' | 's' => ('c', b, 'c'),
        'C' => ('c', eol, 'c'),
        'I' | 'A' => ('i', b, c),
        'p' | 'P' => return Some(put_over(textarea, state, b, c == 'P', raw_count)),
        _ => return None,
    };
    let register = state.pending_register;
    take_visual(textarea, state);
    state.pending_register = register;
    if op != 'y' {
        let count = (op == 'i').then_some(raw_count).flatten();
        record(state, vec![ch(keys)], count, b);
    }
    Some(match (op, keys) {
        ('i', 'A') => start_insert(textarea, state, b, BlockInsertKind::Append),
        ('i', _) => start_insert(textarea, state, b, BlockInsertKind::Insert),
        _ => operate(textarea, state, op, b),
    })
}

/// `.` of a block change: the same change on a block of the recorded size
/// whose top-left corner is the cursor.
pub(super) fn replay(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    change: &ChangeRecord,
    size: VisualRedo,
) -> VimAction {
    let (row, col) = textarea.cursor_pos();
    let last = textarea.lines().len().saturating_sub(1);
    let b = Block {
        top: row,
        bottom: (row + size.lines.max(1) - 1).min(last),
        left: col,
        right: if size.cols == EOL {
            EOL
        } else {
            col + size.cols.max(1) - 1
        },
    };
    if let Some(edit) = VisualEdit::from_keys(&change.keys) {
        apply_edit(textarea, state, edit, b, change.count.unwrap_or(1));
        return VimAction::Consumed;
    }
    state.pending_register = change.register;
    match change.keys.first().map(|k| k.code) {
        Some(KeyCode::Char('I')) => start_insert(textarea, state, b, BlockInsertKind::Insert),
        Some(KeyCode::Char('A')) => start_insert(textarea, state, b, BlockInsertKind::Append),
        Some(KeyCode::Char('c')) => operate(textarea, state, 'c', b),
        _ => operate(textarea, state, 'd', b),
    }
}

/// Put the blockwise `lines` (`width` columns) [count] times at `row`,
/// `col`: each piece goes into its own line, short lines are padded with
/// spaces, lines are added past the end, and a piece followed by text is
/// padded to the width. The cursor goes to the top-left corner, or after
/// the last line's put text for `gp` / `gP`. Returns the put span.
pub(super) fn put_block(
    textarea: &mut TextArea<'static>,
    lines: &[String],
    width: usize,
    (row, col): (usize, usize),
    count: usize,
    cursor_end: bool,
) -> (marks::MarkPos, marks::MarkPos) {
    let count = count.max(1);
    let total = textarea.lines().len();
    let last_old = (row + lines.len()).min(total) - 1;
    let new: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, piece)| {
            let mut c = textarea
                .lines()
                .get(row + i)
                .map_or_else(Vec::new, |l| chars(l));
            let follows = c.len() > col;
            let piece = chars(piece);
            let mut ins = Vec::new();
            for n in 0..count {
                ins.extend_from_slice(&piece);
                if follows || n + 1 < count {
                    ins.resize(ins.len().max((n + 1) * width), ' ');
                }
            }
            if !ins.is_empty() {
                c.resize(c.len().max(col), ' ');
                c.splice(col..col, ins);
            }
            c.into_iter().collect()
        })
        .collect();
    replace_rows(textarea, row, last_old, &new);
    let bottom = row + lines.len().saturating_sub(1);
    let end = (bottom, col + width * count);
    if cursor_end {
        move_cursor_to(textarea, end.0, end.1);
    } else {
        move_cursor_to(textarea, row, col);
    }
    clamp_normal_cursor(textarea);
    ((row, col), (bottom, end.1.saturating_sub(1)))
}

/// Visual `p` / `P` over a block: the block goes (into the registers for
/// `p`), then the register is put in its place: a block at the block's
/// corner, a one-line text into every line of the block, lines below it.
fn put_over(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    b: Block,
    keep_registers: bool,
    raw_count: Option<usize>,
) -> VimAction {
    let name = state.pending_register.take();
    let reg = with_registers(|file, clip| file.get(name, clip));
    take_visual(textarea, state);
    let Some(reg) = reg else {
        state.beep();
        return VimAction::Consumed;
    };
    let count = raw_count.unwrap_or(1).max(1);
    state.pending_register = keep_registers.then_some('_');
    record(state, vec![ch('d')], None, b);
    operate(textarea, state, 'd', b);
    let span = match reg.kind {
        RegKind::Block(width) => {
            put_block(textarea, &reg.lines, width, (b.top, b.left), count, false)
        }
        RegKind::Char if reg.lines.len() == 1 => {
            let text = reg.lines[0].repeat(count);
            let n = text.chars().count();
            let rows: Vec<String> = textarea.lines()
                [b.top..=b.bottom.min(textarea.lines().len() - 1)]
                .iter()
                .map(|line| {
                    let mut c = chars(line);
                    c.resize(c.len().max(b.left), ' ');
                    c.splice(b.left..b.left, text.chars());
                    c.into_iter().collect()
                })
                .collect();
            let bottom = b.top + rows.len() - 1;
            replace_rows(textarea, b.top, bottom, &rows);
            move_cursor_to(textarea, b.top, (b.left + n).saturating_sub(1));
            ((b.top, b.left), (bottom, (b.left + n).saturating_sub(1)))
        }
        RegKind::Char => {
            let width = reg
                .lines
                .iter()
                .map(|l| l.chars().count())
                .max()
                .unwrap_or(0);
            put_block(textarea, &reg.lines, width, (b.top, b.left), count, false)
        }
        RegKind::Line => {
            let bottom = b.bottom.min(textarea.lines().len() - 1);
            let body = vec![reg.lines.join("\n"); count].join("\n");
            move_cursor_to(textarea, bottom, char_len(textarea.lines(), bottom));
            textarea.insert_str(format!("\n{body}"));
            let first = bottom + 1;
            let line = textarea.lines()[first].clone();
            move_cursor_to(textarea, first, first_non_blank(&line));
            clamp_normal_cursor(textarea);
            ((first, 0), (first + reg.lines.len() * count - 1, 0))
        }
    };
    marks::set_changed(state, span.0, span.1);
    super::put::sync_textarea_yank(textarea);
    VimAction::Consumed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    #[test]
    fn pieces_take_the_columns_and_blank_out_lines_that_end_before_the_block() {
        let l = lines("abcd\ne\nijkl\nef");
        let b = Block::between((0, 2), (3, 2), false);
        assert_eq!(
            b,
            Block {
                top: 0,
                bottom: 3,
                left: 2,
                right: 2
            }
        );
        // "e" ends before column 2: a blank as wide as the block; "ef"
        // ends right at it: nothing (nvim 0.12 `getreg()`).
        assert_eq!(pieces(&l, b), ["c", " ", "k", ""]);
        let eol = Block::between((0, 1), (2, 1), true);
        assert_eq!(pieces(&l, eol), ["bcd", "", "jkl"]);
        assert_eq!(block_register(&l, eol).kind, RegKind::Block(3));
    }

    #[test]
    fn put_pads_short_lines_and_adds_lines_past_the_end() {
        let mut ta = crate::vim_textarea::tests::make_textarea("abcd\nefgh\nijkl");
        let pieces = lines("bc\nfg");
        put_block(&mut ta, &pieces, 2, (2, 2), 1, false);
        assert_eq!(ta.lines().join("\n"), "abcd\nefgh\nijbckl\n  fg");
        assert_eq!(ta.cursor_pos(), (2, 2));
        let mut ta = crate::vim_textarea::tests::make_textarea("ab\nxyz");
        put_block(&mut ta, &lines("1\n22"), 2, (0, 1), 2, true);
        assert_eq!(ta.lines().join("\n"), "a1 1 b\nx2222yz");
        assert_eq!(ta.cursor_pos(), (1, 5));
    }
}
