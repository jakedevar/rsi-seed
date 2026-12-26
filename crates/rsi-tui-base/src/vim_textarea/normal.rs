//! Normal mode key dispatch for vim emulation.

use super::addsub::normal_add_sub;
use super::caps::{VimCap, VimCaps};
use super::cmdline::{self, CmdLineKind};
use super::edit_ops::apply_edit_op;
use super::join::join_rows;
use super::kernel::{
    Motion, combine_counts, motion_for_key, run_line_operator, run_normal_motion,
    run_operator_motion,
};
use super::macros::{handle_at, handle_macro_name, handle_q};
use super::marks::{self, MarkKey};
use super::motions::{handle_char_search_target, move_cursor_to, move_to_first_non_blank};
use super::operators::{handle_operator_g_prefix, handle_operator_pending, handle_textobj_key};
use super::put::{normal_put, visual_put};
use super::range::{OpRange, Pos, RestartEdit, cancel_operator, restart_edit};
use super::registers::is_valid_name;
use super::repeat::dot_repeat;
use super::search::{run_gn, run_search_motion, search_next, search_word};
use super::state::{CharSearchDir, VimAction, VimState, VisualMode};
use super::substitute::repeat_substitute;
use super::visual::{handle_visual_mode, run_visual_motion, visual_replace, visual_star};
use super::visual_edit::{VisualEdit, run_visual_edit};
use super::visual_select::{enter_visual, reselect_last};
use crate::textarea_cursor::CursorPos;
use crate::types::IndentStyle;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::{CursorMove, TextArea};

/// Optional file-editor context passed to normal mode handler.
/// When present, enables file-editor-specific behaviors (auto-indent, etc.)
pub struct FileEditorCtx<'a> {
    pub indent_style: IndentStyle,
    /// Read-only snapshot of lines for inspecting adjacent lines.
    pub lines: &'a [String],
    pub wrap_width: Option<usize>,
    /// Engine features this surface allows; a key whose RSI binding wins on
    /// the surface is left off and reported `Unhandled` (#6585).
    pub caps: VimCaps,
}

/// Block-opener characters that trigger an extra indent level.
const BLOCK_OPENERS: &[char] = &['{', ':', '(', '['];

/// Compute the indentation string for `o` (open line below).
/// Reference line = the line the cursor is currently on.
fn compute_open_below_indent(textarea: &TextArea<'static>, ctx: &FileEditorCtx<'_>) -> String {
    let (row, _) = textarea.cursor_pos();
    let ref_line = ctx.lines.get(row).map(String::as_str).unwrap_or("");
    let base_indent = leading_whitespace(ref_line);
    let trimmed = ref_line.trim_end();

    if trimmed.ends_with(|c: char| BLOCK_OPENERS.contains(&c)) {
        // Add one level of indentation
        format!("{}{}", base_indent, indent_unit(ctx.indent_style))
    } else {
        base_indent.to_string()
    }
}

/// Compute the indentation string for `O` (open line above).
/// Reference line = the current line (which will shift down).
fn compute_open_above_indent(textarea: &TextArea<'static>, ctx: &FileEditorCtx<'_>) -> String {
    let (row, _) = textarea.cursor_pos();
    let ref_line = ctx.lines.get(row).map(String::as_str).unwrap_or("");
    leading_whitespace(ref_line).to_string()
    // No block-opener heuristic for O -- the line above hasn't ended yet
}

/// Extract leading whitespace from a line.
fn leading_whitespace(line: &str) -> &str {
    let trimmed_start = line.len() - line.trim_start().len();
    &line[..trimmed_start]
}

/// One indent unit as a string given the detected style.
fn indent_unit(style: IndentStyle) -> String {
    if style.use_tabs {
        "\t".to_string()
    } else {
        " ".repeat(style.width as usize)
    }
}

