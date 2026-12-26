//! Visual mode tables (#6585 S9). Every expected text and cursor comes from
//! headless nvim 0.12 --clean, driven with the same keys from the same
//! start through a real input surface (insert mode included).

use super::search_tests::run;

type Case = (
    &'static str,
    (usize, usize),
    &'static str,
    &'static str,
    (usize, usize),
);

fn check(cases: &[Case]) {
    for &(text, start, keys, expected, cursor) in cases {
        let (after, at, message) = run(text, start, keys);
        assert_eq!(
            (after.as_str(), at),
            (expected, cursor),
            "{keys:?} on {text:?} (message {message:?})"
        );
    }
}

/// Motions move the cursor end; the selection takes both ends, and a cursor
/// past a line end (`l`, `j`, `$`) takes that line break.
#[test]
fn motions_and_inclusive_ends_match_neovim() {
    check(&[
        ("foo bar", (0, 4), "vlld", "foo ", (0, 3)),
        ("abc\ndef", (0, 0), "vllllld", "def", (0, 0)),
        ("abc\ndef", (0, 1), "vj$d", "a", (0, 0)),
        ("abc\ndef", (0, 1), "v2$d", "a", (0, 0)),
        ("abc\n\ndef", (1, 0), "vd", "abc\ndef", (1, 0)),
        ("foo\nbar", (0, 0), "vwd", "ar", (0, 0)),
        ("abc def\nxy", (0, 4), "vwwd", "abc ", (0, 3)),
        ("abcdef\nab\nabcdef", (0, 4), "vjd", "abcdabcdef", (0, 4)),
        (
            "abcdef\nab\nabcdef",
            (0, 4),
            "vj<Esc>",
            "abcdef\nab\nabcdef",
            (1, 1),
        ),
        (
            "abcdef\nab\nabcdef",
            (0, 4),
            "vjj<Esc>",
            "abcdef\nab\nabcdef",
            (2, 4),
        ),
        ("abcdef\nab\nabcdef", (0, 4), "v$jjd", "abcd", (0, 3)),
        ("abc\ndef", (0, 0), "vlllljd", "", (0, 0)),
        ("abc\ndef", (0, 0), "v$hd", "\ndef", (0, 0)),
        ("abc\ndef", (0, 0), "v$<Esc>", "abc\ndef", (0, 2)),
        ("foo bar baz", (0, 8), "vbd", "foo az", (0, 4)),
        ("foo bar baz", (0, 0), "v2ed", " baz", (0, 0)),
        ("foo bar baz", (0, 10), "vged", "foo ba", (0, 5)),
        ("foo.bar", (0, 6), "v3Ey", "foo.bar", (0, 6)),
        ("a (b c) d", (0, 2), "v%d", "a  d", (0, 2)),
        ("a\nb\n\nc", (0, 0), "v}d", "c", (0, 0)),
        ("one. two. three", (0, 0), "v)d", "wo. three", (0, 0)),
        ("abc def abc", (0, 0), "vfa;d", "bc", (0, 0)),
        ("abc def", (0, 6), "vFbd", "a", (0, 0)),
        ("abc def", (0, 0), "vtdd", "def", (0, 0)),
        ("abcdef", (0, 0), "v3ld", "ef", (0, 0)),
        ("a\nb\nc\nd", (0, 0), "vGd", "", (0, 0)),
        ("a\nb\nc\nd", (3, 0), "vggd", "", (0, 0)),
        ("a\nb\nc\nd", (0, 0), "v3Gd", "\nd", (0, 0)),
        ("  abc", (0, 4), "v^d", "  ", (0, 1)),
        ("abc", (0, 2), "v0d", "", (0, 0)),
        ("abc def", (0, 0), "v5|d", "ef", (0, 0)),
        ("héllo wörld", (0, 0), "vlld", "lo wörld", (0, 0)),
        // nvim columns are bytes: its (0, 4) after `é` is character 3.
        ("héllo wörld", (0, 3), "vwd", "hélörld", (0, 3)),
        ("abc", (0, 0), "vl<C-c>", "abc", (0, 1)),
    ]);
}

