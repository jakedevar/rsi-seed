use super::*;
use crate::store::manager_coordinator::tests::fixture;
use rsi_common::harness_manager_v2::ManagerPolicyV2;
use rsi_common::types::{Recurrence, ScheduledJob, WakeMode};

fn at(stamp: &str) -> DateTime<Utc> {
    stamp.parse().unwrap()
}

fn pass(store: &Store, project: Uuid) -> Vec<Uuid> {
    ensure(store, project, at("2030-01-01T00:00:00Z")).unwrap()
}

fn seeded() -> (Store, Uuid, Uuid, Vec<Uuid>) {
    let store = Store::open_in_memory().unwrap();
    let (config, _lead) = fixture(&store, ManagerPolicyV2::default());
    let armed = pass(&store, config.project_id);
    (store, config.project_id, config.manager_session_id, armed)
}

fn job(store: &Store, id: Uuid) -> ScheduledJob {
    store.get_scheduled_job(&id).unwrap().expect("chore row")
}

fn chore_count(store: &Store) -> usize {
    let jobs = store.list_scheduled_jobs().unwrap();
    jobs.iter()
        .filter(|job| job.name.starts_with("chore:"))
        .count()
}

#[test]
fn the_three_chores_are_weekly_resume_wakes_that_report_to_standing_issues_8643() {
    let (store, project, seat, armed) = seeded();
    assert_eq!(armed.len(), MANAGER_CHORES.len());
    for (id, chore) in armed.iter().zip(&MANAGER_CHORES) {
        let job = job(&store, *id);
        assert_eq!(job.name, chore.name);
        assert!(job.enabled);
        assert_eq!(job.wake_mode, WakeMode::Resume);
        assert_eq!(job.wake_session_id, Some(seat));
        assert_eq!(job.project_id, Some(project));
        assert_eq!(
            job.schedule.recurrence,
            Recurrence::EverySeconds(WEEK_SECS as u64)
        );
        let issue = store
            .get_issue(Uuid::new_v5(&project, chore.name.as_bytes()))
            .unwrap()
            .expect("standing Issue");
        assert_eq!(issue.title, chore.issue_title);
        assert!(issue.labels.contains(&"standing".to_string()));
        assert!(issue.labels.contains(&"dispatch:manual".to_string()));
        assert!(
            job.message
                .contains(&format!("handoff on Issue #{}", issue.display_number)),
            "{}",
            job.message
        );
    }
    assert!(pass(&store, project).is_empty(), "seeded once");
}

#[test]
fn a_chore_is_not_a_pending_continuation_of_its_seat_8643() {
    let (store, _project, seat, _armed) = seeded();
    assert!(!store.session_has_enabled_resume_wake(seat).unwrap());
}

#[test]
fn a_cancelled_or_deleted_chore_stays_off_8643() {
    let (store, project, seat, armed) = seeded();
    store
        .cancel_owned_scheduled_jobs(seat, None, Some(MANAGER_CHORES[0].name))
        .unwrap();
    store.delete_scheduled_job(&armed[1]).unwrap();
    store
        .retention_sweep(at("2099-01-01T00:00:00Z"), 200, 10)
        .unwrap();
    assert!(pass(&store, project).is_empty());
    assert!(!job(&store, armed[0]).enabled);
    assert!(store.get_scheduled_job(&armed[1]).unwrap().is_none());
    assert!(job(&store, armed[2]).enabled);
}

#[test]
fn a_chore_the_daemon_dropped_is_armed_again_8643() {
    let (store, project, seat, armed) = seeded();
    store
        .disable_scheduled_job_with_reason(armed[0], "wake_recoverable")
        .unwrap();
    assert_eq!(pass(&store, project), vec![armed[0]]);
    let job = job(&store, armed[0]);
    assert!(job.enabled);
    assert_eq!(job.wake_session_id, Some(seat));
    assert_eq!(job.next_fire_at, at("2030-01-01T01:00:00Z"));
}

#[test]
fn only_the_rsi_project_manager_gets_the_weekly_chores_8643() {
    let checkout = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let (config, _lead) = fixture(&store, ManagerPolicyV2::default());
    store
        .conn
        .execute(
            "UPDATE projects SET path=?2 WHERE id=?1",
            [
                config.project_id.to_string(),
                checkout.path().to_string_lossy().into_owned(),
            ],
        )
        .unwrap();

    ensure_for_harness_project(&store, Some(elsewhere.path()));
    assert_eq!(chore_count(&store), 0);
    ensure_for_harness_project(&store, Some(checkout.path()));

    assert_eq!(chore_count(&store), 3);
}

#[test]
fn a_project_without_a_manager_gets_no_chores_8643() {
    let store = Store::open_in_memory().unwrap();
    assert!(pass(&store, Uuid::new_v4()).is_empty());
    assert_eq!(chore_count(&store), 0);
}
