//! Provider form rendering.
//!
//! The form uses the shared vim-textarea surface for every field and expands
//! into a roomier layout on larger terminals so the textareas feel closer to
//! the new-session popup.

use crate::input_surface::InputSurface;
use crate::types::PopupMode;
use crate::ui::{session, theme};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Padding, Paragraph};
use rsi_tui_base::textarea_cursor::CursorPos;

use super::fixed_centered_rect;

/// Render the custom provider add/edit form overlay.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_provider_form(
    frame: &mut Frame,
    area: Rect,
    focused_field: usize,
    name: &InputSurface,
    base_url: &InputSurface,
    api_key: &InputSurface,
    default_model: &InputSurface,
    defer_loading_disabled: bool,
    is_editing: bool,
) {
    let spacious_layout = area.height >= 22;
    let field_body_height: u16 = if spacious_layout { 2 } else { 1 };
    let popup_width = if spacious_layout {
        (area.width.saturating_mul(78) / 100).clamp(72, 120)
    } else {
        (area.width.saturating_mul(72) / 100).clamp(70, 110)
    };
    let popup_height: u16 = if spacious_layout { 20 } else { 16 };
    let popup_area = fixed_centered_rect(area, popup_width, popup_height);

    frame.render_widget(Clear, popup_area);

    let title = if is_editing {
        " Edit Provider "
    } else {
        " New Provider "
    };

    let block = theme::overlay_block()
        .title(Line::from(vec![Span::styled(
            title,
            Style::default()
                .fg(theme::overlay_title())
                .add_modifier(Modifier::BOLD),
        )]))
        .padding(Padding::horizontal(1));

    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let required_inner_height = 4 * (1 + field_body_height) + 3 + 2 + 1;
    if inner.height < required_inner_height {
        return;
    }

    let mut row_y = inner.y;
    render_field_row(
        frame,
        inner,
        row_y,
        "Name",
        name,
        focused_field == 0,
        false,
        field_body_height,
    );
    row_y += 1 + field_body_height + 1;
    render_field_row(
        frame,
        inner,
        row_y,
        "URL",
        base_url,
        focused_field == 1,
        false,
        field_body_height,
    );
    row_y += 1 + field_body_height + 1;
    render_field_row(
        frame,
        inner,
        row_y,
        "API Key",
        api_key,
        focused_field == 2,
        true,
        field_body_height,
    );
    row_y += 1 + field_body_height + 1;
    render_field_row(
        frame,
        inner,
        row_y,
        "Model",
        default_model,
        focused_field == 3,
        false,
        field_body_height,
    );
    row_y += 1 + field_body_height + 1;
    render_defer_loading_row(
        frame,
        inner,
        row_y,
        defer_loading_disabled,
        focused_field == 4,
    );

    let focused_mode = match focused_field {
        0 => name.mode,
        1 => base_url.mode,
        2 => api_key.mode,
        3 => default_model.mode,
        _ => PopupMode::Normal,
    };

    let hint_y = inner.y + inner.height - 1;
    let hint_area = Rect::new(inner.x, hint_y, inner.width, 1);
    let standard = name.standard_editing;
    let focused_surface = match focused_field {
        0 => Some(name),
        1 => Some(base_url),
        2 => Some(api_key),
        3 => Some(default_model),
        _ => None,
    };
    // The engine's `/` `:` line takes the hint row while open (#6673).
    let cmdline = focused_surface.and_then(|s| {
        crate::ui::session::cmdline_row(
            &s.vim_state,
            theme::overlay_bg(),
            usize::from(hint_area.width),
        )
    });
    let line_open = cmdline.is_some();
    let mut hint_line = if let Some(line) = cmdline {
        line
    } else if focused_field == 4 {
        Line::from(vec![
            Span::styled(
                " TOGGLE ",
                Style::default()
                    .fg(theme::overlay_mode_insert_fg())
                    .bg(theme::overlay_mode_insert_bg())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  Space/Enter: toggle  Tab/Shift+Tab: fields  Ctrl+Enter: save  Esc: close",
                Style::default().fg(theme::overlay_hint()),
            ),
        ])
    } else if focused_mode == PopupMode::Insert {
        Line::from(vec![
            Span::styled(
                if standard { " EDIT " } else { " INSERT " },
                Style::default()
                    .fg(theme::overlay_mode_insert_fg())
                    .bg(theme::overlay_mode_insert_bg())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                "Tab/Shift+Tab",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": fields  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "Ctrl+V",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": paste  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "Ctrl+Enter",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": save  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if standard { ": close" } else { ": normal" },
                Style::default().fg(theme::overlay_hint()),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                " NORMAL ",
                Style::default()
                    .fg(theme::overlay_mode_normal_fg())
                    .bg(theme::overlay_mode_normal_bg())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                "Tab/Shift+Tab",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": fields  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "i",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": insert  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "q/Esc",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": close  ", Style::default().fg(theme::overlay_hint())),
            Span::styled(
                "Ctrl+V",
                Style::default()
                    .fg(theme::overlay_hint())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(": paste", Style::default().fg(theme::overlay_hint())),
        ])
    };
    // `recording @r` follows the mode pill (#6703); the open `/` line has no pill.
    if !line_open
        && let Some(recording) = focused_surface
            .and_then(|s| crate::ui::session::recording_span(&s.vim_state, theme::overlay_bg()))
    {
        hint_line.spans.splice(1..1, [Span::raw(" "), recording]);
    }
    frame.render_widget(
        Paragraph::new(hint_line).style(Style::default().bg(theme::overlay_bg())),
        hint_area,
    );
}

fn render_defer_loading_row(
    frame: &mut Frame,
    area: Rect,
    row_y: u16,
    disabled: bool,
    focused: bool,
) {
    let label_style = if focused {
        Style::default()
            .fg(theme::mauve())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::overlay_hint())
    };
    let value = if disabled {
        "[x] Off: this endpoint is sent no defer_loading"
    } else {
        "[ ] On: defer_loading is sent until the endpoint refuses it"
    };
    let line = Line::from(vec![
        Span::styled(format!("{:>10}", "Defer"), label_style),
        Span::styled(" ", Style::default().fg(theme::overlay_hint())),
        Span::styled(
            if focused { "●" } else { " " },
            Style::default().fg(theme::overlay_hint()),
        ),
        Span::styled(value, Style::default().fg(theme::overlay_hint())),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(theme::overlay_bg())),
        Rect::new(area.x, row_y, area.width, 1),
    );
}

