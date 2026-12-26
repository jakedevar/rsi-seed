use super::*;
use crate::app::app_test_helpers::{SidebarTree, baseline_session, with_detail_sidebar_tree};
use crate::client::DaemonClient;
use crate::commands::{CommandResult, parse_command};
use crate::modalkit_types::LcAction;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::operator_todos::{OperatorTodoListResultV1, OperatorTodoStatusV1, OperatorTodoV1};
use rsi_common::types::{Session, SessionKind};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const STORED: &str = "32acf9de-1111-4222-8333-444455556666";
const TWIN: &str = "32acf9de-9999-4222-8333-444455556666";
const STORED_EPIC: &str = "5197deb6-95ee-4dd1-9d43-85be8b7ca49b";
const STORED_GROUP: &str = "ab8e2a64-0000-4000-8000-000000000001";

fn id(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("uuid")
}

fn row(session_id: &str, kind: SessionKind, parent: Option<&str>) -> Session {
    let mut session = baseline_session(id(session_id), kind);
    session.parent_id = parent.map(id);
    session
}

fn answer(rows: &[Session], request: &serde_json::Value) -> Option<serde_json::Value> {
    let params = &request["params"];
    match request["method"].as_str()? {
        "GetSession" => {
            let wanted = params["session_id"].as_str()?;
            let found = rows.iter().find(|s| s.id.to_string() == wanted)?;
            serde_json::to_value(found).ok()
        }
        "ResolveSessionIdPrefix" => {
            let prefix = params["id_prefix"].as_str()?;
            let ids: Vec<Uuid> = rows
                .iter()
                .map(|s| s.id)
                .filter(|id| id.simple().to_string().starts_with(prefix))
                .collect();
            Some(serde_json::json!({ "session_ids": ids, "truncated": false }))
        }
        _ => None,
    }
}

async fn daemon_with(app: &mut App, rows: Vec<Session>) -> tempfile::TempDir {
    let directory = crate::test_support::socket_tempdir().expect("socket directory");
    let path = directory.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&path).expect("listener");
    let rows = Arc::new(rows);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let rows = Arc::clone(&rows);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                        return;
                    };
                    let mut reply = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
                    match answer(&rows, &request) {
                        Some(result) => reply["result"] = result,
                        None => {
                            reply["error"] =
                                serde_json::json!({"code": -32000, "message": "not found"});
                        }
                    }
                    if writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    app.client = DaemonClient::new(path);
    app.client.connect().await.expect("connect");
    directory
}

fn todo_linking(app: &mut App, session_id: Uuid) {
    let fixed = "2026-01-31T00:00:00Z".parse().expect("time");
    let item = OperatorTodoV1 {
        id: Uuid::new_v4(),
        scope: "operator".into(),
        project_id: None,
        todo_key: "act".into(),
        title: "Act on a session".into(),
        how: "Options:\n- A (pick): open it".into(),
        commands: Vec::new(),
        link: Some(format!("session:{session_id}")),
        priority: 2,
        added_by: "operator".into(),
        status: OperatorTodoStatusV1::Open,
        evidence: None,
        evidence_observed: false,
        closed_by: None,
        created_at: fixed,
        updated_at: fixed,
        closed_at: None,
    };
    app.todo_panel.open = true;
    app.todo_panel.apply(OperatorTodoListResultV1 {
        open: vec![item],
        ..OperatorTodoListResultV1::default()
    });
}

fn expanded(app: &App, id: Uuid) -> bool {
    app.sessions[&id].list_card_expanded
}

fn assert_landed_on(app: &App, id: Uuid) {
    let shown = match app.focused_pane() {
        Some(Pane::SessionDetail { session_id }) => Some(*session_id),
        _ => None,
    };
    assert_eq!(shown, Some(id), "detail pane");
    assert_eq!(app.selected_session_id_from_list(), Some(id), "cursor");
}

fn said(app: &App, text: &str) -> bool {
    app.notifications.iter().any(|n| n.message.contains(text))
}

#[tokio::test]
async fn a_todo_link_opens_a_session_under_a_folded_epic() {
    let (
        mut app,
        SidebarTree {
            group, epic, leaf, ..
        },
    ) = with_detail_sidebar_tree();
    todo_linking(&mut app, leaf);

    crate::overlay::todo_popup::open_todo_popup(&mut app, None);

    let key = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE);
    crate::overlay::handle_overlay_key(&mut app, key).await;

    assert_landed_on(&app, leaf);
    assert!(expanded(&app, group) && expanded(&app, epic));
    assert!(app.filtered_session_order.contains(&leaf));
    app.back_to_list();
    assert_eq!(app.selected_session_id_from_list(), Some(leaf));
}

