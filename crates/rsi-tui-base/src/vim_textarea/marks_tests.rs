//! Marks and macros tables (#6585 S11). Every expected text and cursor comes
//! from headless nvim 0.12 --clean (`set sw=4 et`), driven with the same
//! keys from the same start through a real input surface (insert mode
//! included). A case that ends in insert mode ends with `<Esc>` in both.

use super::registers::read_register;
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

const THREE: &str = "abc def\nxyz\nfoo";

/// `m{a-z}`, `'` and `` ` `` as motions in normal, visual and
/// operator-pending mode; an unset mark fails.
#[test]
fn marks_are_motions_and_operator_targets_as_in_neovim() {
    check(&[
        (THREE, (0, 4), "majj`a", THREE, (0, 4)),
        (THREE, (0, 4), "majj'a", THREE, (0, 0)),
        (
            "  abc\nx\n  def",
            (0, 3),
            "majj'a",
            "  abc\nx\n  def",
            (0, 2),
        ),
        ("abc\ndef\nghi", (0, 1), "majjd`a", "ahi", (0, 1)),
        ("abc\ndef\nghi", (2, 1), "makkd'a", "", (0, 0)),
        (
            "abc def ghi",
            (0, 8),
            "ma0y`aP",
            "abc def abc def ghi",
            (0, 7),
        ),
        ("abc def ghi", (0, 8), "ma0d`a", "ghi", (0, 0)),
        ("abc def ghi", (0, 7), "ma0c`aX<Esc>", "X ghi", (0, 0)),
        (THREE, (0, 0), "jjmaggv`ad", "oo", (0, 0)),
        ("abc\ndef\nghi", (0, 1), "majjV'ad", "", (0, 0)),
        ("a\nb\nc\nd\ne", (0, 0), "jjmaggd'a.", "d\ne", (0, 0)),
        // An unset mark fails: the operator is cancelled.
        ("abc\ndef", (0, 1), "`b", "abc\ndef", (0, 1)),
        ("abc\ndef", (0, 1), "d`bx", "ac\ndef", (0, 1)),
        ("abc\ndef", (0, 1), "jmbd'bx", "ac", (0, 1)),
        // `m[` `m]` `m<` `m>` set those marks.
        ("abc def ghi", (0, 0), "wm[wm]0`]", "abc def ghi", (0, 8)),
        (
            "abc def\nxyz",
            (0, 4),
            "m<jm>gv<Esc>",
            "abc def\nxyz",
            (1, 2),
        ),
    ]);
}

/// Every jump leaves where it started in `''`; `''` and ``` `` ``` swap.
#[test]
fn jumps_set_the_previous_context_mark() {
    check(&[
        (THREE, (0, 4), "G``", THREE, (0, 4)),
        (THREE, (0, 4), "G''", THREE, (0, 0)),
        (THREE, (0, 4), "G``x``", "abc ef\nxyz\nfoo", (2, 2)),
        (THREE, (0, 4), "jmagg`a``", THREE, (0, 4)),
        ("abc def\n\nxyz", (0, 4), "d}``", "abc \n\nxyz", (0, 3)),
        (THREE, (0, 4), "/foo<CR>``", THREE, (0, 4)),
        (THREE, (0, 4), "jjm`gg``", THREE, (2, 2)),
        (THREE, (0, 4), ":3<CR>``", THREE, (2, 2)),
        ("a (b) c\nxyz", (0, 2), "%``", "a (b) c\nxyz", (0, 2)),
        // No jump yet: `` fails.
        (THREE, (0, 4), "jj``", THREE, (2, 2)),
        ("abc def\nxyz", (0, 0), "jmagg`ax``", "abc def\nyz", (0, 0)),
        (
            "abc def\nxyz",
            (0, 2),
            "jlmakm'`a``",
            "abc def\nxyz",
            (0, 2),
        ),
    ]);
}