/// Process a key event in vim normal mode.
///
/// Handles:
/// - Count accumulation (1-9 start, 0 continues)
/// - g-prefix (gg, ge, gE), r-prefix (replace [count] chars)
/// - Operator-pending mode (d/c/y + any kernel motion or text object)
/// - Motions through the Motion/Range kernel (`kernel::motion_for_key`)
/// - Direct editing (x, X, D, C, Y, S, s, u, Ctrl+R, J, ~)
/// - Registers (`"x`) and put (p, P, gp, gP), with counts
/// - Mode transitions (i, a, A, I, o, O)
///
/// When `editor_ctx` is `Some`, file-editor-specific behaviors are enabled
/// (auto-indent on o/O, wrapped j/k) and its `caps` gate surface-conflicting
/// keys; `None` enables every capability.
///
/// Returns `VimAction` so the caller can handle side effects.
///
/// Each key is a command boundary for the undo history (#6585 S7): a key
/// that changes the text files one undo step, and one that enters insert
/// mode opens the step its insert session closes.
pub fn handle_vim_normal(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    editor_ctx: Option<&FileEditorCtx<'_>>,
) -> VimAction {
    // A command after insert-mode `CTRL-O` may leave the cursor past the
    // line end (#6585 S10).
    let _restart = RestartEdit::set(state.ctrl_o.is_some());
    // `.` feeds its keys back through here; the whole replay is one step.
    if state.replaying {
        return dispatch_normal(textarea, state, key, editor_ctx);
    }
    let cursor = state.undo.begin_command(textarea);
    marks::sync(textarea, state);
    let action = dispatch_normal(textarea, state, key, editor_ctx);
    state
        .undo
        .end_command(textarea, cursor, action == VimAction::EnteredInsert);
    // Marks follow the lines the command added or removed (#6585 S11).
    marks::sync(textarea, state);
    if let Some((start, count)) = state.undo.take_last_step() {
        let end = start + count.saturating_sub(1);
        marks::set_changed(state, (start, 0), (end, 0));
    }
    action
}

