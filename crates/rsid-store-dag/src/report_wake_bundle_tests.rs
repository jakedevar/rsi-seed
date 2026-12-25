use super::*;
use crate::Store;
use chrono::{DateTime, TimeDelta, Utc};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, SessionStatus, WakeMode};
use uuid::Uuid;

fn at(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_767_225_600, 0).expect("2026-01-01T00:00:00Z")
        + TimeDelta::seconds(second)
}

fn seated() -> (Store, Uuid) {
    let store = Store::open_in_memory().expect("store");
    let mut seat = rsid_store::test_support::make_test_session();
    seat.id = Uuid::new_v4();
    seat.status = SessionStatus::Running;
    store.insert_session(&seat).unwrap();
    (store, seat.id)
}

fn report(
    store: &Store,
    project: Option<Uuid>,
    target_ref: &str,
    target: Uuid,
    second: i64,
) -> Uuid {
    rsid_store::test_support::seed_tier_mail_wake(
        store,
        project,
        target_ref,
        target,
        Uuid::new_v4(),
        &format!("project:{}", Uuid::new_v4()),
        &format!("Report {second}\nOperator: none"),
        "report",
        "up",
        at(second),
    )
}

fn sibling_ids(store: &Store, lead: &ScheduledJob, busy_slot: DateTime<Utc>) -> Vec<Uuid> {
    store
        .report_wake_siblings(lead, at(10), busy_slot)
        .expect("siblings")
        .into_iter()
        .map(|job| job.id)
        .collect()
}

fn job(store: &Store, id: Uuid) -> ScheduledJob {
    store.get_scheduled_job(&id).unwrap().expect("the wake row")
}

#[test]
fn only_due_queued_reports_to_the_same_recipient_are_siblings_8743() {
    let (store, target) = seated();
    let recipient = format!("portfolio:{}", Uuid::new_v4());
    let lead = report(&store, None, &recipient, target, 1);
    let plain = report(&store, None, &recipient, target, 2);
    // #8743: a portfolio seat hears from several projects in one turn.
    let other_project = report(&store, Some(Uuid::new_v4()), &recipient, target, 3);
    let elsewhere = report(
        &store,
        None,
        &format!("portfolio:{}", Uuid::new_v4()),
        target,
        4,
    );
    rsid_store::test_support::seed_tier_mail_wake(
        &store,
        None,
        &recipient,
        target,
        Uuid::new_v4(),
        &format!("portfolio:{}", Uuid::new_v4()),
        "Ruling from above",
        "ruling",
        "down",
        at(5),
    );
    rsid_store::test_support::seed_tier_mail_wake(
        &store,
        None,
        &recipient,
        target,
        Uuid::new_v4(),
        &format!("project:{}", Uuid::new_v4()),
        "Down mail",
        "message",
        "down",
        at(6),
    );
    let deferred = report(&store, None, &recipient, target, 7);
    store.defer_wake_when(deferred, at(3000)).unwrap();
    let busy = report(&store, None, &recipient, target, 8);
    store
        .start_busy_wake_hold(&job(&store, busy), at(8))
        .unwrap();
    store.defer_wake_when(busy, at(35)).unwrap();

    let lead_job = job(&store, lead);
    let siblings = sibling_ids(&store, &lead_job, at(40));
    assert_eq!(siblings, vec![plain, other_project, busy]);
    assert_eq!(
        sibling_ids(&store, &lead_job, at(30)),
        vec![plain, other_project]
    );
    assert!(
        !siblings.contains(&elsewhere),
        "another recipient stays out"
    );
}

#[test]
fn a_claimed_report_or_a_non_report_lead_gathers_nothing_8743() {
    let (store, target) = seated();
    let recipient = format!("portfolio:{}", Uuid::new_v4());
    let lead = report(&store, None, &recipient, target, 1);
    let claimed = report(&store, None, &recipient, target, 2);
    store
        .conn
        .execute(
            "UPDATE manager_tier_messages SET state='claimed' WHERE id=?1",
            [claimed.to_string()],
        )
        .unwrap();

    assert!(sibling_ids(&store, &job(&store, lead), at(40)).is_empty());

    let plain = ScheduledJob {
        id: Uuid::new_v4(),
        name: "check".into(),
        message: "check the board".into(),
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: at(1),
        },
        last_fired_at: None,
        next_fire_at: at(1),
        enabled: true,
        working_dir: None,
        provider: None,
        model: None,
        project_id: None,
        created_at: at(1),
        updated_at: at(1),
        wake_mode: WakeMode::Resume,
        wake_session_id: Some(target),
    };
    store.insert_scheduled_job(&plain).unwrap();
    assert!(sibling_ids(&store, &plain, at(40)).is_empty());
}
