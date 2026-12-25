//! #5433 (#5430 K2): the kanban board of the Local Issues tab. Columns and
//! cards are exactly what `GetIssueBoard` returned; this only lays them out.

use crate::types::{
    IssueBoardLane, IssueWorkspaceDataKind, IssueWorkspaceLoadState, IssueWorkspaceState,
    issue_board_column_title, issue_board_count_text, issue_board_lane_cards,
    issue_board_lane_header, issue_board_over_wip, issue_board_page, issue_board_pipeline_text,
};
use crate::ui::issue_detail::priority_mark;
use crate::ui::navigator_layout::truncate_cells_with_ellipsis;
use crate::ui::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use rsi_common::issue_workspace::{IssueBoardCardV1, IssueBoardColumnV1};
use uuid::Uuid;

/// Narrowest column worth drawing; a narrower pane shows fewer columns,
/// always including the cursor's.
const MIN_COLUMN_WIDTH: u16 = 18;
/// Lines one card takes: its title line and its pipeline line.
const CARD_LINES: usize = 2;

pub const BOARD_KEY_HINT: &str =
    "h/l col · j/k card · H/L move · J/K order · D done · z lanes · w WIP · Enter open · v table";

/// The columns drawn in `width`: a window of the board around `current`.
#[must_use]
pub fn visible_board_columns(width: u16, current: IssueBoardColumnV1) -> Vec<IssueBoardColumnV1> {
    let all = IssueBoardColumnV1::ALL;
    let count = usize::from((width / MIN_COLUMN_WIDTH).max(1)).min(all.len());
    let at = all
        .iter()
        .position(|column| *column == current)
        .unwrap_or(0);
    let start = at.saturating_sub(count - 1).min(all.len() - count);
    all[start..start + count].to_vec()
}

fn card_lines(
    card: &IssueBoardCardV1,
    selected: bool,
    focused: bool,
    width: usize,
) -> [Line<'static>; CARD_LINES] {
    let (priority, priority_color) = priority_mark(card.priority);
    let number = format!("#{} ", card.display_number);
    let head_width = number.chars().count() + priority.chars().count() + 1;
    let title = truncate_cells_with_ellipsis(&card.title, width.saturating_sub(head_width));
    let row_style = if selected && focused {
        Style::default()
            .bg(theme::selected_row_bg())
            .add_modifier(Modifier::BOLD)
    } else if selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let marker = if selected { "▌" } else { " " };
    let pipeline = issue_board_pipeline_text(card);
    let pipeline = if pipeline.is_empty() {
        card.labels.join(", ")
    } else {
        pipeline
    };
    [
        Line::from(vec![
            Span::styled(marker, row_style.fg(theme::accent())),
            Span::styled(number, row_style.fg(theme::accent())),
            Span::styled(format!("{priority} "), row_style.fg(priority_color)),
            Span::styled(title, row_style.fg(theme::text())),
        ]),
        Line::from(vec![
            Span::styled(marker, row_style.fg(theme::accent())),
            Span::styled(
                truncate_cells_with_ellipsis(&pipeline, width.saturating_sub(1)),
                row_style.fg(theme::dim_metadata()),
            ),
        ]),
    ]
}

/// The lines of one column, scrolled so the selected card stays in `height`
/// lines. With lanes on, a dim header line starts each lane.
fn column_lines(
    cards: &[IssueBoardCardV1],
    lane: IssueBoardLane,
    selected: Option<Uuid>,
    focused: bool,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    if cards.is_empty() {
        return vec![Line::from(Span::styled(
            "No Issues",
            Style::default().fg(theme::dim_metadata()),
        ))];
    }
    let shown = issue_board_lane_cards(cards, lane);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_end = 0;
    let mut current_header: Option<String> = None;
    for card in shown {
        if let Some(header) = issue_board_lane_header(lane, card)
            && current_header.as_deref() != Some(header.as_str())
        {
            let in_lane = cards
                .iter()
                .filter(|other| issue_board_lane_header(lane, other).as_deref() == Some(&header))
                .count();
            lines.push(Line::from(Span::styled(
                truncate_cells_with_ellipsis(&format!("── {header} ({in_lane})"), width),
                Style::default()
                    .fg(theme::table_header_text())
                    .add_modifier(Modifier::BOLD),
            )));
            current_header = Some(header);
        }
        let is_selected = Some(card.issue_id) == selected;
        lines.extend(card_lines(card, is_selected, focused, width));
        if is_selected {
            selected_end = lines.len();
        }
    }
    let offset = selected_end.saturating_sub(height);
    lines.into_iter().skip(offset).take(height).collect()
}

