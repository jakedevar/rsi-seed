//! The engine's command line (#6585 S8): `/` and `?` searches and `:` ex
//! commands, typed with neovim's command-line editing keys (`:h
//! cmdline-editing`): Left/Right, Home/End, `CTRL-B`/`CTRL-E`, Backspace and
//! Delete, `CTRL-W`, `CTRL-U`, `CTRL-R {reg}` and `CTRL-R CTRL-W`, history
//! recall with Up/Down (matching the typed prefix), Enter to run, Esc or
//! `CTRL-C` to cancel. Left, Right, Backspace, `CTRL-H`, Delete and `CTRL-W`
//! move and delete by whole grapheme cluster of the typed text (#1380). A
//! search previews its match while it is typed
//! ('incsearch'). Surfaces draw the line from [`CmdLine::prompt`].

use super::motions::move_cursor_to;
use super::range::{Pos, cancel_operator};
use super::registers::read_register;
use super::search::{self, add_history, apply_search, with_globals};
use super::state::{VimAction, VimState};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;
use unicode_segmentation::UnicodeSegmentation;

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

    /// Each grapheme cluster of the typed text (extended; the `/`, `?` or
    /// `:` is not part of it): the character it starts at, the character
    /// after its last, and its first character (#1380).
    fn clusters(&self) -> impl Iterator<Item = (usize, usize, char)> + '_ {
        self.text.graphemes(true).scan(0, |at, cluster| {
            let start = *at;
            *at += cluster.chars().count();
            Some((start, *at, cluster.chars().next().unwrap_or(' ')))
        })
    }

    /// The nearest cluster boundary below the cursor, in characters; 0 at
    /// the start of the line.
    fn boundary_below(&self) -> usize {
        self.clusters()
            .map(|(start, _, _)| start)
            .take_while(|start| *start < self.cursor)
            .last()
            .unwrap_or(0)
    }

    /// The nearest cluster boundary above the cursor, in characters; the
    /// end of the line when the cursor is there.
    fn boundary_above(&self) -> usize {
        self.clusters()
            .map(|(_, end, _)| end)
            .find(|end| *end > self.cursor)
            .unwrap_or(self.cursor)
    }

    /// Where `CTRL-W` deletes from: the blanks before the cursor, then the
    /// run of clusters of one class (word, or other), a cluster taking the
    /// class of its first character. Always a cluster boundary.
    fn word_start(&self) -> usize {
        let heads: Vec<(usize, char)> = self
            .clusters()
            .map(|(start, _, first)| (start, first))
            .take_while(|(start, _)| *start < self.cursor)
            .collect();
        let mut from = heads.len();
        while from > 0 && heads[from - 1].1.is_whitespace() {
            from -= 1;
        }
        let word = from > 0 && is_word(heads[from - 1].1);
        while from > 0 && !heads[from - 1].1.is_whitespace() && is_word(heads[from - 1].1) == word {
            from -= 1;
        }
        heads.get(from).map_or(self.cursor, |(start, _)| *start)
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
                line.delete(line.boundary_below(), line.cursor);
            }
            true
        }
        KeyCode::Delete => {
            if line.cursor < line.text.chars().count() {
                line.delete(line.cursor, line.boundary_above());
            }
            true
        }
        KeyCode::Char('w') if ctrl => {
            line.delete(line.word_start(), line.cursor);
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
            line.cursor = line.boundary_below();
            false
        }
        KeyCode::Right => {
            line.cursor = line.boundary_above();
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

    /// An accented letter typed as two characters, a stop sign with its
    /// variation selector, a ZWJ family and a flag.
    const CLUSTERS: [&str; 4] = [
        "e\u{0301}",
        "\u{23F9}\u{FE0F}",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        "\u{1F1EF}\u{1F1F5}",
    ];

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// A `:` line with `text` typed one character a key, then `keys`, then
    /// the cursor set on character `cursor` when one is given.
    fn line_with(text: &str, keys: &[KeyEvent], cursor: Option<usize>) -> Line {
        reset_search_state();
        let mut ta = make_textarea("alpha beta");
        let mut state = VimState::default();
        let opened: Vec<KeyEvent> = format!(":{text}")
            .chars()
            .map(|c| key(KeyCode::Char(c)))
            .collect();
        typed(&mut ta, &mut state, &opened);
        typed(&mut ta, &mut state, keys);
        if let Some(cursor) = cursor {
            state.cmdline.as_mut().expect("the line is open").cursor = cursor;
        }
        Line { ta, state }
    }

    struct Line {
        ta: TextArea<'static>,
        state: VimState,
    }

    impl Line {
        fn press(&mut self, keys: &[KeyEvent]) -> (String, usize) {
            typed(&mut self.ta, &mut self.state, keys);
            self.said()
        }

        /// The typed text and the cursor, in characters.
        fn said(&self) -> (String, usize) {
            let line = self.state.cmdline.as_ref().expect("the line is open");
            assert!(line.cursor <= line.text.chars().count(), "{line:?}");
            (line.text.clone(), line.cursor)
        }
    }

    #[test]
    fn left_and_right_step_over_a_whole_cluster() {
        for cluster in CLUSTERS {
            let n = cluster.chars().count();
            let text = format!("ab{cluster}cd");
            let mut line = line_with(&text, &[], None);
            assert_eq!(line.said(), (text.clone(), 4 + n), "{cluster:?}");
            for at in [3 + n, 2 + n, 2, 1, 0, 0] {
                assert_eq!(
                    line.press(&[key(KeyCode::Left)]),
                    (text.clone(), at),
                    "{cluster:?}: Left"
                );
            }
            for at in [1, 2, 2 + n, 3 + n, 4 + n, 4 + n] {
                assert_eq!(
                    line.press(&[key(KeyCode::Right)]),
                    (text.clone(), at),
                    "{cluster:?}: Right"
                );
            }
        }
    }

    #[test]
    fn backspace_ctrl_h_and_delete_remove_a_whole_cluster() {
        let left = key(KeyCode::Left);
        for cluster in CLUSTERS {
            let n = cluster.chars().count();
            let text = format!("ab{cluster}cd");
            for erase in [key(KeyCode::Backspace), ctrl('h')] {
                let mut line = line_with(&text, &[left, left], None);
                assert_eq!(line.said(), (text.clone(), 2 + n), "{cluster:?}");
                assert_eq!(
                    line.press(&[erase]),
                    ("abcd".to_string(), 2),
                    "{cluster:?}: {erase:?} after the cluster"
                );
                assert_eq!(line.press(&[erase]), ("acd".to_string(), 1), "{cluster:?}");
            }
            let mut line = line_with(&text, &[left, left, left], None);
            assert_eq!(line.said(), (text.clone(), 2), "{cluster:?}");
            assert_eq!(
                line.press(&[key(KeyCode::Delete)]),
                ("abcd".to_string(), 2),
                "{cluster:?}: Delete on the cluster"
            );
            assert_eq!(
                line.press(&[key(KeyCode::Delete)]),
                ("abd".to_string(), 2),
                "{cluster:?}"
            );
            let mut line = line_with(&text, &[], None);
            assert_eq!(
                line.press(&[key(KeyCode::Delete)]),
                (text.clone(), 4 + n),
                "{cluster:?}: Delete at the end of the line"
            );
            assert_eq!(
                line.press(&[key(KeyCode::Char('x'))]),
                (format!("{text}x"), 5 + n),
                "{cluster:?}"
            );
        }
    }

    #[test]
    fn ctrl_w_takes_whole_clusters_by_the_class_of_their_first_character() {
        let left = key(KeyCode::Left);
        let flag_and_family = format!("ab {}{}", CLUSTERS[3], CLUSTERS[2]);
        let cases: [(&str, &[KeyEvent], &str, usize); 7] = [
            ("ab cafe\u{0301}", &[], "ab ", 3),
            ("ab cafe\u{0301}  ", &[], "ab ", 3),
            ("a\u{0301}b\u{0301}", &[], "", 0),
            ("foo.e\u{0301}", &[], "foo.", 4),
            ("foo..e\u{0301}", &[left], "fooe\u{0301}", 3),
            ("cafe\u{0301} x", &[left, left], " x", 0),
            (flag_and_family.as_str(), &[], "ab ", 3),
        ];
        for (text, keys, left_over, cursor) in cases {
            let mut line = line_with(text, keys, None);
            assert_eq!(
                line.press(&[ctrl('w')]),
                (left_over.to_string(), cursor),
                "CTRL-W in {text:?} after {} Left",
                keys.len()
            );
        }
    }

    #[test]
    fn from_inside_a_cluster_the_keys_work_to_the_nearest_boundary() {
        for cluster in CLUSTERS {
            let n = cluster.chars().count();
            let text = format!("ab{cluster}cd");
            for k in 1..n {
                let case = format!("{cluster:?}, the cursor on its character {k}");
                let head: String = cluster.chars().take(k).collect();
                let tail: String = cluster.chars().skip(k).collect();
                let inside = || line_with(&text, &[], Some(2 + k));

                assert_eq!(
                    inside().press(&[key(KeyCode::Left)]),
                    (text.clone(), 2),
                    "{case}: Left"
                );
                assert_eq!(
                    inside().press(&[key(KeyCode::Right)]),
                    (text.clone(), 2 + n),
                    "{case}: Right"
                );
                for erase in [key(KeyCode::Backspace), ctrl('h')] {
                    let mut line = inside();
                    assert_eq!(
                        line.press(&[erase]),
                        (format!("ab{tail}cd"), 2),
                        "{case}: {erase:?}"
                    );
                    assert_eq!(
                        line.press(&[key(KeyCode::Char('x'))]),
                        (format!("abx{tail}cd"), 3),
                        "{case}: a character typed after {erase:?}"
                    );
                }
                let mut line = inside();
                assert_eq!(
                    line.press(&[key(KeyCode::Delete)]),
                    (format!("ab{head}cd"), 2 + k),
                    "{case}: Delete"
                );
                assert_eq!(
                    line.press(&[key(KeyCode::Char('x'))]),
                    (format!("ab{head}xcd"), 3 + k),
                    "{case}: a character typed after Delete"
                );
                let word = cluster.starts_with('e');
                let kept = if word { "" } else { "ab" };
                assert_eq!(
                    inside().press(&[ctrl('w')]),
                    (format!("{kept}{tail}cd"), kept.len()),
                    "{case}: CTRL-W"
                );
                assert_eq!(
                    inside().press(&[ctrl('u')]),
                    (format!("{tail}cd"), 0),
                    "{case}: CTRL-U"
                );
            }
        }
    }

    #[test]
    fn in_a_line_of_one_character_clusters_every_key_does_what_it_did_by_character() {
        let text = "s/alpha  beta/東京 x_y.z/g";
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        let without = |from: usize, to: usize| -> String {
            chars[..from].iter().chain(&chars[to..]).collect()
        };
        for at in 0..=n {
            let case = format!("the cursor on character {at}");
            let here = || line_with(text, &[], Some(at));
            assert_eq!(
                here().press(&[key(KeyCode::Left)]),
                (text.to_string(), at.saturating_sub(1)),
                "{case}: Left"
            );
            assert_eq!(
                here().press(&[key(KeyCode::Right)]),
                (text.to_string(), (at + 1).min(n)),
                "{case}: Right"
            );
            for erase in [key(KeyCode::Backspace), ctrl('h')] {
                assert_eq!(
                    here().press(&[erase]),
                    (without(at.saturating_sub(1), at), at.saturating_sub(1)),
                    "{case}: {erase:?}"
                );
            }
            assert_eq!(
                here().press(&[key(KeyCode::Delete)]),
                (without(at, (at + 1).min(n)), at),
                "{case}: Delete"
            );
            let mut from = at;
            while from > 0 && chars[from - 1].is_whitespace() {
                from -= 1;
            }
            let word = from > 0 && is_word(chars[from - 1]);
            while from > 0 && !chars[from - 1].is_whitespace() && is_word(chars[from - 1]) == word {
                from -= 1;
            }
            assert_eq!(
                here().press(&[ctrl('w')]),
                (without(from, at), from),
                "{case}: CTRL-W"
            );
        }
    }

    #[test]
    fn a_zero_width_space_is_one_cluster_for_left_right_backspace_ctrl_h_and_delete() {
        let left = key(KeyCode::Left);
        let text = "ab\u{200B}cd";
        let mut line = line_with(text, &[], None);
        assert_eq!(
            line.said(),
            (text.to_string(), 5),
            "U+200B is typed as one character of the line"
        );
        for at in [4, 3, 2, 1, 0, 0] {
            assert_eq!(line.press(&[left]), (text.to_string(), at), "Left");
        }
        for at in [1, 2, 3, 4, 5, 5] {
            assert_eq!(
                line.press(&[key(KeyCode::Right)]),
                (text.to_string(), at),
                "Right"
            );
        }
        for erase in [key(KeyCode::Backspace), ctrl('h')] {
            let mut line = line_with(text, &[left, left], None);
            assert_eq!(
                line.said(),
                (text.to_string(), 3),
                "two Left put the cursor after the U+200B"
            );
            assert_eq!(
                line.press(&[erase]),
                ("abcd".to_string(), 2),
                "{erase:?} after the U+200B removes it alone"
            );
        }
        let mut line = line_with(text, &[left, left, left], None);
        assert_eq!(
            line.said(),
            (text.to_string(), 2),
            "three Left put the cursor on the U+200B"
        );
        assert_eq!(
            line.press(&[key(KeyCode::Delete)]),
            ("abcd".to_string(), 2),
            "Delete on the U+200B removes it alone"
        );
    }

    #[test]
    fn ctrl_w_stops_at_a_zero_width_space_between_word_characters() {
        let mut line = line_with("ab\u{200B}", &[], None);
        assert_eq!(
            line.press(&[ctrl('w')]),
            ("ab".to_string(), 2),
            "U+200B is no word character: CTRL-W after it removes it and leaves the word before it"
        );
        let mut line = line_with("ab\u{200B}cd", &[], None);
        assert_eq!(
            line.press(&[ctrl('w')]),
            ("ab\u{200B}".to_string(), 3),
            "CTRL-W at the end removes the word after the U+200B and stops at it"
        );
    }
}
