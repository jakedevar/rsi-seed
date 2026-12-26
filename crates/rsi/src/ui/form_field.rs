//! Drawing the wrapped, scrolling text fields of a form (#3421).
//!
//! A field is a label and a value. The value wraps inside its own rectangle
//! (continuation lines line up under the first character of the value, not
//! under the label) and scrolls inside it to keep the cursor in view. The
//! focused field draws the live [`InputSurface`] behind it, with its vim mode;
//! every other field draws its plain text the same way, so a field is the same
//! height whether or not it has focus.

use crate::input_surface::InputSurface;
use crate::types::PopupMode;
use crate::ui::{overlay::count_visual_lines_in, session, theme};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::Paragraph;

/// One labelled, wrapped text field.
pub(crate) struct Field<'a> {
    /// The label drawn before the value, such as `> Title: `.
    pub label: String,
    pub label_style: Style,
    /// The field's text when it has no live surface.
    pub value: &'a str,
    /// The live surface of the focused field.
    pub surface: Option<&'a InputSurface>,
    /// The fewest and most rows the value takes.
    pub min_rows: u16,
    pub max_rows: u16,
}

fn label_width(label: &str) -> u16 {
    label.chars().count().min(u16::MAX as usize) as u16
}

fn field_lines(field: &Field<'_>) -> Vec<String> {
    match field.surface {
        Some(surface) => surface.textarea.lines().to_vec(),
        None => field.value.split('\n').map(str::to_string).collect(),
    }
}

/// The rows `field` takes at `width` columns (label included).
pub(crate) fn field_rows(field: &Field<'_>, width: u16) -> u16 {
    let value_width = width.saturating_sub(label_width(&field.label)).max(1) as usize;
    let wanted = count_visual_lines_in(&field_lines(field), value_width);
    (wanted.min(u16::MAX as usize) as u16).clamp(field.min_rows.max(1), field.max_rows.max(1))
}

/// Draw `field` in `area`. `background` is the colour behind the text.
pub(crate) fn render_field(frame: &mut Frame, area: Rect, field: &Field<'_>, background: Color) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let label_cols = label_width(&field.label).min(area.width.saturating_sub(1));
    let label_area = Rect::new(area.x, area.y, label_cols, 1);
    frame.render_widget(
        Paragraph::new(Span::styled(field.label.clone(), field.label_style)),
        label_area,
    );
    let value_area = Rect::new(
        area.x + label_cols,
        area.y,
        area.width - label_cols,
        area.height,
    );
    match field.surface {
        Some(surface) => {
            surface.wrap_width.set(value_area.width as usize);
            let cursor = if surface.standard_editing || surface.mode == PopupMode::Insert {
                session::CursorStyle::Beam
            } else {
                session::CursorStyle::Block
            };
            session::render_wrapped_textarea_with(
                frame,
                value_area,
                &surface.textarea,
                cursor,
                session::surface_selection_for_render(surface),
                background,
                &crate::ui::session::surface_search_matches(surface),
            );
        }
        None => {
            let textarea = ratatui_textarea::TextArea::new(field_lines(field));
            session::render_wrapped_textarea(
                frame,
                value_area,
                &textarea,
                session::CursorStyle::Hidden,
                None,
                background,
            );
        }
    }
}

/// What a form shows in its border for the focused field: the mode pill, the macro
/// it is recording (#6703) and,
/// while the field's engine has its `/` `?` `:` line open, that line typed
/// after it (#6673). `cells` is what the border has left for all of it. The
/// line takes the cells the pill, the recording and the blank each side of it
/// leave ([`session::cmdline_row`]), so what the form draws after it stays
/// whole; with under three cells it is drawn whole and the border cuts it.
pub(crate) fn mode_spans(
    label: &str,
    surface: Option<&InputSurface>,
    cells: usize,
) -> Vec<Span<'static>> {
    let mut spans = vec![mode_pill(label)];
    // `recording @r` follows the pill, never replaces it (#6703).
    if let Some(recording) =
        surface.and_then(|s| crate::ui::session::recording_span(&s.vim_state, theme::overlay_bg()))
    {
        spans.push(Span::raw(" "));
        spans.push(recording);
    }
    let taken: usize = spans.iter().map(Span::width).sum();
    let line_cells = cells.saturating_sub(taken + 2);
    if let Some(line) =
        surface.and_then(|s| session::cmdline_row(&s.vim_state, theme::overlay_bg(), line_cells))
    {
        spans.push(Span::raw(" "));
        spans.extend(cut_to_cells(line.spans, line_cells));
        spans.push(Span::raw(" "));
    }
    spans
}