/// Marks follow their lines when lines are added, deleted or joined; a
/// named mark on a deleted line is gone. `gv` and `gi` follow the text.
#[test]
fn marks_move_with_inserted_deleted_and_joined_lines() {
    check(&[
        ("a\nb\nc\nd", (0, 0), "jjmaggdd`a", "b\nc\nd", (1, 0)),
        (
            "a\nb\nc\nd",
            (0, 0),
            "jmakkOnew<Esc>`a",
            "new\na\nb\nc\nd",
            (2, 0),
        ),
        ("a\nb\nc\nd", (1, 0), "majdd`a", "a\nb\nd", (1, 0)),
        ("a\nb\nc\nd", (1, 0), "madd`a", "a\nc\nd", (1, 0)),
        ("a\nb\nc\nd", (0, 0), "jjmaggddu`a", "a\nb\nc\nd", (2, 0)),
        ("abc\n  def\nghi", (1, 4), "makJ`a", "abc def\nghi", (0, 6)),
        ("abc\n  def\nghi", (1, 1), "makJ`a", "abc def\nghi", (0, 3)),
        ("abc\ndef\nghi", (2, 2), "magg3J`a", "abc def ghi", (0, 10)),
        ("abc\ndef\nghi", (1, 1), "makgJ`a", "abcdef\nghi", (0, 4)),
        (
            "abcd\nefgh\nijkl",
            (2, 3),
            "ma0ggld/j<CR>`a",
            "ajkl",
            (0, 3),
        ),
        ("a\nb\nc", (2, 0), "maggyyP`a", "a\na\nb\nc", (3, 0)),
        (
            "abc\ndef\nghi",
            (2, 1),
            "magg:s/b/\\r/<CR>`a",
            "a\nc\ndef\nghi",
            (3, 1),
        ),
        ("a\nb", (1, 0), "makonew<Esc>`a", "a\nnew\nb", (2, 0)),
        // Identical lines: the change is where the cursor ends up.
        ("x\nx\nx\nx", (3, 0), "maggdd`a", "x\nx\nx", (2, 0)),
        ("x\nx\nx\nx", (1, 0), "jmaggdd`a", "x\nx\nx", (1, 0)),
        // A line break typed in the mark's line keeps it on that line.
        ("abc def", (0, 4), "ma0i<CR><Esc>`a", "\nabc def", (0, 0)),
        ("abc def", (0, 4), "ma$a<CR>x<Esc>`a", "abc def\nx", (0, 4)),
        (
            "a\nb\nc\nd",
            (2, 0),
            "vj<Esc>ggOnew<Esc>gvd",
            "new\na\nb\n",
            (3, 0),
        ),
        ("a\nb\nc", (2, 0), "Ax<Esc>ggddgiY<Esc>", "b\ncxY", (1, 2)),
    ]);
}

/// The marks neovim sets itself: `'[` `']` `'.` `'^` `'<` `'>`.
#[test]
fn automatic_marks_match_neovim() {
    let text = "abc def ghi\nxyz";
    check(&[
        (text, (0, 4), "yiw`]", text, (0, 6)),
        (text, (0, 4), "yiw0`[", text, (0, 4)),
        (text, (0, 0), "wcwXY<Esc>0`]", "abc XY ghi\nxyz", (0, 6)),
        (
            text,
            (0, 0),
            "yyp`]",
            "abc def ghi\nabc def ghi\nxyz",
            (1, 10),
        ),
        (text, (0, 4), "ojk<Esc>gg`]", "abc def ghi\njk\nxyz", (1, 1)),
        (text, (0, 4), "ojk<Esc>gg`[", "abc def ghi\njk\nxyz", (1, 0)),
        (text, (0, 4), ">>0`]", "    abc def ghi\nxyz", (0, 14)),
        (text, (0, 4), ">>0`[", "    abc def ghi\nxyz", (0, 4)),
        (text, (0, 4), "J0`[", "abc def ghi xyz", (0, 11)),
        (text, (0, 4), "J0`]", "abc def ghi xyz", (0, 14)),
        (text, (0, 4), "jx0k`.", "abc def ghi\nxy", (1, 1)),
        (
            text,
            (0, 4),
            "Axy<BS><Esc>0`.",
            "abc def ghix\nxyz",
            (0, 11),
        ),
        (text, (0, 4), "x0'.", "abc ef ghi\nxyz", (0, 0)),
        ("abc\ndef", (0, 1), "ixy<Esc>j`^", "axybc\ndef", (0, 3)),
        ("abc def\nxyz", (0, 4), "vjy`>", "abc def\nxyz", (1, 2)),
        ("abc def\nxyz", (0, 4), "vjy0`<", "abc def\nxyz", (0, 4)),
        ("abc def\nxyz", (1, 1), "Vky`>", "abc def\nxyz", (1, 2)),
        (
            "abc\ndef\nghi",
            (0, 0),
            ":%s/e/EE/<CR>gg`]",
            "abc\ndEEf\nghi",
            (2, 0),
        ),
    ]);
}

