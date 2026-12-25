//! Memory pop-up rendering (`:memory`).
//!
//! Every row is fitted to the pop-up's width before it is drawn: a row that
//! does not fit ends with `…`, and the selected item's text is wrapped whole
//! and scrolls. Nothing is cut without a mark.

use crate::overlay::seed_memory::SHOWN_ITEMS;
use crate::seed_memory::{
    DELETE_QUESTION, KnownProject, field_lines, first_line, scope_label, short_id, state_label,
};
use crate::types::{
    SeedMemoryCorrection, SeedMemoryDeletion, SeedMemoryInspector, SeedMemoryScopeFilter,
};
use crate::ui::form_field::{Field, field_rows, render_field};
use crate::ui::{navigator_layout, theme};
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};
use rsi_common::seed_memory::{SeedMemoryItem, SeedMemoryState};

use super::fixed_centered_rect;
use super::notification_browser::{Hint, hints_that_fit};

/// Rows of the list one item takes: its kind, state and scope, then the
/// first line of its text.
const CARD_ROWS: u16 = 2;

/// Columns the first line of an item's text is set in from the left.
const TEXT_INDENT: usize = 4;

/// The filter and read keys, on the first hint row.
const FILTER_HINTS: [Hint; 4] = [
    (3, "s scope"),
    (3, "t kind"),
    (3, "h history"),
    (4, "r read again"),
];

/// The keys that move, on the second hint row.
const MOVE_HINTS: [Hint; 5] = [
    (1, "j/k select"),
    (0, "Ctrl-D/U scroll"),
    (4, "c correct"),
    (4, "d delete"),
    (5, "Esc close"),
];

/// The keys of the delete question.
const QUESTION_HINTS: [Hint; 4] = [
    (5, "y delete"),
    (4, "n/Esc keep"),
    (1, "Tab switch"),
    (2, "Enter choose"),
];

/// What the correction form says above the text.
const CORRECTION_INTRO: &str = "Ctrl-S saves the text below as a new item of yours, verified. \
     The item it replaces is kept as superseded.";

fn popup_rect(area: Rect) -> Rect {
    let width = 100.min(area.width.saturating_sub(4).max(20));
    let height = 30.min(area.height.saturating_sub(2).max(8));
    fixed_centered_rect(area, width, height)
}

fn memory_block() -> Block<'static> {
    titled_block(" Memory ")
}

fn titled_block(title: &'static str) -> Block<'static> {
    theme::overlay_block()
        .title(Line::from(Span::styled(
            title,
            Style::default()
                .fg(theme::overlay_title())
                .add_modifier(Modifier::BOLD),
        )))
        .padding(Padding::horizontal(1))
}

/// `text` in at most `width` cells: whole, or cut with `…`.
fn fit(text: &str, width: usize) -> String {
    if navigator_layout::display_width(text) <= width {
        return text.to_string();
    }
    let mut kept = String::new();
    for ch in text.chars() {
        let mut longer = kept.clone();
        longer.push(ch);
        if navigator_layout::display_width(&longer) + 1 > width {
            break;
        }
        kept = longer;
    }
    kept.push('…');
    kept
}

/// An over-long row broken at its last blank, or before its last character
/// when it has no blank: what stays on the row, and what goes to the next.
fn break_row(row: &str) -> (String, String) {
    if let Some(blank) = row.rfind(' ') {
        return (row[..blank].to_string(), row[blank + 1..].to_string());
    }
    let last = row.char_indices().next_back().map_or(0, |(at, _)| at);
    (row[..last].to_string(), row[last..].to_string())
}

/// `text` in rows of at most `width` cells: a new line starts a row, a row
/// breaks at a blank, and a word longer than a row is cut at the edge.
/// Nothing is left out.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for ch in line.chars() {
            row.push(ch);
            if navigator_layout::display_width(&row) <= width {
                continue;
            }
            let (kept, carried) = break_row(&row);
            rows.push(kept);
            row = carried;
        }
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// The filters as the pop-up's head shows them.
fn filters(inspector: &SeedMemoryInspector) -> (String, &'static str, &'static str) {
    let scope = match (inspector.scope, &inspector.project) {
        (SeedMemoryScopeFilter::Personal, _) => "personal".to_string(),
        (SeedMemoryScopeFilter::Project, Some((_, name))) => format!("project: {name}"),
        (SeedMemoryScopeFilter::All | SeedMemoryScopeFilter::Project, _) => "all".to_string(),
    };
    let kind = inspector.kind.map_or("all", |kind| kind.as_str());
    let history = if inspector.history { "on" } else { "off" };
    (scope, kind, history)
}

