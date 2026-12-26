//! #9532: socket integration tests for the operator's Issues workspace
//! (outcomes 1 & 2) and operator to-dos backed by Issues (outcome 3).
//!
//! Every request goes over the built `seedd` binary's socket and every reply
//! is decoded into the exact `rsi_common` wire types the terminal's client
//! decodes (`crates/rsi-tui-base/src/client.rs`).

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, GetIssueBoardRequestV1,
    GetIssueInProjectRequestV1, IssueBoardColumnV1, IssueBoardMoveRefusalV1,
    IssueBoardMoveTargetV1, IssueBoardV1, IssueContentPatchV2, IssueDependencyDirectionV1,
    IssueDependencyMutationRequestV1, IssueDependencyMutationResultV1, IssueDependencyPageV1,
    IssueWorkspaceCursorV1, IssueWorkspaceErrorCodeV1, IssueWorkspaceErrorV1, IssueWorkspacePageV1,
    IssueWorkspaceReadinessFilterV1, IssueWorkspaceReadinessV1, IssueWorkspaceRowV1,
    IssueWorkspaceSortV1, ListIssueDependenciesRequestV1, ListIssueEventsV2RequestV1,
    ListIssueEventsV2ResultV1, ListIssueHandoffsRequestV1, ListIssueHandoffsResultV1,
    ListIssuesPageRequestV1, MoveIssueRequestV1, MoveIssueResultV1, NullablePatchV1,
    OperatorIssueMutationResultV1, PageDirectionV1, RestoreIssueRequestV1, UpdateIssueRequestV1,
    UpdateIssueStatusV2RequestV1,
};
use rsi_common::operator_todos::{
    OPERATOR_TODO_CLOSED, OPERATOR_TODO_NOT_CLOSED, OPERATOR_TODO_NOT_FOUND,
    OPERATOR_TODO_OPERATOR, OperatorTodoCloseRequestV1, OperatorTodoCloseResultV1,
    OperatorTodoListRequestV1, OperatorTodoListResultV1, OperatorTodoNoteRequestV1,
    OperatorTodoNoteResultV1, OperatorTodoReopenRequestV1, OperatorTodoReopenResultV1,
    OperatorTodoStatusV1,
};
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, RpcError, RpcRequest};
use rsi_common::types::{IssueArchiveFilterV1, IssueEventOperationV1, IssueStatus};
use rsid_store::store::Store;
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};
use support::{Client, Instance, scratch};
use uuid::Uuid;

fn db_path(instance: &Instance) -> std::path::PathBuf {
    instance.home.join("seed.db")
}

fn ts_nanos(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn seed_project(db: &Path, name: &str) -> Uuid {
    let store = Store::open(db).expect("open seed.db");
    let id = Uuid::new_v4();
    let now = ts_nanos(Utc::now());
    store
        .conn
        .execute(
            "INSERT INTO projects (id, name, path, description, color, context_files, created_at, updated_at) \
             VALUES (?1, ?2, NULL, NULL, '#89b4fa', '[]', ?3, ?3)",
            params![id.to_string(), name, now],
        )
        .expect("insert project");
    id
}

fn to_params<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serialize params")
}

fn decode_workspace_error(error: &RpcError) -> IssueWorkspaceErrorV1 {
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("expected typed workspace error data, got: {error:?}"));
    serde_json::from_value(data.clone())
        .unwrap_or_else(|e| panic!("failed to decode IssueWorkspaceErrorV1: {e}\n{data}"))
}

fn create_issue(
    client: &mut Client,
    project_id: Uuid,
    title: &str,
    body: &str,
    priority: Option<u8>,
    labels: &[&str],
    assignee: Option<&str>,
    key: &str,
) -> OperatorIssueMutationResultV1 {
    client.read(
        "CreateIssueV2",
        to_params(&CreateIssueV2RequestV1 {
            project_id,
            title: title.to_string(),
            body: body.to_string(),
            priority,
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            assignee: assignee.map(str::to_string),
            idempotency_key: key.to_string(),
        }),
    )
}

fn list_page_request(project_id: Uuid) -> ListIssuesPageRequestV1 {
    ListIssuesPageRequestV1 {
        project_id,
        statuses: Vec::new(),
        priorities: Vec::new(),
        readiness: IssueWorkspaceReadinessFilterV1::Any,
        assignee: None,
        unassigned: false,
        labels_all: Vec::new(),
        labels_any: Vec::new(),
        provenance: Vec::new(),
        query: None,
        archive: IssueArchiveFilterV1::Active,
        sort: IssueWorkspaceSortV1::DisplayNumberAsc,
        direction: PageDirectionV1::Forward,
        cursor: None,
        limit: 64,
        initiative_id: None,
    }
}

