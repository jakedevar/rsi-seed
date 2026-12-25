//! #5435 tests: nesting with depth and cycle refusal, the Issue links and their
//! history, the update history and overdue rule, the rollup counts across
//! sub-initiatives, and the agent verbs under the guarded Issue authority.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{
    ANCESTORS, CHILDREN, DIRECT_ISSUES, LATEST_UPDATE, PAGE, ROLLUP, UPDATES_NEWEST, agent_create,
    agent_link, agent_list, agent_post_update, create, creator, get, handle, is_method,
    is_operator_method, link, list, post_update, update,
};
use crate::error::DaemonError;
use crate::store::Store;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use rsi_common::initiatives::{
    AgentCreateInitiativeRequestV1, AgentListInitiativesRequestV1, CreateInitiativeParams,
    GetInitiativeParams, INITIATIVE_CREATE_MANAGER_ONLY, INITIATIVE_CREATE_OWN_PROJECT_ONLY,
    INITIATIVE_DEFAULT_CADENCE_DAYS, INITIATIVE_DEPTH_EXCEEDED, INITIATIVE_IDEMPOTENCY_CONFLICT,
    INITIATIVE_ISSUE_NOT_FOUND, INITIATIVE_NOT_FOUND, INITIATIVE_PARENT_CYCLE,
    INITIATIVE_ROLLUP_INITIATIVES_LIMIT, INITIATIVE_STALE_VERSION, Initiative, InitiativeAuthor,
    InitiativeHealth, InitiativeOwner, InitiativeStatus, LinkInitiativeIssueParams,
    PostInitiativeUpdateParams, UpdateInitiativeParams,
};
use rsi_common::rpc::RpcRequest;
use rsi_common::types::{IssueStatus, NewIssue, Project, SessionKind};
use rsid_store::test_support::make_test_session;
use rusqlite::params;
use std::sync::Arc;
use uuid::Uuid;

