//! Session info panel rendering — consolidated, read-only view of session
//! metadata reachable via `F3`. Mirrors `keybindings_help.rs`'s
//! `fixed_centered_rect` + block pattern; background uses T1's tier
//! vocabulary directly (`tier_panel` for the body, `tier_raised` for the
//! footer hint strip) rather than the generic `overlay_block()`.

use crate::app::App;
use crate::ui::theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

use super::fixed_centered_rect;

const PANEL_WIDTH: u16 = 96;
const PANEL_MIN_HEIGHT: u16 = 22;

fn field_line(label: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label}: "),
            Style::default().fg(theme::dim_metadata()),
        ),
        Span::styled(value, Style::default().fg(theme::text())),
    ])
}

fn short_id(id: uuid::Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

fn session_info_lines(app: &App, state: &crate::types::SessionState) -> Vec<Line<'static>> {
    let session = &state.session;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(24);
    lines.push(field_line(
        "title",
        session
            .title
            .clone()
            .unwrap_or_else(|| "(untitled)".to_string()),
    ));
    lines.push(field_line("id", session.id.to_string()));
    lines.push(field_line("kind", format!("{:?}", session.session_kind)));
    lines.push(field_line(
        "status",
        crate::ui::session::status_text(session.status).to_string(),
    ));
    lines.push(field_line("provider", format!("{:?}", session.provider)));
    lines.push(field_line(
        "model",
        session
            .model
            .clone()
            .unwrap_or_else(|| "(none)".to_string()),
    ));
    lines.push(field_line("dir", session.working_dir.display().to_string()));

    let project_name = session
        .project_id
        .and_then(|pid| app.projects.iter().find(|p| p.id == pid))
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "none".to_string());
    lines.push(field_line("project", project_name));
    lines.push(field_line(
        "created",
        session
            .created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    ));

    let context_rows = crate::types::context_detail_rows(state);
    if context_rows.is_empty() {
        lines.push(field_line("context", "n/a".to_string()));
    } else {
        for row in context_rows {
            lines.push(field_line(row.label, row.value));
        }
    }

    if let Some(parent_id) = session.parent_id {
        lines.push(field_line("parent", short_id(parent_id)));
    }
    if rsi_common::types::is_container_kind(session.session_kind)
        && let Some(lead_id) = session.lead_session_id
    {
        lines.push(field_line("lead", short_id(lead_id)));
    }
    if let Some(ref sandbox_root) = session.sandbox_root {
        lines.push(field_line("sandbox", sandbox_root.display().to_string()));
    }

    let rating_str = session
        .rating
        .map(|r| format!("{r}/10"))
        .unwrap_or_else(|| "unrated".to_string());
    lines.push(field_line("rating", rating_str));

    let label_name = session
        .group_id
        .and_then(|gid| app.labels.iter().find(|l| l.id == gid))
        .map(|l| l.name.clone())
        .unwrap_or_else(|| "none".to_string());
    lines.push(field_line("label", label_name));
    lines.push(field_line(
        "tags",
        if session.tags.is_empty() {
            "none".to_string()
        } else {
            session.tags.join(", ")
        },
    ));
    if let Some(ref description) = session.description {
        lines.push(field_line("description", description.clone()));
    }

    lines
}

