//! #7304 (work-Mac report rsi#247): a manager seat's own `when` wakes
//! (`health_anomaly`, `todo_closed`) are retained until they fire, are
//! cancelled or are retired with a reason that `AgentListWakes
//! include_disabled` shows. Before the fix the maintenance sweep disabled a
//! predicate wake left on a rotated hop with no reason, and retention deleted
//! the disabled row 15 minutes later, so the seat found no trace of it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::Store;
use super::manager_obligations::test_support as ob;
use rsi_common::agent_wake_list::AgentWakeV1;
use rsi_common::health_anomaly::HealthAnomalySpec;
use rsi_common::types::SessionStatus;
use rsi_common::wake_predicate::WakePredicate;
use uuid::Uuid;

fn seat(store: &Store, status: SessionStatus, continued_from: Option<Uuid>) -> Uuid {
    let mut row =
        crate::test_support::test_session(Uuid::new_v4(), std::path::PathBuf::from("/tmp/i7304"));
    row.status = status;
    row.continued_from = continued_from;
    store.insert_session(&row).unwrap();
    row.id
}

fn health() -> WakePredicate {
    WakePredicate {
        health_anomaly: Some(HealthAnomalySpec {
            ignore: vec!["hub_disk_high:hub".into()],
            ..HealthAnomalySpec::default()
        }),
        ..WakePredicate::default()
    }
}

fn todo() -> WakePredicate {
    WakePredicate {
        todo_closed: Some(Uuid::new_v4()),
        ..WakePredicate::default()
    }
}

/// Arm a named `when` wake for `owner` the way the store records one.
fn arm(store: &Store, owner: Uuid, name: &str, predicate: WakePredicate) -> Uuid {
    let row = ob::wake_row(owner, "resume", name, None, None);
    store.insert_scheduled_job(&row).unwrap();
    store
        .set_wake_when_state_for_test(row.id, &ob::state(predicate))
        .unwrap();
    row.id
}

fn view(store: &Store, owner: Uuid, id: Uuid) -> AgentWakeV1 {
    let views = store.list_owned_wake_views(owner, true, 64).unwrap();
    views
        .iter()
        .find(|wake| wake.job_id == id)
        .cloned()
        .unwrap_or_else(|| panic!("wake {id} listed for {owner}: {views:?}"))
}

