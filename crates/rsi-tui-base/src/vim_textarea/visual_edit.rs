//! Visual-mode `J` `gJ` `u` `U` `~` `g?` `>` `<` `CTRL-A` `CTRL-X`
//! `g CTRL-A` `g CTRL-X` (#6585 S6) and `r{char}` (#6585 S9), through the
//! same code as their normal forms (`join`, `edit_ops`, `addsub`). Each is a
//! change: `.` repeats it on a selection of the same size from the cursor
//! (`repeat::replay_visual`).

use super::addsub::add_sub_range;
use super::edit_ops::{apply_edit_op, replace_rows};
use super::join::join_rows;
use super::motions::move_cursor_to;
use super::range::{OpRange, Pos, char_len};
use super::repeat::record_visual_keys;
use super::state::{VimAction, VimState, VisualMode};
use super::visual_select::{linewise_start_col, take_visual};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;

/// One visual-mode edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VisualEdit {
    /// `~` / `g~`, `u` / `gu`, `U` / `gU`, `g?` (the case operator char).
    Case(char),
    /// `>` / `<`, [count] shift widths.
    Shift(char),
    /// `J` (true) / `gJ` (false).
    Join(bool),
    /// `CTRL-A` / `CTRL-X` (`subtract`), with `g` (`progressive`).
    AddSub { subtract: bool, progressive: bool },
    /// `r{char}`: every selected character becomes `char`.
    Replace(char),
}

fn ch(c: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(c))
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

impl VisualEdit {
    /// The keys that name the edit in a change record.
    pub(super) fn keys(self) -> Vec<KeyEvent> {
        match self {
            Self::Case('?') => vec![ch('g'), ch('?')],
            Self::Case(op) | Self::Shift(op) => vec![ch(op)],
            Self::Join(true) => vec![ch('J')],
            Self::Join(false) => vec![ch('g'), ch('J')],
            Self::Replace(c) => vec![ch('r'), ch(c)],
            Self::AddSub {
                subtract,
                progressive,
            } => {
                let key = ctrl(if subtract { 'x' } else { 'a' });
                if progressive {
                    vec![ch('g'), key]
                } else {
                    vec![key]
                }
            }
        }
    }

    /// The edit a change record names, if it is one of these.
    pub(super) fn from_keys(keys: &[KeyEvent]) -> Option<Self> {
        if let [r, replacement] = keys
            && *r == ch('r')
            && let KeyCode::Char(c) = replacement.code
        {
            return Some(Self::Replace(c));
        }
        let (g, rest) = match keys {
            [first, rest @ ..] if *first == ch('g') => (true, rest),
            _ => (false, keys),
        };
        let [key] = rest else {
            return None;
        };
        let ctrl_key = key.modifiers.contains(KeyModifiers::CONTROL);
        Some(match key.code {
            KeyCode::Char(c @ ('a' | 'x')) if ctrl_key => Self::AddSub {
                subtract: c == 'x',
                progressive: g,
            },
            KeyCode::Char('J') => Self::Join(!g),
            KeyCode::Char(c @ ('~' | 'u' | 'U' | '?')) => Self::Case(c),
            KeyCode::Char(c @ ('>' | '<')) if !g => Self::Shift(c),
            _ => return None,
        })
    }
}

/// Run `edit` on the visual selection, leave visual mode and record the
/// change for `.`.
pub(super) fn run_visual_edit(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    edit: VisualEdit,
    count: usize,
) -> VimAction {
    // A block edits its own columns (#6585 S12).
    if let Some(action) = super::visual_block::visual_edit(textarea, state, edit, count) {
        return action;
    }
    let anchor_col = state
        .visual_anchor
        .map_or_else(|| textarea.cursor_pos().1, |(_, c)| c);
    // A `V` case change leaves the cursor at the selection start, the
    // anchor's column counting as 0.
    let cursor_col = match (edit, state.visual) {
        (VisualEdit::Case(_), Some(VisualMode::Line)) => linewise_start_col(textarea, state),
        (VisualEdit::Case(_) | VisualEdit::Replace(_), _) => 0,
        _ => anchor_col,
    };
    let Some((mode, range)) = take_visual(textarea, state) else {
        return VimAction::Consumed;
    };
    record_visual_keys(state, edit.keys(), Some(count), mode, &range);
    state.undo.note_visual_start(&range);
    if apply_visual_edit(textarea, state, edit, range, count, cursor_col) {
        state.finalize_change();
    } else {
        state.recording_change = None;
    }
    VimAction::Consumed
}

