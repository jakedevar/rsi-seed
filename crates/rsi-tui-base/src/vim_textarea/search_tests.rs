//! Search and substitute tables (#6585 S8). Every expected text, cursor and
//! message comes from headless nvim 0.12 --clean, driven with the same keys
//! from the same start.

use super::registers::clear_registers;
use super::search::reset_search_state;
use super::tests::make_textarea;
use super::{FileEditorCtx, VimCaps, VimState, handle_vim_normal, move_cursor_to};
use crate::input_surface::{InputSurface, InputSurfaceConfig, handle_key};
use crate::textarea_cursor::CursorPos;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Keys in neovim notation: `<CR>`, `<Esc>`, `<BS>`, `<Up>`, `<C-x>`.
pub(super) fn parse_keys(keys: &str) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut rest = keys;
    while let Some(ch) = rest.chars().next() {
        if ch == '<'
            && let Some(end) = rest.find('>')
        {
            let name = &rest[1..end];
            let key = match name {
                "CR" => Some(KeyEvent::from(KeyCode::Enter)),
                "Esc" => Some(KeyEvent::from(KeyCode::Esc)),
                "BS" => Some(KeyEvent::from(KeyCode::Backspace)),
                "Up" => Some(KeyEvent::from(KeyCode::Up)),
                "Down" => Some(KeyEvent::from(KeyCode::Down)),
                "Left" => Some(KeyEvent::from(KeyCode::Left)),
                "Right" => Some(KeyEvent::from(KeyCode::Right)),
                "Home" => Some(KeyEvent::from(KeyCode::Home)),
                "End" => Some(KeyEvent::from(KeyCode::End)),
                "Del" => Some(KeyEvent::from(KeyCode::Delete)),
                "Tab" => Some(KeyEvent::from(KeyCode::Tab)),
                "Insert" => Some(KeyEvent::from(KeyCode::Insert)),
                "C-Space" => Some(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
                _ => name
                    .strip_prefix("C-")
                    .and_then(|c| c.chars().next())
                    .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)),
            };
            if let Some(key) = key {
                out.push(key);
                rest = &rest[end + 1..];
                continue;
            }
        }
        out.push(KeyEvent::from(KeyCode::Char(ch)));
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Drive `keys` through a real [`InputSurface`] (insert mode included) from
/// `start`; returns the text, the cursor and the last message.
pub(super) fn run(
    text: &str,
    start: (usize, usize),
    keys: &str,
) -> (String, (usize, usize), Option<String>) {
    reset_search_state();
    clear_registers();
    let mut surface = InputSurface::default();
    *surface.textarea = make_textarea(text);
    move_cursor_to(&mut surface.textarea, start.0, start.1);
    let config = InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: VimCaps::ALL,
    };
    let mut message = None;
    for key in parse_keys(keys) {
        handle_key(&mut surface, key, &config);
        if let Some(m) = surface.vim_state.take_message() {
            message = Some(m);
        }
    }
    (
        surface.textarea.lines().join("\n"),
        surface.textarea.cursor_pos(),
        message,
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
        let (after, at, message) = run(text, start, keys);
        assert_eq!(
            (after.as_str(), at),
            (expected, cursor),
            "{keys:?} on {text:?} (message {message:?})"
        );
    }
}

const FIVE: &str = "foo bar foo baz foo";

