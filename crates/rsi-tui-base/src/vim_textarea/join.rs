//! `J` / `gJ` (normal and visual), ported from neovim's `ops.c` `do_join`
//! and `normal.c` `nv_join` (#6585 S6).
//!
//! - `J` removes the leading blanks (spaces and tabs) of each joined line
//!   and puts one space between the parts, except when the previous part
//!   ends in a space or a tab, when the joined part starts with `)`, when it
//!   is empty, or when nothing came before it. A trailing blank is kept.
//! - `gJ` joins the lines as they are: no blanks removed, no space added.
//! - The cursor goes where the last part was joined: on the inserted space,
//!   or on the first character of the last part when no space went in.
//! - `[count]J` joins [count] lines (two at least). Near the end of the
//!   buffer the count shrinks to the lines left; `J` / `2J` on the last line
//!   fail and change nothing.
//!
//! Neovim's `'formatoptions'` `j` flag (remove comment leaders) depends on
//! the buffer's `'comments'` and is not ported; `'joinspaces'` is off by
//! default in neovim and stays off here.

use super::edit_ops::replace_rows;
use super::motions::move_cursor_to;
use super::range::clamp_normal_cursor;
use ratatui_textarea::TextArea;

/// Join `lines` into one line, as `do_join` does. Returns the joined line
/// and the cursor column (in characters).
pub(super) fn join_text(lines: &[String], insert_space: bool) -> (String, usize) {
    let mut out = String::new();
    let mut sumsize = 0usize;
    let mut endcurr1: Option<char> = None;
    let (mut last_size, mut last_spaces) = (0usize, 0usize);
    for (t, line) in lines.iter().enumerate() {
        let mut curr = line.as_str();
        let mut spaces = 0;
        if insert_space && t > 0 {
            curr = curr.trim_start_matches([' ', '\t']);
            if let Some(first) = curr.chars().next()
                && first != ')'
                && sumsize != 0
                && endcurr1 != Some('\t')
                && endcurr1 != Some(' ')
            {
                spaces = 1;
            }
        }
        let size = curr.chars().count();
        sumsize += size + spaces;
        endcurr1 = if insert_space {
            curr.chars().last()
        } else {
            None
        };
        out.push_str(&" ".repeat(spaces));
        out.push_str(curr);
        (last_size, last_spaces) = (size, spaces);
    }
    (out, sumsize - last_size - last_spaces)
}

/// Join `count` lines from `row` (`nv_join`'s count rules apply when
/// `normal`; a visual join passes its exact line count). Returns false,
/// with nothing changed, when the join cannot run.
pub(super) fn join_rows(
    textarea: &mut TextArea<'static>,
    row: usize,
    count: usize,
    insert_space: bool,
) -> bool {
    let n = textarea.lines().len();
    let mut count = count.max(2);
    if row + count > n {
        // `J` and `2J` on the last line fail; a larger count shrinks.
        if count <= 2 {
            return false;
        }
        count = n - row;
    }
    if count < 2 {
        return false;
    }
    let last = row + count - 1;
    let (joined, col) = join_text(&textarea.lines()[row..=last], insert_space);
    replace_rows(textarea, row, last, &[joined]);
    move_cursor_to(textarea, row, col);
    clamp_normal_cursor(textarea);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::textarea_cursor::CursorPos;

    fn join(lines: &[&str], space: bool) -> (String, usize) {
        let lines: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        join_text(&lines, space)
    }

    /// Expected values from neovim 0.12 (`nvim --clean`, a buffer with no
    /// filetype).
    #[test]
    fn join_text_matches_do_join() {
        assert_eq!(join(&["foo", "   bar"], true), ("foo bar".into(), 3));
        assert_eq!(join(&["foo", "   bar"], false), ("foo   bar".into(), 3));
        assert_eq!(
            join(&["foo", "   bar", "baz"], true),
            ("foo bar baz".into(), 7)
        );
        assert_eq!(join(&["foo ", ")bar"], true), ("foo )bar".into(), 4));
        assert_eq!(join(&["foo", "", "bar"], true), ("foo bar".into(), 3));
        assert_eq!(join(&["foo\t", "bar"], true), ("foo\tbar".into(), 4));
        assert_eq!(join(&["a.", "b"], true), ("a. b".into(), 2));
        assert_eq!(join(&["foo", "   "], true), ("foo".into(), 3));
        assert_eq!(join(&["héllo", " wörld"], true), ("héllo wörld".into(), 5));
    }

    #[test]
    fn join_rows_follows_nv_join_counts() {
        let mut ta = TextArea::from(["a", "b", "c"]);
        move_cursor_to(&mut ta, 2, 0);
        assert!(!join_rows(&mut ta, 2, 2, true));
        assert_eq!(ta.lines(), ["a", "b", "c"]);
        assert!(join_rows(&mut ta, 1, 5, true));
        assert_eq!(ta.lines(), ["a", "b c"]);
        assert_eq!(ta.cursor_pos(), (1, 1));
    }
}