fn project(store: &Store, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    store
        .insert_project(&Project {
            id,
            name: name.into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    id
}

fn new(store: &Store, project: Uuid, title: &str, parent: Option<Uuid>) -> Initiative {
    try_new(store, project, title, parent).unwrap()
}

fn try_new(
    store: &Store,
    project: Uuid,
    title: &str,
    parent: Option<Uuid>,
) -> crate::error::Result<Initiative> {
    create(
        store,
        &CreateInitiativeParams {
            project_id: project,
            parent_id: parent,
            title: title.into(),
            strategy: format!("Why {title}"),
            owner: InitiativeOwner::ProjectManager,
            target_date: None,
            status: InitiativeStatus::Active,
            update_cadence_days: None,
            idempotency_key: format!("create-{title}"),
        },
    )
    .map(|created| created.initiative)
}

fn issue(store: &Store, project: Uuid, title: &str) -> (Uuid, u32) {
    let issue = store
        .create_issue(&NewIssue {
            project_id: project,
            title: title.into(),
            body: String::new(),
            priority: Some(2),
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    (issue.id, u32::try_from(issue.display_number).unwrap())
}

fn place(store: &Store, number: u32, initiative: Option<Uuid>) {
    link(
        store,
        &LinkInitiativeIssueParams {
            display_number: number,
            initiative_id: initiative,
        },
        None,
    )
    .unwrap();
}

fn reparent(
    store: &Store,
    initiative: &Initiative,
    parent: Uuid,
) -> crate::error::Result<Initiative> {
    update(
        store,
        &UpdateInitiativeParams {
            initiative_id: initiative.id,
            expected_row_version: initiative.row_version,
            parent_id: Some(parent),
            ..UpdateInitiativeParams::default()
        },
    )
}

fn refusal<T: std::fmt::Debug>(result: crate::error::Result<T>) -> String {
    match result.expect_err("refused") {
        DaemonError::InvalidParam(code) => code,
        other => panic!("unexpected error {other:?}"),
    }
}

fn post(
    store: &Store,
    initiative: Uuid,
    health: InitiativeHealth,
    body: &str,
    key: &str,
) -> crate::error::Result<rsi_common::initiatives::PostInitiativeUpdateResult> {
    post_update(
        store,
        &PostInitiativeUpdateParams {
            initiative_id: initiative,
            health,
            body: body.into(),
            idempotency_key: key.into(),
        },
        InitiativeAuthor::Operator,
    )
}

#[test]
fn nesting_refuses_cycles_and_trees_deeper_than_five_levels() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "initiatives");
    let a = new(&store, home, "a", None);
    let b = new(&store, home, "b", Some(a.id));
    let c = new(&store, home, "c", Some(b.id));
    let d = new(&store, home, "d", Some(c.id));
    let e = new(&store, home, "e", Some(d.id));
    assert_eq!(e.parent_id, Some(d.id));

    // A cycle through a descendant, and the initiative under itself.
    assert_eq!(refusal(reparent(&store, &a, c.id)), INITIATIVE_PARENT_CYCLE);
    assert_eq!(refusal(reparent(&store, &b, b.id)), INITIATIVE_PARENT_CYCLE);
    // A sixth level, by create and by moving a two-level subtree under level 4.
    assert_eq!(
        refusal(try_new(&store, home, "f", Some(e.id))),
        INITIATIVE_DEPTH_EXCEEDED
    );
    let x = new(&store, home, "x", None);
    let y = new(&store, home, "y", Some(x.id));
    assert_eq!(
        refusal(reparent(&store, &x, d.id)),
        INITIATIVE_DEPTH_EXCEEDED
    );
    let moved = reparent(&store, &x, c.id).unwrap();
    assert_eq!(moved.parent_id, Some(c.id));
    assert_eq!(moved.row_version, 2);
    // The old version is stale now; a parent in another project is unknown.
    assert_eq!(
        refusal(reparent(&store, &x, b.id)),
        INITIATIVE_STALE_VERSION
    );
    let other = project(&store, "other");
    let foreign = new(&store, other, "foreign", None);
    assert_eq!(
        refusal(reparent(&store, &moved, foreign.id)),
        INITIATIVE_NOT_FOUND
    );
    assert_eq!(
        refusal(try_new(&store, home, "z", Some(foreign.id))),
        INITIATIVE_NOT_FOUND
    );

    let levels = list(&store, home, Utc::now()).unwrap();
    let level = |id: Uuid| {
        levels
            .initiatives
            .iter()
            .find(|summary| summary.initiative.id == id)
            .unwrap()
            .depth
    };
    assert_eq!(
        [a.id, b.id, c.id, d.id, e.id, x.id, y.id].map(level),
        [1, 2, 3, 4, 5, 4, 5]
    );
    // Clearing the parent makes it a root again.
    let root = update(
        &store,
        &UpdateInitiativeParams {
            initiative_id: x.id,
            expected_row_version: moved.row_version,
            clear_parent: true,
            ..UpdateInitiativeParams::default()
        },
    )
    .unwrap();
    assert_eq!(root.parent_id, None);
    // Create replays: `create_replay_compares_the_complete_immutable_request`.
}

#[test]
fn an_issue_has_one_live_initiative_and_moves_keep_the_link_history() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "links");
    let a = new(&store, home, "a", None);
    let b = new(&store, home, "b", None);
    let (_, number) = issue(&store, home, "linked");
    let set = |initiative: Option<Uuid>| {
        link(
            &store,
            &LinkInitiativeIssueParams {
                display_number: number,
                initiative_id: initiative,
            },
            None,
        )
        .unwrap()
    };
    let first = set(Some(a.id));
    assert!(first.changed);
    assert_eq!(first.previous_initiative_id, None);
    let moved = set(Some(b.id));
    assert_eq!(moved.previous_initiative_id, Some(a.id));
    assert!(moved.changed);
    let again = set(Some(b.id));
    assert!(!again.changed);
    let cleared = set(None);
    assert_eq!(cleared.previous_initiative_id, Some(b.id));
    assert_eq!(cleared.initiative_id, None);
    let (rows, live): (i64, i64) = store
        .conn
        .query_row(
            "SELECT COUNT(*), SUM(unlinked_at IS NULL) FROM initiative_issues",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((rows, live), (2, 0));
    let detail = get(
        &store,
        &GetInitiativeParams {
            initiative_id: a.id,
            updates_limit: None,
        },
        Utc::now(),
    )
    .unwrap();
    assert_eq!(detail.summary.rollup.issues_total, 0);

    // An initiative of another project and an unknown Issue are refused.
    let other = project(&store, "elsewhere");
    let foreign = new(&store, other, "foreign", None);
    let wrong = link(
        &store,
        &LinkInitiativeIssueParams {
            display_number: number,
            initiative_id: Some(foreign.id),
        },
        None,
    );
    assert_eq!(refusal(wrong), INITIATIVE_NOT_FOUND);
    let missing = link(
        &store,
        &LinkInitiativeIssueParams {
            display_number: number + 10_000,
            initiative_id: Some(a.id),
        },
        None,
    );
    assert_eq!(refusal(missing), INITIATIVE_ISSUE_NOT_FOUND);
    // Links are never deleted.
    assert!(
        store
            .conn
            .execute("DELETE FROM initiative_issues", [])
            .is_err()
    );
}

fn queue_entry(store: &Store, project: Uuid, state: &str, number: u32, finished: &str) {
    let id = Uuid::new_v4().to_string();
    store
        .conn
        .execute(
            "INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,
                binding,hot_files_json,test_filters_json,state,idempotency_key,
                enqueued_at,finished_at,row_version,issue)
             VALUES (?1,?2,'/tmp/repo',?3,?4,'unbound','[]','[]',?5,?1,?6,?6,1,?7)",
            params![
                id,
                project.to_string(),
                format!("{:040x}", Uuid::new_v4().as_u128() >> 1),
                Uuid::new_v4().to_string(),
                state,
                finished,
                number
            ],
        )
        .unwrap();
}

