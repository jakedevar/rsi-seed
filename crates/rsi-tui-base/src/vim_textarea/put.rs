//! Put (`p`, `P`, `gp`, `gP`, visual `p` / `P`) with counts, ported from
//! neovim's `do_put` and `nv_put_opt` (`src/nvim/ops.c`, `normal.c`) (#6585 S4).
//!
//! Cursor rules (`:h p`, `:h gp`): a one-line charwise put leaves the cursor
//! on the last put character; a multi-line charwise put on the first one; a
//! linewise put on the first non-blank of the first put line. `gp` / `gP`
//! leave it just after the put text (the line after, for linewise).

use super::marks::{self, MarkPos};
use super::motions::move_cursor_to;
use super::range::{OpRange, Pos, apply_op, char_len, clamp_normal_cursor, first_non_blank};
use super::registers::{RegKind, Register, with_registers};
use super::repeat::record_visual_change;
use super::state::{VimAction, VimState, VisualMode};
use super::visual_block::put_block;
use super::visual_select::{exit_visual, take_visual};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

/// Copy the unnamed register into the textarea's own yank buffer, so the
/// library's yank (and code that reads it) agrees with the register file.
pub(super) fn sync_textarea_yank(textarea: &mut TextArea<'static>) {
    let text = with_registers(|file, _| file.unnamed_text());
    textarea.set_yank_text(text);
}

/// Take the pending `"x` register and read it as a put does.
fn take_register(state: &mut VimState) -> Option<Register> {
    let name = state.pending_register.take();
    with_registers(|file, clip| file.get(name, clip))
}

/// `p` (`after`) / `P`, or `gp` / `gP` with `cursor_end`, [count] times.
pub(super) fn normal_put(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    after: bool,
    cursor_end: bool,
    count: usize,
) -> VimAction {
    if let Some(reg) = take_register(state) {
        let (row, col) = textarea.cursor_pos();
        match reg.kind {
            RegKind::Line => {
                let span = put_lines(textarea, &reg.lines, row, after, cursor_end, count);
                marks::set_changed(state, span.0, span.1);
            }
            RegKind::Block(width) => {
                let len = char_len(textarea.lines(), row);
                let col = if after && len > 0 { col + 1 } else { col };
                let span = put_block(textarea, &reg.lines, width, (row, col), count, cursor_end);
                marks::set_changed(state, span.0, span.1);
            }
            RegKind::Char => {
                let len = char_len(textarea.lines(), row);
                let col = if after && len > 0 {
                    (col + 1).min(len)
                } else {
                    col
                };
                if let Some(span) =
                    put_chars(textarea, &reg.lines, Pos::new(row, col), cursor_end, count)
                {
                    marks::set_changed(state, span.0, span.1);
                }
            }
        }
    } else {
        // An empty register fails (neovim's E353), which stops a macro.
        state.beep();
    }
    state.desired_col = None;
    VimAction::Consumed
}

/// Insert [count] copies of `lines` as whole lines below (`after`) or above
/// line `row`.
fn put_lines(
    textarea: &mut TextArea<'static>,
    lines: &[String],
    row: usize,
    after: bool,
    cursor_end: bool,
    count: usize,
) -> (MarkPos, MarkPos) {
    let body: Vec<&str> = (0..count.max(1))
        .flat_map(|_| lines.iter().map(String::as_str))
        .collect();
    let joined = body.join("\n");
    if after {
        move_cursor_to(textarea, row, char_len(textarea.lines(), row));
        textarea.insert_str(format!("\n{joined}"));
    } else {
        move_cursor_to(textarea, row, 0);
        textarea.insert_str(format!("{joined}\n"));
    }
    let first = if after { row + 1 } else { row };
    if cursor_end {
        let last_row = textarea.lines().len() - 1;
        move_cursor_to(textarea, (first + body.len()).min(last_row), 0);
    } else {
        let line = textarea.lines()[first].clone();
        let col = first_non_blank(&line).min(line.chars().count().saturating_sub(1));
        move_cursor_to(textarea, first, col);
    }
    // `'[` and `']`: the first and last put line (#6585 S11).
    let last = first + body.len().saturating_sub(1);
    (
        (first, 0),
        (last, char_len(textarea.lines(), last).saturating_sub(1)),
    )
}

/// Insert [count] copies of the charwise `lines` at `at`.
fn put_chars(
    textarea: &mut TextArea<'static>,
    lines: &[String],
    at: Pos,
    cursor_end: bool,
    count: usize,
) -> Option<(MarkPos, MarkPos)> {
    let text = lines.join("\n").repeat(count.max(1));
    if text.is_empty() {
        return None;
    }
    move_cursor_to(textarea, at.row, at.col);
    textarea.insert_str(&text);
    if lines.len() == 1 {
        let end = at.col + text.chars().count();
        let col = if cursor_end { end } else { end - 1 };
        move_cursor_to(textarea, at.row, col);
    } else if !cursor_end {
        move_cursor_to(textarea, at.row, at.col);
    }
    // `gp` at a line end leaves the cursor on the last character.
    clamp_normal_cursor(textarea);
    // `'[` and `']`: the first and last put character (#6585 S11).
    let breaks = text.matches('\n').count();
    let tail = text.rsplit('\n').next().unwrap_or("").chars().count();
    let end_col = if breaks == 0 { at.col + tail } else { tail };
    Some((
        (at.row, at.col),
        (at.row + breaks, end_col.saturating_sub(1)),
    ))
}

