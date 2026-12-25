//! #6585 S6: `J` / `gJ`, the case operators (`g~` `gu` `gU` `g?` `~`), the
//! shift operators (`>` `<`) and `CTRL-A` / `CTRL-X`, in normal and visual
//! mode and through `.`.
//!
//! Every expected text and cursor comes from headless neovim 0.12
//! (`nvim --clean`, a buffer with no filetype, `set sw=4 et` unless a table
//! says otherwise). The engine's charwise visual selection still stops
//! before the cursor (S9), so a `v` case below moves one character further
//! than the neovim keys it was checked against (engine `vlll~` = neovim
//! `vll~`); `V` cases are the same keys in both.

use super::tests::{make_textarea, text_content};
use super::{FileEditorCtx, VimCaps, VimState, clear_registers, handle_vim_normal, move_cursor_to};
use crate::textarea_cursor::CursorPos;
use crate::types::IndentStyle;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// `\u{1}` is CTRL-A, `\u{18}` CTRL-X; every other char is that key.
fn key_for(ch: char) -> KeyEvent {
    match ch {
        '\u{1}' => KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        '\u{18}' => KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        _ => KeyEvent::from(KeyCode::Char(ch)),
    }
}

/// Drive `keys` from `start` through a surface context with `style` and
/// every capability. Returns the text and the cursor.
fn run(
    text: &str,
    start: (usize, usize),
    keys: &str,
    style: IndentStyle,
) -> (String, (usize, usize)) {
    clear_registers();
    let mut ta = make_textarea(text);
    let mut state = VimState::default();
    move_cursor_to(&mut ta, start.0, start.1);
    for ch in keys.chars() {
        let lines: Vec<String> = ta.lines().to_vec();
        let ctx = FileEditorCtx {
            indent_style: style,
            lines: &lines,
            wrap_width: None,
            caps: VimCaps::ALL,
        };
        handle_vim_normal(&mut ta, &mut state, key_for(ch), Some(&ctx));
    }
    (text_content(&ta), ta.cursor_pos())
}

type Case = (
    &'static str,
    (usize, usize),
    &'static str,
    &'static str,
    (usize, usize),
);

fn check(cases: &[Case], style: IndentStyle) {
    for &(text, start, keys, want, cursor) in cases {
        let (got, at) = run(text, start, keys, style);
        assert_eq!(got, want, "{text:?} {start:?} {keys:?}");
        assert_eq!(at, cursor, "cursor: {text:?} {start:?} {keys:?}");
    }
}

const SPACES4: IndentStyle = IndentStyle {
    use_tabs: false,
    width: 4,
};

#[test]
fn join_and_gj_match_neovim() {
    check(
        &[
            ("foo\n   bar\nbaz", (0, 1), "J", "foo bar\nbaz", (0, 3)),
            ("foo\n   bar\nbaz", (0, 1), "3J", "foo bar baz", (0, 7)),
            ("foo\n   bar\nbaz", (0, 1), "gJ", "foo   bar\nbaz", (0, 3)),
            ("foo\n   bar\nbaz", (0, 1), "3gJ", "foo   barbaz", (0, 9)),
            ("foo \n)bar", (0, 0), "J", "foo )bar", (0, 4)),
            ("a\nb\nc", (2, 0), "J", "a\nb\nc", (2, 0)),
            ("a\nb\nc", (1, 0), "5J", "a\nb c", (1, 1)),
            ("foo\n   ", (0, 0), "J", "foo", (0, 2)),
            // Visual J / gJ join the selected lines, two at least.
            (
                "Hello World foo\nsecond Line",
                (0, 2),
                "VjJ",
                "Hello World foo second Line",
                (0, 15),
            ),
            ("foo\n   bar\nbaz", (0, 1), "VJ", "foo bar\nbaz", (0, 3)),
            ("foo\n   bar\nbaz", (0, 1), "VjjgJ", "foo   barbaz", (0, 9)),
            // Dot repeat.
            (
                "foo\n  bar\nbaz\nqux",
                (0, 0),
                "J.",
                "foo bar baz\nqux",
                (0, 7),
            ),
            ("a\n b\nc\n d", (0, 0), "gJj.", "a b\nc d", (1, 1)),
        ],
        SPACES4,
    );
}

