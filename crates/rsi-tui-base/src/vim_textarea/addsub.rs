//! `CTRL-A` / `CTRL-X` (normal and visual, `g CTRL-A` / `g CTRL-X`),
//! ported from neovim's `ops.c` `do_addsub` and `op_addsub` and
//! `charset.c` `vim_str2nr` with neovim's default `'nrformats'`
//! (`bin,hex`) (#6585 S6).
//!
//! - Normal mode: the number is the one under the cursor (a `0x` / `0b`
//!   number is found from any of its digits), else the first one after the
//!   cursor on the line. A `-` right before a decimal number makes it
//!   negative. The cursor ends on the number's last character.
//! - Decimal numbers wrap through zero (`0` CTRL-X is `-1`); a number with
//!   leading zeros keeps its width (`007` → `008`). Hex keeps the case of
//!   its last letter (`0xFF` → `0x100`, `0X10` CTRL-X → `0X0F`).
//! - Visual mode: the first number inside the selection on each line; a
//!   `-` counts only when it is selected too. `g` adds [count] more on each
//!   changed line (`1 1 1` → `2 3 4`). The cursor goes to the selection
//!   start.

use super::edit_ops::replace_rows;
use super::motions::move_cursor_to;
use super::range::{OpRange, clamp_normal_cursor};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

fn is_bin(c: char) -> bool {
    c == '0' || c == '1'
}

/// The number prefix `vim_str2nr` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pre {
    Dec,
    Hex(char),
    Bin(char),
}

/// `vim_str2nr` over `s` (no sign): the prefix, the characters used and
/// the value (saturated, with the overflow flag).
fn str2nr(s: &[char]) -> (Pre, usize, u64, bool) {
    let at = |i: usize| s.get(i).copied().unwrap_or('\0');
    let (pre, radix, start) = match (at(0), at(1)) {
        ('0', x @ ('x' | 'X')) if at(2).is_ascii_hexdigit() => (Pre::Hex(x), 16, 2),
        ('0', b @ ('b' | 'B')) if is_bin(at(2)) => (Pre::Bin(b), 2, 2),
        _ => (Pre::Dec, 10, 0),
    };
    let mut value: u64 = 0;
    let mut overflow = false;
    let mut len = start;
    while let Some(d) = s.get(len).and_then(|c| c.to_digit(radix)) {
        match value
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(d)))
        {
            Some(v) if !overflow => value = v,
            _ => {
                value = u64::MAX;
                overflow = true;
            }
        }
        len += 1;
    }
    (pre, len, value, overflow)
}

/// The number found at `col` in `p` and how it was found.
struct Found {
    /// Start of the number text (its `-` when negative).
    col: usize,
    negative: bool,
    /// Visual mode: the `-` before the number was selected.
    was_negative_visual: bool,
}

/// Rewrite the number at `found`, `p[found.col..]` (at most `maxlen`
/// characters of digits), adding or subtracting `amount`. Returns the new
/// line and the column just after the new number.
fn rewrite(
    p: &[char],
    found: Found,
    maxlen: Option<usize>,
    subtract: bool,
    amount: u64,
    visual: bool,
) -> (String, usize) {
    let Found {
        mut col,
        mut negative,
        was_negative_visual,
    } = found;
    let was_positive = !was_negative_visual;
    let digits_at = if negative && !visual { col + 1 } else { col };
    let mut scan: Vec<char> = p[digits_at..].to_vec();
    if let Some(max) = maxlen {
        scan.truncate(max);
    }
    let firstdigit = p[digits_at];
    let (pre, digits_len, mut n, overflow) = str2nr(&scan);
    let mut length = digits_len + (digits_at - col);
    if pre != Pre::Dec && negative && !visual {
        // A `-` before a hex or binary number is not a sign.
        col += 1;
        length -= 1;
        negative = false;
    }
    let subtract = subtract ^ negative;
    let oldn = n;
    if !overflow {
        n = if subtract {
            n.wrapping_sub(amount)
        } else {
            n.wrapping_add(amount)
        };
    }
    if pre == Pre::Dec {
        if subtract && n > oldn {
            n = (!n).wrapping_add(1);
            negative = !negative;
        } else if !subtract && n < oldn {
            n = !n;
            negative = !negative;
        }
        if n == 0 {
            negative = false;
        }
    }
    if visual && !was_positive && !negative && col > 0 {
        // The number crossed zero: its selected `-` goes.
        col -= 1;
        length += 1;
    }
    let old: &[char] = &p[col..col + length];
    let hexupper = old
        .iter()
        .rev()
        .find(|c| c.is_ascii_alphabetic())
        .is_some_and(char::is_ascii_uppercase);
    let mut width = length as isize - isize::from(old.first() == Some(&'-'));
    let mut buf = String::new();
    if negative && (!visual || was_positive) {
        buf.push('-');
    }
    let digits = match pre {
        Pre::Dec => n.to_string(),
        Pre::Hex(x) => {
            buf.push('0');
            buf.push(x);
            width -= 2;
            if hexupper {
                format!("{n:X}")
            } else {
                format!("{n:x}")
            }
        }
        Pre::Bin(b) => {
            buf.push('0');
            buf.push(b);
            width -= 2;
            format!("{n:b}")
        }
    };
    width -= digits.chars().count() as isize;
    if firstdigit == '0' {
        while width > 0 {
            buf.push('0');
            width -= 1;
        }
    }
    buf.push_str(&digits);
    let mut out: String = p[..col].iter().collect();
    out.push_str(&buf);
    let end = col + buf.chars().count();
    out.extend(&p[col + length..]);
    (out, end)
}

