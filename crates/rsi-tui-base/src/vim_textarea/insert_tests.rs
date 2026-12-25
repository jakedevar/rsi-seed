//! Insert and Replace mode tables (#6585 S10). Every expected text and
//! cursor comes from headless nvim 0.12 --clean with `set sw=4 et` (the
//! surfaces' default indent style), driven with the same keys from the same
//! start through a real input surface. Cases that depend on neovim's global
//! redo or `".` state were run in a fresh nvim each. A start past a line
//! end is given as the last character, where neovim's normal mode puts it.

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

/// `<BS>` / `CTRL-H`, `CTRL-W`, `CTRL-U` and `<Del>`: lines join at column
/// 0, `CTRL-W` / `CTRL-U` stop once at the insert start, `CTRL-U` keeps the
/// indent, `<BS>` in the indent goes back one 'shiftwidth' stop.
#[test]
fn backspace_word_and_line_deletes_match_neovim() {
    check(&[
        ("foo bar", (0, 7), "A baz<C-w><C-w><Esc>", "foo bar", (0, 6)),
        (
            "foo bar",
            (0, 7),
            "A baz<C-w><C-w><C-w><Esc>",
            "foo ",
            (0, 3),
        ),
        ("foo bar", (0, 4), "i<C-w><Esc>", "bar", (0, 0)),
        ("foo bar", (0, 4), "ix<C-w><C-w><Esc>", "bar", (0, 0)),
        ("foo.bar", (0, 7), "a<C-w><Esc>", "foo.", (0, 3)),
        ("foo.bar", (0, 7), "a<C-w><C-w><Esc>", "foo", (0, 2)),
        ("foo  ", (0, 5), "a<C-w><Esc>", "", (0, 0)),
        ("ab\ncd", (1, 0), "i<C-w><Esc>", "abcd", (0, 1)),
        ("ab\ncd", (1, 0), "i<BS><Esc>", "abcd", (0, 1)),
        ("ab\ncd", (1, 0), "i<C-h><Esc>", "abcd", (0, 1)),
        ("ab\ncd", (1, 0), "ixy<C-w><C-w><Esc>", "abcd", (0, 1)),
        ("ab\ncd", (1, 1), "ixy<C-u><Esc>", "ab\ncd", (1, 0)),
        ("ab\ncd", (1, 1), "ixy<C-u><C-u><Esc>", "ab\nd", (1, 0)),
        ("ab\ncd", (1, 1), "ixy<C-u><C-u><C-u><Esc>", "abd", (0, 1)),
        (
            "    foo bar",
            (0, 11),
            "a baz<C-u><Esc>",
            "    foo bar",
            (0, 10),
        ),
        (
            "    foo bar",
            (0, 11),
            "a baz<C-u><C-u><Esc>",
            "    ",
            (0, 3),
        ),
        (
            "    foo bar",
            (0, 11),
            "a baz<C-u><C-u><C-u><Esc>",
            "",
            (0, 0),
        ),
        ("    foo", (0, 4), "i<BS><Esc>", "foo", (0, 0)),
        ("    foo", (0, 4), "i<C-u><Esc>", "foo", (0, 0)),
        ("      foo", (0, 6), "i<BS><Esc>", "    foo", (0, 3)),
        ("      foo", (0, 5), "i<BS><Esc>", "     foo", (0, 3)),
        ("  foo", (0, 2), "i<BS><Esc>", "foo", (0, 0)),
        ("\tfoo", (0, 1), "i<BS><Esc>", "    foo", (0, 3)),
        ("a  foo", (0, 3), "i<BS><Esc>", "a foo", (0, 1)),
        ("abc", (0, 3), "axy<BS><BS><BS><Esc>", "ab", (0, 1)),
        ("abc\ndef", (0, 1), "i<Del><Esc>", "ac\ndef", (0, 0)),
        ("abc\ndef", (0, 2), "a<Del><Esc>", "abcdef", (0, 2)),
        ("abc\ndef", (0, 2), "a<Del><Del><Esc>", "abcef", (0, 2)),
        ("abc", (0, 0), "i<BS><Esc>", "abc", (0, 0)),
        ("héllo wörld", (0, 11), "a<C-w><Esc>", "héllo ", (0, 5)),
        (
            "foo bar",
            (0, 7),
            "A<CR>x<C-w><C-w><Esc>",
            "foo bar",
            (0, 6),
        ),
        ("foo bar", (0, 7), "A<CR>x<BS><BS><Esc>", "foo bar", (0, 6)),
        // A cursor key moves the insert start but not where CTRL-W stops.
        ("foo bar", (0, 3), "ixy<Left><C-w><Esc>", "fooy bar", (0, 2)),
        (
            "foo bar",
            (0, 3),
            "ixy<Left><BS><BS><Esc>",
            "foy bar",
            (0, 1),
        ),
    ]);
}