#[test]
fn issue_workspace_reads_writes_pagination_cas_and_dependencies_round_trip_over_socket() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-ws");
    let proj_a = seed_project(&db_path(&daemon), "alpha");
    let proj_b = seed_project(&db_path(&daemon), "beta");
    let mut client = daemon.client();

    // --- CreateIssueV2 + idempotency replay + conflict + unknown project ---
    let i1 = create_issue(
        &mut client,
        proj_a,
        "First issue",
        "Body one",
        Some(2),
        &["feature", "operator-request"],
        Some("operator"),
        "create-1",
    );
    assert!(!i1.deduplicated);
    assert_eq!(i1.issue.row_version, 1);
    assert_eq!(i1.event.operation, IssueEventOperationV1::Created);

    let i1_replay = create_issue(
        &mut client,
        proj_a,
        "First issue",
        "Body one",
        Some(2),
        &["feature", "operator-request"],
        Some("operator"),
        "create-1",
    );
    assert!(i1_replay.deduplicated);
    assert_eq!(i1_replay.issue.id, i1.issue.id);

    let conflict = client
        .call(
            "CreateIssueV2",
            to_params(&CreateIssueV2RequestV1 {
                project_id: proj_a,
                title: "Different title under same key".into(),
                body: "Body one".into(),
                priority: Some(2),
                labels: vec![],
                assignee: None,
                idempotency_key: "create-1".into(),
            }),
        )
        .expect_err("idempotency conflict");
    assert_eq!(
        decode_workspace_error(&conflict).code,
        IssueWorkspaceErrorCodeV1::IdempotencyConflict
    );

    let unknown_proj = client
        .call(
            "CreateIssueV2",
            to_params(&CreateIssueV2RequestV1 {
                project_id: Uuid::new_v4(),
                title: "No project".into(),
                body: String::new(),
                priority: None,
                labels: vec![],
                assignee: None,
                idempotency_key: "create-missing-proj".into(),
            }),
        )
        .expect_err("unknown project");
    assert_eq!(
        decode_workspace_error(&unknown_proj).code,
        IssueWorkspaceErrorCodeV1::NotFoundInProject
    );

    let i2 = create_issue(
        &mut client,
        proj_a,
        "Second issue",
        "Body two",
        Some(1),
        &["bug"],
        None,
        "create-2",
    );
    let i3 = create_issue(
        &mut client,
        proj_a,
        "Third issue",
        "Body three",
        Some(3),
        &["feature"],
        Some("alice"),
        "create-3",
    );
    let i4 = create_issue(
        &mut client,
        proj_a,
        "Fourth issue",
        "Body four",
        None,
        &[],
        None,
        "create-4",
    );
    let i5 = create_issue(
        &mut client,
        proj_a,
        "Fifth issue",
        "Body five",
        Some(2),
        &["operator-request"],
        None,
        "create-5",
    );
    let foreign = create_issue(
        &mut client,
        proj_b,
        "Beta issue",
        "Other project",
        Some(2),
        &[],
        None,
        "create-beta",
    );

    // --- GetIssueInProject: found, missing, foreign ---
    let got: Option<IssueWorkspaceRowV1> = client.read(
        "GetIssueInProject",
        to_params(&GetIssueInProjectRequestV1 {
            project_id: proj_a,
            issue_id: i1.issue.id,
        }),
    );
    let got = got.expect("issue exists in proj_a");
    assert_eq!(got.issue.id, i1.issue.id);
    assert_eq!(got.readiness, IssueWorkspaceReadinessV1::Ready);
    assert_eq!(got.open_blocker_count, 0);
    assert_eq!(got.dependent_count, 0);

    let missing: Option<IssueWorkspaceRowV1> = client.read(
        "GetIssueInProject",
        to_params(&GetIssueInProjectRequestV1 {
            project_id: proj_a,
            issue_id: Uuid::new_v4(),
        }),
    );
    assert!(missing.is_none());

    let foreign_err = client
        .call(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_a,
                issue_id: foreign.issue.id,
            }),
        )
        .expect_err("foreign project issue must fail");
    let foreign_env = decode_workspace_error(&foreign_err);
    assert_eq!(
        foreign_env.code,
        IssueWorkspaceErrorCodeV1::NotFoundInProject
    );
    assert_eq!(foreign_env.issue_id, Some(foreign.issue.id));

    // --- ListIssuesPage: forward and backward pagination across all 3 sorts without skip or repeat ---
    let expected_ids: std::collections::BTreeSet<Uuid> = [
        i1.issue.id,
        i2.issue.id,
        i3.issue.id,
        i4.issue.id,
        i5.issue.id,
    ]
    .into_iter()
    .collect();
    for sort in [
        IssueWorkspaceSortV1::DisplayNumberAsc,
        IssueWorkspaceSortV1::PriorityAsc,
        IssueWorkspaceSortV1::UpdatedDesc,
    ] {
        let mut forward_ids = Vec::new();
        let mut cursor = None;
        let last_cursor = loop {
            let mut req = list_page_request(proj_a);
            req.sort = sort;
            req.limit = 2;
            req.cursor = cursor.clone();
            let page: IssueWorkspacePageV1 = client.read("ListIssuesPage", to_params(&req));
            assert!(page.rows.len() <= 2);
            for row in &page.rows {
                forward_ids.push(row.issue.id);
            }
            if page.next_cursor.is_none() {
                break page.previous_cursor.clone();
            }
            cursor = page.next_cursor;
        };
        assert_eq!(forward_ids.len(), 5, "{sort:?}: expected 5 unique issues");
        let unique: std::collections::BTreeSet<Uuid> = forward_ids.iter().copied().collect();
        assert_eq!(unique, expected_ids, "{sort:?}: skip or duplicate");

        // Walk backward from the last page's first item cursor and verify exact order.
        let mut backward_prefix = Vec::new();
        let mut back_cursor = last_cursor;
        while let Some(c) = back_cursor {
            let mut req = list_page_request(proj_a);
            req.sort = sort;
            req.direction = PageDirectionV1::Backward;
            req.limit = 2;
            req.cursor = Some(c);
            let page: IssueWorkspacePageV1 = client.read("ListIssuesPage", to_params(&req));
            let mut ids: Vec<Uuid> = page.rows.iter().map(|r| r.issue.id).collect();
            ids.append(&mut backward_prefix);
            backward_prefix = ids;
            back_cursor = page.previous_cursor;
        }
        assert_eq!(
            backward_prefix,
            forward_ids[..4],
            "{sort:?}: backward walk disagreed with forward walk"
        );
    }

    // Tampered cursor is refused (never silently skips/repeats).
    let mut tampered = list_page_request(proj_a);
    tampered.cursor = Some(IssueWorkspaceCursorV1::DisplayNumberAsc {
        display_number: i1.issue.display_number + 999,
        issue_id: i1.issue.id,
    });
    let tampered_err = client
        .call("ListIssuesPage", to_params(&tampered))
        .expect_err("tampered cursor refused");
    assert_eq!(
        decode_workspace_error(&tampered_err).code,
        IssueWorkspaceErrorCodeV1::InvalidRequest
    );

    // Filter checks: labels_any (`operator-request`), assignee, unassigned, exact `#N` query.
    let mut op_req = list_page_request(proj_a);
    op_req.labels_any = vec!["operator-request".into()];
    let op_page: IssueWorkspacePageV1 = client.read("ListIssuesPage", to_params(&op_req));
    let op_ids: Vec<Uuid> = op_page.rows.iter().map(|r| r.issue.id).collect();
    assert_eq!(op_ids, vec![i1.issue.id, i5.issue.id]);

    let mut jump_req = list_page_request(proj_a);
    jump_req.query = Some(format!("#{}", i3.issue.display_number));
    let jump_page: IssueWorkspacePageV1 = client.read("ListIssuesPage", to_params(&jump_req));
    assert_eq!(jump_page.rows.len(), 1);
    assert_eq!(jump_page.rows[0].issue.id, i3.issue.id);

    // --- UpdateIssue + CAS stale version refusal + present-null refusal ---
    let updated: OperatorIssueMutationResultV1 = client.read(
        "UpdateIssue",
        to_params(&UpdateIssueRequestV1 {
            project_id: proj_a,
            issue_id: i2.issue.id,
            expected_row_version: i2.issue.row_version,
            idempotency_key: "upd-i2-v1".into(),
            patch: IssueContentPatchV2 {
                title: Some("Second issue (edited)".into()),
                body: Some("Updated body".into()),
                labels: Some(vec!["bug".into(), "urgent".into()]),
                priority: NullablePatchV1::Clear,
                assignee: NullablePatchV1::Set("bob".into()),
            },
        }),
    );
    assert_eq!(updated.issue.row_version, 2);
    assert_eq!(updated.issue.title, "Second issue (edited)");
    assert_eq!(updated.issue.priority, None);
    assert_eq!(updated.issue.assignee.as_deref(), Some("bob"));

    // Concurrent edit carrying stale row_version=1 MUST fail with StaleVersion (witnesses 1 vs 2).
    let stale_err = client
        .call(
            "UpdateIssue",
            to_params(&UpdateIssueRequestV1 {
                project_id: proj_a,
                issue_id: i2.issue.id,
                expected_row_version: 1,
                idempotency_key: "upd-i2-stale".into(),
                patch: IssueContentPatchV2 {
                    title: Some("Stale overwrite attempt".into()),
                    ..IssueContentPatchV2::default()
                },
            }),
        )
        .expect_err("stale concurrent update must fail");
    let stale_env = decode_workspace_error(&stale_err);
    assert_eq!(stale_env.code, IssueWorkspaceErrorCodeV1::StaleVersion);
    assert_eq!(stale_env.expected_row_version, Some(1));
    assert_eq!(stale_env.actual_row_version, Some(2));

    // Confirm the newer edit survived untouched.
    let reread: Option<IssueWorkspaceRowV1> = client.read(
        "GetIssueInProject",
        to_params(&GetIssueInProjectRequestV1 {
            project_id: proj_a,
            issue_id: i2.issue.id,
        }),
    );
    assert_eq!(reread.expect("i2").issue.title, "Second issue (edited)");

    // Present null on non-nullable `title` is refused as InvalidRequest.
    let null_err = client
        .call(
            "UpdateIssue",
            json!({
                "project_id": proj_a,
                "issue_id": i2.issue.id,
                "expected_row_version": 2,
                "idempotency_key": "upd-null-title",
                "patch": { "title": null }
            }),
        )
        .expect_err("present null title refused");
    assert_eq!(
        decode_workspace_error(&null_err).code,
        IssueWorkspaceErrorCodeV1::InvalidRequest
    );

    // --- UpdateIssueStatusV2 + CAS stale version refusal ---
    let started: OperatorIssueMutationResultV1 = client.read(
        "UpdateIssueStatusV2",
        to_params(&UpdateIssueStatusV2RequestV1 {
            project_id: proj_a,
            issue_id: i2.issue.id,
            expected_row_version: 2,
            idempotency_key: "status-i2-start".into(),
            status: IssueStatus::InProgress,
        }),
    );
    assert_eq!(started.issue.status, IssueStatus::InProgress);
    assert_eq!(started.issue.row_version, 3);

    let stale_status = client
        .call(
            "UpdateIssueStatusV2",
            to_params(&UpdateIssueStatusV2RequestV1 {
                project_id: proj_a,
                issue_id: i2.issue.id,
                expected_row_version: 2,
                idempotency_key: "status-i2-stale".into(),
                status: IssueStatus::Closed,
            }),
        )
        .expect_err("stale status update refused");
    let stale_status_env = decode_workspace_error(&stale_status);
    assert_eq!(
        stale_status_env.code,
        IssueWorkspaceErrorCodeV1::StaleVersion
    );
    assert_eq!(stale_status_env.actual_row_version, Some(3));

    // --- Dependencies: add, list (BlockedBy & Blocks, paginated), cycle, cross-project, remove ---
    let dep1: IssueDependencyMutationResultV1 = client.read(
        "AddIssueDependency",
        to_params(&IssueDependencyMutationRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            depends_on_id: i1.issue.id,
        }),
    );
    assert!(dep1.changed);
    let dep2: IssueDependencyMutationResultV1 = client.read(
        "AddIssueDependency",
        to_params(&IssueDependencyMutationRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            depends_on_id: i2.issue.id,
        }),
    );
    assert!(dep2.changed);
    // Duplicate add is idempotent (changed = false).
    let dep_dup: IssueDependencyMutationResultV1 = client.read(
        "AddIssueDependency",
        to_params(&IssueDependencyMutationRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            depends_on_id: i1.issue.id,
        }),
    );
    assert!(!dep_dup.changed);

    // Cycle refused.
    let cycle_err = client
        .call(
            "AddIssueDependency",
            to_params(&IssueDependencyMutationRequestV1 {
                project_id: proj_a,
                issue_id: i1.issue.id,
                depends_on_id: i3.issue.id,
            }),
        )
        .expect_err("cycle refused");
    assert_eq!(
        decode_workspace_error(&cycle_err).code,
        IssueWorkspaceErrorCodeV1::DependencyCycle
    );

    // Cross-project dependency refused.
    let cross_err = client
        .call(
            "AddIssueDependency",
            to_params(&IssueDependencyMutationRequestV1 {
                project_id: proj_a,
                issue_id: i3.issue.id,
                depends_on_id: foreign.issue.id,
            }),
        )
        .expect_err("cross-project dep refused");
    assert_eq!(
        decode_workspace_error(&cross_err).code,
        IssueWorkspaceErrorCodeV1::DependencyEndpoint
    );

    // Paginate BlockedBy on i3 (limit 1 -> 2 pages).
    let page1: IssueDependencyPageV1 = client.read(
        "ListIssueDependencies",
        to_params(&ListIssueDependenciesRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            direction: IssueDependencyDirectionV1::BlockedBy,
            page_direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 1,
        }),
    );
    assert_eq!(page1.items.len(), 1);
    assert_eq!(page1.items[0].related_issue.id, i1.issue.id);
    let page2: IssueDependencyPageV1 = client.read(
        "ListIssueDependencies",
        to_params(&ListIssueDependenciesRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            direction: IssueDependencyDirectionV1::BlockedBy,
            page_direction: PageDirectionV1::Forward,
            cursor: page1.next_cursor,
            limit: 1,
        }),
    );
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].related_issue.id, i2.issue.id);
    assert!(page2.next_cursor.is_none());

    // Blocks on i1 lists i3.
    let blocks: IssueDependencyPageV1 = client.read(
        "ListIssueDependencies",
        to_params(&ListIssueDependenciesRequestV1 {
            project_id: proj_a,
            issue_id: i1.issue.id,
            direction: IssueDependencyDirectionV1::Blocks,
            page_direction: PageDirectionV1::Forward,
            cursor: None,
            limit: 10,
        }),
    );
    assert_eq!(blocks.items.len(), 1);
    assert_eq!(blocks.items[0].related_issue.id, i3.issue.id);

    // Readiness reflects open blockers.
    let i3_row: IssueWorkspaceRowV1 = client
        .read::<Option<IssueWorkspaceRowV1>>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_a,
                issue_id: i3.issue.id,
            }),
        )
        .expect("i3");
    assert_eq!(i3_row.readiness, IssueWorkspaceReadinessV1::Blocked);
    assert_eq!(i3_row.open_blocker_count, 2);

    // Remove both blockers and confirm readiness returns to Ready.
    for blocker in [i1.issue.id, i2.issue.id] {
        let rm: IssueDependencyMutationResultV1 = client.read(
            "RemoveIssueDependency",
            to_params(&IssueDependencyMutationRequestV1 {
                project_id: proj_a,
                issue_id: i3.issue.id,
                depends_on_id: blocker,
            }),
        );
        assert!(rm.changed);
    }
    let rm_again: IssueDependencyMutationResultV1 = client.read(
        "RemoveIssueDependency",
        to_params(&IssueDependencyMutationRequestV1 {
            project_id: proj_a,
            issue_id: i3.issue.id,
            depends_on_id: i1.issue.id,
        }),
    );
    assert!(!rm_again.changed);
    let i3_ready: IssueWorkspaceRowV1 = client
        .read::<Option<IssueWorkspaceRowV1>>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_a,
                issue_id: i3.issue.id,
            }),
        )
        .expect("i3 ready");
    assert_eq!(i3_ready.readiness, IssueWorkspaceReadinessV1::Ready);
    assert_eq!(i3_ready.open_blocker_count, 0);

    // --- ListIssueEventsV2: paginated audit history of i2 (3 events) ---
    let ev1: ListIssueEventsV2ResultV1 = client.read(
        "ListIssueEventsV2",
        to_params(&ListIssueEventsV2RequestV1 {
            project_id: proj_a,
            issue_id: i2.issue.id,
            after_sequence: None,
            limit: 2,
        }),
    );
    assert_eq!(ev1.events.len(), 2);
    assert_eq!(ev1.events[0].operation, IssueEventOperationV1::Created);
    assert_eq!(
        ev1.events[1].operation,
        IssueEventOperationV1::ContentUpdated
    );
    assert_eq!(ev1.next_after_sequence, Some(2));
    let ev2: ListIssueEventsV2ResultV1 = client.read(
        "ListIssueEventsV2",
        to_params(&ListIssueEventsV2RequestV1 {
            project_id: proj_a,
            issue_id: i2.issue.id,
            after_sequence: ev1.next_after_sequence,
            limit: 2,
        }),
    );
    assert_eq!(ev2.events.len(), 1);
    assert_eq!(
        ev2.events[0].operation,
        IssueEventOperationV1::StatusUpdated
    );
    assert!(ev2.next_after_sequence.is_none());

    assert!(daemon.stop().success());
}

