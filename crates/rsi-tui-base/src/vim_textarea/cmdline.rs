//! The engine's command line (#6585 S8): `/` and `?` searches and `:` ex
//! commands, typed with neovim's command-line editing keys (`:h
//! cmdline-editing`): Left/Right, Home/End, `CTRL-B`/`CTRL-E`, Backspace and
//! Delete, `CTRL-W`, `CTRL-U`, `CTRL-R {reg}` and `CTRL-R CTRL-W`, history
//! recall with Up/Down (matching the typed prefix), Enter to run, Esc or
//! `CTRL-C` to cancel. A search previews its match while it is typed
//! ('incsearch'). Surfaces draw the line from [`CmdLine::prompt`].

use super::motions::move_cursor_to;
use super::range::{Pos, cancel_operator};
use super::registers::read_register;
use super::search::{self, add_history, apply_search, with_globals};
use super::state::{VimAction, VimState};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;

/// What the command line was opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdLineKind {
    /// `/` (forward) or `?`.
    Search { forward: bool },
    /// `:`.
    Ex,
}

/// A command line being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdLine {
    pub kind: CmdLineKind,
    pub text: String,
    /// Cursor in characters.
    pub cursor: usize,
    /// Where the editing cursor was when the line opened.
    origin: (usize, usize),
    count: Option<usize>,
    /// Up/Down history position and the text typed before recalling.
    history_at: Option<usize>,
    typed: String,
    pending_register: bool,
    /// A Standard-editing find: the text is matched literally.
    literal: bool,
}

impl CmdLine {
    /// The first character of the line (`/`, `?` or `:`).
    #[must_use]
    pub fn prefix(&self) -> char {
        match self.kind {
            CmdLineKind::Search { forward: true } => '/',
            CmdLineKind::Search { forward: false } => '?',
            CmdLineKind::Ex => ':',
        }
    }

    /// The line as neovim shows it: `/pattern`, `:s/a/b/`.
    #[must_use]
    pub fn prompt(&self) -> String {
        format!("{}{}", self.prefix(), self.text)
    }

    /// The pattern a search line previews (`incsearch`); `None` for `:`.
    #[must_use]
    pub fn search_pattern(&self) -> Option<String> {
        let CmdLineKind::Search { forward } = self.kind else {
            return None;
        };
        let pat = if self.literal {
            literal_pattern(&self.text)
        } else {
            search::split_pattern(&self.text, if forward { '/' } else { '?' })
                .0
                .to_string()
        };
        (!pat.is_empty()).then_some(pat)
    }

    /// The text a search runs: as typed, or a literal find as a pattern.
    fn search_text(&self) -> String {
        if self.literal {
            literal_pattern(&self.text).replace('/', "\\/")
        } else {
            self.text.clone()
        }
    }

    fn insert(&mut self, text: &str) {
        let at = self.byte(self.cursor);
        self.text.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    fn byte(&self, col: usize) -> usize {
        self.text
            .char_indices()
            .nth(col)
            .map_or(self.text.len(), |(i, _)| i)
    }

    fn delete(&mut self, from: usize, to: usize) {
        let (a, b) = (self.byte(from), self.byte(to));
        self.text.replace_range(a..b, "");
        self.cursor = from;
    }
}

/// A Standard-editing find text as a very-nomagic pattern.
fn literal_pattern(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("\\V{}", text.replace('\\', "\\\\"))
    }
}

/// Open the command line of `kind` from the cursor. `count` is the count
/// typed before it (`3/foo`; `3:` starts the line with `.,.+2`).
pub(super) fn open(
    textarea: &TextArea<'static>,
    state: &mut VimState,
    kind: CmdLineKind,
    count: Option<usize>,
) -> VimAction {
    let text = match (kind, count) {
        (CmdLineKind::Ex, Some(n)) if n > 1 => format!(".,.+{}", n - 1),
        _ => String::new(),
    };
    state.cmdline = Some(CmdLine {
        kind,
        cursor: text.chars().count(),
        text,
        origin: textarea.cursor_pos(),
        count: if kind == CmdLineKind::Ex { None } else { count },
        history_at: None,
        typed: String::new(),
        pending_register: false,
        literal: false,
    });
    state.message = None;
    VimAction::Consumed
}

