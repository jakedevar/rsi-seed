//! Word-wrapping into a bounded number of rows, shared with the to-do panel.

use crate::ui::navigator_layout::{display_width, truncate_cells_with_ellipsis};

/// `text` word-wrapped to at most `max_rows` rows of `width` columns. Text
/// that does not fit ends its last row in `…`, so a cut reads as a cut.
pub(crate) fn wrap_rows(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if display_width(&candidate) <= width {
            current = candidate;
        } else if current.is_empty() {
            rows.push(truncate_cells_with_ellipsis(word, width));
        } else {
            rows.push(std::mem::replace(&mut current, word.to_string()));
        }
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    let keep = max_rows.max(1);
    if rows.len() > keep {
        // Two greedy rows never fit one row, so the joined rest is wider than
        // the row and the cut always carries its marker.
        let rest = rows.split_off(keep - 1).join(" ");
        rows.push(truncate_cells_with_ellipsis(&rest, width));
    }
    rows
}