/// Marks in `:` ranges, `:mark`, `:k` and `:delmarks`.
#[test]
fn mark_ex_commands_and_ranges_match_neovim() {
    check(&[
        ("a\nb\nc", (0, 0), "ma:delm a<CR>jj`a", "a\nb\nc", (2, 0)),
        ("a\nb\nc", (0, 0), ":2mark b<CR>'b", "a\nb\nc", (1, 0)),
        ("a\nb\nc", (0, 0), ":3kc<CR>'c", "a\nb\nc", (2, 0)),
        ("a\nb\nc", (0, 0), "majjmb:delm!<CR>gg`b", "a\nb\nc", (0, 0)),
        (
            "a\nb\nc\nd",
            (1, 0),
            "majjmb:'a,'bs/$/!/<CR>",
            "a\nb!\nc!\nd!",
            (3, 0),
        ),
    ]);
}

const FOUR: &str = "a1\na2\na3\na4";

/// `q` records, `@` runs with a count, `@@` again, `q{A-Z}` appends; the
/// register holds the keys as text.
#[test]
fn macros_record_and_run_as_in_neovim() {
    check(&[
        (FOUR, (0, 0), "qaA!<Esc>jq2@a", "a1!\na2!\na3!\na4", (3, 1)),
        (FOUR, (0, 0), "qaA!<Esc>jq@a@@", "a1!\na2!\na3!\na4", (3, 1)),
        (FOUR, (0, 0), "qaxjqqAiZ<Esc>q@a", "1\na2\nZa3\na4", (2, 0)),
        // Recording leaves the unnamed register alone; `"ap` puts the keys.
        (FOUR, (0, 0), "qaxq\"ap", "1x\na2\na3\na4", (0, 1)),
        (FOUR, (0, 0), "qaxqp", "1a\na2\na3\na4", (0, 1)),
        ("abcdef", (0, 0), "qa3xq\"ap", "d3xef", (0, 2)),
        ("abc\nabc", (0, 0), "qbxq\"bp", "bxc\nabc", (0, 1)),
        (
            "abc\nabc\nabc",
            (0, 0),
            "qafcrXq0j@a",
            "abX\nabX\nabc",
            (1, 2),
        ),
        ("abc def\nxyz", (0, 0), "qawq3@a", "abc def\nxyz", (1, 2)),
        ("a b c d e f", (0, 0), "qadwq3@a", "e f", (0, 0)),
        ("a.b.c.d", (0, 0), "qaf.r-q2@a", "a-b-c-d", (0, 5)),
        // Insert, visual and ex commands inside a macro.
        (
            "abc\nabc",
            (0, 0),
            "qaA<BS>X<Esc>q:2<CR>@a",
            "abX\nabX",
            (1, 2),
        ),
        (
            "abc\nabc",
            (0, 0),
            "qaA<Left>X<Esc>q:2<CR>@a",
            "abXc\nabXc",
            (1, 2),
        ),
        (
            "abc\nabc",
            (0, 0),
            "qaixy<CR>z<Esc>qj@a",
            "xy\nzabc\nxy\nzabc",
            (3, 0),
        ),
        ("abc def\nxyz", (0, 0), "qavlldq@a", "f\nxyz", (0, 0)),
        (
            "abc def ghi jkl",
            (0, 0),
            "qaviwUwq@a",
            "ABC DEF ghi jkl",
            (0, 8),
        ),
        (
            "abc def\nabc",
            (0, 0),
            "qa:s/a/Z/<CR>jq@a",
            "Zbc def\nZbc",
            (1, 0),
        ),
        (THREE, (0, 4), "vjqaxq<Esc>@a", "abc oo", (0, 4)),
        (THREE, (0, 0), "qalq0v@ad", "c def\nxyz\nfoo", (0, 0)),
        // A yanked line runs as keys; `@:` repeats the command line.
        ("xj\nabc\nabc", (0, 0), "\"ay$j@a", "xj\nbc\nabc", (2, 0)),
        ("abc\nabc", (0, 0), ":s/b/X/<CR>j@:", "aXc\naXc", (1, 0)),
        ("abc\nabc", (0, 0), ":s/b/X/<CR>j@:@@", "aXc\naXc", (1, 0)),
        // `@@` before any `@` and an empty register do nothing.
        ("abc def\nabc", (0, 0), "qaxjq0@@", "bc def\nabc", (1, 0)),
        ("abc\nabc", (0, 0), "qaq@a", "abc\nabc", (0, 0)),
        ("abc\nabc", (0, 0), "qa~q@aqAlq@a", "ABC\nabc", (0, 2)),
        ("abc\nabc", (0, 0), "qa~lq@aqAjq0@a", "AbC\nAbc", (1, 2)),
    ]);
    // The recorded register is the keys as neovim writes them.
    run(FOUR, (0, 0), "qaA!<Esc>jq");
    assert_eq!(
        read_register('a').map(|r| r.text()).as_deref(),
        Some("A!\x1bj")
    );
}