/// `CTRL-T` / `CTRL-D` shift by one rounded 'shiftwidth' and keep the
/// cursor on its character; `0 CTRL-D` and `^ CTRL-D` delete the indent.
#[test]
fn ctrl_t_and_ctrl_d_indent_match_neovim() {
    check(&[
        ("foo", (0, 1), "i<C-t><Esc>", "    foo", (0, 4)),
        ("foo", (0, 1), "i<C-t><C-t><Esc>", "        foo", (0, 8)),
        ("        foo", (0, 9), "i<C-d><Esc>", "    foo", (0, 4)),
        ("      foo", (0, 7), "i<C-d><Esc>", "    foo", (0, 4)),
        ("  foo", (0, 1), "i<C-d><Esc>", "foo", (0, 0)),
        ("foo", (0, 0), "i<C-d><Esc>", "foo", (0, 0)),
        ("        foo", (0, 11), "a0<C-d><Esc>", "foo", (0, 2)),
        ("        foo", (0, 11), "a^<C-d><Esc>", "foo", (0, 2)),
        ("        foo", (0, 8), "i0<C-d>x<Esc>", "xfoo", (0, 0)),
        ("foo", (0, 3), "a <C-t>x<Esc>", "    foo x", (0, 8)),
        ("\tfoo", (0, 2), "i<C-t><Esc>", "            foo", (0, 12)),
        ("abcdef", (0, 1), "Rx<C-t><Esc>", "    axcdef", (0, 5)),
    ]);
}

/// `CTRL-R {reg}` inserts as typed; `CTRL-R CTRL-O` / `CTRL-P` put a
/// linewise register above the line; `".` and `"/` are readable.
#[test]
fn ctrl_r_inserts_registers_like_neovim() {
    check(&[
        (
            "abc\ndef",
            (0, 0),
            "yiwjA <C-r>\"<Esc>",
            "abc\ndef abc",
            (1, 6),
        ),
        (
            "abc\ndef",
            (0, 0),
            "yyjA <C-r>\"<Esc>",
            "abc\ndef abc\n",
            (2, 0),
        ),
        (
            "abc\ndef",
            (0, 0),
            "yyjA <C-r><C-r>\"<Esc>",
            "abc\ndef abc\n",
            (2, 0),
        ),
        (
            "abc\ndef",
            (0, 0),
            "yyjA <C-r><C-o>\"<Esc>",
            "abc\nabc\ndef ",
            (2, 0),
        ),
        (
            "abc\ndef",
            (0, 0),
            "yyjA <C-r><C-p>\"<Esc>",
            "abc\nabc\ndef ",
            (2, 0),
        ),
        (
            "abc\ndef",
            (0, 0),
            "yiwjA <C-r><C-o>\"<Esc>",
            "abc\ndef abc",
            (1, 6),
        ),
        (
            "abc\ndef",
            (0, 0),
            "\"ayiwjA <C-r>a<C-r>a<Esc>",
            "abc\ndef abcabc",
            (1, 9),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<Esc>jA <C-r>.<Esc>",
            "xyabc\ndef xy",
            (1, 5),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<BS>z<Esc>jA <C-r>.<Esc>",
            "xzabc\ndef xz",
            (1, 5),
        ),
        ("abc\nxyz", (0, 0), "i<C-r>.<Esc>", "abc\nxyz", (0, 0)),
        ("abc\ndef", (0, 0), "A <C-r>z<Esc>", "abc \ndef", (0, 3)),
        (
            "abc\ndef",
            (0, 0),
            "/bc<CR>jA <C-r>/<Esc>",
            "abc\ndef bc",
            (1, 5),
        ),
        ("abc\ndef", (0, 0), "A <C-r>-<Esc>", "abc \ndef", (0, 3)),
        (
            "foo bar\nabc def",
            (0, 3),
            "ix<C-r>\"<Esc>",
            "foox bar\nabc def",
            (0, 3),
        ),
        // `.` repeats the text CTRL-R put in, not the register's new text.
        (
            "foo bar\nabc def",
            (0, 0),
            "yiwA <C-r>\"<Esc>j.",
            "foo bar foo\nabc def foo",
            (1, 10),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "yiwA <C-r>\"<Esc>jyiwk$.",
            "foo bar foo foo\nabc def",
            (0, 14),
        ),
        ("abc\nxyz", (0, 0), "yiwjR<C-r>\"<Esc>", "abc\nabc", (1, 2)),
        (
            "abc\nxyz",
            (0, 0),
            "yiwj$R<C-r>\"<Esc>",
            "abc\nxyabc",
            (1, 4),
        ),
    ]);
}