/// Normal-mode `CTRL-A` / `CTRL-X` on `line` at `col`: the new line and
/// the cursor column, or `None` when no number was found.
pub(super) fn add_sub_normal(
    line: &str,
    col: usize,
    subtract: bool,
    amount: u64,
) -> Option<(String, usize)> {
    let p: Vec<char> = line.chars().collect();
    let len = p.len();
    if len == 0 || col >= len {
        return None;
    }
    let at = |i: usize| p.get(i).copied().unwrap_or('\0');
    let hex_at = |c: usize| {
        c > 0 && matches!(p[c], 'x' | 'X') && p[c - 1] == '0' && at(c + 1).is_ascii_hexdigit()
    };
    let bin_at =
        |c: usize| c > 0 && matches!(p[c], 'b' | 'B') && p[c - 1] == '0' && is_bin(at(c + 1));
    let mut c = col;
    while c > 0 && is_bin(p[c]) {
        c -= 1;
    }
    while c > 0 && p[c].is_ascii_hexdigit() {
        c -= 1;
    }
    if !hex_at(c) {
        // Binary and hex overlap (`0b1` is hex digits): scan again.
        c = col;
        while c > 0 && p[c].is_ascii_digit() {
            c -= 1;
        }
    }
    if hex_at(c) || bin_at(c) {
        c -= 1;
    } else {
        c = col;
        while c < len && !p[c].is_ascii_digit() {
            c += 1;
        }
        while c > 0 && p[c - 1].is_ascii_digit() {
            c -= 1;
        }
    }
    if !at(c).is_ascii_digit() {
        return None;
    }
    let negative = c > 0 && p[c - 1] == '-';
    let found = Found {
        col: if negative { c - 1 } else { c },
        negative,
        was_negative_visual: false,
    };
    let (out, end) = rewrite(&p, found, None, subtract, amount, false);
    Some((out, end.saturating_sub(1)))
}

/// Normal-mode `[count]CTRL-A` / `[count]CTRL-X` at the cursor: returns
/// whether a number changed.
pub(super) fn normal_add_sub(textarea: &mut TextArea<'static>, subtract: bool, count: u64) -> bool {
    let (row, col) = textarea.cursor_pos();
    let line = textarea.lines()[row].clone();
    let Some((new, cursor)) = add_sub_normal(&line, col, subtract, count.max(1)) else {
        return false;
    };
    replace_rows(textarea, row, row, &[new]);
    move_cursor_to(textarea, row, cursor);
    true
}

/// Visual-mode `CTRL-A` / `CTRL-X` on the `length` characters of `line`
/// from `col`: the new line, or `None` when no number is selected.
pub(super) fn add_sub_visual(
    line: &str,
    col: usize,
    length: usize,
    subtract: bool,
    amount: u64,
) -> Option<String> {
    let p: Vec<char> = line.chars().collect();
    let (mut c, mut length) = (col, length);
    while c < p.len() && length > 0 && !p[c].is_ascii_digit() {
        c += 1;
        length -= 1;
    }
    if length == 0 || c >= p.len() || !p[c].is_ascii_digit() {
        return None;
    }
    let negative = c > col && p[c - 1] == '-';
    let found = Found {
        col: c,
        negative,
        was_negative_visual: negative,
    };
    Some(rewrite(&p, found, Some(length), subtract, amount, true).0)
}