#[test]
fn issue_board_agrees_with_list_and_move_issue_enforces_cas_and_refusals() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-board");
    let project_id = seed_project(&db_path(&daemon), "board-proj");
    let mut client = daemon.client();

    let backlog_a = create_issue(
        &mut client,
        project_id,
        "Backlog A",
        "",
        Some(3),
        &[],
        None,
        "b-a",
    )
    .issue;
    let backlog_b = create_issue(
        &mut client,
        project_id,
        "Backlog B",
        "",
        Some(3),
        &[],
        None,
        "b-b",
    )
    .issue;
    let ready_card = create_issue(
        &mut client,
        project_id,
        "Ready card",
        "",
        Some(2),
        &[],
        None,
        "r-1",
    )
    .issue;
    let blocked_card = create_issue(
        &mut client,
        project_id,
        "Blocked card",
        "",
        Some(2),
        &[],
        None,
        "blk-1",
    )
    .issue;
    let _: IssueDependencyMutationResultV1 = client.read(
        "AddIssueDependency",
        to_params(&IssueDependencyMutationRequestV1 {
            project_id,
            issue_id: blocked_card.id,
            depends_on_id: ready_card.id,
        }),
    );

    let read_board = |client: &mut Client| -> IssueBoardV1 {
        client.read(
            "GetIssueBoard",
            to_params(&GetIssueBoardRequestV1 {
                project_id,
                column: None,
                after: None,
                limit: None,
                done_window_hours: None,
                initiative_id: None,
                filters: None,
            }),
        )
    };
    let column_ids = |board: &IssueBoardV1, col: IssueBoardColumnV1| -> Vec<Uuid> {
        board
            .columns
            .iter()
            .find(|c| c.column == col)
            .map(|c| c.cards.iter().map(|card| card.issue_id).collect())
            .unwrap_or_default()
    };

    let board = read_board(&mut client);
    assert_eq!(
        column_ids(&board, IssueBoardColumnV1::Backlog),
        vec![backlog_a.id, backlog_b.id]
    );
    assert_eq!(
        column_ids(&board, IssueBoardColumnV1::Ready),
        vec![ready_card.id]
    );
    assert_eq!(
        column_ids(&board, IssueBoardColumnV1::Blocked),
        vec![blocked_card.id]
    );

    // Cross-check every board card against ListIssuesPage.
    let list: IssueWorkspacePageV1 =
        client.read("ListIssuesPage", to_params(&list_page_request(project_id)));
    assert_eq!(list.rows.len(), 4);
    let board_total: usize = board.columns.iter().map(|c| c.cards.len()).sum();
    assert_eq!(board_total, list.rows.len());
    for row in &list.rows {
        let card = board
            .columns
            .iter()
            .flat_map(|c| &c.cards)
            .find(|c| c.issue_id == row.issue.id)
            .expect("every active list issue is on the board");
        assert_eq!(card.row_version, row.issue.row_version);
        assert_eq!(card.open_blockers, row.open_blocker_count);
        if row.readiness == IssueWorkspaceReadinessV1::Blocked {
            assert_eq!(card.column, IssueBoardColumnV1::Blocked);
        }
    }

    // Reorder Backlog: move backlog_a after backlog_b.
    let reordered: MoveIssueResultV1 = client.read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id,
            issue_id: backlog_a.id,
            expected_row_version: backlog_a.row_version,
            idempotency_key: "move-reorder-1".into(),
            to: IssueBoardMoveTargetV1::Backlog,
            after_issue_id: Some(backlog_b.id),
            before_issue_id: None,
        }),
    );
    assert!(!reordered.mutation.deduplicated);
    assert_eq!(reordered.mutation.issue.row_version, 2);
    let board = read_board(&mut client);
    assert_eq!(
        column_ids(&board, IssueBoardColumnV1::Backlog),
        vec![backlog_b.id, backlog_a.id]
    );

    // Replay same MoveIssue idempotency key -> deduplicated.
    let reordered_replay: MoveIssueResultV1 = client.read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id,
            issue_id: backlog_a.id,
            expected_row_version: 1,
            idempotency_key: "move-reorder-1".into(),
            to: IssueBoardMoveTargetV1::Backlog,
            after_issue_id: Some(backlog_b.id),
            before_issue_id: None,
        }),
    );
    assert!(reordered_replay.mutation.deduplicated);

    // Stale CAS on MoveIssue -> StaleVersion with witnesses.
    let stale_move = client
        .call(
            "MoveIssue",
            to_params(&MoveIssueRequestV1 {
                project_id,
                issue_id: backlog_a.id,
                expected_row_version: 1,
                idempotency_key: "move-stale-1".into(),
                to: IssueBoardMoveTargetV1::Ready,
                after_issue_id: None,
                before_issue_id: None,
            }),
        )
        .expect_err("stale move must fail");
    let stale_env = decode_workspace_error(&stale_move);
    assert_eq!(stale_env.code, IssueWorkspaceErrorCodeV1::StaleVersion);
    assert_eq!(stale_env.expected_row_version, Some(1));
    assert_eq!(stale_env.actual_row_version, Some(2));

    // Allowed stage move: Backlog -> Ready.
    let staged: MoveIssueResultV1 = client.read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id,
            issue_id: backlog_a.id,
            expected_row_version: 2,
            idempotency_key: "move-to-ready".into(),
            to: IssueBoardMoveTargetV1::Ready,
            after_issue_id: None,
            before_issue_id: None,
        }),
    );
    assert_eq!(staged.mutation.issue.row_version, 3);
    assert!(
        column_ids(&read_board(&mut client), IssueBoardColumnV1::Ready).contains(&backlog_a.id)
    );

    // Refused derived move: Ready -> Blocked carries typed `issue_board_move_refused`.
    let refused = client
        .call(
            "MoveIssue",
            to_params(&MoveIssueRequestV1 {
                project_id,
                issue_id: backlog_a.id,
                expected_row_version: 3,
                idempotency_key: "move-to-blocked".into(),
                to: IssueBoardMoveTargetV1::Blocked,
                after_issue_id: None,
                before_issue_id: None,
            }),
        )
        .expect_err("derived column move refused");
    assert_eq!(refused.message, "issue_board_move_refused");
    let refusal: IssueBoardMoveRefusalV1 =
        serde_json::from_value(refused.data.expect("refusal data")).expect("decode refusal");
    assert_eq!(refusal.issue_id, backlog_a.id);

    // Move to Done closes the Issue on both board and list.
    let done: MoveIssueResultV1 = client.read(
        "MoveIssue",
        to_params(&MoveIssueRequestV1 {
            project_id,
            issue_id: backlog_a.id,
            expected_row_version: 3,
            idempotency_key: "move-to-done".into(),
            to: IssueBoardMoveTargetV1::Done,
            after_issue_id: None,
            before_issue_id: None,
        }),
    );
    assert_eq!(done.mutation.issue.status, IssueStatus::Closed);
    assert!(column_ids(&read_board(&mut client), IssueBoardColumnV1::Done).contains(&backlog_a.id));
    let list_row: IssueWorkspaceRowV1 = client
        .read::<Option<IssueWorkspaceRowV1>>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id,
                issue_id: backlog_a.id,
            }),
        )
        .expect("backlog_a closed");
    assert_eq!(list_row.issue.status, IssueStatus::Closed);

    assert!(daemon.stop().success());
}

