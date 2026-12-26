//! #5433: the Issues board view: key routing, live column mapping and moves.

use super::*;
use crate::action_registry::{
    ActionAvailability, ActionContext, ActionContextFromApp, ActionId, ActionRequest,
    request_for_key,
};
use crate::app::app_test_helpers::with_session_list;
use crate::types::{IssueBoardSelection, IssueLocalView};
use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::issue_workspace::{
    IssueBoardCardV1, IssueBoardColumnPageV1, IssueBoardColumnV1, IssueBoardJobV1,
    IssueBoardMoveRefusalCodeV1, IssueBoardMoveRefusalV1, IssueBoardMoveTargetV1,
    IssueBoardStageV1, IssueBoardV1, IssueBoardWorkerV1, IssueWorkspacePageV1,
    IssueWorkspaceReadinessV1, IssueWorkspaceRowV1,
};
use rsi_common::types::IssueStatus;

fn card(number: i64, column: IssueBoardColumnV1) -> IssueBoardCardV1 {
    IssueBoardCardV1 {
        project_id: Uuid::from_u128(1),
        issue_id: Uuid::from_u128(number as u128),
        display_number: number,
        title: format!("Board fixture {number}"),
        status: IssueStatus::Open,
        priority: Some(2),
        labels: vec!["kanban".to_string()],
        row_version: 4,
        column,
        rank: format!("m2{number:010}i"),
        rank_explicit: false,
        stage: IssueBoardStageV1::Ready,
        stage_explicit: false,
        open_blockers: 0,
        updated_at: Utc::now(),
        closed_at: None,
        worker: None,
        job: None,
        queue: None,
        source: None,
    }
}

fn board(project_id: Uuid, cards: Vec<IssueBoardCardV1>) -> IssueBoardV1 {
    IssueBoardV1 {
        project_id,
        generated_at: Utc::now(),
        limit: ISSUE_BOARD_TUI_LIMIT,
        done_window_hours: 168,
        columns: IssueBoardColumnV1::ALL
            .iter()
            .map(|column| {
                let cards: Vec<_> = cards
                    .iter()
                    .filter(|card| card.column == *column)
                    .cloned()
                    .collect();
                IssueBoardColumnPageV1 {
                    column: *column,
                    total: cards.len() as u64,
                    cards,
                    next_cursor: None,
                }
            })
            .collect(),
    }
}

fn board_app() -> (App, Uuid, PaneId) {
    let mut app = with_session_list(0);
    app.poll.connected = true;
    let project_id = Uuid::new_v4();
    app.tabs[app.active_tab].project_id = Some(project_id);
    let pane_id = app.open_or_focus_issues();
    (app, project_id, pane_id)
}

fn state(app: &App, pane_id: PaneId) -> &IssueWorkspaceState {
    match app.active_tab().layout.find_pane(pane_id) {
        Some(Pane::Issues(state)) => state,
        _ => panic!("Issues pane"),
    }
}

fn state_mut(app: &mut App, pane_id: PaneId) -> &mut IssueWorkspaceState {
    match app.active_tab_mut().layout.find_pane_mut(pane_id) {
        Some(Pane::Issues(state)) => state,
        _ => panic!("Issues pane"),
    }
}

/// The board the daemon would answer to the read now in flight.
fn board_event(
    app: &App,
    pane_id: PaneId,
    project_id: Uuid,
    board: IssueBoardV1,
) -> IssueWorkspaceAsyncEvent {
    let state = state(app, pane_id);
    IssueWorkspaceAsyncEvent {
        pane_id,
        project_id: Some(project_id),
        data_kind: IssueWorkspaceDataKind::Board,
        generation: state.generation(IssueWorkspaceDataKind::Board),
        request_identity: IssueWorkspaceRequestIdentity::Board(project_id),
        outcome: Ok(IssueWorkspaceAsyncPayload::Board(board)),
    }
}

/// Switch to the board and deliver `cards` as the daemon's answer.
async fn open_board(
    app: &mut App,
    pane_id: PaneId,
    project_id: Uuid,
    cards: Vec<IssueBoardCardV1>,
) {
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardToggle)
            .await
    );
    assert_eq!(state(app, pane_id).local.view, IssueLocalView::Board);
    assert!(
        state(app, pane_id)
            .transient
            .in_flight
            .contains(&IssueWorkspaceDataKind::Board),
        "the toggle reads the board"
    );
    let event = board_event(app, pane_id, project_id, board(project_id, cards));
    app.apply_issue_workspace_event(event);
}