/// Visual `p` / `P` (`gp` / `gP` with `cursor_end`): replace the selection
/// with [count] copies of the register. `p` files the replaced text in the
/// registers like a delete; `P` leaves them unchanged (neovim 0.8+).
pub(super) fn visual_put(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    keep_registers: bool,
    cursor_end: bool,
    count: usize,
) -> VimAction {
    // Read the register before the delete can overwrite it.
    let reg = take_register(state);
    let (Some((mode, range)), Some(reg)) = (take_visual(textarea, state), reg) else {
        exit_visual(textarea, state);
        return VimAction::Consumed;
    };
    let total = textarea.lines().len();
    state.pending_register = keep_registers.then_some('_');
    // Neovim's `.` repeats a visual put as a delete of the same size (into
    // `"_` for `P`); the put itself is not part of the change.
    record_visual_change(state, 'd', mode, &range);
    let cursor_col = textarea.cursor_pos().1;
    apply_op(textarea, state, 'd', range, cursor_col);
    let span = match (mode, range) {
        (VisualMode::Line, OpRange::Lines { first, last, .. }) => {
            if last + 1 - first >= total {
                // Every line went: put above the empty line left, then drop it.
                let span = put_lines(textarea, &reg.lines, 0, false, cursor_end, count);
                let at = textarea.cursor_pos();
                drop_last_line(textarea);
                let last_row = textarea.lines().len() - 1;
                move_cursor_to(textarea, at.0.min(last_row), at.1);
                Some(span)
            } else if last + 1 >= total {
                // The selection ended the buffer: put below the line now last.
                Some(put_lines(
                    textarea,
                    &reg.lines,
                    first - 1,
                    true,
                    cursor_end,
                    count,
                ))
            } else {
                Some(put_lines(
                    textarea, &reg.lines, first, false, cursor_end, count,
                ))
            }
        }
        (_, OpRange::Chars { start, .. }) if reg.kind == RegKind::Line => {
            // Lines into a charwise selection split the line around them.
            move_cursor_to(textarea, start.row, start.col);
            textarea.insert_str("\n");
            Some(put_lines(
                textarea, &reg.lines, start.row, true, cursor_end, count,
            ))
        }
        // A block into a charwise selection goes where the selection began.
        (_, OpRange::Chars { start, .. }) if matches!(reg.kind, RegKind::Block(_)) => {
            let width = if let RegKind::Block(w) = reg.kind {
                w
            } else {
                0
            };
            let at = (start.row, start.col);
            Some(put_block(
                textarea, &reg.lines, width, at, count, cursor_end,
            ))
        }
        (_, OpRange::Chars { start, .. }) => {
            put_chars(textarea, &reg.lines, start, cursor_end, count)
        }
        _ => None,
    };
    if let Some((start, end)) = span {
        marks::set_changed(state, start, end);
    }
    sync_textarea_yank(textarea);
    VimAction::Consumed
}

/// Remove the buffer's last line (and the line break before it).
fn drop_last_line(textarea: &mut TextArea<'static>) {
    let last = textarea.lines().len() - 1;
    if last == 0 {
        return;
    }
    let prev_len = char_len(textarea.lines(), last - 1);
    textarea.cancel_selection();
    move_cursor_to(textarea, last - 1, prev_len);
    textarea.start_selection();
    move_cursor_to(textarea, last, char_len(textarea.lines(), last));
    textarea.cut();
}

#[cfg(test)]
mod tests {
    use super::super::registers::{FakeClipboard, clear_registers, set_clipboard_backend};
    use super::super::tests::drive;
    use std::rc::Rc;

    /// (text, cursor, keys, text after, cursor after)
    type Case = (
        &'static str,
        (usize, usize),
        &'static str,
        &'static str,
        (usize, usize),
    );

    fn check(cases: &[Case]) {
        for &(text, start, keys, expected, cursor) in cases {
            let (after, at, _, _) = drive(text, start, keys, None);
            assert_eq!(after, expected, "{keys} on {text:?}");
            assert_eq!(at, cursor, "{keys} on {text:?} cursor");
        }
    }