fn head(inspector: &SeedMemoryInspector) -> String {
    let (scope, kind, history) = filters(inspector);
    format!("Scope [{scope}]  ·  Kind [{kind}]  ·  History [{history}]")
}

fn count(items: usize) -> String {
    if items == 1 {
        return "1 item".to_string();
    }
    format!("{items} items")
}

/// What the pop-up says of its list: that it is being read, that the read
/// failed and what is shown instead, that the list is cut, or how many items
/// it has.
fn status(inspector: &SeedMemoryInspector) -> String {
    let count = count(inspector.items.len());
    if inspector.reading && !inspector.loaded {
        return "Reading the list…".to_string();
    }
    if inspector.reading {
        return format!("{count}  ·  reading the list again…");
    }
    let Some(words) = &inspector.read_error else {
        return counted(inspector, count);
    };
    if !inspector.loaded {
        return format!("The list could not be read: {words}. r reads it again.");
    }
    format!(
        "The list could not be read again: {words}. Shown: the last list read, {count}. r reads it again."
    )
}

/// The count of a list that was read, with the note of a cut list.
fn counted(inspector: &SeedMemoryInspector, count: String) -> String {
    if !inspector.cut {
        return count;
    }
    format!("{count}  ·  the list is cut at {SHOWN_ITEMS}, there are more: narrow it with s or t")
}

/// The status in at most two rows of `width` cells; a third row would be cut
/// with a mark on the second.
fn status_rows(inspector: &SeedMemoryInspector, width: usize) -> Vec<String> {
    wrapped_at_most(&status(inspector), width, 2)
}

/// The badge of a kind: the word in brackets, so that kinds are told apart
/// without colour.
fn badge(item: &SeedMemoryItem) -> String {
    format!("[{}]", item.kind.as_str())
}

/// The two rows of one item of the list.
fn card(
    item: &SeedMemoryItem,
    selected: bool,
    projects: &[KnownProject],
    now: DateTime<Utc>,
    state_width: usize,
    width: usize,
) -> (String, String) {
    let marker = if selected { "▸ " } else { "  " };
    let meta = format!(
        "{marker}{:<12}  {:<state_width$}  {}",
        badge(item),
        state_label(item, now),
        scope_label(item, projects),
    );
    let text = match item.state {
        SeedMemoryState::DeletedStub => "(text erased)".to_string(),
        _ => first_line(&item.text, width.saturating_sub(TEXT_INDENT)),
    };
    let text = format!("{}{text}", " ".repeat(TEXT_INDENT));
    (fit(meta.trim_end(), width), fit(&text, width))
}

/// The selected item whole: its text wrapped to `width`, then every field
/// that is set.
fn detail_lines(
    item: &SeedMemoryItem,
    projects: &[KnownProject],
    now: DateTime<Utc>,
    width: usize,
) -> Vec<String> {
    let mut lines = match item.state {
        SeedMemoryState::DeletedStub => vec!["(text erased)".to_string()],
        _ => wrap(&item.text, width),
    };
    lines.push(String::new());
    for (name, value) in field_lines(item, &state_label(item, now), projects) {
        lines.extend(wrap(&format!("{name}: {value}"), width));
    }
    lines
}

/// The line between the list and the selected item: which item is selected,
/// and which rows of it are on screen when not all are.
fn separator(
    selected: usize,
    items: usize,
    shown: (usize, usize),
    total: usize,
    width: usize,
) -> String {
    let mut line = format!("── {} of {items} ", selected + 1);
    if shown.1 - shown.0 < total {
        line.push_str(&format!(
            "── rows {} to {} of {total}, Ctrl-D/U scroll ",
            shown.0 + 1,
            shown.1
        ));
    }
    let line = fit(&line, width);
    let fill = width.saturating_sub(navigator_layout::display_width(&line));
    format!("{line}{}", "─".repeat(fill))
}

fn draw_row(frame: &mut Frame, content: Rect, y: u16, text: String, style: Style) {
    if y >= content.y + content.height {
        return;
    }
    frame.render_widget(
        Paragraph::new(text).style(style),
        Rect::new(content.x, y, content.width, 1),
    );
}

/// How many items the list shows in `body` rows that it shares with the
/// selected item: two fifths of them, and one item at least.
fn cards_shown(items: usize, body: u16) -> u16 {
    let room = (body * 2 / 5 / CARD_ROWS).max(1);
    room.min(items.max(1) as u16)
}

