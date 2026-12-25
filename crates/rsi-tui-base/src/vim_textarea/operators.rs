//! Operator-pending mode handling (d, c, y, > <, g~ gu gU g? + motion or
//! text object). Every motion goes through the Motion/Range kernel
//! (`kernel`, `range`).

use super::edit_ops::is_case_op;
use super::kernel::{Motion, motion_for_key, run_line_operator, run_operator_motion};
use super::motions::move_cursor_to;
use super::objects::{ObjSpan, VisualSel, select_object};
use super::range::{
    MotionKind, OpRange, Pos, Target, apply_op, cancel_operator, char_len, range_for,
};
use super::search::{run_gn, run_search_motion, search_word};
use super::state::{CharSearchDir, VimAction, VimState, VisualMode};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;

/// Handle a key while an operator is pending (d/c/y waiting for a motion).
/// `raw_count` is the combined count (`2d3w` → 6), `None` when none was typed.
pub(super) fn handle_operator_pending(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    key: KeyEvent,
    raw_count: Option<usize>,
) -> VimAction {
    state.record_key(key);
    match key.code {
        // Double operator: dd/cc/yy act on [count] whole lines.
        KeyCode::Char(c) if c == op => run_line_operator(textarea, state, op, raw_count),
        KeyCode::Char('g') => {
            // Wait for the second key of gg / ge / gE, keeping the count.
            state.pending_g = true;
            state.pending_count = raw_count;
            VimAction::Consumed
        }
        KeyCode::Char(prefix @ ('i' | 'a')) => {
            state.pending_textobj_prefix = Some(prefix);
            state.pending_count = raw_count;
            VimAction::Consumed
        }
        KeyCode::Char(ch @ ('f' | 't' | 'F' | 'T')) => {
            state.pending_char_search_dir = Some(match ch {
                'f' => CharSearchDir::ForwardTo,
                't' => CharSearchDir::ForwardTill,
                'F' => CharSearchDir::BackwardTo,
                _ => CharSearchDir::BackwardTill,
            });
            state.pending_count = raw_count;
            VimAction::Consumed
        }
        // `d'a` (linewise) and ``d`a`` (exclusive): to a mark (#6585 S11).
        KeyCode::Char(c @ ('\'' | '`')) => {
            state.pending_mark = Some(super::normal::mark_key(c));
            state.pending_count = raw_count;
            VimAction::Consumed
        }
        _ => match motion_for_key(key) {
            Some(motion) => run_operator_motion(textarea, state, op, motion, raw_count),
            // Esc cancels the operator; an unknown key fails it.
            None => {
                if key.code != KeyCode::Esc {
                    state.beep();
                }
                cancel_operator(textarea, state)
            }
        },
    }
}

/// Resolve the second key of an operator's `g` motion: `gg` (linewise, with
/// a count to that line), `ge` / `gE` (inclusive).
pub(super) fn handle_operator_g_prefix(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    key: KeyEvent,
) -> VimAction {
    let raw_count = state.pending_count.take();
    let motion = match key.code {
        // `gugu`, `gUgU`, `g~g~`, `g?g?`: the doubled case operators.
        KeyCode::Char(c) if is_case_op(op) && c == op => {
            state.record_key(key);
            return run_line_operator(textarea, state, op, raw_count);
        }
        // `dgn`, `cgn`: the operator acts on the next match (#6585 S8).
        KeyCode::Char(c @ ('n' | 'N')) => {
            state.record_key(key);
            return run_gn(textarea, state, c == 'n', raw_count);
        }
        KeyCode::Char(c @ ('*' | '#')) => {
            state.record_key(key);
            return run_search_motion(textarea, state, raw_count, |lines, at, count| {
                search_word(lines, at, c == '*', false, count)
            });
        }
        KeyCode::Char('g') => Motion::GotoFirstLine,
        KeyCode::Char('e') => Motion::WordEndBackward(false),
        KeyCode::Char('E') => Motion::WordEndBackward(true),
        _ => return cancel_operator(textarea, state),
    };
    state.record_key(key);
    run_operator_motion(textarea, state, op, motion, raw_count)
}

