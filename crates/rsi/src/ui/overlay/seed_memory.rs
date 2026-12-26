//! Memory pop-up rendering (`:memory`).
//!
//! Every row is fitted to the pop-up's width before it is drawn: a row that
//! does not fit ends with `…`, and the selected item's text is wrapped whole
//! and scrolls. Nothing is cut without a mark.

use crate::input_surface::InputSurface;
use crate::overlay::seed_memory::SHOWN_ITEMS;
use crate::seed_memory::{
    DELETE_QUESTION, KnownProject, field_lines, first_line, scope_label, short_id, state_label,
};
use crate::types::{
    SeedMemoryCorrection, SeedMemoryDeletion, SeedMemoryInspector, SeedMemoryNoteForm,
    SeedMemoryNoteRow, SeedMemoryScopeFilter,
};
use crate::ui::form_field::{Field, field_rows, render_field};
use crate::ui::{navigator_layout, theme};
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};
use rsi_common::seed_memory::{SeedMemoryItem, SeedMemoryKind, SeedMemoryState};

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
const MOVE_HINTS: [Hint; 6] = [
    (1, "j/k select"),
    (0, "Ctrl-D/U scroll"),
    (4, "a new note"),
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
    if y < content.y || y >= content.bottom() {
        return;
    }
    frame.render_widget(
        Paragraph::new(text).style(style),
        Rect::new(content.x, y, content.width, 1),
    );
}

/// The last row of a form: its keys in `hints`, or, while the `/`, `?` or `:`
/// line of its text box is open, that line as it is typed. A line whose
/// cursor would fall right of the row is drawn with its cursor on the row's
/// last cell ([`crate::ui::session::cmdline_row`]).
fn draw_keys_or_open_line(
    frame: &mut Frame,
    content: Rect,
    y: u16,
    text_box: Option<&InputSurface>,
    hints: &[Hint],
) {
    if y < content.y || y >= content.bottom() {
        return;
    }
    let open_line = text_box
        .filter(|surface| surface.cmdline_open())
        .and_then(|surface| {
            crate::ui::session::cmdline_row(
                &surface.vim_state,
                theme::overlay_bg(),
                usize::from(content.width),
            )
        });
    let Some(line) = open_line else {
        draw_row(
            frame,
            content,
            y,
            hints_that_fit(hints, usize::from(content.width)),
            Style::default().fg(theme::overlay_hint()),
        );
        return;
    };
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(theme::overlay_bg())),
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
    draw_keys_or_open_line(frame, content, hints_y, form.field.surface(), &hints);
}

/// What the new-note form says on its first row.
const NOTE_TITLE: &str = "New note: Ctrl-S saves it as an item of yours, verified";

/// What the Scope row of the new-note form says when the pop-up has no
/// project to offer.
const NO_PROJECT: &str = "(no current project: personal only)";

/// The most rows the new-note form gives to what the last save said.
const NOTE_NOTICE_ROWS: u16 = 5;