/// `CTRL-A` types the last inserted keys again (`<BS>` included);
/// `CTRL-@` does so and leaves insert mode. `.` repeats what `CTRL-A` put in.
#[test]
fn ctrl_a_and_ctrl_at_repeat_the_last_insert_like_neovim() {
    check(&[
        (
            "abc\ndef",
            (0, 0),
            "ixy<Esc>jA <C-a><Esc>",
            "xyabc\ndef xy",
            (1, 5),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<Esc>jA <C-a><C-a><Esc>",
            "xyabc\ndef xyxy",
            (1, 7),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<Esc>jA <C-@>q<Esc>",
            "xyabc\ndef xy",
            (1, 5),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<Esc>jA <C-Space>q<Esc>",
            "xyabc\ndef xy",
            (1, 5),
        ),
        (
            "abc\ndef",
            (0, 0),
            "ixy<BS>z<Esc>jA <C-a><Esc>",
            "xzabc\ndef xz",
            (1, 5),
        ),
        ("abc\nxyz", (0, 0), "a<C-a><Esc>", "abc\nxyz", (0, 0)),
        (
            "abc\nxyz",
            (0, 2),
            "ax<BS><BS><Esc>j$a<C-a><Esc>",
            "ab\nxy",
            (1, 1),
        ),
        (
            "abc\nxyz",
            (0, 2),
            "ax<BS><BS><Esc>j$a<C-r>.<Esc>",
            "ab\nxy",
            (1, 1),
        ),
        (
            "abc\nxyz",
            (0, 2),
            "ax<BS><BS>q<Esc>j$a<C-r>.<Esc>",
            "abq\nxyq",
            (1, 2),
        ),
        (
            "abc\nxyz",
            (0, 2),
            "ax<BS><BS>q<Esc>j$a<C-a><Esc>",
            "abq\nxyq",
            (1, 2),
        ),
        (
            "abc\nxyz",
            (0, 2),
            "ax<C-w>q<Esc>j$a<C-r>.<Esc>",
            "abcq\nxyzq",
            (1, 3),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ix<CR>y<Esc>j$a<C-r>.<Esc>",
            "x\nyabc\nxyzx\ny",
            (3, 0),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Left>z<Esc>j$a<C-r>.<Esc>",
            "xzyabc\nxyzz",
            (1, 3),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Esc>j$a<C-a><C-r>.<Esc>",
            "xyabc\nxyzxyxy",
            (1, 6),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Esc>j$a1<C-a>2<Esc>j.",
            "xyabc\nxyz1xy21xy2",
            (1, 10),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Esc>j$a1<C-a>2<Esc>0.",
            "xyabc\nx1xy2yz1xy2",
            (1, 4),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Esc>j$a1<C-a>2<Esc>$a<C-a><Esc>",
            "xyabc\nxyz1xy21xy2",
            (1, 10),
        ),
        (
            "abc\nxyz",
            (0, 0),
            "ixy<Esc>jRab<C-a><Esc>",
            "xyabc\nxabxy",
            (1, 4),
        ),
        (
            "abc\nxyz",
            (0, 1),
            "ix<Esc>j0R<C-a><C-a><Esc>",
            "axbc\nxxz",
            (1, 1),
        ),
    ]);
}