fn key(code: KeyCode) -> KeyEvent {
    let modifiers = match code {
        KeyCode::Char(character) if character.is_ascii_uppercase() => KeyModifiers::SHIFT,
        _ => KeyModifiers::NONE,
    };
    KeyEvent::new(code, modifiers)
}

fn action_for(context: &ActionContext, code: KeyCode) -> ActionAvailability {
    request_for_key(context, key(code))
}

#[tokio::test]
async fn board_keys_route_to_board_actions_and_l_keeps_labels_in_the_table() {
    let (mut app, project_id, pane_id) = board_app();
    let table = ActionContext::from_app(&app);
    assert_eq!(
        action_for(&table, KeyCode::Char('v')),
        ActionAvailability::Available(ActionRequest::plain(ActionId::IssueBoardToggle))
    );
    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![
            card(1, IssueBoardColumnV1::Backlog),
            card(2, IssueBoardColumnV1::Backlog),
        ],
    )
    .await;
    let context = ActionContext::from_app(&app);
    assert!(context.issue_board);
    assert!(context.has_selection, "the first Backlog card is selected");
    for (code, expected) in [
        (KeyCode::Char('h'), ActionId::IssueBoardColumnLeft),
        (KeyCode::Char('l'), ActionId::IssueBoardColumnRight),
        (KeyCode::Right, ActionId::IssueBoardColumnRight),
        (KeyCode::Char('j'), ActionId::MoveDown),
        (KeyCode::Char('k'), ActionId::MoveUp),
        (KeyCode::Char('H'), ActionId::IssueBoardMoveLeft),
        (KeyCode::Char('L'), ActionId::IssueBoardMoveRight),
        (KeyCode::Char('J'), ActionId::IssueBoardMoveDown),
        (KeyCode::Char('K'), ActionId::IssueBoardMoveUp),
        (KeyCode::Char('D'), ActionId::IssueBoardDone),
        (KeyCode::Char('v'), ActionId::IssueBoardToggle),
        (KeyCode::Enter, ActionId::IssueOpenSession),
        (KeyCode::Char('e'), ActionId::IssueEdit),
    ] {
        let ActionAvailability::Available(request) = action_for(&context, code) else {
            panic!("{code:?} is unavailable on the board");
        };
        assert_eq!(request.id, expected, "{code:?}");
    }

    // j moves down the column, l keeps the row in the next column.
    assert!(app.handle_issue_workspace_action(ActionId::MoveDown).await);
    assert_eq!(
        state(&app, pane_id).local.board.issue_id,
        Some(Uuid::from_u128(2))
    );
    assert_eq!(
        state(&app, pane_id).local.selected_issue_id,
        Some(Uuid::from_u128(2))
    );
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardColumnRight)
            .await
    );
    assert_eq!(
        state(&app, pane_id).local.board,
        IssueBoardSelection {
            column: Some(IssueBoardColumnV1::Ready),
            issue_id: None,
        }
    );

    // Back in the table, `l` edits labels again.
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardToggle)
            .await
    );
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Table);
    let table = ActionContext::from_app(&app);
    assert!(!table.issue_board);
    assert!(!matches!(
        action_for(&table, KeyCode::Char('l')),
        ActionAvailability::Available(ActionRequest {
            id: ActionId::IssueBoardColumnRight,
            ..
        })
    ));
}