/// A queue entry's `issue` is a display number in the entry's own project
/// (`project_id`): a rollup counts only the landings its own project recorded
/// for the Issue. Entries another project recorded under the same number (rows
/// that predate or bypass the enqueue check) are not the Issue's landings.
#[test]
fn rollup_landings_count_only_the_issue_of_the_same_project() {
    let store = Store::open_in_memory().unwrap();
    let landed = project(&store, "landed");
    let quiet = project(&store, "quiet");
    let landed_root = new(&store, landed, "landed root", None);
    let quiet_root = new(&store, quiet, "quiet root", None);
    let (_, landed_number) = issue(&store, landed, "landed work");
    let (_, quiet_number) = issue(&store, quiet, "quiet work");
    place(&store, landed_number, Some(landed_root.id));
    place(&store, quiet_number, Some(quiet_root.id));
    for finished in [
        "2026-10-28T10:00:00.000000000Z",
        "2026-10-29T10:00:00.000000000Z",
    ] {
        queue_entry(&store, landed, "published", landed_number, finished);
        // The same display numbers recorded under the other project.
        queue_entry(&store, landed, "published", quiet_number, finished);
        queue_entry(&store, quiet, "published", landed_number, finished);
    }

    let rollup = |project: Uuid| {
        let listed = list(&store, project, Utc::now()).unwrap();
        assert_eq!(listed.initiatives.len(), 1);
        let rollup = &listed.initiatives[0].rollup;
        (
            rollup.issues_total,
            rollup.landings,
            rollup.last_landed_at.map(|at| at.to_rfc3339()),
        )
    };
    assert_eq!(
        rollup(landed),
        (1, 2, Some("2026-10-29T10:00:00+00:00".to_owned()))
    );
    assert_eq!(rollup(quiet), (1, 0, None));
    let detail = get(
        &store,
        &GetInitiativeParams {
            initiative_id: quiet_root.id,
            updates_limit: None,
        },
        Utc::now(),
    )
    .unwrap();
    assert_eq!(detail.summary.rollup.landings, 0);
    assert_eq!(detail.summary.rollup.last_landed_at, None);
}

/// #5436: `landings_recent` is the part of `landings` published in the seven
/// days before the read's `now`, over the initiative and its descendants.
#[test]
fn rollup_recent_landings_count_the_last_seven_days() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "recent");
    let root = new(&store, home, "root", None);
    let child = new(&store, home, "child", Some(root.id));
    let (_, number) = issue(&store, home, "landed work");
    place(&store, number, Some(child.id));
    for finished in [
        "2026-10-10T10:00:00.000000000Z",
        "2026-10-23T23:00:00.000000000Z",
        "2026-10-24T01:00:00.000000000Z",
        "2026-10-29T10:00:00.000000000Z",
    ] {
        queue_entry(&store, home, "published", number, finished);
    }
    let now = DateTime::parse_from_rfc3339("2026-10-31T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let listed = list(&store, home, now).unwrap();
    let counts = listed
        .initiatives
        .iter()
        .map(|summary| (summary.rollup.landings, summary.rollup.landings_recent))
        .collect::<Vec<_>>();
    assert_eq!(counts, vec![(4, 2), (4, 2)]);
}

#[test]
fn rollups_count_issues_and_landings_across_sub_initiatives() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "rollups");
    let root = new(&store, home, "root", None);
    let child = new(&store, home, "child", Some(root.id));
    let grandchild = new(&store, home, "grandchild", Some(child.id));
    let (_, open) = issue(&store, home, "open");
    let (closed_id, closed) = issue(&store, home, "closed");
    let (progress_id, progress) = issue(&store, home, "in progress");
    let (archived_id, archived) = issue(&store, home, "archived");
    let (_, unlinked) = issue(&store, home, "unlinked");
    store
        .update_issue_status(closed_id, IssueStatus::Closed)
        .unwrap();
    store
        .update_issue_status(progress_id, IssueStatus::InProgress)
        .unwrap();
    place(&store, open, Some(root.id));
    place(&store, closed, Some(child.id));
    place(&store, progress, Some(grandchild.id));
    place(&store, archived, Some(grandchild.id));
    store
        .conn
        .execute(
            "UPDATE issues SET archived_at='2026-10-29T00:00:00.000000000Z' WHERE id=?1",
            [archived_id.to_string()],
        )
        .unwrap();
    queue_entry(
        &store,
        home,
        "published",
        closed,
        "2026-10-28T10:00:00.000000000Z",
    );
    queue_entry(
        &store,
        home,
        "published",
        closed,
        "2026-10-29T10:00:00.000000000Z",
    );
    queue_entry(
        &store,
        home,
        "refused",
        progress,
        "2026-10-29T11:00:00.000000000Z",
    );
    queue_entry(
        &store,
        home,
        "published",
        unlinked,
        "2026-10-29T12:00:00.000000000Z",
    );

    let listed = list(&store, home, Utc::now()).unwrap();
    assert_eq!(
        listed
            .initiatives
            .iter()
            .map(|summary| summary.initiative.id)
            .collect::<Vec<_>>(),
        vec![root.id, child.id, grandchild.id]
    );
    let rollups = listed
        .initiatives
        .iter()
        .map(|summary| {
            let r = &summary.rollup;
            (
                r.issues_total,
                r.issues_open,
                r.issues_in_progress,
                r.issues_closed,
                r.issues_cancelled,
                r.landings,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rollups,
        vec![(3, 1, 1, 1, 0, 2), (2, 0, 1, 1, 0, 2), (1, 0, 1, 0, 0, 0)]
    );
    assert_eq!(
        listed.initiatives[0]
            .rollup
            .last_landed_at
            .unwrap()
            .to_rfc3339(),
        "2026-10-29T10:00:00+00:00"
    );
    let detail = get(
        &store,
        &GetInitiativeParams {
            initiative_id: child.id,
            updates_limit: None,
        },
        Utc::now(),
    )
    .unwrap();
    assert_eq!(detail.summary.rollup.issues_total, 2);
    assert_eq!(detail.summary.depth, 2);
    assert_eq!(detail.children, vec![grandchild.id]);
    assert_eq!(
        detail
            .issues
            .iter()
            .map(|issue| (issue.display_number, issue.status))
            .collect::<Vec<_>>(),
        vec![(closed, IssueStatus::Closed)]
    );
}

#[test]
fn health_updates_are_a_dated_history_and_drive_health_and_overdue() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "health");
    let active = new(&store, home, "active", None);
    let now = Utc::now();
    let summary = |at| list(&store, home, at).unwrap().initiatives.remove(0);
    let fresh = summary(now);
    assert_eq!(fresh.health, None);
    assert!(!fresh.update_overdue);
    assert_eq!(
        fresh.update_due_at,
        Some(active.created_at + Duration::days(7))
    );
    assert!(summary(now + Duration::days(8)).update_overdue);

    let first = post(
        &store,
        active.id,
        InitiativeHealth::AtRisk,
        "slipping",
        "w1",
    )
    .unwrap();
    let second = post(
        &store,
        active.id,
        InitiativeHealth::OnTrack,
        "recovered",
        "w2",
    )
    .unwrap();
    assert_eq!(first.update.author, InitiativeAuthor::Operator);
    let replay = post(
        &store,
        active.id,
        InitiativeHealth::OnTrack,
        "recovered",
        "w2",
    )
    .unwrap();
    assert!(replay.deduplicated);
    assert_eq!(replay.update.id, second.update.id);
    assert_eq!(
        refusal(post(
            &store,
            active.id,
            InitiativeHealth::OffTrack,
            "other",
            "w2"
        )),
        INITIATIVE_IDEMPOTENCY_CONFLICT
    );
    assert_eq!(
        refusal(post(
            &store,
            Uuid::new_v4(),
            InitiativeHealth::OnTrack,
            "x",
            "w3"
        )),
        INITIATIVE_NOT_FOUND
    );

    let after = summary(now);
    assert_eq!(after.health, Some(InitiativeHealth::OnTrack));
    assert_eq!(after.last_update_at, Some(second.update.created_at));
    assert_eq!(
        after.update_due_at,
        Some(second.update.created_at + Duration::days(7))
    );
    let detail = get(
        &store,
        &GetInitiativeParams {
            initiative_id: active.id,
            updates_limit: Some(5),
        },
        now,
    )
    .unwrap();
    assert_eq!(
        detail
            .updates
            .iter()
            .map(|update| (update.health, update.body.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (InitiativeHealth::OnTrack, "recovered"),
            (InitiativeHealth::AtRisk, "slipping")
        ]
    );
    assert!(
        store
            .conn
            .execute("UPDATE initiative_updates SET body='rewritten'", [])
            .is_err()
    );

    // A completed initiative owes no updates.
    let done = update(
        &store,
        &UpdateInitiativeParams {
            initiative_id: active.id,
            expected_row_version: active.row_version,
            status: Some(InitiativeStatus::Completed),
            ..UpdateInitiativeParams::default()
        },
    )
    .unwrap();
    assert_eq!(done.status, InitiativeStatus::Completed);
    let completed = summary(now + Duration::days(30));
    assert_eq!(completed.update_due_at, None);
    assert!(!completed.update_overdue);
}

