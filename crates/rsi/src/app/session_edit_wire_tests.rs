//! Rename, pin and the two history lists, answered as seedd builds its
//! replies (crates/seedd/src/session_edits.rs): what the operator reads and
//! what the rows hold after each.

use crate::app::app_test_helpers as helpers;
use crate::types::OverlayState;
use rsi_common::types::{Session, SessionStatus};
use serde_json::{Value, json};
use uuid::Uuid;

/// The pin timestamp as seedd's store writes it: `Utc::now().to_rfc3339()`
/// (crates/rsid-store/src/store/sessions.rs:3073).
const PINNED_AT: &str = "2026-12-25T06:30:00.123456789+00:00";

/// One history row as seedd sends it: the row seedd's own test stores
/// (crates/seedd/tests/session_edits.rs:59-63), read into the shared
/// `Session` and serialized as the list reply is
/// (crates/seedd/src/session_edits.rs:103, `serde_json::to_value(sessions)`).
fn seedd_row(status: SessionStatus, query: &str) -> (Uuid, Value) {
    let id = Uuid::new_v4();
    let stored: Session = serde_json::from_value(json!({
        "id": id, "status": status, "project_id": Uuid::new_v4(),
        "query": query, "working_dir": "/tmp/seedd-work", "title": "original",
        "created_at": "2026-12-25T06:00:00Z", "updated_at": "2026-12-25T06:00:00Z",
    }))
    .expect("the row seedd stores");
    (
        id,
        serde_json::to_value(stored).expect("the row seedd sends"),
    )
}

#[tokio::test]
async fn a_rename_answered_ok_false_says_it_failed_and_keeps_the_old_title() {
    let mut app = helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("selected session");
    app.sessions
        .get_mut(&session_id)
        .expect("session")
        .session
        .title = Some("Old title".to_owned());
    let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;

    // seedd answers `{ "ok": true }` (session_edits.rs:71); `false` is the
    // other value of that field.
    let (_, request) = tokio::join!(
        app.rename_session_by_id(session_id, "New title".to_owned()),
        helpers::answer_next_request(&listener, Ok(json!({"ok": false})))
    );

    assert_eq!(request["method"], "UpdateSessionTitle");
    assert_eq!(
        request["params"],
        json!({"session_id": session_id, "title": "New title"})
    );
    assert_eq!(
        helpers::notification_texts(&app),
        ["Rename failed: Protocol error: the daemon did not store the title (ok: false)"]
    );
    assert_eq!(
        app.sessions[&session_id].session.title.as_deref(),
        Some("Old title")
    );
}