#[test]
fn search_motions_counts_and_offsets_match_neovim() {
    check(&[
        (FIVE, (0, 0), "/foo<CR>", FIVE, (0, 8)),
        (FIVE, (0, 0), "2/foo<CR>", FIVE, (0, 16)),
        (FIVE, (0, 0), "/foo<CR>n", FIVE, (0, 16)),
        (FIVE, (0, 0), "/foo<CR>nn", FIVE, (0, 0)),
        (FIVE, (0, 0), "?foo<CR>", FIVE, (0, 16)),
        (FIVE, (0, 0), "/foo/e<CR>", FIVE, (0, 2)),
        (FIVE, (0, 0), "/foo/e+1<CR>", FIVE, (0, 3)),
        (FIVE, (0, 0), "/foo/s-1<CR>", FIVE, (0, 7)),
        (FIVE, (0, 0), "/foo/b+1<CR>", FIVE, (0, 1)),
        (
            "a\nb foo\nc\nfoo d",
            (0, 0),
            "/foo/+1<CR>",
            "a\nb foo\nc\nfoo d",
            (2, 0),
        ),
        (
            "a\n  b foo\n  c\nfoo d",
            (0, 0),
            "/foo/e<CR>n",
            "a\n  b foo\n  c\nfoo d",
            (3, 2),
        ),
        ("foo foo foo", (0, 0), "/foo/e<CR>n", "foo foo foo", (0, 6)),
        (
            "foo foo foo",
            (0, 0),
            "/foo/s+1<CR>n",
            "foo foo foo",
            (0, 5),
        ),
        ("foo foo foo", (0, 0), "/foo/e<CR>N", "foo foo foo", (0, 10)),
        ("aaaa", (0, 0), "/aa<CR>n", "aaaa", (0, 0)),
        (
            "héllo wörld foo",
            (0, 0),
            "/foo<CR>",
            "héllo wörld foo",
            (0, 12),
        ),
        (
            "héllo wörld foo",
            (0, 0),
            "/w.rld<CR>",
            "héllo wörld foo",
            (0, 6),
        ),
        ("Foo foo", (0, 1), "/\\cfoo<CR>", "Foo foo", (0, 4)),
        ("Foo foo", (0, 1), "/FOO<CR>", "Foo foo", (0, 1)),
        ("foo\nbar", (0, 0), "/o\\nb<CR>", "foo\nbar", (0, 2)),
        ("foo bar", (0, 0), "/\\vo+<CR>", "foo bar", (0, 1)),
        ("foo(bar)", (0, 0), "/(<CR>", "foo(bar)", (0, 3)),
        ("foo(bar)", (0, 0), "/\\<bar\\><CR>", "foo(bar)", (0, 4)),
        ("foo bar foo", (0, 8), "/foo<CR>", "foo bar foo", (0, 0)),
        (
            "foo bar foo",
            (0, 0),
            "/bar<CR>/<CR>",
            "foo bar foo",
            (0, 4),
        ),
        (
            "foo bar foo baz",
            (0, 0),
            "/fo\\zso b<CR>",
            "foo bar foo baz",
            (0, 2),
        ),
        (
            "foo bar foo baz",
            (0, 0),
            "/bar\\ze foo<CR>",
            "foo bar foo baz",
            (0, 4),
        ),
        ("foo bar baz", (0, 0), "/bar/;/a<CR>", "foo bar baz", (0, 5)),
    ]);
}

#[test]
fn star_hash_and_gn_match_neovim() {
    check(&[
        (FIVE, (0, 5), "*", FIVE, (0, 4)),
        (FIVE, (0, 5), "#", FIVE, (0, 4)),
        (FIVE, (0, 1), "*", FIVE, (0, 8)),
        (FIVE, (0, 1), "#", FIVE, (0, 16)),
        (FIVE, (0, 1), "2*", FIVE, (0, 16)),
        (FIVE, (0, 1), "*N", FIVE, (0, 0)),
        ("foobar foo bar", (0, 1), "g*", "foobar foo bar", (0, 0)),
        ("foobar foo bar", (0, 1), "*", "foobar foo bar", (0, 0)),
        ("  x.y foo x.y", (0, 0), "*", "  x.y foo x.y", (0, 10)),
        (
            FIVE,
            (0, 0),
            "/foo<CR>cgnX<Esc>.",
            "foo bar X baz X",
            (0, 14),
        ),
        (FIVE, (0, 0), "/foo<CR>dgn", "foo bar  baz foo", (0, 8)),
        (FIVE, (0, 4), "/foo<CR>dgN", "foo bar  baz foo", (0, 8)),
        (FIVE, (0, 0), "cgnX<Esc>", FIVE, (0, 0)),
    ]);
}

#[test]
fn search_as_an_operator_target_matches_neovim() {
    check(&[
        (FIVE, (0, 0), "d/baz<CR>", "baz foo", (0, 0)),
        (FIVE, (0, 0), "d/baz/e<CR>", " foo", (0, 0)),
        (
            "a\nb foo\nc\nfoo d",
            (0, 0),
            "d/foo/+1<CR>",
            "foo d",
            (0, 0),
        ),
        (
            "a\nb foo\nc\nfoo d",
            (0, 0),
            "d/foo/-1<CR>",
            "b foo\nc\nfoo d",
            (0, 0),
        ),
        ("foo bar foo", (0, 0), "d/foo<CR>.", "foo", (0, 0)),
        ("foo bar foo", (0, 0), "d/xyz<CR>", "foo bar foo", (0, 0)),
    ]);
    // A search motion files its delete in "1, as neovim does.
    let _ = run(FIVE, (0, 0), "d/bar<CR>");
    assert_eq!(
        super::read_register('1').map(|r| r.text()).as_deref(),
        Some("foo ")
    );
}