fn dispatch_normal(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    editor_ctx: Option<&FileEditorCtx<'_>>,
) -> VimAction {
    let wrap_width = editor_ctx.and_then(|c| c.wrap_width);
    let caps = editor_ctx.map_or(VimCaps::ALL, |c| c.caps);
    state.indent_style = editor_ctx.map_or_else(IndentStyle::default, |c| c.indent_style);

    // The command line takes every key while it is open (#6585 S8).
    if state.cmdline.is_some() {
        return cmdline::handle_key(textarea, state, key);
    }

    // --- Phase 0: g-prefix resolution ---
    if state.pending_g {
        state.pending_g = false;
        if let Some(op) = state.pending_operator {
            return handle_operator_g_prefix(textarea, state, op, key);
        }
        return handle_g_prefix(textarea, state, key, wrap_width, caps);
    }

    // --- Phase 0b: r-prefix resolution ---
    if state.pending_replace {
        state.pending_replace = false;
        return handle_replace_char(textarea, state, key);
    }

    // --- Phase 0c: text object prefix resolution (i/a + object key) ---
    if let Some(prefix) = state.pending_textobj_prefix.take() {
        return handle_textobj_key(textarea, state, prefix, key);
    }

    // --- Phase 0d: f/t/F/T char search target resolution ---
    if let Some(dir) = state.pending_char_search_dir.take() {
        return handle_char_search_target(textarea, state, dir, key);
    }

    // --- Phase 0d2: the mark after m / ' / `, the register after q / @ ---
    if let Some(kind) = state.pending_mark.take() {
        return handle_mark_key(textarea, state, kind, key, wrap_width);
    }
    if let Some(kind) = state.pending_macro.take() {
        return handle_macro_name(textarea, state, kind, key);
    }

    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

    // --- Phase 0e: register name after `"` ---
    if state.pending_register_prefix {
        state.pending_register_prefix = false;
        match key.code {
            KeyCode::Char(name) if plain && is_valid_name(name) => {
                state.pending_register = Some(name);
            }
            // An invalid name cancels the command (neovim beeps).
            _ => {
                state.pending_register = None;
                state.pending_op_count = None;
            }
        }
        return VimAction::Consumed;
    }

    // --- Phase 1: Count accumulation ---
    if let KeyCode::Char(ch @ '0'..='9') = key.code
        && plain
        && (ch != '0' || state.pending_count.is_some())
    {
        let digit = ch as usize - '0' as usize;
        state.pending_count = Some(state.pending_count.unwrap_or(0) * 10 + digit);
        return VimAction::Consumed;
    }

    let raw_count = state.pending_count.take();

    // --- Phase 2: Operator-pending mode ---
    if let Some(op) = state.pending_operator {
        let combined = combine_counts(state.pending_op_count.take(), raw_count);
        // The change records the product of both counts (`2d3w` = `6dw`),
        // as neovim's redo buffer does.
        state.record_count(combined);
        // A doubled operator (`g??`) is a line operator, not a search.
        let doubled = key.code == KeyCode::Char(op);
        if !doubled && let Some(action) = search_key(textarea, state, key, combined, caps) {
            return action;
        }
        return handle_operator_pending(textarea, state, op, key, combined);
    }

    // A count typed before `"x` multiplies the one after it (`2"a3p`).
    let raw_count = combine_counts(state.pending_op_count.take(), raw_count);
    let count = raw_count.unwrap_or(1);

    // --- Phase 2b: Visual mode handling ---
    if let Some(action) = search_key(textarea, state, key, raw_count, caps) {
        return action;
    }
    if state.visual.is_some() {
        return handle_visual_mode(textarea, state, key, raw_count, wrap_width, caps);
    }

    // --- Phase 3: Normal key dispatch ---
    if plain && let Some(motion) = motion_for_key(key) {
        // A motion does not use the register; neovim drops it.
        state.pending_register = None;
        return run_normal_motion(textarea, state, motion, raw_count, wrap_width);
    }
    let result = match key.code {
        // `CTRL-Q`: blockwise visual mode (`CTRL-V` pastes the clipboard on
        // every surface, #6585 S12).
        KeyCode::Char('q')
            if key.modifiers.contains(KeyModifiers::CONTROL) && caps.has(VimCap::VisualBlock) =>
        {
            enter_visual(textarea, state, VisualMode::Block, raw_count);
            VimAction::Consumed
        }
        // Visual mode entry
        // `v` / `V`; a count selects that many characters or lines, or
        // [count] times the last visual operation's size (`1v`).
        KeyCode::Char(ch @ ('v' | 'V')) if plain => {
            let mode = if ch == 'v' {
                VisualMode::Char
            } else {
                VisualMode::Line
            };
            enter_visual(textarea, state, mode, raw_count);
            VimAction::Consumed
        }

        KeyCode::Char('g') if plain => {
            state.pending_g = true;
            // Keep the count for 5gg / 2ge, and the wanted column for `gg`.
            state.pending_count = raw_count;
            return VimAction::Consumed;
        }

        // #1380: CTRL-A / CTRL-X: add or subtract [count] (#6585 S6). The `a` and
        // #1380: `x` arms below take the plain key only, so a chord never reaches them.
        KeyCode::Char(c @ ('a' | 'x'))
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && (c == 'x' || caps.has(VimCap::Increment)) =>
        {
            state.start_recording(key, raw_count);
            if normal_add_sub(textarea, c == 'x', count as u64) {
                state.finalize_change();
                let at = textarea.cursor_pos();
                marks::set_changed(state, at, at);
                marks::set_last_change(state, (at.0, 0));
            } else {
                state.recording_change = None;
                state.beep();
            }
            VimAction::Consumed
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => VimAction::Unhandled,

        // Direct editing: each is an operator over a kernel motion.
        KeyCode::Char('x') if plain => direct(textarea, state, key, 'd', Motion::Right, raw_count),
        KeyCode::Char('X') if plain && caps.has(VimCap::DeleteCharBefore) => {
            direct(textarea, state, key, 'd', Motion::Left, raw_count)
        }
        KeyCode::Char('s') if plain => direct(textarea, state, key, 'c', Motion::Right, raw_count),
        KeyCode::Char('D') if plain => {
            direct(textarea, state, key, 'd', Motion::LineEnd, raw_count)
        }
        KeyCode::Char('C') if plain => {
            direct(textarea, state, key, 'c', Motion::LineEnd, raw_count)
        }
        // Neovim's default `Y` is `y$`.
        KeyCode::Char('Y') if plain => {
            direct(textarea, state, key, 'y', Motion::LineEnd, raw_count)
        }
        KeyCode::Char('S') if plain => {
            state.start_recording(key, raw_count);
            run_line_operator(textarea, state, 'c', raw_count)
        }
        // Put [count] times from the pending register or the unnamed one.
        // A put is a change: `.` puts again, from the next numbered
        // register after `"1p`.
        KeyCode::Char(ch @ ('p' | 'P')) if plain => {
            state.start_recording(key, raw_count);
            let action = normal_put(textarea, state, ch == 'p', false, count);
            state.finalize_change();
            action
        }
        // `"x`: name the register for the next yank, delete or put.
        KeyCode::Char('"') if plain => {
            state.pending_register_prefix = true;
            state.pending_op_count = raw_count;
            VimAction::Consumed
        }
        KeyCode::Char('r') if plain => {
            state.start_recording(key, raw_count);
            state.pending_replace = true;
            // Keep the count for 3rx.
            state.pending_count = raw_count;
            VimAction::Consumed
        }
        // `[count]J` joins [count] lines, at least two (`:h J`).
        KeyCode::Char('J') if plain => normal_join(textarea, state, key, raw_count, true),
        KeyCode::Char('~') if plain => {
            state.start_recording(key, raw_count);
            let from = textarea.cursor_pos();
            if normal_tilde(textarea, count) {
                state.finalize_change();
                let end = (
                    from.0,
                    textarea.cursor_pos().1.saturating_sub(1).max(from.1),
                );
                marks::set_changed(state, from, end);
            } else {
                state.recording_change = None;
                state.beep();
            }
            VimAction::Consumed
        }

        // [count]u / [count]CTRL-R walk the engine's history; U restores
        // the last changed line (#6585 S7, neovim `undo.c`).
        KeyCode::Char('u') if plain => {
            state.undo.step(textarea, true, count, state.desired_col);
            VimAction::Consumed
        }
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.undo.step(textarea, false, count, state.desired_col);
            VimAction::Consumed
        }
        KeyCode::Char('U') if plain => {
            state.undo.undo_line(textarea);
            VimAction::Consumed
        }

        // Mode transitions. The count repeats the typed text when insert
        // mode ends (`3ihi<Esc>`), and the insert is a change for `.`.
        KeyCode::Char(ch @ ('i' | 'a' | 'A' | 'I' | 'o' | 'O')) if plain => {
            state.start_recording(key, raw_count);
            open_insert(textarea, ch, editor_ctx);
            VimAction::EnteredInsert
        }
        // `R`: Replace mode, [count] times (#6585 S10), except where an RSI
        // binding owns `R`.
        KeyCode::Char('R') if plain && caps.has(VimCap::ReplaceMode) => {
            state.start_recording(key, raw_count);
            state.replace_next = true;
            VimAction::EnteredInsert
        }

        // f/t/F/T char search: wait for the target, keeping the count.
        KeyCode::Char(ch @ ('f' | 't' | 'F' | 'T')) if plain => {
            state.pending_char_search_dir = Some(match ch {
                'f' => CharSearchDir::ForwardTo,
                't' => CharSearchDir::ForwardTill,
                'F' => CharSearchDir::BackwardTo,
                _ => CharSearchDir::BackwardTill,
            });
            state.pending_count = raw_count;
            VimAction::Consumed
        }

        // `&`: neovim's default mapping `:&&<CR>`, the last `:s` with its
        // flags on the cursor line (an ex command, so not repeated by `.`).
        KeyCode::Char('&') if plain => {
            repeat_substitute(textarea, state, false);
            VimAction::Consumed
        }
        KeyCode::Char(':') if plain && caps.has(VimCap::CmdLine) => {
            cmdline::open(textarea, state, CmdLineKind::Ex, raw_count)
        }

        // Dot repeat; a count replaces the change's own (`3.`).
        KeyCode::Char('.') if plain => dot_repeat(textarea, state, raw_count, editor_ctx),

        // Marks and macros (#6585 S11).
        // Waiting for the mark keeps the wanted column (`jmaj`).
        KeyCode::Char(c @ ('m' | '\'' | '`')) if plain => {
            state.pending_mark = Some(mark_key(c));
            return VimAction::Consumed;
        }
        KeyCode::Char('q') if plain && caps.has(VimCap::MacroRecord) => handle_q(state),
        KeyCode::Char('@') if plain => handle_at(state, raw_count),

        // Operator-pending triggers. `>` / `<` shift (#6585 S6), except where
        // an RSI binding owns them.
        KeyCode::Char(op @ ('d' | 'c' | 'y' | '>' | '<'))
            if plain && (matches!(op, 'd' | 'c' | 'y') || caps.has(VimCap::Shift)) =>
        {
            state.start_recording(key, raw_count);
            state.pending_operator = Some(op);
            // The count before the operator multiplies the motion's count.
            state.pending_op_count = raw_count;
            VimAction::Consumed
        }

        _ => VimAction::Unhandled,
    };

    // Any key that didn't early-return (i.e., not a motion) clears curswant.
    state.desired_col = None;
    // The register waits only for a command still being typed (`"ad`,
    // `"ag`, `""`); any other command drops it, as neovim's clearop does.
    if state.pending_operator.is_none() && !state.pending_g && !state.pending_register_prefix {
        state.pending_register = None;
    }
    result
}

