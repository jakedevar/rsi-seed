//! Blockwise visual mode tables (#6585 S12). The tables’ expected text and cursor
//! come from headless nvim 0.12 --clean (`set sw=4 et`), driven with the
//! same keys from the same start through a real input surface (insert mode
//! included). neovim's `CTRL-Q` is its `CTRL-V` alias, so both sides type
//! the same keys.

use super::search_tests::run;

#[test]
fn block_handler_leaves_alt_and_control_to_its_caller_and_takes_plain_d() {
    use super::tests::{make_textarea, text_content};
    use super::{VimAction, VimState, handle_vim_normal, visual_block};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut area = make_textarea("abc\ndef");
    let mut state = VimState::default();
    for key in super::search_tests::parse_keys("<C-q>jl") {
        handle_vim_normal(&mut area, &mut state, key, None);
    }
    let block = visual_block::active_block(&area, &state).unwrap();
    let delete = |mods| KeyEvent::new(KeyCode::Char('d'), mods);
    for mods in [
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
        KeyModifiers::ALT | KeyModifiers::SHIFT,
    ] {
        assert_eq!(
            visual_block::handle_key(&mut area, &mut state, delete(mods), None),
            None
        );
        assert_eq!(visual_block::active_block(&area, &state), Some(block));
        assert_eq!(text_content(&area), "abc\ndef");
    }
    assert_eq!(
        visual_block::handle_key(&mut area, &mut state, delete(KeyModifiers::NONE), None),
        Some(VimAction::Consumed)
    );
    assert_eq!(text_content(&area), "c\nf");
    assert!(state.visual.is_none());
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
        let (after, at, message) = run(text, start, keys);
        assert_eq!(
            (after.as_str(), at),
            (expected, cursor),
            "{keys:?} on {text:?} (message {message:?})"
        );
    }
}