/// `v` / `V` switch, `o` / `O` swap ends, `gv` reselects (and swaps), and a
/// count before `v` selects [count] times the last operation's size.
#[test]
fn switching_swapping_gv_and_one_v_match_neovim() {
    check(&[
        ("foo bar baz", (0, 4), "vlohd", "foor baz", (0, 3)),
        ("foo bar baz", (0, 4), "vlohohd", "fooar baz", (0, 3)),
        ("abc def", (0, 1), "vlOd", "a def", (0, 1)),
        ("abc\ndef", (0, 1), "vjo<Esc>", "abc\ndef", (0, 1)),
        ("abc\ndef", (0, 0), "v$o<Esc>", "abc\ndef", (0, 0)),
        ("abc\ndef", (0, 1), "Vjvd", "af", (0, 1)),
        ("abc\ndef\nghi", (0, 1), "vjVd", "ghi", (0, 1)),
        ("abc\ndef", (0, 1), "vv<Esc>", "abc\ndef", (0, 1)),
        ("abc\ndef", (0, 1), "VjV<Esc>", "abc\ndef", (1, 1)),
        ("foo bar baz", (0, 0), "vl<Esc>wgvd", "o bar baz", (0, 0)),
        ("foo bar baz", (0, 4), "viwdgvd", "foo z", (0, 4)),
        ("foo bar baz", (0, 8), "viw<Esc>0viwgvd", "foo bar ", (0, 7)),
        ("a\nb\nc", (0, 0), "Vj<Esc>Ggvd", "c", (0, 0)),
        ("abc\ndef", (0, 0), "v$<Esc>jgvd", "def", (0, 0)),
        ("abcdefgh", (0, 0), "vlldl1vd", "dh", (0, 1)),
        ("abcdefgh", (0, 0), "vlld1vd", "gh", (0, 0)),
        ("abcdefgh", (0, 0), "vlld2vd", "", (0, 0)),
        ("abcdefgh", (0, 0), "3vd", "defgh", (0, 0)),
        ("a\nb\nc\nd", (0, 0), "3Vd", "d", (0, 0)),
        ("a\nb\nc\nd\ne\nf", (0, 0), "Vjdj1vd", "c\nf", (1, 0)),
        ("ab\ncdef\nghij", (0, 1), "vjdl1vd", "aeij", (0, 2)),
        ("ab\ncdef\nghij", (0, 1), "v$dl1vd", "acghij", (0, 2)),
        ("abcdef", (0, 0), "vlyl1vd", "adef", (0, 1)),
    ]);
}

/// The linewise capitals, `r`, `J` / `gJ`, the case operators, `V` deletes
/// and yanks, put over a selection, dot repeat and undo.
#[test]
fn visual_operators_match_neovim() {
    check(&[
        ("abc\ndef\nghi", (0, 1), "vD", "def\nghi", (0, 1)),
        ("abc\ndef\nghi", (0, 1), "vX", "def\nghi", (0, 1)),
        ("abc\ndef\nghi", (0, 1), "vjD", "ghi", (0, 1)),
        ("abc\ndef\nghi", (1, 1), "vYP", "abc\ndef\ndef\nghi", (1, 0)),
        (
            "abc\ndef\nghi",
            (1, 1),
            "vkYjp",
            "abc\ndef\nabc\ndef\nghi",
            (2, 0),
        ),
        (
            "  abc\ndef\nghi",
            (0, 3),
            "vCX<Esc>",
            "  X\ndef\nghi",
            (0, 2),
        ),
        (
            "  abc\ndef\nghi",
            (0, 3),
            "vSX<Esc>",
            "  X\ndef\nghi",
            (0, 2),
        ),
        ("  abc\ndef\nghi", (0, 3), "vjRX<Esc>", "  X\nghi", (0, 2)),
        ("abc\ndef", (0, 1), "vjrx", "axx\nxxf", (0, 1)),
        ("abc\ndef", (0, 1), "vrx", "axc\ndef", (0, 1)),
        ("abc\ndef", (0, 0), "Vrx", "xxx\ndef", (0, 0)),
        ("abc\n\ndef", (0, 1), "vjjr-", "a--\n\n--f", (0, 1)),
        ("aaaa bbbb", (0, 0), "vlrxw.", "xxaa xxbb", (0, 5)),
        ("a\nb\nc\nd", (0, 0), "vD.", "c\nd", (0, 0)),
        ("ab\ncd\nef\ngh", (0, 1), "vjXj.", "ef", (0, 1)),
        ("abc\ndef\nghi", (0, 1), "vjJ", "abc def\nghi", (0, 3)),
        ("abc\ndef\nghi", (0, 1), "vjgJ", "abcdef\nghi", (0, 3)),
        ("abc\ndef\nghi", (0, 1), "vj~", "aBC\nDEf\nghi", (0, 1)),
        ("abc\ndef\nghi", (1, 1), "vk~", "aBC\nDEf\nghi", (0, 1)),
        ("abc\ndef\nghi", (1, 1), "VU", "abc\nDEF\nghi", (1, 0)),
        ("abc\ndef\nghi", (1, 1), "VkU", "ABC\nDEF\nghi", (0, 1)),
        ("abc\ndef\nghi", (0, 1), "vjU", "aBC\nDEf\nghi", (0, 1)),
        ("abc def", (0, 1), "vlg?", "aop def", (0, 1)),
        ("abc\ndef\nghi", (0, 2), "Vd", "def\nghi", (0, 2)),
        ("abc\ndef\nghi", (0, 2), "Vjd", "ghi", (0, 2)),
        ("abc\ndef\nghi", (1, 2), "Vkd", "ghi", (0, 2)),
        ("abc\ndef\nghi", (1, 1), "Vkjjd", "abc", (0, 1)),
        (
            "abc\ndef\nghi",
            (1, 1),
            "VkyP",
            "abc\ndef\nabc\ndef\nghi",
            (0, 0),
        ),
        (
            "abc\ndef\nghi",
            (0, 1),
            "VjyP",
            "abc\ndef\nabc\ndef\nghi",
            (0, 0),
        ),
        ("abc\ndef\nghi", (0, 1), "vjcX<Esc>", "aXf\nghi", (0, 1)),
        ("abc\ndef", (0, 1), "vjyP", "abc\ndebc\ndef", (0, 1)),
        ("abc def", (0, 0), "vey$p", "abc defabc", (0, 9)),
        ("foo bar", (0, 0), "yiwwvllp", "foo foo", (0, 6)),
        ("foo bar", (0, 0), "yiwwvllP", "foo foo", (0, 6)),
        ("abcdef", (0, 0), "vld.", "ef", (0, 0)),
        ("foo bar", (0, 0), "vlldu", "foo bar", (0, 0)),
        ("abc\ndef", (0, 1), "vjdu", "abc\ndef", (0, 1)),
        ("abc\ndef", (0, 1), "vjdu<C-r>", "af", (0, 1)),
    ]);
}