/// Column mapping: a card's column is the daemon's, and the cursor follows
/// the card as its worker starts and verifies.
#[tokio::test]
async fn the_selected_card_follows_its_live_column_across_refreshes() {
    let (mut app, project_id, pane_id) = board_app();
    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![card(7, IssueBoardColumnV1::Ready)],
    )
    .await;
    assert_eq!(
        state(&app, pane_id).local.board.column,
        Some(IssueBoardColumnV1::Ready)
    );

    let mut started = card(7, IssueBoardColumnV1::InProgress);
    started.worker = Some(IssueBoardWorkerV1 {
        session_id: Uuid::from_u128(70),
        provider: "Claude".to_string(),
        model: Some("opus".to_string()),
        status: "Running".to_string(),
    });
    app.request_issue_workspace_active(pane_id, false);
    let event = board_event(
        &app,
        pane_id,
        project_id,
        board(project_id, vec![started.clone()]),
    );
    app.apply_issue_workspace_event(event);
    let selection = &state(&app, pane_id).local.board;
    assert_eq!(selection.column, Some(IssueBoardColumnV1::InProgress));
    assert_eq!(selection.issue_id, Some(started.issue_id));

    let mut verifying = started;
    verifying.column = IssueBoardColumnV1::Verifying;
    verifying.job = Some(IssueBoardJobV1 {
        job_id: Uuid::from_u128(71),
        kind: "test".to_string(),
        state: "running".to_string(),
        scoped_test: true,
    });
    app.request_issue_workspace_active(pane_id, false);
    let event = board_event(
        &app,
        pane_id,
        project_id,
        board(project_id, vec![verifying]),
    );
    app.apply_issue_workspace_event(event);
    assert_eq!(
        state(&app, pane_id).local.board.column,
        Some(IssueBoardColumnV1::Verifying)
    );

    // The card shows the live worker and its gating job.
    let backend = ratatui::backend::TestBackend::new(140, 16);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            crate::ui::issue_board::render_issue_board(
                frame,
                area,
                true,
                state_mut(&mut app, pane_id),
            );
        })
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("Verifying 1"), "{text}");
    assert!(text.contains("#7 P2"), "{text}");
    assert!(text.contains("Claude opus"), "{text}");
}

#[tokio::test]
async fn a_refused_move_shows_the_daemon_reason_and_rereads_the_board() {
    let (mut app, project_id, pane_id) = board_app();
    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![card(3, IssueBoardColumnV1::Ready)],
    )
    .await;

    // L from Ready asks for Blocked, a derived column.
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardMoveRight)
            .await
    );
    let request = state(&app, pane_id)
        .transient
        .pending_board_move
        .clone()
        .expect("the move is in flight");
    assert_eq!(request.to, IssueBoardMoveTargetV1::Blocked);
    assert_eq!(request.expected_row_version, 4);

    let refusal = IssueBoardMoveRefusalV1 {
        code: IssueBoardMoveRefusalCodeV1::DerivedColumn,
        issue_id: request.issue_id,
        from_column: Some(IssueBoardColumnV1::Ready),
        to: IssueBoardMoveTargetV1::Blocked,
        reason: "blocked is derived from live daemon state".to_string(),
        next_action: IssueBoardMoveRefusalCodeV1::DerivedColumn
            .next_action()
            .to_string(),
    };
    let error = board_move_error(crate::client::ClientError::Rpc {
        code: -32602,
        message: "issue_board_move_refused".to_string(),
        data: Some(serde_json::to_value(&refusal).unwrap()),
    });
    let generation = state(&app, pane_id).generation(IssueWorkspaceDataKind::BoardMove);
    app.apply_issue_workspace_event(IssueWorkspaceAsyncEvent {
        pane_id,
        project_id: Some(project_id),
        data_kind: IssueWorkspaceDataKind::BoardMove,
        generation,
        request_identity: IssueWorkspaceRequestIdentity::BoardMove(request.idempotency_key),
        outcome: Err(error),
    });

    let state = state(&app, pane_id);
    assert_eq!(state.transient.pending_board_move, None);
    let notice = state.transient.board_notice.as_ref().expect("a notice");
    assert!(notice.error);
    assert_eq!(
        notice.text,
        format!(
            "Move refused (derived_column): blocked is derived from live daemon state — {}",
            refusal.next_action
        )
    );
    assert!(
        state
            .transient
            .in_flight
            .contains(&IssueWorkspaceDataKind::Board),
        "a settled move re-reads the board"
    );
    assert_eq!(
        state.local.board.issue_id,
        Some(request.issue_id),
        "the card stays selected where the daemon left it"
    );
}

