//! Sandbox Diff view rendering: one scrolling column of wrapped rows.

use std::sync::atomic::Ordering;

use crate::ui::theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Padding, Paragraph, Wrap};
use rsi_tui_base::sandbox_diff::{RowKind, SandboxDiffView, ViewRow};

use super::fixed_centered_rect;

/// The keys of the view, drawn on its last row.
pub(crate) const HINT: &str = "j/k scroll  Tab command  y copy  r read again  Esc close";

fn style_of(kind: RowKind) -> Style {
    let plain = Style::default().fg(theme::text());
    match kind {
        RowKind::Heading => Style::default()
            .fg(theme::section_label_text())
            .add_modifier(Modifier::BOLD),
        RowKind::Text | RowKind::Command => plain,
        RowKind::Note => Style::default().fg(theme::warning_status()),
        RowKind::FileHeader => plain.add_modifier(Modifier::BOLD),
        RowKind::Hunk => Style::default().fg(theme::accent()),
        RowKind::Added => Style::default().fg(theme::status_completed()),
        RowKind::Removed => Style::default().fg(theme::error_status()),
        RowKind::SelectedCommand => plain
            .bg(theme::selected_row_bg())
            .add_modifier(Modifier::BOLD),
    }
}

fn line_of(row: ViewRow) -> Line<'static> {
    let style = style_of(row.kind);
    Line::from(Span::styled(row.text, style))
}

/// The first wrapped row of the row `index` at `width`, and how many wrapped
/// rows it has.
fn wrapped_rows_of(lines: &[Line<'static>], index: usize, width: u16) -> (usize, usize) {
    let wrapped = |lines: &[Line<'static>]| {
        Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .line_count(width)
    };
    (wrapped(&lines[..index]), wrapped(&lines[index..=index]))
}

pub(super) fn render_sandbox_diff(frame: &mut Frame, area: Rect, view: &mut SandboxDiffView) {
    let width = area.width.saturating_sub(4).min(140);
    let height = area.height.saturating_sub(2);
    let popup_area = fixed_centered_rect(area, width, height);
    frame.render_widget(Clear, popup_area);

    let id = view.request.session_id.to_string();
    let title = format!(" Sandbox Diff: session {} ", id.get(..8).unwrap_or(&id));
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
    if inner.height < 2 || inner.width == 0 {
        return;
    }

    let body = Rect {
        height: inner.height - 1,
        ..inner
    };
    let rows = view.rows();
    let selected = rows
        .iter()
        .position(|row| row.kind == RowKind::SelectedCommand);
    let lines: Vec<Line> = rows.into_iter().map(line_of).collect();
    let selected = selected
        .filter(|_| view.show_selected)
        .map(|index| wrapped_rows_of(&lines, index, body.width));
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = paragraph.line_count(body.width);
    let most = total.saturating_sub(usize::from(body.height));
    view.max_scroll.store(most, Ordering::Relaxed);
    let first = view.settle_scroll(most, usize::from(body.height), selected);
    frame.render_widget(
        paragraph.scroll((u16::try_from(first).unwrap_or(u16::MAX), 0)),
        body,
    );

    let last = (first + usize::from(body.height)).min(total);
    // The position stands first: on a narrow screen the row is cut at its end.
    let hint = format!("{}-{last}/{total}  {HINT}", first + 1);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default().fg(theme::overlay_hint()),
        ))),
        Rect {
            y: inner.y + inner.height - 1,
            height: 1,
            ..inner
        },
    );
}