/// `I` types at the selection's start and `A` after its end, as neovim's
/// linewise insert operators place them (the anchor's column counts as 0).
#[test]
fn insert_and_append_match_neovim() {
    check(&[
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "vjIX<Esc>",
            "X  foo bar\nbaz qux",
            (0, 0),
        ),
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "vjAX<Esc>",
            "  foo bar\nbaz qXux",
            (1, 5),
        ),
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "VjIX<Esc>",
            "X  foo bar\nbaz qux",
            (0, 0),
        ),
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "VjAX<Esc>",
            "  foo bar\nbaz qXux",
            (1, 5),
        ),
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "vlIX<Esc>",
            "X  foo bar\nbaz qux",
            (0, 0),
        ),
        (
            "  foo bar\nbaz qux",
            (0, 4),
            "vlAX<Esc>",
            "  foo Xbar\nbaz qux",
            (0, 6),
        ),
        ("abcd", (0, 0), "vAX<Esc>", "Xabcd", (0, 0)),
        ("abcd", (0, 0), "vlAX<Esc>", "abXcd", (0, 2)),
        ("abcd", (0, 1), "v$AX<Esc>", "abcXd", (0, 3)),
        ("abcd\nefgh", (0, 1), "vj$AX<Esc>", "abcd\nefgXh", (1, 3)),
        ("abcd\nefgh", (0, 1), "vjllllAX<Esc>", "abcd\nefghX", (1, 4)),
        ("abcd\nefgh", (0, 1), "vllllAX<Esc>", "abcdX\nefgh", (0, 4)),
        ("abcd\nefgh", (1, 2), "vkAX<Esc>", "abcd\nXefgh", (1, 0)),
        ("abcd\nefgh", (1, 2), "vkIX<Esc>", "abXcd\nefgh", (0, 2)),
        ("abcd\nefgh", (1, 1), "vkllAX<Esc>", "abcd\nXefgh", (1, 0)),
        ("abcd\nefgh", (0, 3), "vhhAX<Esc>", "abXcd\nefgh", (0, 2)),
        ("abcd\nefgh", (0, 3), "vhhIX<Esc>", "Xabcd\nefgh", (0, 0)),
        ("abcd\nefgh", (0, 0), "VjAX<Esc>", "abcd\nXefgh", (1, 0)),
        ("abc\n\ndef", (1, 0), "vAX<Esc>", "abc\nX\ndef", (1, 0)),
        ("abcd\nefgh", (0, 2), "v3AX<Esc>", "abcXXXd\nefgh", (0, 5)),
        ("abcd\nefgh", (0, 2), "vl2IX<Esc>", "XXabcd\nefgh", (0, 1)),
    ]);
}

