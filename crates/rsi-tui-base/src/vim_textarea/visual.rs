//! Visual mode keys (`v`, `V`, `CTRL-Q`), matched against neovim 0.12 (#6585
//! S9; blockwise `CTRL-Q` in `visual_block`, S12).
//!
//! Motions run through the kernel ([`eval`]), so every normal-mode motion
//! moves the selection's cursor, with counts; the selection itself is
//! [`super::visual_select`]. Operators act on the selection at once:
//! `d x c s y p P J gJ u U ~ g? > < r CTRL-A CTRL-X`, the linewise `D X Y C
//! S R`, `I` / `A`, `:` (with `'<,'>`) and `*` / `#` (neovim's default
//! mappings search for the selected text).

use super::caps::{VimCap, VimCaps};
use super::cmdline::{self, CmdLineKind};
use super::kernel::{Motion, eval, is_jump, motion_for_key};
use super::motions::{move_cursor_to, move_vertical_with_curswant};
use super::put::visual_put;
use super::range::{OpRange, apply_op, char_len};
use super::repeat::record_visual_change;
use super::search::{add_history, run_search_motion, search_next, with_globals};
use super::state::{CharSearchDir, VimAction, VimState, VisualMode};
use super::visual_edit::{VisualEdit, run_visual_edit};
use super::visual_select::{
    exit_visual, insert_point, line_range, linewise_start_col, selected_lines, swap_ends,
    take_visual,
};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;

