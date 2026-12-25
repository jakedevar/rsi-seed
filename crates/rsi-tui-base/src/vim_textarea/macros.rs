//! Macros (#6585 S11), ported from neovim's `q` / `@` (`normal.c` `nv_record`
//! and `nv_at`, `ops.c` `do_record` and `do_execreg`, `getchar.c`).
//!
//! - `q{reg}` records every key typed into register `{reg}` (`a`-`z`,
//!   `0`-`9`); `q{A-Z}` appends to it. The `q` that ends the recording is not
//!   kept. The register holds the keys as text, the way neovim keeps them
//!   (`<Esc>` is `^[`, `<CR>` is `^M`, other special keys neovim's `<80>`
//!   codes), so `"ap` puts the macro and a yanked line can be run with `@a`.
//! - `@{reg}` runs the register [count] times; `@@` runs the last one run
//!   again; `@:` repeats the last `:` command line. The keys go through the
//!   surface exactly as if typed (insert mode, visual mode, `.` included), so
//!   `.` afterwards repeats the last change the macro made, and each change
//!   is its own undo step.
//! - A command that fails (a motion that cannot move, a search with no
//!   match, an unset mark, `r` past the line end) stops the macro and drops
//!   its remaining keys, as neovim's beep flushes the typeahead. That is what
//!   ends a recursive macro (`qaq` `qa...@aq`).
//!
//! The keys of a running macro wait in [`MacroState`]; the surface that took
//! the `@` key feeds them back through its own key handler
//! (`input_surface::handle_key`, the file viewer), keys of a nested `@` going
//! first, as neovim inserts them at the front of its typeahead. A run stops
//! after [`MAX_MACRO_KEYS`] keys, since the TUI cannot be interrupted while
//! it replays (neovim waits for CTRL-C).

use super::registers::{RegKind, with_registers};
use super::state::{VimAction, VimState};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;
use std::collections::VecDeque;

/// The most keys one macro run replays before it is stopped.
pub const MAX_MACRO_KEYS: usize = 100_000;

/// neovim's `K_SPECIAL`: starts a special key in a recorded register.
const K_SPECIAL: char = '\u{80}';
/// neovim's `KS_MODIFIER`: the next character is a modifier mask.
const KS_MODIFIER: char = '\u{fc}';
/// neovim's `KS_SPECIAL`: a literal `K_SPECIAL` character.
const KS_SPECIAL: char = '\u{fe}';

const MOD_SHIFT: u32 = 0x02;
const MOD_CTRL: u32 = 0x04;
const MOD_ALT: u32 = 0x08;

/// What a `q` or `@` waits for its register name to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroKey {
    /// `q{reg}`: start recording.
    Record,
    /// `[count]@{reg}`: run the register.
    Execute(Option<usize>),
}

/// Recording and running macros for one surface.
#[derive(Debug, Clone, Default)]
pub struct MacroState {
    /// The register being recorded into and the keys typed so far.
    recording: Option<(char, Vec<KeyEvent>)>,
    /// Keys of the running macro still to replay.
    queue: VecDeque<KeyEvent>,
    /// A surface is replaying the queue now (keys it feeds are not typed).
    running: bool,
    /// Keys replayed in this run.
    replayed: usize,
}

impl MacroState {
    /// The register `q` is recording into, for the mode line
    /// (`recording @a`).
    #[must_use]
    pub fn recording(&self) -> Option<char> {
        self.recording.as_ref().map(|(name, _)| *name)
    }

    /// Keys are waiting to be replayed.
    #[must_use]
    pub fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    /// A key the operator typed: kept while recording, unless it is one a
    /// macro is replaying.
    pub fn typed(&mut self, key: KeyEvent) {
        if self.running {
            return;
        }
        if let Some((_, keys)) = self.recording.as_mut() {
            keys.push(key);
        }
    }

    /// Forget the last typed key again (a surface handed it to its owner,
    /// so it was not an editing key).
    pub fn untype(&mut self) {
        if self.running {
            return;
        }
        if let Some((_, keys)) = self.recording.as_mut() {
            keys.pop();
        }
    }

    /// The next key to replay, if a macro is running. The first call of a
    /// run marks it running; the caller ends it with [`Self::end_run`].
    pub fn next_key(&mut self) -> Option<KeyEvent> {
        let key = self.queue.pop_front()?;
        self.running = true;
        self.replayed += 1;
        if self.replayed > MAX_MACRO_KEYS {
            self.queue.clear();
            return None;
        }
        Some(key)
    }

