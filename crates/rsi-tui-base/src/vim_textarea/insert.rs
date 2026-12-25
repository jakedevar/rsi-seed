//! Insert and Replace mode keys (#6585 S10), ported from neovim's `edit.c`
//! (`ins_bs`, `ins_shift`, `change_indent`, `ins_reg`, `ins_ctrl_o`,
//! `ins_copychar`, `get_literal`, `stuff_inserted`, `stop_arrow`) and the
//! Replace stack (`replace_push`, `replace_do_bs`), with neovim's defaults:
//! 'backspace' indent,eol,start, 'smarttab', and 'autoindent' for `CTRL-U`.
//! 'shiftwidth' and 'expandtab' are the surface's indent style ('tabstop' 8
//! when it indents with spaces, as in the shift operators).
//!
//! - `<BS>` / `CTRL-H`, `CTRL-W`, `CTRL-U` delete before the cursor and join
//!   lines at column 0. `CTRL-W` and `CTRL-U` stop once where the insert
//!   started; `CTRL-U` keeps the indent. `<BS>` in the indent goes back to
//!   the previous 'shiftwidth' stop. `<Del>` deletes under the cursor.
//! - `CTRL-T` / `CTRL-D` add or remove one 'shiftwidth' of indent (rounded),
//!   keeping the cursor on its character; `0 CTRL-D` and `^ CTRL-D` delete
//!   the whole indent.
//! - `CTRL-R {reg}` (and `CTRL-R CTRL-R {reg}`) insert a register as typed;
//!   `CTRL-R CTRL-O` / `CTRL-P` insert it literally, a linewise register
//!   above the cursor line. `".` `"/` `":` are readable here.
//! - `CTRL-A` inserts the last inserted text again, `CTRL-@` does so and
//!   leaves insert mode. `CTRL-E` / `CTRL-Y` copy the character below /
//!   above the cursor. `CTRL-V` / `CTRL-Q` insert the next key literally,
//!   or a character by number (`065`, `x41`, `o101`, `u00e9`, `U0001F600`).
//! - `CTRL-J` is a line break. `<Insert>` switches between insert and
//!   Replace mode.
//! - `CTRL-O` runs one normal-mode command and returns to insert mode.
//! - Replace mode (`R`) overtypes; `<BS>` puts the overtyped character
//!   back, deletes one typed past the old end and only moves over text not
//!   typed in this session. `<CR>` breaks the line without overtyping.
//!
//! Every key is recorded as typed, so `.`, a count and `CTRL-A` replay it
//! through this same code. Keys whose text depends on the moment (`CTRL-R`,
//! `CTRL-E`, `CTRL-Y`, `CTRL-A`, a literal) record the characters they put
//! in, as neovim's redo buffer does; `CTRL-R CTRL-O` records its keys.
//! Other keys fall through to the textarea's own bindings.

use super::caps::{VimCap, VimCaps};
use super::edit_ops::{replace_rows, set_indent, tab_stop, vcol_of};
use super::motions::move_cursor_to;
use super::registers::{RegKind, is_valid_name, last_insert, read_register};
use super::search::with_globals;
use super::state::{ChangeRecord, InsertPiece, VimState};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::{CursorMove, TextArea};

/// One insert or Replace session (neovim's `Insstart`, `Insstart_orig`,
/// `arrow_used`, `ins_need_undo` and the replace stack).
#[derive(Debug, Clone)]
pub struct InsertSession {
    /// Where the insert started; moved by a cursor key and by a join.
    start: (usize, usize),
    /// Where `CTRL-W` and `CTRL-U` stop once (neovim's `Insstart_orig`).
    start_orig: (usize, usize),
    update_orig: bool,
    arrow_used: bool,
    need_undo: bool,
    /// Replace mode: typed characters overtype.
    pub replace: bool,
    /// The character each Replace-mode key overtyped; `None` for one typed
    /// past the old end or a line break.
    replace_stack: Vec<Option<char>>,
    /// The previous key, for `0 CTRL-D`.
    last_key: Option<KeyEvent>,
    pending: Option<Pending>,
}