/// `CTRL-E` / `CTRL-Y` copy the character at the cursor's screen column
/// below / above; a count repeats the copied character.
#[test]
fn ctrl_e_and_ctrl_y_copy_like_neovim() {
    check(&[
        (
            "abcdef\nxy\nlonger line",
            (1, 2),
            "A<C-y><C-y><C-y><Esc>",
            "abcdef\nxycde\nlonger line",
            (1, 4),
        ),
        (
            "abcdef\nxy\nlonger line",
            (1, 2),
            "A<C-e><C-e><C-e><Esc>",
            "abcdef\nxynge\nlonger line",
            (1, 4),
        ),
        (
            "abcdef\nxy\nlonger line",
            (1, 0),
            "i<C-e><C-y><Esc>",
            "abcdef\nlbxy\nlonger line",
            (1, 1),
        ),
        ("xy\nab", (1, 2), "A<C-y><Esc>", "xy\nab", (1, 1)),
        ("xy\nab", (0, 1), "a<C-e><Esc>", "xy\nab", (0, 1)),
        ("xy\nab", (0, 1), "a<C-e>.<Esc>", "xy.\nab", (0, 2)),
        ("xy\nab", (0, 0), "3a<C-e><Esc>", "xbbby\nab", (0, 3)),
        (
            "a\tb\n0123456789abc",
            (1, 13),
            "A<C-y><Esc>",
            "a\tb\n0123456789abc",
            (1, 12),
        ),
        (
            "a\tb\n0123456789abc",
            (1, 1),
            "a<C-y><C-y><Esc>",
            "a\tb\n01\tb23456789abc",
            (1, 3),
        ),
        ("abc\ndef", (0, 1), "R<C-y><Esc>", "abc\ndef", (0, 0)),
        ("abc\nxyz", (1, 1), "R<C-y><C-y><Esc>", "abc\nxbc", (1, 2)),
    ]);
}