/// The search keys (#6585 S8): `/` and `?` open the command line, `n` `N`
/// `*` `#` search, in normal, operator-pending and visual mode. A surface
/// whose RSI binding owns `/`, `?` or `n` leaves the cap off. `None` for any
/// other key.
fn search_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    raw_count: Option<usize>,
    caps: VimCaps,
) -> Option<VimAction> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    let KeyCode::Char(ch) = key.code else {
        return None;
    };
    let allowed = match ch {
        '/' => caps.has(VimCap::Search),
        '?' => caps.has(VimCap::SearchBackward),
        'n' | 'N' => caps.has(VimCap::SearchRepeat),
        '*' | '#' => true,
        _ => false,
    };
    if !allowed {
        return None;
    }
    if state.pending_operator.is_some() {
        state.record_key(key);
    } else {
        state.pending_register = None;
    }
    // Visual `*` and `#` search for the selected text (#6585 S9).
    if state.visual.is_some() && matches!(ch, '*' | '#') {
        return Some(visual_star(textarea, state, ch == '*', raw_count));
    }
    Some(match ch {
        '/' | '?' => {
            let kind = CmdLineKind::Search { forward: ch == '/' };
            cmdline::open(textarea, state, kind, raw_count)
        }
        'n' | 'N' => run_search_motion(textarea, state, raw_count, |lines, at, count| {
            search_next(lines, at, ch == 'N', count)
        }),
        _ => run_search_motion(textarea, state, raw_count, |lines, at, count| {
            search_word(lines, at, ch == '*', true, count)
        }),
    })
}