/// One daemon maintenance round between turns: the superseded-wake sweep and
/// a retention pass an hour later.
fn maintenance(store: &Store) {
    store.sweep_superseded_resume_wakes().unwrap();
    // Retention compares against the live updated_at stamp the store wrote.
    let later = chrono::Utc::now() + chrono::Duration::hours(1); // test-host-dependencies: allow retention is relative to the store's live stamps
    store.retention_sweep(later, 64, 8).unwrap(); // test-host-dependencies: allow relative to live stamps
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn seat_when_wakes_survive_turn_ends_and_maintenance_7304() {
    let store = Store::open_in_memory().unwrap();
    let pm = seat(&store, SessionStatus::Running, None);
    let health_wake = arm(&store, pm, "seat-health", health());
    let todo_wake = arm(&store, pm, "seat-todo", todo());

    for _ in 0..3 {
        store
            .update_session_status(pm, SessionStatus::Completed)
            .unwrap();
        maintenance(&store);
        store
            .update_session_status(pm, SessionStatus::Running)
            .unwrap();
    }

    for id in [health_wake, todo_wake] {
        let wake = view(&store, pm, id);
        assert_eq!((wake.mode.as_str(), wake.enabled), ("when", true));
    }
    let kept = view(&store, pm, health_wake).when.unwrap().health_anomaly;
    assert_eq!(kept.unwrap().ignore, vec!["hub_disk_high:hub".to_string()]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_name_replacement_records_its_reason_and_outlives_short_retention_7304() {
    let store = Store::open_in_memory().unwrap();
    let pm = seat(&store, SessionStatus::Running, None);
    let first = arm(&store, pm, "seat-health", health());

    let again = ob::wake_row(pm, "resume", "seat-health", None, None);
    let replaced = store
        .insert_wake_when(&again, &ob::state(health()), true)
        .unwrap();
    assert_eq!(replaced, vec![first]);
    maintenance(&store);

    let old = view(&store, pm, first);
    assert!(!old.enabled);
    assert_eq!(
        old.disabled_reason.as_deref(),
        Some(format!("replaced_by_name:{}", again.id).as_str())
    );
    assert!(view(&store, pm, again.id).enabled);

    // History is bounded: a day later retention may prune it.
    let next_day = chrono::Utc::now() + chrono::Duration::hours(25); // test-host-dependencies: allow retention is relative to the store's live stamps
    store.retention_sweep(next_day, 64, 8).unwrap(); // test-host-dependencies: allow relative to live stamps
    assert!(store.get_scheduled_job(&first).unwrap().is_none());
}

/// A rotation whose seat transfer did not run (the silent path): the sweep
/// carries the hop's predicate waits to the lineage tip instead of disabling
/// them, the old hop's history names the new owner, and a plain resume wake
/// it retires carries its reason.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_rotation_the_seat_transfer_missed_carries_when_wakes_to_the_tip_7304() {
    let store = Store::open_in_memory().unwrap();
    let pm = seat(&store, SessionStatus::Running, None);
    let health_wake = arm(&store, pm, "seat-health", health());
    let todo_wake = arm(&store, pm, "seat-todo", todo());
    let resume = ob::wake_row(pm, "resume", "check-in", None, None);
    store.insert_scheduled_job(&resume).unwrap();

    let successor = seat(&store, SessionStatus::Running, Some(pm));
    store
        .update_session_status(pm, SessionStatus::Archived)
        .unwrap();
    let retired = store.sweep_superseded_resume_wakes().unwrap();
    assert_eq!(retired, vec![resume.id]);
    // Read before retention: a plain resume wake keeps the 15-minute grace.
    assert_eq!(
        view(&store, pm, resume.id).disabled_reason.as_deref(),
        Some("superseded_sweep:target_archived")
    );
    maintenance(&store);

    for id in [health_wake, todo_wake] {
        let carried = view(&store, successor, id);
        assert_eq!((carried.mode.as_str(), carried.enabled), ("when", true));
        let history = view(&store, pm, id);
        assert!(!history.enabled);
        assert_eq!(
            history.disabled_reason.as_deref(),
            Some(format!("transferred_to:{successor}").as_str())
        );
    }
}

/// A seat succession's obligation transfer: the successor lists both wakes and
/// the displaced seat's history names it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_seat_transfer_leaves_a_transferred_to_record_7304() {
    let store = Store::open_in_memory().unwrap();
    let pm = seat(&store, SessionStatus::Running, None);
    let successor = seat(&store, SessionStatus::Running, None);
    let health_wake = arm(&store, pm, "seat-health", health());
    let todo_wake = arm(&store, pm, "seat-todo", todo());

    ob::transfer(&store, pm, successor);
    maintenance(&store);

    for id in [health_wake, todo_wake] {
        assert!(view(&store, successor, id).enabled);
        assert_eq!(
            view(&store, pm, id).disabled_reason.as_deref(),
            Some(format!("transferred_to:{successor}").as_str())
        );
    }
    let live = store.list_owned_wake_views(pm, false, 64).unwrap();
    assert!(live.is_empty(), "{live:?}");
}

/// Archive a session the way every archive path does (#7384): the Archived
/// row and `cancel_queued_recovery_for_archive_on` in one transaction. All
/// seven archive callers settle the session's wakes through that function.
fn archive(store: &Store, id: Uuid) {
    let tx =
        rusqlite::Transaction::new_unchecked(&store.conn, rusqlite::TransactionBehavior::Immediate)
            .unwrap();
    store
        .update_session_status(id, SessionStatus::Archived)
        .unwrap();
    Store::cancel_queued_recovery_for_archive_on(&tx, id).unwrap();
    tx.commit().unwrap();
}

/// #7384: archiving a superseded hop before the sweep runs carries its
/// predicate waits to the live tip with the predicate verbatim, and disables
/// its plain resume wake with the archive's reason.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn archiving_a_superseded_hop_carries_its_when_wakes_to_the_tip_7384() {
    let store = Store::open_in_memory().unwrap();
    let pm = seat(&store, SessionStatus::Failed, None);
    let health_wake = arm(&store, pm, "seat-health", health());
    let todo_predicate = todo();
    let todo_wake = arm(&store, pm, "seat-todo", todo_predicate.clone());
    let resume = ob::wake_row(pm, "resume", "check-in", None, None);
    store.insert_scheduled_job(&resume).unwrap();
    let successor = seat(&store, SessionStatus::Running, Some(pm));

    archive(&store, pm);

    let carried = view(&store, successor, health_wake);
    assert_eq!((carried.mode.as_str(), carried.enabled), ("when", true));
    assert_eq!(
        carried.when.unwrap().health_anomaly.unwrap().ignore,
        vec!["hub_disk_high:hub".to_string()]
    );
    let carried = view(&store, successor, todo_wake);
    assert!(carried.enabled);
    assert_eq!(
        carried.when.unwrap().todo_closed,
        todo_predicate.todo_closed
    );
    for id in [health_wake, todo_wake] {
        assert_eq!(
            view(&store, pm, id).disabled_reason.as_deref(),
            Some(format!("transferred_to:{successor}").as_str())
        );
    }
    let plain = view(&store, pm, resume.id);
    assert!(!plain.enabled);
    assert_eq!(plain.disabled_reason.as_deref(), Some("session_archived"));
    // A later maintenance round keeps the carried waits live on the tip.
    maintenance(&store);
    assert!(view(&store, successor, health_wake).enabled);
}

