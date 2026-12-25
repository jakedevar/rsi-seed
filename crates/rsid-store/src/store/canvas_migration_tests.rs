use super::Store;
use crate::test_support::make_test_session;
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::canvas::{
    CanvasDeleteReceiptV1, CanvasDeleteRequestV1, CanvasPublishReceiptV1, ValidatedCanvas,
};
use rsi_common::types::{ConversationEvent, EventType, Session};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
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

// #9161: the canvas methods moved to rsid-store-dag, so these helpers issue the SQL they issue.
fn fixed_instant() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

fn publish_canvas_sql(
    store: &Store,
    caller: &Session,
    sequence: i32,
    input: &ValidatedCanvas,
) -> CanvasPublishReceiptV1 {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    let caller_id = caller.id.to_string();
    let project_id = caller.project_id.unwrap().to_string();
    let key = input.idempotency_key().to_string();
    let prior = tx
        .query_row(
            "SELECT id, created_at, sha256
             FROM canvas_items WHERE source_session_id = ?1 AND idempotency_key = ?2",
            params![caller_id, key],
            |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap();
    if let Some((item_id, created_at, sha256)) = prior {
        return CanvasPublishReceiptV1 {
            item_id: Uuid::parse_str(&item_id).unwrap(),
            created_at,
            sha256,
            deduplicated: true,
        };
    }
    let byte_length = input.payload().len() as i64;
    let reserved = tx
        .execute(
            "UPDATE canvas_usage SET active_bytes = active_bytes + ?1
             WHERE singleton = 1 AND active_bytes + ?1 <= ?2",
            params![byte_length, 1024_i64 * 1024 * 1024],
        )
        .unwrap();
    assert_eq!(reserved, 1);
    let item_id = Uuid::new_v4();
    let mut event = ConversationEvent {
        id: 0,
        session_id: caller.id,
        sequence,
        event_type: EventType::CanvasPublished,
        role: None,
        created_at: fixed_instant(),
        content: item_id.to_string(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    };
    event.id = Store::insert_event_in_transaction(&tx, &event, None).unwrap();
    let created_at = event.created_at.to_rfc3339_opts(SecondsFormat::Nanos, true);
    tx.execute(
        "INSERT INTO canvas_items
         (id, project_id, source_session_id, issue_id, idempotency_key, conversation_event_id,
          kind, version, title, title_sha256, byte_length, sha256, payload, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,1,?8,?9,?10,?11,?12,?13)",
        params![
            item_id.to_string(),
            project_id,
            caller_id,
            input.issue_id().map(|id| id.to_string()),
            key,
            event.id,
            input.kind().as_str(),
            input.title(),
            input.title_sha256(),
            byte_length,
            input.sha256(),
            input.payload(),
            created_at,
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    CanvasPublishReceiptV1 {
        item_id,
        created_at,
        sha256: input.sha256().into(),
        deduplicated: false,
    }
}

fn delete_canvas_sql(
    store: &Store,
    request: &CanvasDeleteRequestV1,
    key: Option<Uuid>,
) -> CanvasDeleteReceiptV1 {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    let id = request.item_id.to_string();
    let project = request.project_id.to_string();
    if let Some(key) = key {
        let replay: Option<(String, String, bool)> = tx
            .query_row(
                "SELECT item_id, deleted_at, deduplicated FROM canvas_delete_receipts
                 WHERE project_id = ?1 AND idempotency_key = ?2",
                params![project, key.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .unwrap();
        if let Some((item_id, deleted_at, deduplicated)) = replay {
            assert_eq!(item_id, id);
            return CanvasDeleteReceiptV1 {
                item_id: request.item_id,
                deleted_at,
                deduplicated,
            };
        }
    }
    let (prior, bytes): (Option<String>, i64) = tx
        .query_row(
            "SELECT deleted_at, byte_length FROM canvas_items WHERE id = ?1 AND project_id = ?2",
            params![id, project],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let (deleted_at, deduplicated) = if let Some(prior) = prior {
        (prior, true)
    } else {
        let timestamp = fixed_instant().to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "UPDATE canvas_items SET deleted_at = ?3, title = NULL, payload = NULL
             WHERE id = ?1 AND project_id = ?2 AND deleted_at IS NULL",
            params![id, project, timestamp],
        )
        .unwrap();
        tx.execute(
            "UPDATE canvas_usage SET active_bytes = active_bytes - ?1 WHERE singleton = 1",
            [bytes],
        )
        .unwrap();
        (timestamp, false)
    };
    if let Some(key) = key {
        tx.execute(
            "INSERT INTO canvas_delete_receipts
             (project_id, idempotency_key, item_id, deleted_at, deduplicated)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![project, key.to_string(), id, deleted_at, deduplicated],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    CanvasDeleteReceiptV1 {
        item_id: request.item_id,
        deleted_at,
        deduplicated,
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn canvas_migration_preserves_predecessor_rows_and_replays_with_existing_items() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("canvas-migration.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let session = caller(&store);
    let version = crate::store::tests::CANVAS_MIGRATION_VERSION;
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
    let prior_catalog = crate::store::catalog_sql_by_name(&store.conn);
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.get_session(session.id).unwrap().unwrap().id,
        session.id
    );
    crate::store::assert_catalog_preserved_across_replay(&prior_catalog, &store.conn, version - 1);
    let data = input(Uuid::new_v4(), "Replay", "data", None);
    let first = publish_canvas_sql(&store, &session, 1, &data);
    let catalog = crate::store::catalog_sql_by_name(&store.conn);
    store
        .conn
        .pragma_update(None, "user_version", version - 1)
        .unwrap();
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(crate::store::catalog_sql_by_name(&store.conn), catalog);
    assert_eq!(
        publish_canvas_sql(&store, &session, 2, &data).item_id,
        first.item_id
    );
    assert_eq!(store.load_events(session.id).unwrap().len(), 1);
    let usage: i64 = store
        .conn
        .query_row("SELECT active_bytes FROM canvas_usage", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(usage, 4);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn keyed_canvas_delete_migration_preserves_historical_tombstone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("canvas-delete-migration.db");
    let store = Store::open_test_fixture(&path).unwrap();
    let session = caller(&store);
    let item = publish_canvas_sql(
        &store,
        &session,
        1,
        &input(Uuid::new_v4(), "Old", "data", None),
    );
    let request = CanvasDeleteRequestV1 {
        project_id: session.project_id.unwrap(),
        item_id: item.item_id,
    };
    let deleted = delete_canvas_sql(&store, &request, None);
    let version = crate::store::tests::CANVAS_DELETE_MIGRATION_VERSION;
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
    let catalog = crate::store::catalog_sql_by_name(&store.conn);
    drop(store);
    let store = Store::open(&path).unwrap();
    crate::store::assert_catalog_preserved_across_replay(&catalog, &store.conn, version - 1);
    let key = Uuid::new_v4();
    let receipt = delete_canvas_sql(&store, &request, Some(key));
    assert_eq!(receipt.deleted_at, deleted.deleted_at);
    assert!(receipt.deduplicated);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(delete_canvas_sql(&store, &request, Some(key)), receipt);
}
