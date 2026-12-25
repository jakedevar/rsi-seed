//! #6585 S7: undo and redo, driven through a real `InputSurface` so insert
//! sessions, Esc and cursor keys take the path every surface takes. Every
//! expected text and cursor was taken from neovim 0.12 (`nvim --clean`,
//! the buffer loaded from a file so `U` starts empty), except where a
//! comment says otherwise.

use super::{UNDO_LEVELS, VimCaps, clear_registers, move_cursor_to};
use crate::input_surface::{self, InputSurface, InputSurfaceConfig};
use crate::textarea_cursor::CursorPos;
use crate::types::PopupMode;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Split `keys` into key events: plain characters, plus `<Esc>`, `<CR>`,
/// `<Left>`, `<C-r>` and `<C-a>`.
fn parse_keys(keys: &str) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut rest = keys;
    while let Some(ch) = rest.chars().next() {
        let named = [
            ("<Esc>", KeyEvent::from(KeyCode::Esc)),
            ("<CR>", KeyEvent::from(KeyCode::Enter)),
            ("<Left>", KeyEvent::from(KeyCode::Left)),
            (
                "<C-r>",
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            ),
            (
                "<C-a>",
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            ),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name));
        match named {
            Some((name, key)) => {
                out.push(key);
                rest = &rest[name.len()..];
            }
            None => {
                out.push(KeyEvent::from(KeyCode::Char(ch)));
                rest = &rest[ch.len_utf8()..];
            }
        }
    }
    out
}

fn config() -> InputSurfaceConfig<'static> {
    InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: VimCaps::ALL,
    }
}

fn surface_with(text: &str, start: (usize, usize)) -> InputSurface {
    clear_registers();
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut surface = InputSurface::default();
    *surface.textarea = ratatui_textarea::TextArea::new(lines);
    move_cursor_to(&mut surface.textarea, start.0, start.1);
    surface
}

fn feed(surface: &mut InputSurface, keys: &str) {
    let config = config();
    for key in parse_keys(keys) {
        input_surface::handle_key(surface, key, &config);
    }
}

type Case = (
    &'static str,
    (usize, usize),
    &'static str,
    &'static str,
    (usize, usize),
);

fn check(cases: &[Case]) {
    for &(text, start, keys, expected, cursor) in cases {
        let mut surface = surface_with(text, start);
        feed(&mut surface, keys);
        assert_eq!(surface.content(), expected, "{keys} on {text:?}");
        assert_eq!(
            surface.textarea.cursor_pos(),
            cursor,
            "{keys} on {text:?} cursor"
        );
        assert_eq!(surface.mode, PopupMode::Normal, "{keys} on {text:?} mode");
    }
}

/// An insert session and the command that opened it are one step; a
/// cursor key in insert mode splits it.
#[test]
fn an_insert_session_is_one_step() {
    check(&[
        ("foo bar baz", (0, 5), "ciwXY<Esc>u", "foo bar baz", (0, 4)),
        ("foo bar baz", (0, 5), "ciwXY<Esc>uu", "foo bar baz", (0, 4)),
        ("foo bar baz", (0, 1), "Aqq<Esc>u", "foo bar baz", (0, 10)),
        ("abc\nb\nc", (0, 1), "ihi<Esc>u", "abc\nb\nc", (0, 1)),
        ("abc\nb\nc", (0, 1), "ohi<Esc>u", "abc\nb\nc", (0, 1)),
        ("abc\nb\nc", (1, 0), "Ohi<Esc>u", "abc\nb\nc", (1, 0)),
        (
            "abc def\nx",
            (0, 1),
            "ihi<CR>yo<Esc>u",
            "abc def\nx",
            (0, 1),
        ),
        (
            "abc def\nx",
            (0, 1),
            "ihi<Left>yo<Esc>u",
            "ahibc def\nx",
            (0, 2),
        ),
        (
            "abc def\nx",
            (0, 1),
            "ihi<Left>yo<Esc>uu",
            "abc def\nx",
            (0, 1),
        ),
        ("ab", (0, 1), "3ihi<Esc>u", "ab", (0, 1)),
        ("ab", (0, 1), "3ihi<Esc>u<C-r>", "ahihihib", (0, 1)),
        ("one\ntwo", (0, 1), "Sxx<Esc>u", "one\ntwo", (0, 0)),
        ("one\ntwo", (0, 2), "ccx<Esc>u", "one\ntwo", (0, 0)),
        ("one\ntwo", (0, 1), "Cxx<Esc>u", "one\ntwo", (0, 1)),
        (
            "one\ntwo\nthree",
            (0, 2),
            "2ccx<Esc>u",
            "one\ntwo\nthree",
            (1, 2),
        ),
        (
            "one\ntwo\nthree",
            (0, 2),
            "cjx<Esc>u",
            "one\ntwo\nthree",
            (1, 2),
        ),
    ]);
}