/// Project, Group, Epic and its current lead, like the guarded Issue tests.
fn lead_fixture(store: &Store, project: Uuid) -> Uuid {
    let mut group = make_test_session();
    group.project_id = Some(project);
    group.session_kind = SessionKind::Group;
    store.insert_session(&group).unwrap();
    let mut epic = make_test_session();
    epic.project_id = Some(project);
    epic.session_kind = SessionKind::Epic;
    epic.parent_id = Some(group.id);
    store.insert_session(&epic).unwrap();
    let mut lead = make_test_session();
    lead.project_id = Some(project);
    lead.session_kind = SessionKind::Task;
    lead.parent_id = Some(epic.id);
    store.insert_session(&lead).unwrap();
    store.set_lead_session(epic.id, Some(lead.id)).unwrap();
    lead.id
}

#[test]
fn agent_verbs_follow_the_guarded_issue_authority_of_the_project() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "agent initiatives");
    let lead = lead_fixture(&store, home);
    let initiative = new(&store, home, "growth", None);
    let (_, number) = issue(&store, home, "work");

    let listed = agent_list(
        &store,
        lead,
        &AgentListInitiativesRequestV1::default(),
        Utc::now(),
    )
    .unwrap();
    assert_eq!(listed.initiatives.len(), 1);
    assert_eq!(listed.initiatives[0].initiative.id, initiative.id);

    let posted = agent_post_update(
        &store,
        lead,
        &PostInitiativeUpdateParams {
            initiative_id: initiative.id,
            health: InitiativeHealth::OnTrack,
            body: "landed the importer".into(),
            idempotency_key: "agent-w1".into(),
        },
    )
    .unwrap();
    assert_eq!(
        posted.update.author,
        InitiativeAuthor::Session { session_id: lead }
    );
    let linked = agent_link(
        &store,
        lead,
        &LinkInitiativeIssueParams {
            display_number: number,
            initiative_id: Some(initiative.id),
        },
    )
    .unwrap();
    assert!(linked.changed);
    let linked_by: Option<String> = store
        .conn
        .query_row(
            "SELECT linked_by_session_id FROM initiative_issues WHERE unlinked_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(linked_by, Some(lead.to_string()));
    let detail = agent_list(
        &store,
        lead,
        &AgentListInitiativesRequestV1 {
            initiative_id: Some(initiative.id),
            ..AgentListInitiativesRequestV1::default()
        },
        Utc::now(),
    )
    .unwrap()
    .detail
    .unwrap();
    assert_eq!(detail.summary.health, Some(InitiativeHealth::OnTrack));
    assert_eq!(detail.issues[0].display_number, number);

    // Another project's initiative is not in the lead's project.
    let other = project(&store, "other");
    let foreign = new(&store, other, "foreign", None);
    let read = agent_list(
        &store,
        lead,
        &AgentListInitiativesRequestV1 {
            initiative_id: Some(foreign.id),
            ..AgentListInitiativesRequestV1::default()
        },
        Utc::now(),
    );
    assert_eq!(refusal(read), INITIATIVE_NOT_FOUND);

    // A worker in the project that leads nothing holds no Issue authority.
    let mut worker = make_test_session();
    worker.project_id = Some(home);
    worker.session_kind = SessionKind::Task;
    store.insert_session(&worker).unwrap();
    assert!(
        agent_list(
            &store,
            worker.id,
            &AgentListInitiativesRequestV1::default(),
            Utc::now()
        )
        .is_err()
    );
    let post = agent_post_update(
        &store,
        worker.id,
        &PostInitiativeUpdateParams {
            initiative_id: initiative.id,
            health: InitiativeHealth::OffTrack,
            body: "not mine".into(),
            idempotency_key: "worker".into(),
        },
    );
    assert!(post.is_err());
    let updates: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM initiative_updates", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(updates, 1);
}