impl InsertSession {
    fn new(cursor: (usize, usize), replace: bool) -> Self {
        Self {
            start: cursor,
            start_orig: cursor,
            update_orig: true,
            arrow_used: false,
            need_undo: true,
            replace,
            replace_stack: Vec::new(),
            last_key: None,
            pending: None,
        }
    }

    /// A cursor key moved the cursor (neovim's `start_arrow`).
    pub(super) fn arrow_moved(&mut self) {
        self.arrow_used = true;
        self.replace_stack.clear();
    }
}

/// A key that waits for another one.
#[derive(Debug, Clone)]
enum Pending {
    /// After `CTRL-R`; `Some(R | O | P)` after a second `CTRL-R` / `CTRL-O`
    /// / `CTRL-P`.
    Register(Option<char>),
    /// After `CTRL-V` / `CTRL-Q`.
    Literal(Literal),
}

/// A literal being read (neovim's `get_literal`).
#[derive(Debug, Clone, Copy, Default)]
struct Literal {
    /// `x` `X` `o` `O` `u` `U`, or `None` for decimal.
    base: Option<char>,
    value: u32,
    digits: u32,
}

/// `CTRL-O` is running one normal-mode command (neovim's `restart_edit`).
#[derive(Debug, Clone)]
pub struct CtrlO {
    /// The cursor was past the line end (neovim's `ins_at_eol`).
    at_eol: bool,
    row: usize,
    replace: bool,
    /// What `.` repeats meanwhile: the change before the insert.
    pub(super) dot_change: Option<ChangeRecord>,
}

/// What an insert-mode key did, for the surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    /// The key was handled; insert mode goes on.
    Handled,
    /// Leave insert mode as `Esc` does (`CTRL-@`, or `Esc` after a literal
    /// number).
    Stop,
    /// Switch to normal mode for one command (`CTRL-O`); the surface calls
    /// [`resume_after_ctrl_o`] after each normal-mode key.
    CtrlO,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bs {
    Char,
    Word,
    Line,
}