/// Each normal-mode command is one step, and `u` puts the cursor where the
/// change began: the operator's start (`db`), the line for `dd` with its
/// column kept.
#[test]
fn a_normal_command_is_one_step_begun_at_its_start() {
    check(&[
        ("foo bar baz", (0, 5), "xu", "foo bar baz", (0, 5)),
        ("one two", (0, 6), "dbu", "one two", (0, 4)),
        ("foo bar baz", (0, 2), "dwu", "foo bar baz", (0, 2)),
        ("one two", (0, 0), "3xu", "one two", (0, 0)),
        ("a\n  b\nc\nd", (2, 0), "ddu", "a\n  b\nc\nd", (2, 0)),
        ("a\n  bcd\nc\nd", (1, 3), "ddu", "a\n  bcd\nc\nd", (1, 3)),
        ("a\nb\nc\nd", (3, 0), "ddu", "a\nb\nc\nd", (3, 0)),
        ("a\nb\nc\nd", (2, 0), "dku", "a\nb\nc\nd", (1, 0)),
        ("aaa\nbbb\nccc", (2, 2), "ggdju", "aaa\nbbb\nccc", (0, 2)),
        ("abc\nx\ny", (2, 0), "ggdGu", "abc\nx\ny", (0, 0)),
        ("abc\ndef", (0, 1), "ddu<C-r>", "def", (0, 1)),
        (
            "aaa\nbbb\nccc\nddd",
            (3, 2),
            "ggxju",
            "aaa\nbbb\nccc\nddd",
            (0, 2),
        ),
        (
            "aaa\nbbb\nccc\nddd",
            (0, 2),
            "xGu",
            "aaa\nbbb\nccc\nddd",
            (0, 2),
        ),
        ("abc def", (0, 4), "x0u", "abc def", (0, 4)),
        ("abc def", (0, 4), "x0u$<C-r>", "abc ef", (0, 4)),
        ("abc def\nx", (0, 5), "x0u$<C-r>", "abc df\nx", (0, 5)),
        ("one\ntwo", (0, 0), "Jxu", "one two", (0, 3)),
        ("ab\ncd", (0, 0), "xjxkuu", "ab\ncd", (0, 0)),
    ]);
}

/// The S6 edits (J, case, shift, CTRL-A, ~), puts and visual changes are
/// one step each; a case change is no longer a delete and an insert.
#[test]
fn edits_puts_and_visual_changes_undo_in_one_step() {
    check(&[
        ("one two", (0, 4), "gUiwu", "one two", (0, 4)),
        ("one two", (0, 4), "gUiwu<C-r>", "one TWO", (0, 4)),
        ("a\n  b\nc", (0, 0), "Ju", "a\n  b\nc", (0, 0)),
        ("a\n  b\nc", (0, 0), "Ju<C-r>", "a b\nc", (0, 0)),
        ("x 41 y", (0, 0), "<C-a>u", "x 41 y", (0, 0)),
        ("x 41 y", (0, 0), "<C-a>u<C-r>", "x 42 y", (0, 0)),
        ("one two", (0, 5), "~~u", "one tWo", (0, 6)),
        ("  abc\nx", (0, 3), ">>ju", "  abc\nx", (0, 3)),
        ("abc def\nx", (0, 5), "yyjpu", "abc def\nx", (1, 0)),
        (
            "abc def\nx",
            (0, 5),
            "yyjpu<C-r>",
            "abc def\nx\nabc def",
            (1, 0),
        ),
        ("abc def\nx", (0, 1), "yiwwPu", "abc def\nx", (0, 4)),
        ("a\nb\nc", (1, 0), "Vdu", "a\nb\nc", (1, 0)),
        ("a\nb\nc", (1, 0), "Vdu<C-r>", "a\nc", (1, 0)),
        ("abc\ndef\nghi", (1, 1), "Vjdu", "abc\ndef\nghi", (1, 0)),
        ("a\nbc\nc", (1, 1), "Vkdu", "a\nbc\nc", (0, 0)),
        ("a\n  b\nc", (1, 3), "Vj>u", "a\n  b\nc", (1, 0)),
    ]);
}

/// `.` is one step, at the start of the change it repeated.
#[test]
fn dot_repeat_is_one_step() {
    check(&[
        ("abc def ghi\nx", (0, 0), "dw.u", "def ghi\nx", (0, 0)),
        ("abc def\nx", (0, 5), "dw.uu", "abc def\nx", (0, 5)),
        ("a b c", (0, 0), "cwX<Esc>w.u", "X b c", (0, 2)),
        ("a b c", (0, 0), "cwX<Esc>w.uu", "a b c", (0, 0)),
    ]);
}

