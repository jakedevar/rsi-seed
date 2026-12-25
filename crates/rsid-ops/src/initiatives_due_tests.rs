//! #5437 tests: the overdue manager-owned initiatives the wake condition reads.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{CANDIDATES, NEWEST, overdue_manager_updates};
use crate::initiatives::{create, post_update};
use crate::store::Store;
use chrono::{DateTime, Duration, Utc};
use rsi_common::initiatives::{
    CreateInitiativeParams, Initiative, InitiativeAuthor, InitiativeHealth, InitiativeOwner,
    InitiativeStatus, PostInitiativeUpdateParams,
};
use rsi_common::types::Project;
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

fn initiative(
    store: &Store,
    project: Uuid,
    title: &str,
    owner: InitiativeOwner,
    status: InitiativeStatus,
    cadence: Option<u32>,
) -> Initiative {
    create(
        store,
        &CreateInitiativeParams {
            project_id: project,
            parent_id: None,
            title: title.into(),
            strategy: format!("Why {title}"),
            owner,
            target_date: None,
            status,
            update_cadence_days: cadence,
            idempotency_key: format!("create-{title}"),
        },
    )
    .unwrap()
    .initiative
}

fn post(store: &Store, initiative: Uuid, health: InitiativeHealth, key: &str) -> DateTime<Utc> {
    post_update(
        store,
        &PostInitiativeUpdateParams {
            initiative_id: initiative,
            health,
            body: "landed work and scorecard".into(),
            idempotency_key: key.into(),
        },
        InitiativeAuthor::Operator,
    )
    .unwrap()
    .update
    .created_at
}

#[test]
fn an_overdue_manager_update_appears_and_clears_when_the_update_is_posted() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "due");
    let owned = initiative(
        &store,
        home,
        "owned",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Active,
        None,
    );
    let now = owned.created_at;
    let due = |at| overdue_manager_updates(&store, home, at).unwrap();

    assert!(due(now).is_empty(), "inside the weekly cadence");
    let late = due(now + Duration::days(8));
    assert_eq!(late.len(), 1);
    assert_eq!(late[0].id, owned.id);
    assert_eq!(late[0].last_update_at, None);
    assert_eq!(late[0].health, None);
    assert_eq!(late[0].due_at, owned.created_at + Duration::days(7));

    // A posted update restarts the cadence and clears the flag.
    let posted = post(&store, owned.id, InitiativeHealth::AtRisk, "w1");
    assert!(due(posted).is_empty());
    assert!(
        due(posted + Duration::days(6)).is_empty(),
        "inside the new cadence"
    );
    // It is overdue again a cadence after that update, and says what it last was.
    let again = due(posted + Duration::days(8));
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].health.as_deref(), Some("at_risk"));
    assert!(again[0].last_update_at.is_some());
}

#[test]
fn only_the_managers_open_initiatives_of_the_project_owe_an_update() {
    let store = Store::open_in_memory().unwrap();
    let home = project(&store, "scope");
    let elsewhere = project(&store, "elsewhere");
    let planned = initiative(
        &store,
        home,
        "planned",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Planned,
        Some(1),
    );
    let weekly = initiative(
        &store,
        home,
        "weekly",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Active,
        None,
    );
    initiative(
        &store,
        home,
        "operators",
        InitiativeOwner::Operator,
        InitiativeStatus::Active,
        Some(1),
    );
    initiative(
        &store,
        home,
        "done",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Completed,
        Some(1),
    );
    initiative(
        &store,
        home,
        "dropped",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Cancelled,
        Some(1),
    );
    initiative(
        &store,
        elsewhere,
        "other",
        InitiativeOwner::ProjectManager,
        InitiativeStatus::Active,
        Some(1),
    );
    let at = weekly.created_at + Duration::days(8);
    let ids: Vec<_> = overdue_manager_updates(&store, home, at)
        .unwrap()
        .into_iter()
        .map(|due| due.id)
        .collect();
    // The one-day cadence went overdue seven days before the weekly one.
    assert_eq!(ids, vec![planned.id, weekly.id]);
}

#[test]
fn the_reads_seek_indexes_and_scan_no_table() {
    let store = Store::open_in_memory().unwrap();
    for (name, sql) in [("CANDIDATES", CANDIDATES), ("NEWEST", NEWEST)] {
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
            .collect::<Vec<_>>();
        assert!(scans.is_empty(), "{name} scans {scans:?}; plan {plan:?}");
    }
}