fn ctrl(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn plain(key: KeyEvent) -> bool {
    key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

fn line_chars(textarea: &TextArea<'static>, row: usize) -> Vec<char> {
    textarea.lines()[row].chars().collect()
}

fn line_len(textarea: &TextArea<'static>, row: usize) -> usize {
    textarea.lines()[row].chars().count()
}

fn blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// neovim's `mb_get_class`: 0 blank, 1 punctuation, 2 word.
fn class(c: Option<char>) -> u8 {
    match c {
        None => 0,
        Some(c) if c.is_whitespace() => 0,
        Some(c) if is_word(c) => 2,
        Some(_) => 1,
    }
}

/// A key or chord waits for its next key (`CTRL-R`, `CTRL-Q`): the surface
/// gives that key to [`insert_key`] before its own bindings, `Esc` too.
pub fn insert_pending(state: &VimState) -> bool {
    state.insert.as_ref().is_some_and(|s| s.pending.is_some())
}

/// The running insert session is Replace mode (or the next one will be).
pub fn in_replace_mode(state: &VimState) -> bool {
    state
        .insert
        .as_ref()
        .map_or(state.replace_next, |s| s.replace)
}

fn ensure_session(textarea: &TextArea<'static>, state: &mut VimState) {
    if state.insert.is_none() {
        let replace = std::mem::take(&mut state.replace_next);
        state.insert = Some(InsertSession::new(textarea.cursor_pos(), replace));
    }
}

fn session(state: &mut VimState) -> &mut InsertSession {
    state
        .insert
        .get_or_insert_with(|| InsertSession::new((0, 0), false))
}

/// One insert-mode key the operator typed. The surface keeps `Esc`,
/// submit, the suggestion popup and the cursor keys; everything else
/// comes here.
pub fn insert_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    caps: VimCaps,
) -> InsertOutcome {
    ensure_session(textarea, state);
    let before = textarea.cursor_pos();
    let rows = textarea.lines().len();
    let line = textarea.lines()[before.0].clone();
    let outcome = run_key(textarea, state, key, caps);
    // `'.`: where this key changed the text (#6585 S11).
    let after = textarea.cursor_pos();
    if textarea.lines().len() != rows || textarea.lines().get(before.0) != Some(&line) {
        super::marks::set_last_change(state, before.min(after));
    }
    outcome
}

impl InsertSession {
    /// Where the insert started (neovim's `Insstart`), for the `'[` mark.
    pub(super) fn start(&self) -> (usize, usize) {
        self.start
    }
}

/// Replay one recorded piece (`.`, a count, `CTRL-A`).
pub(super) fn play_piece(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    piece: &InsertPiece,
) {
    ensure_session(textarea, state);
    match piece {
        InsertPiece::Key(key) => {
            run_key(textarea, state, *key, VimCaps::ALL);
        }
        InsertPiece::Move(step) => {
            textarea.move_data_cursor(*step);
            state.record_insert_move(*step);
        }
        InsertPiece::Replace { back, text } => {
            for _ in 0..*back {
                textarea.delete_char();
            }
            textarea.insert_str(text);
            state.record_insert_replace(*back, text);
        }
    }
}

/// neovim's `stop_arrow`: the first edit after a cursor key starts the
/// insert (and the change `.` repeats) over at the cursor.
fn stop_arrow(textarea: &TextArea<'static>, state: &mut VimState) {
    let cursor = textarea.cursor_pos();
    let s = session(state);
    if s.arrow_used {
        s.start = cursor;
        if cursor.1 > s.start_orig.1 && !s.need_undo {
            s.update_orig = false;
        }
        s.arrow_used = false;
        s.need_undo = false;
        state.restart_insert_recording();
    } else {
        s.need_undo = false;
    }
}

fn run_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    caps: VimCaps,
) -> InsertOutcome {
    {
        let s = session(state);
        if s.update_orig {
            s.start_orig = s.start;
        }
    }
    if let Some(pending) = session(state).pending.take() {
        return run_pending(textarea, state, pending, key, caps);
    }
    let outcome = dispatch(textarea, state, key, caps);
    if let Some(s) = state.insert.as_mut() {
        s.last_key = Some(key);
    }
    outcome
}

