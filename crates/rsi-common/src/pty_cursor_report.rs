// #7903: ConPTY (portable-pty 0.9) asks its host for the cursor position and stalls until answered.

pub const CURSOR_POSITION_REQUEST: &[u8] = b"\x1b[6n";

#[derive(Debug, Default, Clone)]
pub struct CursorPositionRequestScanner {
    matched: usize,
}

impl CursorPositionRequestScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scan(&mut self, data: &[u8]) -> Vec<usize> {
        let mut ends = Vec::new();
        for (index, &byte) in data.iter().enumerate() {
            if byte == CURSOR_POSITION_REQUEST[self.matched] {
                self.matched += 1;
                if self.matched == CURSOR_POSITION_REQUEST.len() {
                    self.matched = 0;
                    ends.push(index + 1);
                }
            } else {
                self.matched = usize::from(byte == CURSOR_POSITION_REQUEST[0]);
            }
        }
        ends
    }
}

// Format: `ESC [ <row> ; <col> R`, both 1-based.
pub fn cursor_position_report(row: u16, col: u16) -> Vec<u8> {
    format!("\x1b[{row};{col}R").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{CursorPositionRequestScanner, cursor_position_report};

    #[test]
    fn finds_each_query_with_its_end_offset() {
        let mut scanner = CursorPositionRequestScanner::new();
        assert_eq!(scanner.scan(b"ab\x1b[6ncd\x1b[6n"), vec![6, 12]);
    }

    #[test]
    fn finds_a_query_split_across_chunks() {
        let mut scanner = CursorPositionRequestScanner::new();
        assert!(scanner.scan(b"out\x1b").is_empty());
        assert!(scanner.scan(b"[6").is_empty());
        assert_eq!(scanner.scan(b"nrest"), vec![1]);
        assert!(scanner.scan(b"rest").is_empty());
    }

    #[test]
    fn restarts_on_an_escape_inside_a_partial_match() {
        let mut scanner = CursorPositionRequestScanner::new();
        assert_eq!(scanner.scan(b"\x1b[\x1b[6n"), vec![6]);
    }

    #[test]
    fn other_sequences_are_not_queries() {
        let mut scanner = CursorPositionRequestScanner::new();
        assert!(scanner.scan(b"\x1b[5n\x1b[?6n\x1b[6;1H\x1b[16n").is_empty());
    }

    #[test]
    fn report_is_one_based_row_then_column() {
        assert_eq!(cursor_position_report(3, 12), b"\x1b[3;12R");
    }
}
