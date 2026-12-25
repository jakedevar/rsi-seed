#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::store::Store;
    use chrono::Utc;
    use rsi_common::types::{NewIssue, Project};
    use uuid::Uuid;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn issue_board_migration_adds_positions_and_gives_existing_issues_no_rows() {
        let version = crate::store::tests::ISSUE_BOARD_SCHEMA_VERSION;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("issue-board-upgrade.sqlite");
        let store = Store::open_test_fixture(&path).unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: format!("board {project}"),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        for priority in [4, 1] {
            store
                .create_issue(&NewIssue {
                    project_id: project,
                    title: format!("priority {priority}"),
                    body: String::new(),
                    priority: Some(priority),
                    labels: vec!["kanban".into()],
                    created_by_session_id: None,
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                })
                .unwrap();
        }
        crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
        let present: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='issue_board_positions')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!present, "the rewind removed the V{version} table");
        let catalog = crate::store::catalog_sql_by_name(&store.conn);
        drop(store);

        let store = Store::open(&path).unwrap();
        crate::store::assert_catalog_preserved_across_replay(&catalog, &store.conn, version - 1);
        let counts: (i64, i64) = store
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM issues), (SELECT COUNT(*) FROM issue_board_positions)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (2, 0), "no backfill rows are needed");
    }
}