#[test]
fn archive_and_restore_preserve_issue_rows_handoffs_and_events() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-archive");
    let project_id = seed_project(&db_path(&daemon), "archive-proj");
    let mut client = daemon.client();

    let created = create_issue(
        &mut client,
        project_id,
        "Archive me",
        "Keep every handoff and event",
        Some(2),
        &[],
        Some(OPERATOR_TODO_OPERATOR),
        "arch-create",
    )
    .issue;

    // Attach two handoffs via OperatorTodoNote.
    let _: OperatorTodoNoteResultV1 = client.read(
        "OperatorTodoNote",
        to_params(&OperatorTodoNoteRequestV1 {
            todo_id: created.id,
            note: "first handoff note".into(),
        }),
    );
    let _: OperatorTodoNoteResultV1 = client.read(
        "OperatorTodoNote",
        to_params(&OperatorTodoNoteRequestV1 {
            todo_id: created.id,
            note: "second handoff note".into(),
        }),
    );

    // ListIssueHandoffs pagination (limit 1 -> 2 pages, total 2).
    let h1: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id,
            issue_id: created.id,
            after_sequence: None,
            limit: 1,
        }),
    );
    assert_eq!(h1.total, 2);
    assert_eq!(h1.handoffs.len(), 1);
    assert_eq!(h1.handoffs[0].body, "first handoff note");
    assert_eq!(h1.next_after_sequence, Some(1));
    let h2: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id,
            issue_id: created.id,
            after_sequence: h1.next_after_sequence,
            limit: 1,
        }),
    );
    assert_eq!(h2.total, 2);
    assert_eq!(h2.handoffs.len(), 1);
    assert_eq!(h2.handoffs[0].body, "second handoff note");
    assert!(h2.next_after_sequence.is_none());

    // Archive requires terminal status.
    let non_terminal = client
        .call(
            "ArchiveIssue",
            to_params(&ArchiveIssueRequestV1 {
                project_id,
                issue_id: created.id,
                expected_row_version: created.row_version,
                idempotency_key: "arch-open".into(),
            }),
        )
        .expect_err("cannot archive open issue");
    assert_eq!(
        decode_workspace_error(&non_terminal).code,
        IssueWorkspaceErrorCodeV1::NotTerminal
    );

    // Close then archive.
    let closed: OperatorIssueMutationResultV1 = client.read(
        "UpdateIssueStatusV2",
        to_params(&UpdateIssueStatusV2RequestV1 {
            project_id,
            issue_id: created.id,
            expected_row_version: created.row_version,
            idempotency_key: "arch-close".into(),
            status: IssueStatus::Closed,
        }),
    );
    let archived: OperatorIssueMutationResultV1 = client.read(
        "ArchiveIssue",
        to_params(&ArchiveIssueRequestV1 {
            project_id,
            issue_id: created.id,
            expected_row_version: closed.issue.row_version,
            idempotency_key: "arch-1".into(),
        }),
    );
    assert!(archived.issue.archived_at.is_some());
    assert_eq!(archived.issue.row_version, 3);

    // Hidden from default Active list and board, still present in Archived/All and GetIssueInProject.
    let active: IssueWorkspacePageV1 =
        client.read("ListIssuesPage", to_params(&list_page_request(project_id)));
    assert!(active.rows.is_empty());
    let board: IssueBoardV1 = client.read(
        "GetIssueBoard",
        to_params(&GetIssueBoardRequestV1 {
            project_id,
            column: None,
            after: None,
            limit: None,
            done_window_hours: None,
            initiative_id: None,
            filters: None,
        }),
    );
    assert!(board.columns.iter().all(|c| c.cards.is_empty()));

    let mut archived_req = list_page_request(project_id);
    archived_req.archive = IssueArchiveFilterV1::Archived;
    let archived_list: IssueWorkspacePageV1 =
        client.read("ListIssuesPage", to_params(&archived_req));
    assert_eq!(archived_list.rows.len(), 1);
    assert_eq!(archived_list.rows[0].issue.id, created.id);

    // Every handoff and event is still intact after archive!
    let handoffs_after: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id,
            issue_id: created.id,
            after_sequence: None,
            limit: 16,
        }),
    );
    assert_eq!(handoffs_after.total, 2);
    assert_eq!(handoffs_after.handoffs[0].body, "first handoff note");
    assert_eq!(handoffs_after.handoffs[1].body, "second handoff note");

    let events_after: ListIssueEventsV2ResultV1 = client.read(
        "ListIssueEventsV2",
        to_params(&ListIssueEventsV2RequestV1 {
            project_id,
            issue_id: created.id,
            after_sequence: None,
            limit: 16,
        }),
    );
    assert_eq!(events_after.events.len(), 3);
    assert_eq!(
        events_after.events[2].operation,
        IssueEventOperationV1::Archived
    );

    // Restore brings it back with handoffs intact; restoring again fails NotArchived.
    let restored: OperatorIssueMutationResultV1 = client.read(
        "RestoreIssue",
        to_params(&RestoreIssueRequestV1 {
            project_id,
            issue_id: created.id,
            expected_row_version: archived.issue.row_version,
            idempotency_key: "restore-1".into(),
        }),
    );
    assert!(restored.issue.archived_at.is_none());
    assert_eq!(restored.issue.row_version, 4);

    let not_archived = client
        .call(
            "RestoreIssue",
            to_params(&RestoreIssueRequestV1 {
                project_id,
                issue_id: created.id,
                expected_row_version: restored.issue.row_version,
                idempotency_key: "restore-again".into(),
            }),
        )
        .expect_err("unarchived restore refused");
    assert_eq!(
        decode_workspace_error(&not_archived).code,
        IssueWorkspaceErrorCodeV1::NotArchived
    );

    let handoffs_restored: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id,
            issue_id: created.id,
            after_sequence: None,
            limit: 16,
        }),
    );
    assert_eq!(handoffs_restored.total, 2);

    assert!(daemon.stop().success());
}