/// What `m`, `'` or `` ` `` waits for.
pub(super) fn mark_key(c: char) -> MarkKey {
    match c {
        'm' => MarkKey::Set,
        '\'' => MarkKey::Line,
        _ => MarkKey::Exact,
    }
}

/// The mark name after `m`, `'` or `` ` `` (#6585 S11), in normal, visual
/// or operator-pending mode. A mark that is not set (or whose line is gone)
/// fails: the operator is cancelled and a running macro stops.
fn handle_mark_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    kind: MarkKey,
    key: KeyEvent,
    wrap_width: Option<usize>,
) -> VimAction {
    let name = match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    };
    if kind == MarkKey::Set {
        let cursor = textarea.cursor_pos();
        if !name.is_some_and(|name| marks::set_mark(state, name, cursor)) {
            state.beep();
        }
        return VimAction::Consumed;
    }
    let Some(name) = name.filter(|&n| marks::is_jump_name(n)) else {
        state.beep();
        if state.pending_operator.is_some() {
            return cancel_operator(textarea, state);
        }
        return VimAction::Consumed;
    };
    let lines = textarea.lines();
    let set = marks::mark_pos(state, name).and_then(|pos| marks::checked(lines, pos));
    if set.is_none() {
        state.message = Some(if marks::mark_pos(state, name).is_some() {
            "E19: Mark has invalid line number".to_string()
        } else {
            "E20: Mark not set".to_string()
        });
    }
    let motion = Motion::Mark {
        name,
        line: kind == MarkKey::Line,
    };
    let raw_count = state.pending_count.take();
    if let Some(op) = state.pending_operator {
        state.record_key(key);
        return run_operator_motion(textarea, state, op, motion, raw_count);
    }
    state.pending_register = None;
    if state.visual.is_some() {
        return run_visual_motion(textarea, state, motion, raw_count, wrap_width);
    }
    run_normal_motion(textarea, state, motion, raw_count, wrap_width)
}

