//! Project form rendering.

use crate::overlay::PROJECT_COLORS;
use crate::ui::{parse_hex_color, theme};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Padding, Paragraph};

use super::fixed_centered_rect;

/// The popup is this wide; its inner width (borders and padding off) sets how
/// far a long name or path runs before it wraps.
const POPUP_WIDTH: u16 = 55;
const NAME_MAX_ROWS: u16 = 3;
const PATH_MAX_ROWS: u16 = 4;

/// Render the project form popup (create/edit).
#[allow(clippy::too_many_arguments)]
pub(super) fn render_project_form(
    frame: &mut Frame,
    area: Rect,
    focused_field: usize,
    name: &str,
    path: &str,
    text: &crate::form_text::FormText,
    color_index: usize,
    is_editing: bool,
) {
    use crate::ui::form_field::{Field, field_rows, mode_spans, render_field};

    let inner_width = POPUP_WIDTH.saturating_sub(4);
    let label_style = |focused: bool| {
        if focused {
            Style::default()
                .fg(theme::mauve())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::overlay_hint())
        }
    };
    let fields = [
        Field {
            label: format!("{:>6}: ", "Name"),
            label_style: label_style(focused_field == 0),
            value: name,
            surface: (focused_field == 0).then(|| text.surface_for(0)).flatten(),
            min_rows: 1,
            max_rows: NAME_MAX_ROWS,
        },
        Field {
            label: format!("{:>6}: ", "Path"),
            label_style: label_style(focused_field == 1),
            value: path,
            surface: (focused_field == 1).then(|| text.surface_for(1)).flatten(),
            min_rows: 1,
            max_rows: PATH_MAX_ROWS,
        },
    ];
    let name_rows = field_rows(&fields[0], inner_width);
    let path_rows = field_rows(&fields[1], inner_width);
    // The color row, a spacer and the hint bar inside the borders.
    let wanted = 2 + name_rows + path_rows + 1 + 1 + 1;
    let popup_height: u16 = wanted.max(14);
    let popup_area = fixed_centered_rect(area, POPUP_WIDTH, popup_height);

    frame.render_widget(Clear, popup_area);

    let title = if is_editing {
        " Edit Project "
    } else {
        " New Project "
    };

    let mut title_spans = vec![Span::styled(
        title,
        Style::default()
            .fg(theme::overlay_title())
            .add_modifier(Modifier::BOLD),
    )];
    if focused_field < 2 && text.surface_for(focused_field).is_some() {
        let around = title_spans[0].width() + 1;
        let cells = usize::from(popup_area.width.saturating_sub(2)).saturating_sub(around);
        title_spans.extend(mode_spans(text.mode_label(), text.surface(), cells));
        title_spans.push(Span::raw(" "));
    }
    let block = theme::overlay_block()
        .title(Line::from(title_spans))
        .padding(Padding::horizontal(1));

    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.height < 6 {
        return;
    }

    let background = theme::overlay_bg();
    let name_area = Rect::new(inner.x, inner.y, inner.width, name_rows.min(inner.height));
    render_field(frame, name_area, &fields[0], background);
    let path_y = inner.y + name_rows;
    let path_area = Rect::new(
        inner.x,
        path_y,
        inner.width,
        path_rows.min(inner.height.saturating_sub(name_rows)),
    );
    render_field(frame, path_area, &fields[1], background);

    // Color field (row 2)
    let color_y = inner.y + name_rows + path_rows;
    let is_color_focused = focused_field == 2;
    let color_label_style = if is_color_focused {
        Style::default()
            .fg(theme::mauve())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::overlay_hint())
    };

    let safe_index = color_index.min(PROJECT_COLORS.len().saturating_sub(1));
    let (color_name, color_hex) = PROJECT_COLORS[safe_index];
    let color_val = parse_hex_color(color_hex).unwrap_or(theme::blue());

    let color_line = Line::from(vec![
        Span::styled(" Color: ", color_label_style),
        Span::styled("■ ", Style::default().fg(color_val)),
        Span::styled(color_name, Style::default().fg(theme::text())),
        if is_color_focused {
            Span::styled("  ◄ ►", Style::default().fg(theme::overlay_hint()))
        } else {
            Span::raw("")
        },
    ]);
    let color_area = Rect::new(inner.x, color_y, inner.width, 1);
    frame.render_widget(Paragraph::new(color_line), color_area);

    // Hint bar at the bottom
    let hint_y = inner.y + inner.height - 1;
    let hint_area = Rect::new(inner.x, hint_y, inner.width, 1);
    let hint = Line::from(vec![Span::styled(
        "Tab: next  Enter: save  Esc: normal, then cancel",
        Style::default().fg(theme::overlay_hint()),
    )]);
    frame.render_widget(Paragraph::new(hint), hint_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::form_text::{FieldSpec, FormText};
    use crate::ui::session::cmdline_test_support::{TEXT, highlighted, rows};
    use ratatui::{Terminal, backend::TestBackend};

    /// A `FormText` field's open `/` line is drawn after the mode pill in the
    /// form's border, and the typed pattern's matches are highlighted (#6673).
    #[test]
    fn the_border_draws_the_open_search_line_and_the_field_its_matches() {
        let _theme = crate::ui::theme::pin_theme_state();
        crate::vim_textarea::reset_search_state();
        let mut text = FormText::default();
        text.load(0, TEXT, FieldSpec::SINGLE_LINE, false);
        for key in crate::vim_conflict_tests::parse("<Esc>0/beta") {
            text.handle_key(key, FieldSpec::SINGLE_LINE, false);
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                render_project_form(frame, frame.area(), 0, TEXT, "/srv/app", &text, 0, false);
            })
            .unwrap();
        let screen = terminal.backend().buffer();
        assert!(
            rows(screen)
                .iter()
                .any(|row| row.contains(" NORMAL  /beta")),
            "{:#?}",
            rows(screen)
        );
        assert!(highlighted(screen, "beta"), "{:#?}", rows(screen));
    }

    /// A `FormText` field that records a macro names the register after the
    /// mode pill in the form's border (#6703).
    #[test]
    fn the_border_draws_recording_beside_the_mode_pill() {
        let _theme = crate::ui::theme::pin_theme_state();
        let mut text = FormText::default();
        text.load(0, TEXT, FieldSpec::SINGLE_LINE, false);
        for key in crate::vim_conflict_tests::parse("<Esc>0qa") {
            text.handle_key(key, FieldSpec::SINGLE_LINE, false);
        }
        assert_eq!(
            text.surface().and_then(|s| s.vim_state.macros.recording()),
            Some('a')
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                render_project_form(frame, frame.area(), 0, TEXT, "/srv/app", &text, 0, false);
            })
            .unwrap();
        let screen = terminal.backend().buffer();
        assert!(
            rows(screen)
                .iter()
                .any(|row| row.contains(" NORMAL  recording @a")),
            "{:#?}",
            rows(screen)
        );
    }
}
