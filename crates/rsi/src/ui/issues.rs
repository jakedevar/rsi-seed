//! Dense first-class Issue workspace renderer.

use crate::app::App;
use crate::types::{
    IssueEditorMode, IssueWorkspaceDataKind, IssueWorkspaceFocus, IssueWorkspaceLoadState,
    IssueWorkspaceState, IssueWorkspaceTab,
};
use crate::ui::issue_detail::{self, operator_kind, priority_mark, status_mark};
use crate::ui::navigator_layout::{display_width, truncate_cells_with_ellipsis};
use crate::ui::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub fn render_issue_workspace(
    frame: &mut Frame,
    area: Rect,
    focused: bool,
    state: &mut IssueWorkspaceState,
    app: &App,
) {
    let chunks = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(area);
    let tab = |label: &'static str, which: IssueWorkspaceTab| -> Span<'static> {
        if state.active_tab == which {
            // Brackets and underline mark the active tab without colour.
            Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(theme::accent())
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )
        } else {
            Span::styled(
                format!(" {label} "),
                Style::default().fg(theme::dim_metadata()),
            )
        }
    };
    let project = state
        .project_id
        .and_then(|id| app.projects.iter().find(|project| project.id == id))
        .map(|project| project.name.as_str())
        .unwrap_or("No project");
    // The breadcrumb of #2237's workspace: where this view sits, then its tabs.
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    project.to_string(),
                    Style::default()
                        .fg(theme::green())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" / ", Style::default().fg(theme::overlay1())),
                Span::styled(
                    "Issues",
                    Style::default()
                        .fg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("   "),
                tab("Local", IssueWorkspaceTab::Local),
            ]),
            issue_signal_line(state),
        ]),
        chunks[0],
    );
    if state.project_id.is_none() {
        frame.render_widget(
            Paragraph::new(
                "NO PROJECT SELECTED\nChoose a project, then press r to refresh Issues.",
            )
            .block(theme::panel_block(focused).title(" Issues unavailable ")),
            chunks[1],
        );
        return;
    }
    match state.active_tab {
        IssueWorkspaceTab::Local => render_local(frame, chunks[1], focused, state, app),
    }
}

fn render_local(
    frame: &mut Frame,
    area: Rect,
    focused: bool,
    state: &mut IssueWorkspaceState,
    app: &App,
) {
    let regions = if state.local.inspector_open || state.transient.editor.is_some() {
        Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)]).split(area)
    } else {
        Layout::horizontal([Constraint::Percentage(100), Constraint::Percentage(0)]).split(area)
    };
    let table_area = regions[0];
    if state.board_view() {
        crate::ui::issue_board::render_issue_board(frame, table_area, focused, state);
        render_local_side(frame, regions[1], state, app);
        return;
    }
    let viewport_rows = table_area.height.saturating_sub(3) as usize;
    state.transient.local_viewport_rows = viewport_rows;
    let row_count = state
        .transient
        .current_page
        .as_ref()
        .map_or(0, |page| page.rows.len());
    let selected_row = state
        .local
        .selected_issue_id
        .and_then(|issue_id| {
            state
                .transient
                .current_page
                .as_ref()?
                .rows
                .iter()
                .position(|row| row.issue.id == issue_id)
        })
        .unwrap_or_else(|| state.local.selected_row.min(row_count.saturating_sub(1)));
    state.local.scroll_offset = selection_scroll_offset(
        state.local.scroll_offset,
        selected_row,
        row_count,
        viewport_rows,
    );
    let load_state = state.load_state(IssueWorkspaceDataKind::LocalPage);
    let load_error = state.data_error(IssueWorkspaceDataKind::LocalPage);
    let archive = match state.local.filters.archive {
        rsi_common::types::IssueArchiveFilterV1::Active => "Active",
        rsi_common::types::IssueArchiveFilterV1::Archived => "Archived",
        rsi_common::types::IssueArchiveFilterV1::All => "All",
    };
    let search = state
        .local
        .filters
        .query
        .as_deref()
        .map(|query| format!(" · search {query}"))
        .unwrap_or_default();
    let operator = if state.local.filters.operator_only() {
        " · ◆ operator only"
    } else {
        ""
    };
    let confirmation = state
        .transient
        .cancel_confirmation
        .as_ref()
        .map(|confirmation| format!(" · CANCEL #{} — press d again", confirmation.display_number))
        .or_else(|| {
            state
                .transient
                .archive_confirmation
                .as_ref()
                .map(|confirmation| {
                    format!(
                        " · ARCHIVE #{} — press Enter to confirm",
                        confirmation.display_number
                    )
                })
        })
        .unwrap_or_default();
    let retry = state
        .transient
        .mutation_retry_error
        .as_ref()
        .map(|_| " · WRITE UNKNOWN — Ctrl-Enter retries identical request")
        .unwrap_or_default();
    let mutation_failure = (state.transient.mutation_retry_error.is_none())
        .then(|| state.data_error(IssueWorkspaceDataKind::Mutation))
        .flatten()
        .map(|error| format!(" · WRITE FAILED — {error}"))
        .unwrap_or_default();
    let block = theme::panel_block(focused).title(format!(
        " Local [{} · {} · {archive}{search}{operator}]{}{confirmation}{retry}{mutation_failure} ",
        load_label(load_state),
        state
            .local
            .saved_view
            .map(|view| format!("{view:?}"))
            .unwrap_or_else(|| "Custom".to_string()),
        load_error
            .filter(|_| matches!(
                load_state,
                IssueWorkspaceLoadState::Stale
                    | IssueWorkspaceLoadState::Error
                    | IssueWorkspaceLoadState::AccessDenied
            ))
            .map(|error| format!(" · {error}"))
            .unwrap_or_default(),
    ));
    let Some(page) = &state.transient.current_page else {
        let message = match load_state {
            IssueWorkspaceLoadState::Loading => "Loading issues…",
            IssueWorkspaceLoadState::AccessDenied => "Access denied — operator authority required",
            IssueWorkspaceLoadState::Stale => "Stale — refreshing issues…",
            IssueWorkspaceLoadState::Error => load_error.unwrap_or("Issue workspace unavailable"),
            IssueWorkspaceLoadState::Fresh => "No issues",
        };
        frame.render_widget(Paragraph::new(message).block(block), table_area);
        render_local_side(frame, regions[1], state, app);
        return;
    };
    if page.rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No issues match this bounded view — press f or / to adjust filters")
                .block(block),
            table_area,
        );
        render_local_side(frame, regions[1], state, app);
        return;
    }
    let geometry = local_table_geometry(table_area.width.saturating_sub(2));
    let mut lines = vec![local_header_line(&geometry)];
    lines.extend(
        page.rows
            .iter()
            .skip(state.local.scroll_offset)
            .take(viewport_rows.max(1))
            .map(|row| {
                let selected = state.local.selected_issue_id == Some(row.issue.id);
                local_row_line(row, selected, focused, &geometry)
            }),
    );
    frame.render_widget(Paragraph::new(lines).block(block), table_area);
    render_local_side(frame, regions[1], state, app);
}

fn render_local_side(frame: &mut Frame, area: Rect, state: &mut IssueWorkspaceState, app: &App) {
    let standard = app.standard_editing();
    if let Some(editor) = state.transient.editor.as_mut() {
        editor.sync_text(standard);
    }
    if let Some(editor) = &state.transient.editor {
        let help = editor.help_key_opens_help(state.transient.pending_mutation.is_some(), standard);
        render_editor(frame, area, editor, help);
    } else if state.local.inspector_open {
        render_inspector(frame, area, state, app);
    }
}