/// `*` / `#` search for the selected text (`:h v_star-default`).
#[test]
fn star_and_hash_search_for_the_selection_like_neovim() {
    check(&[
        ("foo bar foo", (0, 0), "vll*", "foo bar foo", (0, 8)),
        (
            "foo bar foo bar",
            (0, 4),
            "vll#",
            "foo bar foo bar",
            (0, 12),
        ),
        (
            "foo bar foo bar",
            (0, 6),
            "vhh#",
            "foo bar foo bar",
            (0, 12),
        ),
        ("a/b x a/b", (0, 0), "vll*", "a/b x a/b", (0, 6)),
        ("x.y xay x.y", (0, 0), "vll*", "x.y xay x.y", (0, 8)),
        ("ab\ncd ab\ncd", (0, 0), "vjl*", "ab\ncd ab\ncd", (1, 3)),
        ("foo foo foo", (0, 0), "vll2*", "foo foo foo", (0, 8)),
        ("foo bar foo", (0, 0), "vll*n", "foo bar foo", (0, 0)),
        ("abc\nx\nabc\nabc", (0, 0), "V*", "abc\nx\nabc\nabc", (2, 0)),
        ("abc\nx\nabc\nabc", (0, 2), "V#", "abc\nx\nabc\nabc", (3, 0)),
        ("abc\nx\nabc\nabc", (3, 0), "V#", "abc\nx\nabc\nabc", (2, 0)),
    ]);
}

/// `:` opens the command line on `'<,'>`; the marks outlive the selection.
#[test]
fn colon_runs_over_the_selected_lines_like_neovim() {
    check(&[
        (
            "a x\nb x\nc x",
            (0, 0),
            "Vj:s/x/y/<CR>",
            "a y\nb y\nc x",
            (1, 0),
        ),
        (
            "foo\nfoo\nfoo",
            (1, 0),
            "v:s/foo/bar/<CR>",
            "foo\nbar\nfoo",
            (1, 0),
        ),
        (
            "a x\nb x\nc x",
            (1, 0),
            "vj<Esc>gg:'<,'>s/x/z/<CR>",
            "a x\nb z\nc z",
            (2, 0),
        ),
        ("a x\nb x\nc x", (0, 0), "vj:<Esc>", "a x\nb x\nc x", (0, 0)),
    ]);
}

#[test]
fn ctrl_v_in_characterwise_linewise_and_blockwise_visual_mode_changes_nothing_and_d_then_deletes_the_selection_that_stood()
 {
    use super::registers::clear_registers;
    use super::search::reset_search_state;
    use super::search_tests::parse_keys;
    use super::tests::make_textarea;
    use super::{VimCap, VimCaps, VisualMode, move_cursor_to};
    use crate::input_surface::{InputSurface, InputSurfaceConfig, handle_key};
    use crate::textarea_cursor::CursorPos;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    assert!(
        VimCaps::ALL.has(VimCap::VisualBlock),
        "these caps give CTRL-Q to the engine as blockwise visual mode"
    );
    let config = InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: VimCaps::ALL,
    };
    for (select, mode, anchor, cursor, after_d) in [
        ("vl", VisualMode::Char, (0, 1), (0, 2), "ad\nefgh\nijkl"),
        ("Vj", VisualMode::Line, (0, 1), (1, 1), "ijkl"),
        ("<C-q>jl", VisualMode::Block, (0, 1), (1, 2), "ad\neh\nijkl"),
    ] {
        reset_search_state();
        clear_registers();
        let mut surface = InputSurface::default();
        *surface.textarea = make_textarea("abcd\nefgh\nijkl");
        move_cursor_to(&mut surface.textarea, 0, 1);
        for key in parse_keys(select) {
            handle_key(&mut surface, key, &config);
        }
        let selection = |surface: &InputSurface| {
            (
                surface.textarea.lines().join("\n"),
                surface.mode,
                surface.vim_state.visual,
                surface.vim_state.visual_anchor,
                surface.textarea.cursor_pos(),
            )
        };
        let before = selection(&surface);
        assert_eq!(
            (before.2, before.3, before.4),
            (Some(mode), Some(anchor), cursor),
            "{select:?} selects more than one character in {mode:?} mode"
        );

        handle_key(
            &mut surface,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &config,
        );
        assert_eq!(
            selection(&surface),
            before,
            "Ctrl-V after {select:?} leaves the text, the mode, the anchor and the cursor: it is not v"
        );

        handle_key(&mut surface, KeyEvent::from(KeyCode::Char('d')), &config);
        assert_eq!(
            surface.textarea.lines().join("\n"),
            after_d,
            "d after {select:?} and Ctrl-V deletes exactly the selection that stood"
        );
        assert_eq!(
            surface.vim_state.visual, None,
            "d after {select:?} and Ctrl-V ends visual mode"
        );
    }
}