fn dispatch(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
    caps: VimCaps,
) -> InsertOutcome {
    match key.code {
        KeyCode::Char(c) if plain(key) => {
            stop_arrow(textarea, state);
            state.record_insert_key(key);
            type_char(textarea, session(state), c);
        }
        KeyCode::Enter if !ctrl(key) => newline(textarea, state, key),
        KeyCode::Char('j' | 'm') if ctrl(key) => newline(textarea, state, key),
        KeyCode::Backspace if plain(key) => {
            state.record_insert_key(key);
            backspace(textarea, state, Bs::Char);
        }
        KeyCode::Char('h') if ctrl(key) => {
            state.record_insert_key(key);
            backspace(textarea, state, Bs::Char);
        }
        KeyCode::Char('w') if ctrl(key) => {
            state.record_insert_key(key);
            backspace(textarea, state, Bs::Word);
        }
        KeyCode::Char('u') if ctrl(key) => {
            state.record_insert_key(key);
            backspace(textarea, state, Bs::Line);
        }
        KeyCode::Delete if plain(key) => {
            stop_arrow(textarea, state);
            state.record_insert_key(key);
            textarea.delete_next_char();
        }
        KeyCode::Char(c @ ('t' | 'd')) if ctrl(key) => {
            stop_arrow(textarea, state);
            state.record_insert_key(key);
            let last = session(state).last_key;
            let zero =
                matches!(last, Some(k) if plain(k) && matches!(k.code, KeyCode::Char('0' | '^')));
            if c == 'd' && zero && textarea.cursor_pos().1 > 0 {
                textarea.delete_char();
                shift_indent(textarea, state, None);
            } else {
                shift_indent(textarea, state, Some(c == 'd'));
            }
        }
        KeyCode::Char('r') if ctrl(key) => {
            session(state).pending = Some(Pending::Register(None));
        }
        KeyCode::Char(c @ ('v' | 'q'))
            if ctrl(key) && (c == 'v' || caps.has(VimCap::InsertLiteral)) =>
        {
            session(state).pending = Some(Pending::Literal(Literal::default()));
        }
        KeyCode::Char('a') if ctrl(key) => insert_last(textarea, state),
        KeyCode::Char('@' | ' ') if ctrl(key) => {
            insert_last(textarea, state);
            return InsertOutcome::Stop;
        }
        KeyCode::Null => {
            insert_last(textarea, state);
            return InsertOutcome::Stop;
        }
        KeyCode::Char(c @ ('e' | 'y')) if ctrl(key) => {
            if let Some(ch) = copy_char(textarea, state, c == 'e') {
                insert_typed(textarea, state, ch);
            }
        }
        KeyCode::Char('o') if ctrl(key) => {
            start_ctrl_o(textarea, state);
            return InsertOutcome::CtrlO;
        }
        KeyCode::Insert => {
            state.record_insert_key(key);
            let s = session(state);
            s.replace = !s.replace;
        }
        _ => {
            stop_arrow(textarea, state);
            state.record_insert_key(key);
            textarea.input(key);
        }
    }
    InsertOutcome::Handled
}

/// A character typed: inserted, or in Replace mode put over the character
/// under the cursor (the old one is kept for `<BS>`).
fn type_char(textarea: &mut TextArea<'static>, s: &mut InsertSession, c: char) {
    if c == '\n' {
        textarea.insert_newline();
        if s.replace {
            s.replace_stack.push(None);
        }
        return;
    }
    if s.replace {
        let (row, col) = textarea.cursor_pos();
        let old = textarea.lines()[row].chars().nth(col);
        if old.is_some() {
            textarea.delete_next_char();
        }
        s.replace_stack.push(old);
    }
    textarea.insert_char(c);
}

/// A character a key put in (`CTRL-R`, `CTRL-E`, a literal): typed, and
/// recorded as that character.
fn insert_typed(textarea: &mut TextArea<'static>, state: &mut VimState, c: char) {
    stop_arrow(textarea, state);
    let key = if c == '\n' {
        KeyEvent::from(KeyCode::Enter)
    } else {
        KeyEvent::from(KeyCode::Char(c))
    };
    state.record_insert_key(key);
    type_char(textarea, session(state), c);
}

fn newline(textarea: &mut TextArea<'static>, state: &mut VimState, key: KeyEvent) {
    stop_arrow(textarea, state);
    state.record_insert_key(key);
    type_char(textarea, session(state), '\n');
}

/// One character back: deleted, or in Replace mode the overtyped one put
/// back (neovim's `replace_do_bs`); with nothing on the stack the cursor
/// only moves.
fn bs_one(textarea: &mut TextArea<'static>, s: &mut InsertSession) {
    if !s.replace {
        textarea.delete_char();
        return;
    }
    match s.replace_stack.pop() {
        Some(Some(old)) => {
            textarea.move_data_cursor(CursorMove::Back);
            textarea.delete_next_char();
            textarea.insert_char(old);
            textarea.move_data_cursor(CursorMove::Back);
        }
        Some(None) => {
            textarea.delete_char();
        }
        None => textarea.move_data_cursor(CursorMove::Back),
    }
}