#[test]
fn operator_todos_are_served_from_issues_never_legacy_table() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-todos");
    let db = db_path(&daemon);
    let proj_a = seed_project(&db, "todo-proj-a");
    let proj_b = seed_project(&db, "todo-proj-b");

    // Seed a decoy row directly into the legacy `operator_todos` table to prove
    // it is neither read nor written by any to-do RPC.
    let decoy_id = Uuid::new_v4();
    {
        let store = Store::open(&db).expect("open seed.db");
        let now = ts_nanos(Utc::now());
        store
            .conn
            .execute(
                "INSERT INTO operator_todos \
                    (id, scope, project_id, todo_key, title, how, link, priority, added_by, status, created_at, updated_at) \
                 VALUES (?1, 'operator', NULL, 'legacy-decoy', 'Legacy decoy must never appear', 'do nothing', NULL, 1, 'operator', 'open', ?2, ?2)",
                params![decoy_id.to_string(), now],
            )
            .expect("insert legacy decoy");
    }

    let mut client = daemon.client();

    let t_low = create_issue(
        &mut client,
        proj_a,
        "Default priority task",
        "Check logs",
        None,
        &[],
        Some(OPERATOR_TODO_OPERATOR),
        "todo-low",
    )
    .issue;
    let t_urgent = create_issue(
        &mut client,
        proj_b,
        "Approve release",
        "Options:\n- A (pick): approve now\n- B: defer",
        Some(1),
        &["operator-decision"],
        Some(OPERATOR_TODO_OPERATOR),
        "todo-urgent",
    )
    .issue;
    let non_todo_none = create_issue(
        &mut client,
        proj_a,
        "Unassigned issue",
        "Not a todo",
        Some(1),
        &[],
        None,
        "non-todo-1",
    )
    .issue;
    let non_todo_other = create_issue(
        &mut client,
        proj_a,
        "Assigned elsewhere",
        "Not a todo",
        Some(1),
        &[],
        Some("agent-x"),
        "non-todo-2",
    )
    .issue;

    // --- OperatorTodoList: open items ordered by priority then newest, legacy table ignored ---
    let listed: OperatorTodoListResultV1 = client.read("OperatorTodoList", Value::Null);
    assert!(!listed.truncated);
    assert!(listed.recently_closed.is_empty());
    assert_eq!(listed.open.len(), 2);

    // First item is P1 `t_urgent`. Check EVERY field of the wire mapping.
    let first = &listed.open[0];
    assert_eq!(first.id, t_urgent.id);
    assert_eq!(first.scope, format!("project:{proj_b}"));
    assert_eq!(first.project_id, Some(proj_b));
    assert_eq!(first.todo_key, format!("issue-{}", t_urgent.display_number));
    assert_eq!(first.title, "Approve release");
    assert_eq!(first.how, "Options:\n- A (pick): approve now\n- B: defer");
    assert!(first.commands.is_empty());
    assert_eq!(
        first.link.as_deref(),
        Some(format!("issue:#{}", t_urgent.display_number).as_str())
    );
    assert_eq!(first.priority, 1);
    assert_eq!(first.added_by, OPERATOR_TODO_OPERATOR);
    assert_eq!(first.status, OperatorTodoStatusV1::Open);
    assert_eq!(first.evidence, None);
    assert!(!first.evidence_observed);
    assert_eq!(first.closed_by, None);
    assert_eq!(first.created_at, t_urgent.created_at);
    assert_eq!(first.updated_at, t_urgent.updated_at);
    assert_eq!(first.closed_at, None);

    // Second item has priority defaulted from None -> 3.
    let second = &listed.open[1];
    assert_eq!(second.id, t_low.id);
    assert_eq!(second.priority, 3);
    assert_eq!(second.scope, format!("project:{proj_a}"));

    // --- OperatorTodoNote appends handoff, leaves Issue open and row_version untouched ---
    let noted: OperatorTodoNoteResultV1 = client.read(
        "OperatorTodoNote",
        to_params(&OperatorTodoNoteRequestV1 {
            todo_id: t_urgent.id,
            note: "checked staging first".into(),
        }),
    );
    assert_eq!(noted.todo.id, t_urgent.id);
    assert_eq!(noted.todo.status, OperatorTodoStatusV1::Open);
    let handoffs: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id: proj_b,
            issue_id: t_urgent.id,
            after_sequence: None,
            limit: 16,
        }),
    );
    assert_eq!(handoffs.total, 1);
    assert_eq!(handoffs.handoffs[0].body, "checked staging first");
    assert_eq!(handoffs.handoffs[0].author_session_id, Uuid::nil());

    // --- OperatorTodoClose (Done with note) closes Issue, appends handoff, does NOT return on next poll ---
    let before_close = Utc::now() - chrono::Duration::seconds(1);
    let closed: OperatorTodoCloseResultV1 = client.read(
        "OperatorTodoClose",
        to_params(&OperatorTodoCloseRequestV1 {
            todo_id: t_urgent.id,
            status: OperatorTodoStatusV1::Done,
            note: Some("approved and shipped".into()),
            observed: true,
        }),
    );
    assert_eq!(closed.todo.status, OperatorTodoStatusV1::Done);
    assert_eq!(
        closed.todo.closed_by.as_deref(),
        Some(OPERATOR_TODO_OPERATOR)
    );
    assert!(closed.todo.closed_at.is_some());

    // Close note landed as handoff #2 and Issue status is Closed.
    let handoffs: ListIssueHandoffsResultV1 = client.read(
        "ListIssueHandoffs",
        to_params(&ListIssueHandoffsRequestV1 {
            project_id: proj_b,
            issue_id: t_urgent.id,
            after_sequence: None,
            limit: 16,
        }),
    );
    assert_eq!(handoffs.total, 2);
    assert_eq!(handoffs.handoffs[1].body, "approved and shipped");

    let row_after_close: IssueWorkspaceRowV1 = client
        .read::<Option<IssueWorkspaceRowV1>>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_b,
                issue_id: t_urgent.id,
            }),
        )
        .expect("t_urgent row");
    assert_eq!(row_after_close.issue.status, IssueStatus::Closed);

    // Next polls MUST NOT bring the closed to-do back in `open`.
    let poll_after: OperatorTodoListResultV1 = client.read(
        "OperatorTodoList",
        to_params(&OperatorTodoListRequestV1 {
            closed_since: Some(before_close),
        }),
    );
    assert_eq!(poll_after.open.len(), 1);
    assert_eq!(poll_after.open[0].id, t_low.id);
    assert_eq!(poll_after.recently_closed.len(), 1);
    assert_eq!(poll_after.recently_closed[0].id, t_urgent.id);
    assert_eq!(
        poll_after.recently_closed[0].status,
        OperatorTodoStatusV1::Done
    );
    assert_eq!(
        poll_after.recently_closed[0].closed_by.as_deref(),
        Some(OPERATOR_TODO_OPERATOR)
    );

    // Idempotent repeat of Done close succeeds; conflicting Dismissed close or Note refuses.
    let repeat_close: OperatorTodoCloseResultV1 = client.read(
        "OperatorTodoClose",
        to_params(&OperatorTodoCloseRequestV1 {
            todo_id: t_urgent.id,
            status: OperatorTodoStatusV1::Done,
            note: None,
            observed: false,
        }),
    );
    assert_eq!(repeat_close.todo.status, OperatorTodoStatusV1::Done);

    let conflict_close = client
        .call(
            "OperatorTodoClose",
            to_params(&OperatorTodoCloseRequestV1 {
                todo_id: t_urgent.id,
                status: OperatorTodoStatusV1::Dismissed,
                note: None,
                observed: false,
            }),
        )
        .expect_err("conflicting close refused");
    assert_eq!(conflict_close.code, INVALID_PARAMS);
    assert!(
        conflict_close.message.contains(OPERATOR_TODO_CLOSED),
        "{}",
        conflict_close.message
    );

    let closed_note = client
        .call(
            "OperatorTodoNote",
            to_params(&OperatorTodoNoteRequestV1 {
                todo_id: t_urgent.id,
                note: "late note".into(),
            }),
        )
        .expect_err("note on closed todo refused");
    assert!(closed_note.message.contains(OPERATOR_TODO_CLOSED));

    // --- OperatorTodoReopen flips Closed -> Open and restores to open list ---
    let reopened: OperatorTodoReopenResultV1 = client.read(
        "OperatorTodoReopen",
        to_params(&OperatorTodoReopenRequestV1 {
            todo_id: t_urgent.id,
        }),
    );
    assert_eq!(reopened.todo.id, t_urgent.id);
    assert_eq!(reopened.todo.status, OperatorTodoStatusV1::Open);
    assert_eq!(reopened.todo.closed_at, None);
    assert!(!reopened.deduplicated);

    let poll_reopened: OperatorTodoListResultV1 = client.read("OperatorTodoList", json!({}));
    assert_eq!(poll_reopened.open.len(), 2);
    assert_eq!(poll_reopened.open[0].id, t_urgent.id);

    let reopen_open_err = client
        .call(
            "OperatorTodoReopen",
            to_params(&OperatorTodoReopenRequestV1 {
                todo_id: t_urgent.id,
            }),
        )
        .expect_err("reopening an open todo refused");
    assert!(reopen_open_err.message.contains(OPERATOR_TODO_NOT_CLOSED));

    // --- Dismissed maps to Cancelled, and reopens back to Open ---
    let dismissed: OperatorTodoCloseResultV1 = client.read(
        "OperatorTodoClose",
        to_params(&OperatorTodoCloseRequestV1 {
            todo_id: t_low.id,
            status: OperatorTodoStatusV1::Dismissed,
            note: None,
            observed: false,
        }),
    );
    assert_eq!(dismissed.todo.status, OperatorTodoStatusV1::Dismissed);
    let low_row: IssueWorkspaceRowV1 = client
        .read::<Option<IssueWorkspaceRowV1>>(
            "GetIssueInProject",
            to_params(&GetIssueInProjectRequestV1 {
                project_id: proj_a,
                issue_id: t_low.id,
            }),
        )
        .expect("t_low cancelled");
    assert_eq!(low_row.issue.status, IssueStatus::Cancelled);

    let reopened_low: OperatorTodoReopenResultV1 = client.read(
        "OperatorTodoReopen",
        to_params(&OperatorTodoReopenRequestV1 { todo_id: t_low.id }),
    );
    assert_eq!(reopened_low.todo.status, OperatorTodoStatusV1::Open);

    // Non-todo Issues and legacy decoy row UUID are refused as not_found.
    for target in [
        non_todo_none.id,
        non_todo_other.id,
        decoy_id,
        Uuid::new_v4(),
    ] {
        for (method, params) in [
            (
                "OperatorTodoClose",
                to_params(&OperatorTodoCloseRequestV1 {
                    todo_id: target,
                    status: OperatorTodoStatusV1::Done,
                    note: None,
                    observed: false,
                }),
            ),
            (
                "OperatorTodoReopen",
                to_params(&OperatorTodoReopenRequestV1 { todo_id: target }),
            ),
            (
                "OperatorTodoNote",
                to_params(&OperatorTodoNoteRequestV1 {
                    todo_id: target,
                    note: "x".into(),
                }),
            ),
        ] {
            let err = client
                .call(method, params)
                .expect_err("non-todo target refused");
            assert_eq!(err.code, INVALID_PARAMS, "{method}: {}", err.message);
            assert!(
                err.message.contains(OPERATOR_TODO_NOT_FOUND),
                "{method}: {}",
                err.message
            );
        }
    }

    // Reassigning an Issue via UpdateIssue immediately updates the to-do list.
    let _: OperatorIssueMutationResultV1 = client.read(
        "UpdateIssue",
        to_params(&UpdateIssueRequestV1 {
            project_id: proj_a,
            issue_id: non_todo_none.id,
            expected_row_version: non_todo_none.row_version,
            idempotency_key: "assign-operator".into(),
            patch: IssueContentPatchV2 {
                assignee: NullablePatchV1::Set(OPERATOR_TODO_OPERATOR.into()),
                ..IssueContentPatchV2::default()
            },
        }),
    );
    let after_assign: OperatorTodoListResultV1 = client.read("OperatorTodoList", json!({}));
    assert_eq!(after_assign.open.len(), 3);
    assert!(after_assign.open.iter().any(|t| t.id == non_todo_none.id));

    // An InProgress operator-assigned Issue stays open in the to-do list and closes cleanly.
    let in_progress: OperatorIssueMutationResultV1 = client.read(
        "UpdateIssueStatusV2",
        to_params(&UpdateIssueStatusV2RequestV1 {
            project_id: proj_a,
            issue_id: non_todo_none.id,
            expected_row_version: non_todo_none.row_version + 1,
            idempotency_key: "todo-in-progress".into(),
            status: IssueStatus::InProgress,
        }),
    );
    assert_eq!(in_progress.issue.status, IssueStatus::InProgress);
    let while_in_progress: OperatorTodoListResultV1 = client.read("OperatorTodoList", json!({}));
    assert!(
        while_in_progress
            .open
            .iter()
            .any(|t| t.id == non_todo_none.id && t.status == OperatorTodoStatusV1::Open)
    );
    let closed_ip: OperatorTodoCloseResultV1 = client.read(
        "OperatorTodoClose",
        to_params(&OperatorTodoCloseRequestV1 {
            todo_id: non_todo_none.id,
            status: OperatorTodoStatusV1::Done,
            note: None,
            observed: false,
        }),
    );
    assert_eq!(closed_ip.todo.status, OperatorTodoStatusV1::Done);

    // Invalid to-do requests (open close status, observed dismiss, blank note, unknown list field) are refused.
    for (method, params) in [
        ("OperatorTodoList", json!({ "unexpected": true })),
        (
            "OperatorTodoClose",
            to_params(&OperatorTodoCloseRequestV1 {
                todo_id: t_urgent.id,
                status: OperatorTodoStatusV1::Open,
                note: None,
                observed: false,
            }),
        ),
        (
            "OperatorTodoClose",
            to_params(&OperatorTodoCloseRequestV1 {
                todo_id: t_urgent.id,
                status: OperatorTodoStatusV1::Dismissed,
                note: None,
                observed: true,
            }),
        ),
        (
            "OperatorTodoNote",
            to_params(&OperatorTodoNoteRequestV1 {
                todo_id: t_urgent.id,
                note: "   ".into(),
            }),
        ),
    ] {
        let err = client
            .call(method, params)
            .expect_err("invalid todo request refused");
        assert_eq!(err.code, INVALID_PARAMS, "{method}: {}", err.message);
        assert!(
            err.message
                .contains(rsi_common::operator_todos::OPERATOR_TODO_INVALID_REQUEST),
            "{method}: {}",
            err.message
        );
    }

    // An Issue created by a session maps `added_by` to `session:<uuid>`.
    let creator_session = Uuid::new_v4();
    let session_todo_id = Uuid::new_v4();
    {
        let store = Store::open(&db).expect("open seed.db");
        let now = ts_nanos(Utc::now());
        store
            .conn
            .execute(
                "INSERT INTO issues \
                    (id, project_id, display_number, title, body, status, priority, labels, \
                     created_by_session_id, assignee, created_at, updated_at, closed_at, \
                     row_version, archived_at) \
                 VALUES (?1, ?2, 999, 'Agent ask', 'Please confirm', 'Open', 1, '[]', ?3, 'operator', ?4, ?4, NULL, 1, NULL)",
                params![
                    session_todo_id.to_string(),
                    proj_a.to_string(),
                    creator_session.to_string(),
                    now,
                ],
            )
            .expect("insert session-authored todo issue");
    }
    let with_session_todo: OperatorTodoListResultV1 = client.read("OperatorTodoList", json!({}));
    let agent_item = with_session_todo
        .open
        .iter()
        .find(|t| t.id == session_todo_id)
        .expect("session-authored todo present");
    assert_eq!(agent_item.added_by, format!("session:{creator_session}"));

    // Legacy `operator_todos` table was never written to (still holds only our 1 decoy row).
    {
        let store = Store::open(&db).expect("open seed.db");
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM operator_todos", [], |row| row.get(0))
            .expect("count operator_todos");
        assert_eq!(
            count, 1,
            "legacy operator_todos table must remain untouched"
        );
    }

    assert!(daemon.stop().success());
}