    #[test]
    fn charwise_put_matrix() {
        check(&[
            // p after the cursor, cursor on the last put character.
            ("abc", (0, 0), "ylp", "aabc", (0, 1)),
            ("abc", (0, 2), "yl$p", "abcc", (0, 3)),
            // P before the cursor.
            ("abc", (0, 1), "ylP", "abbc", (0, 1)),
            // Counts repeat the text.
            ("ab", (0, 0), "yl3p", "aaaab", (0, 3)),
            ("foo bar", (0, 0), "yiw$2p", "foo barfoofoo", (0, 12)),
            // gp / gP leave the cursor just after the put text.
            ("abc", (0, 0), "ylgp", "aabc", (0, 2)),
            ("abc", (0, 1), "ylgP", "abbc", (0, 2)),
            // A multi-line charwise put: cursor on its first character.
            ("ab\ncd", (0, 1), "vjyP", "ab\ncdb\ncd", (0, 1)),
            ("ab\ncd", (0, 1), "vjy$p", "abb\ncd\ncd", (0, 2)),
            ("ab\ncd", (0, 1), "vjy$gp", "abb\ncd\ncd", (1, 1)),
            // Into an empty line.
            ("x\n\ny", (0, 0), "yljp", "x\nx\ny", (1, 0)),
        ]);
    }

    #[test]
    fn linewise_put_matrix() {
        check(&[
            ("a\nb", (0, 0), "yyp", "a\na\nb", (1, 0)),
            ("a\nb", (1, 0), "yyP", "a\nb\nb", (1, 0)),
            ("  a\nb", (0, 2), "yyjp", "  a\nb\n  a", (2, 2)),
            ("a\nb", (0, 0), "yy3p", "a\na\na\na\nb", (1, 0)),
            ("a\nb", (0, 0), "2yyjp", "a\nb\na\nb", (2, 0)),
            // gp: the line after the put lines; at the buffer end, its last.
            ("a\nb", (0, 0), "yygp", "a\na\nb", (2, 0)),
            ("a\nb", (0, 0), "yyGgp", "a\nb\na", (2, 0)),
            ("a\nb", (1, 0), "yygP", "a\nb\nb", (2, 0)),
            // dd then p moves a line down (the classic `ddp`).
            ("one\ntwo\nthree", (0, 0), "ddp", "two\none\nthree", (1, 0)),
        ]);
    }

    #[test]
    fn registers_route_through_put() {
        check(&[
            // "a keeps its text while later deletes go to the unnamed one.
            ("foo bar", (0, 0), "\"ayiwwdiw\"ap", "foo foo", (0, 6)),
            ("foo bar", (0, 0), "\"ayiwwdiwp", "foo bar", (0, 6)),
            // "0 still holds the yank after a delete.
            ("foo bar", (0, 0), "yiwwdiw\"0p", "foo foo", (0, 6)),
            // Black-hole delete keeps the unnamed register.
            ("ab cd", (0, 0), "yiww\"_diwp", "ab ab", (0, 4)),
            // Append then put; the count before the register multiplies.
            ("a b", (0, 0), "\"qyl\"Qylw2\"qp", "a baaaa", (0, 6)),
            // "1 holds the last multi-line delete, "2 the one before.
            ("1\n2\n3", (0, 0), "dddd\"2p", "3\n1", (1, 0)),
            // An invalid register name cancels; the next p uses unnamed.
            ("ab", (0, 0), "yl\".p", "aab", (0, 1)),
        ]);
    }

    #[test]
    fn visual_put_replaces_the_selection() {
        check(&[
            // v p: the replaced word goes to the unnamed register.
            ("foo bar", (0, 0), "yiwwvlllp", "foo foo", (0, 6)),
            ("foo bar", (0, 0), "yiwwvlllpp", "foo foobar", (0, 9)),
            // v P keeps the register: putting twice repeats the yank.
            ("a b c", (0, 0), "ylwvlPwvlP", "a aa", (0, 3)),
            // Lines into a charwise selection split the line.
            ("xx\nab cd", (0, 0), "yyjwvllp", "xx\nab \nxx\n", (2, 0)),
            // V p replaces whole lines; charwise text is put as a line.
            ("a\nb\nc", (0, 0), "yyjVp", "a\na\nc", (1, 0)),
            ("x y\nb\nc", (0, 0), "yiwjVjp", "x y\nx", (1, 0)),
            ("a\nb", (0, 0), "yyVjp", "a", (0, 0)),
            ("a\nb\nc", (2, 0), "ggyyGVp", "a\nb\na", (2, 0)),
        ]);
    }

    #[test]
    fn clipboard_register_puts_system_text() {
        clear_registers();
        let clip = Rc::new(FakeClipboard::default());
        let previous = set_clipboard_backend(clip.clone());
        *clip.text.borrow_mut() = Some("sys".to_string());
        let (after, _, _, _) = drive("ab", (0, 0), "\"+p", None);
        assert_eq!(after, "asysb");
        *clip.text.borrow_mut() = Some("line\n".to_string());
        let (after, _, _, _) = drive("ab", (0, 0), "\"*P", None);
        assert_eq!(after, "line\nab");
        // A yank into "+ writes the clipboard.
        let (_, _, _, _) = drive("hey you", (0, 0), "\"+yiw", None);
        assert_eq!(clip.writes.borrow().last().map(String::as_str), Some("hey"));
        set_clipboard_backend(previous);
    }
}