#[tokio::test]
async fn the_handler_serves_operator_methods_unattributed_and_agent_verbs_to_a_caller() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "handler");
    let store = Arc::new(rsid_core::store_lock::Mutex::new(store));
    assert!(is_operator_method("CreateInitiative"));
    assert!(!is_operator_method("AgentListInitiatives"));
    assert!(is_method("AgentListInitiatives") && is_method("GetInitiative"));
    // A failed token resolution is returned as is.
    let unresolved = handle(
        &store,
        Err(DaemonError::PolicyDenied("unknown_caller".into())),
        &RpcRequest::new("AgentListInitiatives", serde_json::json!({})),
    )
    .await;
    assert!(matches!(unresolved, Err(DaemonError::PolicyDenied(code)) if code == "unknown_caller"));
    let created = handle(
        &store,
        Ok(None),
        &RpcRequest::new(
            "CreateInitiative",
            serde_json::json!({
                "project_id": home, "title": "Strategy", "strategy": "Why",
                "target_date": "2027-03-31", "idempotency_key": "rpc-create"
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(created["initiative"]["target_date"], "2027-03-31");
    assert_eq!(created["initiative"]["status"], "Planned");
    let listed = handle(
        &store,
        Ok(None),
        &RpcRequest::new("ListInitiatives", serde_json::json!({"project_id": home})),
    )
    .await
    .unwrap();
    assert_eq!(listed["initiatives"][0]["initiative"]["title"], "Strategy");
    // An operator method with a token caller, or an agent verb without one.
    let tokened = handle(
        &store,
        Ok(Some(Uuid::new_v4())),
        &RpcRequest::new("ListInitiatives", serde_json::json!({"project_id": home})),
    )
    .await;
    assert!(matches!(tokened, Err(DaemonError::PolicyDenied(_))));
    let unattributed = handle(
        &store,
        Ok(None),
        &RpcRequest::new("AgentListInitiatives", serde_json::json!({})),
    )
    .await;
    assert!(matches!(unattributed, Err(DaemonError::PolicyDenied(_))));
    let invalid = handle(
        &store,
        Ok(None),
        &RpcRequest::new(
            "CreateInitiative",
            serde_json::json!({"title": "no project"}),
        ),
    )
    .await;
    assert_eq!(refusal(invalid), "initiative_invalid_request");
}

fn create_params(home: Uuid, parent: Option<Uuid>) -> CreateInitiativeParams {
    CreateInitiativeParams {
        project_id: home,
        parent_id: parent,
        title: "replayed".into(),
        strategy: "the original strategy".into(),
        owner: InitiativeOwner::ProjectManager,
        target_date: NaiveDate::from_ymd_opt(2026, 12, 31),
        status: InitiativeStatus::Active,
        update_cadence_days: None,
        idempotency_key: "create-replayed".into(),
    }
}

/// #5467: a replay compares the complete normalized create request, stored
/// immutably at creation, never the initiative's current fields.
#[test]
fn create_replay_compares_the_complete_immutable_request() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "replays");
    let root = new(&store, home, "root", None);
    let other_root = new(&store, home, "other root", None);
    let original = create_params(home, Some(root.id));
    let created = create(&store, &original).unwrap();
    assert!(!created.deduplicated);
    let id = created.initiative.id;

    // An explicit default is the same request as the omitted field.
    let explicit = CreateInitiativeParams {
        update_cadence_days: Some(INITIATIVE_DEFAULT_CADENCE_DAYS),
        ..original.clone()
    };
    let replay = create(&store, &explicit).unwrap();
    assert!(replay.deduplicated);
    assert_eq!(replay.initiative.id, id);

    // Changed content in any creation field under the same key is a conflict.
    let changed: Vec<(&str, CreateInitiativeParams)> = vec![
        (
            "title",
            CreateInitiativeParams {
                title: "other".into(),
                ..original.clone()
            },
        ),
        (
            "parent",
            CreateInitiativeParams {
                parent_id: None,
                ..original.clone()
            },
        ),
        (
            "strategy",
            CreateInitiativeParams {
                strategy: "another strategy".into(),
                ..original.clone()
            },
        ),
        (
            "owner",
            CreateInitiativeParams {
                owner: InitiativeOwner::Operator,
                ..original.clone()
            },
        ),
        (
            "cleared date",
            CreateInitiativeParams {
                target_date: None,
                ..original.clone()
            },
        ),
        (
            "date",
            CreateInitiativeParams {
                target_date: NaiveDate::from_ymd_opt(2027, 1, 1),
                ..original.clone()
            },
        ),
        (
            "status",
            CreateInitiativeParams {
                status: InitiativeStatus::Planned,
                ..original.clone()
            },
        ),
        (
            "cadence",
            CreateInitiativeParams {
                update_cadence_days: Some(8),
                ..original.clone()
            },
        ),
    ];
    for (field, request) in changed {
        assert_eq!(
            refusal(create(&store, &request)),
            INITIATIVE_IDEMPOTENCY_CONFLICT,
            "changed {field}"
        );
    }

    // Renaming and re-parenting the initiative leave the original request
    // replayable: the replay returns the initiative as it is now.
    let moved = update(
        &store,
        &UpdateInitiativeParams {
            initiative_id: id,
            expected_row_version: created.initiative.row_version,
            title: Some("renamed".into()),
            parent_id: Some(other_root.id),
            strategy: Some("a later strategy".into()),
            ..UpdateInitiativeParams::default()
        },
    )
    .unwrap();
    let retry = create(&store, &original).unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.initiative, moved);
    assert_eq!(retry.initiative.title, "renamed");
    assert_eq!(retry.initiative.parent_id, Some(other_root.id));
    // A request matching the current fields is not the original request.
    let current = CreateInitiativeParams {
        title: "renamed".into(),
        parent_id: Some(other_root.id),
        strategy: "a later strategy".into(),
        ..original.clone()
    };
    assert_eq!(
        refusal(create(&store, &current)),
        INITIATIVE_IDEMPOTENCY_CONFLICT
    );
    // The fingerprint is immutable.
    assert!(
        store
            .conn
            .execute(
                "UPDATE initiatives SET creation_fingerprint=?2 WHERE id=?1",
                params![id.to_string(), "0".repeat(64)],
            )
            .is_err()
    );
}