#[test]
fn operator_todo_poll_uses_index_and_stays_bounded_with_history() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-poll-cost");
    let db = db_path(&daemon);
    let project_id = seed_project(&db, "history-proj");

    // Seed 500 historical closed Issues (some assigned to operator, some archived),
    // plus 2 open operator to-dos and 1 recently closed operator to-do.
    let old_time = Utc::now() - chrono::Duration::days(30);
    let recent_cutoff = Utc::now() - chrono::Duration::minutes(5);
    let recent_close = Utc::now() - chrono::Duration::seconds(10);
    {
        let mut store = Store::open(&db).expect("open seed.db");
        let tx = store.conn.transaction().expect("begin tx");
        let old_ts = ts_nanos(old_time);
        for i in 1..=500_i64 {
            let assignee = if i % 5 == 0 { Some("operator") } else { None };
            let archived = if i % 10 == 0 {
                Some(old_ts.as_str())
            } else {
                None
            };
            tx.execute(
                "INSERT INTO issues \
                    (id, project_id, display_number, title, body, status, priority, labels, \
                     created_by_session_id, assignee, created_at, updated_at, closed_at, \
                     row_version, archived_at) \
                 VALUES (?1, ?2, ?3, ?4, '', 'Closed', 3, '[]', NULL, ?5, ?6, ?6, ?6, 1, ?7)",
                params![
                    Uuid::new_v4().to_string(),
                    project_id.to_string(),
                    i,
                    format!("Old closed #{i}"),
                    assignee,
                    old_ts,
                    archived,
                ],
            )
            .expect("insert historical issue");
        }
        for i in 501..=502_i64 {
            tx.execute(
                "INSERT INTO issues \
                    (id, project_id, display_number, title, body, status, priority, labels, \
                     created_by_session_id, assignee, created_at, updated_at, closed_at, \
                     row_version, archived_at) \
                 VALUES (?1, ?2, ?3, ?4, 'act now', 'Open', 2, '[]', NULL, 'operator', ?5, ?5, NULL, 1, NULL)",
                params![
                    Uuid::new_v4().to_string(),
                    project_id.to_string(),
                    i,
                    format!("Open todo #{i}"),
                    ts_nanos(Utc::now()),
                ],
            )
            .expect("insert open todo");
        }
        tx.execute(
            "INSERT INTO issues \
                (id, project_id, display_number, title, body, status, priority, labels, \
                 created_by_session_id, assignee, created_at, updated_at, closed_at, \
                 row_version, archived_at) \
             VALUES (?1, ?2, 503, 'Recent closed todo', '', 'Closed', 2, '[]', NULL, 'operator', ?3, ?4, ?4, 2, NULL)",
            params![
                Uuid::new_v4().to_string(),
                project_id.to_string(),
                old_ts,
                ts_nanos(recent_close),
            ],
        )
        .expect("insert recent closed todo");
        tx.commit().expect("commit history");

        // Prove the SQLite query plans use `issue_board_closed_window` and never scan `issues`.
        let open_plan: Vec<String> = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN \
                 SELECT i.id FROM projects p \
                 CROSS JOIN issues i INDEXED BY issue_board_closed_window \
                   ON i.project_id = p.id AND i.status IN ('Open', 'InProgress') AND i.archived_at IS NULL \
                 WHERE i.assignee = 'operator' \
                 ORDER BY COALESCE(i.priority, 3) ASC, i.created_at DESC, i.id ASC LIMIT 257",
            )
            .expect("prepare open plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query open plan")
            .collect::<rusqlite::Result<_>>()
            .expect("collect open plan");
        assert!(
            open_plan
                .iter()
                .any(|line| line.contains("SEARCH i USING INDEX issue_board_closed_window")),
            "open query did not seek index: {open_plan:?}"
        );
        assert!(
            !open_plan.iter().any(|line| line.contains("SCAN i")),
            "open query scanned issues: {open_plan:?}"
        );

        let closed_plan: Vec<String> = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN \
                 SELECT i.id FROM projects p \
                 CROSS JOIN issues i INDEXED BY issue_board_closed_window \
                   ON i.project_id = p.id AND i.status IN ('Closed', 'Cancelled') AND i.archived_at IS NULL AND i.closed_at >= ?1 \
                 WHERE i.assignee = 'operator' \
                 ORDER BY i.closed_at DESC, i.id ASC LIMIT 257",
            )
            .expect("prepare closed plan")
            .query_map(params![ts_nanos(recent_cutoff)], |row| row.get::<_, String>(3))
            .expect("query closed plan")
            .collect::<rusqlite::Result<_>>()
            .expect("collect closed plan");
        assert!(
            closed_plan.iter().any(|line| {
                line.contains("SEARCH i USING INDEX issue_board_closed_window")
                    && line.contains("closed_at>")
            }),
            "closed query did not range-seek closed_at: {closed_plan:?}"
        );
    }

    let mut client = daemon.client();
    let started = Instant::now();
    let list: OperatorTodoListResultV1 = client.read(
        "OperatorTodoList",
        to_params(&OperatorTodoListRequestV1 {
            closed_since: Some(recent_cutoff),
        }),
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "poll took {:?}",
        started.elapsed()
    );
    assert_eq!(list.open.len(), 2);
    assert_eq!(list.recently_closed.len(), 1);
    assert_eq!(list.recently_closed[0].title, "Recent closed todo");

    assert!(daemon.stop().success());
}