fn render_field_row(
    frame: &mut Frame,
    area: Rect,
    row_y: u16,
    label: &str,
    surface: &InputSurface,
    focused: bool,
    mask_value: bool,
    body_height: u16,
) {
    let label_style = if focused {
        Style::default()
            .fg(theme::mauve())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::overlay_hint())
    };

    let label_line = Line::from(vec![
        Span::styled(format!("{:>10}", label), label_style),
        Span::styled(" ", Style::default().fg(theme::overlay_hint())),
        Span::styled(
            if focused { "●" } else { " " },
            Style::default().fg(theme::overlay_hint()),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(label_line).style(Style::default().bg(theme::overlay_bg())),
        Rect::new(area.x, row_y, area.width, 1),
    );

    let body_area = Rect::new(area.x, row_y + 1, area.width, body_height);
    surface.wrap_width.set(body_area.width as usize);
    let cursor_style = if focused {
        if surface.mode == PopupMode::Insert {
            session::CursorStyle::Beam
        } else {
            session::CursorStyle::Block
        }
    } else {
        session::CursorStyle::Hidden
    };
    let visual_sel = if focused {
        session::surface_selection_for_render(surface)
    } else {
        None
    };
    let display_surface = if mask_value {
        masked_surface(surface)
    } else {
        surface.clone()
    };
    // A masked secret never shows where a search matches it.
    let matches = if focused && !mask_value {
        crate::ui::session::surface_search_matches(surface)
    } else {
        Vec::new()
    };
    session::render_wrapped_textarea_with(
        frame,
        body_area,
        &display_surface.textarea,
        cursor_style,
        visual_sel,
        theme::overlay_bg(),
        &matches,
    );
}

fn masked_surface(surface: &InputSurface) -> InputSurface {
    let content = surface.content();
    if content.is_empty() {
        return surface.clone();
    }

    let mut masked = surface.clone();
    let masked_text = mask_text(&content);
    let masked_lines: Vec<String> = if masked_text.is_empty() {
        vec![String::new()]
    } else {
        masked_text.lines().map(str::to_string).collect()
    };
    let mut textarea = ratatui_textarea::TextArea::new(masked_lines);
    textarea.set_cursor_line_style(Style::default());
    textarea.set_block(ratatui::widgets::Block::default());
    *masked.textarea = textarea;

    let (cursor_row, cursor_col) = surface.textarea.cursor_pos();
    masked
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Top);
    masked
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Head);
    for _ in 0..cursor_row {
        masked
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Down);
    }
    for _ in 0..cursor_col {
        masked
            .textarea
            .move_data_cursor(ratatui_textarea::CursorMove::Forward);
    }

    masked
}

