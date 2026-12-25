//! The case and shift operators (#6585 S6): `g~` `gu` `gU` `g?` (and `~`),
//! `>` and `<`, ported from neovim's `ops.c` (`op_tilde`, `swapchars`,
//! `swapchar`, `op_shift`) and `indent.c` (`shift_line`, `get_indent`,
//! `set_indent`). They run over any [`OpRange`] the kernel builds, so they
//! take every motion, text object, count and visual selection.
//!
//! The operator characters: `~` = `g~`, `u` = `gu`, `U` = `gU`, `?` = `g?`,
//! `>` and `<`.
//!
//! - Case: a lowercase letter (one whose uppercase differs, and `ß`) goes
//!   up, an uppercase one down; `gu` / `gU` change only one way; `g?` is
//!   ROT13 on ASCII letters. Mappings that would change the length (`ß` to
//!   `SS`) keep one character, as neovim's tables do (`ß` becomes `ẞ`).
//!   The cursor goes to the start of the range; linewise, to the start
//!   line at the column it had.
//! - Shift: each line's indent grows or shrinks by 'shiftwidth' (the
//!   surface's indent width) times the amount, rebuilt with tabs when the
//!   surface indents with tabs (tab stop = the indent width; 8 otherwise).
//!   Empty lines are not shifted. The cursor goes to the first line, at the
//!   screen column it had ('nostartofline').

use super::motions::move_cursor_to;
use super::range::{OpRange, Pos, clamp_normal_cursor};
use crate::types::IndentStyle;
use ratatui_textarea::TextArea;

/// An operator implemented here rather than by `d` / `c` / `y`.
pub(super) fn is_edit_op(op: char) -> bool {
    matches!(op, '>' | '<' | '~' | 'u' | 'U' | '?')
}

pub(super) fn is_case_op(op: char) -> bool {
    matches!(op, '~' | 'u' | 'U' | '?')
}

fn one_char(mut mapped: impl Iterator<Item = char>, c: char) -> char {
    match (mapped.next(), mapped.next()) {
        (Some(m), None) => m,
        _ => c,
    }
}

fn upper(c: char) -> char {
    if c == 'ß' {
        return 'ẞ';
    }
    one_char(c.to_uppercase(), c)
}

fn lower(c: char) -> char {
    one_char(c.to_lowercase(), c)
}

/// `swapchar`: `c` under case operator `op`.
pub(super) fn swap_char(op: char, c: char) -> char {
    if op == '?' {
        return match c {
            'a'..='z' => (((c as u8 - b'a') + 13) % 26 + b'a') as char,
            'A'..='Z' => (((c as u8 - b'A') + 13) % 26 + b'A') as char,
            _ => c,
        };
    }
    if upper(c) != c {
        if op == 'u' { c } else { upper(c) }
    } else if lower(c) != c {
        if op == 'U' { c } else { lower(c) }
    } else {
        c
    }
}

/// Replace rows `first..=last` with `new`, editing only the part that
/// differs, so a join or a shift is one delete or one insert in the undo
/// history. The cursor position afterwards is left to the caller.
pub(super) fn replace_rows(
    textarea: &mut TextArea<'static>,
    first: usize,
    last: usize,
    new: &[String],
) {
    let old: Vec<char> = textarea.lines()[first..=last].join("\n").chars().collect();
    let new: Vec<char> = new.join("\n").chars().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    if old_end == prefix && new_end == prefix {
        return;
    }
    let pos_at = |offset: usize| {
        let mut pos = Pos::new(first, 0);
        for &ch in &old[..offset] {
            if ch == '\n' {
                pos = Pos::new(pos.row + 1, 0);
            } else {
                pos.col += 1;
            }
        }
        pos
    };
    let (start, end) = (pos_at(prefix), pos_at(old_end));
    let insert: String = new[prefix..new_end].iter().collect();
    textarea.cancel_selection();
    move_cursor_to(textarea, start.row, start.col);
    if old_end > prefix {
        textarea.start_selection();
        move_cursor_to(textarea, end.row, end.col);
        if insert.is_empty() {
            // Deletes the selection without touching the yank buffer.
            textarea.delete_str(0);
        } else {
            textarea.insert_str(&insert);
        }
    } else {
        textarea.insert_str(&insert);
    }
}

/// The tab stop used to measure and rebuild indents.
pub(super) fn tab_stop(style: IndentStyle) -> usize {
    if style.use_tabs {
        usize::from(style.width.max(1))
    } else {
        8
    }
}

/// Screen columns of the first `col` characters of `line`.
pub(super) fn vcol_of(line: &str, col: usize, ts: usize) -> usize {
    line.chars()
        .take(col)
        .fold(0, |v, ch| if ch == '\t' { v + ts - v % ts } else { v + 1 })
}

/// The character at screen column `vcol` (`coladvance`), or the last one.
fn col_at_vcol(line: &str, vcol: usize, ts: usize) -> usize {
    let mut v = 0;
    for (i, ch) in line.chars().enumerate() {
        v += if ch == '\t' { ts - v % ts } else { 1 };
        if v > vcol {
            return i;
        }
    }
    line.chars().count().saturating_sub(1)
}

/// `shift_line`: `line` with its indent changed by `amount` shift widths.
pub(super) fn shift_line(line: &str, left: bool, amount: usize, style: IndentStyle) -> String {
    let ts = tab_stop(style);
    let sw = usize::from(style.width.max(1));
    let blanks = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    let indent = vcol_of(line, blanks, ts);
    let indent = if left {
        indent.saturating_sub(sw * amount)
    } else {
        indent + sw * amount
    };
    set_indent(line, indent, style)
}

