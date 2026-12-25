use super::Store;
use rusqlite::params;
use uuid::Uuid;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn remote_answer_migration_inventory_and_replay_preserve_existing_rows() {
    let store = Store::open_in_memory().unwrap();
    for (kind, name) in [
        ("table", "remote_answer_deliveries"),
        ("index", "remote_answer_deliveries_pending"),
        ("trigger", "remote_answer_deliveries_immutable"),
        ("trigger", "remote_answer_deliveries_forward"),
    ] {
        let present: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2)",
                params![kind, name],
                |r| r.get(0),
            )
            .unwrap();
        assert!(present, "journal catalog object installed: {name}");
    }
    let session = crate::test_support::test_session(
        Uuid::new_v4(),
        std::path::PathBuf::from("/var/tmp/remote-migration"),
    );
    store.insert_session(&session).unwrap();
    let head = crate::store::LATEST_SCHEMA_VERSION;
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, head - 1);
    store.init_schema().unwrap();
    assert_eq!(
        store.get_session(session.id).unwrap().unwrap().id,
        session.id
    );
    let count: i64 = store
        .conn
        .query_row("SELECT count(*) FROM remote_answer_deliveries", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}