fn mask_text(text: &str) -> String {
    let visible_tail = 4usize;
    let visible_chars = text.chars().filter(|&c| c != '\n').count();
    if visible_chars == 0 {
        return text.to_string();
    }

    if visible_chars <= visible_tail {
        let mut out = String::with_capacity(text.len());
        for ch in text.chars() {
            if ch == '\n' {
                out.push(ch);
            } else {
                out.push('*');
            }
        }
        return out;
    }

    let mask_until = visible_chars.saturating_sub(visible_tail);
    let mut seen = 0usize;
    let mut out = String::with_capacity(text.len());

    for ch in text.chars() {
        if ch == '\n' {
            out.push(ch);
            continue;
        }
        if seen < mask_until {
            out.push('*');
        } else {
            out.push(ch);
        }
        seen += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::session::cmdline_test_support::{
        highlighted, rows, search_colours, surface_typing,
    };
    use crate::vim_textarea::VimSurface;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(focused_field: usize, fields: [&InputSurface; 4]) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                render_provider_form(
                    frame,
                    frame.area(),
                    focused_field,
                    fields[0],
                    fields[1],
                    fields[2],
                    fields[3],
                    false,
                    false,
                );
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    /// The focused field's open `/` line takes the hint row and its matches
    /// are highlighted; the masked API key never shows where a search
    /// matches it (#6673).
    #[test]
    fn the_hint_row_draws_the_open_search_line_and_a_masked_key_hides_matches() {
        let _theme = crate::ui::theme::pin_theme_state();
        let empty = InputSurface::new_insert();
        let name = surface_typing(VimSurface::Form, "/beta");
        let screen = draw(0, [&name, &empty, &empty, &empty]);
        assert!(
            rows(&screen).iter().any(|row| row.contains("/beta")),
            "{:#?}",
            rows(&screen)
        );
        assert!(highlighted(&screen, "beta"), "{:#?}", rows(&screen));

        let key = surface_typing(VimSurface::Form, "/beta");
        let screen = draw(2, [&empty, &empty, &key, &empty]);
        assert!(
            rows(&screen).iter().any(|row| row.contains("/beta")),
            "{:#?}",
            rows(&screen)
        );
        assert_eq!(search_colours(&screen), Vec::<String>::new());
    }

    #[test]
    fn the_deferred_loading_row_shows_the_opt_out_state_7544() {
        let _theme = crate::ui::theme::pin_theme_state();
        let empty = InputSurface::new_insert();
        for (disabled, expected) in [(false, "[ ] On"), (true, "[x] Off")] {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| {
                    render_provider_form(
                        frame,
                        frame.area(),
                        4,
                        &empty,
                        &empty,
                        &empty,
                        &empty,
                        disabled,
                        false,
                    );
                })
                .unwrap();
            let screen = terminal.backend().buffer().clone();
            assert!(
                rows(&screen).iter().any(|row| row.contains(expected)),
                "{:#?}",
                rows(&screen)
            );
        }
    }

    /// A recording macro is named beside the focused field's mode pill
    /// (#6703).
    #[test]
    fn the_hint_row_draws_recording_beside_the_mode_pill() {
        let _theme = crate::ui::theme::pin_theme_state();
        let empty = InputSurface::new_insert();
        let name = surface_typing(VimSurface::Form, "qa");
        assert_eq!(name.vim_state.macros.recording(), Some('a'));
        let screen = draw(0, [&name, &empty, &empty, &empty]);
        assert!(
            rows(&screen)
                .iter()
                .any(|row| row.contains(" NORMAL  recording @a")),
            "{:#?}",
            rows(&screen)
        );
    }
}