/// `CTRL-O` runs one normal-mode command: off a line end the cursor steps
/// back and returns there, `$` wants the end, the insert before it is a
/// change of its own (count dropped) and `.` meanwhile repeats the change
/// before the insert.
#[test]
fn ctrl_o_runs_one_command_like_neovim() {
    check(&[
        ("foo bar", (0, 3), "ix<C-o>dwy<Esc>", "fooxybar", (0, 4)),
        ("foo bar", (0, 7), "A!<C-o>0x<Esc>", "xfoo bar!", (0, 0)),
        (
            "foo bar",
            (0, 7),
            "A!<C-o>:<Esc>x<Esc>",
            "foo bar!x",
            (0, 8),
        ),
        ("foo bar", (0, 7), "A!<C-o>lx<Esc>", "foo bar!x", (0, 8)),
        ("foo bar", (0, 7), "A!<C-o>hx<Esc>", "foo baxr!", (0, 6)),
        ("foo bar", (0, 0), "ix<C-o>$y<Esc>", "xfoo bary", (0, 8)),
        ("foo bar", (0, 0), "ix<C-o>ly<Esc>", "xfyoo bar", (0, 2)),
        ("foo bar", (0, 3), "ixy<C-o>dw<Esc>.", "foox", (0, 3)),
        (
            "foo bar",
            (0, 3),
            "ixy<C-o>lz<Esc>j.",
            "fooxy zzbar",
            (0, 6),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<C-o>lz<Esc>j0.",
            "fooxy zbar\nzabc def",
            (1, 0),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "3ixy<C-o>lz<Esc>",
            "fooxy zbar\nabc def",
            (0, 6),
        ),
        ("foo bar", (0, 3), "ixy<C-o>u<Esc>", "foo bar", (0, 2)),
        ("foo bar", (0, 3), "ixy<C-o>uz<Esc>", "fooz bar", (0, 3)),
        ("foo bar", (0, 2), "i<C-o>~x<Esc>", "foOx bar", (0, 3)),
        ("foo bar", (0, 6), "i<C-o>~x<Esc>", "foo baRx", (0, 7)),
        ("foo bar", (0, 7), "A<C-o>~x<Esc>", "foo baRx", (0, 7)),
        ("foo bar", (0, 7), "A<C-o>x<Esc>", "foo ba", (0, 5)),
        ("foo bar", (0, 4), "i<C-o>D<Esc>", "foo ", (0, 3)),
        ("foo bar", (0, 4), "i<C-o>Dx<Esc>", "foo x", (0, 4)),
        ("foo bar", (0, 4), "i<C-o>2lx<Esc>", "foo baxr", (0, 6)),
        ("foo\nbar", (0, 3), "A<C-o>jx<Esc>", "foo\nbarx", (1, 3)),
        (
            "foo\nbarbaz",
            (0, 3),
            "A<C-o>jx<Esc>",
            "foo\nbarxbaz",
            (1, 3),
        ),
        (
            "foo\nbarbaz",
            (0, 0),
            "ix<C-o>jy<Esc>",
            "xfoo\nbyarbaz",
            (1, 1),
        ),
        (
            "foo bar",
            (0, 4),
            "i<C-o>\"ayiw<C-r>a<Esc>",
            "foo barbar",
            (0, 6),
        ),
        ("foo bar", (0, 4), "i<C-o>p<Esc>", "foo bar", (0, 3)),
        ("abc", (0, 1), "ix<C-o>.<Esc>", "axbc", (0, 1)),
        (
            "abc def",
            (0, 0),
            "ixy<Esc>wa<C-o>.<Esc>",
            "xyabc dxyef",
            (0, 7),
        ),
        ("abc def", (0, 0), "dwix<C-o>.<Esc>", "x", (0, 0)),
        ("abc def", (0, 0), "dwix<Left><C-o>.<Esc>", "xxdef", (0, 0)),
        ("ab\ncd", (1, 1), "3ix<C-o>.<Esc>", "ab\ncxd", (1, 1)),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<C-o>l<Esc>j0.",
            "fooxy bar\nxyabc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<C-o>lz<Esc>j0a<C-a><Esc>",
            "fooxy zbar\nazbc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Esc>j0a<C-o>l<Esc>k0.",
            "fooxy bar\nabc def",
            (0, 0),
        ),
        ("abcdef", (0, 1), "Rxy<C-o>0z<Esc>", "zxydef", (0, 0)),
    ]);
}

/// Counts on inserts, `.` after inserts, and cursor keys ending the change
/// (and the undo step) where they move.
#[test]
fn counts_dot_and_cursor_keys_match_neovim() {
    check(&[
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Esc>j0.",
            "fooxy bar\nxyabc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "3ix<Esc>j0.",
            "xxxfoo bar\nxxxabc def",
            (1, 2),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "3ix<Esc>j02.",
            "xxxfoo bar\nxxabc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left>z<Esc>j0.",
            "fooxzy bar\nzabc def",
            (1, 0),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left>z<Esc>u",
            "fooxy bar\nabc def",
            (0, 4),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left>z<Esc>uu",
            "foo bar\nabc def",
            (0, 3),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "3ixy<Left>z<Esc>",
            "fooxzy bar\nabc def",
            (0, 4),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "3ixy<End>z<Esc>",
            "fooxy barz\nabc def",
            (0, 9),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Home>z<Esc>j0.",
            "zfooxy bar\nzabc def",
            (1, 0),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<BS>z<Esc>j0.",
            "fooxz bar\nxzabc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 7),
            "A x<C-w>yz<Esc>j0.",
            "foo bar yz\nabc def yz",
            (1, 9),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "o<C-t>x<Esc>j.",
            "foo bar\n    x\nabc def\n    x",
            (3, 4),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "2Ox<Esc>",
            "x\nx\nfoo bar\nabc def",
            (1, 0),
        ),
        (
            "foo bar\nabc def",
            (0, 0),
            "3Ax<Esc>",
            "foo barxxx\nabc def",
            (0, 9),
        ),
        (
            "foo bar\nabc def",
            (0, 4),
            "3Ix<Esc>",
            "xxxfoo bar\nabc def",
            (0, 2),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left><Esc>j0.",
            "fooxy bar\nxyabc def",
            (1, 1),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "3ixy<Left><Esc>",
            "fooxy bar\nabc def",
            (0, 3),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left><Esc>j0a<C-r>.<Esc>",
            "fooxy bar\naxybc def",
            (1, 2),
        ),
        (
            "foo bar\nabc def",
            (0, 3),
            "ixy<Left>z<Esc>j0a<C-a><Esc>",
            "fooxzy bar\nazbc def",
            (1, 1),
        ),
    ]);
}