/// A one-key change that is an operator over a motion (`x` = `dl`, `X` =
/// `dh`, `s` = `cl`, `D` = `d$`, `C` = `c$`, `Y` = `y$`).
fn direct(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    op: char,
    motion: Motion,
    raw_count: Option<usize>,
) -> VimAction {
    if op != 'y' {
        state.start_recording(key, raw_count);
    }
    // An empty range (s on an empty line, C at a line end) still enters
    // insert mode; a failed motion (3C on the last line) aborts.
    run_operator_motion(textarea, state, op, motion, raw_count)
}

/// Place the cursor for insert command `ch` (`i a A I o O`); `o` / `O` open
/// the new line, auto-indented when `editor_ctx` is given.
pub(super) fn open_insert(
    textarea: &mut TextArea<'static>,
    ch: char,
    editor_ctx: Option<&FileEditorCtx<'_>>,
) {
    match ch {
        'a' => textarea.move_data_cursor(CursorMove::Forward),
        'A' => textarea.move_data_cursor(CursorMove::End),
        'I' => move_to_first_non_blank(textarea),
        'o' => {
            let indent =
                editor_ctx.map_or_else(String::new, |ctx| compute_open_below_indent(textarea, ctx));
            textarea.move_data_cursor(CursorMove::End);
            textarea.insert_newline();
            textarea.insert_str(&indent);
        }
        'O' => {
            let indent =
                editor_ctx.map_or_else(String::new, |ctx| compute_open_above_indent(textarea, ctx));
            textarea.move_data_cursor(CursorMove::Head);
            textarea.insert_newline();
            textarea.move_data_cursor(CursorMove::Up);
            textarea.insert_str(&indent);
        }
        _ => {}
    }
}

