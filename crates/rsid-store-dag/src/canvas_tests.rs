use super::Store;
use crate::prelude::CanvasStore;
use rsi_common::canvas::{
    CanvasDeleteRequestV1, CanvasError, CanvasHistoryRequestV1, ValidatedCanvas,
};
use rsi_common::types::{EventType, NewIssue, Project, Session, SessionKind, SessionStatus};
use rsid_store::test_support::make_test_session;
use serde_json::json;
use uuid::Uuid;

fn input(key: Uuid, title: &str, content: &str, issue: Option<Uuid>) -> ValidatedCanvas {
    ValidatedCanvas::from_value(&json!({
        "idempotency_key": key, "title": title, "kind": "html", "content": content, "issue_id": issue
    }))
    .unwrap()
}

fn caller(store: &Store) -> Session {
    let session = make_test_session();
    let project_id = session.project_id.unwrap();
    if store.get_project(project_id).unwrap().is_none() {
        store
            .insert_project(&rsi_common::types::Project {
                id: project_id,
                name: "Canvas fixture".into(),
                path: None,
                description: None,
                color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .unwrap();
    }
    store.insert_session(&session).unwrap();
    session
}

fn history(project_id: Uuid, before_sequence: Option<i64>) -> CanvasHistoryRequestV1 {
    CanvasHistoryRequestV1 {
        project_id,
        before_sequence,
        limit: Some(1),
    }
}

fn scope_error(error: crate::error::DaemonError, expected: CanvasError) {
    assert_eq!(error.to_string(), expected.code());
}

fn seed_issue_v97_authority_topology(store: &Store) -> (Uuid, Project) {
    let project = Project {
        id: Uuid::new_v4(),
        name: "V97 guarded Issue project".to_string(),
        path: None,
        description: None,
        color: Project::DEFAULT_COLOR.to_string(),
        context_files: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    store.insert_project(&project).unwrap();

    let mut group = make_test_session();
    group.project_id = Some(project.id);
    group.session_kind = SessionKind::Group;
    store.insert_session(&group).unwrap();

    let mut epic = make_test_session();
    epic.project_id = Some(project.id);
    epic.session_kind = SessionKind::Epic;
    epic.parent_id = Some(group.id);
    store.insert_session(&epic).unwrap();

    let mut caller = make_test_session();
    caller.project_id = Some(project.id);
    caller.session_kind = SessionKind::Task;
    caller.parent_id = Some(epic.id);
    store.insert_session(&caller).unwrap();
    store.set_lead_session(epic.id, Some(caller.id)).unwrap();
    (caller.id, project)
}

#[test]
fn neither_delete_route_removes_the_statements_page_8510() {
    let store = Store::open_in_memory().unwrap();
    let project_id = Uuid::new_v4();
    let page = CanvasDeleteRequestV1 {
        project_id,
        item_id: rsi_common::statements::page_item_id(project_id),
    };
    scope_error(
        store.delete_canvas(&page).unwrap_err(),
        CanvasError::OutOfScope,
    );
    scope_error(
        store
            .delete_canvas_with_key(&page, Uuid::new_v4())
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
}

#[test]
fn canvas_scope_is_own_live_project_and_existing_issue_authority() {
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let issue = store
        .create_issue(&NewIssue {
            project_id,
            title: "Outside the caller's Issue authority".into(),
            body: String::new(),
            priority: None,
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    let (lead, other_project) = seed_issue_v97_authority_topology(&store);
    let other_issue = store
        .create_issue(&NewIssue {
            project_id: other_project.id,
            title: "Authorized Issue".into(),
            body: String::new(),
            priority: None,
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    scope_error(
        store
            .publish_canvas(
                lead,
                1,
                &input(Uuid::new_v4(), "Other project", "html", Some(issue.id)),
            )
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
    let (receipt, _) = store
        .publish_canvas(
            lead,
            1,
            &input(
                Uuid::new_v4(),
                "Authorized Issue",
                "html",
                Some(other_issue.id),
            ),
        )
        .unwrap();
    let page = store
        .canvas_history(&history(other_project.id, None))
        .unwrap();
    assert_eq!(
        (page.items[0].id, page.items[0].issue_id),
        (receipt.item_id, Some(other_issue.id))
    );
    for issue_id in [issue.id, Uuid::new_v4()] {
        scope_error(
            store
                .publish_canvas(
                    session.id,
                    1,
                    &input(Uuid::new_v4(), "Scope", "html", Some(issue_id)),
                )
                .unwrap_err(),
            CanvasError::OutOfScope,
        );
    }
    let mut unassigned = make_test_session();
    unassigned.project_id = None;
    store.insert_session(&unassigned).unwrap();
    let request = input(Uuid::new_v4(), "Scope", "html", None);
    scope_error(
        store
            .publish_canvas(unassigned.id, 1, &request)
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
    scope_error(
        store
            .publish_canvas(Uuid::new_v4(), 1, &request)
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
    store
        .update_session_status(session.id, SessionStatus::Completed)
        .unwrap();
    scope_error(
        store.publish_canvas(session.id, 1, &request).unwrap_err(),
        CanvasError::OutOfScope,
    );
    assert_eq!(
        store
            .canvas_history(&history(project_id, None))
            .unwrap()
            .items
            .len(),
        0
    );
}

#[test]
fn canvas_events_retries_paging_and_tombstones_keep_one_identity() {
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let key = Uuid::new_v4();
    let request = input(key, "Canvas first", "<p>First</p>", None);
    let (first, event) = store.publish_canvas(session.id, 7, &request).unwrap();
    let event = event.unwrap();
    assert_eq!(event.sequence, 7);
    assert_eq!(event.event_type, EventType::CanvasPublished);
    assert_eq!(event.content, first.item_id.to_string());
    let (replay, event_on_retry) = store.publish_canvas(session.id, 8, &request).unwrap();
    assert_eq!(
        (replay.item_id, replay.created_at, replay.sha256),
        (
            first.item_id,
            first.created_at.clone(),
            first.sha256.clone()
        )
    );
    assert!(replay.deduplicated);
    assert!(event_on_retry.is_none());
    for changed in [
        input(key, "Canvas changed title", "<p>First</p>", None),
        input(key, "Canvas first", "<p>Other</p>", None),
    ] {
        scope_error(
            store.publish_canvas(session.id, 8, &changed).unwrap_err(),
            CanvasError::IdempotencyConflict,
        );
    }
    let (latest, _) = store
        .publish_canvas(
            session.id,
            8,
            &input(Uuid::new_v4(), "Canvas second", "Other", None),
        )
        .unwrap();
    let page = store.canvas_history(&history(project_id, None)).unwrap();
    assert_eq!(page.items[0].id, latest.item_id);
    let previous = store
        .canvas_history(&history(project_id, page.next_before_sequence))
        .unwrap();
    assert_eq!(previous.items[0].id, first.item_id);
    assert_eq!(previous.items[0].sha256, first.sha256);
    assert_eq!(previous.items[0].source_session_id, session.id);

    let deletion = CanvasDeleteRequestV1 {
        project_id,
        item_id: first.item_id,
    };
    let foreign = CanvasDeleteRequestV1 {
        project_id: Uuid::new_v4(),
        ..deletion.clone()
    };
    scope_error(
        store.delete_canvas(&foreign).unwrap_err(),
        CanvasError::NotFound,
    );
    let deleted = store.delete_canvas(&deletion).unwrap();
    let replay_delete = store.delete_canvas(&deletion).unwrap();
    assert_eq!(deleted.deleted_at, replay_delete.deleted_at);
    assert!(replay_delete.deduplicated);
    assert_eq!(
        store
            .canvas_history(&history(project_id, page.next_before_sequence))
            .unwrap()
            .items
            .len(),
        0
    );
    assert_eq!(
        store
            .publish_canvas(session.id, 9, &request)
            .unwrap()
            .0
            .item_id,
        first.item_id
    );
    scope_error(
        store
            .publish_canvas(session.id, 9, &input(key, "Different", "Changed", None))
            .unwrap_err(),
        CanvasError::IdempotencyConflict,
    );
    let tombstone: (Option<String>, Option<Vec<u8>>, i64) = store
        .conn
        .query_row(
            "SELECT title, payload, conversation_event_id FROM canvas_items WHERE id=?1",
            [first.item_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(tombstone, (None, None, event.id));
    let events = store.load_events(session.id).unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| (event.sequence, event.event_type))
            .collect::<Vec<_>>(),
        [
            (7, EventType::CanvasPublished),
            (8, EventType::CanvasPublished)
        ]
    );
    let usage: i64 = store
        .conn
        .query_row("SELECT active_bytes FROM canvas_usage", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(usage, 5);
}

#[test]
fn canvas_transaction_rolls_back_event_and_quota_on_insert_failure() {
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let request = input(Uuid::new_v4(), "Roll back", "Content", None);
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject_canvas BEFORE INSERT ON canvas_items
         BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
    scope_error(
        store.publish_canvas(session.id, 1, &request).unwrap_err(),
        CanvasError::StorageFailure,
    );
    assert_eq!(store.load_events(session.id).unwrap().len(), 0);
    let usage: i64 = store
        .conn
        .query_row("SELECT active_bytes FROM canvas_usage", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(usage, 0);
    store
        .conn
        .execute_batch("DROP TRIGGER reject_canvas;")
        .unwrap();
    let (receipt, event) = store.publish_canvas(session.id, 1, &request).unwrap();
    assert!(!receipt.deduplicated);
    assert_eq!(event.unwrap().content, receipt.item_id.to_string());
}

#[test]
fn concurrent_canvas_publishes_cannot_oversubscribe_project_quota() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("canvas-quota.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let first = caller(&store);
    let second = caller(&store);
    for sequence in 1..512 {
        store
            .publish_canvas(
                first.id,
                sequence,
                &input(Uuid::new_v4(), "Quota fixture", "x", None),
            )
            .unwrap();
    }
    let contender = Store::open(&path).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let first = &first;
        let barrier = &barrier;
        let a = scope.spawn(move || {
            barrier.wait();
            store.publish_canvas(first.id, 512, &input(Uuid::new_v4(), "First", "y", None))
        });
        barrier.wait();
        let b = contender.publish_canvas(second.id, 1, &input(Uuid::new_v4(), "Second", "z", None));
        [a.join().unwrap(), b]
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for error in results.into_iter().filter_map(Result::err) {
        scope_error(error, CanvasError::StorageFull);
    }
    let counts: (i64, i64) = contender.conn.query_row(
        "SELECT (SELECT COUNT(*) FROM canvas_items WHERE deleted_at IS NULL), active_bytes FROM canvas_usage",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (512, 512));
}

#[test]
fn keyed_canvas_delete_replays_and_isolates_projects_across_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("canvas-delete.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let first = store
        .publish_canvas(session.id, 1, &input(Uuid::new_v4(), "First", "one", None))
        .unwrap()
        .0;
    let second = store
        .publish_canvas(session.id, 2, &input(Uuid::new_v4(), "Second", "two", None))
        .unwrap()
        .0;
    let request = CanvasDeleteRequestV1 {
        project_id,
        item_id: first.item_id,
    };
    let key = Uuid::new_v4();
    let receipt = store.delete_canvas_with_key(&request, key).unwrap();
    assert!(!receipt.deduplicated);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.delete_canvas_with_key(&request, key).unwrap(),
        receipt
    );
    let other = CanvasDeleteRequestV1 {
        project_id,
        item_id: second.item_id,
    };
    scope_error(
        store.delete_canvas_with_key(&other, key).unwrap_err(),
        CanvasError::IdempotencyConflict,
    );
    let (other_caller, other_project) = seed_issue_v97_authority_topology(&store);
    let other_item = store
        .publish_canvas(
            other_caller,
            1,
            &input(Uuid::new_v4(), "Other project", "three", None),
        )
        .unwrap()
        .0;
    let isolated = CanvasDeleteRequestV1 {
        project_id: other_project.id,
        item_id: other_item.item_id,
    };
    let isolated_receipt = store.delete_canvas_with_key(&isolated, key).unwrap();
    assert_eq!(isolated_receipt.item_id, other_item.item_id);
    assert_eq!(
        store.delete_canvas_with_key(&request, key).unwrap(),
        receipt
    );
    let foreign = CanvasDeleteRequestV1 {
        project_id: Uuid::new_v4(),
        item_id: second.item_id,
    };
    scope_error(
        store.delete_canvas_with_key(&foreign, key).unwrap_err(),
        CanvasError::NotFound,
    );
    let missing = CanvasDeleteRequestV1 {
        project_id,
        item_id: Uuid::new_v4(),
    };
    let unused = Uuid::new_v4();
    scope_error(
        store.delete_canvas_with_key(&missing, unused).unwrap_err(),
        CanvasError::NotFound,
    );
    let local = store.delete_canvas(&other).unwrap();
    assert!(!local.deduplicated);
    let historical = store.delete_canvas_with_key(&other, unused).unwrap();
    assert!(historical.deduplicated);
    assert_eq!(historical.deleted_at, local.deleted_at);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.delete_canvas_with_key(&other, unused).unwrap(),
        historical
    );
    scope_error(
        store
            .delete_canvas_with_key(&request, Uuid::nil())
            .unwrap_err(),
        CanvasError::InvalidContent,
    );
}

#[test]
fn keyed_canvas_delete_rolls_back_and_serializes_concurrent_retries() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("canvas-delete-race.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let session = caller(&store);
    let item = store
        .publish_canvas(session.id, 1, &input(Uuid::new_v4(), "Race", "data", None))
        .unwrap()
        .0;
    let request = CanvasDeleteRequestV1 {
        project_id: session.project_id.unwrap(),
        item_id: item.item_id,
    };
    let key = Uuid::new_v4();
    store.conn.execute_batch("CREATE TEMP TRIGGER reject_delete_receipt BEFORE INSERT ON canvas_delete_receipts BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    scope_error(
        store.delete_canvas_with_key(&request, key).unwrap_err(),
        CanvasError::StorageFailure,
    );
    let state: (Option<String>, i64) = store.conn.query_row("SELECT deleted_at, (SELECT active_bytes FROM canvas_usage) FROM canvas_items WHERE id = ?1", [item.item_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(state, (None, 4));
    store
        .conn
        .execute_batch("DROP TRIGGER reject_delete_receipt;")
        .unwrap();
    let contender = Store::open(&path).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let receipts = std::thread::scope(|scope| {
        let request = &request;
        let barrier = &barrier;
        let a = scope.spawn(move || {
            barrier.wait();
            store.delete_canvas_with_key(request, key).unwrap()
        });
        barrier.wait();
        let b = contender.delete_canvas_with_key(request, key).unwrap();
        [a.join().unwrap(), b]
    });
    assert_eq!(receipts[0], receipts[1]);
    assert!(!receipts[0].deduplicated);
}

fn project_map(project_id: Uuid, label: &str) -> ValidatedCanvas {
    ValidatedCanvas::from_value(&json!({
        "idempotency_key": rsi_common::canvas::project_map_key(project_id),
        "title": "Project map: Canvas fixture",
        "kind": "graph3d",
        "content": {"version": 1, "nodes": [{"id": "root", "label": label, "position": [0, 0, 0]}], "edges": []}
    }))
    .unwrap()
}

fn active_canvas_bytes(store: &Store) -> i64 {
    store
        .conn
        .query_row(
            "SELECT active_bytes FROM canvas_usage WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn project_map_refresh_replaces_one_item_in_place_8589() {
    use super::ProjectMapWrite;
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();

    let first = project_map(project_id, "first");
    let created = store
        .replace_project_map_canvas(project_id, &first)
        .unwrap();
    let ProjectMapWrite::Created(item_id) = created else {
        panic!("first map write creates the item: {created:?}");
    };
    assert_eq!(
        store
            .replace_project_map_canvas(project_id, &first)
            .unwrap(),
        ProjectMapWrite::Unchanged(item_id)
    );
    let (agent_item, event) = store
        .publish_canvas(
            session.id,
            3,
            &input(Uuid::new_v4(), "Agent", "<p>a</p>", None),
        )
        .unwrap();
    assert!(event.is_some());

    let second = project_map(project_id, "second");
    assert_eq!(
        store
            .replace_project_map_canvas(project_id, &second)
            .unwrap(),
        ProjectMapWrite::Replaced(item_id)
    );
    let mut page = store
        .canvas_history(&CanvasHistoryRequestV1 {
            project_id,
            before_sequence: None,
            limit: Some(50),
        })
        .unwrap();
    page.items.sort_by_key(|item| item.title.clone());
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].id, agent_item.item_id);
    let map = &page.items[1];
    assert_eq!(map.id, item_id);
    assert_eq!(map.sha256, second.sha256());
    assert_eq!(
        map.source_session_id,
        rsi_common::canvas::PROJECT_MAP_AUTHOR_ID
    );
    let payload: Vec<u8> = store
        .conn
        .query_row(
            "SELECT payload FROM canvas_items WHERE id = ?1",
            [item_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payload, second.payload());
    assert_eq!(
        active_canvas_bytes(&store),
        (second.payload().len() + "<p>a</p>".len()) as i64
    );
}

#[test]
fn deleted_project_map_returns_only_when_the_code_moves_8589() {
    use super::ProjectMapWrite;
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let first = project_map(project_id, "first");
    let item_id = store
        .replace_project_map_canvas(project_id, &first)
        .unwrap()
        .item_id();
    store
        .delete_canvas(&CanvasDeleteRequestV1 {
            project_id,
            item_id,
        })
        .unwrap();
    assert_eq!(active_canvas_bytes(&store), 0);
    assert_eq!(
        store
            .replace_project_map_canvas(project_id, &first)
            .unwrap(),
        ProjectMapWrite::KeptDeleted(item_id)
    );
    let moved = project_map(project_id, "moved");
    assert_eq!(
        store
            .replace_project_map_canvas(project_id, &moved)
            .unwrap(),
        ProjectMapWrite::Replaced(item_id)
    );
    let page = store.canvas_history(&history(project_id, None)).unwrap();
    assert_eq!(page.items[0].id, item_id);
    assert_eq!(page.items[0].sha256, moved.sha256());
    assert_eq!(active_canvas_bytes(&store), moved.payload().len() as i64);
}

#[test]
fn project_map_write_needs_the_project_key_and_a_known_project_8589() {
    let store = Store::open_in_memory().unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let other = Uuid::new_v4();
    scope_error(
        store
            .replace_project_map_canvas(project_id, &project_map(other, "wrong key"))
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
    scope_error(
        store
            .replace_project_map_canvas(other, &project_map(other, "no project"))
            .unwrap_err(),
        CanvasError::OutOfScope,
    );
}

#[test]
fn project_map_leaves_every_agent_publish_slot_free_8589() {
    use super::ProjectMapWrite;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_test_fixture(&directory.path().join("canvas-map-quota.db")).unwrap();
    let session = caller(&store);
    let project_id = session.project_id.unwrap();
    let first = project_map(project_id, "first");
    let ProjectMapWrite::Created(map_id) = store
        .replace_project_map_canvas(project_id, &first)
        .unwrap()
    else {
        panic!("the first map write creates the item");
    };
    for sequence in 1..=512 {
        store
            .publish_canvas(
                session.id,
                sequence,
                &input(Uuid::new_v4(), "Quota fixture", "x", None),
            )
            .unwrap();
    }
    scope_error(
        store
            .publish_canvas(session.id, 513, &input(Uuid::new_v4(), "Over", "x", None))
            .unwrap_err(),
        CanvasError::StorageFull,
    );
    let second = project_map(project_id, "second");
    assert_eq!(
        store
            .replace_project_map_canvas(project_id, &second)
            .unwrap(),
        ProjectMapWrite::Replaced(map_id)
    );
    assert_eq!(
        active_canvas_bytes(&store),
        512 + second.payload().len() as i64
    );
}
