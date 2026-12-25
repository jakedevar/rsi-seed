//! Dot repeat (`.`) and the end of insert mode, ported from neovim's redo
//! buffer (`getchar.c` `start_redo`, `normal.c` `nv_dot`, the
//! `redo_VIsual` branch of `ops.c` `do_pending_operator`, and `edit.c`
//! `stop_arrow` / `ins_esc`) (#6585 S5).
//!
//! A change keeps its register, its count (the product of the counts before
//! and after the operator), its command keys, the pieces typed in insert
//! mode and, for a visual-mode change, the size of the selection:
//! - `.` replays the keys; a count typed before `.` replaces the change's
//!   count and is kept for the next `.` (`3x` `2.` `.` deletes 3, 2, 2).
//! - A numbered register steps up on each `.` (`"1p...` puts `"1`, `"2`,
//!   `"3`, `"4`; `:h redo-register`).
//! - The insert pieces are the typed keys (Backspace, Ctrl-W and Enter
//!   included), replayed through the same insert-mode keys (`insert`,
//!   #6585 S10). An arrow key in insert mode ends the change there (its
//!   count is dropped); the next typed key starts a new `i` change, so `.`
//!   repeats only the text typed after the move.
//! - `i a A I o O R gI` repeat their text [count] times when insert mode
//!   ends (`3ihi<Esc>`, `2onew<Esc>`), and `3.` of such an insert does the
//!   same.
//! - A visual-mode change acts on the same size from the cursor: as many
//!   lines, and on one line as many characters (on several, up to the same
//!   end column). Neovim ignores a count there. Visual `p` / `P` repeat as
//!   a delete of that size (into `"_` for `P`), as neovim's do. Visual
//!   `J` `gJ` `u` `U` `~` `g?` `>` `<` `CTRL-A` `CTRL-X` keep their own
//!   count (`visual_edit`, #6585 S6).
//! - Leaving insert mode moves the cursor one character left, unless it is
//!   at the start of the line.

use super::insert::play_piece;
use super::normal::{FileEditorCtx, handle_vim_normal, open_insert};
use super::range::{OpRange, Pos, apply_op, char_len};
use super::state::{
    ChangeRecord, ChangeRecording, InsertPiece, VimAction, VimState, VisualMode, VisualRedo,
};
use super::visual_edit::{VisualEdit, apply_visual_edit};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui_textarea::{CursorMove, TextArea};

fn char_key(ch: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(ch))
}

/// `.`: replay the last change, with `count` in place of its own.
pub(super) fn dot_repeat(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    count: Option<usize>,
    editor_ctx: Option<&FileEditorCtx<'_>>,
) -> VimAction {
    // While `CTRL-O` runs, `.` repeats the change before the insert
    // (neovim's `start_redo(count, restart_edit && !arrow_used)`).
    let last = match &state.ctrl_o {
        Some(co) => co.dot_change.clone(),
        None => state.last_change.clone(),
    };
    let Some(mut change) = last else {
        return VimAction::Consumed;
    };
    if change.visual.is_none() && count.is_some() {
        change.count = count;
    }
    if let Some(name @ '1'..='8') = change.register {
        change.register = char::from_digit(name.to_digit(10).unwrap_or(0) + 1, 10);
    }
    state.replaying = true;
    let action = match change.visual {
        Some(size) => replay_visual(textarea, state, &change, size),
        None => replay_keys(textarea, state, &change, editor_ctx),
    };
    if action == VimAction::EnteredInsert {
        if let Some(pieces) = &change.insert {
            for n in 0..insert_repeats(&change) {
                play_insert(textarea, state, &change, pieces, n);
            }
        }
        state.insert = None;
        state.replace_next = false;
        leave_insert(textarea);
        super::visual_block::finish_block_insert(textarea, state);
    }
    state.replaying = false;
    // The replay records nothing; the change (with its new count and
    // register) stays the one `.` repeats.
    state.last_change = Some(change);
    VimAction::Consumed
}