/// Handle a key while visual mode is active.
pub(super) fn handle_visual_mode(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    raw_count: Option<usize>,
    wrap_width: Option<usize>,
    caps: VimCaps,
) -> VimAction {
    let count = raw_count.unwrap_or(1);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if let Some(motion) = motion_for_key(key) {
        // A motion does not use the register; neovim drops it.
        state.pending_register = None;
        return run_visual_motion(textarea, state, motion, raw_count, wrap_width);
    }
    if !ctrl && key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Char(_)) {
        return VimAction::Consumed;
    }
    // The blockwise operators, `I` `A` `p` `P` and `O` (#6585 S12).
    if let Some(action) = super::visual_block::handle_key(textarea, state, key, raw_count) {
        return action;
    }
    match key.code {
        // #1380: CTRL-A / CTRL-X, J, u U ~, > < (#6585 S6). A Control chord never reaches the letter arms: CTRL-A, CTRL-X, CTRL-C and CTRL-Q have an arm here and `_ if ctrl` swallows every other one.
        // #1380: An Alt chord of a character is consumed above, ahead of the blockwise keys, so the letter arms see a plain or a shifted key only.
        KeyCode::Char(c @ ('a' | 'x')) if ctrl => {
            if c == 'a' && !caps.has(VimCap::Increment) {
                return VimAction::Unhandled;
            }
            let edit = VisualEdit::AddSub {
                subtract: c == 'x',
                progressive: false,
            };
            run_visual_edit(textarea, state, edit, count)
        }
        KeyCode::Esc => {
            exit_visual(textarea, state);
            VimAction::Consumed
        }
        KeyCode::Char('c') if ctrl => {
            exit_visual(textarea, state);
            VimAction::Consumed
        }
        // CTRL-Q switches to blockwise mode, or leaves it (#6585 S12).
        KeyCode::Char('q') if ctrl && caps.has(VimCap::VisualBlock) => {
            switch_mode(textarea, state, VisualMode::Block);
            VimAction::Consumed
        }
        _ if ctrl => VimAction::Consumed,
        KeyCode::Char('J') => run_visual_edit(textarea, state, VisualEdit::Join(true), count),
        KeyCode::Char(op @ ('u' | 'U' | '~')) => {
            run_visual_edit(textarea, state, VisualEdit::Case(op), count)
        }
        KeyCode::Char(op @ ('>' | '<')) if caps.has(VimCap::Shift) => {
            run_visual_edit(textarea, state, VisualEdit::Shift(op), count)
        }
        // r{char} replaces every selected character (`handle_replace_char`).
        KeyCode::Char('r') => {
            state.pending_replace = true;
            VimAction::Consumed
        }
        // Operators act on the selection at once, through the kernel, so
        // the text goes to the registers (#6585 S4). The capitals act on
        // whole lines (neovim's `v_visop`).
        KeyCode::Char('d' | 'x') => visual_operator(textarea, state, 'd'),
        KeyCode::Char('c' | 's') => visual_operator(textarea, state, 'c'),
        KeyCode::Char('y') => visual_operator(textarea, state, 'y'),
        KeyCode::Char('D' | 'X') => linewise_operator(textarea, state, 'd'),
        KeyCode::Char('C' | 'S' | 'R') => linewise_operator(textarea, state, 'c'),
        KeyCode::Char('Y') => linewise_operator(textarea, state, 'y'),
        // p replaces the selection; P does too but keeps the registers.
        KeyCode::Char(ch @ ('p' | 'P')) => visual_put(textarea, state, ch == 'P', false, count),
        KeyCode::Char('"') => {
            state.pending_register_prefix = true;
            VimAction::Consumed
        }
        KeyCode::Char(ch @ ('I' | 'A')) => visual_insert(textarea, state, ch == 'A', raw_count),
        KeyCode::Char(':') if caps.has(VimCap::CmdLine) => visual_cmdline(textarea, state),
        // Marks and macros work in visual mode too (#6585 S11): `ma` marks
        // the cursor, `'a` / `` `a `` move it, `qa` / `@a` record and run.
        KeyCode::Char(c @ ('m' | '\'' | '`')) => {
            state.pending_mark = Some(super::normal::mark_key(c));
            VimAction::Consumed
        }
        KeyCode::Char('q') if caps.has(VimCap::MacroRecord) => super::macros::handle_q(state),
        KeyCode::Char('@') => super::macros::handle_at(state, raw_count),

        // v and V switch the mode, or leave it when it is already that one.
        KeyCode::Char(ch @ ('v' | 'V')) => {
            let mode = if ch == 'v' {
                VisualMode::Char
            } else {
                VisualMode::Line
            };
            switch_mode(textarea, state, mode);
            VimAction::Consumed
        }
        // o / O: to the other end (O is the same outside block mode).
        KeyCode::Char('o' | 'O') => {
            swap_ends(textarea, state);
            VimAction::Consumed
        }

        // Text objects select or grow the selection (viw, va", v3iw); the
        // count waits for the object key.
        KeyCode::Char(prefix @ ('i' | 'a')) => {
            state.pending_textobj_prefix = Some(prefix);
            state.pending_count = raw_count.filter(|&c| c > 1);
            VimAction::Consumed
        }
        KeyCode::Char('g') => {
            state.pending_g = true;
            // Keep the count for `3gg`, `2g CTRL-A`.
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
        KeyCode::Left => run_visual_motion(textarea, state, Motion::Left, raw_count, wrap_width),
        KeyCode::Right => run_visual_motion(textarea, state, Motion::Right, raw_count, wrap_width),
        KeyCode::Down => run_visual_motion(textarea, state, Motion::Down, raw_count, wrap_width),
        KeyCode::Up => run_visual_motion(textarea, state, Motion::Up, raw_count, wrap_width),

        // Any other key is swallowed in visual mode.
        _ => VimAction::Consumed,
    }
}

/// `v`, `V` or `CTRL-Q` in visual mode: switch to that mode, or leave
/// visual mode when it is already that one.
fn switch_mode(textarea: &mut TextArea<'static>, state: &mut VimState, mode: VisualMode) {
    if state.visual == Some(mode) {
        exit_visual(textarea, state);
    } else {
        state.visual = Some(mode);
    }
}