/// The block's rows and columns, short lines, `$`, the corners (`o` `O`),
/// switching modes, `gv` and the `'<` `'>` marks.
#[test]
fn selection_delete_and_corners_match_neovim() {
    check(&[
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jld",
            "ad\neh\nijkl",
            (0, 1),
        ),
        ("abcd\nef\nijkl", (0, 1), "<C-q>jjlld", "a\ne\ni", (0, 0)),
        ("abcd\nef\nijkl", (0, 3), "<C-q>jd", "ab\nef\nijkl", (0, 1)),
        ("abcd\nef\nijkl", (0, 3), "<C-q>jjd", "abc\nef\nijk", (0, 2)),
        ("abcd\nef\nijkl", (0, 1), "<C-q>jj$d", "a\ne\ni", (0, 0)),
        (
            "abcd\nef\nijkl",
            (0, 3),
            "<C-q>jj$d",
            "abc\nef\nijk",
            (0, 2),
        ),
        ("ab\nefgh\nijkl", (1, 3), "<C-q>kd", "ab\nef\nijkl", (0, 1)),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlx",
            "ad\neh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlX",
            "ad\neh\nijkl",
            (0, 1),
        ),
        ("abcd\nefgh\nijkl", (0, 1), "<C-q>jlD", "a\ne\nijkl", (0, 0)),
        (
            "abcd\nefgh\nijkl",
            (1, 3),
            "<C-q>khd",
            "ab\nef\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 0),
            "3<C-q>d",
            "d\nefgh\nijkl",
            (0, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl\"_d",
            "ad\neh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>j<Esc>",
            "abcd\nefgh\nijkl",
            (1, 1),
        ),
        (
            "abcd\nef\nijkl",
            (0, 3),
            "<C-q>j<Esc>",
            "abcd\nef\nijkl",
            (1, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl<Esc>",
            "abcd\nefgh\nijkl",
            (1, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>j<C-q>",
            "abcd\nefgh\nijkl",
            (1, 1),
        ),
        ("abcd\nefgh\nijkl", (0, 1), "<C-q>jvd", "agh\nijkl", (0, 1)),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "vj<C-q>d",
            "acd\negh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "Vj<C-q>d",
            "acd\negh\nijkl",
            (0, 1),
        ),
        ("abcd\nefgh\nijkl", (0, 1), "<C-q>jVd", "ijkl", (0, 1)),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jJ",
            "abcd efgh\nijkl",
            (0, 4),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlo<Esc>",
            "abcd\nefgh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlO<Esc>",
            "abcd\nefgh\nijkl",
            (1, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 3),
            "<C-q>jhO<Esc>",
            "abcd\nefgh\nijkl",
            (1, 3),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 3),
            "<C-q>jhOd",
            "ab\nef\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jloOd",
            "ad\neh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlogvd",
            "ad\neh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl<Esc>gvd",
            "ad\neh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>j$<Esc>gvd",
            "a\ne\nijkl",
            (0, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>j$<Esc>ggvgvd",
            "a\ne\nijkl",
            (0, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl<Esc>'<",
            "abcd\nefgh\nijkl",
            (0, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl<Esc>`>",
            "abcd\nefgh\nijkl",
            (1, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (1, 3),
            "<C-q>kh<Esc>`<",
            "abcd\nefgh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl:s/./X/<CR>",
            "Xbcd\nXfgh\nijkl",
            (1, 0),
        ),
    ]);
}

/// `c s C`, `I A` (with `$`, counts and short lines): the text typed on
/// the first line goes into every line of the block, unless it broke the
/// line; one undo step takes it all back.
#[test]
fn change_insert_and_append_match_neovim() {
    check(&[
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlcxy<Esc>",
            "axyd\nexyh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlsxy<Esc>",
            "axyd\nexyh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlCxy<Esc>",
            "axy\nexy\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlSxy<Esc>",
            "xy\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlRxy<Esc>",
            "xy\nijkl",
            (0, 1),
        ),
        (
            "abcd\nef\nijkl",
            (0, 2),
            "<C-q>jjlcxy<Esc>",
            "abxy\nefxy\nijxy",
            (0, 3),
        ),
        (
            "abcd\ne\nijkl",
            (0, 2),
            "<C-q>jjcxy<Esc>",
            "abxyd\ne\nijxyl",
            (0, 3),
        ),
        (
            "abcd\ne\nijkl",
            (0, 2),
            "<C-q>jj$Cxy<Esc>",
            "abxy\ne\nijxy",
            (0, 3),
        ),
        (
            "ab\nefgh\nijkl",
            (1, 3),
            "<C-q>kcX<Esc>",
            "abX\nefX\nijkl",
            (0, 2),
        ),
        (
            "abcd\nef\nijkl",
            (0, 2),
            "<C-q>jjIxy<Esc>",
            "abxycd\nefxy\nijxykl",
            (0, 2),
        ),
        (
            "abcd\nef\nijkl",
            (0, 3),
            "<C-q>jjIxy<Esc>",
            "abcxyd\nef\nijkxyl",
            (0, 3),
        ),
        (
            "abcd\ne\nijkl",
            (0, 2),
            "<C-q>jjIxy<Esc>",
            "abxycd\ne\nijxykl",
            (0, 2),
        ),
        (
            "abcd\nef\nijkl",
            (0, 2),
            "<C-q>jjAxy<Esc>",
            "abcxyd\nef xy\nijkxyl",
            (0, 2),
        ),
        (
            "abcd\nef\nijkl",
            (0, 2),
            "<C-q>jj$Axy<Esc>",
            "abcdxy\nefxy\nijklxy",
            (0, 2),
        ),
        (
            "ab\nefgh\nijkl",
            (1, 3),
            "<C-q>kAX<Esc>",
            "ab  X\nefghX\nijkl",
            (0, 2),
        ),
        (
            "ab\nefgh\nijkl",
            (1, 3),
            "<C-q>kIX<Esc>",
            "abX\nefXgh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (1, 3),
            "<C-q>khIX<Esc>",
            "abXcd\nefXgh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (1, 3),
            "<C-q>khAX<Esc>",
            "abcdX\nefghX\nijkl",
            (0, 2),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jl2IX<Esc>",
            "aXXbcdef\neXXfghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jl2AX<Esc>",
            "abcXXdef\nefgXXhij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<CR>Y<Esc>",
            "aX\nYbcdef\nefghij\nijklmn",
            (1, 0),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<BS>Y<Esc>",
            "aYbcdef\neYfghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIab<Left>c<Esc>",
            "aacbbcdef\neacbfghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlcX<Esc>u",
            "abcdef\nefghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<Esc>u",
            "abcdef\nefghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<Esc>u<C-r>",
            "aXbcdef\neXfghij\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<Esc>gvd",
            "acdef\neghij\nijklmn",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jldu",
            "abcd\nefgh\nijkl",
            (0, 1),
        ),
    ]);
}