/// SQLite VM instructions `work` runs on the store connection.
fn vm_steps<R>(store: &mut Store, work: impl FnOnce(&Store) -> R) -> (R, u64) {
    use std::sync::atomic::{AtomicU64, Ordering};
    let counter = Arc::new(AtomicU64::new(0));
    let handle = Arc::clone(&counter);
    store
        .conn
        .progress_handler(
            1,
            Some(move || {
                handle.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let result = work(store);
    store
        .conn
        .progress_handler(1, None::<fn() -> bool>)
        .unwrap();
    (result, counter.load(Ordering::Relaxed))
}

fn old_update(store: &Store, home: Uuid, initiative: Uuid, index: u32) {
    store
        .conn
        .execute(
            "INSERT INTO initiative_updates(id,project_id,initiative_id,health,body,author_kind,
                author_session_id,idempotency_key,created_at)
             VALUES (?1,?2,?3,'off_track','old','operator',NULL,?1,?4)",
            params![
                Uuid::new_v4().to_string(),
                home.to_string(),
                initiative.to_string(),
                format!("2026-01-01T00:00:00.{index:09}Z"),
            ],
        )
        .unwrap();
}

/// #5466: a fixed list or detail read runs bounded SQLite VM instructions
/// however much unrelated landing history, retained link history and older
/// health updates the store holds, and still counts the related landings.
#[test]
fn a_fixed_read_does_no_more_work_as_unrelated_history_grows() {
    let mut store = Store::open_in_memory().unwrap();
    let home = project(&store, "bounded");
    let elsewhere = project(&store, "elsewhere");
    let root = new(&store, home, "root", None);
    let child = new(&store, home, "child", Some(root.id));
    let sibling = new(&store, home, "sibling", None);
    let foreign = new(&store, elsewhere, "foreign", None);
    let (_, linked) = issue(&store, home, "linked");
    place(&store, linked, Some(child.id));
    queue_entry(
        &store,
        home,
        "published",
        linked,
        "2026-10-28T10:00:00.000000000Z",
    );
    queue_entry(
        &store,
        home,
        "published",
        linked,
        "2026-10-29T10:00:00.000000000Z",
    );
    post(
        &store,
        root.id,
        InitiativeHealth::AtRisk,
        "newest",
        "newest",
    )
    .unwrap();
    post(
        &store,
        sibling.id,
        InitiativeHealth::OnTrack,
        "newest",
        "newest",
    )
    .unwrap();
    let now = Utc::now();
    let detail = |store: &Store| {
        get(
            store,
            &GetInitiativeParams {
                initiative_id: root.id,
                updates_limit: Some(1),
            },
            now,
        )
        .unwrap()
    };
    let (before_detail, _) = vm_steps(&mut store, |store| detail(store));
    let (before_list, _) = vm_steps(&mut store, |store| list(store, home, now).unwrap());
    assert_eq!(before_detail.summary.rollup.landings, 2);
    assert_eq!(before_detail.summary.rollup.issues_total, 1);
    assert_eq!(before_detail.summary.health, Some(InitiativeHealth::AtRisk));

    // Unrelated history: landings naming other Issues, refused entries naming
    // the linked Issue, older updates of the read initiatives, updates of
    // another project's initiative, and unlinked (retained) Issue links of the
    // read initiative.
    let grow = |store: &Store, round: u32| {
        for index in round * 300..(round + 1) * 300 {
            let old = "2026-10-01T00:00:00.000000000Z";
            queue_entry(&store, home, "published", 100_000 + index, old);
            queue_entry(&store, elsewhere, "published", 200_000 + index, old);
            old_update(&store, home, root.id, index);
            old_update(&store, home, sibling.id, index);
            old_update(&store, elsewhere, foreign.id, index);
        }
        for _ in 0..50 {
            queue_entry(
                &store,
                home,
                "refused",
                linked,
                "2026-10-29T11:00:00.000000000Z",
            );
        }
        for index in 0..20 {
            let (_, number) = issue(&store, home, &format!("former {round} {index}"));
            place(&store, number, Some(root.id));
            place(&store, number, None);
        }
    };
    // The first round settles one-time effects (B-tree pages gaining
    // neighbours); doubling the history must add at most a few VM instructions.
    grow(&store, 0);
    let (once_detail, detail_once) = vm_steps(&mut store, |store| detail(store));
    let (once_list, list_once) = vm_steps(&mut store, |store| list(store, home, now).unwrap());
    grow(&store, 1);
    let (twice_detail, detail_twice) = vm_steps(&mut store, |store| detail(store));
    let (twice_list, list_twice) = vm_steps(&mut store, |store| list(store, home, now).unwrap());
    for read in [&once_detail, &twice_detail] {
        assert_eq!(read.summary, before_detail.summary);
        assert_eq!(read.updates, before_detail.updates);
    }
    assert_eq!(once_list, before_list);
    assert_eq!(twice_list, before_list);
    // The observed variation is one instruction. Four allow a little noise but
    // cannot conceal a scan of 300 new rows.
    const STEP_NOISE: u64 = 4;
    assert!(
        detail_twice <= detail_once + STEP_NOISE,
        "detail read work grew with unrelated history: {detail_once} -> {detail_twice}"
    );
    assert!(
        list_twice <= list_once + STEP_NOISE,
        "list read work grew with unrelated history: {list_once} -> {list_twice}"
    );

    // The measure is live: one more related landing is more work.
    queue_entry(
        &store,
        home,
        "published",
        linked,
        "2026-10-29T12:00:00.000000000Z",
    );
    let (grown, grown_steps) = vm_steps(&mut store, |store| detail(store));
    assert_eq!(grown.summary.rollup.landings, 3);
    assert!(grown_steps > detail_twice);
}

/// #5466: every bounded read seeks an index for each table it touches (the
/// bundled SQLite's plan); only the statements' own CTEs are scanned.
#[test]
fn bounded_reads_seek_indexes_and_scan_no_table() {
    let store = Store::open_in_memory().unwrap();
    for (name, sql) in [
        ("PAGE", PAGE),
        ("LATEST_UPDATE", LATEST_UPDATE),
        ("ROLLUP", ROLLUP),
        ("CHILDREN", CHILDREN),
        ("DIRECT_ISSUES", DIRECT_ISSUES),
        ("UPDATES_NEWEST", UPDATES_NEWEST),
        ("ANCESTORS", ANCESTORS),
    ] {
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let count = statement.parameter_count();
        let plan = statement
            .query_map(rusqlite::params_from_iter((0..count).map(|_| "1")), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let scans = plan
            .iter()
            .filter(|step| step.starts_with("SCAN ") || step.contains("AUTOMATIC"))
            .filter(|step| {
                ![
                    "SCAN CONSTANT ROW",
                    "SCAN walk",
                    "SCAN tree",
                    "SCAN linked",
                    "SCAN counted",
                    "SCAN up",
                ]
                .contains(&step.as_str())
            })
            .collect::<Vec<_>>();
        assert!(scans.is_empty(), "{name} scans {scans:?}; plan {plan:?}");
    }
}

/// #5466: a rollup walks at most `INITIATIVE_ROLLUP_INITIATIVES_LIMIT`
/// initiatives and says `truncated` past it.
#[test]
fn a_rollup_past_its_walk_limit_is_truncated() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "wide");
    let root = new(&store, home, "root", None);
    let (_, linked) = issue(&store, home, "linked");
    place(&store, linked, Some(root.id));
    for index in 0..INITIATIVE_ROLLUP_INITIATIVES_LIMIT - 1 {
        new(&store, home, &format!("child {index}"), Some(root.id));
    }
    let read = |store: &Store| {
        get(
            store,
            &GetInitiativeParams {
                initiative_id: root.id,
                updates_limit: None,
            },
            Utc::now(),
        )
        .unwrap()
        .summary
        .rollup
    };
    let full = read(&store);
    assert!(!full.truncated);
    assert_eq!(full.issues_total, 1);
    new(&store, home, "one too many", Some(root.id));
    let cut = read(&store);
    assert!(cut.truncated);
    assert_eq!(cut.issues_total, 1);
}

fn manager_fixture(store: &Store, project: Uuid) -> Uuid {
    use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};
    let mut seat = make_test_session();
    seat.project_id = Some(project);
    seat.session_kind = SessionKind::Task;
    store.insert_session(&seat).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_scopes(project_id,manager_session_id,epic_ids_json,row_version,updated_at,scope_mode,group_ids_json)
             VALUES(?1,?2,'[]',1,'2026-11-01T12:00:00.000000000Z','project','[]')",
            params![project.to_string(), seat.id.to_string()],
        )
        .unwrap();
    let policy = ManagerPolicyV2 {
        capabilities: vec![ManagerCapabilityV2::IssueCoordinate],
        ..ManagerPolicyV2::default()
    };
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_v2_policies(project_id,manager_session_id,scope_version,row_version,policy_json,updated_at)
             VALUES(?1,?2,1,1,?3,'2026-11-01T12:00:00.000000000Z')",
            params![
                project.to_string(),
                seat.id.to_string(),
                serde_json::to_string(&policy).unwrap()
            ],
        )
        .unwrap();
    seat.id
}

