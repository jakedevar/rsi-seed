#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::store::Store;
    use rusqlite::params;
    use uuid::Uuid;

    fn condition_bytes(store: &Store, id: Uuid) -> Option<String> {
        store
            .conn
            .query_row(
                "SELECT issue_condition_json FROM standing_directives WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn condition_migration_replays_legacy_rows_and_audit_without_catalog_drift() {
        let store = Store::open_in_memory().unwrap();
        let (project, portfolio) = (Uuid::new_v4(), Uuid::new_v4());
        let previous = crate::store::tests::DIRECTIVE_CONDITION_SCHEMA_VERSION - 1;
        crate::store::tests::rewind_store_to_schema_version(&store.conn, previous);
        let old_catalog = crate::store::catalog_sql_by_name(&store.conn);
        let active_id = Uuid::new_v4();
        let cleared_id = Uuid::new_v4();
        for (id, author, provenance, cleared_at, cleared_by) in [
            (active_id, "operator".to_string(), None, None, None),
            (
                cleared_id,
                format!("session:{portfolio}"),
                Some("original relay"),
                Some("2026-10-15T07:35:00.000000000Z"),
                Some("operator"),
            ),
        ] {
            store.conn.execute(
                "INSERT INTO standing_directives
                    (id,scope,body,author,provenance,idempotency_key,request_digest,created_at,expires_at,cleared_at,cleared_by)
                 VALUES (?1,?2,'Original bytes',?3,?4,?1,'original-digest','2026-10-15T07:35:00.000000000Z',
                    '2026-10-15T08:35:00.000000000Z',?5,?6)",
                params![id.to_string(), format!("project:{project}"), author, provenance, cleared_at, cleared_by],
            ).unwrap();
        }
        let snapshot = || -> Vec<String> {
            store.conn.prepare(
                "SELECT json_array(id,scope,body,author,provenance,idempotency_key,request_digest,
                    created_at,expires_at,cleared_at,cleared_by) FROM standing_directives ORDER BY id"
            ).unwrap().query_map([], |row| row.get(0)).unwrap()
                .collect::<rusqlite::Result<_>>().unwrap()
        };
        let before = snapshot();
        store.init_schema().unwrap();
        crate::store::assert_catalog_preserved_across_replay(&old_catalog, &store.conn, previous);
        crate::store::tests::assert_post_v77_chain_replayed(&store.conn);
        assert_eq!(snapshot(), before);
        for id in [active_id, cleared_id] {
            assert_eq!(condition_bytes(&store, id), None);
        }
        let metadata = r#"{"labels_any":["safety"]}"#;
        assert_eq!(
            store
                .conn
                .execute(
                    "UPDATE standing_directives SET issue_condition_json=?2 WHERE id=?1",
                    params![active_id.to_string(), metadata],
                )
                .unwrap(),
            1
        );
        store.init_schema().unwrap();
        assert_eq!(snapshot(), before);
        assert_eq!(
            condition_bytes(&store, active_id).as_deref(),
            Some(metadata)
        );
    }
}
