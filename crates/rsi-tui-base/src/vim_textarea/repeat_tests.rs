//! #6585 S5: dot repeat, driven through a real `InputSurface` so insert
//! mode, Esc and the insert-key log take the path every surface takes.
//! Every expected text and cursor was taken from neovim 0.12 (`nvim
//! --clean`), except where a comment says otherwise.

use super::{VimCaps, clear_registers, move_cursor_to};
use crate::input_surface::{self, InputSurface, InputSurfaceConfig};
use crate::textarea_cursor::CursorPos;
use crate::types::PopupMode;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Split `keys` into key events: plain characters, plus `<Esc>`, `<BS>`,
/// `<CR>`, `<Left>` and `<C-w>`.
fn parse_keys(keys: &str) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut rest = keys;
    while let Some(ch) = rest.chars().next() {
        let named = [
            ("<Esc>", KeyEvent::from(KeyCode::Esc)),
            ("<BS>", KeyEvent::from(KeyCode::Backspace)),
            ("<CR>", KeyEvent::from(KeyCode::Enter)),
            ("<Left>", KeyEvent::from(KeyCode::Left)),
            (
                "<C-w>",
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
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

/// Type `keys` into a normal-mode surface holding `text` with the cursor at
/// `start`; returns the text, the cursor and the mode.
fn type_keys(text: &str, start: (usize, usize), keys: &str) -> (String, (usize, usize), PopupMode) {
    clear_registers();
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut surface = InputSurface::default();
    *surface.textarea = ratatui_textarea::TextArea::new(lines);
    move_cursor_to(&mut surface.textarea, start.0, start.1);
    let config = InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: VimCaps::ALL,
    };
    for key in parse_keys(keys) {
        input_surface::handle_key(&mut surface, key, &config);
    }
    (
        surface.content(),
        surface.textarea.cursor_pos(),
        surface.mode,
    )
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
        let (after, at, mode) = type_keys(text, start, keys);
        assert_eq!(after, expected, "{keys} on {text:?}");
        assert_eq!(at, cursor, "{keys} on {text:?} cursor");
        assert_eq!(mode, PopupMode::Normal, "{keys} on {text:?} mode");
    }
}

#[test]
fn counts_are_part_of_the_change_and_a_new_count_replaces_them() {
    #[rustfmt::skip]
    check(&[
        ("abcdefghij", (0, 0), "3x.", "ghij", (0, 0)),
        // 3x, then 2 (kept for the next .), then 2 again.
        ("abcdefghijklmnop", (0, 0), "3x2..", "hijklmnop", (0, 0)),
        ("a b c d e f g h", (0, 0), "d2w3.", "f g h", (0, 0)),
        // 2d2w records 4dw.
        ("a b c d e f g h", (0, 0), "2d2w.", "", (0, 0)),
        ("abcdefgh", (0, 0), "rxl3.", "xxxxefgh", (0, 3)),
        ("abcdef", (0, 0), "2~.", "ABCDef", (0, 4)),
        ("foo bar baz", (0, 0), "ciwX<Esc>w2.", "X Xbaz", (0, 2)),
    ]);
}

/// `[count]J` joins [count] lines (at least two), and `.` joins as many.
/// Only the text is compared: neovim's cursor and leading-blank rules for
/// `J` come with `gJ` in #6585 S6.
#[test]
fn counted_join_repeats_the_same_number_of_lines() {
    let (after, _, _) = type_keys("a\nb\nc\nd\ne", (0, 0), "3Jj.");
    assert_eq!(after, "a b c\nd e");
    let (after, _, _) = type_keys("a\nb\nc", (0, 0), "J");
    assert_eq!(after, "a b\nc");
}

#[test]
fn inserts_repeat_from_the_typed_keys() {
    #[rustfmt::skip]
    check(&[
        ("ab\ncd", (0, 0), "A;<Esc>j.", "ab;\ncd;", (1, 2)),
        ("ab\ncd\nef", (0, 0), "A;<Esc>j.j3.", "ab;\ncd;\nef;;;", (2, 4)),
        ("ab", (0, 0), "a12<Esc>.", "a1212b", (0, 4)),
        ("  ab\n  cd", (0, 3), "Ix<Esc>j.", "  xab\n  xcd", (1, 2)),
        ("xy", (0, 1), "ihi<Esc>3.", "xhhihihiiy", (0, 7)),
        // Backspace and Ctrl-W replay as typed, not as a diff.
        ("xy", (0, 0), "ihelxo<BS><BS>lo<Esc>.", "hellhellooxy", (0, 8)),
        ("xy", (0, 0), "ifoo bar<C-w>baz<Esc>.", "foo bafoo bazzxy", (0, 12)),
        ("ab", (0, 0), "ix<CR>y<Esc>.", "x\nx\nyyab", (2, 0)),
        // An arrow key restarts the change: . inserts only "bar".
        ("xy", (0, 0), "ifoo<Left>bar<Esc>$.", "fobaroxbary", (0, 9)),
        // An empty insert is still the last change.
        ("abc", (0, 0), "xi<Esc>.", "bc", (0, 0)),
        ("a\nb", (0, 0), "onew<Esc>.", "a\nnew\nnew\nb", (2, 2)),
        ("a\nb", (0, 0), "onew<Esc>2.", "a\nnew\nnew\nnew\nb", (3, 2)),
        ("a\nb", (1, 0), "Onew<Esc>.", "a\nnew\nnew\nb", (1, 2)),
        ("foo bar baz", (0, 0), "ciwX<Esc>w.", "X X baz", (0, 2)),
    ]);
}

#[test]
fn counted_inserts_repeat_their_text_when_insert_mode_ends() {
    #[rustfmt::skip]
    check(&[
        ("xy", (0, 0), "3ihi<Esc>", "hihihixy", (0, 5)),
        ("a\nb", (0, 0), "2onew<Esc>", "a\nnew\nnew\nb", (2, 2)),
        ("a\nb", (1, 0), "2Onew<Esc>", "a\nnew\nnew\nb", (2, 2)),
        // Esc steps back onto the last typed character, not before column 0.
        ("abc", (0, 2), "a<Esc>", "abc", (0, 2)),
        ("ab", (0, 0), "i<Esc>", "ab", (0, 0)),
    ]);
}

#[test]
fn puts_repeat_and_numbered_registers_step_up() {
    #[rustfmt::skip]
    check(&[
        ("abcdef", (0, 0), "xp.", "baacdef", (0, 2)),
        ("abc", (0, 0), "yl3p.", "aaaaaaabc", (0, 6)),
        ("abc", (0, 0), "ylp2.", "aaaabc", (0, 3)),
        ("abc", (0, 0), "ylgp.", "aabac", (0, 4)),
        ("a\nb", (0, 0), "yyp.", "a\na\na\nb", (2, 0)),
        ("foo bar", (0, 0), "\"ayiww\"ap.", "foo bfoofooar", (0, 10)),
        // "1p then . puts "2, then "3 (:h redo-register).
        ("1\n2\n3\n4\n5", (0, 0), "dddddd\"1p..", "4\n3\n2\n1\n5", (3, 0)),
        // A named register is used again; a yank is not a change.
        ("a\nb\nc\nd", (0, 0), "\"add.\"ap", "c\nb\nd", (1, 0)),
        ("abc def", (0, 0), "xyiw.", "c def", (0, 0)),
    ]);
}

#[test]
fn visual_changes_repeat_on_the_same_size() {
    #[rustfmt::skip]
    check(&[
        // The size, not the object: . deletes three characters.
        ("foo barbaz qux", (0, 0), "viwdw.", " baz qux", (0, 1)),
        ("foo bar baz", (0, 0), "viwcX<Esc>w.", "X X baz", (0, 2)),
        ("a\nb\nc\nd\ne\nf", (0, 0), "Vjd.", "e\nf", (0, 0)),
        ("a\nb\nc\nd\ne", (0, 0), "Vjcnew<Esc>j.", "new\nnew\ne", (1, 2)),
        ("a\nb\n\nc\nd\n\ne", (0, 0), "vipd.", "d\n\ne", (0, 0)),
        // Neovim repeats a visual put as a delete of that size; P's goes
        // to the black hole, so the unnamed register still holds "a".
        ("foo bar baz", (0, 0), "yiwwviwpw.", "foo foo ", (0, 7)),
        ("a bb cc dd", (0, 0), "yiwwviwPw.", "a a  dd", (0, 4)),
    ]);
}