#[tokio::test]
async fn a_todo_link_opens_an_archived_session_the_list_does_not_hold() {
    let (mut app, _tree) = with_detail_sidebar_tree();
    let mut archived = row(STORED, SessionKind::Task, None);
    archived.status = SessionStatus::Archived;
    let _daemon = daemon_with(&mut app, vec![archived]).await;
    todo_linking(&mut app, id(STORED));

    app.todo_open_link().await;

    assert_landed_on(&app, id(STORED));
    assert!(app.filtered_archived_order.contains(&id(STORED)));
}

#[tokio::test]
async fn a_todo_link_to_a_session_that_is_gone_says_so() {
    let (mut app, _tree) = with_detail_sidebar_tree();
    let _daemon = daemon_with(&mut app, Vec::new()).await;
    todo_linking(&mut app, id(STORED));

    app.todo_open_link().await;

    assert!(said(&app, "Linked session is unavailable"));
}

#[tokio::test]
async fn goto_reads_the_missing_parents_and_unfolds_down_to_the_session() {
    let (mut app, _tree) = with_detail_sidebar_tree();
    let _daemon = daemon_with(
        &mut app,
        vec![
            row(STORED_GROUP, SessionKind::Group, None),
            row(STORED_EPIC, SessionKind::Epic, Some(STORED_GROUP)),
            row(STORED, SessionKind::Task, Some(STORED_EPIC)),
        ],
    )
    .await;
    app.search_query = "no row matches this".into();

    app.goto_session(&format!("session:{STORED}")).await;

    assert_landed_on(&app, id(STORED));
    assert!(expanded(&app, id(STORED_GROUP)) && expanded(&app, id(STORED_EPIC)));
    assert!(app.filtered_session_order.contains(&id(STORED)));
}

#[tokio::test]
async fn goto_drills_into_a_parent_that_cannot_show_its_children_in_place() {
    let (mut app, _tree) = with_detail_sidebar_tree();
    let _daemon = daemon_with(
        &mut app,
        vec![
            row(STORED_GROUP, SessionKind::Group, None),
            row(STORED_EPIC, SessionKind::Standard, Some(STORED_GROUP)),
            row(STORED, SessionKind::Task, Some(STORED_EPIC)),
        ],
    )
    .await;

    app.goto_session(STORED).await;

    assert_landed_on(&app, id(STORED));
    assert_eq!(
        app.active_tab().descent_path,
        vec![id(STORED_GROUP), id(STORED_EPIC)]
    );
}

#[tokio::test]
async fn goto_takes_a_unique_prefix_and_names_why_it_cannot_take_others() {
    let (mut app, SidebarTree { viewed, .. }) = with_detail_sidebar_tree();
    let _daemon = daemon_with(
        &mut app,
        vec![
            row(STORED, SessionKind::Task, None),
            row(TWIN, SessionKind::Task, None),
            row(STORED_EPIC, SessionKind::Task, None),
        ],
    )
    .await;

    for (typed, why) in [
        ("32acf9de", "Ambiguous session prefix 32acf9de"),
        (
            "deadbeef",
            "Unknown session: no session id starts with deadbeef",
        ),
        ("5197", "too short"),
        ("the manager", "Not a session id: the manager"),
        ("", "Usage: :goto"),
    ] {
        app.goto_session(typed).await;
        assert!(said(&app, why), "{typed}: {why}");
        assert!(
            matches!(app.focused_pane(), Some(Pane::SessionDetail { session_id }) if *session_id == viewed),
            "{typed} leaves the pane"
        );
    }

    app.goto_session("5197DEB6-95ee").await;
    assert_landed_on(&app, id(STORED_EPIC));
}

#[test]
fn the_goto_command_carries_its_argument() {
    assert_eq!(
        parse_command("goto 32acf9de"),
        CommandResult::LcAction(LcAction::GotoSession("32acf9de".into()))
    );
}