#[test]
fn case_operators_match_neovim() {
    const T: &str = "Hello World foo\nsecond Line";
    check(
        &[
            (T, (0, 3), "g~w", "HelLO World foo\nsecond Line", (0, 3)),
            (T, (0, 3), "gUiw", "HELLO World foo\nsecond Line", (0, 0)),
            (T, (0, 3), "guu", "hello world foo\nsecond Line", (0, 0)),
            (T, (0, 3), "gUU", "HELLO WORLD FOO\nsecond Line", (0, 0)),
            (T, (0, 3), "g~~", "hELLO wORLD FOO\nsecond Line", (0, 0)),
            (T, (0, 3), "g??", "Uryyb Jbeyq sbb\nsecond Line", (0, 0)),
            (T, (0, 3), "g?w", "Helyb World foo\nsecond Line", (0, 3)),
            (T, (0, 3), "gUgU", "HELLO WORLD FOO\nsecond Line", (0, 0)),
            (T, (0, 3), "gugu", "hello world foo\nsecond Line", (0, 0)),
            (T, (0, 3), "g~$", "HelLO wORLD FOO\nsecond Line", (0, 3)),
            (T, (0, 3), "gUe", "HelLO World foo\nsecond Line", (0, 3)),
            (T, (0, 3), "2gUw", "HelLO WORLD foo\nsecond Line", (0, 3)),
            (T, (0, 3), "gU2j", "HELLO WORLD FOO\nSECOND LINE", (0, 3)),
            (T, (0, 3), "g~ip", "hELLO wORLD FOO\nSECOND lINE", (0, 0)),
            (T, (1, 2), "gUk", "HELLO WORLD FOO\nSECOND LINE", (0, 2)),
            (T, (1, 2), "3guu", T, (1, 2)),
            ("straße", (0, 0), "gUU", "STRAẞE", (0, 0)),
            // ~ ('notildeop') switches [count] characters and moves on.
            ("abc", (0, 1), "~", "aBc", (0, 2)),
            ("abc", (0, 1), "5~", "aBC", (0, 2)),
            ("abc", (0, 2), "~", "abC", (0, 2)),
            ("", (0, 0), "~", "", (0, 0)),
            // Visual u U ~ g?.
            (T, (0, 2), "Vu", "hello world foo\nsecond Line", (0, 0)),
            (T, (0, 2), "VjU", "HELLO WORLD FOO\nSECOND LINE", (0, 0)),
            (T, (0, 2), "vlll~", "HeLLO World foo\nsecond Line", (0, 2)),
            (T, (0, 6), "vlllU", "Hello WORLd foo\nsecond Line", (0, 6)),
            (T, (0, 0), "vwg?", "Uryyb Jorld foo\nsecond Line", (0, 0)),
            // Dot repeat.
            ("abc", (0, 0), "~.", "ABc", (0, 2)),
            (T, (0, 3), "g~~j.", "hELLO wORLD FOO\nSECOND lINE", (1, 0)),
            (T, (0, 3), "gUiwW.", "HELLO WORLD foo\nsecond Line", (0, 6)),
            (T, (0, 2), "vlll~l.", "HeLlo world foo\nsecond Line", (0, 3)),
        ],
        SPACES4,
    );
}

#[test]
fn shift_operators_match_neovim() {
    const T: &str = "ab cd\n      ef\n\n  gh";
    check(
        &[
            (T, (0, 3), ">>", "    ab cd\n      ef\n\n  gh", (0, 3)),
            (T, (0, 3), "<<", T, (0, 3)),
            (T, (0, 3), "3>>", "    ab cd\n          ef\n\n  gh", (0, 3)),
            (T, (0, 3), ">j", "    ab cd\n          ef\n\n  gh", (0, 3)),
            (T, (0, 3), ">2j", "    ab cd\n          ef\n\n  gh", (0, 3)),
            (T, (0, 3), "<ip", "ab cd\n  ef\n\n  gh", (0, 3)),
            (T, (0, 3), ">w", "    ab cd\n      ef\n\n  gh", (0, 3)),
            (
                T,
                (0, 3),
                ">G",
                "    ab cd\n          ef\n\n      gh",
                (0, 3),
            ),
            (T, (0, 3), ">}", "    ab cd\n          ef\n\n  gh", (0, 3)),
            ("  x", (0, 2), "<<", "x", (0, 0)),
            ("  ", (0, 1), ">>", "      ", (0, 1)),
            ("\t x", (0, 2), ">>", "             x", (0, 9)),
            ("\tx", (0, 1), "<<", "    x", (0, 4)),
            ("a\nb\nc", (1, 0), ">k", "    a\n    b\nc", (0, 0)),
            ("a\nb", (1, 0), "5>>", "a\nb", (1, 0)),
            // Visual: [count] shift widths.
            (T, (0, 3), "Vj>", "    ab cd\n          ef\n\n  gh", (0, 3)),
            (
                T,
                (0, 3),
                "Vj3>",
                "            ab cd\n                  ef\n\n  gh",
                (0, 3),
            ),
            (T, (0, 3), "Vj<", "ab cd\n  ef\n\n  gh", (0, 3)),
            // Dot repeat.
            (T, (0, 3), ">>.", "        ab cd\n      ef\n\n  gh", (0, 3)),
            (T, (0, 3), ">>j.", "    ab cd\n          ef\n\n  gh", (1, 3)),
            (
                T,
                (0, 3),
                "2>>j.",
                "    ab cd\n              ef\n\n  gh",
                (1, 3),
            ),
            (
                T,
                (0, 3),
                "Vj>.",
                "        ab cd\n              ef\n\n  gh",
                (0, 3),
            ),
        ],
        SPACES4,
    );
}