/// A multi-hop lineage: the wait goes to the live end, past an archived hop.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn an_archived_hop_carries_when_wakes_to_the_end_of_a_long_lineage_7384() {
    let store = Store::open_in_memory().unwrap();
    let first = seat(&store, SessionStatus::Completed, None);
    let wake = arm(&store, first, "seat-health", health());
    let middle = seat(&store, SessionStatus::Archived, Some(first));
    let tip = seat(&store, SessionStatus::Running, Some(middle));

    archive(&store, first);

    let carried = view(&store, tip, wake);
    assert!(carried.enabled);
    assert_eq!(
        carried.when.unwrap().health_anomaly.unwrap().ignore,
        vec!["hub_disk_high:hub".to_string()]
    );
}

/// No live tip (an unrotated session, or a successor in another project):
/// the wait is disabled with the archive's reason, never moved off its seat.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn an_archived_session_without_a_live_tip_disables_its_when_wakes_with_a_reason_7384() {
    let store = Store::open_in_memory().unwrap();
    let alone = seat(&store, SessionStatus::Completed, None);
    let lone_wake = arm(&store, alone, "seat-health", health());
    archive(&store, alone);
    let lone = view(&store, alone, lone_wake);
    assert!(!lone.enabled);
    assert_eq!(lone.disabled_reason.as_deref(), Some("session_archived"));

    let hop = seat(&store, SessionStatus::Completed, None);
    let hop_wake = arm(&store, hop, "seat-todo", todo());
    let foreign = seat(&store, SessionStatus::Running, Some(hop));
    store
        .conn
        .execute(
            "UPDATE sessions SET project_id=NULL WHERE id=?1",
            [foreign.to_string()],
        )
        .unwrap();
    archive(&store, hop);
    let kept = view(&store, hop, hop_wake);
    assert!(!kept.enabled);
    assert_eq!(kept.disabled_reason.as_deref(), Some("session_archived"));
    assert!(
        store
            .list_owned_wake_views(foreign, true, 64)
            .unwrap()
            .is_empty()
    );
}

/// A Starting tip may still fail: the wait stays on the archived hop until
/// the tip is live, then the sweep carries it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn an_archived_hop_defers_its_when_wakes_while_the_tip_is_starting_7384() {
    let store = Store::open_in_memory().unwrap();
    let hop = seat(&store, SessionStatus::Completed, None);
    let wake = arm(&store, hop, "seat-health", health());
    let tip = seat(&store, SessionStatus::Starting, Some(hop));

    archive(&store, hop);
    assert!(view(&store, hop, wake).enabled);

    store
        .update_session_status(tip, SessionStatus::Running)
        .unwrap();
    store.sweep_superseded_resume_wakes().unwrap();
    assert!(view(&store, tip, wake).enabled);
}

/// #7383: a disabled row whose schedule_json is not JSON neither aborts the
/// retention batch nor stops pruning of the rows after it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn retention_prunes_past_a_disabled_row_with_malformed_schedule_json_7383() {
    let store = Store::open_in_memory().unwrap();
    let owner = seat(&store, SessionStatus::Running, None);
    let mut ids = Vec::new();
    for n in 1..=3_u128 {
        let mut row = ob::wake_row(owner, "resume", &format!("old-{n}"), None, None);
        row.id = Uuid::from_u128(n);
        row.enabled = false;
        store.insert_scheduled_job(&row).unwrap();
        ids.push(row.id);
    }
    store
        .conn
        .execute(
            "UPDATE scheduled_jobs SET schedule_json='not json' WHERE id=?1",
            [ids[0].to_string()],
        )
        .unwrap();

    let later = chrono::Utc::now() + chrono::Duration::hours(1); // test-host-dependencies: allow retention is relative to the store's live stamps
    store.retention_sweep(later, 1, 8).unwrap(); // test-host-dependencies: allow relative to live stamps
    for id in &ids[1..] {
        assert!(
            store.get_scheduled_job(id).unwrap().is_none(),
            "{id} pruned"
        );
    }
}
