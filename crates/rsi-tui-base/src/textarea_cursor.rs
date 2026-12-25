use ratatui_textarea::{CursorMove, DataCursor, TextArea};

pub trait CursorPos {
    fn cursor_pos(&self) -> (usize, usize);
    fn move_data_cursor(&mut self, movement: CursorMove);
}

enum CharStep {
    To(usize, usize),
    Stay,
    Delegate,
}

fn char_step(lines: &[String], (row, col): (usize, usize), movement: CursorMove) -> CharStep {
    let chars = |row: usize| lines[row].chars().count();
    let target = match movement {
        CursorMove::Forward if col >= chars(row) => (row + 1 < lines.len()).then(|| (row + 1, 0)),
        CursorMove::Forward => Some((row, col + 1)),
        CursorMove::Back if col == 0 => row.checked_sub(1).map(|prev| (prev, chars(prev))),
        CursorMove::Back => Some((row, col - 1)),
        CursorMove::Up => row.checked_sub(1).map(|prev| (prev, col.min(chars(prev)))),
        CursorMove::Down => (row + 1 < lines.len()).then(|| (row + 1, col.min(chars(row + 1)))),
        _ => return CharStep::Delegate,
    };
    target.map_or(CharStep::Stay, |(row, col)| CharStep::To(row, col))
}

impl CursorPos for TextArea<'_> {
    fn cursor_pos(&self) -> (usize, usize) {
        let DataCursor(row, col) = self.cursor();
        (row, col)
    }

    fn move_data_cursor(&mut self, movement: CursorMove) {
        match char_step(self.lines(), self.cursor_pos(), movement) {
            CharStep::To(row, col) => match (u16::try_from(row), u16::try_from(col)) {
                (Ok(row), Ok(col)) => self.move_cursor(CursorMove::Jump(row, col)),
                _ => self.move_cursor(movement),
            },
            CharStep::Stay => {}
            CharStep::Delegate => self.move_cursor(movement),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CursorPos;
    use ratatui_textarea::{CursorMove, TextArea};

    fn at(lines: &[&str], row: u16, col: u16) -> TextArea<'static> {
        let mut ta = TextArea::from(lines.iter().map(|l| (*l).to_owned()));
        ta.move_cursor(CursorMove::Jump(row, col));
        ta
    }

    #[test]
    fn cursor_pos_is_the_row_and_char_column_of_the_cursor() {
        let mut ta = TextArea::from(["first", "sécond"]);
        assert_eq!(ta.cursor_pos(), (0, 0));
        ta.move_cursor(CursorMove::Jump(1, 3));
        assert_eq!(ta.cursor_pos(), (1, 3));
        ta.move_cursor(CursorMove::End);
        assert_eq!(ta.cursor_pos(), (1, 6));
    }

    #[test]
    fn back_and_forward_step_one_char_over_zero_width_characters() {
        let mut ta = at(&["\u{6}abc"], 0, 1);
        ta.move_data_cursor(CursorMove::Back);
        assert_eq!(ta.cursor_pos(), (0, 0));
        ta.move_data_cursor(CursorMove::Forward);
        assert_eq!(ta.cursor_pos(), (0, 1));

        let mut ta = at(&["e\u{301}", "x"], 0, 1);
        ta.move_data_cursor(CursorMove::Forward);
        assert_eq!(ta.cursor_pos(), (0, 2));
        ta.move_data_cursor(CursorMove::Forward);
        assert_eq!(ta.cursor_pos(), (1, 0));
        ta.move_data_cursor(CursorMove::Back);
        assert_eq!(ta.cursor_pos(), (0, 2));
    }

    #[test]
    fn up_and_down_keep_the_char_column_across_wide_characters() {
        let mut ta = at(&["日本語abc", "abcdef"], 1, 4);
        ta.move_data_cursor(CursorMove::Up);
        assert_eq!(ta.cursor_pos(), (0, 4));
        ta.move_data_cursor(CursorMove::Down);
        assert_eq!(ta.cursor_pos(), (1, 4));

        let mut ta = at(&["abcdef", "ab"], 0, 5);
        ta.move_data_cursor(CursorMove::Down);
        assert_eq!(ta.cursor_pos(), (1, 2));
    }

    #[test]
    fn moves_off_the_buffer_edges_leave_the_cursor_and_selection_alone() {
        let mut ta = at(&["ab", "cd"], 0, 0);
        ta.start_selection();
        ta.move_data_cursor(CursorMove::Back);
        ta.move_data_cursor(CursorMove::Up);
        assert_eq!(ta.cursor_pos(), (0, 0));
        assert!(ta.is_selecting());

        let mut ta = at(&["ab", "cd"], 1, 2);
        ta.move_data_cursor(CursorMove::Forward);
        ta.move_data_cursor(CursorMove::Down);
        assert_eq!(ta.cursor_pos(), (1, 2));
    }

    #[test]
    fn other_moves_are_the_textarea_own() {
        let mut ta = at(&["foo bar", "baz"], 0, 0);
        ta.move_data_cursor(CursorMove::WordForward);
        assert_eq!(ta.cursor_pos(), (0, 4));
        ta.move_data_cursor(CursorMove::Bottom);
        assert_eq!(ta.cursor_pos(), (1, 3));
        ta.move_data_cursor(CursorMove::Head);
        assert_eq!(ta.cursor_pos(), (1, 0));
    }
}