/// Move the selection's cursor by `motion`. Unlike normal mode the cursor
/// may stand one past the line end (neovim's 'selection' is not "old"):
/// `l`, `j` / `k` and `$` reach it, so the selection takes the line break.
pub(super) fn run_visual_motion(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    motion: Motion,
    raw_count: Option<usize>,
    wrap_width: Option<usize>,
) -> VimAction {
    let count = raw_count.unwrap_or(1).max(1);
    let (row, col) = textarea.cursor_pos();
    match motion {
        Motion::Down | Motion::Up => {
            let step = if motion == Motion::Down {
                count as isize
            } else {
                -(count as isize)
            };
            move_vertical_with_curswant(textarea, state, step, wrap_width, true);
            return VimAction::Consumed;
        }
        Motion::Right => {
            let len = char_len(textarea.lines(), row);
            move_cursor_to(textarea, row, (col + count).min(len));
            state.desired_col = None;
            return VimAction::Consumed;
        }
        _ => {}
    }
    let target = eval(textarea, state, motion, raw_count, None);
    if target.is_none() {
        state.beep();
    } else if is_jump(motion) {
        super::marks::set_pcmark(state, (row, col));
    }
    if let Some(target) = target {
        let len = char_len(textarea.lines(), target.pos.row);
        let col = if motion == Motion::LineEnd {
            len
        } else {
            target.pos.col.min(len.saturating_sub(1))
        };
        move_cursor_to(textarea, target.pos.row, col);
    }
    state.desired_col = (motion == Motion::LineEnd).then_some(usize::MAX);
    VimAction::Consumed
}

/// `d`, `c` or `y` over the selection: charwise for `v`, whole lines for
/// `V` (`Vd` removes the lines, `Vy` yanks them linewise).
fn visual_operator(textarea: &mut TextArea<'static>, state: &mut VimState, op: char) -> VimAction {
    let register = state.pending_register;
    // A linewise yank leaves the cursor at the start of the selection, the
    // anchor's column counting as 0; a linewise delete keeps the cursor's
    // column ('nostartofline').
    let cursor_col = if op == 'y' && state.visual == Some(VisualMode::Line) {
        linewise_start_col(textarea, state)
    } else {
        textarea.cursor_pos().1
    };
    let Some((mode, range)) = take_visual(textarea, state) else {
        return VimAction::Consumed;
    };
    finish_operator(textarea, state, op, mode, range, register, cursor_col)
}

/// `D X Y C S R`: `d`, `y` or `c` over every line the selection touches.
fn linewise_operator(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
) -> VimAction {
    let register = state.pending_register;
    let cursor_col = if op == 'y' {
        linewise_start_col(textarea, state)
    } else {
        textarea.cursor_pos().1
    };
    let range = line_range(textarea, state);
    take_visual(textarea, state);
    let Some(range) = range else {
        return VimAction::Consumed;
    };
    if let Some(resel) = state.resel.as_mut() {
        resel.mode = VisualMode::Line;
    }
    finish_operator(
        textarea,
        state,
        op,
        VisualMode::Line,
        range,
        register,
        cursor_col,
    )
}

fn finish_operator(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    op: char,
    mode: VisualMode,
    range: OpRange,
    register: Option<char>,
    cursor_col: usize,
) -> VimAction {
    state.pending_register = register;
    // `.` repeats a visual change on a selection of the same size.
    if op != 'y' {
        record_visual_change(state, op, mode, &range);
    }
    state.undo.note_visual_start(&range);
    apply_op(textarea, state, op, range, cursor_col)
}

/// Visual `I` / `A`: insert mode at the start of the selection or after
/// its end (as neovim's linewise insert operators place it). A count
/// repeats the typed text.
fn visual_insert(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    append: bool,
    raw_count: Option<usize>,
) -> VimAction {
    let at = insert_point(textarea, state, append);
    take_visual(textarea, state);
    let Some(at) = at else {
        return VimAction::Consumed;
    };
    if let Some(resel) = state.resel.as_mut() {
        resel.mode = VisualMode::Line;
    }
    move_cursor_to(textarea, at.row, at.col);
    state.start_recording(KeyEvent::from(KeyCode::Char('i')), raw_count);
    VimAction::EnteredInsert
}