/// Replace mode: overtype, `<BS>` puts the old text back, `<CR>` breaks the
/// line without overtyping, counts and `.` overtype again; `r` with a count.
#[test]
fn replace_mode_matches_neovim() {
    check(&[
        ("abcdef", (0, 1), "Rxy<Esc>", "axydef", (0, 2)),
        ("abcdef", (0, 4), "Rxyz<Esc>", "abcdxyz", (0, 6)),
        ("abcdef", (0, 1), "Rxy<BS><Esc>", "axcdef", (0, 1)),
        ("abcdef", (0, 1), "Rxy<BS><BS><Esc>", "abcdef", (0, 0)),
        ("abcdef", (0, 1), "Rxy<BS><BS><BS><Esc>", "abcdef", (0, 0)),
        ("abcdef", (0, 1), "Rxy<BS><BS><BS>q<Esc>", "qbcdef", (0, 0)),
        ("abcdef", (0, 4), "Rxyz<BS><BS><Esc>", "abcdxf", (0, 4)),
        (
            "abcdef",
            (0, 4),
            "Rxyzw<BS><BS><BS><BS><Esc>",
            "abcdef",
            (0, 3),
        ),
        ("abcdef", (0, 1), "Rx<CR>y<Esc>", "ax\nydef", (1, 0)),
        ("abcdef", (0, 1), "Rx<CR>y<BS><BS><Esc>", "axcdef", (0, 1)),
        (
            "abcdef",
            (0, 1),
            "Rx<CR>y<BS><BS><BS><Esc>",
            "abcdef",
            (0, 0),
        ),
        ("abc\ndef", (1, 0), "R<BS><Esc>", "abc\ndef", (0, 2)),
        ("abc\ndef", (1, 1), "R<BS>x<Esc>", "abc\nxef", (1, 0)),
        ("abcdef", (0, 1), "3Rxy<Esc>", "axyxyxy", (0, 6)),
        ("abcdef", (0, 1), "3Rxyz<Esc>", "axyzxyzxyz", (0, 9)),
        (
            "abcdef\nabcdef",
            (0, 1),
            "Rxy<Esc>j0.",
            "axydef\nxycdef",
            (1, 1),
        ),
        (
            "abcdef\nabcdef",
            (0, 1),
            "Rxy<Esc>j03.",
            "axydef\nxyxyxy",
            (1, 5),
        ),
        ("abcdef", (0, 1), "2Rxy<BS>z<Esc>", "axzxzf", (0, 4)),
        (
            "foo bar baz",
            (0, 4),
            "Rxy<C-w><Esc>",
            "foo bar baz",
            (0, 3),
        ),
        (
            "foo bar baz",
            (0, 4),
            "Rxy<C-w><C-w><Esc>",
            "foo bar baz",
            (0, 0),
        ),
        (
            "foo bar baz",
            (0, 4),
            "Rxyz<C-u><Esc>",
            "foo bar baz",
            (0, 3),
        ),
        (
            "foo bar baz",
            (0, 4),
            "Rxyz<C-u><C-u><Esc>",
            "foo bar baz",
            (0, 0),
        ),
        ("abcdef", (0, 1), "Rxy<Left>z<Esc>", "axzdef", (0, 2)),
        (
            "abcdef",
            (0, 1),
            "Rxy<Left>z<BS><BS><Esc>",
            "axydef",
            (0, 0),
        ),
        ("abcdef", (0, 1), "Rx<Del><Esc>", "axdef", (0, 1)),
        ("abcdef", (0, 1), "Rxy<Esc>u", "abcdef", (0, 1)),
        ("abc", (0, 1), "Ré<Esc>", "aéc", (0, 1)),
        ("abcdef", (0, 1), "3rx", "axxxef", (0, 3)),
        ("abcdef", (0, 4), "3rx", "abcdef", (0, 4)),
        ("abcdef", (0, 1), "2r<CR>", "a\ndef", (1, 0)),
        ("abcdef", (0, 1), "3rx.", "axxxxx", (0, 5)),
        ("abcdef", (0, 0), "3rxl2.", "xxxxxf", (0, 4)),
    ]);
}