/// neovim's `ins_bs` for `<BS>` / `CTRL-H`, `CTRL-W` and `CTRL-U`.
fn backspace(textarea: &mut TextArea<'static>, state: &mut VimState, mode: Bs) {
    let (row, col) = textarea.cursor_pos();
    if row == 0 && col == 0 {
        return;
    }
    stop_arrow(textarea, state);
    let style = state.indent_style;
    let s = session(state);
    if col == 0 {
        // Join with the line above; Replace mode only moves over a line
        // break it did not type.
        let start_row = s.start.0;
        if row == start_row {
            s.start = (row - 1, line_len(textarea, row - 1));
        }
        if s.replace {
            s.replace_stack.pop();
        }
        if s.replace && row <= start_row {
            let len = line_len(textarea, row - 1);
            move_cursor_to(textarea, row - 1, len);
        } else {
            textarea.delete_char();
        }
    } else {
        let line = line_chars(textarea, row);
        let in_indent = line[..col].iter().all(|&c| blank(c));
        let mut mincol = 0;
        if mode == Bs::Line {
            // 'autoindent': CTRL-U keeps the indent.
            let first = line.iter().take_while(|&&c| blank(c)).count();
            if first < col {
                mincol = first;
            }
        }
        if mode == Bs::Char && in_indent {
            // 'smarttab': back to the previous 'shiftwidth' stop.
            let ts = tab_stop(style);
            let sw = usize::from(style.width.max(1));
            let text: String = line.iter().collect();
            let mut vcol = vcol_of(&text, col, ts);
            let want = (vcol - 1) / sw * sw;
            loop {
                let (_, c) = textarea.cursor_pos();
                let now = line_chars(textarea, row);
                if vcol <= want || c == 0 || !blank(now[c - 1]) {
                    break;
                }
                bs_one(textarea, s);
                let text: String = line_chars(textarea, row).iter().collect();
                vcol = vcol_of(&text, textarea.cursor_pos().1, ts);
            }
            while vcol < want {
                textarea.insert_char(' ');
                if s.replace {
                    s.replace_stack.push(None);
                }
                vcol += 1;
            }
        } else {
            // CTRL-W: blanks first, then one run of word or other
            // characters (neovim's BACKSPACE_WORD_NOT_SPACE).
            let mut in_word = false;
            let mut word = false;
            let mut cclass = class(line.get(col).copied());
            let mut c = col;
            loop {
                c -= 1;
                let cc = line[c];
                let prev_cclass = cclass;
                cclass = class(Some(cc));
                if mode == Bs::Word && !in_word && !cc.is_whitespace() {
                    in_word = true;
                    word = is_word(cc);
                } else if in_word
                    && (cc.is_whitespace() || is_word(cc) != word || prev_cclass != cclass)
                {
                    break;
                }
                bs_one(textarea, s);
                if mode == Bs::Char {
                    break;
                }
                if !(c > mincol && (row, c) != s.start_orig) {
                    break;
                }
            }
        }
    }
    // Deleting before the insert start moves where CTRL-W stops.
    let (r, c) = textarea.cursor_pos();
    if r == s.start_orig.0 && c < s.start_orig.1 {
        s.start_orig.1 = c;
    }
}