/// Draws the list and the selected item into the `body` rows from `top`.
fn draw_items(
    frame: &mut Frame,
    content: Rect,
    (top, body): (u16, u16),
    inspector: &mut SeedMemoryInspector,
    projects: &[KnownProject],
    now: DateTime<Utc>,
) {
    let width = usize::from(content.width);
    let plain = Style::default().fg(theme::text());
    let dim = Style::default().fg(theme::subtext0());
    let items = inspector.items.len();
    let selected = inspector.selected.min(items.saturating_sub(1));
    let cards = usize::from(cards_shown(items, body));
    let start = selected.saturating_sub(cards - 1);
    let state_width = inspector
        .items
        .iter()
        .map(|item| state_label(item, now).chars().count())
        .max()
        .unwrap_or(0);
    for (offset, item) in inspector.items.iter().skip(start).take(cards).enumerate() {
        let is_selected = start + offset == selected;
        let (meta, text) = card(item, is_selected, projects, now, state_width, width);
        let style = if is_selected {
            plain.add_modifier(Modifier::BOLD)
        } else {
            plain
        };
        let y = top + offset as u16 * CARD_ROWS;
        draw_row(frame, content, y, meta, style);
        draw_row(frame, content, y + 1, text, style);
    }

    let list_rows = cards as u16 * CARD_ROWS;
    let detail_rows = usize::from(body.saturating_sub(list_rows + 1));
    let lines = detail_lines(&inspector.items[selected], projects, now, width);
    let last_start = lines.len().saturating_sub(detail_rows);
    inspector.detail_scroll = inspector.detail_scroll.min(last_start);
    let first = inspector.detail_scroll;
    let end = (first + detail_rows).min(lines.len());
    draw_row(
        frame,
        content,
        top + list_rows,
        separator(selected, items, (first, end), lines.len(), width),
        dim,
    );
    for (offset, line) in lines[first..end].iter().enumerate() {
        let y = top + list_rows + 1 + offset as u16;
        draw_row(frame, content, y, line.clone(), plain);
    }
}

/// What the body says when the list has no item.
fn empty_line(inspector: &SeedMemoryInspector) -> String {
    let (scope, kind, history) = filters(inspector);
    format!("No memory item with scope {scope}, kind {kind}, history {history}.")
}

/// `text` wrapped to `width` in at most `most` rows. Rows past the last are
/// joined to it, and it is cut with a mark.
fn wrapped_at_most(text: &str, width: usize, most: usize) -> Vec<String> {
    let mut rows = wrap(text, width);
    if rows.len() <= most {
        return rows;
    }
    let rest = rows.split_off(most.saturating_sub(1)).join(" ");
    rows.push(fit(&rest, width));
    rows
}

/// The correction form: which item it replaces, what a save does, the text
/// being edited, what the last save said, and the form's keys.
fn draw_correction(
    frame: &mut Frame,
    content: Rect,
    inspector: &SeedMemoryInspector,
    form: &SeedMemoryCorrection,
    projects: &[KnownProject],
) {
    let width = usize::from(content.width);
    let plain = Style::default().fg(theme::text());
    let dim = Style::default().fg(theme::subtext0());
    let target = inspector
        .items
        .iter()
        .find(|item| item.id == form.target_id);
    let title = match target {
        Some(item) => format!(
            "Correct {}  ·  {}  ·  {}",
            short_id(item.id),
            badge(item),
            scope_label(item, projects)
        ),
        None => format!("Correct {}", short_id(form.target_id)),
    };
    draw_row(
        frame,
        content,
        content.y,
        fit(&title, width),
        plain.add_modifier(Modifier::BOLD),
    );
    let intro = wrapped_at_most(CORRECTION_INTRO, width, 3);
    let intro_rows = intro.len() as u16;
    for (offset, row) in intro.into_iter().enumerate() {
        draw_row(frame, content, content.y + 1 + offset as u16, row, dim);
    }

    let hints_y = content.y + content.height - 1;
    let notice = form
        .notice
        .as_deref()
        .map(|notice| wrapped_at_most(notice, width, 3))
        .unwrap_or_default();
    let notice_y = hints_y.saturating_sub(notice.len() as u16);
    let field_y = content.y + 2 + intro_rows;
    let room = notice_y.saturating_sub(field_y + 1);
    if room > 0 {
        let field = Field {
            label: String::new(),
            label_style: plain,
            value: &form.text,
            surface: form.field.surface_for(0),
            min_rows: 1,
            max_rows: room,
        };
        let rows = field_rows(&field, content.width).min(room);
        render_field(
            frame,
            Rect::new(content.x, field_y, content.width, rows),
            &field,
            theme::overlay_bg(),
        );
    }
    for (offset, row) in notice.into_iter().enumerate() {
        draw_row(
            frame,
            content,
            notice_y + offset as u16,
            row,
            plain.add_modifier(Modifier::BOLD),
        );
    }
    let hints = [
        (1, form.field.mode_label()),
        (5, "Ctrl-S save"),
        (4, "Esc cancel"),
    ];
    draw_row(
        frame,
        content,
        hints_y,
        hints_that_fit(&hints, width),
        Style::default().fg(theme::overlay_hint()),
    );
}