/// Feed the change's register, count and keys back through normal mode.
fn replay_keys(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    change: &ChangeRecord,
    editor_ctx: Option<&FileEditorCtx<'_>>,
) -> VimAction {
    let mut feed = |key: KeyEvent| handle_vim_normal(textarea, state, key, editor_ctx);
    if let Some(name) = change.register {
        feed(char_key('"'));
        feed(char_key(name));
    }
    if let Some(count) = change.count {
        for digit in count.to_string().chars() {
            feed(char_key(digit));
        }
    }
    let mut action = VimAction::Consumed;
    for key in &change.keys {
        action = feed(*key);
    }
    action
}

/// Act on a selection of the recorded size from the cursor.
fn replay_visual(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    change: &ChangeRecord,
    size: VisualRedo,
) -> VimAction {
    if size.mode == VisualMode::Block {
        return super::visual_block::replay(textarea, state, change, size);
    }
    let (row, col) = textarea.cursor_pos();
    let lines = textarea.lines();
    let last = (row + size.lines.max(1) - 1).min(lines.len().saturating_sub(1));
    let range = match size.mode {
        VisualMode::Line | VisualMode::Block => OpRange::Lines {
            first: row,
            last,
            adjusted: false,
        },
        VisualMode::Char => {
            let end_col = if size.lines <= 1 {
                col + size.cols
            } else {
                size.cols
            };
            let start = Pos::new(row, col);
            let end = Pos::new(last, end_col.min(char_len(lines, last)));
            OpRange::Chars {
                start,
                end: end.max(start),
            }
        }
    };
    state.undo.note_visual_start(&range);
    // `J`, the case and shift operators and `CTRL-A` / `CTRL-X` (#6585 S6).
    if let Some(edit) = VisualEdit::from_keys(&change.keys) {
        let count = change.count.unwrap_or(1);
        apply_visual_edit(textarea, state, edit, range, count, col);
        return VimAction::Consumed;
    }
    let op = match change.keys.first().map(|k| k.code) {
        Some(KeyCode::Char('c')) => 'c',
        _ => 'd',
    };
    state.pending_register = change.register;
    apply_op(textarea, state, op, range, col)
}

/// Record a visual-mode `d` / `c` (or the delete of a visual put) over
/// `range` as a change of that size.
pub(super) fn record_visual_change(
    state: &mut VimState,
    op: char,
    mode: VisualMode,
    range: &OpRange,
) {
    record_visual_keys(state, vec![char_key(op)], None, mode, range);
}

/// Record a visual-mode change named by `keys`, with `count`, over `range`
/// as a change of that size.
pub(super) fn record_visual_keys(
    state: &mut VimState,
    keys: Vec<KeyEvent>,
    count: Option<usize>,
    mode: VisualMode,
    range: &OpRange,
) {
    if state.replaying {
        return;
    }
    let size = match *range {
        OpRange::Lines { first, last, .. } => VisualRedo {
            mode,
            lines: last + 1 - first,
            cols: 0,
        },
        OpRange::Chars { start, end } => {
            let lines = end.row + 1 - start.row;
            let cols = if lines == 1 {
                end.col.saturating_sub(start.col)
            } else {
                end.col
            };
            VisualRedo { mode, lines, cols }
        }
    };
    state.recording_change = Some(ChangeRecording {
        register: state.pending_register,
        count,
        keys,
        visual: Some(size),
        ..ChangeRecording::default()
    });
}

/// How many times the typed text goes in: [count] for `i a A I o O R gI`,
/// once for a change (`3cw` changes three words, typed once).
fn insert_repeats(change: &ChangeRecord) -> usize {
    let counted = match change.keys.as_slice() {
        [key] => matches!(
            key.code,
            KeyCode::Char('i' | 'a' | 'A' | 'I' | 'o' | 'O' | 'R')
        ),
        [g, key] => g.code == KeyCode::Char('g') && key.code == KeyCode::Char('I'),
        _ => false,
    };
    if counted {
        change.count.unwrap_or(1).max(1)
    } else {
        1
    }
}