/// Render the session info panel for `session_id`.
pub(super) fn render_session_info_panel(
    frame: &mut Frame,
    area: Rect,
    session_id: uuid::Uuid,
    app: &App,
) {
    let lines = app
        .sessions
        .get(&session_id)
        .map(|state| session_info_lines(app, state));
    let panel_height = lines
        .as_ref()
        .map(|lines| (lines.len() as u16).saturating_add(4))
        .unwrap_or(PANEL_MIN_HEIGHT)
        .max(PANEL_MIN_HEIGHT);
    let popup_area = fixed_centered_rect(area, PANEL_WIDTH, panel_height);
    frame.render_widget(Clear, popup_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(theme::overlay_border()))
        .style(Style::default().bg(theme::structural_bg(theme::tier_panel())))
        .title(Line::from(vec![Span::styled(
            " Session Info ",
            Style::default()
                .fg(theme::overlay_title())
                .add_modifier(Modifier::BOLD),
        )]))
        .padding(Padding::horizontal(1));

    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.height == 0 {
        return;
    }

    let Some(lines) = lines else {
        frame.render_widget(
            Paragraph::new("Session no longer available. Press Esc to close.")
                .style(Style::default().fg(theme::empty_state())),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        return;
    };

    // Reserve the last row for the hint strip and leave one blank separator
    // row above it.
    let content_rows = inner.height.saturating_sub(2) as usize;
    for (row_idx, line) in lines.iter().take(content_rows).enumerate() {
        let row_area = Rect::new(inner.x, inner.y + row_idx as u16, inner.width, 1);
        frame.render_widget(Paragraph::new(line.clone()), row_area);
    }

    let hint_area = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);
    let hint_line = Line::from(vec![Span::styled(
        "R: rate   G: label   Esc: close",
        Style::default().fg(theme::overlay_hint()),
    )]);
    frame.render_widget(
        Paragraph::new(hint_line)
            .style(Style::default().bg(theme::structural_bg(theme::tier_raised()))),
        hint_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::app_test_helpers::{seed_shaped_context, with_session_list};
    use ratatui::{Terminal, backend::TestBackend};
    use rsi_common::types::SessionProvider;

    /// The Session Info panel drawn for `session_id`: its `context` row
    /// between the panel's borders, and the whole drawing.
    fn drawn_context_row(app: &App, session_id: uuid::Uuid) -> (String, String) {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|frame| render_session_info_panel(frame, frame.area(), session_id, app))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        let row = rows
            .iter()
            .find_map(|row| row.find("context: ").map(|at| &row[at..]))
            .map(|row| row.trim_end().trim_end_matches('│').trim_end().to_string())
            .unwrap_or_default();
        (row, rows.join("\n"))
    }

    #[test]
    fn the_context_row_shows_a_seed_rows_peak_prompt_and_never_its_turns_sum() {
        let _pinned_theme = theme::pin_theme_state();
        let mut app = with_session_list(1);
        let session_id = app.filtered_session_order[0];
        let state = app.sessions.get_mut(&session_id).expect("the session");
        seed_shaped_context(&mut state.session, 412_000, Some(34_000));
        state.live_context_pct = None;
        let (row, text) = drawn_context_row(&app, session_id);
        assert_eq!(
            row, "context: peak 34k / 200k repository fallback",
            "{text}"
        );
        assert!(!text.contains("412k"), "the sum is drawn nowhere: {text}");

        let state = app.sessions.get_mut(&session_id).expect("the session");
        state.session.total_input_tokens = None;
        let (row, text) = drawn_context_row(&app, session_id);
        assert_eq!(row, "context: — / 200k repository fallback", "{text}");
        assert!(!text.contains("412k"), "the sum is drawn nowhere: {text}");

        let state = app.sessions.get_mut(&session_id).expect("the session");
        state.session.total_input_tokens = Some(1_800_000);
        state.session.provider = SessionProvider::Codex;
        let (row, text) = drawn_context_row(&app, session_id);
        assert_eq!(row, "context: — / 200k repository fallback", "{text}");
        assert!(!text.contains("412k"), "the sum is drawn nowhere: {text}");

        let state = app.sessions.get_mut(&session_id).expect("the session");
        state.session.provider = SessionProvider::Claude;
        state.session.total_input_tokens = Some(34_000);
        state.session.input_tokens = Some(80_000);
        state.live_context_pct = Some(40.0);
        let (row, text) = drawn_context_row(&app, session_id);
        assert_eq!(
            row, "context: 80k / 200k repository fallback",
            "a row with a percentage is as it was: {text}"
        );

        let state = app.sessions.get_mut(&session_id).expect("the session");
        state.session.resolved_context_budget = None;
        state.live_context_pct = None;
        let (row, text) = drawn_context_row(&app, session_id);
        assert_eq!(row, "context: n/a", "{text}");
    }
}