fn agent_create_request(project: Option<Uuid>, title: &str) -> AgentCreateInitiativeRequestV1 {
    AgentCreateInitiativeRequestV1 {
        project_id: project,
        parent_initiative_id: None,
        title: title.into(),
        strategy: format!("Why {title}"),
        target_date: None,
        status: InitiativeStatus::Active,
        update_cadence_days: None,
        idempotency_key: format!("agent-create-{title}"),
    }
}

fn initiative_count(store: &Store) -> i64 {
    store
        .conn
        .query_row("SELECT COUNT(*) FROM initiatives", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn the_appointed_manager_creates_an_initiative_and_the_record_names_the_deciding_session() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "manager creates");
    let manager = manager_fixture(&store, home);

    let created = agent_create(&store, manager, &agent_create_request(None, "growth")).unwrap();
    assert!(!created.deduplicated);
    assert_eq!(created.initiative.project_id, home);
    assert_eq!(created.initiative.owner, InitiativeOwner::ProjectManager);
    assert_eq!(created.initiative.status, InitiativeStatus::Active);
    assert_eq!(created.created_by_session_id, Some(manager));
    assert_eq!(
        creator(&store, created.initiative.id).unwrap(),
        Some(manager)
    );
    let stored = store
        .initiative_provenance(created.initiative.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.session_id, manager);

    let named = agent_create(&store, manager, &agent_create_request(Some(home), "named")).unwrap();
    assert_eq!(named.initiative.project_id, home);
    let child = agent_create(
        &store,
        manager,
        &AgentCreateInitiativeRequestV1 {
            parent_initiative_id: Some(created.initiative.id),
            ..agent_create_request(None, "child")
        },
    )
    .unwrap();
    assert_eq!(child.initiative.parent_id, Some(created.initiative.id));

    let replay = agent_create(&store, manager, &agent_create_request(None, "growth")).unwrap();
    assert!(replay.deduplicated);
    assert_eq!(replay.initiative.id, created.initiative.id);
    assert_eq!(replay.created_by_session_id, Some(manager));
    assert_eq!(initiative_count(&store), 3);

    let operator = new(&store, home, "operator made", None);
    assert_eq!(creator(&store, operator.id).unwrap(), None);
}