fn load_text(state: &IssueWorkspaceState) -> String {
    let kind = IssueWorkspaceDataKind::Board;
    let label = match state.load_state(kind) {
        IssueWorkspaceLoadState::Loading => "Loading",
        IssueWorkspaceLoadState::Fresh => "Live",
        IssueWorkspaceLoadState::Stale => "Stale",
        IssueWorkspaceLoadState::Error => "Error",
        IssueWorkspaceLoadState::AccessDenied => "Access denied",
    };
    match state.data_error(kind) {
        Some(error) if state.load_state(kind) != IssueWorkspaceLoadState::Fresh => {
            format!("{label} · {error}")
        }
        _ => label.to_string(),
    }
}

pub fn render_issue_board(
    frame: &mut Frame,
    area: Rect,
    focused: bool,
    state: &mut IssueWorkspaceState,
) {
    let lane = state.local.board_lane;
    let lane_text = if lane == IssueBoardLane::None {
        String::new()
    } else {
        format!(" · Lanes: {}", lane.title())
    };
    let block =
        theme::panel_block(focused).title(format!(" Board [{}]{lane_text} ", load_text(state)));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    let notice = state.transient.board_notice.as_ref().map_or_else(
        || Line::from(""),
        |notice| {
            let color = if notice.error {
                theme::error_status()
            } else {
                theme::status_completed()
            };
            Line::from(Span::styled(
                notice.text.clone(),
                Style::default().fg(color),
            ))
        },
    );
    frame.render_widget(Paragraph::new(notice), rows[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            BOARD_KEY_HINT,
            Style::default().fg(theme::dim_metadata()),
        ))),
        rows[2],
    );
    let Some(board) = &state.transient.board else {
        let message = match state.load_state(IssueWorkspaceDataKind::Board) {
            IssueWorkspaceLoadState::Loading | IssueWorkspaceLoadState::Stale => {
                "Loading the board…"
            }
            _ => state
                .data_error(IssueWorkspaceDataKind::Board)
                .unwrap_or("Board unavailable — press r to retry"),
        };
        frame.render_widget(Paragraph::new(message), rows[1]);
        return;
    };
    let current = state.local.board.column();
    let columns = visible_board_columns(rows[1].width, current);
    let areas = Layout::horizontal(
        columns
            .iter()
            .map(|_| Constraint::Ratio(1, columns.len() as u32))
            .collect::<Vec<_>>(),
    )
    .split(rows[1]);
    let visible_cards = usize::from(rows[1].height.saturating_sub(2)) / CARD_LINES;
    state.transient.board_viewport_rows = visible_cards;
    for (column, column_area) in columns.iter().zip(areas.iter()) {
        let page = issue_board_page(board, *column);
        let total = page.map_or(0, |page| page.total);
        let cards = page.map_or(&[][..], |page| page.cards.as_slice());
        let is_current = *column == current;
        let limit = state.local.board_wip.get(column).copied();
        let over = issue_board_over_wip(limit, total);
        let title_style = if over {
            Style::default()
                .fg(theme::error_status())
                .add_modifier(Modifier::BOLD)
        } else if is_current {
            Style::default()
                .fg(theme::accent())
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(theme::table_header_text())
        };
        let more = if page.is_some_and(|page| page.next_cursor.is_some()) {
            "+"
        } else {
            ""
        };
        let count = issue_board_count_text(limit, total);
        let column_block = Block::default()
            .title(Span::styled(
                format!(" {} {count}{more} ", issue_board_column_title(*column)),
                title_style,
            ))
            .borders(Borders::ALL)
            .style(theme::root_style())
            .border_style(if over {
                Style::default().fg(theme::error_status())
            } else if is_current {
                Style::default().fg(theme::accent())
            } else {
                Style::default().fg(theme::dim_metadata())
            });
        let width = usize::from(column_area.width.saturating_sub(2));
        let selected = state.local.board.issue_id.filter(|_| is_current);
        let lines = column_lines(
            cards,
            lane,
            selected,
            focused,
            width,
            usize::from(column_area.height.saturating_sub(2)).max(CARD_LINES),
        );
        frame.render_widget(Paragraph::new(lines).block(column_block), *column_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use IssueBoardColumnV1::{Backlog, Blocked, Done, InProgress, Landing, Ready, Verifying};

    #[test]
    fn a_narrow_pane_shows_a_window_of_columns_around_the_cursor() {
        assert_eq!(
            visible_board_columns(200, Backlog),
            IssueBoardColumnV1::ALL.to_vec()
        );
        assert_eq!(
            visible_board_columns(54, Backlog),
            vec![Backlog, Ready, Blocked]
        );
        assert_eq!(
            visible_board_columns(54, InProgress),
            vec![Ready, Blocked, InProgress]
        );
        assert_eq!(
            visible_board_columns(54, Done),
            vec![Verifying, Landing, Done]
        );
        assert_eq!(visible_board_columns(10, Landing), vec![Landing]);
    }
}