#[test]
fn in_characterwise_and_blockwise_visual_mode_an_alt_chord_of_a_command_letter_changes_nothing_and_the_plain_letter_then_acts()
 {
    use super::registers::{clear_registers, read_register};
    use super::search::reset_search_state;
    use super::search_tests::parse_keys;
    use super::tests::make_textarea;
    use super::{VimCaps, VisualMode, move_cursor_to};
    use crate::input_surface::{InputSurface, InputSurfaceConfig, handle_key};
    use crate::textarea_cursor::CursorPos;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    const LETTERS: &str = "JuU~><rdxcsyDXCSRYpP\"IA:m'`q@vVoOiagftFT";
    let config = InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: VimCaps::ALL,
    };
    let what_a_command_could_change = |surface: &InputSurface| {
        let state = &surface.vim_state;
        format!(
            "text {:?} mode {:?} cursor {:?} visual {:?} anchor {:?} operator {:?} counts {:?} {:?} g {} r {} object {:?} target {:?} last target {:?} register {:?} register prefix {} command line {} message {:?} mark {:?} macro {:?} recording {:?} insert {} block insert {} unnamed {:?}",
            surface.textarea.lines().join("\n"),
            surface.mode,
            surface.textarea.cursor_pos(),
            state.visual,
            state.visual_anchor,
            state.pending_operator,
            state.pending_count,
            state.pending_op_count,
            state.pending_g,
            state.pending_replace,
            state.pending_textobj_prefix,
            state.pending_char_search_dir,
            state.last_char_search,
            state.pending_register,
            state.pending_register_prefix,
            state.cmdline.is_some(),
            state.message,
            state.pending_mark,
            state.pending_macro,
            state.macros.recording(),
            state.insert.is_some(),
            state.block_insert.is_some(),
            read_register('"').map(|register| register.text()),
        )
    };

    for (select, mode) in [("vjl", VisualMode::Char), ("<C-q>jl", VisualMode::Block)] {
        for letter in LETTERS.chars() {
            reset_search_state();
            clear_registers();
            let mut surface = InputSurface::default();
            *surface.textarea = make_textarea("abcd\nefgh\nijkl");
            move_cursor_to(&mut surface.textarea, 0, 1);
            for key in parse_keys("yl").into_iter().chain(parse_keys(select)) {
                handle_key(&mut surface, key, &config);
            }
            assert_eq!(
                (
                    surface.vim_state.visual,
                    surface.vim_state.visual_anchor,
                    surface.textarea.cursor_pos(),
                    read_register('"').map(|register| register.text()),
                ),
                (Some(mode), Some((0, 1)), (1, 2), Some("b".to_string())),
                "{select:?} after a yank selects from (0, 1) to (1, 2) in {mode:?} mode with b in the unnamed register"
            );
            let before = what_a_command_could_change(&surface);

            for modifiers in [KeyModifiers::ALT, KeyModifiers::ALT | KeyModifiers::SHIFT] {
                handle_key(
                    &mut surface,
                    KeyEvent::new(KeyCode::Char(letter), modifiers),
                    &config,
                );
                assert_eq!(
                    what_a_command_could_change(&surface),
                    before,
                    "{letter:?} with {modifiers:?} in {mode:?} mode is not the letter's command: the text, the selection, the mode, the registers and every pending state stand"
                );
            }

            handle_key(&mut surface, KeyEvent::from(KeyCode::Char(letter)), &config);
            assert_ne!(
                what_a_command_could_change(&surface),
                before,
                "plain {letter:?} in {mode:?} mode still acts"
            );
        }
    }
}