/// The choices of one row of the new-note form, the chosen one in brackets.
fn choices(names: &[&str], chosen: usize) -> String {
    names
        .iter()
        .enumerate()
        .map(|(at, name)| {
            if at == chosen {
                format!("[{name}]")
            } else {
                format!(" {name} ")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Scope row's choices: personal and the pop-up's project, or personal
/// alone with the reason.
fn scope_choices(form: &SeedMemoryNoteForm, project: Option<&str>) -> String {
    let Some(project) = project else {
        return format!("[personal]  {NO_PROJECT}");
    };
    choices(&["personal", project], usize::from(form.for_project))
}

/// The Kind row's choices.
fn kind_choices(form: &SeedMemoryNoteForm) -> String {
    let chosen = match form.kind {
        SeedMemoryKind::Fact => 0,
        SeedMemoryKind::Decision => 1,
        SeedMemoryKind::Obligation => 2,
    };
    choices(&["fact", "decision", "obligation"], chosen)
}

/// The name the Scope row writes in brackets: the pop-up's project when the
/// note is for it, otherwise personal.
fn chosen_scope<'a>(form: &SeedMemoryNoteForm, project: Option<&'a str>) -> &'a str {
    match project {
        Some(project) if form.for_project => project,
        _ => "personal",
    }
}

/// A Scope or Kind row in at most `width` cells, behind its two-cell
/// `marker`. It is `whole`, the row with every choice, when that shows the
/// `[` of the `chosen` choice and the first character of its name. When the
/// cut hides them the row leaves out the choices that are not chosen, and
/// when that hides them too it leaves out its `word` as well.
fn choice_row(whole: &str, marker: &str, word: &str, chosen: &str, width: usize) -> String {
    let bracket = format!("[{chosen}]");
    let shown: String = bracket.chars().take(2).collect();
    let shortest = fit(&format!("{marker}{bracket}"), width);
    [whole.to_string(), format!("{marker}{word}{bracket}")]
        .into_iter()
        .map(|row| fit(&row, width))
        .find(|row| row.contains(&shown))
        .unwrap_or(shortest)
}

/// The keys of the new-note form for the row that has the focus.
fn note_hints(form: &SeedMemoryNoteForm) -> [Hint; 4] {
    let first = match form.focus {
        SeedMemoryNoteRow::Text => (1, form.field.mode_label()),
        SeedMemoryNoteRow::Scope | SeedMemoryNoteRow::Kind => (2, "Left/Right change"),
    };
    [
        first,
        (3, "Tab next row"),
        (5, "Ctrl-S save"),
        (4, "Esc cancel"),
    ]
}

/// The new-note form: what a save does, the Scope, Kind and Text rows with a
/// mark on the one in focus, the text being typed, what the last save said,
/// and the keys of the row in focus. With no room for both, what the last
/// save said is shown before the text.
fn draw_note(frame: &mut Frame, content: Rect, form: &SeedMemoryNoteForm, project: Option<&str>) {
    let width = usize::from(content.width);
    let plain = Style::default().fg(theme::text());
    let bold = plain.add_modifier(Modifier::BOLD);
    draw_row(frame, content, content.y, fit(NOTE_TITLE, width), bold);
    let rows = [
        (
            SeedMemoryNoteRow::Scope,
            "Scope  ",
            scope_choices(form, project),
            Some(chosen_scope(form, project)),
        ),
        (
            SeedMemoryNoteRow::Kind,
            "Kind   ",
            kind_choices(form),
            Some(form.kind.as_str()),
        ),
        (SeedMemoryNoteRow::Text, "Text", String::new(), None),
    ];
    for (offset, (row, word, every_choice, chosen)) in rows.into_iter().enumerate() {
        let (marker, style) = if row == form.focus {
            ("▸ ", bold)
        } else {
            ("  ", plain)
        };
        let y = content.y + 1 + offset as u16;
        let whole = format!("{marker}{word}{every_choice}");
        let drawn = match chosen {
            Some(chosen) => choice_row(&whole, marker, word, chosen, width),
            None => fit(&whole, width),
        };
        draw_row(frame, content, y, drawn, style);
    }

    let field_y = content.y + 4;
    let hints_y = content.y + content.height - 1;
    let below = hints_y.saturating_sub(field_y);
    let most = below.saturating_sub(1).clamp(1, NOTE_NOTICE_ROWS);
    let notice = form
        .notice
        .as_deref()
        .map(|notice| wrapped_at_most(notice, width, usize::from(most)))
        .unwrap_or_default();
    let notice_y = hints_y.saturating_sub(notice.len() as u16);
    let room = match notice_y.saturating_sub(field_y) {
        0 => 0,
        1 => 1,
        more => more - 1,
    };
    let on_text = form.focus == SeedMemoryNoteRow::Text;
    if room > 0 {
        let field = Field {
            label: String::new(),
            label_style: plain,
            value: &form.text,
            surface: form.field.surface_for(0).filter(|_| on_text),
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
        draw_row(frame, content, notice_y + offset as u16, row, bold);
    }
    draw_keys_or_open_line(
        frame,
        content,
        hints_y,
        form.field.surface().filter(|_| on_text),
        &note_hints(form),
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
    if let Some(form) = &inspector.noting {
        let project = inspector.project.as_ref().map(|(_, name)| name.as_str());
        draw_note(frame, content, form, project);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::form_text::FieldSpec;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// A new-note form of the personal scope with `text` and what the last
    /// save said, the focus on its text.
    fn note(text: &str, notice: Option<&str>) -> SeedMemoryNoteForm {
        let mut form = SeedMemoryNoteForm {
            for_project: false,
            kind: SeedMemoryKind::Fact,
            text: text.to_string(),
            field: crate::form_text::FormText::default(),
            focus: SeedMemoryNoteRow::Text,
            notice: notice.map(str::to_string),
            unconfirmed: false,
        };
        form.field.load(0, text, FieldSpec::MULTILINE, false);
        form
    }

    /// The rows the pop-up draws between its borders on a screen of `size`,
    /// each without the blanks at its end.
    fn rows_of(inspector: &mut SeedMemoryInspector, (width, height): (u16, u16)) -> Vec<String> {
        let now = DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z")
            .expect("a time")
            .with_timezone(&Utc);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| render_seed_memory(frame, frame.area(), inspector, &[], now))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let cells: Vec<Vec<char>> = (0..height)
            .map(|y| {
                (0..width)
                    .flat_map(|x| buffer[(x, y)].symbol().chars())
                    .collect()
            })
            .collect();
        let title: Vec<char> = "┌ Memory ".chars().collect();
        let (top, left) = cells
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                row.windows(title.len())
                    .position(|found| found == title.as_slice())
                    .map(|x| (y, x))
            })
            .expect("the pop-up is drawn");
        let right = cells[top]
            .iter()
            .rposition(|cell| *cell == '┐')
            .expect("the pop-up's corner");
        cells[top + 1..]
            .iter()
            .take_while(|row| row[left] == '│')
            .map(|row| {
                let inside: String = row[left + 2..right].iter().collect();
                inside.trim_end().to_string()
            })
            .collect()
    }

    #[test]
    fn at_the_pop_ups_smallest_size_the_new_note_keeps_its_rows_and_a_notice_comes_before_the_text()
    {
        let head = [
            "New note: Ctrl-S saves it as an…",
            "  Scope  [personal]  (no curren…",
            "  Kind   [fact]  decision   obl…",
            "▸ Text",
        ];
        let keys = "Ctrl-S save  ·  Esc cancel";
        let blank = "Not sent: memory text must not be blank.";
        let mut inspector = SeedMemoryInspector {
            noting: Some(note("The hub builds.", None)),
            ..SeedMemoryInspector::default()
        };
        let mut six = head.to_vec();
        six.extend(["The hub builds.", keys]);
        assert_eq!(rows_of(&mut inspector, (40, 10)), six);

        inspector.noting = Some(note("The hub builds.", Some(blank)));
        let mut noticed = head.to_vec();
        noticed.extend(["Not sent: memory text must not …", keys]);
        assert_eq!(
            rows_of(&mut inspector, (40, 10)),
            noticed,
            "six rows have no room for both: the notice is shown, cut with its mark"
        );

        let mut seven = head.to_vec();
        seven.extend(["The hub builds.", "Not sent: memory text must not …", keys]);
        assert_eq!(rows_of(&mut inspector, (40, 11)), seven);
    }

    /// The content the last row of a form is drawn for: 12 cells by 3 rows
    /// from column 2 and row 1 of a screen of 20 by 6. Its last row is row 3,
    /// and row 4 is the row under it.
    const CONTENT: Rect = Rect::new(2, 1, 12, 3);

    /// Every cell of the screen that `draw` wrote: its column, its row and
    /// what it shows.
    fn cells_written(draw: impl FnOnce(&mut Frame)) -> Vec<(u16, u16, String)> {
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).expect("terminal");
        terminal.draw(draw).expect("draw");
        let buffer = terminal.backend().buffer();
        let blank = ratatui::buffer::Cell::default();
        (0..6u16)
            .flat_map(|y| (0..20u16).map(move |x| (x, y)))
            .filter(|at| buffer[*at] != blank)
            .map(|(x, y)| (x, y, buffer[(x, y)].symbol().to_string()))
            .collect()
    }

    /// The cells the last row of a form writes when it is drawn on row `y`.
    fn last_row_on(text_box: Option<&InputSurface>, y: u16) -> Vec<(u16, u16, String)> {
        let hints = [(5, "Ctrl-S save"), (4, "Esc cancel")];
        cells_written(|frame| draw_keys_or_open_line(frame, CONTENT, y, text_box, &hints))
    }

    /// What `cells` of one row say from the content's left edge, a blank for
    /// each cell between them that was not written, without the blanks at the
    /// end.
    fn said(cells: &[(u16, u16, String)]) -> String {
        let mut text = String::new();
        let mut next = CONTENT.x;
        for (x, _, symbol) in cells {
            text.push_str(&" ".repeat(usize::from(x.saturating_sub(next))));
            text.push_str(symbol);
            next = x + 1;
        }
        text.trim_end().to_string()
    }

    /// Whether every one of `cells` is on row `y`, between the content's
    /// left and right edges.
    fn all_on_row(cells: &[(u16, u16, String)], y: u16) -> bool {
        let columns = CONTENT.x..CONTENT.x + CONTENT.width;
        cells
            .iter()
            .all(|(x, row, _)| *row == y && columns.contains(x))
    }

    #[test]
    fn the_last_row_of_a_form_writes_no_cell_on_the_row_under_the_content() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut field = crate::form_text::FormText::default();
        field.load(0, "alpha beta", FieldSpec::MULTILINE, false);
        for code in [KeyCode::Esc, KeyCode::Char(':')] {
            field.handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                FieldSpec::MULTILINE,
                false,
            );
        }
        for key in "noh".chars() {
            field.handle_key(
                KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                FieldSpec::MULTILINE,
                false,
            );
        }
        let text_box = field.surface();
        assert!(
            text_box.is_some_and(InputSurface::cmdline_open),
            "the line is open"
        );
        let last = CONTENT.y + CONTENT.height - 1;
        let under = CONTENT.y + CONTENT.height;

        let line = last_row_on(text_box, last);
        assert_eq!(said(&line), ":noh", "on the content's last row: the line");
        assert!(all_on_row(&line, last), "{line:?}");
        let keys = last_row_on(None, last);
        assert_eq!(said(&keys), "Ctrl-S save", "with no line open: the keys");
        assert!(all_on_row(&keys, last), "{keys:?}");

        let unguarded = cells_written(|frame| {
            frame.render_widget(
                Paragraph::new(":noh"),
                Rect::new(CONTENT.x, under, CONTENT.width, 1),
            );
        });
        assert_eq!(
            said(&unguarded),
            ":noh",
            "the screen has the row under the content, and a draw on it is seen"
        );
        assert_eq!(
            last_row_on(text_box, under),
            Vec::new(),
            "the open line is not drawn under the content"
        );
        assert_eq!(
            last_row_on(None, under),
            Vec::new(),
            "and neither are the keys"
        );
        assert_eq!(last_row_on(text_box, under + 9), Vec::new());
    }

    /// A text box in normal mode whose `:` line is open and holds `typed`.
    fn text_box_with_the_line(typed: &str) -> crate::form_text::FormText {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut field = crate::form_text::FormText::default();
        field.load(0, "alpha beta", FieldSpec::MULTILINE, false);
        let keys = [KeyCode::Esc, KeyCode::Char(':')]
            .into_iter()
            .chain(typed.chars().map(KeyCode::Char));
        for code in keys {
            field.handle_key(
                KeyEvent::new(code, KeyModifiers::NONE),
                FieldSpec::MULTILINE,
                false,
            );
        }
        assert!(field.cmdline_open(), "the line is open");
        field
    }

    /// The cells `draw_row` writes when it draws `a row` on row `y`.
    fn row_on(y: u16) -> Vec<(u16, u16, String)> {
        cells_written(|frame| draw_row(frame, CONTENT, y, "a row".to_string(), Style::default()))
    }

    #[test]
    fn a_row_above_the_content_or_under_it_is_written_by_neither_helper() {
        let field = text_box_with_the_line("noh");
        let text_box = field.surface();
        let above = CONTENT.y - 1;
        let under = CONTENT.bottom();

        let unguarded = cells_written(|frame| {
            frame.render_widget(
                Paragraph::new(":noh"),
                Rect::new(CONTENT.x, above, CONTENT.width, 1),
            );
        });
        assert_eq!(
            said(&unguarded),
            ":noh",
            "the screen has the row above the content, and a draw on it is seen"
        );
        assert!(all_on_row(&unguarded, above), "{unguarded:?}");
        assert_eq!(
            last_row_on(text_box, above),
            Vec::new(),
            "the open line is not drawn above the content"
        );
        assert_eq!(
            last_row_on(None, above),
            Vec::new(),
            "and neither are the keys"
        );

        for y in CONTENT.y..CONTENT.bottom() {
            let row = row_on(y);
            assert_eq!(said(&row), "a row", "row {y} is in the content");
            assert!(all_on_row(&row, y), "{row:?}");
        }
        assert_eq!(row_on(above), Vec::new(), "no row above the content");
        assert_eq!(row_on(under), Vec::new(), "and none under it");
    }

    #[test]
    fn a_content_that_ends_past_the_last_row_a_u16_counts_panics_in_neither_helper() {
        let content = Rect {
            x: 2,
            y: u16::MAX - 1,
            width: 12,
            height: 3,
        };
        assert_eq!(
            Rect::new(content.x, content.y, content.width, content.height).height,
            1,
            "`Rect::new` cuts the height, so the content is built field by field"
        );
        assert_eq!(content.bottom(), u16::MAX, "the bottom stops at the limit");
        let field = text_box_with_the_line("noh");
        let hints = [(5, "Ctrl-S save"), (4, "Esc cancel")];
        for y in [0, 3, u16::MAX - 2, u16::MAX - 1, u16::MAX] {
            let written = cells_written(|frame| {
                draw_row(frame, content, y, "a row".to_string(), Style::default());
                draw_keys_or_open_line(frame, content, y, field.surface(), &hints);
                draw_keys_or_open_line(frame, content, y, None, &hints);
            });
            assert_eq!(
                written,
                Vec::new(),
                "row {y}: no row of the content is on the screen"
            );
        }
    }

    #[test]
    fn the_last_row_of_a_form_keeps_the_cursor_of_a_line_longer_than_the_row_on_its_last_cell() {
        let typed = "s/alpha/beta/g";
        let field = text_box_with_the_line(typed);
        let last = CONTENT.bottom() - 1;
        let line = last_row_on(field.surface(), last);
        assert_eq!(
            said(&line),
            ":…ha/beta/g",
            "12 cells: the mark, then the end of the line"
        );
        assert!(all_on_row(&line, last), "{line:?}");
        assert_eq!(
            line.last(),
            Some(&(CONTENT.right() - 1, last, " ".to_string())),
            "the cursor's blank is the content's last cell"
        );

        let hints = [(5, "Ctrl-S save"), (4, "Esc cancel")];
        for width in 0..=20u16 {
            let content = Rect::new(0, 1, width, 3);
            let cells = cells_written(|frame| {
                draw_keys_or_open_line(frame, content, 3, field.surface(), &hints);
            });
            assert!(
                cells.iter().all(|(x, y, _)| *y == 3 && *x < width),
                "{width} cells: {cells:?}"
            );
            if width < 3 {
                continue;
            }
            let text: String = cells.iter().map(|(_, _, symbol)| symbol.as_str()).collect();
            if width > 15 {
                assert_eq!(text.trim_end(), ":s/alpha/beta/g", "{width} cells: it fits");
                continue;
            }
            let end = &typed[typed.len() + 3 - usize::from(width)..];
            assert_eq!(text, format!(":…{end} "), "{width} cells");
            assert_eq!(
                cells.last(),
                Some(&(width - 1, 3, " ".to_string())),
                "{width} cells: the cursor's blank is the row's last cell"
            );
        }
    }

    /// A pop-up that stands in the project `name` with the new-note form
    /// open, the project chosen on its Scope row or the personal scope.
    fn scoped(name: &str, for_project: bool) -> SeedMemoryInspector {
        let mut form = note("The hub builds.", None);
        form.for_project = for_project;
        SeedMemoryInspector {
            project: Some((uuid::Uuid::nil(), name.to_string())),
            noting: Some(form),
            ..SeedMemoryInspector::default()
        }
    }

    /// What a row read cell by cell says: the blank cell a wide character
    /// covers is left out.
    fn drawn_text(cells: &str) -> String {
        let mut text = String::new();
        let mut covered = 0;
        for ch in cells.chars() {
            if covered > 0 {
                covered -= 1;
                continue;
            }
            covered = navigator_layout::display_width(&ch.to_string()).saturating_sub(1);
            text.push(ch);
        }
        text
    }

    #[test]
    fn a_project_name_longer_than_the_scope_row_is_cut_with_its_mark_and_the_chosen_bracket_stays_on_screen()
     {
        let plain = "seedling-".repeat(8);
        let wide = "東京都港区".repeat(8);
        let wide_after_a_letter = format!("a{wide}");
        let sizes = [((40, 10), 32), ((80, 24), 72)];
        for name in [&plain, &wide, &wide_after_a_letter] {
            let start: String = name.chars().take(2).collect();
            for ((size, width), for_project) in sizes
                .into_iter()
                .flat_map(|size| [(size, false), (size, true)])
            {
                let case = format!("{name} on {size:?}, the project chosen: {for_project}");
                let (whole, head, short_row) = if for_project {
                    (
                        format!("  Scope   personal  [{name}]"),
                        format!("  Scope   personal  [{start}"),
                        "  Scope   personal  [seedling]",
                    )
                } else {
                    (
                        format!("  Scope  [personal]  {name} "),
                        format!("  Scope  [personal]  {start}"),
                        "  Scope  [personal]  seedling",
                    )
                };
                let rows = rows_of(&mut scoped(name, for_project), size);
                let short = rows_of(&mut scoped("seedling", for_project), size);
                assert_eq!(short[1], short_row, "{case}");

                assert!(rows[1].chars().count() <= width, "{case}: {rows:?}");
                let row = drawn_text(&rows[1]);
                let cells = navigator_layout::display_width(&row);
                assert!(
                    cells == width || cells + 1 == width,
                    "{case}: {cells} cells of {width}: {row:?}"
                );
                let kept = row
                    .strip_suffix('…')
                    .unwrap_or_else(|| panic!("{case}: no mark at the cut: {row:?}"));
                assert!(whole.starts_with(kept), "{case}: {row:?}");
                assert!(row.starts_with(&head), "{case}: {row:?}");

                assert_eq!(rows[0], short[0], "{case}");
                assert_eq!(rows[2..], short[2..], "{case}");
            }
        }
    }

    /// Screen widths that give the pop-up each content width from 8 to 31
    /// cells, each with that width. A screen under 20 columns is the pop-up
    /// itself (4 cells more than its content), 20 columns give the pop-up of
    /// 20 that no wider screen goes below until 25, and from 25 columns the
    /// content is 8 cells less than the screen.
    fn narrow_screens() -> Vec<(u16, usize)> {
        (12..=19)
            .map(|screen: u16| (screen, usize::from(screen) - 4))
            .chain([(20, 16)])
            .chain((25..=39).map(|screen: u16| (screen, usize::from(screen) - 8)))
            .collect()
    }

    /// A pop-up with the new-note form open: in the project `name` or in
    /// none, with the scope, the kind and the focus given.
    fn choosing(
        name: Option<&str>,
        for_project: bool,
        kind: SeedMemoryKind,
        focus: SeedMemoryNoteRow,
    ) -> SeedMemoryInspector {
        let mut form = note("The hub builds.", None);
        form.for_project = for_project;
        form.kind = kind;
        form.focus = focus;
        SeedMemoryInspector {
            project: name.map(|name| (uuid::Uuid::nil(), name.to_string())),
            noting: Some(form),
            ..SeedMemoryInspector::default()
        }
    }

    /// The Scope row with every choice, as it is written on a screen wide
    /// enough for it, and the name it has in brackets.
    fn scope_row(mark: &str, name: Option<&str>, for_project: bool) -> (String, String) {
        match (name, for_project) {
            (None, _) => (
                format!("{mark}Scope  [personal]  (no current project: personal only)"),
                "personal".to_string(),
            ),
            (Some(name), false) => (
                format!("{mark}Scope  [personal]  {name} "),
                "personal".to_string(),
            ),
            (Some(name), true) => (
                format!("{mark}Scope   personal  [{name}]"),
                name.to_string(),
            ),
        }
    }

    /// The Kind row with every choice, and the name it has in brackets.
    fn kind_row(mark: &str, kind: SeedMemoryKind) -> (String, String) {
        let choices = match kind {
            SeedMemoryKind::Fact => "[fact]  decision   obligation ",
            SeedMemoryKind::Decision => " fact  [decision]  obligation ",
            SeedMemoryKind::Obligation => " fact   decision  [obligation]",
        };
        (format!("{mark}Kind   {choices}"), kind.as_str().to_string())
    }

    /// The mark of `row` in a form whose focus is on `focus`.
    fn mark_of(row: SeedMemoryNoteRow, focus: SeedMemoryNoteRow) -> &'static str {
        if row == focus { "▸ " } else { "  " }
    }

    /// What holds of a Scope or Kind row drawn in `width` cells: it is no
    /// wider, it keeps its two-cell `mark`, it shows the `[` of the `chosen`
    /// choice and the first character of its name, it is one of its three
    /// forms whole or cut with `…`, and it is the row with every choice
    /// (`whole`, cut as every row is) wherever that shows the choice.
    fn assert_the_chosen_is_on_screen(
        cells: &str,
        width: usize,
        (mark, word): (&str, &str),
        (whole, chosen): (&str, &str),
        case: &str,
    ) {
        let row = drawn_text(cells);
        assert!(cells.chars().count() <= width, "{case}: {cells:?}");
        assert!(
            navigator_layout::display_width(&row) <= width,
            "{case}: {row:?}"
        );
        assert!(row.starts_with(mark), "{case}: the mark: {row:?}");
        let bracket = format!("[{chosen}]");
        let shown: String = bracket.chars().take(2).collect();
        assert!(
            row.contains(&shown),
            "{case}: the chosen choice's bracket and first character: {row:?}"
        );
        let forms = [
            whole.to_string(),
            format!("{mark}{word}{bracket}"),
            format!("{mark}{bracket}"),
        ];
        let cut = row.strip_suffix('…');
        assert!(
            forms.iter().any(
                |form| form.trim_end() == row || cut.is_some_and(|kept| form.starts_with(kept))
            ),
            "{case}: whole, or cut with its mark: {row:?}"
        );
        let with_every_choice = fit(whole, width);
        if !with_every_choice.contains(&shown) {
            return;
        }
        assert_eq!(
            row,
            with_every_choice.trim_end(),
            "{case}: the row with every choice shows the chosen one and is kept"
        );
    }

    #[test]
    fn at_every_content_width_from_8_to_31_the_scope_and_kind_rows_keep_the_chosen_choice_on_screen()
     {
        let plain = "seedling-".repeat(8);
        let wide = "東京都港区".repeat(8);
        let names = [
            None,
            Some("seedling"),
            Some(plain.as_str()),
            Some(wide.as_str()),
        ];
        let kinds = [
            (SeedMemoryKind::Fact, SeedMemoryNoteRow::Scope),
            (SeedMemoryKind::Decision, SeedMemoryNoteRow::Kind),
            (SeedMemoryKind::Obligation, SeedMemoryNoteRow::Text),
        ];
        for (screen, width) in narrow_screens() {
            for (name, for_project) in names
                .into_iter()
                .flat_map(|name| [(name, false), (name, true)])
            {
                for (kind, focus) in kinds {
                    let case = format!(
                        "{name:?}, for the project: {for_project}, {kind:?}, focus on {focus:?}, \
                         {width} cells on a screen of {screen}"
                    );
                    let mut inspector = choosing(name, for_project, kind, focus);
                    let rows = rows_of(&mut inspector, (screen, 10));
                    assert_eq!(rows.len(), 6, "{case}: {rows:?}");
                    assert_eq!(
                        rows[0].chars().count(),
                        width,
                        "{case}: the title is cut to the content's width: {rows:?}"
                    );

                    let mark = mark_of(SeedMemoryNoteRow::Scope, focus);
                    let (whole, chosen) = scope_row(mark, name, for_project);
                    assert_the_chosen_is_on_screen(
                        &rows[1],
                        width,
                        (mark, "Scope  "),
                        (whole.as_str(), chosen.as_str()),
                        &case,
                    );
                    let mark = mark_of(SeedMemoryNoteRow::Kind, focus);
                    let (whole, chosen) = kind_row(mark, kind);
                    assert_the_chosen_is_on_screen(
                        &rows[2],
                        width,
                        (mark, "Kind   "),
                        (whole.as_str(), chosen.as_str()),
                        &case,
                    );
                    assert_eq!(
                        rows[3],
                        format!("{}Text", mark_of(SeedMemoryNoteRow::Text, focus)),
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn at_8_16_and_21_cells_the_scope_and_kind_rows_drop_the_other_choices_and_then_their_word() {
        let drawn = [
            (
                (12, 8),
                ["  [pers…", "  [seed…", "  [pers…"],
                ["  [fact]", "  [deci…", "  [obli…"],
            ),
            (
                (20, 16),
                ["  Scope  [perso…", "  Scope  [seedl…", "  Scope  [perso…"],
                ["  Kind   [fact]…", "  Kind   [decis…", "  Kind   [oblig…"],
            ),
            (
                (29, 21),
                [
                    "  Scope  [personal] …",
                    "  Scope  [seedling]",
                    "  Scope  [personal] …",
                ],
                [
                    "  Kind   [fact]  dec…",
                    "  Kind    fact  [dec…",
                    "  Kind   [obligation]",
                ],
            ),
        ];
        let scopes = [
            (Some("seedling"), false),
            (Some("seedling"), true),
            (None, false),
        ];
        let kinds = [
            SeedMemoryKind::Fact,
            SeedMemoryKind::Decision,
            SeedMemoryKind::Obligation,
        ];
        for ((screen, width), scope_rows, kind_rows) in drawn {
            for ((name, for_project), kind, scope, kind_drawn) in
                (0..3).map(|at| (scopes[at], kinds[at], scope_rows[at], kind_rows[at]))
            {
                let mut inspector = choosing(name, for_project, kind, SeedMemoryNoteRow::Text);
                let rows = rows_of(&mut inspector, (screen, 10));
                assert_eq!(
                    rows[1..3],
                    [scope, kind_drawn],
                    "{width} cells on a screen of {screen}: {rows:?}"
                );
            }
        }
    }
}