#[test]
fn substitute_matches_neovim() {
    check(&[
        (
            "ab foo ab foo",
            (0, 0),
            ":s/foo/X/<CR>",
            "ab X ab foo",
            (0, 0),
        ),
        (
            "ab foo ab foo",
            (0, 0),
            ":s/foo/X/g<CR>",
            "ab X ab X",
            (0, 0),
        ),
        (
            "a foo\nb foo foo\nc",
            (0, 0),
            ":%s/foo/X/g<CR>",
            "a X\nb X X\nc",
            (1, 0),
        ),
        (
            "a foo\nb foo foo\nc",
            (2, 0),
            ":%s/foo/X/<CR>",
            "a X\nb X foo\nc",
            (1, 0),
        ),
        (
            "  a foo\n  b foo foo\nc",
            (2, 0),
            ":%s/foo/X/g<CR>",
            "  a X\n  b X X\nc",
            (1, 2),
        ),
        (
            "a foo\nb foo foo\nc",
            (0, 0),
            ":%s/o\\+/[&]/g<CR>",
            "a f[oo]\nb f[oo] f[oo]\nc",
            (1, 0),
        ),
        (
            "a foo\nb foo foo\nc",
            (0, 0),
            ":%s/\\(f\\)\\(o*\\)/\\2\\1/g<CR>",
            "a oof\nb oof oof\nc",
            (1, 0),
        ),
        ("foo bar", (0, 0), ":s/\\w\\+/\\u&/g<CR>", "Foo Bar", (0, 0)),
        ("foo bar", (0, 0), ":s/\\w\\+/\\U&/g<CR>", "FOO BAR", (0, 0)),
        (
            "foo bar",
            (0, 0),
            ":s/foo \\(bar\\)/\\U\\1\\E x/<CR>",
            "BAR x",
            (0, 0),
        ),
        ("foo bar", (0, 0), ":s/ /\\r/<CR>", "foo\nbar", (1, 0)),
        ("a b c d", (0, 0), ":s/ /\\r/g<CR>", "a\nb\nc\nd", (3, 0)),
        (
            "a\nb\nc\nd",
            (0, 0),
            ":2,3s/$/!/<CR>",
            "a\nb!\nc!\nd",
            (2, 0),
        ),
        (
            "a\nb\nc\nd",
            (0, 0),
            ":.,$s/^/-/<CR>",
            "-a\n-b\n-c\n-d",
            (3, 0),
        ),
        (
            "a\nb\nc\nd",
            (1, 0),
            ":.+1s/^/-/<CR>",
            "a\nb\n-c\nd",
            (2, 0),
        ),
        (
            "a\nb\nc\nd",
            (0, 0),
            ":s/^/-/ 3<CR>",
            "-a\n-b\n-c\nd",
            (2, 0),
        ),
        (
            "a\nb\nc\nd",
            (1, 0),
            "3:s/^/-/<CR>",
            "a\n-b\n-c\n-d",
            (3, 0),
        ),
        ("a\nb\nc\nd", (0, 0), ":1,2s/\\n//<CR>", "abc\nd", (0, 2)),
        ("abc", (0, 0), ":s/x*/-/g<CR>", "-a-b-c", (0, 0)),
        ("abc", (0, 0), ":s/b*/-/g<CR>", "-a-c", (0, 0)),
        ("abc", (0, 0), ":s/b/\\q/<CR>", "aqc", (0, 0)),
        ("a,b", (0, 0), ":s/,/\\U&x/<CR>", "a,Xb", (0, 0)),
        (
            "ab",
            (0, 0),
            ":s/\\(a\\)\\(b\\)/\\u\\2\\l\\1/<CR>",
            "Ba",
            (0, 0),
        ),
        ("Foo foo", (0, 0), ":s/foo/x/i<CR>", "x foo", (0, 0)),
        ("Ab", (0, 0), ":s/a/x/I<CR>", "Ab", (0, 0)),
        ("Foo foo", (0, 0), ":s/foo/x/gn<CR>", "Foo foo", (0, 0)),
        ("a&b", (0, 0), ":s/&/\\&\\&/<CR>", "a&&b", (0, 0)),
        ("a/b", (0, 0), ":s#/#|#<CR>", "a|b", (0, 0)),
        (
            "x foo y",
            (0, 0),
            ":s/foo/\\0\\0/<CR>",
            "x foofoo y",
            (0, 0),
        ),
        ("foo foo", (0, 0), ":s/foo/x<CR>", "x foo", (0, 0)),
        ("foo foo", (0, 0), ":s/foo<CR>", " foo", (0, 1)),
        (
            "foo bar foo",
            (0, 0),
            ":s/foo/[&]/g<CR>:s/bar/~/<CR>",
            "[foo] [bar] [foo]",
            (0, 0),
        ),
        ("x foo y", (0, 0), ":s/foo/[~]/<CR>", "x [] y", (0, 0)),
        (
            "foo foo\nfoo foo",
            (0, 0),
            "/foo<CR>:s//Y/<CR>",
            "Y foo\nfoo foo",
            (0, 0),
        ),
        (
            "foo bar\nbar",
            (0, 0),
            ":s/foo/bar/<CR>:s/bar/~~/<CR>",
            "barbar bar\nbar",
            (0, 0),
        ),
        ("a\n  b\nc", (0, 0), ":2<CR>", "a\n  b\nc", (1, 0)),
        ("foo\nbar", (1, 1), ":s/zz/y/<CR>", "foo\nbar", (1, 1)),
    ]);
}