/// The longest run of whole grapheme clusters at the start of `text` whose
/// widths add up to at most `cells`, and that sum.
fn widest_head(text: &str, cells: usize) -> (&str, usize) {
    use unicode_segmentation::UnicodeSegmentation;
    let mut to = 0;
    let mut taken = 0;
    for (at, cluster) in text.grapheme_indices(true) {
        let with_cluster = taken + crate::ui::navigator_layout::display_width(cluster);
        if with_cluster > cells {
            break;
        }
        to = at + cluster.len();
        taken = with_cluster;
    }
    (&text[..to], taken)
}

/// `spans` up to the last cluster that ends within `cells` cells: the right
/// end a row of `cells` cells would cut from them. Under three cells they are
/// returned whole, as [`session::cmdline_row`] returns its line.
fn cut_to_cells(spans: Vec<Span<'static>>, cells: usize) -> Vec<Span<'static>> {
    if cells < 3 {
        return spans;
    }
    let mut left = cells;
    let mut kept = Vec::new();
    for span in spans {
        let (head, taken) = widest_head(&span.content, left);
        let whole = head.len() == span.content.len();
        kept.push(Span::styled(head.to_string(), span.style));
        left -= taken;
        if !whole {
            break;
        }
    }
    kept
}

/// The mode pill a form shows in its border for the focused field.
pub(crate) fn mode_pill(label: &str) -> Span<'static> {
    let (fg, bg) = if label == "INSERT" || label == "EDIT" || label == "REPLACE" {
        (
            theme::overlay_mode_insert_fg(),
            theme::overlay_mode_insert_bg(),
        )
    } else {
        (
            theme::overlay_mode_normal_fg(),
            theme::overlay_mode_normal_bg(),
        )
    };
    Span::styled(
        format!(" {label} "),
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replace mode (#6585 S10) is a typing mode: its pill takes the insert
    /// colours, as INSERT and EDIT do.
    #[test]
    fn typing_modes_share_the_insert_pill_colours() {
        let _theme = crate::ui::theme::pin_theme_state();
        let insert = mode_pill("INSERT").style;
        for label in ["EDIT", "REPLACE"] {
            let pill = mode_pill(label);
            assert_eq!(pill.style, insert, "{label}");
            assert_eq!(pill.content, format!(" {label} "));
        }
        assert_eq!(
            mode_pill("NORMAL").style.bg,
            Some(theme::overlay_mode_normal_bg())
        );
    }

    #[test]
    fn spans_are_cut_after_the_last_whole_character_that_fits_and_left_whole_under_three_cells() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let spans = || {
            vec![
                Span::styled("/ab", bold),
                Span::raw("東"),
                Span::raw("京cd"),
            ]
        };
        let said = |cells: usize| -> Vec<String> {
            cut_to_cells(spans(), cells)
                .iter()
                .map(|span| span.content.to_string())
                .collect()
        };
        assert_eq!(said(12), ["/ab", "東", "京cd"], "nine cells fit in twelve");
        assert_eq!(said(9), ["/ab", "東", "京cd"]);
        assert_eq!(said(8), ["/ab", "東", "京c"]);
        assert_eq!(said(7), ["/ab", "東", "京"]);
        assert_eq!(said(6), ["/ab", "東", ""], "`京` is not cut in half");
        assert_eq!(said(5), ["/ab", "東", ""]);
        assert_eq!(said(4), ["/ab", ""], "nor is `東`");
        assert_eq!(said(3), ["/ab", ""]);
        for cells in 0..3 {
            assert_eq!(said(cells), ["/ab", "東", "京cd"], "{cells} cells");
        }
        let cut = cut_to_cells(spans(), 8);
        assert_eq!(cut[0].style, bold);
        assert_eq!(cut[2].style, Style::default());
        assert_eq!(widest_head("ab東京", 3), ("ab", 2));
        assert_eq!(widest_head("ab東京", 4), ("ab東", 4));
        assert_eq!(widest_head("e\u{0301}e\u{0301}x", 1), ("e\u{0301}", 1));
    }
}
