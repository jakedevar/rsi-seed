//! Notification browser rendering.

use crate::app::App;
use crate::types::{
    ModalGeometry, Notification, NotificationKind, NotificationPriority, OverlayState,
};
use crate::ui::{navigator_layout, theme};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};

use super::{apply_geometry_deltas, fixed_centered_rect};

/// Rows of the list one notice takes: metadata, message, and space before
/// the next one.
const CARD_ROWS: u16 = 3;

fn popup_rect(area: Rect, count: usize, geom: &ModalGeometry) -> Rect {
    popup_rect_for_rows(area, count.min(6) as u16 * CARD_ROWS, geom)
}

/// The pop-up for a list that wants `list_rows` rows.
fn popup_rect_for_rows(area: Rect, list_rows: u16, geom: &ModalGeometry) -> Rect {
    let height = list_rows
        .saturating_add(7)
        .max(10)
        .min(area.height.saturating_sub(2).max(5));
    let width = 78.min(area.width.saturating_sub(4).max(20));
    let base = fixed_centered_rect(area, width, height);
    apply_geometry_deltas(base, geom, area)
}

fn browser_block() -> Block<'static> {
    theme::overlay_block()
        .title(Line::from(Span::styled(
            " Notifications ",
            Style::default()
                .fg(theme::overlay_title())
                .add_modifier(Modifier::BOLD),
        )))
        .padding(Padding::horizontal(1))
}

/// Where the summary, the list and the hints draw inside the pop-up.
fn content_rect(popup: Rect) -> Rect {
    let inner = browser_block().inner(popup);
    Rect::new(
        inner.x.saturating_add(1),
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    )
}

fn icon(kind: NotificationKind) -> &'static str {
    match kind {
        NotificationKind::BugComplete
        | NotificationKind::OperationSuccess
        | NotificationKind::Connected => "✓",
        NotificationKind::BugFailed | NotificationKind::OperationFailed => "✗",
        NotificationKind::ConnectionFailed | NotificationKind::ConnectionLost => "⚡",
        NotificationKind::SessionLaunching | NotificationKind::SessionResuming => "…",
        NotificationKind::Info => "ℹ",
        NotificationKind::SessionStalled => "⏸",
        NotificationKind::SessionClassified => "⚖",
    }
}