/// `CTRL-V` / `CTRL-Q` insert the next key literally, or a character by
/// decimal, octal, hex or Unicode number; the key that ends a number is
/// typed as usual.
#[test]
fn literal_insert_matches_neovim() {
    check(&[
        ("abc", (0, 0), "i<C-q>065<Esc>", "Aabc", (0, 0)),
        ("abc", (0, 0), "i<C-q>6<Esc>", "\u{6}abc", (0, 0)),
        ("abc", (0, 0), "i<C-q>x4g<Esc>", "\u{4}gabc", (0, 1)),
        ("abc", (0, 0), "i<C-q><C-q>x<Esc>", "\u{11}xabc", (0, 1)),
        ("abc", (0, 0), "i<C-q><C-a>x<Esc>", "\u{1}xabc", (0, 1)),
        ("abc", (0, 0), "i<C-q>u<Esc><Esc>", "\u{1b}abc", (0, 0)),
        ("abc", (0, 0), "i<C-q>0659<Esc>", "A9abc", (0, 1)),
        ("abc", (0, 0), "i<C-q>u00e9z<Esc>", "ézabc", (0, 1)),
        ("abc", (0, 0), "i<C-q>U0001F600<Esc>", "😀abc", (0, 0)),
        ("abc", (0, 0), "i<C-q>X41<Esc>", "Aabc", (0, 0)),
        ("abc", (0, 0), "i<C-q>O101<Esc>", "Aabc", (0, 0)),
        ("abc", (0, 0), "i<C-q>o477<Esc>", "ÿabc", (0, 0)),
        ("abc", (0, 0), "i<C-q>999<Esc>", "ÿabc", (0, 0)),
        ("abc", (0, 0), "i<C-q><Tab><Esc>", "\tabc", (0, 0)),
        ("abc", (0, 0), "i<C-q>a<Esc>", "aabc", (0, 0)),
        (
            "abc\nxyz",
            (0, 0),
            "i<C-q>065<Esc>j0.",
            "Aabc\nAxyz",
            (1, 0),
        ),
        (
            "foo bar",
            (0, 4),
            "i<C-q><C-v><Esc>",
            "foo \u{16}bar",
            (0, 4),
        ),
    ]);
}

/// `gi` inserts where insert mode was last left (with a count), `gI` in
/// column 0.
#[test]
fn gi_and_g_capital_i_match_neovim() {
    check(&[
        (
            "foo bar\nabc def",
            (0, 4),
            "ixy<Esc>j0gi!<Esc>",
            "foo xy!bar\nabc def",
            (0, 6),
        ),
        (
            "foo bar\nabc def",
            (0, 4),
            "A!<Esc>0gi?<Esc>",
            "foo bar!?\nabc def",
            (0, 8),
        ),
        ("  foo bar", (0, 4), "gIx<Esc>", "x  foo bar", (0, 0)),
        (
            "foo bar\nabc def",
            (0, 4),
            "ixy<Esc>gg2gi!<Esc>",
            "foo xy!!bar\nabc def",
            (0, 7),
        ),
        ("foo bar", (0, 4), "3gIx<Esc>", "xxxfoo bar", (0, 2)),
        ("abcdef", (0, 1), "Rxy<Esc>gi!<Esc>", "axy!def", (0, 3)),
    ]);
}

/// `<Insert>` switches between insert and Replace mode.
#[test]
fn insert_key_toggles_replace_mode() {
    check(&[
        ("abcdef", (0, 1), "ix<Insert>yz<Esc>", "axyzdef", (0, 3)),
        ("abcdef", (0, 1), "Rx<Insert>yz<Esc>", "axyzcdef", (0, 3)),
        (
            "abcdef",
            (0, 1),
            "ix<Insert>yz<BS><BS><BS><Esc>",
            "axbcdef",
            (0, 0),
        ),
    ]);
}