/// Handle the second key after 'g' prefix (gg, ge, gE, gp, gP, gJ and the
/// case operators g~ gu gU g?; in visual mode also g CTRL-A / g CTRL-X).
fn handle_g_prefix(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    wrap_width: Option<usize>,
    caps: VimCaps,
) -> VimAction {
    let raw_count = state.pending_count.take();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    // Only `gg` goes to the wanted column; every other g command drops it.
    let want_col = state.desired_col.take();
    if state.visual.is_some() {
        let edit = match key.code {
            KeyCode::Char('J') => Some(VisualEdit::Join(false)),
            KeyCode::Char(op @ ('~' | 'u' | 'U' | '?')) if !ctrl => Some(VisualEdit::Case(op)),
            KeyCode::Char(c @ ('a' | 'x')) if ctrl && (c == 'x' || caps.has(VimCap::Increment)) => {
                Some(VisualEdit::AddSub {
                    subtract: c == 'x',
                    progressive: true,
                })
            }
            _ => None,
        };
        if let Some(edit) = edit {
            return run_visual_edit(textarea, state, edit, raw_count.unwrap_or(1));
        }
    } else {
        match key.code {
            KeyCode::Char('J') => {
                state.start_recording(KeyEvent::from(KeyCode::Char('g')), raw_count);
                return normal_join(textarea, state, key, raw_count, false);
            }
            // g~ gu gU g?: case operators waiting for a motion (#6585 S6).
            KeyCode::Char(op @ ('~' | 'u' | 'U' | '?')) if !ctrl => {
                state.start_recording(KeyEvent::from(KeyCode::Char('g')), raw_count);
                state.record_key(key);
                state.pending_operator = Some(op);
                state.pending_op_count = raw_count;
                return VimAction::Consumed;
            }
            // gi: insert where insert mode was last left (the `'^` mark),
            // repeated by `.` as `i`; gI: insert in column 0 (#6585 S10).
            KeyCode::Char('i') if !ctrl => {
                if let Some((row, col)) = state.insert_exit {
                    let row = row.min(textarea.lines().len() - 1);
                    let len = textarea.lines()[row].chars().count();
                    move_cursor_to(textarea, row, col.min(len));
                }
                state.start_recording(key, raw_count);
                return VimAction::EnteredInsert;
            }
            KeyCode::Char('I') if !ctrl => {
                state.start_recording(KeyEvent::from(KeyCode::Char('g')), raw_count);
                state.record_key(key);
                let row = textarea.cursor_pos().0;
                move_cursor_to(textarea, row, 0);
                return VimAction::EnteredInsert;
            }
            // g&: `:%s//~/&`, the last substitute on every line.
            KeyCode::Char('&') if !ctrl => {
                state.pending_register = None;
                repeat_substitute(textarea, state, true);
                return VimAction::Consumed;
            }
            // g- / g+: back and forward along the timeline. With a linear
            // history that is the same walk as u / CTRL-R (#6585 S7).
            KeyCode::Char(c @ ('-' | '+')) if !ctrl => {
                state.pending_register = None;
                let count = raw_count.unwrap_or(1);
                state
                    .undo
                    .step(textarea, c == '-', count, state.desired_col);
                return VimAction::Consumed;
            }
            _ => {}
        }
    }
    // gn / gN select the next match; g* / g# search without word bounds.
    match key.code {
        KeyCode::Char(c @ ('n' | 'N')) if !ctrl => {
            state.pending_register = None;
            return run_gn(textarea, state, c == 'n', raw_count);
        }
        // gv: the last selection again (swapped with the current one).
        KeyCode::Char('v') if !ctrl => {
            state.pending_register = None;
            reselect_last(textarea, state);
            return VimAction::Consumed;
        }
        KeyCode::Char(c @ ('*' | '#')) if !ctrl && state.visual.is_some() => {
            return visual_star(textarea, state, c == '*', raw_count);
        }
        KeyCode::Char(c @ ('*' | '#')) if !ctrl => {
            state.pending_register = None;
            return run_search_motion(textarea, state, raw_count, |lines, at, count| {
                search_word(lines, at, c == '*', false, count)
            });
        }
        _ => {}
    }
    let motion = match key.code {
        KeyCode::Char('g') => Motion::GotoFirstLine,
        KeyCode::Char('e') => Motion::WordEndBackward(false),
        KeyCode::Char('E') => Motion::WordEndBackward(true),
        // gp / gP: put, leaving the cursor just after the new text.
        KeyCode::Char(ch @ ('p' | 'P')) => {
            let count = raw_count.unwrap_or(1);
            if state.visual.is_some() {
                return visual_put(textarea, state, ch == 'P', true, count);
            }
            state.start_recording(KeyEvent::from(KeyCode::Char('g')), raw_count);
            state.record_key(key);
            let action = normal_put(textarea, state, ch == 'p', true, count);
            state.finalize_change();
            return action;
        }
        // Unknown g-sequence: cancel and swallow it.
        _ => {
            state.pending_register = None;
            return VimAction::Consumed;
        }
    };
    state.pending_register = None;
    if motion == Motion::GotoFirstLine {
        state.desired_col = want_col;
    }
    if state.visual.is_some() {
        return run_visual_motion(textarea, state, motion, raw_count, wrap_width);
    }
    run_normal_motion(textarea, state, motion, raw_count, wrap_width)
}