async fn dirty_issue_form_focused_in_the_tab_of_a_session() -> (App, Uuid) {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let linked = app.selected_session_id().expect("a session in the list");
    let project = Uuid::new_v4();
    app.tabs[app.active_tab].project_id = Some(project);
    app.sessions
        .get_mut(&linked)
        .expect("the session's row")
        .session
        .project_id = Some(project);
    app.open_or_focus_issues();
    app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueNew)
        .await;
    assert!(app.issue_editor_open(), "the Create form is open");
    for character in "abc".chars() {
        let key = KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE);
        crate::event::step_once(&mut app, key).await;
    }
    assert_eq!(
        (
            issue_form_title(&app).as_deref(),
            app.focused_pane_unsaved_work()
        ),
        (
            Some("abc"),
            Some(crate::app::navigation::UnsavedWork::IssueDraft)
        ),
        "the focused Issue form holds an unsaved title typed through the key path"
    );
    app.notifications.clear();
    (app, linked)
}

fn issue_form_title(app: &App) -> Option<String> {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state
            .transient
            .editor
            .as_ref()
            .map(|editor| editor.title.clone()),
        _ => None,
    }
}

fn assert_the_only_notice_is_the_forms_refusal(app: &App, state: &str) {
    assert_eq!(app.notifications.len(), 1, "{state}: exactly one notice");
    let notice = app.notifications.back().expect("a notice");
    assert_eq!(
        notice.message,
        crate::app::navigation::UnsavedWork::IssueDraft.session_refusal(),
        "{state}: the notice is the rule's own, under no other text"
    );
    assert_eq!(
        notice.kind,
        crate::types::NotificationKind::Info,
        "{state}: the notice is a plain one, not an error"
    );
    assert_eq!(
        issue_form_title(app).as_deref(),
        Some("abc"),
        "{state}: the form and its text are there"
    );
}

#[tokio::test]
async fn a_todo_link_to_a_session_whose_tab_has_a_dirty_issue_form_focused_shows_the_forms_notice_and_not_an_error()
 {
    let (mut app, linked) = dirty_issue_form_focused_in_the_tab_of_a_session().await;
    todo_linking(&mut app, linked);

    app.todo_open_link().await;

    assert_the_only_notice_is_the_forms_refusal(&app, "the to-do link");
    assert!(
        !said(&app, "unavailable"),
        "a refusal is not reported as a session that is not there"
    );
}

#[tokio::test]
async fn goto_to_a_session_whose_tab_has_a_dirty_issue_form_focused_shows_the_forms_notice_and_not_an_error()
 {
    let (mut app, linked) = dirty_issue_form_focused_in_the_tab_of_a_session().await;

    app.goto_session(&linked.to_string()).await;

    assert_the_only_notice_is_the_forms_refusal(&app, ":goto");
}

#[tokio::test]
async fn opening_a_session_anywhere_tells_a_refusal_over_unsaved_work_from_a_session_that_is_not_there_by_type()
 {
    let (mut app, linked) = dirty_issue_form_focused_in_the_tab_of_a_session().await;
    assert_eq!(
        app.open_session_anywhere(linked).await,
        Err(SessionNotOpened::UnsavedWork(
            crate::app::navigation::UnsavedWork::IssueDraft
        )),
        "a session whose pane holds unsaved work"
    );

    let _daemon = daemon_with(&mut app, Vec::new()).await;
    let answer = app.open_session_anywhere(id(STORED)).await;
    assert!(
        matches!(
            &answer,
            Err(SessionNotOpened::Unavailable(why)) if why.contains(STORED) && why.contains("is unavailable")
        ),
        "a session the daemon does not have: {answer:?}"
    );
}

#[tokio::test]
async fn a_todo_link_to_a_session_that_is_not_there_still_shows_the_error_it_showed_before() {
    let (mut app, _tree) = with_detail_sidebar_tree();
    let _daemon = daemon_with(&mut app, Vec::new()).await;
    todo_linking(&mut app, id(STORED));

    app.todo_open_link().await;

    let wanted = format!("Linked session is unavailable: Session {STORED} is unavailable:");
    let notice = app
        .notifications
        .iter()
        .find(|notice| notice.message.starts_with(&wanted));
    assert_eq!(
        notice.map(|notice| notice.kind),
        Some(crate::types::NotificationKind::OperationFailed),
        "the error names the linked session and is an error: {:?}",
        crate::app::app_test_helpers::notification_texts(&app)
    );
}