/// `CTRL-T` (`Some(false)`), `CTRL-D` (`Some(true)`) or `0 CTRL-D`
/// (`None`): neovim's `change_indent` with rounding. The cursor stays on
/// its character; one in the indent keeps its distance from the text.
fn shift_indent(textarea: &mut TextArea<'static>, state: &mut VimState, left: Option<bool>) {
    let style = state.indent_style;
    let ts = tab_stop(style);
    let sw = usize::from(style.width.max(1));
    let (row, col) = textarea.cursor_pos();
    let line = textarea.lines()[row].clone();
    let first = line.chars().take_while(|&c| blank(c)).count();
    let indent = vcol_of(&line, first, ts);
    let vcol = vcol_of(&line, col, ts);
    let new_indent = match left {
        None => 0,
        Some(true) if indent % sw != 0 => indent / sw * sw,
        Some(true) => (indent / sw).saturating_sub(1) * sw,
        Some(false) => (indent / sw + 1) * sw,
    };
    let new_line = set_indent(&line, new_indent, style);
    replace_rows(textarea, row, row, std::slice::from_ref(&new_line));
    let new_first = new_line.chars().take_while(|&c| blank(c)).count();
    let new_col = if col >= first {
        new_first + (col - first)
    } else {
        let want = new_indent.saturating_sub(indent - vcol);
        let mut v = 0;
        new_line
            .chars()
            .take(new_first)
            .take_while(|&c| {
                let w = if c == '\t' { ts - v % ts } else { 1 };
                let fits = v + w <= want;
                v += w;
                fits
            })
            .count()
    };
    move_cursor_to(textarea, row, new_col);
    let s = session(state);
    if row == s.start.0 && s.start.1 != 0 {
        if col == first {
            s.start.1 = 0;
        } else {
            let less = first as isize - new_first as isize;
            s.start.1 = (s.start.1 as isize - less).max(0) as usize;
        }
    }
}

/// `CTRL-E` / `CTRL-Y`: the character at the cursor's screen column in the
/// line below / above (neovim's `ins_copychar`).
fn copy_char(textarea: &TextArea<'static>, state: &VimState, below: bool) -> Option<char> {
    let (row, col) = textarea.cursor_pos();
    let other = if below { row + 1 } else { row.checked_sub(1)? };
    let lines = textarea.lines();
    let other_line = lines.get(other)?;
    let ts = tab_stop(state.indent_style);
    let end_vcol = vcol_of(&lines[row], col, ts);
    let mut vcol = 0;
    for ch in other_line.chars() {
        if vcol >= end_vcol {
            return Some(ch);
        }
        vcol += if ch == '\t' { ts - vcol % ts } else { 1 };
        if vcol > end_vcol {
            return Some(ch);
        }
    }
    None
}

/// `CTRL-A`: type the last inserted text again (neovim's
/// `stuff_inserted`); each key is recorded as typed.
fn insert_last(textarea: &mut TextArea<'static>, state: &mut VimState) {
    for piece in last_insert().unwrap_or_default() {
        play_piece(textarea, state, &piece);
    }
}

fn run_pending(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    pending: Pending,
    key: KeyEvent,
    caps: VimCaps,
) -> InsertOutcome {
    match pending {
        Pending::Register(how) => {
            match key.code {
                KeyCode::Char(c @ ('r' | 'o' | 'p')) if ctrl(key) && how.is_none() => {
                    session(state).pending = Some(Pending::Register(Some(c)));
                }
                KeyCode::Char(name) if plain(key) => insert_register(textarea, state, name, how),
                // Anything else (Esc included) cancels `CTRL-R`.
                _ => {}
            }
            InsertOutcome::Handled
        }
        Pending::Literal(mut lit) => {
            let max = match lit.base {
                None | Some('o' | 'O') => 3,
                Some('x' | 'X') => 2,
                Some('u') => 4,
                _ => 8,
            };
            let radix = match lit.base {
                None => 10,
                Some('o' | 'O') => 8,
                _ => 16,
            };
            if lit.base.is_none() && lit.digits == 0 && plain(key) {
                if let KeyCode::Char(b @ ('x' | 'X' | 'o' | 'O' | 'u' | 'U')) = key.code {
                    lit.base = Some(b);
                    session(state).pending = Some(Pending::Literal(lit));
                    return InsertOutcome::Handled;
                }
            }
            let digit = match key.code {
                KeyCode::Char(c) if plain(key) => c.to_digit(radix),
                _ => None,
            };
            if let Some(d) = digit {
                lit.value = lit.value * radix + d;
                lit.digits += 1;
                if lit.digits < max {
                    session(state).pending = Some(Pending::Literal(lit));
                    return InsertOutcome::Handled;
                }
                insert_literal_value(textarea, state, lit);
                return InsertOutcome::Handled;
            }
            if lit.digits == 0 {
                // No number: the key itself, literally.
                if let Some(c) = literal_char(key) {
                    insert_typed(textarea, state, c);
                }
                return InsertOutcome::Handled;
            }
            // The number ends; the key that ended it is typed as usual.
            insert_literal_value(textarea, state, lit);
            if key.code == KeyCode::Esc {
                return InsertOutcome::Stop;
            }
            run_key(textarea, state, key, caps)
        }
    }
}