/// `.` after a macro repeats the macro's last change; `u` undoes one change
/// of it at a time.
#[test]
fn dot_and_undo_after_a_macro_match_neovim() {
    check(&[
        (FOUR, (0, 0), "qaxjq.", "1\n2\na3\na4", (1, 0)),
        (FOUR, (0, 0), "qaxjq@a.", "1\n2\n3\na4", (2, 0)),
        ("a1 b c\na2", (0, 0), "qaxq@a3.", "c\na2", (0, 0)),
        ("a\nb\nc", (0, 0), "qaA!<Esc>jq@a.", "a!\nb!\nc!", (2, 1)),
        ("a\nb\nc", (0, 0), "qaddq@au", "b\nc", (0, 0)),
        ("a\nb\nc", (0, 0), "qaxjq@auu", "a\nb\nc", (0, 0)),
    ]);
}

/// A failing command stops the macro (a recursive macro ends there): `j`
/// on the last line, `l` at the line end, `w` on the last character, `b`
/// at the start, `r` past the end, a missing match, an empty register, an
/// unset mark, a failed `:s`. `dh` in column 0 does not fail.
#[test]
fn a_failing_command_stops_the_macro() {
    let six = "ab\ncd\nef";
    check(&[
        (FOUR, (0, 0), "qaA!<Esc>jq5@a", "a1!\na2!\na3!\na4!", (3, 2)),
        (
            "abc\nabc\nabc",
            (0, 0),
            "qafzrXjq0j@a",
            "Xbc\nabc\nabc",
            (2, 0),
        ),
        (
            "x1\nx2\n\nx4",
            (0, 0),
            "qa0rYj@aqgg@a",
            "Y1\nY2\n\nx4",
            (2, 0),
        ),
        (
            "x1\nx2\n\nx4",
            (0, 0),
            "qaqqa0rYj@aqgg@a",
            "Y1\nY2\n\nx4",
            (2, 0),
        ),
        (six, (0, 0), "qallrXjq@a", "aX\ncd\nef", (1, 1)),
        (six, (0, 0), "qa0lrXjq@a", "aX\ncX\nef", (2, 1)),
        ("ab cd\nef", (0, 0), "qawrXq@a@a", "ab Xd\nXX", (1, 1)),
        ("ab cd\nef", (0, 0), "qabrXq$@a@a@a", "Xb Xd\nef", (0, 0)),
        (six, (0, 0), "qa\"zpjq@a", six, (1, 0)),
        (six, (0, 0), "qadhjq@a", six, (2, 0)),
        (six, (0, 0), "qa/zz<CR>jq@a", six, (1, 0)),
        (six, (0, 0), "qa:s/zz/y/<CR>jq@a", six, (1, 0)),
        (six, (0, 0), "qa`zjq@a", six, (1, 0)),
        (six, (0, 0), "qa3jxq@a", "ab\ncd\nf", (2, 0)),
        (six, (0, 0), "qa}xq@a", "ab\ncd\n", (2, 0)),
    ]);
}