fn render_inspector(frame: &mut Frame, area: Rect, state: &mut IssueWorkspaceState, app: &App) {
    let Some(issue_id) = state.local.selected_issue_id else {
        frame.render_widget(Paragraph::new("No issue selected"), area);
        return;
    };
    if state.transient.detail_cursor_issue != Some(issue_id) {
        state.transient.detail_cursor_issue = Some(issue_id);
        state.transient.detail_cursor = 0;
    }
    if state.transient.missing_selected_issue_id == Some(issue_id) {
        frame.render_widget(
            Paragraph::new(
                state
                    .data_error(IssueWorkspaceDataKind::SelectedIssue)
                    .unwrap_or("SELECTED ISSUE UNAVAILABLE — refresh Local to recover"),
            ),
            area,
        );
        return;
    }
    let issue = state
        .transient
        .selected_issue
        .as_ref()
        .filter(|issue| {
            state.transient.selected_issue_target == Some(issue_id) && issue.id == issue_id
        })
        .or_else(|| {
            state
                .transient
                .current_page
                .as_ref()
                .and_then(|page| page.rows.iter().find(|row| row.issue.id == issue_id))
                .map(|row| &row.issue)
        });
    let Some(issue) = issue else {
        frame.render_widget(
            Paragraph::new(
                state
                    .data_error(IssueWorkspaceDataKind::SelectedIssue)
                    .unwrap_or("Loading selected issue…"),
            ),
            area,
        );
        return;
    };
    let readiness = state
        .transient
        .current_page
        .as_ref()
        .and_then(|page| page.rows.iter().find(|row| row.issue.id == issue.id))
        .map(|row| match row.readiness {
            rsi_common::issue_workspace::IssueWorkspaceReadinessV1::Ready => "● Ready".to_string(),
            rsi_common::issue_workspace::IssueWorkspaceReadinessV1::Blocked => {
                format!("× Blocked by {} open", row.open_blocker_count)
            }
            rsi_common::issue_workspace::IssueWorkspaceReadinessV1::NotEligible => {
                "— Not eligible".to_string()
            }
        })
        .unwrap_or_else(|| "Loading".to_string());
    let issue_id_string = issue.id.to_string();
    let mut associated = app
        .sessions
        .values()
        .filter(|session| {
            session.session.issue_tracker_id.as_deref() == Some(issue_id_string.as_str())
        })
        .map(|session| (session.session.id, format!("{:?}", session.session.status)))
        .collect::<Vec<_>>();
    associated.sort_by_key(|(id, _)| *id);
    let associated = associated
        .into_iter()
        .map(|(id, status)| {
            format!(
                "{}{} {status}",
                if state.local.selected_associated_session_id == Some(id) {
                    "> "
                } else {
                    "  "
                },
                id
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let events = state
        .transient
        .events
        .iter()
        .filter(|_| state.transient.events_target == Some(issue_id))
        .map(|event| {
            format!(
                "{} {:?} {:?} {}",
                event.sequence,
                event.operation,
                event.actor_kind,
                event.occurred_at.to_rfc3339()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let events = if events.is_empty() {
        state
            .data_error(IssueWorkspaceDataKind::Events)
            .unwrap_or("none")
            .to_string()
    } else {
        events
    };
    let (events_after_sequence, events_next_after_sequence) =
        if state.transient.events_target == Some(issue_id) {
            (
                state.transient.events_after_sequence,
                state.transient.events_next_after_sequence,
            )
        } else {
            (None, None)
        };
    let tail = format!(
        "UUID: {}\nProject: {}\nArchive: {}\nInspector page: {:?} · Tab section · PageUp/PageDown bounded pages\nCreator session: {}\nCreated: {}\nUpdated: {}\nClosed: {}\nArchived: {}\nRow version: {}\nAssociated sessions: {}\nEvents [after={:?} next={:?}]:\n{}",
        issue.id,
        issue.project_id,
        if issue.archived_at.is_some() {
            "ARCHIVED"
        } else {
            "Active"
        },
        state.local.inspector_section,
        issue
            .created_by_session_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "operator".into()),
        issue.created_at.to_rfc3339(),
        issue.updated_at.to_rfc3339(),
        issue
            .closed_at
            .map(|time| time.to_rfc3339())
            .unwrap_or_else(|| "open".into()),
        issue
            .archived_at
            .map(|time| time.to_rfc3339())
            .unwrap_or_else(|| "active".into()),
        issue.row_version,
        if associated.is_empty() {
            "none"
        } else {
            &associated
        },
        events_after_sequence,
        events_next_after_sequence,
        events,
    );
    let number = issue.display_number;
    let (blocked_by, blocks) = issue_detail::state_dep_lists(state, issue_id);
    let expanded = |index: usize| state.transient.detail_expanded.contains(&(issue_id, index));
    let handoffs = issue_detail::state_handoffs(state, issue_id);
    let model = issue_detail::build(&issue_detail::DetailInput {
        issue,
        readiness,
        age: issue_age(issue.updated_at),
        blocked_by,
        blocks,
        handoffs,
        handoffs_total: if handoffs.is_empty() {
            0
        } else {
            state.transient.handoffs_total
        },
        handoffs_error: state
            .data_error(IssueWorkspaceDataKind::Handoffs)
            .map(str::to_string),
        cue: crate::ui::issue_cue::resumption_cue(
            issue,
            handoffs,
            crate::ui::issue_cue::board_card(state.transient.board.as_ref(), issue_id),
        ),
        cursor: state.transient.detail_cursor,
        expanded: &expanded,
        width: usize::from(area.width.saturating_sub(2)),
        tail,
    });
    let viewport_rows = area.height.saturating_sub(2) as usize;
    state.transient.inspector_viewport_rows = viewport_rows;
    let line_count = model.lines.len();
    // A key moved the cursor: bring its item into view.
    if std::mem::take(&mut state.transient.detail_follow)
        && let Some(&line) = model.item_lines.get(state.transient.detail_cursor)
    {
        let offset = state.local.inspector_scroll_offset;
        if line < offset {
            state.local.inspector_scroll_offset = line;
        } else if line + 2 > offset + viewport_rows {
            state.local.inspector_scroll_offset = (line + 3).saturating_sub(viewport_rows);
        }
    }
    state.local.inspector_scroll_offset = bounded_scroll_offset(
        state.local.inspector_scroll_offset,
        line_count,
        viewport_rows,
    );
    let inspector_focused = state.focus == IssueWorkspaceFocus::Inspector;
    frame.render_widget(
        Paragraph::new(model.lines)
            .scroll((
                state.local.inspector_scroll_offset.min(u16::MAX as usize) as u16,
                0,
            ))
            .block(theme::panel_block(inspector_focused).title(format!(" Inspector · #{number} "))),
        area,
    );
}

/// One labelled row of the Issue editor form.
struct EditorRow {
    label: String,
    value: String,
    /// The text field this row edits, when it is one.
    field: Option<usize>,
    /// The row that takes the leftover height (the Issue body).
    flex: bool,
    /// The bytes of `value` that are the hint's `? help` pointer, when the
    /// row shows it.
    pointer: Option<std::ops::Range<usize>>,
}

impl EditorRow {
    fn field(
        editor: &crate::types::IssueEditorState,
        index: usize,
        label: &str,
        value: String,
    ) -> Self {
        let marker = if editor.active_field == index {
            ">"
        } else {
            " "
        };
        let typed = editor
            .text_field_spec()
            .is_some()
            .then_some(index)
            .filter(|index| *index == editor.active_field);
        Self {
            label: format!("{marker} {label}: "),
            value,
            field: typed,
            flex: false,
            pointer: None,
        }
    }

    /// The hint row. `keys` ends with the keys line (`... · Esc cancel`);
    /// while a help key opens help the pointer follows it, and `tail` (the
    /// saving line, the reconciliation block, the error) follows unchanged.
    fn hint(keys: String, help: bool, tail: &str) -> Self {
        let pointer = help.then(|| keys.len() + 1..keys.len() + HELP_POINTER.len());
        let shown = if help { HELP_POINTER } else { "" };
        Self {
            label: String::new(),
            value: format!("{keys}{shown}{tail}"),
            field: None,
            flex: false,
            pointer,
        }
    }
}

/// What the keys line of the editor's hint ends with while a help key (`?`)
/// opens contextual help
/// ([`crate::types::IssueEditorState::help_key_opens_help`]).
const HELP_POINTER: &str = " · ? help";

/// How many blanks `line` starts with: what a continuation row of it is
/// indented by.
fn leading_blanks(line: &str) -> usize {
    line[..line.len() - line.trim_start().len()].chars().count()
}

/// The cells, as (row, column) inside a value area `width` cells wide, that
/// the characters in the bytes `range` of `value` start in. The rows of each
/// line are [`crate::ui::session::wrapped_line_rows`], the rows the text
/// area's drawing breaks the line into.
fn wrapped_cells(value: &str, width: usize, range: &std::ops::Range<usize>) -> Vec<(usize, usize)> {
    use crate::ui::session::wrapped_line_rows;

    let mut cells = Vec::new();
    let mut row = 0;
    let mut line_start = 0;
    for line in value.split('\n') {
        let indent = leading_blanks(line);
        for (index, chunk) in wrapped_line_rows(line, width).into_iter().enumerate() {
            let lead = if index == 0 { 0 } else { indent };
            cells.extend(
                line[chunk.clone()]
                    .char_indices()
                    .filter(|(at, _)| range.contains(&(line_start + chunk.start + at)))
                    .map(|(at, _)| {
                        let before = &line[chunk.start..chunk.start + at];
                        (row, lead + display_width(before))
                    }),
            );
            row += 1;
        }
        line_start += line.len() + 1;
    }
    cells
}

/// Give the cells of a hint row's `? help` pointer the hint colour, as the
/// prompt draws its own. `area` is where the row was drawn (a hint row has no
/// label). The row is drawn as one plain text, so the pointer's cells are
/// found by the breaks that text was wrapped at; a cell below the area was
/// not drawn and is left.
fn dim_help_pointer(frame: &mut Frame, area: Rect, row: &EditorRow) {
    let Some(pointer) = &row.pointer else {
        return;
    };
    let cells = wrapped_cells(&row.value, usize::from(area.width), pointer);
    let buffer = frame.buffer_mut();
    let drawn = cells
        .into_iter()
        .filter_map(|(y, x)| Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?)))
        .filter(|(x, y)| *x < area.width && *y < area.height);
    for (x, y) in drawn {
        buffer[(area.x + x, area.y + y)].set_fg(theme::overlay_hint());
    }
}

fn filter_value(editor: &crate::types::IssueEditorState, field: usize) -> String {
    let filters = editor.filter_draft.as_ref();
    if editor.active_field == field {
        return editor.dependency_text.clone();
    }
    match (filters, field) {
        (_, 0) => editor
            .filter_saved_view
            .map(|view| format!("{view:?}"))
            .unwrap_or_else(|| "Custom".to_string()),
        (Some(filters), 1) => filters.query.clone().unwrap_or_default(),
        (Some(filters), 2) => filters
            .statuses
            .iter()
            .map(|status| status.as_str())
            .collect::<Vec<_>>()
            .join(","),
        (Some(filters), 3) => filters
            .priorities
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(","),
        (Some(filters), 4) => format!("{:?}", filters.readiness),
        (Some(filters), 5) if filters.unassigned => "- (unassigned)".to_string(),
        (Some(filters), 5) => filters.assignee.clone().unwrap_or_default(),
        (Some(filters), 6) => filters.labels_all.join(","),
        (Some(filters), 7) => filters
            .provenance
            .iter()
            .map(|value| format!("{value:?}"))
            .collect::<Vec<_>>()
            .join(","),
        (Some(filters), 8) => format!("{:?}", filters.archive),
        _ => String::new(),
    }
}

/// Draw the editor form. `help` is whether a help key opens contextual help
/// now ([`crate::types::IssueEditorState::help_key_opens_help`]): the keys
/// line of the hint then ends with the `? help` pointer.
fn render_editor(
    frame: &mut Frame,
    area: Rect,
    editor: &crate::types::IssueEditorState,
    help: bool,
) {
    use crate::ui::form_field::{Field, field_rows, mode_spans, render_field};

    let error_suffix = editor
        .error
        .as_ref()
        .map(|error| format!("\n{error}"))
        .unwrap_or_default();
    let (mode, mut rows) = match editor.mode {
        IssueEditorMode::Filter => {
            let labels = [
                "Saved view",
                "Query",
                "Statuses",
                "Priorities",
                "Readiness",
                "Assignee (- = unassigned)",
                "Labels",
                "Provenance",
                "Archive",
            ];
            let mut rows: Vec<EditorRow> = labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    EditorRow::field(editor, index, label, filter_value(editor, index))
                })
                .collect();
            rows.push(EditorRow::hint(
                "\nTab fields · ↑/↓ choices · Enter select · Ctrl-Enter apply · Esc cancel"
                    .to_string(),
                help,
                &error_suffix,
            ));
            ("Filters", rows)
        }
        IssueEditorMode::Dependency { .. } => {
            let candidates = if editor.dependency_candidates.is_empty() {
                "  Loading or no matching candidates".to_string()
            } else {
                editor
                    .dependency_candidates
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        format!(
                            "{} #{} {} {}",
                            if index == editor.dependency_selected_row {
                                ">"
                            } else {
                                " "
                            },
                            row.issue.display_number,
                            row.issue.title,
                            row.issue.id
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let direction = match editor.dependency_direction {
                rsi_common::issue_workspace::IssueDependencyDirectionV1::BlockedBy => "Blocked by",
                rsi_common::issue_workspace::IssueDependencyDirectionV1::Blocks => "Blocks",
            };
            let rows = vec![
                EditorRow::field(editor, 0, "Direction", direction.to_string()),
                EditorRow::field(editor, 1, "Candidate query", editor.dependency_text.clone()),
                EditorRow::field(editor, 2, "Candidates", format!("\n{candidates}")),
                EditorRow::hint(
                    "\nTab fields · ↑/↓ choose · Enter select · Ctrl-Enter add · Ctrl-D remove · Esc cancel"
                        .to_string(),
                    help,
                    &error_suffix,
                ),
            ];
            ("Dependencies", rows)
        }
        IssueEditorMode::Create | IssueEditorMode::Edit { .. } | IssueEditorMode::Status { .. } => {
            let select_hint = if matches!(editor.mode, IssueEditorMode::Status { .. }) {
                " · Enter select status"
            } else {
                ""
            };
            let reconciliation = if editor.stale_conflict || editor.latest_issue.is_some() {
                format!(
                    "\n\nBase: {}\nLatest: {}\nDraft: title={} | body={} | priority={} | assignee={} | labels={} | status={}{}",
                    editor
                        .base_issue
                        .as_ref()
                        .map(issue_projection)
                        .unwrap_or_else(|| "new issue".to_string()),
                    editor
                        .latest_issue
                        .as_ref()
                        .map(issue_projection)
                        .unwrap_or_else(|| "loading matching Latest".to_string()),
                    editor.title,
                    editor.body,
                    editor
                        .priority
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "clear".to_string()),
                    editor.assignee.as_deref().unwrap_or("unassigned"),
                    if editor.labels.is_empty() {
                        "none".to_string()
                    } else {
                        editor.labels.join(",")
                    },
                    editor.status.map(issue_status_label).unwrap_or("—"),
                    if editor.stale_conflict {
                        "\nSAVE DISABLED — Ctrl-L reload or Ctrl-R rebase"
                    } else {
                        ""
                    },
                )
            } else {
                String::new()
            };
            let mut body = EditorRow::field(editor, 1, "Body", editor.body.clone());
            body.flex = true;
            let rows = vec![
                EditorRow::field(editor, 0, "Title", editor.title.clone()),
                body,
                EditorRow::field(
                    editor,
                    2,
                    "Priority",
                    editor
                        .priority
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "clear".into()),
                ),
                EditorRow::field(
                    editor,
                    3,
                    "Assignee",
                    editor
                        .assignee
                        .as_deref()
                        .unwrap_or("unassigned")
                        .to_string(),
                ),
                EditorRow::field(
                    editor,
                    4,
                    "Labels",
                    if editor.labels.is_empty() {
                        "none".to_string()
                    } else {
                        editor.labels.join(", ")
                    },
                ),
                EditorRow::hint(
                    format!(
                        "Status: {}\n\nTab/Shift-Tab fields{select_hint} · Ctrl-Enter save · Esc cancel",
                        editor.status.map(issue_status_label).unwrap_or("—"),
                    ),
                    help,
                    &format!(
                        "{}{reconciliation}{error_suffix}",
                        if editor.submitted {
                            "\nSaving immutable request…"
                        } else {
                            ""
                        },
                    ),
                ),
            ];
            (
                match editor.mode {
                    IssueEditorMode::Create => "Create",
                    IssueEditorMode::Edit { .. } => "Edit",
                    _ => "Status",
                },
                rows,
            )
        }
    };
    // The active field's live text replaces its plain value in the table.
    for row in &mut rows {
        if row.field.is_some() && editor.text.surface_for(editor.active_field).is_none() {
            row.field = None;
        }
    }

    let title_chars = editor.title.chars().count();
    let counter = (matches!(
        editor.mode,
        IssueEditorMode::Create | IssueEditorMode::Edit { .. }
    ) && title_chars >= crate::form_text::ISSUE_TITLE_COUNTER_FROM)
        .then(|| {
            Span::raw(format!(
                "Title {title_chars}/{} ",
                crate::form_text::ISSUE_TITLE_LIMIT
            ))
        });
    let mut title = vec![Span::raw(format!(" {mode} Issue "))];
    if editor.text_field_spec().is_some() && editor.text.surface_for(editor.active_field).is_some()
    {
        let around = title[0].width() + 1 + counter.as_ref().map_or(0, Span::width);
        let cells = usize::from(area.width.saturating_sub(2)).saturating_sub(around);
        title.extend(mode_spans(
            editor.text.mode_label(),
            editor.text.surface(),
            cells,
        ));
        title.push(Span::raw(" "));
    }
    title.extend(counter);
    let block = theme::panel_block(true).title(Line::from(title));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let last = rows.len().saturating_sub(1);
    let fields: Vec<Field<'_>> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| Field {
            label: row.label.clone(),
            label_style: if row.field.is_some() {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
            value: &row.value,
            surface: row.field.and_then(|field| editor.text.surface_for(field)),
            min_rows: if row.flex { 3 } else { 1 },
            max_rows: if row.flex || index == last { 400 } else { 6 },
        })
        .collect();
    let mut heights: Vec<u16> = fields
        .iter()
        .map(|field| field_rows(field, inner.width))
        .collect();
    let mut excess = heights.iter().sum::<u16>().saturating_sub(inner.height);
    // The body gives up height first, then the trailing hint block.
    let shrink_order = rows
        .iter()
        .position(|row| row.flex)
        .into_iter()
        .chain((last > 0).then_some(last));
    for index in shrink_order {
        let floor = if rows[index].flex { 3 } else { 1 };
        let cut = excess.min(heights[index].saturating_sub(floor));
        heights[index] -= cut;
        excess -= cut;
    }
    let mut y = inner.y;
    let bottom = inner.y + inner.height;
    for ((field, row), height) in fields.iter().zip(&rows).zip(heights) {
        if y >= bottom {
            break;
        }
        let height = height.min(bottom - y);
        let field_area = Rect::new(inner.x, y, inner.width, height);
        render_field(frame, field_area, field, theme::root_bg());
        dim_help_pointer(frame, field_area, row);
        y += height;
    }
}