/// `r ~ u U g? > < CTRL-A CTRL-X`, blockwise registers and puts (`p P gp
/// gP`, counts, past the end), visual `p` over a block and of a block, and
/// `.` on a block of the same size.
#[test]
fn edits_puts_and_repeat_match_neovim() {
    check(&[
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlrx",
            "axxd\nexxh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nef\nijkl",
            (0, 1),
            "<C-q>jjlrx",
            "axxd\nex\nixxl",
            (0, 1),
        ),
        (
            "abcd\nef\nijkl",
            (0, 1),
            "<C-q>jj$rx",
            "axxx\nex\nixxx",
            (0, 1),
        ),
        (
            "ab\nefgh\nijkl",
            (1, 3),
            "<C-q>krx",
            "ab\nefxx\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl~",
            "aBCd\neFGh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlU",
            "aBCd\neFGh\nijkl",
            (0, 1),
        ),
        (
            "ABCD\nEFGH\nIJKL",
            (0, 1),
            "<C-q>jlu",
            "AbcD\nEfgH\nIJKL",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlg?",
            "aopd\nesth\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl>",
            "a    bcd\ne    fgh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl2>",
            "a        bcd\ne        fgh\nijkl",
            (0, 1),
        ),
        (
            "a       bcd\ne       fgh\nijkl",
            (0, 1),
            "<C-q>jl<",
            "a   bcd\ne   fgh\nijkl",
            (0, 1),
        ),
        (
            "a       b\ne       f",
            (0, 2),
            "<C-q>j<",
            "a   b\ne   f",
            (0, 2),
        ),
        ("a  b\ne f", (0, 1), "<C-q>j3<", "ab\nef", (0, 1)),
        (
            "a1 b2\na3 b4\na5 b6",
            (0, 1),
            "<C-q>jj<C-a>",
            "a2 b2\na4 b4\na6 b6",
            (0, 1),
        ),
        (
            "a1 b2\na3 b4\na5 b6",
            (0, 1),
            "<C-q>jjg<C-a>",
            "a2 b2\na5 b4\na8 b6",
            (0, 1),
        ),
        (
            "1 2\n3 4\n5 6",
            (0, 2),
            "<C-q>jj<C-x>",
            "1 1\n3 3\n5 5",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyjjp",
            "abcd\nefgh\nijbckl\n  fg",
            (2, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyP",
            "abcbcd\nefgfgh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jly$p",
            "abcdbc\nefghfg\nijkl",
            (0, 4),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyG$p",
            "abcd\nefgh\nijklbc\n    fg",
            (2, 4),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jly2p",
            "abbcbccd\neffgfggh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlygp",
            "abbccd\neffggh\nijkl",
            (1, 4),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlygP",
            "abcbcd\nefgfgh\nijkl",
            (1, 3),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jly2jP",
            "abcd\nefgh\nibcjkl\n fg",
            (2, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyjj2gp",
            "abcd\nefgh\nijbcbckl\n  fgfg",
            (3, 5),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jldp",
            "adbc\nehfg\nijkl",
            (0, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jl\"ay\"ap",
            "abbccd\neffggh\nijkl",
            (0, 2),
        ),
        (
            "abcd\nef\nijkl",
            (0, 1),
            "<C-q>jjllyGo<Esc>p",
            "abcd\nef\nijkl\nbcd\nf\njkl",
            (3, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jly<C-q>jp",
            "abccd\nefggh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 0),
            "ylj<C-q>jlp",
            "abcd\nagh\nakl",
            (1, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 0),
            "yl<C-q>jlp",
            "acd\nagh\nijkl",
            (0, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 0),
            "yy<C-q>jlp",
            "cd\ngh\nabcd\nijkl",
            (2, 0),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 0),
            "yiw<C-q>jlp",
            "abcdcd\nabcdgh\nijkl",
            (0, 3),
        ),
        (
            "abcd\nefgh\nijkl\nmnop",
            (0, 1),
            "<C-q>jlyjj<C-q>lp",
            "abcd\nefgh\nibcl\nmfgnop",
            (2, 1),
        ),
        (
            "abcd\nefgh\nijkl\nmnop",
            (0, 1),
            "<C-q>jlyjj<C-q>lP",
            "abcd\nefgh\nibcl\nmfgnop",
            (2, 1),
        ),
        (
            "abcd\nefgh\nijkl\nmnop",
            (0, 1),
            "<C-q>jlyjjl<C-q>p",
            "abcd\nefgh\nijbcl\nmnfgop",
            (2, 2),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyjjvp",
            "abcd\nefgh\nibckl\n fg",
            (2, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlyjjVp",
            "abcd\nefgh\nbc\nfg",
            (2, 0),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jld.",
            "af\nej\nijklmn",
            (0, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlcX<Esc>j.",
            "aXdef\neXij\niXlmn",
            (1, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlIX<Esc>j.",
            "aXbcdef\neXXfghij\niXjklmn",
            (1, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlAX<Esc>j.",
            "abcXdef\nefgXXhij\nijkXlmn",
            (1, 1),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jlrXjl.",
            "aXXdef\neXXXij\nijXXmn",
            (1, 2),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jl~jl.",
            "aBCdef\neFgHij\nijKLmn",
            (1, 2),
        ),
        (
            "abcdef\nefghij\nijklmn",
            (0, 1),
            "<C-q>jl>.",
            "a        bcdef\ne        fghij\nijklmn",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jlIX<Esc>.",
            "aXXbcd\neXXfgh\nijkl",
            (0, 1),
        ),
        (
            "abcd\nefgh\nijkl",
            (0, 1),
            "<C-q>jld.",
            "a\ne\nijkl",
            (0, 0),
        ),
        ("abcd\nefgh\nijkl", (0, 1), "<C-q>jl$d.", "\n\nijkl", (0, 0)),
    ]);
}