/// Visual `CTRL-A` / `CTRL-X` over `range` (`progressive` for `g`):
/// returns whether a number changed.
pub(super) fn add_sub_range(
    textarea: &mut TextArea<'static>,
    range: OpRange,
    subtract: bool,
    count: u64,
    progressive: bool,
) -> bool {
    let lines: Vec<String> = textarea.lines().to_vec();
    let (first, last, cursor) = match range {
        OpRange::Chars { start, end } => (start.row, end.row, (start.row, start.col)),
        OpRange::Lines { first, last, .. } => (first, last.min(lines.len() - 1), (first, 0)),
    };
    let mut amount = count;
    let mut changed = false;
    let new: Vec<String> = (first..=last)
        .map(|row| {
            let line = &lines[row];
            let len = line.chars().count();
            let (col, length) = match range {
                OpRange::Chars { start, end } => {
                    let col = if row == start.row { start.col } else { 0 };
                    let stop = if row == end.row { end.col } else { len };
                    (col, stop.saturating_sub(col))
                }
                OpRange::Lines { .. } => (0, len),
            };
            match add_sub_visual(line, col, length, subtract, amount) {
                Some(out) => {
                    changed = true;
                    if progressive {
                        amount += count;
                    }
                    out
                }
                None => line.clone(),
            }
        })
        .collect();
    if changed {
        replace_rows(textarea, first, last, &new);
    }
    move_cursor_to(textarea, cursor.0, cursor.1);
    clamp_normal_cursor(textarea);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values from neovim 0.12 (`nvim --clean`).
    #[test]
    fn normal_add_sub_matches_do_addsub() {
        let cases: &[(&str, usize, bool, u64, &str, usize)] = &[
            ("x 5 y", 0, false, 1, "x 6 y", 2),
            ("x 5 y", 0, false, 3, "x 8 y", 2),
            ("x-5", 0, false, 1, "x-4", 2),
            ("x-5", 0, false, 9, "x4", 1),
            ("a0", 0, true, 1, "a-1", 2),
            ("007", 0, false, 1, "008", 2),
            ("0x0f", 0, false, 1, "0x10", 3),
            ("0xFF", 2, false, 1, "0x100", 4),
            ("0X10", 0, true, 1, "0X0F", 3),
            ("0b101", 3, false, 1, "0b110", 4),
            ("0x", 0, false, 1, "1x", 0),
            ("v1.29", 3, false, 1, "v1.30", 4),
            ("v1.29", 0, false, 1, "v2.29", 1),
            ("-0x10", 0, false, 1, "-0x11", 4),
            ("w99z", 2, false, 1, "w100z", 3),
            ("é5", 0, false, 1, "é6", 1),
            ("0x1f", 3, false, 1, "0x20", 3),
            ("10", 1, true, 1, "9", 0),
            ("1", 0, true, 5, "-4", 1),
            ("-1", 1, false, 5, "4", 0),
            ("a 0b2", 0, false, 1, "a 1b2", 2),
            ("0x12g", 0, false, 1, "0x13g", 3),
            (
                "18446744073709551615",
                0,
                false,
                1,
                "-18446744073709551615",
                20,
            ),
        ];
        for &(line, col, sub, amount, want, cursor) in cases {
            assert_eq!(
                add_sub_normal(line, col, sub, amount),
                Some((want.to_string(), cursor)),
                "{line}@{col}"
            );
        }
        assert_eq!(add_sub_normal("x 9 y", 4, false, 1), None);
        assert_eq!(add_sub_normal("abc", 0, false, 1), None);
        assert_eq!(add_sub_normal("", 0, false, 1), None);
    }

    #[test]
    fn visual_add_sub_uses_only_the_selection() {
        assert_eq!(add_sub_visual("-5 x", 1, 1, false, 1), Some("-6 x".into()));
        assert_eq!(add_sub_visual("x-5", 0, 2, false, 1), None);
        assert_eq!(add_sub_visual("123", 1, 1, false, 1), Some("133".into()));
        assert_eq!(add_sub_visual("-1", 0, 2, false, 2), Some("1".into()));
        assert_eq!(add_sub_visual("a1 2", 2, 2, false, 1), Some("a1 3".into()));
    }
}