/// `[count]J` (`insert_space`) or `[count]gJ`: a change for `.`. A `gJ`
/// caller has already recorded its `g`.
fn normal_join(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    raw_count: Option<usize>,
    insert_space: bool,
) -> VimAction {
    if insert_space {
        state.start_recording(key, raw_count);
    } else {
        state.record_key(key);
    }
    let row = textarea.cursor_pos().0;
    let first_len = textarea.lines()[row].chars().count();
    if join_rows(textarea, row, raw_count.unwrap_or(1), insert_space) {
        state.finalize_change();
        let new_len = textarea.lines()[row].chars().count();
        marks::set_changed(state, (row, first_len), (row, new_len));
        marks::set_last_change(state, (row + 1, 0));
    } else {
        state.recording_change = None;
        state.beep();
    }
    VimAction::Consumed
}

/// `[count]~` ('notildeop', neovim's `n_swapchar`): switch the case of
/// [count] characters and move past them, stopping on the last character
/// of the line. Fails on an empty line.
fn normal_tilde(textarea: &mut TextArea<'static>, count: usize) -> bool {
    let (row, col) = textarea.cursor_pos();
    let len = textarea.lines()[row].chars().count();
    if len == 0 {
        return false;
    }
    let end = (col + count.max(1)).min(len);
    let range = OpRange::Chars {
        start: Pos::new(row, col),
        end: Pos::new(row, end),
    };
    apply_edit_op(textarea, '~', range, col, 1, IndentStyle::default());
    // After insert-mode `CTRL-O` the cursor may stay past the line end.
    let last = if restart_edit() { len } else { len - 1 };
    move_cursor_to(textarea, row, end.min(last));
    true
}

/// Replace [count] characters after the 'r' prefix (`3rx`); `r<CR>`
/// replaces them with one line break. Fails, unchanged, when fewer than
/// [count] characters remain on the line.
fn handle_replace_char(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
) -> VimAction {
    if state.visual.is_some() {
        return visual_replace(textarea, state, key);
    }
    let count = state.pending_count.take().unwrap_or(1).max(1);
    let replacement = match key.code {
        KeyCode::Char(ch) => Some(ch),
        KeyCode::Enter => None,
        _ => {
            state.recording_change = None;
            return VimAction::Consumed;
        }
    };
    let (row, col) = textarea.cursor_pos();
    if col + count > textarea.lines()[row].chars().count() {
        state.recording_change = None;
        state.beep();
        return VimAction::Consumed;
    }
    state.record_key(key);
    marks::set_changed(state, (row, col), (row, col + count - 1));
    for _ in 0..count {
        textarea.delete_next_char();
    }
    match replacement {
        Some(ch) => {
            textarea.insert_str(ch.to_string().repeat(count));
            move_cursor_to(textarea, row, col + count - 1);
        }
        None => textarea.insert_newline(),
    }
    state.finalize_change();
    VimAction::Consumed
}

#[cfg(test)]
mod tests {
    use super::super::tests::drive;
    use super::*;

    #[test]
    fn direct_edits_take_counts() {
        for (text, start, keys, expected, cursor, action) in [
            (
                "hello world",
                (0, 6),
                "Y",
                "hello world",
                (0, 6),
                VimAction::Consumed,
            ),
            (
                "ab\ncd\nef",
                (0, 1),
                "2D",
                "a\nef",
                (0, 0),
                VimAction::Consumed,
            ),
            (
                "ab\ncd\nef",
                (0, 1),
                "2C",
                "a\nef",
                (0, 1),
                VimAction::EnteredInsert,
            ),
            (
                "  a\nb\nc",
                (0, 0),
                "2S",
                "  \nc",
                (0, 2),
                VimAction::EnteredInsert,
            ),
            ("abcd", (0, 1), "2rz", "azzd", (0, 2), VimAction::Consumed),
            ("abcd", (0, 3), "3X", "d", (0, 0), VimAction::Consumed),
            ("abcd", (0, 1), "3x", "a", (0, 0), VimAction::Consumed),
            (
                "a\nb\nc\nd",
                (0, 0),
                "3gg",
                "a\nb\nc\nd",
                (2, 0),
                VimAction::Consumed,
            ),
        ] {
            let (after, at, got, _) = drive(text, start, keys, None);
            assert_eq!(after, expected, "{keys}");
            assert_eq!(at, cursor, "{keys}");
            assert_eq!(got, action, "{keys}");
        }
    }
}