#[test]
fn a_worker_an_epic_lead_and_another_projects_manager_cannot_create_an_initiative() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "home");
    let other = project(&store, "other");
    let _home_manager = manager_fixture(&store, home);
    let other_manager = manager_fixture(&store, other);
    let lead = lead_fixture(&store, home);
    let mut worker = make_test_session();
    worker.project_id = Some(home);
    worker.session_kind = SessionKind::Task;
    store.insert_session(&worker).unwrap();

    for caller in [worker.id, lead] {
        let refused = agent_create(&store, caller, &agent_create_request(None, "denied"));
        assert_eq!(refusal(refused), INITIATIVE_CREATE_MANAGER_ONLY);
        let named = agent_create(&store, caller, &agent_create_request(Some(home), "denied"));
        assert_eq!(refusal(named), INITIATIVE_CREATE_MANAGER_ONLY);
    }
    let foreign = agent_create(
        &store,
        other_manager,
        &agent_create_request(Some(home), "foreign"),
    );
    assert_eq!(refusal(foreign), INITIATIVE_CREATE_OWN_PROJECT_ONLY);
    let unknown = agent_create(&store, Uuid::new_v4(), &agent_create_request(None, "ghost"));
    assert_eq!(refusal(unknown), INITIATIVE_CREATE_MANAGER_ONLY);
    assert_eq!(initiative_count(&store), 0);

    let own = agent_create(&store, other_manager, &agent_create_request(None, "own")).unwrap();
    assert_eq!(own.initiative.project_id, other);
}

#[tokio::test]
async fn the_handler_serves_agent_create_initiative_to_the_manager_only() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "handler create");
    let manager = manager_fixture(&store, home);
    let store = Arc::new(rsid_core::store_lock::Mutex::new(store));
    assert!(is_method("AgentCreateInitiative") && !is_operator_method("AgentCreateInitiative"));
    let request = RpcRequest::new(
        "AgentCreateInitiative",
        serde_json::json!({"title": "Strategy", "idempotency_key": "handler-create"}),
    );
    let created = handle(&store, Ok(Some(manager)), &request).await.unwrap();
    assert_eq!(created["initiative"]["owner"], "project_manager");
    assert_eq!(created["created_by_session_id"], manager.to_string());
    let unattributed = handle(&store, Ok(None), &request).await;
    assert!(matches!(unattributed, Err(DaemonError::PolicyDenied(_))));
    let stranger = handle(&store, Ok(Some(Uuid::new_v4())), &request).await;
    assert_eq!(refusal(stranger), INITIATIVE_CREATE_MANAGER_ONLY);
}