/// A surface that indents with tabs (`set sw=4 ts=4 noet` in neovim).
#[test]
fn shift_operators_indent_with_tabs() {
    check(
        &[
            ("\t x", (0, 2), ">>", "\t\t x", (0, 1)),
            ("      x", (0, 6), ">>", "\t\t  x", (0, 1)),
            ("\t\tx", (0, 2), "<<", "\tx", (0, 1)),
            ("ab\ncd", (0, 1), ">j", "\tab\n\tcd", (0, 0)),
            ("\t\tab", (0, 2), "V<", "\tab", (0, 2)),
        ],
        IndentStyle {
            use_tabs: true,
            width: 4,
        },
    );
}

#[test]
fn increment_and_decrement_match_neovim() {
    check(
        &[
            ("x 5 y", (0, 0), "\u{1}", "x 6 y", (0, 2)),
            ("x 5 y", (0, 0), "3\u{1}", "x 8 y", (0, 2)),
            ("x 5 y", (0, 0), "\u{18}", "x 4 y", (0, 2)),
            ("a0", (0, 0), "\u{18}", "a-1", (0, 2)),
            ("007", (0, 0), "\u{1}", "008", (0, 2)),
            ("0xFF", (0, 2), "\u{1}", "0x100", (0, 4)),
            ("abc", (0, 0), "\u{1}", "abc", (0, 0)),
            // Visual, and g for a progression.
            ("1\n1\n1", (0, 0), "VG\u{1}", "2\n2\n2", (0, 0)),
            ("1\n1\n1", (0, 0), "VGg\u{1}", "2\n3\n4", (0, 0)),
            ("1\n1\nx\n1", (0, 0), "VG2g\u{1}", "3\n5\nx\n7", (0, 0)),
            ("a1 2\nb3 4", (0, 2), "vj\u{1}", "a1 3\nb4 4", (0, 2)),
            ("5\n5", (1, 0), "Vk\u{1}", "6\n6", (0, 0)),
            ("a 1\nb 2", (0, 0), "Vj3\u{1}", "a 4\nb 5", (0, 0)),
            ("x 9\ny 8", (0, 0), "Vj\u{18}", "x 8\ny 7", (0, 0)),
            ("-5 x", (0, 1), "vl\u{1}", "-6 x", (0, 1)),
            ("-1", (0, 0), "vll2\u{1}", "1", (0, 0)),
            ("x-5", (0, 0), "vll\u{1}", "x-4", (0, 0)),
            // Dot repeat keeps the count; [count]. replaces it.
            ("x 5 y", (0, 0), "\u{1}.", "x 7 y", (0, 2)),
            ("x 5 y", (0, 0), "3\u{1}.", "x 11 y", (0, 3)),
            ("x 5 y", (0, 0), "3\u{1}2.", "x 10 y", (0, 3)),
            ("1\n1\n1", (0, 0), "VG\u{1}.", "3\n3\n3", (0, 0)),
            ("1\n1\n1", (0, 0), "VGg\u{1}j.", "2\n4\n6", (1, 0)),
        ],
        SPACES4,
    );
}

/// A surface whose RSI binding owns `>` / `<` or CTRL-A leaves the key
/// unhandled there; CTRL-X still works.
#[test]
fn input_bar_caps_leave_shift_and_ctrl_a_to_rsi() {
    use super::{VimAction, VimSurface};
    let caps = VimCaps::for_surface(VimSurface::SessionInputBar);
    for (keys, want, last) in [
        (">", "x 5", VimAction::Unhandled),
        ("<", "x 5", VimAction::Unhandled),
        ("\u{1}", "x 5", VimAction::Unhandled),
        ("\u{18}", "x 4", VimAction::Consumed),
        ("gUU", "X 5", VimAction::Consumed),
    ] {
        let mut ta = make_textarea("x 5");
        let mut state = VimState::default();
        let mut action = VimAction::Consumed;
        for ch in keys.chars() {
            let lines: Vec<String> = ta.lines().to_vec();
            let ctx = FileEditorCtx {
                indent_style: SPACES4,
                lines: &lines,
                wrap_width: None,
                caps,
            };
            action = handle_vim_normal(&mut ta, &mut state, key_for(ch), Some(&ctx));
        }
        assert_eq!(text_content(&ta), want, "{keys:?}");
        assert_eq!(action, last, "{keys:?}");
    }
}