    /// Whether a surface is replaying keys now (an inner handler must not
    /// replay them itself).
    #[must_use]
    pub fn running(&self) -> bool {
        self.running
    }

    /// The run is over (the queue is empty or was dropped).
    pub fn end_run(&mut self) -> Option<String> {
        let stopped = self.replayed > MAX_MACRO_KEYS;
        self.running = false;
        self.replayed = 0;
        self.queue.clear();
        stopped.then(|| format!("macro stopped after {MAX_MACRO_KEYS} keys"))
    }

    /// A command failed: neovim beeps and flushes the typeahead, so the rest
    /// of a running macro is dropped.
    pub(super) fn flush(&mut self) {
        self.queue.clear();
    }

    /// Put `keys` before the keys still waiting (a nested `@` runs first).
    fn push_front(&mut self, keys: Vec<KeyEvent>) {
        for key in keys.into_iter().rev() {
            self.queue.push_front(key);
        }
    }
}

/// `q` in normal or visual mode: end the recording, or wait for the register
/// to record into.
pub(super) fn handle_q(state: &mut VimState) -> VimAction {
    match state.macros.recording.take() {
        Some((name, mut keys)) => {
            // The `q` that ends the recording was typed into it.
            if keys
                .last()
                .is_some_and(|k| k.code == KeyCode::Char('q') && plain(k))
            {
                keys.pop();
            }
            let text = encode(&keys);
            with_registers(|file, _| file.record(name, &text));
        }
        None => state.pending_macro = Some(MacroKey::Record),
    }
    VimAction::Consumed
}

/// `[count]@`: wait for the register to run.
pub(super) fn handle_at(state: &mut VimState, raw_count: Option<usize>) -> VimAction {
    state.pending_macro = Some(MacroKey::Execute(raw_count));
    VimAction::Consumed
}