/// Handle the key after an `i` / `a` text-object prefix, in operator-pending
/// or visual mode. The count typed before the prefix (`d2aw`, `2daw`,
/// `v3iw`) waits in `state.pending_count`.
pub(super) fn handle_textobj_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    prefix: char,
    key: KeyEvent,
) -> VimAction {
    // Record the target key (prefix was already recorded in handle_operator_pending)
    state.record_key(key);
    let count = state.pending_count.take().unwrap_or(1);
    let lines: Vec<String> = textarea.lines().to_vec();
    let (row, col) = textarea.cursor_pos();
    let cursor = Pos::new(row, col);
    let visual = state
        .visual
        .map(|mode| visual_sel(&lines, state, cursor, mode));
    let obj = match key.code {
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => Some(c),
        _ => None,
    };
    let span = obj.and_then(|obj| {
        let at = visual.map_or(cursor, |v| v.cursor);
        select_object(&lines, at, obj, prefix == 'i', count, visual)
    });
    if state.visual.is_some() {
        // A failed object leaves the selection as it was (neovim beeps).
        if let Some(span) = span {
            select_visual(textarea, state, &lines, span);
        }
        return VimAction::Consumed;
    }
    let Some(span) = span else {
        return cancel_operator(textarea, state);
    };
    let op = state.pending_operator.unwrap_or('d');
    let (range, cursor_col) = match span {
        ObjSpan::Chars {
            start,
            end,
            inclusive,
        } => {
            let kind = if inclusive {
                MotionKind::Inclusive
            } else {
                MotionKind::Exclusive
            };
            (range_for(&lines, start, Target { pos: end, kind }), col)
        }
        // A linewise yank or case change leaves the cursor at the object's
        // first line start (the object starts at column 0).
        ObjSpan::Lines { first, last } => (
            OpRange::Lines {
                first,
                last,
                adjusted: false,
            },
            if op == 'y' || is_case_op(op) { 0 } else { col },
        ),
    };
    apply_op(textarea, state, op, range, cursor_col)
}

/// The visual selection in neovim terms: the anchor and the cursor, which
/// stands on a character (#6585 S9). A one-line `V` selection counts as
/// fresh at the anchor column.
fn visual_sel(lines: &[String], state: &VimState, cursor: Pos, mode: VisualMode) -> VisualSel {
    let anchor = state
        .visual_anchor
        .map_or(cursor, |(row, col)| Pos::new(row, col));
    let linewise = mode == VisualMode::Line;
    let vim_cursor = if linewise && anchor.row == cursor.row {
        anchor
    } else {
        let len = char_len(lines, cursor.row);
        Pos::new(cursor.row, cursor.col.min(len.saturating_sub(1)))
    };
    VisualSel {
        anchor,
        cursor: vim_cursor,
        linewise,
    }
}

/// Make `span` the visual selection: charwise objects switch to `v`,
/// paragraphs to `V` with the cursor at the last line's start (neovim does
/// the same).
fn select_visual(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    lines: &[String],
    span: ObjSpan,
) {
    let (mode, start, end) = match span {
        ObjSpan::Chars {
            start,
            end,
            inclusive,
        } => {
            // The selection takes its far end: step back from an
            // exclusive one (onto the line break before a line start).
            let end = if inclusive {
                end
            } else if end.col > 0 {
                Pos::new(end.row, end.col - 1)
            } else if end.row > start.row {
                Pos::new(end.row - 1, char_len(lines, end.row - 1))
            } else {
                return;
            };
            if end < start {
                return;
            }
            (VisualMode::Char, start, end)
        }
        ObjSpan::Lines { first, last } => (VisualMode::Line, Pos::new(first, 0), Pos::new(last, 0)),
    };
    state.visual = Some(mode);
    state.visual_anchor = Some((start.row, start.col));
    state.desired_col = None;
    textarea.cancel_selection();
    move_cursor_to(textarea, end.row, end.col);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{drive, key, make_textarea, text_content};
    use super::super::{VimState, handle_vim_normal, move_cursor_to};
    use super::*;

    #[test]
    fn g_prefixed_targets_and_text_objects_go_through_the_kernel() {
        let (after, cursor, _, _) = drive("foo bar", (0, 4), "dge", None);
        assert_eq!((after.as_str(), cursor), ("foar", (0, 2)));
        let (after, _, _, _) = drive("a\nb\nc\nd", (3, 0), "d2gg", None);
        assert_eq!(after, "a");
        // A yanked text object leaves the cursor at its start.
        let (_, cursor, _, yank) = drive("hello world", (0, 3), "yiw", None);
        assert_eq!((yank.as_str(), cursor), ("hello", (0, 0)));
    }

    #[test]
    fn unknown_g_target_cancels_the_operator() {
        let mut ta = make_textarea("one two");
        let mut state = VimState::default();
        move_cursor_to(&mut ta, 0, 4);
        for ch in ['d', '2', 'g', 'x'] {
            handle_vim_normal(&mut ta, &mut state, key(KeyCode::Char(ch)), None);
        }
        assert_eq!(text_content(&ta), "one two");
        assert!(state.is_idle());
    }
}