fn insert_literal_value(textarea: &mut TextArea<'static>, state: &mut VimState, lit: Literal) {
    let value = if matches!(lit.base, None | Some('o' | 'O')) {
        lit.value.min(255)
    } else {
        lit.value
    };
    if let Some(c) = char::from_u32(value).filter(|&c| c != '\0') {
        insert_typed(textarea, state, c);
    }
}

/// The character a key stands for after `CTRL-V`: a control key is its
/// control character.
fn literal_char(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c) if ctrl(key) => {
            let upper = c.to_ascii_uppercase();
            ('@'..='_')
                .contains(&upper)
                .then(|| char::from(upper as u8 & 0x1f))
        }
        KeyCode::Char(c) => Some(c),
        KeyCode::Tab => Some('\t'),
        // neovim inserts a CR character; the textarea stores CR as a line
        // break, so `CTRL-V <CR>` inserts nothing here.
        KeyCode::Esc => Some('\x1b'),
        KeyCode::Backspace => Some('\x08'),
        _ => None,
    }
}

/// The text of a register `CTRL-R` reads: the put registers, `"/` (the
/// last search pattern) and `":` (the last command line).
fn register_text(name: char) -> Option<(String, RegKind)> {
    match name {
        '/' => with_globals(|g| g.last.clone()).map(|t| (t, RegKind::Char)),
        ':' => with_globals(|g| g.cmd_history.last().cloned()).map(|t| (t, RegKind::Char)),
        '_' => None,
        name if is_valid_name(name) => read_register(name).map(|reg| (reg.text(), reg.kind)),
        _ => None,
    }
}

/// `CTRL-R {reg}`: as typed; `CTRL-R CTRL-O` / `CTRL-P`: literally, a
/// linewise register above the cursor line with the cursor after it.
fn insert_register(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    name: char,
    how: Option<char>,
) {
    if name == '.' {
        insert_last(textarea, state);
        return;
    }
    let Some((text, kind)) = register_text(name) else {
        return;
    };
    if !matches!(how, Some('o' | 'p')) {
        for c in text.chars() {
            insert_typed(textarea, state, c);
        }
        return;
    }
    stop_arrow(textarea, state);
    for k in ['r', how.unwrap_or('o')] {
        state.record_insert_key(KeyEvent::new(KeyCode::Char(k), KeyModifiers::CONTROL));
    }
    state.record_insert_key(KeyEvent::from(KeyCode::Char(name)));
    if kind == RegKind::Line {
        let row = textarea.cursor_pos().0;
        let count = text.matches('\n').count();
        move_cursor_to(textarea, row, 0);
        textarea.insert_str(&text);
        move_cursor_to(textarea, row + count, 0);
    } else {
        textarea.insert_str(&text);
    }
}