fn plain(key: &KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// The register name after `q` or `@`.
pub(super) fn handle_macro_name(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    kind: MacroKey,
    key: KeyEvent,
) -> VimAction {
    let name = match key.code {
        KeyCode::Char(c) if plain(&key) => Some(c),
        _ => None,
    };
    match (kind, name) {
        // The register keeps its old text until the recording ends (so
        // `@a` inside `qa...q` runs the old macro, as in neovim).
        (MacroKey::Record, Some(name)) if name.is_ascii_alphanumeric() => {
            state.macros.recording = Some((name, Vec::new()));
        }
        (MacroKey::Execute(count), Some(name)) => execute(textarea, state, name, count),
        // Esc or an invalid name cancels the command (neovim beeps).
        _ => state.beep(),
    }
    VimAction::Consumed
}

/// `[count]@{name}`: queue the register's keys [count] times.
fn execute(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    name: char,
    count: Option<usize>,
) {
    let name = if name == '@' {
        match with_registers(|file, _| file.last_executed()) {
            Some(last) => last,
            None => {
                state.message = Some("E748: No previously used register".to_string());
                state.beep();
                return;
            }
        }
    } else {
        name
    };
    let count = count.unwrap_or(1).max(1);
    if name == ':' {
        with_registers(|file, _| file.set_last_executed(':'));
        repeat_ex(textarea, state, count);
        return;
    }
    let valid = name.is_ascii_alphanumeric() || matches!(name, '"' | '-' | '+' | '*');
    let reg = valid
        .then(|| with_registers(|file, clip| file.get(Some(name), clip)))
        .flatten();
    let Some(reg) = reg else {
        state.beep();
        return;
    };
    with_registers(|file, _| file.set_last_executed(name.to_ascii_lowercase()));
    let mut text = reg.lines.join("\n");
    if reg.kind == RegKind::Line {
        text.push('\n');
    }
    let keys = decode(&text);
    if keys.len().saturating_mul(count) > MAX_MACRO_KEYS {
        state.message = Some(format!("macro stopped after {MAX_MACRO_KEYS} keys"));
        state.beep();
        return;
    }
    let all: Vec<KeyEvent> = (0..count).flat_map(|_| keys.iter().copied()).collect();
    state.macros.push_front(all);
}

/// `@:`: the last `:` command line again, [count] times.
fn repeat_ex(textarea: &mut TextArea<'static>, state: &mut VimState, count: usize) {
    let Some(line) = super::search::with_globals(|g| g.cmd_history.last().cloned()) else {
        state.message = Some("E30: No previous command line".to_string());
        state.beep();
        return;
    };
    for _ in 0..count {
        if let Err(message) = super::substitute::execute_ex(textarea, state, &line) {
            state.message = Some(message);
            state.beep();
            return;
        }
    }
}

/// The special keys neovim records as `K_SPECIAL` and a two-character code.
const SPECIAL: &[(KeyCode, &str)] = &[
    (KeyCode::Backspace, "kb"),
    (KeyCode::Delete, "kD"),
    (KeyCode::Left, "kl"),
    (KeyCode::Right, "kr"),
    (KeyCode::Up, "ku"),
    (KeyCode::Down, "kd"),
    (KeyCode::Home, "kh"),
    (KeyCode::End, "@7"),
    (KeyCode::PageUp, "kP"),
    (KeyCode::PageDown, "kN"),
    (KeyCode::Insert, "kI"),
    (KeyCode::BackTab, "kB"),
    (KeyCode::F(1), "k1"),
    (KeyCode::F(2), "k2"),
    (KeyCode::F(3), "k3"),
    (KeyCode::F(4), "k4"),
    (KeyCode::F(5), "k5"),
    (KeyCode::F(6), "k6"),
    (KeyCode::F(7), "k7"),
    (KeyCode::F(8), "k8"),
    (KeyCode::F(9), "k9"),
    (KeyCode::F(10), "k;"),
    (KeyCode::F(11), "F1"),
    (KeyCode::F(12), "F2"),
];

/// Keys as the text neovim keeps in a recorded register.
pub(super) fn encode(keys: &[KeyEvent]) -> String {
    let mut out = String::new();
    for key in keys {
        encode_key(*key, &mut out);
    }
    out
}

fn encode_key(key: KeyEvent, out: &mut String) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let simple = match key.code {
        KeyCode::Char(c) if !alt && !ctrl => Some(c),
        // CTRL with a letter (or @ [ \ ] ^ _) is one control character.
        KeyCode::Char(c) if ctrl && !alt => control_char(c),
        KeyCode::Esc if key.modifiers.is_empty() => Some('\x1b'),
        KeyCode::Enter if key.modifiers.is_empty() => Some('\r'),
        KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
        _ => None,
    };
    if let Some(c) = simple {
        if c == K_SPECIAL {
            out.extend([K_SPECIAL, KS_SPECIAL, 'X']);
        } else {
            out.push(c);
        }
        return;
    }
    let mut mask = 0;
    if ctrl {
        mask |= MOD_CTRL;
    }
    if alt {
        mask |= MOD_ALT;
    }
    if shift && !matches!(key.code, KeyCode::Char(_)) {
        mask |= MOD_SHIFT;
    }
    if mask != 0 {
        out.push(K_SPECIAL);
        out.push(KS_MODIFIER);
        out.push(char::from_u32(mask).unwrap_or('\0'));
    }
    match key.code {
        KeyCode::Char(c) => out.push(c),
        KeyCode::Esc => out.push('\x1b'),
        KeyCode::Enter => out.push('\r'),
        KeyCode::Tab => out.push('\t'),
        code => {
            if let Some((_, name)) = SPECIAL.iter().find(|(k, _)| *k == code) {
                out.push(K_SPECIAL);
                out.push_str(name);
            }
        }
    }
}

/// CTRL-`c` as one control character, when there is one.
fn control_char(c: char) -> Option<char> {
    let c = c.to_ascii_lowercase();
    match c {
        'a'..='z' => char::from_u32(c as u32 - 'a' as u32 + 1),
        '@' | ' ' => Some('\0'),
        '[' => Some('\x1b'),
        '\\' => Some('\x1c'),
        ']' => Some('\x1d'),
        '^' => Some('\x1e'),
        '_' => Some('\x1f'),
        _ => None,
    }
}