#[tokio::test]
async fn an_accepted_move_to_done_reports_and_a_second_move_waits() {
    let (mut app, project_id, pane_id) = board_app();
    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![
            card(4, IssueBoardColumnV1::Ready),
            card(5, IssueBoardColumnV1::Done),
        ],
    )
    .await;
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardDone)
            .await
    );
    let request = state(&app, pane_id)
        .transient
        .pending_board_move
        .clone()
        .expect("the move is in flight");
    assert_eq!(request.to, IssueBoardMoveTargetV1::Done);
    assert_eq!(request.before_issue_id, Some(Uuid::from_u128(5)));
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardMoveUp)
            .await
    );
    assert_eq!(
        state(&app, pane_id)
            .transient
            .board_notice
            .as_ref()
            .map(|notice| notice.text.as_str()),
        Some("A card move is still saving…")
    );
    assert_eq!(
        state(&app, pane_id)
            .transient
            .pending_board_move
            .as_ref()
            .map(|pending| &pending.idempotency_key),
        Some(&request.idempotency_key),
        "the first move is still the one in flight"
    );
}

fn render_text(app: &mut App, pane_id: PaneId, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            crate::ui::issue_board::render_issue_board(frame, area, true, state_mut(app, pane_id));
        })
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|row| {
            (0..width)
                .map(|column| buffer[(column, row)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// #6298: `z` cycles the swimlanes, the lane headers group each column and
/// `j`/`k` follow the order the lanes show.
#[tokio::test]
async fn swimlanes_group_the_cards_of_a_column_and_navigation_follows_them() {
    let (mut app, project_id, pane_id) = board_app();
    let mut first = card(1, IssueBoardColumnV1::Ready);
    first.priority = Some(3);
    let mut second = card(2, IssueBoardColumnV1::Ready);
    second.priority = Some(1);
    open_board(&mut app, pane_id, project_id, vec![first, second]).await;
    let context = ActionContext::from_app(&app);
    assert_eq!(
        action_for(&context, KeyCode::Char('z')),
        ActionAvailability::Available(ActionRequest::plain(ActionId::IssueBoardLanes))
    );

    // Lanes off: one list, no lane header.
    let plain = render_text(&mut app, pane_id, 140, 16);
    assert!(!plain.contains("Lanes:"), "{plain}");

    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardLanes)
            .await
    );
    assert_eq!(
        state(&app, pane_id).local.board_lane,
        crate::types::IssueBoardLane::Priority
    );
    let text = render_text(&mut app, pane_id, 140, 16);
    assert!(text.contains("Lanes: priority"), "{text}");
    assert!(text.contains("── P1 (1)"), "{text}");
    assert!(text.contains("── P3 (1)"), "{text}");
    let p1 = text.find("── P1").expect("P1 header");
    let p3 = text.find("── P3").expect("P3 header");
    assert!(p1 < p3, "P1 is shown above P3: {text}");

    // The cursor opened on card 1 (rank order); with lanes the card shown
    // after it is none, and the card above it is card 2 (P1).
    assert!(app.handle_issue_workspace_action(ActionId::MoveUp).await);
    assert_eq!(
        state(&app, pane_id).local.board.issue_id,
        Some(Uuid::from_u128(2))
    );

    // Label, then back to none.
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardLanes)
            .await
    );
    assert!(
        render_text(&mut app, pane_id, 140, 16).contains("── kanban (2)"),
        "both cards share the label lane"
    );
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardLanes)
            .await
    );
    assert_eq!(
        state(&app, pane_id).local.board_lane,
        crate::types::IssueBoardLane::None
    );
}