/// The question before a deletion, over the middle of the pop-up: the
/// question, the first line of the item, No and Yes with a mark on the one in
/// focus, and the question's keys.
fn draw_question(
    frame: &mut Frame,
    popup: Rect,
    inspector: &SeedMemoryInspector,
    asked: SeedMemoryDeletion,
) {
    let box_width = 66.min(popup.width.saturating_sub(4));
    let width = usize::from(box_width.saturating_sub(4));
    if width < 12 {
        return;
    }
    let text = inspector
        .items
        .iter()
        .find(|item| item.id == asked.id)
        .map(|item| first_line(&item.text, width.saturating_sub(2)))
        .unwrap_or_default();
    let choice = if asked.yes_focused {
        "  No    ▸ Yes"
    } else {
        "▸ No      Yes"
    };
    let mut rows = wrap(DELETE_QUESTION, width);
    rows.push(String::new());
    rows.push(fit(&format!("\"{text}\""), width));
    rows.push(String::new());
    rows.push(choice.to_string());
    rows.push(hints_that_fit(&QUESTION_HINTS, width));

    let height = (rows.len() as u16 + 2).min(popup.height);
    let area = Rect::new(
        popup.x + (popup.width - box_width) / 2,
        popup.y + (popup.height - height) / 2,
        box_width,
        height,
    );
    frame.render_widget(Clear, area);
    let block = titled_block(" Delete memory ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let plain = Style::default().fg(theme::text());
    for (offset, row) in rows.into_iter().enumerate() {
        draw_row(frame, inner, inner.y + offset as u16, row, plain);
    }
}

pub(super) fn render_seed_memory(
    frame: &mut Frame,
    area: Rect,
    inspector: &mut SeedMemoryInspector,
    projects: &[KnownProject],
    now: DateTime<Utc>,
) {
    let popup = popup_rect(area);
    frame.render_widget(Clear, popup);
    let block = memory_block();
    let content = block.inner(popup);
    frame.render_widget(block, popup);
    if content.width < 8 || content.height < 6 {
        return;
    }
    let width = usize::from(content.width);
    let dim = Style::default().fg(theme::subtext0());
    let hint = Style::default().fg(theme::overlay_hint());
    if let Some(form) = &inspector.correcting {
        draw_correction(frame, content, inspector, form, projects);
        return;
    }

    draw_row(frame, content, content.y, fit(&head(inspector), width), dim);
    let status = status_rows(inspector, width);
    let status_height = status.len() as u16;
    for (offset, row) in status.into_iter().enumerate() {
        draw_row(frame, content, content.y + 1 + offset as u16, row, dim);
    }

    let top = content.y + 1 + status_height;
    let hints_y = content.y + content.height - 2;
    let body = hints_y.saturating_sub(top);
    if inspector.items.is_empty() && inspector.loaded {
        for (offset, row) in wrap(&empty_line(inspector), width)
            .into_iter()
            .take(usize::from(body))
            .enumerate()
        {
            draw_row(frame, content, top + offset as u16, row, dim);
        }
    }
    if !inspector.items.is_empty() && body >= CARD_ROWS + 2 {
        draw_items(frame, content, (top, body), inspector, projects, now);
    }

    draw_row(
        frame,
        content,
        hints_y,
        hints_that_fit(&FILTER_HINTS, width),
        hint,
    );
    draw_row(
        frame,
        content,
        hints_y + 1,
        hints_that_fit(&MOVE_HINTS, width),
        dim,
    );
    if let Some(asked) = inspector.deleting {
        draw_question(frame, popup, inspector, asked);
    }
}