fn issue_projection(issue: &rsi_common::types::Issue) -> String {
    format!(
        "v{} title={} | body={} | priority={} | assignee={} | labels={} | status={}",
        issue.row_version,
        issue.title,
        issue.body,
        issue
            .priority
            .map(|value| value.to_string())
            .unwrap_or_else(|| "—".to_string()),
        issue.assignee.as_deref().unwrap_or("unassigned"),
        if issue.labels.is_empty() {
            "none".to_string()
        } else {
            issue.labels.join(",")
        },
        issue_status_label(issue.status),
    )
}

pub(crate) fn issue_age(updated_at: chrono::DateTime<chrono::Utc>) -> String {
    let seconds = chrono::Utc::now()
        .signed_duration_since(updated_at)
        .num_seconds()
        .max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn issue_status_label(status: rsi_common::types::IssueStatus) -> &'static str {
    match status {
        rsi_common::types::IssueStatus::Open => "Open",
        rsi_common::types::IssueStatus::InProgress => "In progress",
        rsi_common::types::IssueStatus::Closed => "Closed",
        rsi_common::types::IssueStatus::Cancelled => "Cancelled",
    }
}

/// The columns of the Local list, in screen order. Optional ones drop from the
/// right as the terminal narrows; the number, state and title always stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalColumn {
    Number,
    State,
    Priority,
    Ready,
    Labels,
    Title,
    Owner,
    Age,
}

impl LocalColumn {
    fn header(self, compact_state: bool) -> &'static str {
        match self {
            Self::Number => "#",
            Self::State if compact_state => "S",
            Self::State => "STATE",
            Self::Priority => "P",
            Self::Ready => "READY",
            Self::Labels => "LABELS",
            Self::Title => "TITLE",
            Self::Owner => "OWNER",
            Self::Age => "AGE",
        }
    }

    /// Width in cells; the title takes whatever is left.
    fn width(self, compact_state: bool) -> usize {
        match self {
            Self::Number => 7,
            Self::State if compact_state => 1,
            Self::State => 13,
            Self::Priority => 2,
            Self::Ready => 14,
            Self::Labels => 18,
            Self::Title => 0,
            Self::Owner => 12,
            Self::Age => 4,
        }
    }
}

/// Cells before the first column: the selection rail, the operator marker and a gap.
const LOCAL_LEAD_WIDTH: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalTableGeometry {
    columns: Vec<LocalColumn>,
    compact_state: bool,
    title_width: usize,
}

fn local_table_geometry(width: u16) -> LocalTableGeometry {
    let width = usize::from(width);
    let compact_state = width < 44;
    let mut columns = vec![LocalColumn::Number, LocalColumn::State];
    if width >= 44 {
        columns.push(LocalColumn::Priority);
    }
    if width >= 84 {
        columns.push(LocalColumn::Ready);
    }
    if width >= 104 {
        columns.push(LocalColumn::Labels);
    }
    columns.push(LocalColumn::Title);
    if width >= 130 {
        columns.push(LocalColumn::Owner);
    }
    if width >= 60 {
        columns.push(LocalColumn::Age);
    }
    let fixed = LOCAL_LEAD_WIDTH
        + columns.len().saturating_sub(1)
        + columns
            .iter()
            .map(|column| column.width(compact_state))
            .sum::<usize>();
    LocalTableGeometry {
        columns,
        compact_state,
        title_width: width.saturating_sub(fixed).max(8),
    }
}

impl LocalTableGeometry {
    fn width_of(&self, column: LocalColumn) -> usize {
        match column {
            LocalColumn::Title => self.title_width,
            other => other.width(self.compact_state),
        }
    }
}

/// `text` cut to `width` cells with a trailing `…`, then padded to exactly `width`.
fn fit(text: &str, width: usize) -> String {
    let cut = truncate_cells_with_ellipsis(text, width);
    let pad = width.saturating_sub(display_width(&cut));
    format!("{cut}{}", " ".repeat(pad))
}

fn local_header_line(geometry: &LocalTableGeometry) -> Line<'static> {
    let style = Style::default()
        .fg(theme::table_header_text())
        .add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::raw(" ".repeat(LOCAL_LEAD_WIDTH))];
    for (index, column) in geometry.columns.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            fit(
                column.header(geometry.compact_state),
                geometry.width_of(*column),
            ),
            style,
        ));
    }
    Line::from(spans)
}