/// #6298: `w` sets a limit on the cursor's column (off by default); a column
/// over it is marked, and the limit never stops a move.
#[tokio::test]
async fn a_wip_limit_marks_its_column_when_it_is_over() {
    let (mut app, project_id, pane_id) = board_app();
    let cards = (1..=4)
        .map(|number| card(number, IssueBoardColumnV1::Ready))
        .collect();
    open_board(&mut app, pane_id, project_id, cards).await;
    let context = ActionContext::from_app(&app);
    assert_eq!(
        action_for(&context, KeyCode::Char('w')),
        ActionAvailability::Available(ActionRequest::plain(ActionId::IssueBoardWipLimit))
    );
    assert!(
        state(&app, pane_id).local.board_wip.is_empty(),
        "limits are off by default"
    );
    let off = render_text(&mut app, pane_id, 140, 16);
    assert!(off.contains("Ready 4 "), "{off}");

    // The cursor is in Ready: 3 is under four cards.
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardWipLimit)
            .await
    );
    assert_eq!(
        state(&app, pane_id)
            .local
            .board_wip
            .get(&IssueBoardColumnV1::Ready),
        Some(&3)
    );
    let over = render_text(&mut app, pane_id, 140, 16);
    assert!(over.contains("Ready 4/3 OVER"), "{over}");

    // 5 is not over four cards.
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueBoardWipLimit)
            .await
    );
    let under = render_text(&mut app, pane_id, 140, 16);
    assert!(under.contains("Ready 4/5 "), "{under}");

    // Past 13 the limit is off again.
    for _ in 0..3 {
        assert!(
            app.handle_issue_workspace_action(ActionId::IssueBoardWipLimit)
                .await
        );
    }
    assert!(state(&app, pane_id).local.board_wip.is_empty());
}

/// A saved pane written before lanes and limits existed still loads.
#[test]
fn a_pane_state_saved_before_lanes_and_limits_loads_with_both_off() {
    let local: crate::types::IssueLocalPaneState = serde_json::from_str("{}").unwrap();
    assert_eq!(local.board_lane, crate::types::IssueBoardLane::None);
    assert!(local.board_wip.is_empty());
    let mut saved = local.clone();
    saved.board_lane = crate::types::IssueBoardLane::Label;
    saved.board_wip.insert(IssueBoardColumnV1::InProgress, 5);
    let json = serde_json::to_string(&saved).unwrap();
    let back: crate::types::IssueLocalPaneState = serde_json::from_str(&json).unwrap();
    assert_eq!(back, saved);
}

fn push(event_type: &str, data: serde_json::Value) -> rsi_common::rpc::BusEvent {
    rsi_common::rpc::BusEvent {
        event_type: event_type.to_string(),
        timestamp: Utc::now(),
        data,
    }
}

fn board_in_flight(app: &App, pane_id: PaneId) -> bool {
    state(app, pane_id)
        .transient
        .in_flight
        .contains(&IssueWorkspaceDataKind::Board)
}

/// #6311: the daemon's `issue_board_changed` push re-reads the board of that
/// project, and only that board.
#[tokio::test]
async fn an_issue_board_changed_push_rereads_the_board_of_its_project() {
    let (mut app, project_id, pane_id) = board_app();
    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![card(7, IssueBoardColumnV1::Ready)],
    )
    .await;
    assert!(
        !board_in_flight(&app, pane_id),
        "the first read has settled"
    );
    let before = state(&app, pane_id).generation(IssueWorkspaceDataKind::Board);

    // Another project's change is not this board's.
    let other = serde_json::json!({ "project_id": Uuid::new_v4() });
    assert!(!app.apply_push_event(push("issue_board_changed", other)));
    assert!(!board_in_flight(&app, pane_id));

    let own = serde_json::json!({ "project_id": project_id });
    assert!(app.apply_push_event(push("issue_board_changed", own.clone())));
    assert!(
        board_in_flight(&app, pane_id),
        "the push began a board read"
    );
    let first = state(&app, pane_id).generation(IssueWorkspaceDataKind::Board);
    assert!(first > before);

    // A burst while that read is out stays one read in flight: the newest
    // wanted generation is kept, so the answer to the older one is re-read.
    assert!(app.apply_push_event(push("issue_board_changed", own)));
    assert!(board_in_flight(&app, pane_id));
    assert!(state(&app, pane_id).generation(IssueWorkspaceDataKind::Board) > first);
}

/// #6311: a lagged stream may have dropped a board change, so a
/// `subscription_reset` re-reads every board, and a board that is not shown
/// (the table view) is never read.
#[tokio::test]
async fn a_subscription_reset_rereads_the_board_and_a_table_view_is_left_alone() {
    let (mut app, project_id, pane_id) = board_app();
    let own = serde_json::json!({ "project_id": project_id });
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Table);
    assert!(!app.apply_push_event(push("issue_board_changed", own)));
    assert!(
        !board_in_flight(&app, pane_id),
        "the table view is not a board"
    );

    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![card(7, IssueBoardColumnV1::Ready)],
    )
    .await;
    assert!(!board_in_flight(&app, pane_id));
    app.apply_push_event(push(
        "subscription_reset",
        serde_json::json!({ "missed": 9 }),
    ));
    assert!(
        board_in_flight(&app, pane_id),
        "the reset re-read the board"
    );
}