#[test]
fn repeated_substitutes_match_neovim() {
    check(&[
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/X/<CR>j&",
            "X foo\nX foo",
            (1, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/X/g<CR>j&",
            "X X\nX X",
            (1, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/X/g<CR>j:&&<CR>",
            "X X\nX X",
            (1, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/x/g<CR>j:s<CR>",
            "x x\nx foo",
            (1, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/X/<CR>g&",
            "X X\nX foo",
            (1, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/x/<CR>/oo<CR>:~<CR>",
            "x fx\nfoo foo",
            (0, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/x/<CR>/oo<CR>&",
            "x x\nfoo foo",
            (0, 0),
        ),
        (
            "foo foo\nfoo foo",
            (0, 0),
            ":s/foo/x/<CR>/oo<CR>g&",
            "x fx\nfx foo",
            (1, 0),
        ),
        ("foo foo", (0, 0), ":s/foo/x/&<CR>", "x foo", (0, 0)),
        (
            "a b\nc d",
            (0, 0),
            ":%s/ /_/<CR>u:s<CR>",
            "a_b\nc d",
            (0, 0),
        ),
    ]);
    // `&` is an ex command (`:&&`): `.` does not repeat it.
    check(&[("foo\nfoo", (0, 0), ":s/o/0/<CR>j&k.", "f0o\nf0o", (0, 0))]);
}

#[test]
fn messages_and_errors_match_neovim() {
    for (text, start, keys, message) in [
        ("foo", (0, 0), "/xyz<CR>", "E486: Pattern not found: xyz"),
        ("foo", (0, 0), "n", "E35: No previous regular expression"),
        (
            "foo",
            (0, 0),
            "/o<CR>:s<CR>",
            "E33: No previous substitute regular expression",
        ),
        (
            "foo",
            (0, 0),
            ":s/zzz/x/<CR>",
            "E486: Pattern not found: zzz",
        ),
        (
            "foo bar foo",
            (0, 8),
            "/foo<CR>",
            "search hit BOTTOM, continuing at TOP",
        ),
        (
            "foo bar foo",
            (0, 0),
            "?foo<CR>",
            "search hit TOP, continuing at BOTTOM",
        ),
        ("foo\nfoo", (0, 0), ":%s/o/0/gn<CR>", "4 matches on 2 lines"),
        (
            "o\no\no",
            (0, 0),
            ":%s/o/0/<CR>",
            "3 substitutions on 3 lines",
        ),
        (
            "foo",
            (0, 0),
            ":s/o/\\=1/<CR>",
            "E?: \\= expressions are not supported in RSI editors",
        ),
        ("foo", (0, 0), ":frob<CR>", ""),
    ] {
        let (_, _, got) = run(text, start, keys);
        assert_eq!(got.unwrap_or_default(), message, "{keys:?}");
    }
    let (after, _, got) = run("foo", (0, 0), ":s/zzz/x/e<CR>");
    assert_eq!((after.as_str(), got), ("foo", None));
}

#[test]
fn history_and_highlight_are_shared_and_noh_clears_the_highlight() {
    reset_search_state();
    let mut ta = make_textarea("one two one");
    let mut state = VimState::default();
    let lines = ta.lines().to_vec();
    let ctx = FileEditorCtx {
        indent_style: crate::types::IndentStyle::default(),
        lines: &lines,
        wrap_width: None,
        caps: VimCaps::ALL,
    };
    for key in parse_keys("/two<CR>:noh<CR>") {
        handle_vim_normal(&mut ta, &mut state, key, Some(&ctx));
    }
    assert_eq!(super::hlsearch_pattern(), None);
    // A second editor repeats the search with `n`; that turns it back on.
    let mut other = make_textarea("two");
    let mut other_state = VimState::default();
    for key in parse_keys("n") {
        handle_vim_normal(&mut other, &mut other_state, key, None);
    }
    assert_eq!(super::hlsearch_pattern().as_deref(), Some("two"));
    assert_eq!(
        super::search_matches(&["a two two".to_string(), "héé two".to_string()], "two"),
        vec![(0, 2, 5), (0, 6, 9), (1, 4, 7)]
    );
    // An unknown `:` command waits for the surface.
    for key in parse_keys(":w<CR>") {
        handle_vim_normal(&mut ta, &mut state, key, None);
    }
    assert_eq!(state.take_pending_ex().as_deref(), Some("w"));
}