/// `CTRL-O`: the insert so far is a change (its count is dropped), the
/// cursor steps back off a line end, and one normal-mode command follows.
fn start_ctrl_o(textarea: &mut TextArea<'static>, state: &mut VimState) {
    let before = state.last_change.clone();
    let dot_change = match state.take_insert_recording() {
        Some(_) => before,
        None => state.last_change.clone(),
    };
    let (row, col) = textarea.cursor_pos();
    let at_eol = col >= line_len(textarea, row);
    state.insert_exit = Some((row, col));
    // The insert column is still wanted by `j` / `k`.
    state.desired_col = Some(col);
    if at_eol && col > 0 {
        textarea.move_data_cursor(CursorMove::Back);
    }
    state.undo.close_session(textarea);
    let replace = state.insert.take().is_some_and(|s| s.replace);
    state.ctrl_o = Some(CtrlO {
        at_eol,
        row,
        replace,
        dot_change,
    });
}

/// After a normal-mode key while `CTRL-O` runs: once the command is done,
/// insert mode resumes (true). A cursor on the last character goes past
/// it when the command left it there from the line end, or when the wanted
/// column is further right (`$`). The next typed key starts a new change.
pub fn resume_after_ctrl_o(textarea: &mut TextArea<'static>, state: &mut VimState) -> bool {
    if state.ctrl_o.is_none() || !state.is_idle() {
        return false;
    }
    let Some(co) = state.ctrl_o.take() else {
        return false;
    };
    let (row, col) = textarea.cursor_pos();
    let len = line_len(textarea, row);
    let wanted_right = state.desired_col.is_some_and(|want| want > col);
    if ((co.at_eol && row == co.row) || wanted_right) && len > 0 && col + 1 == len {
        move_cursor_to(textarea, row, len);
    }
    state.recording_change = None;
    let mut session = InsertSession::new(textarea.cursor_pos(), co.replace);
    session.arrow_used = true;
    state.insert = Some(session);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent::from(KeyCode::Char(c))
    }

    fn ctrl_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn literal_keys_map_to_control_characters() {
        assert_eq!(literal_char(ctrl_key('a')), Some('\u{1}'));
        assert_eq!(literal_char(ctrl_key('q')), Some('\u{11}'));
        assert_eq!(literal_char(key('x')), Some('x'));
        assert_eq!(literal_char(KeyEvent::from(KeyCode::Tab)), Some('\t'));
        assert_eq!(literal_char(KeyEvent::from(KeyCode::F(1))), None);
    }

    #[test]
    fn classes_split_words_from_punctuation() {
        assert_eq!(class(Some('a')), 2);
        assert_eq!(class(Some('é')), 2);
        assert_eq!(class(Some('.')), 1);
        assert_eq!(class(Some(' ')), 0);
        assert_eq!(class(None), 0);
    }

    #[test]
    fn a_session_starts_where_the_cursor_is() {
        let mut state = VimState::default();
        state.replace_next = true;
        let mut ta = TextArea::new(vec!["abc".to_string()]);
        move_cursor_to(&mut ta, 0, 2);
        assert_eq!(
            insert_key(&mut ta, &mut state, key('x'), VimCaps::ALL),
            InsertOutcome::Handled
        );
        assert_eq!(ta.lines(), ["abx"]);
        let s = state.insert.as_ref().expect("session");
        assert!(s.replace && s.start == (0, 2));
        assert!(!state.replace_next);
        assert!(in_replace_mode(&state));
    }

    #[test]
    fn ctrl_q_waits_only_where_the_literal_cap_is_on() {
        let mut state = VimState::default();
        let mut ta = TextArea::new(vec![String::new()]);
        let without = VimCaps::ALL.without(VimCap::InsertLiteral);
        insert_key(&mut ta, &mut state, ctrl_key('q'), without);
        assert!(!insert_pending(&state));
        insert_key(&mut ta, &mut state, ctrl_key('q'), VimCaps::ALL);
        assert!(insert_pending(&state));
        insert_key(&mut ta, &mut state, key('7'), VimCaps::ALL);
        insert_key(&mut ta, &mut state, key('0'), VimCaps::ALL);
        insert_key(&mut ta, &mut state, key('!'), VimCaps::ALL);
        assert_eq!(ta.lines(), ["F!"]);
    }
}