/// #6603: `<Space>T` opens the theme picker while the Issues pane is focused,
/// in the table and on the Kanban board, where a bare `T` runs the topology.
#[tokio::test]
async fn space_shift_t_opens_the_theme_picker_in_the_issues_table_and_kanban_board() {
    let (mut app, project_id, pane_id) = board_app();
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Table);

    crate::event::step_once(&mut app, key(KeyCode::Char(' '))).await;
    crate::event::step_once(&mut app, key(KeyCode::Char('T'))).await;
    assert!(matches!(
        app.overlay,
        crate::types::OverlayState::ThemePicker { .. }
    ));
    crate::event::step_once(&mut app, key(KeyCode::Esc)).await;
    assert!(matches!(app.overlay, crate::types::OverlayState::None));

    open_board(
        &mut app,
        pane_id,
        project_id,
        vec![card(1, IssueBoardColumnV1::Backlog)],
    )
    .await;
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Board);

    crate::event::step_once(&mut app, key(KeyCode::Char(' '))).await;
    crate::event::step_once(&mut app, key(KeyCode::Char('T'))).await;
    assert!(matches!(
        app.overlay,
        crate::types::OverlayState::ThemePicker { .. }
    ));
}

/// A row of the table page: the Issue `number` with `labels`, blocked or
/// ready.
fn table_row(
    project_id: Uuid,
    number: i64,
    labels: &[&str],
    readiness: IssueWorkspaceReadinessV1,
) -> IssueWorkspaceRowV1 {
    let at = "2026-12-25T10:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .expect("a time");
    IssueWorkspaceRowV1 {
        issue: rsi_common::types::Issue {
            id: Uuid::from_u128(number as u128),
            project_id,
            display_number: number,
            title: format!("Table fixture {number}"),
            body: String::new(),
            status: IssueStatus::Open,
            priority: Some(2),
            labels: labels.iter().map(|label| (*label).to_string()).collect(),
            assignee: None,
            created_by_session_id: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            created_at: at,
            updated_at: at,
            closed_at: None,
            archived_at: None,
            row_version: 4,
        },
        readiness,
        open_blocker_count: u32::from(readiness == IssueWorkspaceReadinessV1::Blocked),
        dependent_count: 0,
    }
}

/// The table page the daemon would answer to the Local read now wanted.
fn page_event(
    app: &App,
    pane_id: PaneId,
    project_id: Uuid,
    rows: Vec<IssueWorkspaceRowV1>,
) -> IssueWorkspaceAsyncEvent {
    let kind = IssueWorkspaceDataKind::LocalPage;
    let state = state(app, pane_id);
    IssueWorkspaceAsyncEvent {
        pane_id,
        project_id: Some(project_id),
        data_kind: kind,
        generation: state.generation(kind),
        request_identity: state
            .request_identity(kind)
            .cloned()
            .expect("a Local read is wanted"),
        outcome: Ok(IssueWorkspaceAsyncPayload::LocalPage {
            cursor: None,
            direction: rsi_common::issue_workspace::PageDirectionV1::Forward,
            page: IssueWorkspacePageV1 {
                rows,
                previous_cursor: None,
                next_cursor: None,
            },
        }),
    }
}

/// The rows of the whole Issues pane, drawn 180 cells wide and 20 rows high,
/// each without the blanks at its end. Row 1 is the second row of the header;
/// row 2 is the top border of the table or of the board, with its title.
fn pane_rows(app: &App, pane_id: PaneId) -> Vec<String> {
    let mut drawn = state(app, pane_id).clone();
    let backend = ratatui::backend::TestBackend::new(180, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            crate::ui::issues::render_issue_workspace(frame, area, true, &mut drawn, app);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..20u16)
        .map(|row| {
            let cells: String = (0..180u16)
                .map(|column| buffer[(column, row)].symbol())
                .collect();
            cells.trim_end().to_string()
        })
        .collect()
}