/// One Issue's list row: selection rail, operator marker, then the aligned
/// cells. Every colour sits beside a glyph or a word, so nothing is colour-only.
fn local_row_line(
    row: &rsi_common::issue_workspace::IssueWorkspaceRowV1,
    selected: bool,
    focused: bool,
    geometry: &LocalTableGeometry,
) -> Line<'static> {
    use rsi_common::issue_workspace::IssueWorkspaceReadinessV1 as Readiness;
    let issue = &row.issue;
    let bg = selected.then(theme::selected_row_bg);
    let on = |style: Style| bg.map_or(style, |bg| style.bg(bg));
    let rail = match (selected, focused) {
        (true, true) => "▌",
        (true, false) => "│",
        _ => " ",
    };
    let mut spans = vec![Span::styled(
        rail,
        on(Style::default()
            .fg(theme::active_row_rail())
            .add_modifier(Modifier::BOLD)),
    )];
    // The number leads every row, bold, so it can be found at a glance (#2381).
    // An operator request or decision also carries a marker glyph.
    spans.push(match operator_kind(&issue.labels) {
        Some(kind) => Span::styled(
            kind.glyph(),
            on(Style::default()
                .fg(theme::warning_status())
                .add_modifier(Modifier::BOLD)),
        ),
        None => Span::styled(" ", on(Style::default())),
    });
    spans.push(Span::styled(" ", on(Style::default())));
    let (glyph, word, status_color) = status_mark(issue.status);
    let finished = matches!(
        issue.status,
        rsi_common::types::IssueStatus::Closed | rsi_common::types::IssueStatus::Cancelled
    );
    for (index, column) in geometry.columns.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" ", on(Style::default())));
        }
        let width = geometry.width_of(*column);
        let (text, style) = match column {
            LocalColumn::Number => (
                format!("#{}", issue.display_number),
                Style::default()
                    .fg(theme::text())
                    .add_modifier(Modifier::BOLD),
            ),
            LocalColumn::State => {
                let glyph = if issue.archived_at.is_some() {
                    crate::ui::glyphs::ARCHIVING
                } else {
                    glyph
                };
                let text = if geometry.compact_state {
                    glyph.to_string()
                } else {
                    format!("{glyph} {word}")
                };
                (text, Style::default().fg(status_color))
            }
            LocalColumn::Priority => {
                let (text, color) = priority_mark(issue.priority);
                (text, Style::default().fg(color))
            }
            LocalColumn::Ready => match row.readiness {
                Readiness::Ready => (
                    "● Ready".to_string(),
                    Style::default().fg(theme::status_running()),
                ),
                Readiness::Blocked => (
                    "× Blocked".to_string(),
                    Style::default().fg(theme::error_status()),
                ),
                Readiness::NotEligible => (
                    "— Not eligible".to_string(),
                    Style::default().fg(theme::dim_metadata()),
                ),
            },
            LocalColumn::Labels => {
                let mut labels = issue.labels.clone();
                // The operator labels come first so they survive truncation.
                labels.sort_by_key(|label| {
                    !(label == crate::types::OPERATOR_REQUEST_LABEL
                        || label == crate::types::OPERATOR_DECISION_LABEL)
                });
                let color = if operator_kind(&issue.labels).is_some() {
                    theme::warning_status()
                } else {
                    theme::count_text()
                };
                (labels.join(" "), Style::default().fg(color))
            }
            LocalColumn::Title => {
                let mut style = Style::default().fg(if finished {
                    theme::dim_metadata()
                } else {
                    theme::text()
                });
                if selected {
                    style = style.add_modifier(Modifier::BOLD);
                }
                (issue.title.clone(), style)
            }
            LocalColumn::Owner => (
                issue.assignee.clone().unwrap_or_else(|| "—".to_string()),
                Style::default().fg(theme::dim_metadata()),
            ),
            LocalColumn::Age => (
                issue_age(issue.updated_at),
                Style::default().fg(theme::time_text()),
            ),
        };
        spans.push(Span::styled(fit(&text, width), on(style)));
    }
    let line = Line::from(spans);
    match bg {
        Some(bg) => line.style(Style::default().bg(bg)),
        None => line,
    }
}

/// The second header row over the board, with or without a table page: how
/// many Issues the loaded board holds as blocked, from its own Blocked
/// column. Empty when it holds none, and while the board is not read yet.
/// Nothing in it is counted from the table page: the page is not refreshed
/// while the board is the active view, and the board is not read with the
/// table's filters. It does not ask whether the board is the active view:
/// [`issue_signal_line`], its one caller, does.
fn board_only_signal_line(state: &IssueWorkspaceState) -> Line<'static> {
    use rsi_common::issue_workspace::IssueBoardColumnV1;
    let Some(board) = state.transient.board.as_ref() else {
        return Line::default();
    };
    let blocked = crate::types::issue_board_page(board, IssueBoardColumnV1::Blocked)
        .map_or(0, |column| {
            usize::try_from(column.total).unwrap_or(usize::MAX)
        });
    if blocked == 0 {
        return Line::default();
    }
    Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("× {blocked} blocked"),
            Style::default().fg(theme::error_status()),
        ),
    ])
}

/// The second header row: how many Issues this page holds and how many of them
/// the operator asked for, each count beside its glyph and word. Over the
/// board it is the board's own row.
fn issue_signal_line(state: &IssueWorkspaceState) -> Line<'static> {
    use rsi_common::issue_workspace::IssueWorkspaceReadinessV1 as Readiness;
    if state.board_view() {
        return board_only_signal_line(state);
    }
    let dim = Style::default().fg(theme::dim_metadata());
    let Some(page) = state
        .transient
        .current_page
        .as_ref()
        .filter(|_| state.active_tab == IssueWorkspaceTab::Local)
    else {
        return Line::default();
    };
    let count = |kind| {
        page.rows
            .iter()
            .filter(|row| operator_kind(&row.issue.labels) == Some(kind))
            .count()
    };
    let requests = count(issue_detail::OperatorKind::Request);
    let decisions = count(issue_detail::OperatorKind::Decision);
    let blocked = page
        .rows
        .iter()
        .filter(|row| row.readiness == Readiness::Blocked)
        .count();
    let hot = Style::default()
        .fg(theme::warning_status())
        .add_modifier(Modifier::BOLD);
    let reviews = page
        .rows
        .iter()
        .filter(|row| rsi_common::global_manager::is_review_issue(&row.issue.labels))
        .count();
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            (page.rows.len() - reviews).to_string(),
            Style::default()
                .fg(theme::text())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" on this page", dim),
    ];
    if reviews > 0 {
        spans.push(Span::styled(" · ", dim));
        spans.push(Span::styled(
            format!("{reviews} review{}", if reviews == 1 { "" } else { "s" }),
            dim,
        ));
    }
    if requests > 0 {
        spans.push(Span::styled(" · ", dim));
        spans.push(Span::styled(
            format!(
                "{} {requests} operator request{}",
                issue_detail::OperatorKind::Request.glyph(),
                if requests == 1 { "" } else { "s" }
            ),
            hot,
        ));
    }
    if decisions > 0 {
        spans.push(Span::styled(" · ", dim));
        spans.push(Span::styled(
            format!(
                "{} {decisions} operator decision{}",
                issue_detail::OperatorKind::Decision.glyph(),
                if decisions == 1 { "" } else { "s" }
            ),
            hot,
        ));
    }
    if blocked > 0 {
        spans.push(Span::styled(" · ", dim));
        spans.push(Span::styled(
            format!("× {blocked} blocked"),
            Style::default().fg(theme::error_status()),
        ));
    }
    if state.local.filters.operator_only() {
        spans.push(Span::styled(" · ", dim));
        spans.push(Span::styled("◆ operator only", hot));
    }
    Line::from(spans)
}

fn selection_scroll_offset(
    current: usize,
    selected: usize,
    row_count: usize,
    viewport_rows: usize,
) -> usize {
    if row_count == 0 || viewport_rows == 0 {
        return 0;
    }
    let max_offset = row_count.saturating_sub(viewport_rows);
    let mut offset = current.min(max_offset);
    if selected < offset {
        offset = selected;
    } else if selected >= offset.saturating_add(viewport_rows) {
        offset = selected.saturating_add(1).saturating_sub(viewport_rows);
    }
    offset.min(max_offset)
}

fn bounded_scroll_offset(current: usize, line_count: usize, viewport_rows: usize) -> usize {
    if viewport_rows == 0 {
        0
    } else {
        current.min(line_count.saturating_sub(viewport_rows))
    }
}