#[tokio::test]
async fn a_rename_answered_without_ok_says_so_and_keeps_the_old_title() {
    // seedd always sends `ok` (session_edits.rs:71); these answers lack it.
    for reply in [Value::Null, json!({}), json!({"title": "New title"})] {
        let mut app = helpers::with_session_list(1);
        let session_id = app.selected_session_id().expect("selected session");
        app.sessions
            .get_mut(&session_id)
            .expect("session")
            .session
            .title = Some("Old title".to_owned());
        let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;

        let (_, request) = tokio::join!(
            app.rename_session_by_id(session_id, "New title".to_owned()),
            helpers::answer_next_request(&listener, Ok(reply.clone()))
        );

        assert_eq!(request["method"], "UpdateSessionTitle");
        assert_eq!(
            helpers::notification_texts(&app),
            [
                "Rename failed: Protocol error: the daemon's answer does not say whether the title was stored (no ok field)"
            ],
            "{reply}"
        );
        assert_eq!(
            app.sessions[&session_id].session.title.as_deref(),
            Some("Old title"),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn a_pin_answered_without_pinned_at_says_so_and_leaves_the_row_as_it_was() {
    let stamp = chrono::DateTime::parse_from_rfc3339(PINNED_AT)
        .expect("timestamp")
        .with_timezone(&chrono::Utc);
    // seedd always sends the `pinned_at` key, null when the session is
    // unpinned (session_edits.rs:83); these answers lack it. A pinned row
    // stays pinned and an unpinned row stays unpinned.
    for reply in [Value::Null, json!({}), json!({"ok": true})] {
        for pinned_before in [Some(stamp), None] {
            let mut app = helpers::with_session_list(1);
            let session_id = app.selected_session_id().expect("selected session");
            app.sessions
                .get_mut(&session_id)
                .expect("session")
                .session
                .pinned_at = pinned_before;
            let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;

            let (_, request) = tokio::join!(
                app.toggle_pin_focused_session(),
                helpers::answer_next_request(&listener, Ok(reply.clone()))
            );

            assert_eq!(request["method"], "TogglePin");
            assert_eq!(
                helpers::notification_texts(&app),
                [
                    "Pin failed: Protocol error: the daemon's answer does not say whether the session is pinned (no pinned_at field)"
                ],
                "{reply}"
            );
            assert_eq!(
                app.sessions[&session_id].session.pinned_at, pinned_before,
                "{reply}"
            );
        }
    }
}

#[tokio::test]
async fn a_pin_reply_with_a_timestamp_pins_the_row_and_null_unpins_it() {
    let stamp = chrono::DateTime::parse_from_rfc3339(PINNED_AT)
        .expect("timestamp")
        .with_timezone(&chrono::Utc);
    // seedd answers `{ "pinned_at": <the store's string or null> }`
    // (session_edits.rs:83).
    let cases = [
        (
            json!({"pinned_at": PINNED_AT}),
            "Session pinned",
            Some(stamp),
        ),
        (json!({"pinned_at": null}), "Session unpinned", None),
    ];
    for (reply, notice, pinned_at) in cases {
        let mut app = helpers::with_session_list(1);
        let session_id = app.selected_session_id().expect("selected session");
        // The row starts in the other state.
        app.sessions
            .get_mut(&session_id)
            .expect("session")
            .session
            .pinned_at = pinned_at.is_none().then_some(stamp);
        let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;

        let (_, request) = tokio::join!(
            app.toggle_pin_focused_session(),
            helpers::answer_next_request(&listener, Ok(reply))
        );

        assert_eq!(request["method"], "TogglePin");
        assert_eq!(request["params"], json!({"session_id": session_id}));
        assert_eq!(helpers::notification_texts(&app), [notice]);
        assert_eq!(app.sessions[&session_id].session.pinned_at, pinned_at);
    }
}

#[tokio::test]
async fn an_empty_archive_list_and_a_row_from_seedd_fill_the_archive_view() {
    let (id, row) = seedd_row(SessionStatus::Archived, "Archived by seedd");
    for (reply, expected) in [(json!([]), Vec::new()), (json!([row]), vec![id])] {
        let mut app = helpers::with_session_list(0);
        let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;

        let (_, request) = tokio::join!(
            app.refresh_archived_sessions(),
            helpers::answer_next_request(&listener, Ok(reply))
        );

        assert_eq!(request["method"], "ListArchivedSessions");
        // seedd refuses an unknown field (session_edits.rs:31-35).
        assert_eq!(request["params"], json!({}));
        assert_eq!(helpers::notification_texts(&app), Vec::<String>::new());
        assert_eq!(app.filtered_archived_order, expected);
        for id in &expected {
            let session = &app.sessions[id].session;
            assert_eq!(session.query, "Archived by seedd");
            assert_eq!(session.title.as_deref(), Some("original"));
            assert_eq!(session.status, SessionStatus::Archived);
        }
    }
}

#[tokio::test]
async fn an_empty_trash_says_so_and_a_row_from_seedd_opens_the_trash_browser() {
    let mut app = helpers::with_session_list(0);
    let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;
    let (_, request) = tokio::join!(
        crate::overlay::open_trash_browser(&mut app),
        helpers::answer_next_request(&listener, Ok(json!([])))
    );
    assert_eq!(request["method"], "ListDeletedSessions");
    assert_eq!(request["params"], json!({}));
    assert_eq!(helpers::notification_texts(&app), ["Trash is empty"]);
    assert!(matches!(app.overlay, OverlayState::None));

    let (id, row) = seedd_row(SessionStatus::Deleted, "Deleted by seedd");
    let mut app = helpers::with_session_list(0);
    let project_id = Uuid::new_v4();
    app.current_project_id = Some(project_id);
    let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;
    let (_, request) = tokio::join!(
        crate::overlay::open_trash_browser(&mut app),
        helpers::answer_next_request(&listener, Ok(json!([row])))
    );
    assert_eq!(request["params"], json!({"project_id": project_id}));
    assert_eq!(helpers::notification_texts(&app), Vec::<String>::new());
    let OverlayState::TrashBrowser { sessions, .. } = &app.overlay else {
        panic!("the trash browser is not open");
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, id);
    assert_eq!(sessions[0].status, SessionStatus::Deleted);

    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .expect("draw");
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(screen.contains("Deleted by seedd"), "{screen}");
}