/// Type the pieces once more through the insert-mode keys (#6585 S10), in
/// the same session, so Replace mode overtypes again and `<BS>` restores;
/// repetition `n > 0` of `o` / `O` first opens another line below the one
/// just typed.
fn play_insert(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    change: &ChangeRecord,
    pieces: &[InsertPiece],
    n: usize,
) {
    let opens_line = matches!(
        change.keys.as_slice(),
        [key] if matches!(key.code, KeyCode::Char('o' | 'O'))
    );
    if n > 0 && opens_line {
        open_insert(textarea, 'o', None);
    }
    for piece in pieces {
        play_piece(textarea, state, piece);
    }
}

/// Neovim's Esc from insert mode: the cursor steps back onto the last
/// typed character, unless it is at the start of the line.
fn leave_insert(textarea: &mut TextArea<'static>) {
    if textarea.cursor_pos().1 > 0 {
        textarea.move_data_cursor(CursorMove::Back);
    }
}

/// Insert mode ends (Esc): repeat the text for a counted `i a A I o O R`,
/// keep the change for `.`, remember where insert mode ended (`gi`) and
/// step the cursor back. Every vim surface calls this when it leaves
/// insert mode.
pub fn finish_insert(textarea: &mut TextArea<'static>, state: &mut VimState) {
    if let Some(change) = state.take_insert_recording()
        && let Some(pieces) = &change.insert
    {
        for n in 1..insert_repeats(&change) {
            play_insert(textarea, state, &change, pieces, n);
        }
    }
    let end = textarea.cursor_pos();
    super::marks::set_insert_exit(state, end);
    // `'[` and `']`: where the insert started and where it ended (#6585
    // S11). `'.` keeps the last place a key changed the text.
    let start = state.insert.as_ref().map_or(end, |s| s.start());
    let last_change = state.marks.last_change;
    super::marks::set_changed(state, start.min(end), end);
    state.marks.last_change = last_change.or(Some(start));
    state.insert = None;
    state.replace_next = false;
    state.ctrl_o = None;
    leave_insert(textarea);
    // A blockwise insert puts its text in every line of the block (#6585 S12).
    super::visual_block::finish_block_insert(textarea, state);
    // The session and the command that opened it are one undo step.
    state.undo.close_session(textarea);
    super::marks::sync(textarea, state);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<KeyEvent> {
        text.chars().map(char_key).collect()
    }

    #[test]
    fn only_insert_commands_repeat_their_text() {
        let insert = ChangeRecord {
            count: Some(3),
            keys: keys("A"),
            ..ChangeRecord::default()
        };
        assert_eq!(insert_repeats(&insert), 3);
        let change = ChangeRecord {
            count: Some(3),
            keys: keys("cw"),
            ..ChangeRecord::default()
        };
        assert_eq!(insert_repeats(&change), 1);
    }

    #[test]
    fn a_visual_change_records_its_size() {
        let mut state = VimState::default();
        let range = OpRange::Chars {
            start: Pos::new(0, 2),
            end: Pos::new(0, 5),
        };
        record_visual_change(&mut state, 'd', VisualMode::Char, &range);
        let size = state.recording_change.and_then(|r| r.visual);
        assert_eq!(
            size,
            Some(VisualRedo {
                mode: VisualMode::Char,
                lines: 1,
                cols: 3
            })
        );
        let mut state = VimState::default();
        let range = OpRange::Chars {
            start: Pos::new(1, 4),
            end: Pos::new(3, 1),
        };
        record_visual_change(&mut state, 'c', VisualMode::Char, &range);
        let rec = state.recording_change.expect("recorded");
        assert_eq!(rec.keys, keys("c"));
        assert_eq!(
            rec.visual,
            Some(VisualRedo {
                mode: VisualMode::Char,
                lines: 3,
                cols: 1
            })
        );
    }
}