fn load_label(state: IssueWorkspaceLoadState) -> &'static str {
    match state {
        IssueWorkspaceLoadState::Loading => "Loading",
        IssueWorkspaceLoadState::Fresh => "Fresh",
        IssueWorkspaceLoadState::Stale => "Stale",
        IssueWorkspaceLoadState::Error => "Error",
        IssueWorkspaceLoadState::AccessDenied => "Access denied",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::app_test_helpers::with_session_list;
    use crate::types::IssueWorkspaceState;
    use ratatui::{Terminal, backend::TestBackend};
    use rsi_common::issue_workspace::{
        IssueWorkspacePageV1, IssueWorkspaceReadinessV1, IssueWorkspaceRowV1,
    };
    use rsi_common::types::{Issue, IssueStatus};
    use uuid::Uuid;

    fn issue(project_id: Uuid, issue_id: Uuid) -> Issue {
        let now = chrono::Utc::now();
        Issue {
            id: issue_id,
            project_id,
            display_number: 184,
            title: "Recurring jobs skip cadence".to_string(),
            body: "Full visible issue body".to_string(),
            status: IssueStatus::InProgress,
            priority: Some(1),
            labels: vec!["scheduler".to_string(), "reliability".to_string()],
            assignee: Some("jake".to_string()),
            created_by_session_id: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            archived_at: None,
            row_version: 7,
        }
    }

    fn render_text(app: &crate::app::App, state: &IssueWorkspaceState, width: u16) -> String {
        let mut state = state.clone();
        render_text_mut(app, &mut state, width, 60)
    }

    fn render_text_mut(
        app: &crate::app::App,
        state: &mut IssueWorkspaceState,
        width: u16,
        height: u16,
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| {
                render_issue_workspace(frame, frame.area(), true, state, app);
            })
            .expect("render Issues workspace");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    /// The second header row of the workspace drawn `width` cells wide,
    /// without the blanks at its end.
    fn signal_row(app: &crate::app::App, state: &IssueWorkspaceState, width: u16) -> String {
        let mut state = state.clone();
        let mut terminal = Terminal::new(TestBackend::new(width, 60)).expect("test terminal");
        terminal
            .draw(|frame| {
                render_issue_workspace(frame, frame.area(), true, &mut state, app);
            })
            .expect("render Issues workspace");
        let buffer = terminal.backend().buffer();
        let row: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
        row.trim_end().to_string()
    }

    #[test]
    fn local_table_geometry_keeps_header_cell_and_constraint_counts_exact() {
        let project_id = Uuid::new_v4();
        let row = IssueWorkspaceRowV1 {
            issue: issue(project_id, Uuid::new_v4()),
            readiness: IssueWorkspaceReadinessV1::Ready,
            open_blocker_count: 0,
            dependent_count: 0,
        };
        use LocalColumn::*;
        for (width, expected) in [
            (40, vec![Number, State, Title]),
            (50, vec![Number, State, Priority, Title]),
            (70, vec![Number, State, Priority, Title, Age]),
            (90, vec![Number, State, Priority, Ready, Title, Age]),
            (
                110,
                vec![Number, State, Priority, Ready, Labels, Title, Age],
            ),
            (
                140,
                vec![Number, State, Priority, Ready, Labels, Title, Owner, Age],
            ),
        ] {
            let geometry = local_table_geometry(width);
            assert_eq!(geometry.columns, expected, "width {width}");
            let header = local_header_line(&geometry);
            let line = local_row_line(&row, true, true, &geometry);
            // Header and row are the same width, and both fit the terminal.
            assert_eq!(line.width(), header.width(), "width {width}");
            assert!(header.width() <= usize::from(width), "width {width}");
        }
    }

    /// A dependency removed outside the terminal leaves the table page with a
    /// Blocked row; the board, read after it, holds none. The header over the
    /// board counts what the board holds.
    #[test]
    fn the_header_over_the_board_counts_the_boards_blocked_column() {
        use rsi_common::issue_workspace::{
            IssueBoardColumnPageV1, IssueBoardColumnV1, IssueBoardV1,
        };
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: issue(project_id, Uuid::new_v4()),
                readiness: IssueWorkspaceReadinessV1::Blocked,
                open_blocker_count: 1,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let board = |blocked: u64| IssueBoardV1 {
            project_id,
            generated_at: chrono::Utc::now(),
            limit: 50,
            done_window_hours: 168,
            columns: vec![IssueBoardColumnPageV1 {
                column: IssueBoardColumnV1::Blocked,
                total: blocked,
                cards: Vec::new(),
                next_cursor: None,
            }],
        };

        // The table counts its own page.
        assert!(render_text(&app, &state, 180).contains("× 1 blocked"));
        assert_eq!(
            signal_row(&app, &state, 180),
            " 1 on this page · × 1 blocked"
        );

        // The board with nothing blocked: the row is empty.
        state.local.view = crate::types::IssueLocalView::Board;
        state.transient.board = Some(board(0));
        let text = render_text(&app, &state, 180);
        assert_eq!(signal_row(&app, &state, 180), "", "{text}");
        assert!(!text.contains("blocked"), "{text}");

        // The board with two blocked cards: the row says two, and no more.
        state.transient.board = Some(board(2));
        assert!(render_text(&app, &state, 180).contains("× 2 blocked"));
        assert_eq!(signal_row(&app, &state, 180), " × 2 blocked");

        // A board not read yet: the row is empty.
        state.transient.board = None;
        assert_eq!(signal_row(&app, &state, 180), "");
    }

    /// The board opened before any table page loaded: the header still counts
    /// the board's Blocked column.
    #[test]
    fn the_header_over_a_loaded_board_counts_blocked_before_any_table_page_loads() {
        use rsi_common::issue_workspace::{
            IssueBoardColumnPageV1, IssueBoardColumnV1, IssueBoardV1,
        };
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        assert!(state.transient.current_page.is_none());
        state.local.view = crate::types::IssueLocalView::Board;
        let board = |blocked: u64| IssueBoardV1 {
            project_id,
            generated_at: chrono::Utc::now(),
            limit: 50,
            done_window_hours: 168,
            columns: vec![IssueBoardColumnPageV1 {
                column: IssueBoardColumnV1::Blocked,
                total: blocked,
                cards: Vec::new(),
                next_cursor: None,
            }],
        };

        // A board not read yet: nothing to count.
        let text = render_text(&app, &state, 180);
        assert!(!text.contains("blocked"), "{text}");

        state.transient.board = Some(board(3));
        let text = render_text(&app, &state, 180);
        assert!(text.contains("× 3 blocked"), "{text}");

        // Nothing blocked: the header says nothing.
        state.transient.board = Some(board(0));
        let text = render_text(&app, &state, 180);
        assert!(!text.contains("blocked"), "{text}");
    }

    #[test]
    fn issue_workspace_populated_wide_and_narrow_render_positive_identity() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let issue = issue(project_id, issue_id);
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.selected_issue_id = Some(issue_id);
        state.local.inspector_open = true;
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        state.transient.selected_issue_target = Some(issue_id);
        state.transient.selected_issue = Some(issue.clone());
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 2,
            }],
            previous_cursor: None,
            next_cursor: None,
        });

        let wide = render_text(&app, &state, 180);
        assert!(wide.contains("#184"));
        assert!(wide.contains("Recurring jobs skip cadence"));
        assert!(wide.contains("● Ready"));
        assert!(wide.contains(&issue_id.to_string()));
        assert!(wide.contains("Full visible issue body"));
        assert!(wide.contains("Row version: 7"));

        state.local.inspector_open = false;
        let dense = render_text(&app, &state, 160);
        assert!(dense.contains("#"));
        assert!(dense.contains("P"));
        assert!(dense.contains("STATE"));
        assert!(dense.contains("READY"));
        assert!(dense.contains("TITLE"));
        assert!(dense.contains("OWNER"));
        assert!(dense.contains("AGE"));
        assert!(dense.contains("jake"));
        let narrow = render_text(&app, &state, 70);
        assert!(narrow.contains("#184"));
        assert!(narrow.contains("STATE"));
        assert!(narrow.contains("TITLE"));
        assert!(narrow.contains("AGE"));
        assert!(narrow.contains("◐ In progress"));
        assert!(narrow.contains("Recurring"));
        let medium = render_text(&app, &state, 100);
        assert!(medium.contains("READY"));
        assert!(medium.contains("● Ready"));
        let very_narrow = render_text(&app, &state, 36);
        assert!(very_narrow.contains("#184"));
        assert!(very_narrow.contains("Recurring"));
    }

    #[test]
    fn short_viewports_keep_local_selection_visible_and_offsets_durable() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        let local_rows = (0..10)
            .map(|index| {
                let mut value = issue(project_id, Uuid::new_v4());
                value.display_number = 200 + index;
                value.title = format!("Viewport local identity {index}");
                IssueWorkspaceRowV1 {
                    issue: value,
                    readiness: IssueWorkspaceReadinessV1::Ready,
                    open_blocker_count: 0,
                    dependent_count: 0,
                }
            })
            .collect::<Vec<_>>();
        state.local.selected_row = 9;
        state.local.selected_issue_id = Some(local_rows[9].issue.id);
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: local_rows,
            previous_cursor: None,
            next_cursor: None,
        });
        let local = render_text_mut(&app, &mut state, 96, 9);
        assert_eq!(state.transient.local_viewport_rows, 4);
        assert_eq!(state.local.scroll_offset, 6);
        assert!(local.contains("Viewport local identity 9"));
        state.transient.current_page.as_mut().unwrap().rows[9]
            .issue
            .title = "Viewport refreshed identity 9".to_string();
        let local_refreshed = render_text_mut(&app, &mut state, 96, 9);
        assert_eq!(state.local.scroll_offset, 6);
        assert!(local_refreshed.contains("Viewport refreshed identity 9"));
    }

    #[tokio::test]
    async fn top_level_render_persists_local_viewport_from_the_cloned_split_tree() {
        let mut app = with_session_list(0);
        let project_id = Uuid::new_v4();
        app.tabs[app.active_tab].project_id = Some(project_id);
        let pane_id = app.open_or_focus_issues();
        let rows = (0..9)
            .map(|index| {
                let mut value = issue(project_id, Uuid::new_v4());
                value.display_number = 400 + index;
                value.title = format!("Viewport row {index}");
                IssueWorkspaceRowV1 {
                    issue: value,
                    readiness: IssueWorkspaceReadinessV1::Ready,
                    open_blocker_count: 0,
                    dependent_count: 0,
                }
            })
            .collect::<Vec<_>>();
        if let Some(crate::types::Pane::Issues(state)) =
            app.active_tab_mut().layout.find_pane_mut(pane_id)
        {
            state.local.selected_row = 8;
            state.local.selected_issue_id = Some(rows[8].issue.id);
            state.transient.current_page = Some(IssueWorkspacePageV1 {
                rows,
                previous_cursor: None,
                next_cursor: None,
            });
            state
                .data_state_mut(IssueWorkspaceDataKind::LocalPage)
                .load_state = IssueWorkspaceLoadState::Fresh;
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 10)).expect("test terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .expect("render application");
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        let state = match app.active_tab().layout.find_pane(pane_id) {
            Some(crate::types::Pane::Issues(state)) => state,
            _ => panic!("Issues pane"),
        };
        assert_eq!(state.transient.local_viewport_rows, 4);
        assert_eq!(state.local.scroll_offset, 5);
        assert!(rendered.contains("Viewport row 8"));
    }

    #[test]
    fn short_inspector_views_scroll_to_positive_lower_fields() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let selected = issue(project_id, issue_id);
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.focus = crate::types::IssueWorkspaceFocus::Inspector;
        state.local.inspector_open = true;
        state.local.inspector_scroll_offset = usize::MAX;
        state.local.selected_issue_id = Some(issue_id);
        state.transient.selected_issue_target = Some(issue_id);
        state.transient.selected_issue = Some(selected.clone());
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: selected,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let inspector = render_text_mut(&app, &mut state, 180, 10);
        assert!(state.local.inspector_scroll_offset > 0);
        assert_eq!(state.transient.inspector_viewport_rows, 6);
        assert!(inspector.contains("Row version: 7"));
        assert!(inspector.contains("Associated sessions: none"));
        assert!(inspector.contains("Events ["));
    }

    #[test]
    fn issue_workspace_empty_loading_stale_error_and_denied_are_textually_distinct() {
        let app = with_session_list(0);
        let mut state = IssueWorkspaceState::new(Some(Uuid::new_v4()));
        for (load_state, visible) in [
            (IssueWorkspaceLoadState::Loading, "Loading issues"),
            (IssueWorkspaceLoadState::Stale, "Stale"),
            (IssueWorkspaceLoadState::AccessDenied, "Access denied"),
        ] {
            state
                .data_state_mut(IssueWorkspaceDataKind::LocalPage)
                .load_state = load_state;
            let text = render_text(&app, &state, 90);
            assert!(text.contains(visible));
        }
        let data = state.data_state_mut(IssueWorkspaceDataKind::LocalPage);
        data.load_state = IssueWorkspaceLoadState::Error;
        data.error = Some("Visible recovery error".to_string());
        assert!(render_text(&app, &state, 90).contains("Visible recovery error"));
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: Vec::new(),
            previous_cursor: None,
            next_cursor: None,
        });
        let empty = render_text(&app, &state, 90);
        assert!(empty.contains("Local [Fresh · Custom · Active]"));
        assert!(empty.contains("No issues match this bounded view"));
    }

    #[test]
    fn missing_selected_issue_renders_named_recovery_beside_last_local_row() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let disappearing = issue(project_id, issue_id);
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.selected_issue_id = Some(issue_id);
        state.local.inspector_open = true;
        state.transient.missing_selected_issue_id = Some(issue_id);
        state.transient.selected_issue_target = Some(issue_id);
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: disappearing,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let local = state.data_state_mut(IssueWorkspaceDataKind::LocalPage);
        local.load_state = IssueWorkspaceLoadState::Fresh;
        local.last_good_ms = Some(1);
        let selected = state.data_state_mut(IssueWorkspaceDataKind::SelectedIssue);
        selected.load_state = IssueWorkspaceLoadState::Error;
        selected.error = Some("SELECTED ISSUE UNAVAILABLE — refresh Local to recover".to_string());

        let rendered = render_text(&app, &state, 180);
        assert!(rendered.contains("Recurring jobs skip cadence"));
        assert!(rendered.contains("SELECTED ISSUE UNAVAILABLE"));
        assert!(rendered.contains("refresh Local to recover"));
    }

    // #8349: the header counts work and names reviews apart; every row stays listed.
    #[test]
    fn the_page_header_counts_review_issues_apart_from_work() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let row = |labels: &[&str]| {
            let mut issue = issue(project_id, Uuid::new_v4());
            issue.labels = labels.iter().map(|label| (*label).to_string()).collect();
            IssueWorkspaceRowV1 {
                issue,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }
        };
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![
                row(&["review-finding"]),
                row(&["review", "operator-request"]),
                row(&["review", "review:pre-merge"]),
            ],
            previous_cursor: None,
            next_cursor: None,
        });
        let local = state.data_state_mut(IssueWorkspaceDataKind::LocalPage);
        local.load_state = IssueWorkspaceLoadState::Fresh;
        local.last_good_ms = Some(1);

        let rendered = render_text(&app, &state, 180);
        assert!(
            rendered.contains("2 on this page · 1 review ·"),
            "{rendered}"
        );
    }

    fn render_rows(
        app: &crate::app::App,
        state: &mut IssueWorkspaceState,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| render_issue_workspace(frame, frame.area(), true, state, app))
            .expect("render Issues workspace");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn create_editor_state(title: &str, body: &str, active_field: usize) -> IssueWorkspaceState {
        let mut state = IssueWorkspaceState::new(Some(Uuid::new_v4()));
        state.transient.editor = Some(crate::types::IssueEditorState {
            mode: crate::types::IssueEditorMode::Create,
            title: title.to_string(),
            body: body.to_string(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: None,
            dependency_issue_id: None,
            dependency_direction:
                rsi_common::issue_workspace::IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: None,
            latest_issue: None,
            stale_conflict: false,
            active_field,
            dirty: true,
            discard_armed: false,
            retry_key: String::new(),
            error: None,
            submitted: false,
            text: Default::default(),
        });
        state
    }

    fn type_into_editor(state: &mut IssueWorkspaceState, keys: &[crossterm::event::KeyCode]) {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let editor = state.transient.editor.as_mut().expect("editor");
        let spec = editor.text_field_spec().expect("text field");
        editor.sync_text(false);
        for code in keys {
            editor
                .text
                .handle_key(KeyEvent::new(*code, KeyModifiers::NONE), spec, false);
        }
    }

    #[test]
    fn a_long_body_wraps_inside_its_field_with_the_cursor_in_view_at_120_and_200_columns() {
        let app = with_session_list(0);
        let words: Vec<String> = (0..90).map(|n| format!("word{n:02}")).collect();
        let body = format!("{} ENDMARK", words.join(" "));
        for width in [120_u16, 200] {
            let mut state = create_editor_state("Wrapped body", &body, 1);
            let rows = render_rows(&app, &mut state, width, 40);
            let body_row = rows
                .iter()
                .position(|row| row.contains("Body: word00"))
                .expect("the body starts on its own row");
            let end_row = rows
                .iter()
                .position(|row| row.contains("ENDMARK"))
                .expect("the cursor end of the wrapped body is visible");
            assert!(
                end_row > body_row,
                "{width} cols: the body wraps onto following rows"
            );
            let editor_right = rows[body_row].trim_end().chars().count();
            assert!(
                rows.iter()
                    .all(|row| row.chars().count() <= usize::from(width)),
                "{width} cols: no row runs past the screen ({editor_right})"
            );
            assert!(
                rows[end_row - 1].contains("word"),
                "continuation rows hold the text"
            );
            assert!(
                rows.iter().any(|row| row.contains("INSERT")),
                "{width} cols: the border shows the mode"
            );
        }
    }

    #[test]
    fn a_body_taller_than_its_field_scrolls_to_the_cursor() {
        use crossterm::event::KeyCode;
        let app = with_session_list(0);
        let body = (1..=80)
            .map(|n| format!("line {n:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        for width in [120_u16, 200] {
            let mut state = create_editor_state("Tall body", &body, 1);
            let rows = render_rows(&app, &mut state, width, 30);
            assert!(
                rows.iter().any(|row| row.contains("line 80")),
                "{width} cols: typing at the end shows the last line"
            );
            // Esc, then gg: the cursor goes to the top and the view follows.
            type_into_editor(
                &mut state,
                &[KeyCode::Esc, KeyCode::Char('g'), KeyCode::Char('g')],
            );
            let rows = render_rows(&app, &mut state, width, 30);
            assert!(
                rows.iter().any(|row| row.contains("line 01")),
                "{width} cols: gg scrolls back to the first line"
            );
            assert!(
                rows.iter().any(|row| row.contains("NORMAL")),
                "{width} cols: the border shows normal mode"
            );
        }
    }

    #[test]
    fn the_title_counter_shows_from_150_characters_and_a_long_title_wraps() {
        let app = with_session_list(0);
        let mut state = create_editor_state(&"t".repeat(149), "", 0);
        let rows = render_rows(&app, &mut state, 120, 30);
        assert!(rows.iter().any(|row| row.contains("Title:")));
        let mut state = create_editor_state(&"t".repeat(160), "", 0);
        let rows = render_rows(&app, &mut state, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("Title 160/200")),
            "the counter is on the border from 150 characters"
        );
        let title_rows = rows.iter().filter(|row| row.contains("tttttttt")).count();
        assert!(
            title_rows >= 2,
            "a 160-character title wraps onto a second row"
        );
    }

    #[test]
    fn issue_workspace_archived_all_form_conflict_and_confirmations_render_positive_states() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let mut archived_issue = issue(project_id, issue_id);
        archived_issue.status = IssueStatus::Closed;
        archived_issue.closed_at = Some(chrono::Utc::now());
        archived_issue.archived_at = Some(chrono::Utc::now());
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.filters.archive = rsi_common::types::IssueArchiveFilterV1::All;
        state.local.selected_issue_id = Some(issue_id);
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: archived_issue.clone(),
                readiness: IssueWorkspaceReadinessV1::NotEligible,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let archived = render_text(&app, &state, 120);
        assert!(archived.contains("Local [Fresh · Custom · All]"));
        assert!(archived.contains("▽ Closed"));
        assert!(archived.contains("Recurring jobs skip cadence"));

        state.transient.editor = Some(crate::types::IssueEditorState {
            mode: crate::types::IssueEditorMode::Edit {
                issue_id,
                row_version: 7,
            },
            title: "Draft keeps the visible identity".to_string(),
            body: "Draft body survives stale conflict".to_string(),
            priority: Some(1),
            assignee: Some("jake".to_string()),
            labels: vec!["scheduler".to_string()],
            status: Some(IssueStatus::Closed),
            dependency_issue_id: None,
            dependency_direction:
                rsi_common::issue_workspace::IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: String::new(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: Some(archived_issue.clone()),
            latest_issue: Some({
                let mut latest = archived_issue.clone();
                latest.row_version = 8;
                latest.title = "Latest server identity".to_string();
                latest
            }),
            stale_conflict: true,
            active_field: 0,
            dirty: true,
            discard_armed: false,
            retry_key: Uuid::new_v4().to_string(),
            error: Some(
                "STALE VERSION — Base v7, Latest v8, Draft retained; reload or rebase".to_string(),
            ),
            submitted: false,
            text: Default::default(),
        });
        let conflict = render_text(&app, &state, 160);
        assert!(conflict.contains("Draft keeps the visible identity"));
        assert!(conflict.contains("Base: v7"));
        assert!(conflict.contains("Latest: v8 title=Latest server identity"));
        assert!(conflict.contains("Draft: title=Draft keeps the visible identity"));
        assert!(conflict.contains("SAVE DISABLED"));

        state.transient.editor = None;
        state.transient.cancel_confirmation = Some(crate::types::IssueCancelConfirmation {
            issue_id,
            display_number: 184,
            armed_at_ms: 1,
        });
        let cancel = render_text(&app, &state, 150);
        assert!(cancel.contains("CANCEL #184 — press d again"));
        assert!(cancel.contains("Recurring jobs skip cadence"));

        state.transient.cancel_confirmation = None;
        state.transient.archive_confirmation = Some(crate::types::IssueCancelConfirmation {
            issue_id,
            display_number: 184,
            armed_at_ms: 1,
        });
        let archive = render_text(&app, &state, 160);
        assert!(archive.contains("ARCHIVE #184 — press Enter to confirm"));
        assert!(archive.contains("Recurring jobs skip cadence"));
    }

    #[test]
    fn issue_workspace_filter_and_dependency_picker_render_bounded_positive_state() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let candidate_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.selected_issue_id = Some(issue_id);
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: issue(project_id, issue_id),
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        let filters = crate::types::IssueLocalFilters {
            statuses: vec![IssueStatus::Open, IssueStatus::Closed],
            priorities: vec![1, 4],
            readiness: rsi_common::issue_workspace::IssueWorkspaceReadinessFilterV1::Ready,
            assignee: Some("jake".to_string()),
            unassigned: false,
            labels_all: vec!["daemon".to_string()],
            labels_any: Vec::new(),
            provenance: vec![rsi_common::issue_workspace::IssueWorkspaceProvenanceV1::Operator],
            query: Some("scheduler".to_string()),
            archive: rsi_common::types::IssueArchiveFilterV1::All,
            sort: rsi_common::issue_workspace::IssueWorkspaceSortV1::UpdatedDesc,
        };
        state.transient.editor = Some(crate::types::IssueEditorState {
            mode: IssueEditorMode::Filter,
            title: String::new(),
            body: String::new(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: None,
            dependency_issue_id: None,
            dependency_direction:
                rsi_common::issue_workspace::IssueDependencyDirectionV1::BlockedBy,
            dependency_candidates: Vec::new(),
            dependency_selected_row: 0,
            dependency_text: "Ready".to_string(),
            filter_draft: Some(filters),
            filter_saved_view: Some(crate::types::IssueWorkspaceSavedView::Ready),
            filter_mine_assignee: Some("jake".to_string()),
            base_issue: None,
            latest_issue: None,
            stale_conflict: false,
            active_field: 0,
            dirty: true,
            discard_armed: false,
            retry_key: String::new(),
            error: Some("Bounded custom filter state".to_string()),
            submitted: false,
            text: Default::default(),
        });
        let filter = render_text(&app, &state, 180);
        assert!(filter.contains("Saved view: Ready"));
        assert!(filter.contains("Statuses: Open,Closed"));
        assert!(filter.contains("Priorities: 1,4"));
        assert!(filter.contains("Readiness: Ready"));
        assert!(filter.contains("Assignee (- = unassigned): jake"));
        assert!(filter.contains("Labels: daemon"));
        assert!(filter.contains("Provenance: Operator"));
        assert!(filter.contains("Archive: All"));

        let candidate = issue(project_id, candidate_id);
        state.transient.editor = Some(crate::types::IssueEditorState {
            mode: IssueEditorMode::Dependency { issue_id },
            title: "Dependency source".to_string(),
            body: String::new(),
            priority: None,
            assignee: None,
            labels: Vec::new(),
            status: Some(IssueStatus::Open),
            dependency_issue_id: Some(candidate_id),
            dependency_direction: rsi_common::issue_workspace::IssueDependencyDirectionV1::Blocks,
            dependency_candidates: vec![IssueWorkspaceRowV1 {
                issue: candidate,
                readiness: IssueWorkspaceReadinessV1::Blocked,
                open_blocker_count: 1,
                dependent_count: 0,
            }],
            dependency_selected_row: 0,
            dependency_text: "scheduler".to_string(),
            filter_draft: None,
            filter_saved_view: None,
            filter_mine_assignee: None,
            base_issue: Some(issue(project_id, issue_id)),
            latest_issue: None,
            stale_conflict: false,
            active_field: 2,
            dirty: true,
            discard_armed: false,
            retry_key: String::new(),
            error: Some("Server authority will validate this edge".to_string()),
            submitted: false,
            text: Default::default(),
        });
        let dependency = render_text(&app, &state, 180);
        assert!(dependency.contains("Direction: Blocks"));
        assert!(dependency.contains("Candidate query: scheduler"));
        assert!(dependency.contains("#184 Recurring jobs skip cadence"));
        assert!(dependency.contains(&candidate_id.to_string()));
        assert!(dependency.contains("Server authority will validate this edge"));
    }

    #[test]
    fn issue_workspace_inspector_renders_uuid_bound_dependencies_events_and_session_selection() {
        let mut app = with_session_list(1);
        let session_id = app.selected_session_id().unwrap();
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let related_id = Uuid::new_v4();
        app.sessions
            .get_mut(&session_id)
            .unwrap()
            .session
            .issue_tracker_id = Some(issue_id.to_string());
        let selected = issue(project_id, issue_id);
        let related = {
            let mut value = issue(project_id, related_id);
            value.display_number = 185;
            value.title = "Matching blocker projection".to_string();
            value
        };
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.selected_issue_id = Some(issue_id);
        state.local.selected_associated_session_id = Some(session_id);
        state.local.inspector_open = true;
        state.transient.selected_issue_target = Some(issue_id);
        state.transient.selected_issue = Some(selected.clone());
        state.transient.blocked_by_target = Some(issue_id);
        state.transient.blocked_by = Some(rsi_common::issue_workspace::IssueDependencyPageV1 {
            items: vec![rsi_common::issue_workspace::IssueDependencyItemV1 {
                dependency: rsi_common::types::IssueDep {
                    project_id,
                    issue_id,
                    depends_on_id: related_id,
                    created_at: chrono::Utc::now(),
                },
                related_issue: related,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state.transient.blocks_target = Some(issue_id);
        state.transient.blocks = Some(rsi_common::issue_workspace::IssueDependencyPageV1 {
            items: Vec::new(),
            previous_cursor: None,
            next_cursor: None,
        });
        state.transient.events_target = Some(issue_id);
        state.transient.events = vec![rsi_common::types::IssueEventV1 {
            id: Uuid::new_v4(),
            project_id,
            issue_id,
            sequence: 17,
            operation: rsi_common::types::IssueEventOperationV1::StatusUpdated,
            actor_kind: rsi_common::types::IssueActorKindV1::Operator,
            actor_session_id: None,
            owning_epic_id: None,
            actor_label: Some("inspector-event-fixture".to_string()),
            expected_row_version: 6,
            resulting_row_version: 7,
            idempotency_key: None,
            request_fingerprint: "e".repeat(64),
            occurred_at: chrono::Utc::now(),
            request: rsi_common::types::IssueSemanticRequestV1::new(
                rsi_common::types::IssueSemanticOperationV1::StatusUpdated {
                    issue_id,
                    expected_row_version: 6,
                    status: IssueStatus::InProgress,
                    note: None,
                },
            ),
            issue: selected,
        }];
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: issue(project_id, issue_id),
                readiness: IssueWorkspaceReadinessV1::Blocked,
                open_blocker_count: 1,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        let text = render_text(&app, &state, 190);
        assert!(text.contains("Blocked by"));
        assert!(text.contains("#185"));
        assert!(text.contains("Matching blocker"));
        assert!(text.contains("17 StatusUpdated Operator"));
        assert!(text.contains("Associated sessions: >"));
        assert!(text.contains(&session_id.to_string()));
        assert!(text.contains(&issue_id.to_string()));
    }

    #[test]
    fn issue_workspace_inspector_cursor_availability_follows_selected_target_identity() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let origin_id = Uuid::new_v4();
        let replacement_id = Uuid::new_v4();
        let replacement = issue(project_id, replacement_id);
        let origin_cursor = rsi_common::issue_workspace::IssueDependencyCursorV1 {
            display_number: 64,
            issue_id: origin_id,
        };
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.selected_issue_id = Some(replacement_id);
        state.local.inspector_open = true;
        state.focus = crate::types::IssueWorkspaceFocus::Inspector;
        state.transient.selected_issue_target = Some(replacement_id);
        state.transient.selected_issue = Some(replacement.clone());
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: replacement,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state.transient.blocked_by_target = Some(origin_id);
        state.transient.blocked_by = Some(rsi_common::issue_workspace::IssueDependencyPageV1 {
            items: Vec::new(),
            previous_cursor: None,
            next_cursor: Some(origin_cursor.clone()),
        });
        state.transient.blocks_target = Some(origin_id);
        state.transient.blocks = Some(rsi_common::issue_workspace::IssueDependencyPageV1 {
            items: Vec::new(),
            previous_cursor: Some(origin_cursor),
            next_cursor: None,
        });
        state.transient.events_target = Some(origin_id);
        state.transient.events_after_sequence = Some(64);
        state.transient.events_next_after_sequence = Some(128);
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;

        let rendered = render_text(&app, &state, 190);
        assert!(rendered.contains(&replacement_id.to_string()));
        assert!(rendered.contains("Blocked by"));
        assert!(rendered.contains("Blocks"));
        assert!(rendered.contains("loading"));
        assert!(rendered.contains("Events [after=None next=None]:"));
    }

    #[test]
    fn issue_workspace_without_project_renders_named_recovery_state() {
        let app = with_session_list(0);
        let state = IssueWorkspaceState::new(None);
        let text = render_text(&app, &state, 90);
        assert!(text.contains("NO PROJECT SELECTED"));
        assert!(text.contains("Choose a project, then press r to refresh Issues"));
    }

    #[test]
    fn narrow_unicode_inspector_wraps_and_reaches_later_dependency_and_event_pages() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let mut selected = issue(project_id, issue_id);
        selected.title =
            "Unicode 界界界 issue title remains reachable across narrow wrapped cells".to_string();
        selected.body =
            "Long body λλ λλ λλ preserves complete wrapped content for the operator".repeat(3);
        selected.labels = vec!["label-界-with-a-long-visible-name".to_string()];
        let later = {
            let mut value = issue(project_id, Uuid::new_v4());
            value.display_number = 265;
            value.title = "Dependency identity beyond first 64".to_string();
            value
        };
        let mut state = IssueWorkspaceState::new(Some(project_id));
        state.local.inspector_open = true;
        state.focus = crate::types::IssueWorkspaceFocus::Inspector;
        state.local.selected_issue_id = Some(issue_id);
        state.transient.selected_issue_target = Some(issue_id);
        state.transient.selected_issue = Some(selected.clone());
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: selected.clone(),
                readiness: IssueWorkspaceReadinessV1::Blocked,
                open_blocker_count: 1,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state.transient.blocked_by_target = Some(issue_id);
        state.transient.blocked_by_cursor =
            Some(rsi_common::issue_workspace::IssueDependencyCursorV1 {
                display_number: 64,
                issue_id: Uuid::new_v4(),
            });
        state.transient.blocked_by = Some(rsi_common::issue_workspace::IssueDependencyPageV1 {
            items: vec![rsi_common::issue_workspace::IssueDependencyItemV1 {
                dependency: rsi_common::types::IssueDep {
                    project_id,
                    issue_id,
                    depends_on_id: later.id,
                    created_at: chrono::Utc::now(),
                },
                related_issue: later,
            }],
            previous_cursor: Some(rsi_common::issue_workspace::IssueDependencyCursorV1 {
                display_number: 64,
                issue_id: Uuid::new_v4(),
            }),
            next_cursor: None,
        });
        state.transient.events_target = Some(issue_id);
        state.transient.events_after_sequence = Some(64);
        state.transient.events = vec![rsi_common::types::IssueEventV1 {
            id: Uuid::new_v4(),
            project_id,
            issue_id,
            sequence: 65,
            operation: rsi_common::types::IssueEventOperationV1::ContentUpdated,
            actor_kind: rsi_common::types::IssueActorKindV1::Operator,
            actor_session_id: None,
            owning_epic_id: None,
            actor_label: Some("later-page-actor".to_string()),
            expected_row_version: 64,
            resulting_row_version: 65,
            idempotency_key: None,
            request_fingerprint: "a".repeat(64),
            occurred_at: chrono::Utc::now(),
            request: rsi_common::types::IssueSemanticRequestV1::new(
                rsi_common::types::IssueSemanticOperationV1::ContentUpdated {
                    issue_id,
                    expected_row_version: 64,
                    patch: Default::default(),
                },
            ),
            issue: selected,
        }];
        state.local.inspector_scroll_offset = usize::MAX;
        let later_page = render_text_mut(&app, &mut state, 86, 10);
        assert!(later_page.contains("65 ContentUpdated Operator"));
        assert!(state.local.inspector_scroll_offset > 0);
        state.local.inspector_scroll_offset = 0;
        let wrapped = render_text_mut(&app, &mut state, 86, 16);
        assert!(wrapped.contains("Unicode"));
        assert!(wrapped.contains('界'));
        state.local.inspector_scroll_offset = 0;
        let dependency = render_text_mut(&app, &mut state, 86, 60);
        assert!(dependency.contains("#265"));
        assert!(dependency.contains("Dependency identity"));
    }

    #[test]
    fn normal_local_view_renders_actionable_immutable_retry_state() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        let selected = issue(project_id, Uuid::new_v4());
        state.local.selected_issue_id = Some(selected.id);
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: selected,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state.transient.mutation_retry_error =
            Some("ISSUE WRITE OUTCOME UNKNOWN — transport uncertain".to_string());
        let rendered = render_text_mut(&app, &mut state, 180, 12);
        assert!(rendered.contains("WRITE UNKNOWN — Ctrl-Enter retries identical request"));
        assert!(rendered.contains("Recurring jobs skip cadence"));
    }

    #[test]
    fn normal_local_view_renders_typed_definitive_write_failures_and_issue_identity() {
        let app = with_session_list(0);
        let project_id = Uuid::new_v4();
        let mut state = IssueWorkspaceState::new(Some(project_id));
        let selected = issue(project_id, Uuid::new_v4());
        state.local.selected_issue_id = Some(selected.id);
        state.transient.current_page = Some(IssueWorkspacePageV1 {
            rows: vec![IssueWorkspaceRowV1 {
                issue: selected,
                readiness: IssueWorkspaceReadinessV1::Ready,
                open_blocker_count: 0,
                dependent_count: 0,
            }],
            previous_cursor: None,
            next_cursor: None,
        });
        state
            .data_state_mut(IssueWorkspaceDataKind::LocalPage)
            .load_state = IssueWorkspaceLoadState::Fresh;
        for code in [
            "InvalidTransition",
            "NotTerminal",
            "NotArchived",
            "StaleVersion",
        ] {
            state.data_state_mut(IssueWorkspaceDataKind::Mutation).error = Some(format!(
                "{code}: typed definitive failure — refresh the Issue"
            ));
            let rendered = render_text_mut(&app, &mut state, 240, 12);
            assert!(rendered.contains("WRITE FAILED"));
            assert!(rendered.contains(code));
            assert!(rendered.contains("Recurring jobs skip cadence"));
        }
    }

    use super::editor_test_support::{draw_workspace, editor_inner, rows_in};

    const FORM_KEYS: &str = "Tab/Shift-Tab fields · Ctrl-Enter save · Esc cancel";

    fn create_editor_at_rest(title: &str, body: &str) -> IssueWorkspaceState {
        let mut state = create_editor_state(title, body, 0);
        type_into_editor(&mut state, &[crossterm::event::KeyCode::Esc]);
        state
    }

    fn hint_colour_cells(screen: &ratatui::buffer::Buffer, area: Rect) -> Vec<(u16, u16)> {
        (area.y..area.y + area.height)
            .flat_map(|y| (area.x..area.x + area.width).map(move |x| (x, y)))
            .filter(|(x, y)| screen[(*x, *y)].fg == theme::overlay_hint())
            .map(|(x, y)| (x - area.x, y - area.y))
            .collect()
    }

    #[test]
    fn the_hint_with_the_help_pointer_is_whole_and_in_order_at_a_narrow_and_a_wide_form() {
        let app = with_session_list(0);
        let cases: [(u16, u16, &[&str]); 3] = [
            (
                300,
                130,
                &[
                    "Status: —",
                    "",
                    "Tab/Shift-Tab fields · Ctrl-Enter save · Esc cancel · ? help",
                ],
            ),
            (
                100,
                42,
                &[
                    "Status: —",
                    "",
                    "Tab/Shift-Tab fields · Ctrl-Enter save",
                    "· Esc cancel · ? help",
                ],
            ),
            (
                50,
                20,
                &[
                    "Status: —",
                    "",
                    "Tab/Shift-Tab",
                    "fields ·",
                    "Ctrl-Enter save ·",
                    "Esc cancel · ? help",
                ],
            ),
        ];
        for (width, inner_width, hint) in cases {
            let mut state = create_editor_at_rest("abc", "");
            let screen = draw_workspace(&app, &mut state, width, 40);
            let inner = editor_inner(&screen);
            assert_eq!(
                inner.width, inner_width,
                "{width} columns: the cells inside the form's border"
            );
            let rows = rows_in(&screen, inner);
            assert_eq!(rows[0], "> Title: abc", "{width} columns");
            let start = rows
                .iter()
                .position(|row| row == "Status: —")
                .expect("the hint starts with the status row");
            assert_eq!(
                &rows[start..start + hint.len()],
                hint,
                "{width} columns: the hint, every character, in order"
            );
            assert!(
                rows[start + hint.len()..].iter().all(String::is_empty),
                "{width} columns: nothing is drawn under the hint: {rows:?}"
            );
            let right_border = inner.x + inner.width;
            assert!(
                (inner.y..inner.y + inner.height)
                    .all(|y| screen[(right_border, y)].symbol() == "│"),
                "{width} columns: no row runs past the form onto its right border"
            );
        }
    }

    #[test]
    fn on_a_short_form_the_body_gives_up_rows_down_to_three_and_the_hint_with_the_pointer_stays_whole()
     {
        let app = with_session_list(0);
        let body = (0..10)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = create_editor_at_rest("abc", &body);
        let screen = draw_workspace(&app, &mut state, 100, 15);
        let inner = editor_inner(&screen);
        assert_eq!((inner.width, inner.height), (42, 11));
        assert_eq!(
            rows_in(&screen, inner),
            [
                "> Title: abc",
                "  Body: line0",
                "        line1",
                "        line2",
                "  Priority: clear",
                "  Assignee: unassigned",
                "  Labels: none",
                "Status: —",
                "",
                "Tab/Shift-Tab fields · Ctrl-Enter save",
                "· Esc cancel · ? help",
            ],
            "the ten-line body keeps three rows and the four rows of the hint are all drawn"
        );
    }

    #[test]
    fn what_followed_esc_cancel_follows_the_help_pointer_unchanged_and_without_the_pointer_the_hint_is_as_before()
     {
        let app = with_session_list(0);
        let cases = [
            (true, format!("{FORM_KEYS} · ? help")),
            (false, FORM_KEYS.to_string()),
        ];
        for (at_rest, keys_line) in cases {
            let mut state = if at_rest {
                create_editor_at_rest("abc", "")
            } else {
                create_editor_state("abc", "", 0)
            };
            let editor = state.transient.editor.as_mut().expect("editor");
            editor.submitted = true;
            editor.error = Some("TITLE REQUIRED".to_string());
            let screen = draw_workspace(&app, &mut state, 300, 40);
            let rows = rows_in(&screen, editor_inner(&screen));
            let start = rows
                .iter()
                .position(|row| row == "Status: —")
                .expect("the hint starts with the status row");
            assert_eq!(
                &rows[start..start + 5],
                [
                    "Status: —",
                    "",
                    keys_line.as_str(),
                    "Saving immutable request…",
                    "TITLE REQUIRED",
                ],
                "the title at rest: {at_rest}"
            );
        }
    }

    #[test]
    fn the_help_pointer_is_drawn_in_the_hint_colour_and_no_other_cell_of_the_form_is() {
        let _theme = crate::ui::theme::pin_theme_state();
        assert_ne!(theme::overlay_hint(), theme::text());
        let app = with_session_list(0);
        let mut state = create_editor_at_rest("abc", "");
        let screen = draw_workspace(&app, &mut state, 100, 40);
        let inner = editor_inner(&screen);
        let rows = rows_in(&screen, inner);
        let last = rows
            .iter()
            .position(|row| row == "· Esc cancel · ? help")
            .expect("at 42 cells the keys line ends on a row of its own");
        let y = u16::try_from(last).expect("a row of the form");
        assert_eq!(
            hint_colour_cells(&screen, inner),
            (13..21).map(|x| (x, y)).collect::<Vec<_>>(),
            "the eight cells of `· ? help`, after `· Esc cancel `"
        );
        assert!(
            (0..13).all(|x| screen[(inner.x + x, inner.y + y)].fg == theme::text()),
            "`· Esc cancel ` keeps the text colour"
        );
        assert!(
            (0..38).all(|x| screen[(inner.x + x, inner.y + y - 1)].fg == theme::text()),
            "the row above keeps the text colour"
        );

        let editor = state.transient.editor.as_ref().expect("editor");
        assert!(
            editor.help_key_opens_help(false, false),
            "the drawing above left the title at rest"
        );
        let mut terminal = Terminal::new(TestBackend::new(19, 20)).expect("test terminal");
        terminal
            .draw(|frame| render_editor(frame, frame.area(), editor, true))
            .expect("draw the form 19 cells wide");
        let narrow = terminal.backend().buffer().clone();
        let inner = Rect::new(1, 1, 17, 18);
        let rows = rows_in(&narrow, inner);
        let split = rows
            .iter()
            .position(|row| row == "· Esc cancel ·")
            .expect("at 17 cells the pointer is split after its dot");
        assert_eq!(rows[split + 1], "? help");
        let y = u16::try_from(split).expect("a row of the form");
        let mut pointer = vec![(13, y), (14, y)];
        pointer.extend((0..6).map(|x| (x, y + 1)));
        assert_eq!(
            hint_colour_cells(&narrow, inner),
            pointer,
            "the dot and the blank after it, then `? help` on the next row"
        );
    }

    #[test]
    fn the_help_pointer_of_a_wrapped_filter_hint_behind_arrows_and_dots_takes_the_hint_colour_on_exactly_its_cells()
     {
        let _theme = crate::ui::theme::pin_theme_state();
        assert_ne!(theme::overlay_hint(), theme::text());
        let mut state = create_editor_state("", "", 0);
        let editor = state.transient.editor.as_mut().expect("editor");
        editor.mode = IssueEditorMode::Filter;
        editor.filter_draft = Some(crate::types::IssueLocalFilters::default());
        editor.dependency_text = "Custom".to_string();
        assert!(
            editor.help_key_opens_help(false, false),
            "the Filter form's saved view is a choice: a help key opens help"
        );
        let editor = state.transient.editor.as_ref().expect("editor");
        let mut terminal = Terminal::new(TestBackend::new(32, 40)).expect("test terminal");
        terminal
            .draw(|frame| render_editor(frame, frame.area(), editor, true))
            .expect("draw the Filter form 32 cells wide");
        let screen = terminal.backend().buffer().clone();
        let inner = Rect::new(1, 1, 30, 38);
        let rows = rows_in(&screen, inner);
        let last = rows
            .iter()
            .position(|row| row == "apply · Esc cancel · ? help")
            .expect("at 30 cells the keys line ends on its third row, the pointer behind a dot");
        assert_eq!(
            &rows[last - 2..last],
            ["Tab fields · ↑/↓ choices", "· Enter select · Ctrl-Enter"],
            "the two rows above hold the arrows (three bytes each) and three dots (two bytes each)"
        );
        let y = u16::try_from(last).expect("a row of the form");
        assert_eq!(
            hint_colour_cells(&screen, inner),
            (19..27).map(|x| (x, y)).collect::<Vec<_>>(),
            "exactly the eight cells of `· ? help`, after `apply · Esc cancel `"
        );
        let drawn: String = (19..27)
            .map(|x| screen[(inner.x + x, inner.y + y)].symbol())
            .collect();
        assert_eq!(drawn, "· ? help");
        assert_eq!(
            screen[(inner.x + 18, inner.y + y)].fg,
            theme::text(),
            "the blank before the pointer keeps the text colour"
        );
    }

    #[test]
    fn the_cells_found_for_a_range_of_a_wrapped_value_are_the_cells_it_is_drawn_in_on_an_indented_line_too()
     {
        use crate::ui::form_field::{Field, render_field};

        let _theme = crate::ui::theme::pin_theme_state();
        let row = EditorRow {
            label: String::new(),
            value: "ab\n\n  cd ef gh".to_string(),
            field: None,
            flex: false,
            pointer: Some(9..14),
        };
        assert_eq!(&row.value[9..14], "ef gh");
        let area = Rect::new(0, 0, 5, 5);
        let mut terminal = Terminal::new(TestBackend::new(5, 5)).expect("test terminal");
        terminal
            .draw(|frame| {
                let field = Field {
                    label: row.label.clone(),
                    label_style: Style::default(),
                    value: &row.value,
                    surface: None,
                    min_rows: 1,
                    max_rows: 400,
                };
                render_field(frame, area, &field, theme::root_bg());
                dim_help_pointer(frame, area, &row);
            })
            .expect("draw one field");
        let screen = terminal.backend().buffer().clone();
        assert_eq!(
            rows_in(&screen, area),
            ["ab", "", "  cd", "  ef", "  gh"],
            "a continuation row is indented as its line is"
        );
        let cells = hint_colour_cells(&screen, area);
        assert_eq!(cells, [(2, 3), (3, 3), (4, 3), (2, 4), (3, 4)]);
        let drawn: String = cells
            .iter()
            .map(|(x, y)| screen[(*x, *y)].symbol())
            .collect();
        assert_eq!(drawn, "ef gh");
    }
}

#[cfg(test)]
pub(crate) mod editor_test_support {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn draw_workspace(
        app: &App,
        state: &mut IssueWorkspaceState,
        width: u16,
        height: u16,
    ) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| render_issue_workspace(frame, frame.area(), true, state, app))
            .expect("draw the Issues workspace");
        terminal.backend().buffer().clone()
    }

    pub(crate) fn editor_inner(screen: &Buffer) -> Rect {
        let area = screen.area;
        let corner = |x: u16, y: u16| screen[(x, y)].symbol() == "┌";
        let top = (0..area.height)
            .find(|y| (0..area.width).any(|x| corner(x, *y)))
            .expect("a border is drawn");
        let left = (0..area.width)
            .rev()
            .find(|x| corner(*x, top))
            .expect("the editor's border starts on that row");
        Rect::new(
            left + 1,
            top + 1,
            area.width - left - 2,
            area.height - top - 2,
        )
    }

    pub(crate) fn rows_in(screen: &Buffer, area: Rect) -> Vec<String> {
        (area.y..area.y + area.height)
            .map(|y| {
                (area.x..area.x + area.width)
                    .map(|x| screen[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }
}