fn age(notification: &Notification) -> String {
    let seconds = notification.created_at.elapsed().as_secs();
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

/// Every notice in the order the list shows them, newest first: the active
/// ones (`true`), then the history.
fn listed(app: &App) -> impl Iterator<Item = (&Notification, bool)> {
    app.notifications
        .iter()
        .rev()
        .map(|notice| (notice, true))
        .chain(
            app.notification_history
                .iter()
                .rev()
                .map(|notice| (notice, false)),
        )
}

/// The selected notice when one row cannot show it (a report, which has
/// several lines, or a one-line notice longer than its row), laid out to be
/// read whole: each line wrapped to the pop-up's width, and the pop-up as
/// tall as its rows need or the screen allows.
struct ReportView {
    popup: Rect,
    /// The notice's text, one string per row of the list.
    rows: Vec<String>,
    /// How many of `rows` the list has room for at once.
    shown: usize,
    /// How many notices listed before this one are drawn above it, at one
    /// message row each: as many as fit once its own rows have their place.
    before: usize,
    /// The notice's id.
    id: u64,
    /// How many notices listed before this one arrived while it was being
    /// read (`App::notice_being_read`). They take no room and are not drawn,
    /// so the pop-up and the rows of this notice stay where they were.
    held: usize,
    /// How many of those have since expired into the history below this
    /// notice (`NoticeBeingRead::below`). The pop-up does not grow for them:
    /// they are drawn after this notice only where it has rows left.
    below: usize,
}

/// The lines of a notice that one row of `width` cells cannot show: every
/// line of a report, or the one line of a notice wider than the row. `None`
/// for a one-line notice that fits, which keeps its one row.
fn lines_to_read_whole(message: &str, width: usize) -> Option<Vec<&str>> {
    if let Some(lines) = crate::ui::report_lines(message) {
        return Some(lines);
    }
    let line = message.lines().next()?;
    (navigator_layout::display_width(line) > width).then(|| vec![line])
}

impl ReportView {
    /// The scroll that puts the report's last row on the last row shown.
    fn max_scroll(&self) -> usize {
        self.rows.len() - self.shown
    }
}

/// A report's lines as rows of at most `width` cells. A line that fits stays
/// as it is; a longer one is wrapped at words and goes on two cells in, so a
/// continued line is told from the next line.
fn report_rows(lines: &[&str], width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in lines {
        if navigator_layout::display_width(line) <= width {
            rows.push((*line).to_owned());
            continue;
        }
        let wrapped = crate::ui::session::wrap_plain(line, width.saturating_sub(2).max(1));
        rows.extend(
            wrapped
                .into_iter()
                .enumerate()
                .map(|(row, text)| match row {
                    0 => text,
                    _ => format!("  {text}"),
                }),
        );
    }
    rows
}

fn report_view(
    area: Rect,
    app: &App,
    selected_index: usize,
    geom: &ModalGeometry,
) -> Option<ReportView> {
    let count = app.notifications.len() + app.notification_history.len();
    let selected = selected_index.min(count.checked_sub(1)?);
    let (notice, _) = listed(app).nth(selected)?;
    // The pop-up's width does not follow its height, so the width the plain
    // list would get is the width the notice wraps to.
    let text_width = content_rect(popup_rect(area, count, geom))
        .width
        .saturating_sub(4);
    let lines = lines_to_read_whole(&notice.message, usize::from(text_width))?;
    let rows = report_rows(&lines, usize::from(text_width));
    let read = app
        .notice_being_read
        .as_ref()
        .filter(|read| read.id == notice.id);
    let held = read.map_or(0, |read| read.newer.min(selected));
    let below = read.map_or(0, |read| read.below.min(count - 1 - selected));
    // The notice takes a metadata row, its text and a spacer; up to five
    // other notices keep their three rows each.
    let others = (count - 1 - held - below).min(5) as u16 * CARD_ROWS;
    let wanted = u16::try_from(rows.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .saturating_add(others);
    let popup = popup_rect_for_rows(area, wanted, geom);
    let body_height = content_rect(popup).height.saturating_sub(5);
    let shown = rows.len().min(usize::from(body_height.saturating_sub(1)));
    let rows_left = usize::from(body_height).saturating_sub(shown + 1);
    let before = (selected - held).min(rows_left / usize::from(CARD_ROWS));
    Some(ReportView {
        popup,
        rows,
        shown,
        before,
        id: notice.id,
        held,
        below,
    })
}

/// Keep the browser's scroll within the selected notice before it is drawn:
/// the key handler moves the scroll without knowing the pop-up's size. A
/// selected notice that fits its one row has nothing to scroll.
///
/// It also records for the notice queue which notice this draw shows on more
/// than one row (`App::notice_being_read`), with the newer notices counted so
/// far while that notice stays the selected one.
pub(super) fn settle_report_scroll(app: &mut App, area: Rect) {
    let OverlayState::NotificationBrowser {
        selected_index,
        scroll_offset,
    } = &app.overlay
    else {
        return;
    };
    let (selected_index, scroll_offset) = (*selected_index, *scroll_offset);
    let geom = app
        .modal_geometries
        .get("NotificationBrowser")
        .cloned()
        .unwrap_or_default();
    let view = report_view(area, app, selected_index, &geom);
    let max_scroll = view.as_ref().map_or(0, ReportView::max_scroll);
    app.notice_being_read = view.map(|view| crate::app::NoticeBeingRead {
        id: view.id,
        newer: view.held,
        below: view.below,
    });
    if scroll_offset <= max_scroll {
        return;
    }
    let OverlayState::NotificationBrowser { scroll_offset, .. } = &mut app.overlay else {
        return;
    };
    *scroll_offset = max_scroll;
}

/// The row background of one notice and the colour of its message.
fn card_colors(notice: &Notification, active: bool, selected_row: bool) -> (Style, Color) {
    let row_style = Style::default().bg(if selected_row {
        theme::surface2()
    } else {
        theme::overlay_bg()
    });
    let message_color = if !active {
        theme::subtext0()
    } else {
        match notice.priority {
            NotificationPriority::High => theme::red(),
            NotificationPriority::Medium => theme::text(),
            NotificationPriority::Low => theme::subtext0(),
        }
    };
    (row_style, message_color)
}

/// A notice's metadata row: the selection mark, its icon, ACTIVE or HISTORY,
/// its age and the session cue, then `note`.
fn render_meta_row(
    frame: &mut Frame,
    content: Rect,
    row_y: u16,
    (notice, active): (&Notification, bool),
    selected_row: bool,
    note: &str,
) {
    let (row_style, message_color) = card_colors(notice, active, selected_row);
    let status = if active { "ACTIVE" } else { "HISTORY" };
    let target = if notice.session_id.is_some() {
        "  ↗ session"
    } else {
        ""
    };
    let meta = Line::from(vec![
        Span::styled(
            if selected_row { "› " } else { "  " },
            Style::default().fg(theme::peach()),
        ),
        Span::styled(
            format!("{}  ", icon(notice.kind)),
            Style::default().fg(message_color),
        ),
        Span::styled(
            status,
            Style::default()
                .fg(theme::overlay_title())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  ·  {}{target}{note}", age(notice)),
            Style::default().fg(theme::subtext0()),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(meta).style(row_style),
        Rect::new(content.x, row_y, content.width, 1),
    );
}

/// A notice's message on one row, cut with `…` where it is longer.
fn render_one_row_message(
    frame: &mut Frame,
    content: Rect,
    row_y: u16,
    (notice, active): (&Notification, bool),
    selected_row: bool,
) {
    let (row_style, message_color) = card_colors(notice, active, selected_row);
    let message = notice.message.replace('\n', " ").replace('\r', " ");
    let message = navigator_layout::truncate_cells_with_ellipsis(
        &message,
        content.width.saturating_sub(4) as usize,
    );
    frame.render_widget(
        Paragraph::new(format!("    {message}")).style(row_style.fg(message_color)),
        Rect::new(content.x, row_y, content.width, 1),
    );
}

/// The list when one row cannot show the selected notice: the notices before
/// it that fit above it, then the notice itself, every row of it or as many
/// as fit from `scroll_offset` on, then the notices after it. Every notice
/// but the selected one keeps one message row.
fn render_report_list(
    frame: &mut Frame,
    content: Rect,
    (body_y, body_height): (u16, u16),
    app: &App,
    selected: usize,
    view: &ReportView,
    scroll_offset: usize,
) {
    if body_height < 2 {
        return;
    }
    let Some(report) = listed(app).nth(selected) else {
        return;
    };
    let scroll = scroll_offset.min(view.max_scroll());
    let position = if view.shown < view.rows.len() {
        format!(
            "  ·  rows {}-{} of {}",
            scroll + 1,
            scroll + view.shown,
            view.rows.len()
        )
    } else {
        String::new()
    };
    let earlier = listed(app)
        .skip(selected.saturating_sub(view.before))
        .take(view.before)
        .zip((body_y..).step_by(usize::from(CARD_ROWS)));
    for (notice, row_y) in earlier {
        render_meta_row(frame, content, row_y, notice, false, "");
        render_one_row_message(frame, content, row_y + 1, notice, false);
    }
    let meta_y = body_y + view.before as u16 * CARD_ROWS;
    render_meta_row(frame, content, meta_y, report, true, &position);
    let (row_style, message_color) = card_colors(report.0, report.1, true);
    let text_y = meta_y + 1;
    for (offset, row) in view.rows.iter().skip(scroll).take(view.shown).enumerate() {
        frame.render_widget(
            Paragraph::new(format!("    {row}")).style(row_style.fg(message_color)),
            Rect::new(content.x, text_y + offset as u16, content.width, 1),
        );
    }
    let bottom = body_y + body_height;
    let first_after = text_y + view.shown as u16 + 1;
    let cards = listed(app)
        .skip(selected + 1)
        .zip((first_after..bottom.saturating_sub(1)).step_by(usize::from(CARD_ROWS)));
    for (notice, row_y) in cards {
        render_meta_row(frame, content, row_y, notice, false, "");
        render_one_row_message(frame, content, row_y + 1, notice, false);
    }
}

/// What stands between two hints of a hint row.
const HINT_SEPARATOR: &str = "  ·  ";

/// One hint of a hint row: how much the operator needs it, and its words.
/// When the row has no room for every hint, the one with the lowest number is
/// left out first.
pub(super) type Hint = (u8, &'static str);

/// The second hint row, the keys of the pop-up's place and size. On a narrow
/// pop-up the move goes first and the reset last: the reset undoes the other
/// two and is the shortest.
const GEOMETRY_HINTS: [Hint; 3] = [
    (0, "Ctrl+Arrow move"),
    (1, "Ctrl+Shift+Arrow resize"),
    (2, "Ctrl+0 reset"),
];

/// The first hint row, for the selected notice: one whose rows `scrolls`, one
/// `linked` to a session or neither, and one that `is_active` and can be
/// dismissed. What a narrow pop-up leaves out, first to last: the words that
/// name no key (`No linked session`), the keys that select in every list of
/// the terminal, the clearing of all notices, the dismissal of this one, the
/// key that acts on this notice, and last the way out.
fn command_hints(scrolls: bool, linked: bool, is_active: bool) -> Vec<Hint> {
    let about_the_notice = match (scrolls, linked) {
        (true, _) => (4, "Ctrl-D/U scroll"),
        (false, true) => (4, "Enter open session"),
        (false, false) => (0, "No linked session"),
    };
    let mut hints = vec![(1, "j/k select"), about_the_notice];
    if is_active {
        hints.push((3, "x dismiss"));
    }
    hints.push((2, "N clear"));
    hints.push((5, "Esc close"));
    hints
}

/// The hints of one row as they are drawn in `width` cells: each hint whole or
/// not at all, in the order given. While the row is wider than `width`, the
/// hint the operator needs least is left out. A row that fits is every hint.
pub(super) fn hints_that_fit(hints: &[Hint], width: usize) -> String {
    let mut kept = hints.to_vec();
    loop {
        let row = kept
            .iter()
            .map(|(_, words)| *words)
            .collect::<Vec<_>>()
            .join(HINT_SEPARATOR);
        if navigator_layout::display_width(&row) <= width {
            return row;
        }
        let Some(least_needed) = (0..kept.len()).min_by_key(|index| kept[*index].0) else {
            return String::new();
        };
        kept.remove(least_needed);
    }
}

pub(super) fn render_notification_browser(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    selected_index: usize,
    scroll_offset: usize,
    geom: &ModalGeometry,
) {
    let active_count = app.notifications.len();
    let history_count = app.notification_history.len();
    let count = active_count + history_count;
    let report = report_view(area, app, selected_index, geom);
    let popup_area = report
        .as_ref()
        .map_or_else(|| popup_rect(area, count, geom), |view| view.popup);
    frame.render_widget(Clear, popup_area);

    let block = browser_block();
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let content = content_rect(popup_area);
    let summary = format!("{active_count} active  ·  {history_count} history  ·  newest first");
    let summary = match report.as_ref().map_or(0, |view| view.held) {
        0 => summary,
        held => format!("{summary}  ·  {held} newer above: k"),
    };
    frame.render_widget(
        Paragraph::new(summary).style(Style::default().fg(theme::subtext0())),
        Rect::new(content.x, content.y, content.width, 1),
    );

    let body_y = content.y.saturating_add(2);
    let body_height = content.height.saturating_sub(5);
    if count == 0 {
        frame.render_widget(
            Paragraph::new("All clear. New notifications will appear here.")
                .style(Style::default().fg(theme::subtext0())),
            Rect::new(content.x, body_y, content.width, body_height),
        );
    } else if let Some(view) = &report {
        render_report_list(
            frame,
            content,
            (body_y, body_height),
            app,
            selected_index.min(count - 1),
            view,
            scroll_offset,
        );
    } else if body_height >= 2 {
        let card_height = if body_height >= 3 { CARD_ROWS } else { 2 };
        let visible = (body_height / card_height).max(1) as usize;
        let selected = selected_index.min(count - 1);
        let start = selected.saturating_sub(visible - 1);

        for (offset, notice) in listed(app).skip(start).take(visible).enumerate() {
            let row_y = body_y + offset as u16 * card_height;
            let selected_row = start + offset == selected;
            render_meta_row(frame, content, row_y, notice, selected_row, "");
            render_one_row_message(frame, content, row_y + 1, notice, selected_row);
        }
    }

    if content.height >= 2 {
        let hints_y = content.y + content.height - 2;
        let selected_notice = listed(app).nth(selected_index).map(|(notice, _)| notice);
        let is_active = selected_index < active_count;
        let scrolls = report
            .as_ref()
            .is_some_and(|view| view.shown < view.rows.len());
        let linked = selected_notice.is_some_and(|notice| notice.session_id.is_some());
        let room = usize::from(content.width);
        frame.render_widget(
            Paragraph::new(hints_that_fit(
                &command_hints(scrolls, linked, is_active),
                room,
            ))
            .style(Style::default().fg(theme::overlay_hint())),
            Rect::new(content.x, hints_y, content.width, 1),
        );
        frame.render_widget(
            Paragraph::new(hints_that_fit(&GEOMETRY_HINTS, room))
                .style(Style::default().fg(theme::subtext0())),
            Rect::new(content.x, hints_y + 1, content.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{NotificationKind, NotificationPriority};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn popup_uses_prompt_geometry_rules() {
        let viewport = Rect::new(0, 0, 100, 30);
        let base = popup_rect(viewport, 2, &ModalGeometry::default());
        let moved = popup_rect(
            viewport,
            2,
            &ModalGeometry {
                dx: 4,
                dy: 2,
                dw: 6,
                dh: 4,
            },
        );
        assert_eq!(moved.x, base.x + 4);
        assert_eq!(moved.y, base.y + 2);
        assert_eq!(moved.width, base.width + 6);
        assert_eq!(moved.height, base.height + 4);
        assert_eq!(popup_rect(viewport, 2, &ModalGeometry::default()), base);
    }

    #[test]
    fn renders_newest_first_with_spaced_rows_and_session_cue() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Medium,
            "older notice".into(),
            Some(first),
        );
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Medium,
            "newer notice".into(),
            Some(second),
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                render_notification_browser(
                    frame,
                    frame.area(),
                    &app,
                    0,
                    0,
                    &ModalGeometry::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..30)
            .map(|y| (0..100).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        let newer_row = rows
            .iter()
            .position(|row| row.contains("newer notice"))
            .unwrap();
        let older_row = rows
            .iter()
            .position(|row| row.contains("older notice"))
            .unwrap();
        assert_eq!(older_row, newer_row + 3);
        assert!(rows[newer_row - 1].contains("↗ session"));
        assert!(rows.iter().any(|row| row.contains("Ctrl+Arrow move")));
    }

    /// The whole screen after one full draw of `app`, one string per row and
    /// one character per cell.
    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    /// What the pop-up shows inside its border and margins: one string per
    /// row, top to bottom, without the blank cells at its end.
    fn browser_text(rows: &[String]) -> Vec<String> {
        let width = rows[0].chars().count();
        let popup_width = 78.min(width - 4);
        let (top, title_at) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| Some((y, row.find(" Notifications ")?)))
            .expect("the pop-up's title");
        let left = rows[top][..title_at].chars().count() - 1;
        rows[top + 1..]
            .iter()
            .take_while(|row| row.chars().nth(left) == Some('│'))
            .map(|row| {
                let cells: String = row.chars().skip(left + 3).take(popup_width - 6).collect();
                cells.trim_end().to_owned()
            })
            .collect()
    }

    const LONG_ONE_LINE: &str = "Failed to copy the transcript of session 01eeaa21-3dee-5584-8a66-9e3a00ca2a3a \
         to /home/operator/exports/2026-12-25/transcript.md: no space left on device";

    #[tokio::test]
    async fn a_one_line_notice_and_a_long_one_keep_one_row_each_at_both_sizes() {
        // Both notices arrive while the list is open, so both are active.
        let mut app = app_with_the_list_open().await;
        app.notify_error(LONG_ONE_LINE);
        app.notify("saved");
        assert_eq!(selected_index(&app), 0);
        // The short notice is the selected one. The long one is not: it is cut
        // to its one row.
        for (width, height, message_cells, hint) in [
            (
                100u16,
                30u16,
                68usize,
                "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close",
            ),
            (
                80,
                24,
                66,
                "j/k select  ·  x dismiss  ·  N clear  ·  Esc close",
            ),
        ] {
            let kept: String = LONG_ONE_LINE.chars().take(message_cells - 1).collect();
            assert_eq!(
                browser_text(&frame(&mut app, (width, height))),
                [
                    "2 active  ·  0 history  ·  newest first".to_owned(),
                    String::new(),
                    "› ℹ  ACTIVE  ·  0s ago".to_owned(),
                    "    saved".to_owned(),
                    String::new(),
                    "  ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {kept}…"),
                    String::new(),
                    String::new(),
                    hint.to_owned(),
                    "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset".to_owned(),
                ],
                "{width}x{height}"
            );
        }
    }

    /// The two lines lane 10 added that are only ever notices.
    const ATTEMPT_RECORDED: &str = "Attempt recorded; delivery unknown (invocation 0123abcd). \
                                    Check the transcript before sending again.";
    const ANSWER_NOT_SENT: &str = "Answer not sent: this question was replaced by a newer one, \
                                   and the session has no open question now. The question was closed.";

    /// Raise the uncertain line as a continue does: about a session, at high
    /// priority, in the words the app builds.
    fn notify_attempt_recorded(app: &mut App) {
        let invocation: uuid::Uuid = "0123abcd-4567-89ef-0123-456789abcdef".parse().unwrap();
        let line = crate::app::turn_attempt_uncertain_line(Some(invocation));
        assert_eq!(line, ATTEMPT_RECORDED);
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::High,
            line,
            Some(uuid::Uuid::new_v4()),
        );
    }

    /// Raise the closed-question line as the question modal does: an error.
    fn notify_answer_not_sent(app: &mut App) {
        app.notify_error(ANSWER_NOT_SENT);
    }

    async fn press(app: &mut App, code: KeyCode) {
        crate::event::step_once(app, KeyEvent::new(code, KeyModifiers::NONE)).await;
    }

    /// Open the notification list with the key the top bar names.
    async fn open_the_list_with_the_named_key(app: &mut App) {
        assert_eq!(crate::ui::notification_list_key(), "Space n");
        press(app, KeyCode::Char(' ')).await;
        press(app, KeyCode::Char('n')).await;
        assert!(
            matches!(
                app.overlay,
                crate::types::OverlayState::NotificationBrowser {
                    selected_index: 0,
                    scroll_offset: 0,
                }
            ),
            "Space n opens the notification list on its newest notice"
        );
    }

    #[tokio::test]
    async fn a_line_cut_in_the_top_bar_is_read_whole_in_the_list_after_the_named_key() {
        type Raise = fn(&mut App);
        // The notice was raised before the list was opened. Opening the list
        // is a screen change, so the list shows the notice in its history.
        let cases: [(Raise, [&str; 2], [&str; 3]); 2] = [
            (
                notify_attempt_recorded,
                [
                    "Attempt recorded; delivery unknown (invocation … · Space n: more",
                    "Attempt recorded; delivery unknown (invocation 0123abcd). Check the… \
                     · Space n: more",
                ],
                [
                    "› ℹ  HISTORY  ·  0s ago  ↗ session",
                    "    Attempt recorded; delivery unknown (invocation 0123abcd). Check",
                    "      the transcript before sending again.",
                ],
            ),
            (
                notify_answer_not_sent,
                [
                    "Answer not sent: this question was replaced by … · Space n: more",
                    "Answer not sent: this question was replaced by a newer one, and the… \
                     · Space n: more",
                ],
                [
                    "› ✗  HISTORY  ·  0s ago",
                    "    Answer not sent: this question was replaced by a newer one, and",
                    "      the session has no open question now. The question was closed.",
                ],
            ),
        ];
        for (raise, top_bar, whole) in cases {
            for ((width, height), top_bar) in [(80u16, 24u16), (100, 30)].into_iter().zip(top_bar) {
                let mut app = crate::app::app_test_helpers::with_session_list(0);
                raise(&mut app);
                let rows = frame(&mut app, (width, height));
                assert_eq!(
                    rows[0].trim(),
                    format!("● 0 running  {top_bar}"),
                    "{width}x{height}"
                );

                open_the_list_with_the_named_key(&mut app).await;
                let list = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(
                    list[0], "0 active  ·  1 history  ·  newest first",
                    "{width}x{height}"
                );
                assert_eq!(
                    list[2..6],
                    [whole[0], whole[1], whole[2], ""],
                    "{width}x{height}"
                );
            }
        }
    }

    #[tokio::test]
    async fn of_two_long_notices_the_selected_one_is_whole_and_j_and_k_swap_them() {
        for (width, height, cut_attempt, cut_answer, hint_answer, hint_attempt) in [
            (
                100u16,
                30u16,
                "    Attempt recorded; delivery unknown (invocation 0123abcd). Check the…",
                "    Answer not sent: this question was replaced by a newer one, and the…",
                "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close",
                "Enter open session  ·  x dismiss  ·  N clear  ·  Esc close",
            ),
            (
                80,
                24,
                "    Attempt recorded; delivery unknown (invocation 0123abcd). Check t…",
                "    Answer not sent: this question was replaced by a newer one, and t…",
                "j/k select  ·  x dismiss  ·  N clear  ·  Esc close",
                "Enter open session  ·  x dismiss  ·  N clear  ·  Esc close",
            ),
        ] {
            // Both notices arrive while the list is open, so both are active
            // and `x` is offered.
            let mut app = app_with_the_list_open().await;
            notify_attempt_recorded(&mut app);
            notify_answer_not_sent(&mut app);
            // Newest first: the answer line is selected when the list opens.
            let answer_selected = [
                "2 active  ·  0 history  ·  newest first",
                "",
                "› ✗  ACTIVE  ·  0s ago",
                "    Answer not sent: this question was replaced by a newer one, and",
                "      the session has no open question now. The question was closed.",
                "",
                "  ℹ  ACTIVE  ·  0s ago  ↗ session",
                cut_attempt,
                "",
                "",
                hint_answer,
                "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset",
            ];
            let attempt_selected = [
                "2 active  ·  0 history  ·  newest first",
                "",
                "  ✗  ACTIVE  ·  0s ago",
                cut_answer,
                "",
                "› ℹ  ACTIVE  ·  0s ago  ↗ session",
                "    Attempt recorded; delivery unknown (invocation 0123abcd). Check",
                "      the transcript before sending again.",
                "",
                "",
                hint_attempt,
                "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset",
            ];
            assert_eq!(selected_index(&app), 0);
            assert_eq!(
                browser_text(&frame(&mut app, (width, height))),
                answer_selected,
                "{width}x{height}, opened"
            );
            press(&mut app, KeyCode::Char('j')).await;
            assert_eq!(
                browser_text(&frame(&mut app, (width, height))),
                attempt_selected,
                "{width}x{height}, after j"
            );
            press(&mut app, KeyCode::Char('k')).await;
            assert_eq!(
                browser_text(&frame(&mut app, (width, height))),
                answer_selected,
                "{width}x{height}, after k"
            );
        }
    }

    /// A screen row of the list by what the list shows on it.
    fn screen_row_of(rows: &[String], text: &str) -> usize {
        rows.iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("{text:?} is on no row: {rows:#?}"))
    }

    fn selected_index(app: &App) -> usize {
        match app.overlay {
            crate::types::OverlayState::NotificationBrowser { selected_index, .. } => {
                selected_index
            }
            _ => panic!("the notification list is open"),
        }
    }

    #[tokio::test]
    async fn a_newer_notice_leaves_a_long_notice_being_read_selected_and_its_rows_in_place() {
        type Raise = fn(&mut App);
        let cases: [(Raise, [&str; 3], &str); 2] = [
            (
                notify_attempt_recorded,
                [
                    "› ℹ  ACTIVE  ·  0s ago  ↗ session",
                    "    Attempt recorded; delivery unknown (invocation 0123abcd). Check",
                    "      the transcript before sending again.",
                ],
                "  ℹ  ACTIVE  ·  0s ago  ↗ session",
            ),
            (
                notify_answer_not_sent,
                [
                    "› ✗  ACTIVE  ·  0s ago",
                    "    Answer not sent: this question was replaced by a newer one, and",
                    "      the session has no open question now. The question was closed.",
                ],
                "  ✗  ACTIVE  ·  0s ago",
            ),
        ];
        for (raise, whole, unselected) in cases {
            for (width, height) in [(80u16, 24u16), (100, 30)] {
                // The long notice arrives while the list is open and is read
                // there.
                let mut app = app_with_the_list_open().await;
                raise(&mut app);
                assert_eq!(selected_index(&app), 0);
                let before = frame(&mut app, (width, height));
                let list = browser_text(&before);
                assert_eq!(list[0], "1 active  ·  0 history  ·  newest first");
                assert_eq!(list[2..5], whole, "{width}x{height}");
                let at = screen_row_of(&before, whole[0]);

                app.notify_success("copied");
                let after = frame(&mut app, (width, height));
                assert_eq!(selected_index(&app), 1);
                assert_eq!(
                    after[at..at + 3],
                    before[at..at + 3],
                    "{width}x{height}: the screen rows of the notice being read"
                );
                let list_after = browser_text(&after);
                assert_eq!(
                    list_after[0],
                    "2 active  ·  0 history  ·  newest first  ·  1 newer above: k"
                );
                assert_eq!(
                    list_after[1..],
                    list[1..],
                    "{width}x{height}: nothing below the first row of the list moved"
                );

                app.notify("saved");
                let after = frame(&mut app, (width, height));
                assert_eq!(selected_index(&app), 2);
                assert_eq!(after[at..at + 3], before[at..at + 3], "{width}x{height}");
                let list_after = browser_text(&after);
                assert_eq!(
                    list_after[0],
                    "3 active  ·  0 history  ·  newest first  ·  2 newer above: k"
                );
                assert_eq!(list_after[1..], list[1..], "{width}x{height}");

                press(&mut app, KeyCode::Char('k')).await;
                let list_up = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(selected_index(&app), 1);
                assert_eq!(list_up[0], "3 active  ·  0 history  ·  newest first");
                assert_eq!(
                    list_up[2..10],
                    [
                        "  ℹ  ACTIVE  ·  0s ago",
                        "    saved",
                        "",
                        "› ✓  ACTIVE  ·  0s ago",
                        "    copied",
                        "",
                        unselected,
                        list_up[9].as_str(),
                    ],
                    "{width}x{height}, after k"
                );
                assert!(
                    list_up[9].starts_with(&whole[1][..40]) && list_up[9].ends_with('…'),
                    "{width}x{height}: the long notice keeps one row while another is selected: {:?}",
                    list_up[9]
                );

                press(&mut app, KeyCode::Char('j')).await;
                let list_back = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(selected_index(&app), 2);
                assert_eq!(list_back[0], "3 active  ·  0 history  ·  newest first");
                assert_eq!(
                    list_back[2..11],
                    [
                        "  ℹ  ACTIVE  ·  0s ago",
                        "    saved",
                        "",
                        "  ✓  ACTIVE  ·  0s ago",
                        "    copied",
                        "",
                        whole[0],
                        whole[1],
                        whole[2],
                    ],
                    "{width}x{height}, after j"
                );

                press(&mut app, KeyCode::Char('k')).await;
                frame(&mut app, (width, height));
                app.notify_error("Failed to list ~/.claude/skills: closed");
                let list_shifted = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(selected_index(&app), 1);
                assert_eq!(list_shifted[0], "4 active  ·  0 history  ·  newest first");
                assert_eq!(
                    list_shifted[2..7],
                    [
                        "  ✗  ACTIVE  ·  0s ago",
                        "    Failed to list ~/.claude/skills: closed",
                        "",
                        "› ℹ  ACTIVE  ·  0s ago",
                        "    saved",
                    ],
                    "{width}x{height}, a short notice selected"
                );
            }
        }
    }

    const RENAME_NOT_STORED: &str = "Rename failed: Protocol error: the daemon's answer does not say \
                                     whether the title was stored (no ok field)";

    /// The selected notice as the list shows it: its rows below the row with
    /// the selection mark, up to the next empty row, as one line.
    fn selected_text(list: &[String]) -> String {
        let meta = list
            .iter()
            .position(|row| row.starts_with("› "))
            .expect("a selected notice");
        list[meta + 1..]
            .iter()
            .take_while(|row| !row.is_empty())
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[tokio::test]
    async fn two_long_notices_of_one_kind_within_the_window_are_both_in_the_list() {
        let session = uuid::Uuid::new_v4();
        let attempt = |invocation: &str| {
            let invocation: uuid::Uuid = invocation.parse().unwrap();
            crate::app::turn_attempt_uncertain_line(Some(invocation))
        };
        let cases = [
            (
                NotificationKind::OperationFailed,
                None,
                ANSWER_NOT_SENT.to_owned(),
                RENAME_NOT_STORED.to_owned(),
            ),
            (
                NotificationKind::Info,
                Some(session),
                attempt("0123abcd-4567-89ef-0123-456789abcdef"),
                attempt("89abcdef-4567-89ef-0123-456789abcdef"),
            ),
        ];
        for (kind, session, first, second) in cases {
            for (width, height) in [(80u16, 24u16), (100, 30)] {
                let mut app = crate::app::app_test_helpers::with_session_list(0);
                let one_instant = std::time::Instant::now();
                let raise = |app: &mut App, text: &str| {
                    app.push_notification_at(
                        one_instant,
                        kind,
                        NotificationPriority::High,
                        text.to_owned(),
                        session,
                    );
                };

                raise(&mut app, "first short notice");
                raise(&mut app, "second short notice");
                assert_eq!(
                    crate::app::app_test_helpers::notification_texts(&app),
                    ["(2) second short notice"]
                );
                app.notifications.clear();

                raise(&mut app, &first);
                let bar = frame(&mut app, (width, height));
                assert!(
                    bar[0].contains(&first[..40])
                        && bar[0].trim_end().ends_with("… · Space n: more"),
                    "{width}x{height}: the top bar cut the first notice and names the key: {:?}",
                    bar[0]
                );
                let at_the_first = app.notifications[0].created_at;
                app.push_notification_at(
                    at_the_first,
                    kind,
                    NotificationPriority::High,
                    second.clone(),
                    session,
                );
                assert_eq!(
                    crate::app::app_test_helpers::notification_texts(&app),
                    [first.as_str(), second.as_str()]
                );
                // The operator sees the second notice in the top bar too.
                frame(&mut app, (width, height));

                // Opening the list is a screen change: both notices were
                // raised before it, so the list shows both in its history.
                open_the_list_with_the_named_key(&mut app).await;
                let list = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(list[0], "0 active  ·  2 history  ·  newest first");
                assert_eq!(selected_text(&list), second, "{width}x{height}: {list:#?}");
                assert!(
                    list.iter().any(|row| row.trim_start().starts_with(&first[..40])
                        && row.ends_with('…')),
                    "{width}x{height}: the first notice has its row in the list: {list:#?}"
                );

                press(&mut app, KeyCode::Char('j')).await;
                let list = browser_text(&frame(&mut app, (width, height)));
                assert_eq!(selected_text(&list), first, "{width}x{height}: {list:#?}");
            }
        }
    }

    /// 50 cells: within the 51 a notice may have and still be replaced, and
    /// more than a bar of 60 columns has for a notice (44).
    const CUT_AT_60_COLUMNS: &str = "Copied the session's sandbox path to the clipboard";
    const NEXT_OF_ITS_KIND: &str = "Copied the session id";

    /// Raise the next notice of the kind of `CUT_AT_60_COLUMNS`, which must
    /// be the newest one, at that one's own instant: inside the window.
    fn raise_the_next_within_the_window(app: &mut App) {
        let first = app.notifications.back().expect("the first notice");
        assert_eq!(first.message, CUT_AT_60_COLUMNS);
        let at_the_first = first.created_at;
        app.push_notification_at(
            at_the_first,
            NotificationKind::Info,
            NotificationPriority::Medium,
            NEXT_OF_ITS_KIND.to_owned(),
            None,
        );
    }

    #[tokio::test]
    async fn a_notice_the_narrow_bar_cut_is_not_replaced_and_at_80_columns_it_is_as_before() {
        use crate::app::app_test_helpers::notification_texts;
        assert_eq!(
            crate::ui::navigator_layout::display_width(CUT_AT_60_COLUMNS),
            50
        );
        let replaced = [format!("(2) {NEXT_OF_ITS_KIND}")];

        // Before any bar was drawn the rule is the one of the text alone.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        assert_eq!(app.notice_room_in_the_bar.get(), u16::MAX);
        app.notify(CUT_AT_60_COLUMNS);
        raise_the_next_within_the_window(&mut app);
        assert_eq!(notification_texts(&app), replaced, "before any draw");

        // A bar of 60 columns cuts the notice: the next of its kind leaves it.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify(CUT_AT_60_COLUMNS);
        let bar = frame(&mut app, (60, 24));
        assert_eq!(
            bar[0].trim(),
            "● 0 running  Copied the session's sandbo… · Space n: more",
            "60 columns"
        );
        assert_eq!(app.notice_room_in_the_bar.get(), 44, "60 columns");
        raise_the_next_within_the_window(&mut app);
        assert_eq!(
            notification_texts(&app),
            [CUT_AT_60_COLUMNS, NEXT_OF_ITS_KIND],
            "60 columns: the notice that was cut is still there"
        );
        let bar = frame(&mut app, (60, 24));
        assert!(
            bar[0].contains(NEXT_OF_ITS_KIND),
            "60 columns: the bar shows the newer notice: {:?}",
            bar[0]
        );
        // Both are in the list. Opening it is a screen change, so it shows
        // them in its history; it is drawn at 100x30, where a row holds each.
        open_the_list_with_the_named_key(&mut app).await;
        let list = browser_text(&frame(&mut app, (100, 30)));
        assert_eq!(list[0], "0 active  ·  2 history  ·  newest first");
        assert_eq!(selected_text(&list), NEXT_OF_ITS_KIND, "{list:#?}");
        assert!(
            list.iter().any(|row| row.trim_start() == CUT_AT_60_COLUMNS),
            "the notice the bar cut has its row in the list, whole: {list:#?}"
        );

        // A bar of 80 columns shows the notice whole: replaced, as before.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify(CUT_AT_60_COLUMNS);
        let bar = frame(&mut app, (80, 24));
        assert_eq!(
            bar[0].trim(),
            format!("● 0 running  {CUT_AT_60_COLUMNS}"),
            "80 columns"
        );
        assert_eq!(app.notice_room_in_the_bar.get(), 64, "80 columns");
        raise_the_next_within_the_window(&mut app);
        assert_eq!(notification_texts(&app), replaced, "80 columns");
        let bar = frame(&mut app, (80, 24));
        assert!(
            bar[0].contains(replaced[0].as_str()),
            "80 columns: the bar counts the two: {:?}",
            bar[0]
        );

        // After a resize the rule is the one of the bar that was drawn last.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        frame(&mut app, (60, 24));
        assert_eq!(
            app.notice_room_in_the_bar.get(),
            44,
            "60 columns, no notice"
        );
        frame(&mut app, (100, 30));
        assert_eq!(app.notice_room_in_the_bar.get(), 84, "100 columns");
        app.notify(CUT_AT_60_COLUMNS);
        raise_the_next_within_the_window(&mut app);
        assert_eq!(notification_texts(&app), replaced, "from 60 to 100 columns");

        // And the other way: drawn last at 60 columns, the notice is kept.
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        frame(&mut app, (100, 30));
        frame(&mut app, (60, 24));
        app.notify(CUT_AT_60_COLUMNS);
        raise_the_next_within_the_window(&mut app);
        assert_eq!(
            notification_texts(&app),
            [CUT_AT_60_COLUMNS, NEXT_OF_ITS_KIND],
            "from 100 to 60 columns"
        );
    }

    #[tokio::test]
    async fn the_list_at_60_columns_has_both_notices_the_narrow_bar_kept_and_the_selected_one_whole()
     {
        use crate::app::app_test_helpers::notification_texts;
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.notify(CUT_AT_60_COLUMNS);
        frame(&mut app, (60, 24));
        raise_the_next_within_the_window(&mut app);
        assert_eq!(
            notification_texts(&app),
            [CUT_AT_60_COLUMNS, NEXT_OF_ITS_KIND],
            "the bar of 60 columns kept both"
        );
        frame(&mut app, (60, 24));

        // The list opens on the newer notice. A row of the list holds 46
        // cells of a notice at 60 columns, so the older one is cut on its row.
        open_the_list_with_the_named_key(&mut app).await;
        let list = browser_text(&frame(&mut app, (60, 24)));
        assert_eq!(
            list[..8],
            [
                "0 active  ·  2 history  ·  newest first",
                "",
                "› ℹ  HISTORY  ·  0s ago",
                "    Copied the session id",
                "",
                "  ℹ  HISTORY  ·  0s ago",
                "    Copied the session's sandbox path to the clip…",
                "",
            ],
            "{list:#?}"
        );
        assert_eq!(selected_text(&list), NEXT_OF_ITS_KIND);

        // Selected, the older one is whole on two rows, and the newer one
        // keeps its row above it.
        press(&mut app, KeyCode::Char('j')).await;
        let list = browser_text(&frame(&mut app, (60, 24)));
        assert_eq!(
            list[..9],
            [
                "0 active  ·  2 history  ·  newest first",
                "",
                "  ℹ  HISTORY  ·  0s ago",
                "    Copied the session id",
                "",
                "› ℹ  HISTORY  ·  0s ago",
                "    Copied the session's sandbox path to the",
                "      clipboard",
                "",
            ],
            "{list:#?}"
        );
        assert_eq!(selected_text(&list), CUT_AT_60_COLUMNS);

        // The pop-up has 50 cells for a row of key hints: each row shows the
        // hints that fit there whole, the way out among them.
        assert_eq!(
            list[list.len() - 2..],
            [
                "j/k select  ·  N clear  ·  Esc close",
                "Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset",
            ],
            "{list:#?}"
        );
    }

    /// The two hint rows of the list as drawn at 60, 80 and 120 columns, for
    /// one notice raised by `raise`: `active` when it arrives while the list
    /// is open, in the history when the list is opened after it.
    async fn hint_rows_at_three_widths(raise: fn(&mut App), active: bool) -> [[String; 2]; 3] {
        let mut app = if active {
            app_with_the_list_open().await
        } else {
            crate::app::app_test_helpers::with_session_list(0)
        };
        raise(&mut app);
        if !active {
            frame(&mut app, (120, 24));
            open_the_list_with_the_named_key(&mut app).await;
        }
        [60u16, 80, 120].map(|width| {
            let list = browser_text(&frame(&mut app, (width, 24)));
            println!("{}", list.join("\n"));
            let state = if active { "ACTIVE" } else { "HISTORY" };
            assert!(
                list[2].starts_with(&format!("› ℹ  {state}  ·  ")),
                "the one notice is selected, {state}: {list:#?}"
            );
            [list[list.len() - 2].clone(), list[list.len() - 1].clone()]
        })
    }

    fn raise_one_about_a_session(app: &mut App) {
        app.push_notification(
            NotificationKind::Info,
            NotificationPriority::Medium,
            "about a session".into(),
            Some(uuid::Uuid::new_v4()),
        );
    }

    fn raise_one_about_no_session(app: &mut App) {
        app.notify("about no session");
    }

    /// 400 words of four cells: more rows than the list has at any of the
    /// three sizes, so its rows scroll as a report's do.
    fn raise_one_whose_rows_scroll(app: &mut App) {
        let words: Vec<String> = (1..=400).map(|n| format!("w{n:03}")).collect();
        app.notify(words.join(" "));
    }

    #[tokio::test]
    async fn the_hint_rows_leave_out_whole_hints_at_60_80_and_120_columns() {
        const MOVE_RESIZE_RESET: &str =
            "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset";
        const RESIZE_RESET: &str = "Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset";
        type Raise = fn(&mut App);
        // For each notice: the first hint row at 60, 80 and 120 columns, where
        // the pop-up has 50, 70 and 72 cells for it.
        let cases: [(&str, Raise, bool, [&str; 3]); 6] = [
            (
                "linked, active",
                raise_one_about_a_session,
                true,
                [
                    "Enter open session  ·  x dismiss  ·  Esc close",
                    "Enter open session  ·  x dismiss  ·  N clear  ·  Esc close",
                    "Enter open session  ·  x dismiss  ·  N clear  ·  Esc close",
                ],
            ),
            (
                "linked, history",
                raise_one_about_a_session,
                false,
                [
                    "Enter open session  ·  N clear  ·  Esc close",
                    "j/k select  ·  Enter open session  ·  N clear  ·  Esc close",
                    "j/k select  ·  Enter open session  ·  N clear  ·  Esc close",
                ],
            ),
            (
                "not linked, active",
                raise_one_about_no_session,
                true,
                [
                    "j/k select  ·  x dismiss  ·  N clear  ·  Esc close",
                    "j/k select  ·  x dismiss  ·  N clear  ·  Esc close",
                    "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close",
                ],
            ),
            (
                "not linked, history",
                raise_one_about_no_session,
                false,
                [
                    "j/k select  ·  N clear  ·  Esc close",
                    "j/k select  ·  No linked session  ·  N clear  ·  Esc close",
                    "j/k select  ·  No linked session  ·  N clear  ·  Esc close",
                ],
            ),
            (
                "rows that scroll, active",
                raise_one_whose_rows_scroll,
                true,
                [
                    "Ctrl-D/U scroll  ·  x dismiss  ·  Esc close",
                    "j/k select  ·  Ctrl-D/U scroll  ·  x dismiss  ·  N clear  ·  Esc close",
                    "j/k select  ·  Ctrl-D/U scroll  ·  x dismiss  ·  N clear  ·  Esc close",
                ],
            ),
            (
                "rows that scroll, history",
                raise_one_whose_rows_scroll,
                false,
                [
                    "Ctrl-D/U scroll  ·  N clear  ·  Esc close",
                    "j/k select  ·  Ctrl-D/U scroll  ·  N clear  ·  Esc close",
                    "j/k select  ·  Ctrl-D/U scroll  ·  N clear  ·  Esc close",
                ],
            ),
        ];
        for (name, raise, active, first_rows) in cases {
            let drawn = hint_rows_at_three_widths(raise, active).await;
            let expected = [
                [first_rows[0], RESIZE_RESET],
                [first_rows[1], MOVE_RESIZE_RESET],
                [first_rows[2], MOVE_RESIZE_RESET],
            ];
            assert_eq!(drawn, expected, "{name}, at 60, 80 and 120 columns");
        }
    }

    #[test]
    fn at_every_width_each_hint_is_whole_and_the_way_out_is_the_last_to_go() {
        let mut rows = vec![GEOMETRY_HINTS.to_vec()];
        for scrolls in [false, true] {
            for linked in [false, true] {
                for is_active in [false, true] {
                    rows.push(command_hints(scrolls, linked, is_active));
                }
            }
        }
        for hints in &rows {
            let whole: Vec<&str> = hints.iter().map(|(_, words)| *words).collect();
            let every_hint = whole.join(HINT_SEPARATOR);
            let last_to_go = hints
                .iter()
                .max_by_key(|(needed, _)| *needed)
                .expect("a row has hints")
                .1;
            for width in 0..=80usize {
                let row = hints_that_fit(hints, width);
                assert!(
                    navigator_layout::display_width(&row) <= width,
                    "{row:?} fits {width} cells"
                );
                let shown: Vec<&str> = row
                    .split(HINT_SEPARATOR)
                    .filter(|hint| !hint.is_empty())
                    .collect();
                assert!(
                    shown.iter().all(|hint| whole.contains(hint)),
                    "{row:?} at {width} cells holds whole hints of {whole:?} only"
                );
                assert_eq!(
                    shown.contains(&last_to_go),
                    width >= last_to_go.len(),
                    "{last_to_go:?} is in {row:?} at {width} cells exactly when it fits"
                );
                assert_eq!(
                    row == every_hint,
                    width >= navigator_layout::display_width(&every_hint),
                    "a row that fits {width} cells is every hint: {row:?}"
                );
            }
        }
        // The narrowest pop-up, 20 columns, has 14 cells for a row.
        assert_eq!(
            hints_that_fit(&command_hints(false, true, true), 14),
            "Esc close"
        );
        assert_eq!(hints_that_fit(&GEOMETRY_HINTS, 14), "Ctrl+0 reset");
    }

    #[tokio::test]
    async fn a_selected_notice_of_exactly_its_row_keeps_one_row_and_one_cell_more_wraps() {
        // 100x30: a row of the list holds 68 cells of a notice.
        let exact = format!("{}xyz", "abcd ".repeat(13));
        assert_eq!(exact.chars().count(), 68);
        let mut app = app_with_the_list_open().await;
        app.notify(exact.clone());
        let list = browser_text(&frame(&mut app, (100, 30)));
        assert_eq!(
            list[2..5],
            [
                "› ℹ  ACTIVE  ·  0s ago".to_owned(),
                format!("    {exact}"),
                String::new()
            ]
        );

        let mut app = app_with_the_list_open().await;
        app.notify(format!("{exact}!"));
        let list = browser_text(&frame(&mut app, (100, 30)));
        assert_eq!(
            list[2..6],
            [
                "› ℹ  ACTIVE  ·  0s ago".to_owned(),
                format!("    {}", "abcd ".repeat(13).trim_end()),
                "      xyz!".to_owned(),
                String::new(),
            ]
        );
    }

    #[tokio::test]
    async fn a_one_line_notice_taller_than_the_list_scrolls_like_a_report() {
        // 260 words of four cells: 13 to a row of 64 cells, so 20 rows.
        let words: Vec<String> = (1..=260).map(|n| format!("w{n:03}")).collect();
        let row = |first: usize| words[first - 1..first + 12].join(" ");
        let mut app = app_with_the_list_open().await;
        app.notify_error(words.join(" "));
        // 80x24: the list has 15 rows, one for the metadata and 14 for text.
        let list = browser_text(&frame(&mut app, (80, 24)));
        assert_eq!(list[2], "› ✗  ACTIVE  ·  0s ago  ·  rows 1-14 of 20");
        assert_eq!(list[3], format!("    {}", row(1)));
        assert_eq!(list[16], format!("      {}", row(170)));
        assert_eq!(
            list[18],
            "j/k select  ·  Ctrl-D/U scroll  ·  x dismiss  ·  N clear  ·  Esc close"
        );

        // A scroll far past the end, as the keys can leave it.
        app.overlay = crate::types::OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 400,
        };
        let list = browser_text(&frame(&mut app, (80, 24)));
        assert_eq!(list[2], "› ✗  ACTIVE  ·  0s ago  ·  rows 7-20 of 20");
        assert_eq!(list[3], format!("      {}", row(79)));
        assert_eq!(list[16], format!("      {}", row(248)));
    }

    #[tokio::test]
    async fn a_selected_report_keeps_the_notice_before_it_on_one_row_above_it() {
        // The report arrives while the list is open, then a newer notice,
        // which the list holds back while the report is selected. `k` goes up
        // to it and `j` comes back: the list is laid out anew with it above.
        let mut app = app_with_the_list_open().await;
        app.notify_error(REPORT);
        app.notify("saved");
        press(&mut app, KeyCode::Char('k')).await;
        frame(&mut app, (100, 30));
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(selected_index(&app), 1);
        assert_eq!(
            browser_text(&frame(&mut app, (100, 30))),
            [
                "2 active  ·  0 history  ·  newest first",
                "",
                "  ℹ  ACTIVE  ·  0s ago",
                "    saved",
                "",
                "› ✗  ACTIVE  ·  0s ago",
                "    Emergency stop NOT confirmed: timed out",
                "    Process exits: 1 alive, 0 unknown, 0 clear of 1 target",
                "    session 22222222 alive: still running",
                "",
                "",
                "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close",
                "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset",
            ]
        );
    }

    const REPORT: &str = "Emergency stop NOT confirmed: timed out\n\
                          Process exits: 1 alive, 0 unknown, 0 clear of 1 target\n\
                          session 22222222 alive: still running";

    #[tokio::test]
    async fn a_selected_report_shows_every_line_and_the_notice_after_it_keeps_one_row() {
        let mut app = app_with_the_list_open().await;
        app.notify("saved");
        app.notify_error(REPORT);
        assert_eq!(selected_index(&app), 0);
        assert_eq!(
            browser_text(&frame(&mut app, (100, 30))),
            [
                "2 active  ·  0 history  ·  newest first",
                "",
                "› ✗  ACTIVE  ·  0s ago",
                "    Emergency stop NOT confirmed: timed out",
                "    Process exits: 1 alive, 0 unknown, 0 clear of 1 target",
                "    session 22222222 alive: still running",
                "",
                "  ℹ  ACTIVE  ·  0s ago",
                "    saved",
                "",
                "",
                "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close",
                "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset",
            ]
        );
    }

    #[tokio::test]
    async fn a_report_that_is_not_selected_keeps_one_row_like_any_notice() {
        let mut app = app_with_the_list_open().await;
        app.notify("saved");
        app.notify_error(REPORT);
        press(&mut app, KeyCode::Char('j')).await;
        assert_eq!(selected_index(&app), 1);
        let kept: String = REPORT.replace('\n', " ").chars().take(67).collect();
        assert_eq!(
            browser_text(&frame(&mut app, (100, 30))),
            [
                "2 active  ·  0 history  ·  newest first".to_owned(),
                String::new(),
                "  ✗  ACTIVE  ·  0s ago".to_owned(),
                format!("    {kept}…"),
                String::new(),
                "› ℹ  ACTIVE  ·  0s ago".to_owned(),
                "    saved".to_owned(),
                String::new(),
                String::new(),
                "j/k select  ·  No linked session  ·  x dismiss  ·  N clear  ·  Esc close"
                    .to_owned(),
                "Ctrl+Arrow move  ·  Ctrl+Shift+Arrow resize  ·  Ctrl+0 reset".to_owned(),
            ]
        );
    }

    #[test]
    fn a_report_line_wraps_at_words_and_a_long_word_is_broken_not_cut() {
        assert_eq!(
            report_rows(
                &[
                    "fits in twelve",
                    "one two three four five",
                    "abcdefghijklmnopqrstuvwxyz"
                ],
                14
            ),
            [
                "fits in twelve",
                "one two",
                "  three four",
                "  five",
                "abcdefghijkl",
                "  mnopqrstuvwx",
                "  yz",
            ]
        );
    }

    #[tokio::test]
    async fn the_scroll_is_kept_within_the_report_before_it_is_drawn() {
        let mut app = app_with_the_list_open().await;
        let lines: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
        app.notify_error(lines.join("\n"));
        // A scroll far past the end, as the keys can leave it.
        app.overlay = crate::types::OverlayState::NotificationBrowser {
            selected_index: 0,
            scroll_offset: 400,
        };
        // 80x24: the list has 15 rows, one for the metadata and 14 for text.
        let list = browser_text(&frame(&mut app, (80, 24)));
        assert!(
            matches!(
                app.overlay,
                crate::types::OverlayState::NotificationBrowser {
                    scroll_offset: 16,
                    ..
                }
            ),
            "the draw left the scroll at the report's last full view"
        );
        assert_eq!(list[2], "› ✗  ACTIVE  ·  0s ago  ·  rows 17-30 of 30");
        assert_eq!(list[3], "    line 17");
        assert_eq!(list[16], "    line 30");
        assert_eq!(list[17], "");
        assert_eq!(
            list[18],
            "j/k select  ·  Ctrl-D/U scroll  ·  x dismiss  ·  N clear  ·  Esc close"
        );
    }

    /// What the render tick does before each draw: the notices of a screen
    /// the operator left are dismissed, and the dismissed and the expired
    /// ones move to the history. Returns whether a draw is due.
    fn tick(app: &mut App) -> bool {
        let left_screen = app.dismiss_notices_of_a_left_screen();
        app.expire_notifications() || left_screen
    }

    /// One frame: the tick, then the whole screen.
    fn frame(app: &mut App, (width, height): (u16, u16)) -> Vec<String> {
        tick(app);
        screen(app, width, height)
    }

    /// Make the active notice with this text `seconds` older than it is.
    fn outlive(app: &mut App, text: &str, seconds: u64) {
        let notice = app
            .notifications
            .iter_mut()
            .find(|notice| notice.message == text)
            .unwrap_or_else(|| panic!("{text:?} is an active notice"));
        notice.created_at -= std::time::Duration::from_secs(seconds);
    }

    /// An app whose notification list was opened with its key while it held
    /// no notice: every notice a test raises arrives while the list is open,
    /// as it must to stay active there (opening the list is a screen change).
    async fn app_with_the_list_open() -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        tick(&mut app);
        open_the_list_with_the_named_key(&mut app).await;
        tick(&mut app);
        app
    }

    const SIZES: [(u16, u16); 2] = [(80, 24), (100, 30)];
    const SKILLS_FAILED: &str = "Failed to list ~/.claude/skills: closed";
    const REPORT_ROWS: [&str; 4] = [
        "› ✗  ACTIVE  ·  0s ago",
        "    Emergency stop NOT confirmed: timed out",
        "    Process exits: 1 alive, 0 unknown, 0 clear of 1 target",
        "    session 22222222 alive: still running",
    ];

    #[tokio::test]
    async fn a_newer_notice_that_expires_leaves_the_report_being_read_selected_and_in_place() {
        for size in SIZES {
            let mut app = app_with_the_list_open().await;
            app.notify_error(REPORT);
            let before = frame(&mut app, size);
            let list = browser_text(&before);
            assert_eq!(list[0], "1 active  ·  0 history  ·  newest first");
            assert_eq!(list[2..6], REPORT_ROWS, "{size:?}");
            let at = screen_row_of(&before, REPORT_ROWS[0]);

            // Two newer notices come while it is read: one lives 5 s, one 10 s.
            app.notify("saved");
            app.notify_error(SKILLS_FAILED);
            let held = frame(&mut app, size);
            assert_eq!(selected_index(&app), 2);
            assert_eq!(
                browser_text(&held)[0],
                "3 active  ·  0 history  ·  newest first  ·  2 newer above: k"
            );
            assert_eq!(held[at..at + 4], before[at..at + 4], "{size:?}");

            // The 5 s notice runs out. It leaves the active part, above the
            // report, for the history, below it.
            outlive(&mut app, "saved", 6);
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let after = screen(&mut app, size.0, size.1);
            assert_eq!(
                selected_index(&app),
                1,
                "{size:?}: the selection went with the report"
            );
            let list_after = browser_text(&after);
            assert_eq!(
                list_after[0],
                "2 active  ·  1 history  ·  newest first  ·  1 newer above: k"
            );
            assert_eq!(
                after[at..at + 4],
                before[at..at + 4],
                "{size:?}: the screen rows of the report being read"
            );
            assert_eq!(
                list_after[1..],
                list[1..],
                "{size:?}: nothing below the first row of the list moved"
            );

            // `k` goes to the newer notice that is still above.
            press(&mut app, KeyCode::Char('k')).await;
            let up = browser_text(&frame(&mut app, size));
            assert_eq!(selected_index(&app), 0);
            assert_eq!(up[0], "2 active  ·  1 history  ·  newest first");
            assert_eq!(
                up[2..4],
                [
                    "› ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}")
                ],
                "{size:?}, after k"
            );

            // `j` comes back: the list is laid out anew, with the expired
            // notice in the history below the report.
            press(&mut app, KeyCode::Char('j')).await;
            let back = browser_text(&frame(&mut app, size));
            assert_eq!(selected_index(&app), 1);
            assert_eq!(back[0], "2 active  ·  1 history  ·  newest first");
            assert_eq!(
                back[2..10],
                [
                    "  ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}"),
                    String::new(),
                    REPORT_ROWS[0].to_owned(),
                    REPORT_ROWS[1].to_owned(),
                    REPORT_ROWS[2].to_owned(),
                    REPORT_ROWS[3].to_owned(),
                    String::new(),
                ],
                "{size:?}, after j"
            );
            assert!(
                back[10].starts_with("  ℹ  HISTORY  ·  "),
                "{size:?}: {back:#?}"
            );
            assert_eq!(back[11], "    saved", "{size:?}");
        }
    }

    #[tokio::test]
    async fn a_notice_drawn_above_the_report_that_expires_goes_below_it_and_the_report_stays_selected()
     {
        for size in SIZES {
            let mut app = app_with_the_list_open().await;
            app.notify_error(REPORT);
            frame(&mut app, size);
            app.notify("saved");
            frame(&mut app, size);
            // Up to the newer notice and back: it is drawn above the report.
            press(&mut app, KeyCode::Char('k')).await;
            frame(&mut app, size);
            press(&mut app, KeyCode::Char('j')).await;
            let list = browser_text(&frame(&mut app, size));
            assert_eq!(selected_index(&app), 1);
            assert_eq!(list[0], "2 active  ·  0 history  ·  newest first");
            assert_eq!(
                list[2..9],
                [
                    "  ℹ  ACTIVE  ·  0s ago",
                    "    saved",
                    "",
                    REPORT_ROWS[0],
                    REPORT_ROWS[1],
                    REPORT_ROWS[2],
                    REPORT_ROWS[3],
                ],
                "{size:?}"
            );

            outlive(&mut app, "saved", 6);
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let list_after = browser_text(&screen(&mut app, size.0, size.1));
            assert_eq!(
                selected_index(&app),
                0,
                "{size:?}: the selection went with the report"
            );
            assert_eq!(list_after[0], "1 active  ·  1 history  ·  newest first");
            // No notice is left above the report, so it stands on the list's
            // first row; the expired notice follows it.
            assert_eq!(list_after[2..6], REPORT_ROWS, "{size:?}");
            assert_eq!(list_after[6], "", "{size:?}");
            assert!(
                list_after[7].starts_with("  ℹ  HISTORY  ·  "),
                "{size:?}: {list_after:#?}"
            );
            assert_eq!(list_after[8], "    saved", "{size:?}");
        }
    }

    #[tokio::test]
    async fn the_selected_notice_that_expires_stays_selected_at_its_new_place() {
        for size in SIZES {
            // A notice that fits its row: it is the newest, and it lives 5 s
            // while the one before it lives 10 s.
            let mut app = app_with_the_list_open().await;
            app.notify_error(SKILLS_FAILED);
            frame(&mut app, size);
            app.notify("saved");
            let list = browser_text(&frame(&mut app, size));
            assert_eq!(selected_index(&app), 0);
            assert_eq!(
                list[..7],
                [
                    "2 active  ·  0 history  ·  newest first".to_owned(),
                    String::new(),
                    "› ℹ  ACTIVE  ·  0s ago".to_owned(),
                    "    saved".to_owned(),
                    String::new(),
                    "  ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}"),
                ],
                "{size:?}"
            );

            outlive(&mut app, "saved", 6);
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let list_after = browser_text(&screen(&mut app, size.0, size.1));
            assert_eq!(
                selected_index(&app),
                1,
                "{size:?}: the selection went with its notice into the history"
            );
            assert_eq!(
                list_after[..5],
                [
                    "1 active  ·  1 history  ·  newest first".to_owned(),
                    String::new(),
                    "  ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}"),
                    String::new(),
                ],
                "{size:?}"
            );
            assert!(
                list_after[5].starts_with("› ℹ  HISTORY  ·  "),
                "{size:?}: {list_after:#?}"
            );
            assert_eq!(list_after[6], "    saved", "{size:?}");
            assert!(
                list_after.iter().any(|row| row
                    .starts_with("j/k select  ·  No linked session  ·  N clear  ·  Esc close")),
                "{size:?}: a notice of the history is not dismissed again: {list_after:#?}"
            );

            // A report being read, with a newer notice held back above it:
            // the report runs out first and is read on, at the same rows.
            let mut app = app_with_the_list_open().await;
            app.notify_error(REPORT);
            let before = frame(&mut app, size);
            let at = screen_row_of(&before, REPORT_ROWS[0]);
            app.notify("saved");
            let held = frame(&mut app, size);
            assert_eq!(selected_index(&app), 1);
            assert_eq!(held[at..at + 4], before[at..at + 4], "{size:?}");

            outlive(&mut app, REPORT, 11);
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let after = screen(&mut app, size.0, size.1);
            assert_eq!(selected_index(&app), 1, "{size:?}");
            assert_eq!(
                browser_text(&after)[0],
                "1 active  ·  1 history  ·  newest first  ·  1 newer above: k"
            );
            assert!(
                after[at].contains("› ✗  HISTORY  ·  "),
                "{size:?}: the report's first row says where it is now: {:?}",
                after[at]
            );
            assert_eq!(
                after[at + 1..at + 4],
                before[at + 1..at + 4],
                "{size:?}: the screen rows of the report's text"
            );
        }
    }

    #[tokio::test]
    async fn a_screen_change_that_dismisses_the_notices_above_the_selection_leaves_it_on_its_notice()
     {
        use crate::settings_registry::SettingsSection;
        for size in SIZES {
            let mut app = app_with_the_list_open().await;
            app.notify("first");
            frame(&mut app, size);
            // The screen changes behind the list: the notice goes to the
            // history.
            app.settings_state.section = SettingsSection::ClaudeHooks;
            let list = browser_text(&frame(&mut app, size));
            assert_eq!(
                list[..4],
                [
                    "0 active  ·  1 history  ·  newest first",
                    "",
                    "› ℹ  HISTORY  ·  0s ago",
                    "    first",
                ],
                "{size:?}"
            );

            // Two notices arrive, and the operator goes back down to `first`.
            app.notify_error(SKILLS_FAILED);
            app.notify("saved");
            press(&mut app, KeyCode::Char('j')).await;
            press(&mut app, KeyCode::Char('j')).await;
            let before = frame(&mut app, size);
            let list = browser_text(&before);
            assert_eq!(selected_index(&app), 2);
            assert_eq!(
                list[..10],
                [
                    "2 active  ·  1 history  ·  newest first".to_owned(),
                    String::new(),
                    "  ℹ  ACTIVE  ·  0s ago".to_owned(),
                    "    saved".to_owned(),
                    String::new(),
                    "  ✗  ACTIVE  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}"),
                    String::new(),
                    "› ℹ  HISTORY  ·  0s ago".to_owned(),
                    "    first".to_owned(),
                ],
                "{size:?}"
            );
            let at = screen_row_of(&before, "› ℹ  HISTORY");

            // Another screen change dismisses both notices above it.
            app.settings_state.section = SettingsSection::ClaudeSkills;
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let after = screen(&mut app, size.0, size.1);
            let list_after = browser_text(&after);
            assert_eq!(selected_index(&app), 2, "{size:?}");
            assert_eq!(
                list_after[..10],
                [
                    "0 active  ·  3 history  ·  newest first".to_owned(),
                    String::new(),
                    "  ℹ  HISTORY  ·  0s ago".to_owned(),
                    "    saved".to_owned(),
                    String::new(),
                    "  ✗  HISTORY  ·  0s ago".to_owned(),
                    format!("    {SKILLS_FAILED}"),
                    String::new(),
                    "› ℹ  HISTORY  ·  0s ago".to_owned(),
                    "    first".to_owned(),
                ],
                "{size:?}"
            );
            assert_eq!(
                after[at..at + 2],
                before[at..at + 2],
                "{size:?}: the screen rows of the selected notice"
            );
        }
    }

    #[tokio::test]
    async fn a_notice_that_expires_above_a_report_in_the_history_leaves_its_rows_in_place() {
        use crate::settings_registry::SettingsSection;
        for size in SIZES {
            let mut app = app_with_the_list_open().await;
            app.notify_error(REPORT);
            frame(&mut app, size);
            // The screen changes behind the list: the report goes to the
            // history and is read on there.
            app.settings_state.section = SettingsSection::ClaudeHooks;
            let before = frame(&mut app, size);
            let list = browser_text(&before);
            assert_eq!(list[0], "0 active  ·  1 history  ·  newest first");
            assert_eq!(
                list[2..6],
                [
                    "› ✗  HISTORY  ·  0s ago",
                    REPORT_ROWS[1],
                    REPORT_ROWS[2],
                    REPORT_ROWS[3],
                ],
                "{size:?}"
            );
            let at = screen_row_of(&before, "› ✗  HISTORY");

            // A newer notice arrives and is held back above the report.
            app.notify("saved");
            let held = frame(&mut app, size);
            let list_held = browser_text(&held);
            assert_eq!(selected_index(&app), 1);
            let one_newer_above = "1 active  ·  1 history  ·  newest first  ·  1 newer above: k";
            assert_eq!(list_held[0], one_newer_above);
            assert_eq!(held[at..at + 4], before[at..at + 4], "{size:?}");
            assert_eq!(list_held[1..], list[1..], "{size:?}");
            let being_read = app.notice_being_read.clone().expect("a notice being read");
            assert_eq!((being_read.newer, being_read.below), (1, 0));

            // It runs out. It goes to the top of the history, which is still
            // above the report: the count, the pop-up and the report's rows
            // are as they were.
            outlive(&mut app, "saved", 6);
            assert!(tick(&mut app), "{size:?}: the list is drawn again");
            let after = screen(&mut app, size.0, size.1);
            let list_after = browser_text(&after);
            assert_eq!(selected_index(&app), 1, "{size:?}");
            assert_eq!(
                list_after[0],
                "0 active  ·  2 history  ·  newest first  ·  1 newer above: k"
            );
            assert_eq!(
                after[at..at + 4],
                before[at..at + 4],
                "{size:?}: the screen rows of the report being read"
            );
            assert_eq!(
                list_after[1..],
                list[1..],
                "{size:?}: the pop-up kept its height and every row below its first"
            );
            assert_eq!(
                app.notice_being_read,
                Some(crate::app::NoticeBeingRead {
                    id: being_read.id,
                    newer: 1,
                    below: 0,
                }),
                "{size:?}: the expired notice is still held back above the report"
            );

            // `k` goes to it, as the first row says.
            press(&mut app, KeyCode::Char('k')).await;
            let up = browser_text(&frame(&mut app, size));
            assert_eq!(selected_index(&app), 0);
            assert_eq!(up[0], "0 active  ·  2 history  ·  newest first");
            assert!(up[2].starts_with("› ℹ  HISTORY  ·  "), "{size:?}: {up:#?}");
            assert_eq!(up[3], "    saved", "{size:?}");
        }
    }
}