/// Visual `:`: the command line over the selected lines, `:'<,'>`.
fn visual_cmdline(textarea: &mut TextArea<'static>, state: &mut VimState) -> VimAction {
    let start = match take_visual(textarea, state) {
        Some((_, OpRange::Chars { start, .. })) => (start.row, start.col),
        Some((_, OpRange::Lines { first, .. })) => (first, textarea.cursor_pos().1),
        None => return VimAction::Consumed,
    };
    let len = char_len(textarea.lines(), start.0);
    move_cursor_to(textarea, start.0, start.1.min(len.saturating_sub(1)));
    cmdline::open(textarea, state, CmdLineKind::Ex, None);
    if let Some(line) = state.cmdline.as_mut() {
        line.text = "'<,'>".to_string();
        line.cursor = line.text.chars().count();
    }
    VimAction::Consumed
}

/// Visual `*` / `#` (neovim's default mappings, `:h v_star-default`):
/// search forward or backward for the selected text, as a very-nomagic
/// pattern with its lines joined by `\n`. Leaves visual mode first; a
/// backward search from a selection's far end skips the selection.
pub(super) fn visual_star(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    forward: bool,
    raw_count: Option<usize>,
) -> VimAction {
    let pieces = selected_lines(textarea, state);
    let (row, col) = textarea.cursor_pos();
    let (arow, acol) = state.visual_anchor.unwrap_or((row, col));
    let past_start = match state.visual {
        Some(VisualMode::Line) => row > arow || col != 0,
        _ => (row, col) > (arow, acol),
    };
    exit_visual(textarea, state);
    let escaped: Vec<String> = pieces.iter().map(|p| p.replace('\\', "\\\\")).collect();
    let joined = escaped.join("\\n");
    if joined.is_empty() {
        state.message = Some("E348: No string under cursor".to_string());
        return VimAction::Consumed;
    }
    let pat = format!("\\V{joined}");
    with_globals(|g| {
        add_history(&mut g.search_history, &pat);
        g.last = Some(pat.clone());
        g.search = Some(pat);
        g.forward = forward;
        g.no_hl = false;
    });
    let count = raw_count.unwrap_or(1).max(1) + usize::from(!forward && past_start);
    run_search_motion(textarea, state, Some(count), |lines, at, count| {
        search_next(lines, at, false, count)
    })
}

/// `r{char}` in visual mode: replace every selected character (not the
/// line breaks); any other key cancels it.
pub(super) fn visual_replace(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
) -> VimAction {
    state.pending_count = None;
    match key.code {
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            run_visual_edit(textarea, state, VisualEdit::Replace(ch), 1)
        }
        _ => VimAction::Consumed,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::drive;

    #[test]
    fn a_text_object_prefix_in_visual_mode_keeps_the_count() {
        // `v3iw` selects three words (blank runs count), `d` deletes them.
        let (after, cursor, _, _) = drive("foo bar baz", (0, 0), "v3iwd", None);
        assert_eq!((after.as_str(), cursor), (" baz", (0, 0)));
        // Without a count the object is selected once.
        let (after, _, _, _) = drive("foo bar baz", (0, 5), "viwd", None);
        assert_eq!(after, "foo  baz");
    }

    #[test]
    fn a_charwise_object_from_linewise_visual_starts_at_the_anchor_column() {
        let (after, _, _, _) = drive("foo bar", (0, 5), "Viwd", None);
        assert_eq!(after, "foo ");
    }

    #[test]
    fn motions_reach_the_line_break_and_operators_take_both_ends() {
        // nvim 0.12: `vlld` takes three characters; `l` past the end takes
        // the line break; `$` on the last line takes no more.
        for (text, start, keys, after, cursor) in [
            ("foo bar", (0, 4), "vlld", "foo ", (0, 3)),
            ("abc\ndef", (0, 0), "vllllld", "def", (0, 0)),
            ("abc\ndef", (0, 1), "vj$d", "a", (0, 0)),
            ("foo\nbar", (0, 0), "vwd", "ar", (0, 0)),
            ("abcdef\nab\nabcdef", (0, 4), "vjd", "abcdabcdef", (0, 4)),
        ] {
            let (got, at, _, _) = drive(text, start, keys, None);
            assert_eq!((got.as_str(), at), (after, cursor), "{keys}");
        }
    }
}