/// Counts on `u` and `CTRL-R`; `g-` / `g+` walk the same linear history; a
/// new change drops what could be redone.
#[test]
fn counts_timeline_and_redo_list() {
    check(&[
        ("abc\nb\nc", (0, 1), "xxx2u", "ac\nb\nc", (0, 1)),
        ("abcdef", (0, 0), "xxx3u2<C-r>", "cdef", (0, 0)),
        ("abc def", (0, 0), "xxxuu<C-r>", "c def", (0, 0)),
        ("abcdef", (0, 0), "xxxg-g-g+", "cdef", (0, 0)),
        ("abcdef", (0, 0), "xxx2g-", "bcdef", (0, 0)),
        ("abc", (0, 0), "xux<C-r>", "bc", (0, 0)),
        ("foo bar baz", (0, 5), "u", "foo bar baz", (0, 5)),
    ]);
}

/// `U` puts back the last changed line; a second `U` redoes it, `u` takes
/// a `U` back, and a whole-line delete or an added line leaves nothing.
#[test]
fn capital_u_restores_the_last_changed_line() {
    check(&[
        ("abc\nxyz", (0, 1), "xjU", "abc\nxyz", (0, 1)),
        ("abc\nxyz", (0, 1), "xxU", "abc\nxyz", (0, 1)),
        ("abc\nxyz", (0, 1), "xxUU", "a\nxyz", (0, 0)),
        ("abc\nxyz", (0, 1), "xxUu", "a\nxyz", (0, 0)),
        ("abc\nxyz", (0, 1), "xjxkU", "ac\nxyz", (1, 1)),
        ("abc\nxyz", (0, 1), "xjxU", "ac\nxyz", (1, 1)),
        ("abc\nxyz", (0, 1), "xjddU", "ac", (0, 1)),
        ("abc\nxyz\nq", (0, 1), "xjddkU", "ac\nq", (0, 0)),
        ("abc\nxyz", (0, 1), "xxuU", "abc\nxyz", (0, 1)),
        ("abc def", (0, 1), "xihi<Esc>U", "abc def", (0, 1)),
        ("abc def", (0, 1), "xxU$U", "a def", (0, 1)),
        ("abc def", (0, 1), "Ux", "ac def", (0, 1)),
        ("one two", (0, 0), "xxx$xU", "one two", (0, 0)),
        ("one\ntwo", (0, 1), "Cxx<Esc>U", "one\ntwo", (0, 1)),
        ("abc\nxyz\nq", (0, 1), "xJU", "abc\nq", (0, 1)),
        ("abc\nxyz\nq", (1, 1), "xkJU", "abc xz\nxyz", (1, 1)),
    ]);
}

/// The history holds more than tui-textarea's 50 steps (neovim's
/// 'undolevels' is 1000).
#[test]
fn more_than_fifty_steps_undo() {
    let text: String = ('a'..='z').cycle().take(80).collect();
    let mut surface = surface_with(&text, (0, 0));
    feed(&mut surface, &"x".repeat(70));
    assert_eq!(surface.content(), text[70..]);
    assert_eq!(surface.vim_state.undo.undo_depth(), 70);
    feed(&mut surface, &"u".repeat(70));
    assert_eq!(surface.content(), text);
    assert_eq!(surface.textarea.cursor_pos(), (0, 0));
    feed(&mut surface, "70<C-r>");
    assert_eq!(surface.content(), text[70..]);
    assert!(UNDO_LEVELS >= 1000);
}

/// A paste from the app (Ctrl-V) in normal mode is its own step.
#[test]
fn an_app_paste_is_its_own_step() {
    let mut surface = surface_with("abc", (0, 1));
    feed(&mut surface, "x");
    surface.insert_pasted_text("ZZ");
    feed(&mut surface, "<Esc>");
    assert_eq!(surface.content(), "aZZc");
    feed(&mut surface, "u");
    assert_eq!(surface.content(), "ac");
    feed(&mut surface, "u");
    assert_eq!(surface.content(), "abc");
}

/// A cleared surface (the input bar after a submit) starts a new history.
#[test]
fn clear_starts_a_new_history() {
    let mut surface = surface_with("abc", (0, 1));
    feed(&mut surface, "x");
    surface.clear();
    assert_eq!(surface.vim_state.undo.undo_depth(), 0);
    feed(&mut surface, "ihi<Esc>u");
    assert_eq!(surface.content(), "");
}