/// The table page is read with the operator-only filter and holds a blocked
/// row, a review and an operator request. A dependency is then removed
/// elsewhere, and the page is not read again. Over the board, which is read
/// after it and without the table's filters, the header's second row holds
/// what the board gives and nothing of the page.
#[tokio::test]
async fn the_header_over_the_board_holds_nothing_counted_from_the_table_page() {
    use IssueWorkspaceReadinessV1::{Blocked, Ready};
    let page_kind = IssueWorkspaceDataKind::LocalPage;
    let of_the_page = " 2 on this page · 1 review · ◆ 2 operator requests · ? 1 operator decision \
                       · × 1 blocked · ◆ operator only";
    let (mut app, project_id, pane_id) = board_app();
    assert!(
        app.handle_issue_workspace_action(ActionId::IssueOperatorFilter)
            .await
    );
    assert!(state(&app, pane_id).local.filters.operator_only());
    let page = vec![
        table_row(project_id, 11, &["operator-request"], Blocked),
        table_row(project_id, 12, &["review", "operator-decision"], Ready),
        table_row(project_id, 13, &["operator-request"], Ready),
    ];
    let event = page_event(&app, pane_id, project_id, page.clone());
    app.apply_issue_workspace_event(event);
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Table);
    let table = pane_rows(&app, pane_id);
    assert_eq!(table[1], of_the_page, "the table counts its own page");
    assert!(table[2].contains("◆ operator only]"), "{}", table[2]);
    let page_reads = state(&app, pane_id).generation(page_kind);

    crate::event::step_once(&mut app, key(KeyCode::Char('v'))).await;
    assert_eq!(
        state(&app, pane_id).local.view,
        IssueLocalView::Board,
        "v switches to the board"
    );
    assert!(board_in_flight(&app, pane_id), "and reads it");
    let unread = pane_rows(&app, pane_id);
    assert_eq!(unread[1], "", "a board not read yet: an empty row");
    assert!(unread[2].contains(" Board [Loading] "), "{}", unread[2]);

    let cards = vec![
        card(11, IssueBoardColumnV1::Ready),
        card(12, IssueBoardColumnV1::Verifying),
        card(13, IssueBoardColumnV1::Ready),
    ];
    let event = board_event(&app, pane_id, project_id, board(project_id, cards));
    app.apply_issue_workspace_event(event);
    let none_blocked = pane_rows(&app, pane_id);
    assert_eq!(
        none_blocked[1], "",
        "nothing blocked on the board: an empty row"
    );
    assert!(
        none_blocked[2].contains(" Board [Live] "),
        "{}",
        none_blocked[2]
    );
    assert!(
        none_blocked.iter().any(|row| row.contains(" Blocked 0 ")),
        "the Blocked column's own count: {none_blocked:?}"
    );
    let pane = state(&app, pane_id);
    assert_eq!(
        pane.generation(page_kind),
        page_reads,
        "the table page is not read again"
    );
    assert!(!pane.transient.in_flight.contains(&page_kind));
    assert_eq!(
        pane.transient.current_page.as_ref().map(|held| &held.rows),
        Some(&page),
        "and still holds its blocked row"
    );

    let own = serde_json::json!({ "project_id": project_id });
    assert!(app.apply_push_event(push("issue_board_changed", own)));
    let cards = vec![
        card(11, IssueBoardColumnV1::Blocked),
        card(12, IssueBoardColumnV1::Verifying),
        card(13, IssueBoardColumnV1::Blocked),
    ];
    let event = board_event(&app, pane_id, project_id, board(project_id, cards));
    app.apply_issue_workspace_event(event);
    let two_blocked = pane_rows(&app, pane_id);
    assert_eq!(two_blocked[1], " × 2 blocked", "the board's own count");
    assert!(
        two_blocked.iter().any(|row| row.contains(" Blocked 2 ")),
        "{two_blocked:?}"
    );
    assert!(state(&app, pane_id).local.filters.operator_only());

    crate::event::step_once(&mut app, key(KeyCode::Char('v'))).await;
    assert_eq!(state(&app, pane_id).local.view, IssueLocalView::Table);
    assert_eq!(
        pane_rows(&app, pane_id)[1],
        of_the_page,
        "back in the table the row is the page's again"
    );
}