/// Open a find prompt that matches its text literally (Standard editing's
/// `Ctrl-F`, outside the vim grammar).
pub fn open_literal_search(textarea: &TextArea<'static>, state: &mut VimState) {
    open(textarea, state, CmdLineKind::Search { forward: true }, None);
    if let Some(line) = state.cmdline.as_mut() {
        line.literal = true;
    }
}

/// Paste `text` into an open command line (its first line only, as a
/// one-line prompt takes it). False when no line is open.
pub fn paste_into_cmdline(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    text: &str,
) -> bool {
    let Some(line) = state.cmdline.as_mut() else {
        return false;
    };
    line.insert(text.lines().next().unwrap_or_default());
    preview(textarea, state);
    true
}

/// A key while the command line is open.
pub(super) fn handle_key(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    key: KeyEvent,
) -> VimAction {
    let Some(mut line) = state.cmdline.take() else {
        return VimAction::Unhandled;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if line.pending_register {
        line.pending_register = false;
        let text = match key.code {
            // CTRL-R CTRL-W: the word under the cursor.
            KeyCode::Char('w') if ctrl => word_at(textarea),
            KeyCode::Char('/') => with_globals(|g| g.last.clone()),
            KeyCode::Char(name) if !ctrl => read_register(name).map(|r| r.text()),
            _ => None,
        };
        if let Some(text) = text {
            line.insert(&text.replace('\n', "\r"));
        }
        state.cmdline = Some(line);
        preview(textarea, state);
        return VimAction::Consumed;
    }
    let edited = match key.code {
        KeyCode::Esc => return cancel(textarea, state, &line),
        KeyCode::Char('c' | '[') if ctrl => return cancel(textarea, state, &line),
        KeyCode::Enter => return execute(textarea, state, line),
        KeyCode::Char('j' | 'm') if ctrl => return execute(textarea, state, line),
        KeyCode::Backspace | KeyCode::Char('h') if key.code == KeyCode::Backspace || ctrl => {
            if line.text.is_empty() {
                return cancel(textarea, state, &line);
            }
            if line.cursor > 0 {
                line.delete(line.cursor - 1, line.cursor);
            }
            true
        }
        KeyCode::Delete => {
            if line.cursor < line.text.chars().count() {
                line.delete(line.cursor, line.cursor + 1);
            }
            true
        }
        KeyCode::Char('w') if ctrl => {
            let chars: Vec<char> = line.text.chars().collect();
            let mut from = line.cursor;
            while from > 0 && chars[from - 1].is_whitespace() {
                from -= 1;
            }
            let word = from > 0 && is_word(chars[from - 1]);
            while from > 0 && !chars[from - 1].is_whitespace() && is_word(chars[from - 1]) == word {
                from -= 1;
            }
            line.delete(from, line.cursor);
            true
        }
        KeyCode::Char('u') if ctrl => {
            line.delete(0, line.cursor);
            true
        }
        KeyCode::Char('r') if ctrl => {
            line.pending_register = true;
            false
        }
        KeyCode::Left => {
            line.cursor = line.cursor.saturating_sub(1);
            false
        }
        KeyCode::Right => {
            line.cursor = (line.cursor + 1).min(line.text.chars().count());
            false
        }
        KeyCode::Home => {
            line.cursor = 0;
            false
        }
        KeyCode::Char('b') if ctrl => {
            line.cursor = 0;
            false
        }
        KeyCode::End => {
            line.cursor = line.text.chars().count();
            false
        }
        KeyCode::Char('e') if ctrl => {
            line.cursor = line.text.chars().count();
            false
        }
        KeyCode::Up | KeyCode::Down => {
            recall(&mut line, key.code == KeyCode::Up);
            true
        }
        KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            line.insert(&ch.to_string());
            true
        }
        _ => false,
    };
    state.cmdline = Some(line);
    if edited {
        preview(textarea, state);
    }
    VimAction::Consumed
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_at(textarea: &TextArea<'static>) -> Option<String> {
    let (row, col) = textarea.cursor_pos();
    let chars: Vec<char> = textarea.lines()[row].chars().collect();
    let start = (col..chars.len()).find(|&i| is_word(chars[i]))?;
    let mut first = start;
    while first > 0 && is_word(chars[first - 1]) {
        first -= 1;
    }
    let last = (start..chars.len())
        .take_while(|&i| is_word(chars[i]))
        .count()
        + start;
    Some(chars[first..last].iter().collect())
}

/// Up / Down: the previous or next history entry that starts with what was
/// typed before the first recall (`:h c_<Up>`).
fn recall(line: &mut CmdLine, older: bool) {
    let history = with_globals(|g| match line.kind {
        CmdLineKind::Search { .. } => g.search_history.clone(),
        CmdLineKind::Ex => g.cmd_history.clone(),
    });
    if line.history_at.is_none() {
        line.typed = line.text.clone();
    }
    let matches = |i: &usize| history[*i].starts_with(&line.typed);
    let next = match (line.history_at, older) {
        (None, true) => (0..history.len()).rev().find(matches),
        (Some(at), true) => (0..at).rev().find(matches),
        (Some(at), false) => (at + 1..history.len()).find(matches),
        (None, false) => None,
    };
    match next {
        Some(i) => {
            line.history_at = Some(i);
            line.text = history[i].clone();
        }
        // Past the newest entry: back to what was typed.
        None if !older && line.history_at.is_some() => {
            line.history_at = None;
            line.text = line.typed.clone();
        }
        None => return,
    }
    line.cursor = line.text.chars().count();
}

/// Move the cursor to the match the search typed so far would land on
/// ('incsearch'); back to where the line opened when nothing matches.
fn preview(textarea: &mut TextArea<'static>, state: &VimState) {
    let Some(line) = state.cmdline.as_ref() else {
        return;
    };
    let (row, col) = line.origin;
    move_cursor_to(textarea, row, col);
    let CmdLineKind::Search { forward } = line.kind else {
        return;
    };
    if state.replaying || line.search_pattern().is_none() {
        return;
    }
    let lines: Vec<String> = textarea.lines().to_vec();
    let saved = with_globals(|g| g.clone());
    let found = search::run_typed_search(
        &lines,
        &line.search_text(),
        forward,
        Pos::new(row, col),
        line.count.unwrap_or(1),
    );
    // A preview leaves no trace in the pattern, offset or history.
    with_globals(|g| *g = saved);
    if let Ok(found) = found {
        let pos = found.target.pos;
        let len = textarea.lines()[pos.row].chars().count();
        move_cursor_to(textarea, pos.row, pos.col.min(len.saturating_sub(1)));
    }
}

fn cancel(textarea: &mut TextArea<'static>, state: &mut VimState, line: &CmdLine) -> VimAction {
    let (row, col) = line.origin;
    move_cursor_to(textarea, row, col);
    if state.pending_operator.is_some() {
        return cancel_operator(textarea, state);
    }
    VimAction::Consumed
}

/// Enter: run the search or the ex command.
fn execute(textarea: &mut TextArea<'static>, state: &mut VimState, line: CmdLine) -> VimAction {
    let origin = Pos::new(line.origin.0, line.origin.1);
    move_cursor_to(textarea, origin.row, origin.col);
    match line.kind {
        CmdLineKind::Search { forward } => {
            // `.` replays the search as typed (neovim's redo buffer).
            for ch in line.text.chars() {
                state.record_key(KeyEvent::from(KeyCode::Char(ch)));
            }
            state.record_key(KeyEvent::from(KeyCode::Enter));
            let lines: Vec<String> = textarea.lines().to_vec();
            let count = line.count.unwrap_or(1);
            let result =
                search::run_typed_search(&lines, &line.search_text(), forward, origin, count);
            apply_search(textarea, state, origin, result)
        }
        CmdLineKind::Ex => {
            with_globals(|g| add_history(&mut g.cmd_history, &line.text));
            if let Err(message) = super::substitute::execute_ex(textarea, state, &line.text) {
                state.message = Some(message);
                state.beep();
            }
            VimAction::Consumed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::search::reset_search_state;
    use super::super::tests::{key, make_textarea};
    use super::super::{VimState, handle_vim_normal};
    use super::*;

    fn typed(ta: &mut TextArea<'static>, state: &mut VimState, keys: &[KeyEvent]) {
        for &k in keys {
            handle_vim_normal(ta, state, k, None);
        }
    }

    #[test]
    fn editing_keys_and_history_recall_follow_neovim() {
        reset_search_state();
        let mut ta = make_textarea("alpha beta alpine");
        let mut state = VimState::default();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let chars = |s: &str| s.chars().map(|c| key(KeyCode::Char(c))).collect::<Vec<_>>();
        typed(&mut ta, &mut state, &chars("/alp"));
        assert_eq!(
            ta.cursor_pos(),
            (0, 11),
            "incsearch previews the next match"
        );
        typed(&mut ta, &mut state, &[key(KeyCode::Enter)]);
        typed(&mut ta, &mut state, &chars("/beta"));
        typed(&mut ta, &mut state, &[key(KeyCode::Enter)]);
        assert_eq!(ta.cursor_pos(), (0, 6));
        // Up recalls the newest entry with the typed prefix.
        typed(&mut ta, &mut state, &chars("/a"));
        typed(&mut ta, &mut state, &[key(KeyCode::Up)]);
        assert_eq!(state.cmdline.as_ref().unwrap().text, "alp");
        typed(&mut ta, &mut state, &[key(KeyCode::Down)]);
        assert_eq!(state.cmdline.as_ref().unwrap().text, "a");
        // CTRL-W, CTRL-U, Home and a typed character.
        typed(&mut ta, &mut state, &chars(" foo"));
        typed(&mut ta, &mut state, &[ctrl('w')]);
        assert_eq!(state.cmdline.as_ref().unwrap().prompt(), "/a ");
        typed(
            &mut ta,
            &mut state,
            &[ctrl('u'), key(KeyCode::Char('x')), key(KeyCode::Home)],
        );
        typed(&mut ta, &mut state, &[key(KeyCode::Char('y'))]);
        assert_eq!(state.cmdline.as_ref().unwrap().text, "yx");
        // CTRL-R CTRL-W puts in the word under the cursor.
        typed(
            &mut ta,
            &mut state,
            &[key(KeyCode::End), ctrl('u'), ctrl('r'), ctrl('w')],
        );
        assert_eq!(state.cmdline.as_ref().unwrap().text, "beta");
        // Backspace on an empty line closes it where it opened.
        typed(&mut ta, &mut state, &[ctrl('u')]);
        typed(&mut ta, &mut state, &[key(KeyCode::Backspace)]);
        assert!(state.cmdline.is_none());
        assert_eq!(ta.cursor_pos(), (0, 6));
        assert!(state.is_idle());
    }

    #[test]
    fn a_literal_find_and_a_paste_match_text_as_typed() {
        reset_search_state();
        let mut ta = make_textarea("a.b axb a.b");
        let mut state = VimState::default();
        open_literal_search(&ta, &mut state);
        assert!(paste_into_cmdline(&mut ta, &mut state, "a.b\nignored"));
        assert_eq!(ta.cursor_pos(), (0, 8));
        typed(&mut ta, &mut state, &[key(KeyCode::Enter)]);
        assert_eq!(ta.cursor_pos(), (0, 8));
        assert_eq!(search::hlsearch_pattern().as_deref(), Some("\\Va.b"));
        assert!(!paste_into_cmdline(&mut ta, &mut state, "x"));
    }
}