#[test]
fn session_attributed_callers_and_excluded_methods_are_refused() {
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut daemon = Instance::start(&base, "issues-auth");
    let mut client = daemon.client();

    // Every method this module serves MUST refuse a session-attributed caller.
    let served = [
        "ListIssuesPage",
        "GetIssueBoard",
        "GetIssueInProject",
        "ListIssueDependencies",
        "ListIssueEventsV2",
        "ListIssueHandoffs",
        "CreateIssueV2",
        "UpdateIssue",
        "UpdateIssueStatusV2",
        "MoveIssue",
        "ArchiveIssue",
        "RestoreIssue",
        "AddIssueDependency",
        "RemoveIssueDependency",
        "OperatorTodoList",
        "OperatorTodoClose",
        "OperatorTodoReopen",
        "OperatorTodoNote",
    ];
    for (idx, method) in served.iter().enumerate() {
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": idx + 1,
            "method": method,
            "params": {},
            "session_token": "agent-token-must-be-refused",
        }))
        .expect("rpc request");
        let error = client
            .exchange(&request)
            .error
            .unwrap_or_else(|| panic!("{method} served a session-attributed caller"));
        assert_eq!(error.code, INVALID_REQUEST, "{method}: {}", error.message);
        // #9635: Tokened requests from an Unrestricted peer receive `tokened_unrestricted_refused`.
        assert!(
            error.message.starts_with("tokened_unrestricted_refused"),
            "{method}: {}",
            error.message
        );
    }

    // Cut / excluded methods MUST return METHOD_NOT_FOUND.
    let excluded = [
        "ListInitiatives",
        "GetInitiative",
        "CreateInitiative",
        "UpdateInitiative",
        "LinkInitiativeIssue",
        "PostInitiativeUpdate",
        "DispatchScope",
        "RequestHubIssueRun",
        "LaunchIntakeSession",
        "AgentCreateIssue",
        "AgentListIssues",
        "AgentGetIssue",
        "AgentUpdateIssue",
        "AgentUpdateIssueStatus",
        "AgentArchiveIssue",
        "AgentRestoreIssue",
        "AgentSetIssueDependency",
        "AgentListIssueEvents",
        "AgentOperatorTodoUpsert",
        "AgentOperatorTodoClose",
        "AgentOperatorTodoList",
        "OperatorTodoAdd",
    ];
    for method in excluded {
        let error = client
            .call(method, json!({}))
            .expect_err("excluded method must return METHOD_NOT_FOUND");
        assert_eq!(error.code, METHOD_NOT_FOUND, "{method}: {}", error.message);
    }

    assert!(daemon.stop().success());
}