/// neovim's `set_indent`: `line` with its indent rebuilt to `indent` screen
/// columns, with tabs when the surface indents with tabs.
pub(super) fn set_indent(line: &str, indent: usize, style: IndentStyle) -> String {
    let ts = tab_stop(style);
    let blanks = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    let lead = if style.use_tabs {
        format!("{}{}", "\t".repeat(indent / ts), " ".repeat(indent % ts))
    } else {
        " ".repeat(indent)
    };
    let rest: String = line.chars().skip(blanks).collect();
    lead + &rest
}

/// Run case or shift operator `op` over `range`. `cursor_col` is the column
/// the command started at (on the range's first line for a linewise range);
/// `amount` is the number of shift widths. Returns whether text changed.
pub(super) fn apply_edit_op(
    textarea: &mut TextArea<'static>,
    op: char,
    range: OpRange,
    cursor_col: usize,
    amount: usize,
    style: IndentStyle,
) -> bool {
    let lines: Vec<String> = textarea.lines().to_vec();
    let (first, last) = match range {
        OpRange::Chars { start, end } => (start.row, end.row),
        OpRange::Lines { first, last, .. } => (first, last.min(lines.len() - 1)),
    };
    let new: Vec<String> = (first..=last)
        .map(|row| {
            let line = &lines[row];
            if !is_case_op(op) {
                return if line.is_empty() {
                    line.clone()
                } else {
                    shift_line(line, op == '<', amount, style)
                };
            }
            let (from, to) = match range {
                OpRange::Chars { start, end } => (
                    if row == start.row { start.col } else { 0 },
                    if row == end.row { end.col } else { usize::MAX },
                ),
                OpRange::Lines { .. } => (0, usize::MAX),
            };
            line.chars()
                .enumerate()
                .map(|(i, c)| {
                    if (from..to).contains(&i) {
                        swap_char(op, c)
                    } else {
                        c
                    }
                })
                .collect()
        })
        .collect();
    let changed = new.as_slice() != &lines[first..=last];
    replace_rows(textarea, first, last, &new);
    let col = match range {
        OpRange::Chars { start, .. } if is_case_op(op) => start.col,
        _ if is_case_op(op) => cursor_col,
        _ => {
            let ts = tab_stop(style);
            let vcol = vcol_of(&lines[first], cursor_col, ts);
            col_at_vcol(&textarea.lines()[first], vcol, ts)
        }
    };
    move_cursor_to(textarea, first, col);
    clamp_normal_cursor(textarea);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPACES4: IndentStyle = IndentStyle {
        use_tabs: false,
        width: 4,
    };
    const TABS4: IndentStyle = IndentStyle {
        use_tabs: true,
        width: 4,
    };

    #[test]
    fn swap_char_follows_neovim_tables() {
        assert_eq!(swap_char('~', 'a'), 'A');
        assert_eq!(swap_char('~', 'Q'), 'q');
        assert_eq!(swap_char('u', 'a'), 'a');
        assert_eq!(swap_char('U', 'Q'), 'Q');
        assert_eq!(swap_char('U', 'ß'), 'ẞ');
        assert_eq!(swap_char('~', 'ǅ'), 'Ǆ');
        assert_eq!(swap_char('?', 'n'), 'a');
        assert_eq!(swap_char('?', 'Z'), 'M');
        assert_eq!(swap_char('?', 'é'), 'é');
        assert_eq!(swap_char('~', '1'), '1');
    }

    /// Expected values from neovim 0.12 with `sw=4 et` and `sw=4 ts=4 noet`.
    #[test]
    fn shift_line_rebuilds_the_indent() {
        assert_eq!(shift_line("ab", false, 1, SPACES4), "    ab");
        assert_eq!(shift_line("  x", true, 1, SPACES4), "x");
        assert_eq!(shift_line("\t x", false, 1, SPACES4), " ".repeat(13) + "x");
        assert_eq!(shift_line("\tx", true, 1, SPACES4), "    x");
        assert_eq!(shift_line("\t x", false, 1, TABS4), "\t\t x");
        assert_eq!(shift_line("      x", false, 1, TABS4), "\t\t  x");
        assert_eq!(shift_line("\t\tx", true, 1, TABS4), "\tx");
        assert_eq!(shift_line("x", false, 3, SPACES4), " ".repeat(12) + "x");
    }

    #[test]
    fn screen_columns_follow_tab_stops() {
        assert_eq!(vcol_of("\t x", 2, 8), 9);
        assert_eq!(col_at_vcol(&(" ".repeat(13) + "x"), 9, 8), 9);
        assert_eq!(col_at_vcol("\t\t x", 5, 4), 1);
        assert_eq!(col_at_vcol("\tx", 8, 4), 1);
    }

    #[test]
    fn replace_rows_edits_only_the_difference() {
        let mut ta = TextArea::from(["foo", "   bar", "baz"]);
        replace_rows(&mut ta, 0, 1, &["foo bar".to_string()]);
        assert_eq!(ta.lines(), ["foo bar", "baz"]);
        // One undo restores the join: it was a single delete.
        ta.undo();
        assert_eq!(ta.lines(), ["foo", "   bar", "baz"]);
        let mut ta = TextArea::from(["ab"]);
        replace_rows(&mut ta, 0, 0, &["    ab".to_string()]);
        assert_eq!(ta.lines(), ["    ab"]);
        ta.undo();
        assert_eq!(ta.lines(), ["ab"]);
    }
}