/// The keys a register's text stands for when it is run.
pub(super) fn decode(text: &str) -> Vec<KeyEvent> {
    let mut keys = Vec::new();
    let mut chars = text.chars().peekable();
    let mut mods = KeyModifiers::NONE;
    while let Some(c) = chars.next() {
        let code = if c == K_SPECIAL {
            match chars.next() {
                Some(KS_MODIFIER) => {
                    let mask = chars.next().map_or(0, |m| m as u32);
                    if mask & MOD_SHIFT != 0 {
                        mods |= KeyModifiers::SHIFT;
                    }
                    if mask & MOD_CTRL != 0 {
                        mods |= KeyModifiers::CONTROL;
                    }
                    if mask & MOD_ALT != 0 {
                        mods |= KeyModifiers::ALT;
                    }
                    continue;
                }
                Some(KS_SPECIAL) => {
                    chars.next();
                    KeyCode::Char(K_SPECIAL)
                }
                Some(a) => {
                    let b = chars.next().unwrap_or(' ');
                    let name: String = [a, b].iter().collect();
                    match SPECIAL.iter().find(|(_, n)| *n == name) {
                        Some((code, _)) => *code,
                        None => continue,
                    }
                }
                None => break,
            }
        } else {
            match c {
                '\x1b' => KeyCode::Esc,
                '\r' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                // A line break is CTRL-J (`<NL>`): down a line in normal
                // mode, a new line in insert mode.
                '\n' => {
                    mods |= KeyModifiers::CONTROL;
                    KeyCode::Char('j')
                }
                '\x7f' => KeyCode::Backspace,
                '\0' => {
                    mods |= KeyModifiers::CONTROL;
                    KeyCode::Char('@')
                }
                '\x01'..='\x1a' => {
                    mods |= KeyModifiers::CONTROL;
                    KeyCode::Char(char::from_u32(c as u32 - 1 + 'a' as u32).unwrap_or('a'))
                }
                '\x1c'..='\x1f' => {
                    mods |= KeyModifiers::CONTROL;
                    KeyCode::Char(['\\', ']', '^', '_'][c as usize - 0x1c])
                }
                c => KeyCode::Char(c),
            }
        };
        keys.push(KeyEvent::new(code, mods));
        mods = KeyModifiers::NONE;
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn keys_round_trip_through_neovim_register_text() {
        let keys = vec![
            key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            key(KeyCode::Char('!'), KeyModifiers::NONE),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('j'), KeyModifiers::NONE),
        ];
        // neovim's `getreg('a')` after `qaA!<Esc>jq` is "A!\x1bj".
        assert_eq!(encode(&keys), "A!\x1bj");
        let back = decode("A!\x1bj");
        assert_eq!(back[0].code, KeyCode::Char('A'));
        assert_eq!(back[2].code, KeyCode::Esc);
        let special = vec![
            key(KeyCode::Backspace, KeyModifiers::NONE),
            key(KeyCode::Left, KeyModifiers::NONE),
            key(KeyCode::Char('w'), KeyModifiers::CONTROL),
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(KeyCode::Char('x'), KeyModifiers::ALT),
            key(KeyCode::Char('\u{80}'), KeyModifiers::NONE),
        ];
        let text = encode(&special);
        assert!(text.starts_with("\u{80}kb\u{80}kl\x17"));
        assert_eq!(decode(&text), special);
        // A line break runs as CTRL-J; a control character as its chord.
        assert_eq!(
            decode("\n\x01"),
            vec![
                key(KeyCode::Char('j'), KeyModifiers::CONTROL),
                key(KeyCode::Char('a'), KeyModifiers::CONTROL)
            ]
        );
    }

    #[test]
    fn typed_keys_are_kept_only_while_recording_and_not_replaying() {
        let mut m = MacroState::default();
        m.typed(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(m.recording(), None);
        m.recording = Some(('a', Vec::new()));
        m.typed(key(KeyCode::Char('x'), KeyModifiers::NONE));
        m.typed(key(KeyCode::Char('y'), KeyModifiers::NONE));
        m.untype();
        m.push_front(decode("ab"));
        m.push_front(decode("c"));
        assert_eq!(m.next_key().map(|k| k.code), Some(KeyCode::Char('c')));
        assert!(m.running());
        m.typed(key(KeyCode::Char('z'), KeyModifiers::NONE));
        assert_eq!(m.recording.as_ref().map(|(_, k)| k.len()), Some(1));
        m.flush();
        assert!(!m.has_queued());
        assert_eq!(m.end_run(), None);
        assert!(!m.running());
    }
}