/// Apply `edit` to `range` (a selection, or its size again for `.`).
/// Returns whether the text changed.
pub(super) fn apply_visual_edit(
    textarea: &mut TextArea<'static>,
    state: &VimState,
    edit: VisualEdit,
    range: OpRange,
    count: usize,
    cursor_col: usize,
) -> bool {
    let count = count.max(1);
    match edit {
        VisualEdit::Case(op) => {
            apply_edit_op(textarea, op, range, cursor_col, 1, state.indent_style)
        }
        VisualEdit::Replace(c) => replace_range(textarea, range, c),
        VisualEdit::Shift(op) => {
            apply_edit_op(textarea, op, range, cursor_col, count, state.indent_style)
        }
        VisualEdit::Join(space) => {
            let (first, last) = match range {
                OpRange::Chars { start, end } => (start.row, end.row),
                OpRange::Lines { first, last, .. } => (first, last),
            };
            join_rows(textarea, first, last + 1 - first, space)
        }
        VisualEdit::AddSub {
            subtract,
            progressive,
        } => add_sub_range(textarea, range, subtract, count as u64, progressive),
    }
}

/// Visual `r{char}`: every character of `range` (not the line breaks)
/// becomes `c`; the cursor goes to the start. Returns whether the text
/// changed.
fn replace_range(textarea: &mut TextArea<'static>, range: OpRange, c: char) -> bool {
    let lines = textarea.lines();
    let (start, end) = match range {
        OpRange::Chars { start, end } => (start, end),
        OpRange::Lines { first, last, .. } => {
            (Pos::new(first, 0), Pos::new(last, char_len(lines, last)))
        }
    };
    let new: Vec<String> = (start.row..=end.row)
        .map(|row| {
            let len = char_len(lines, row);
            let from = if row == start.row { start.col } else { 0 };
            let to = if row == end.row {
                end.col.min(len)
            } else {
                len
            };
            lines[row]
                .chars()
                .enumerate()
                .map(|(i, ch)| if i >= from && i < to { c } else { ch })
                .collect()
        })
        .collect();
    if new.as_slice() == &lines[start.row..=end.row] {
        return false;
    }
    replace_rows(textarea, start.row, end.row, &new);
    move_cursor_to(textarea, start.row, start.col);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_takes_every_selected_character_but_the_line_breaks() {
        let mut ta = crate::vim_textarea::tests::make_textarea("abc\ndef");
        let range = OpRange::Chars {
            start: Pos::new(0, 1),
            end: Pos::new(1, 2),
        };
        assert!(replace_range(&mut ta, range, 'x'));
        assert_eq!(ta.lines().join("\n"), "axx\nxxf");
        assert_eq!(ta.cursor_pos(), (0, 1));
    }

    #[test]
    fn edits_round_trip_through_their_record_keys() {
        for edit in [
            VisualEdit::Case('~'),
            VisualEdit::Case('u'),
            VisualEdit::Case('U'),
            VisualEdit::Case('?'),
            VisualEdit::Shift('>'),
            VisualEdit::Shift('<'),
            VisualEdit::Join(true),
            VisualEdit::Join(false),
            VisualEdit::Replace('x'),
            VisualEdit::AddSub {
                subtract: false,
                progressive: true,
            },
            VisualEdit::AddSub {
                subtract: true,
                progressive: false,
            },
        ] {
            assert_eq!(VisualEdit::from_keys(&edit.keys()), Some(edit), "{edit:?}");
        }
        assert_eq!(VisualEdit::from_keys(&[ch('d')]), None);
        assert_eq!(VisualEdit::from_keys(&[ch('c')]), None);
    }
}
