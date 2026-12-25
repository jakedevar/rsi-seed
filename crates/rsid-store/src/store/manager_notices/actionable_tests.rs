//! #4528 (kaizen batch B5): the one actionability rule and the bounded
//! delivered-but-unread latch (#4553) of the manager notice transport.

use super::*;
use crate::store::manager_coordinator::tests::fixture;

fn policy() -> ManagerPolicyV2 {
    ManagerPolicyV2 {
        capabilities: vec![ManagerCapabilityV2::WorkPlan],
        ..Default::default()
    }
}

/// A project-wide event notice on the manager's transport; returns its job.
fn event_notice(
    store: &Store,
    config: &HarnessManagerConfigV1,
    lead: &Session,
    kind: &str,
    subject: &str,
    state: &Value,
) -> Uuid {
    store
        .insert_manager_notice(
            config,
            lead.parent_id.unwrap(),
            true,
            kind,
            subject,
            "1",
            None,
            state,
            true,
        )
        .unwrap()
        .unwrap()
}

/// Mark the next tranche delivered the way a watch fire does.
fn deliver(store: &Store, job: Uuid) {
    let (_, capture) = store.capture_watch_fire(job).unwrap().unwrap();
    let at = Utc::now();
    assert!(
        store
            .settle_watch_fire(&capture, job, Some(&at), Some(&at), true)
            .unwrap()
    );
}

/// A notice stamped `actionable: false` is routine whatever its kind; `true`
/// or a missing field keeps the kind's own rule (here: wake-worthy).
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn actionable_false_is_routine_and_true_or_absent_keeps_the_kind_rule_4528() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = fixture(&store, policy());
    store
        .manager_inbox(config.manager_session_id, &Default::default())
        .unwrap();
    let quiet = event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "disk_floor_hold:quiet",
        &json!({"record_kind":"disk_floor_hold",NOTICE_ACTIONABLE_FIELD:false,
                NOTICE_ROUTINE_REASON_FIELD:"reservations explain the hold"}),
    );
    assert_eq!(store.manager_notice_undelivered_count(quiet).unwrap(), 1);
    assert_eq!(
        store.manager_notice_undelivered_wake_count(quiet).unwrap(),
        0
    );
    assert_eq!(
        store.manager_notice_first_wake_pending(quiet).unwrap(),
        None
    );
    assert_eq!(
        store.manager_watch_delivery_state(quiet).unwrap(),
        Some(false)
    );

    for (subject, state) in [
        (
            "disk_floor_hold:loud",
            json!({"record_kind":"disk_floor_hold",NOTICE_ACTIONABLE_FIELD:true}),
        ),
        (
            "disk_floor_hold:legacy",
            json!({"record_kind":"disk_floor_hold"}),
        ),
    ] {
        assert_eq!(
            event_notice(&store, &config, &lead, "ledger_change", subject, &state),
            quiet
        );
    }
    assert_eq!(
        store.manager_notice_undelivered_wake_count(quiet).unwrap(),
        2
    );
    // The one wake names every pending subject, the routine one included.
    assert_eq!(
        store.manager_notice_first_wake_pending(quiet).unwrap(),
        Some(3)
    );
}

/// #4553: a delivered notice the recipient never retrieved holds later
/// subjects only inside the re-wake window. Past it, a blocked action result
/// (or any wake-worthy subject) owes its own wake, and that wake renews the
/// latch, so an ignored inbox costs at most one wake per window.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn an_unread_delivery_holds_later_wakes_only_inside_the_rewake_window_4553() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = fixture(&store, policy());
    store
        .manager_inbox(config.manager_session_id, &Default::default())
        .unwrap();
    let job = event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "issue_worker_result:first",
        &json!({"record_kind":"issue_worker_result"}),
    );
    assert_eq!(
        store.manager_notice_first_wake_pending(job).unwrap(),
        Some(1)
    );
    deliver(&store, job);
    assert_eq!(store.manager_notice_undelivered_count(job).unwrap(), 0);

    // The recipient's turn has not read the inbox; a blocked launch arrives.
    assert_eq!(
        event_notice(
            &store,
            &config,
            &lead,
            "action_result",
            &Uuid::new_v4().to_string(),
            &json!({"state":"blocked"}),
        ),
        job
    );
    assert_eq!(store.manager_notice_undelivered_wake_count(job).unwrap(), 1);
    assert_eq!(
        store.manager_notice_first_wake_pending(job).unwrap(),
        None,
        "a fresh delivery coalesces the new subject into the open turn"
    );

    // The woken turn ended long ago without an inbox read: the window has
    // passed. (Lifecycle columns are forward-only, so move the clock rather
    // than age `delivered_at`.)
    let later = Utc::now() + chrono::Duration::seconds(MANAGER_NOTICE_REWAKE_SECS + 5);
    assert_eq!(
        store
            .manager_notice_first_wake_pending_at(job, later)
            .unwrap(),
        Some(1),
        "the blocked result wakes the recipient again"
    );
    let inside = Utc::now() + chrono::Duration::seconds(MANAGER_NOTICE_REWAKE_SECS - 30);
    assert_eq!(
        store
            .manager_notice_first_wake_pending_at(job, inside)
            .unwrap(),
        None,
        "still inside the window"
    );
    assert_eq!(store.manager_watch_delivery_state(job).unwrap(), Some(true));
    deliver(&store, job);
    // The new delivery renews the latch: a later subject coalesces again.
    event_notice(
        &store,
        &config,
        &lead,
        "action_result",
        &Uuid::new_v4().to_string(),
        &json!({"state":"failed"}),
    );
    assert_eq!(store.manager_notice_first_wake_pending(job).unwrap(), None);

    // One inbox read settles every subject, delivered or not.
    let (notices, _) = store
        .retrieve_manager_notices(&config, config.current_session_id.unwrap(), true, 32, None)
        .unwrap();
    assert_eq!(notices.len(), 3);
    assert_eq!(
        store.manager_watch_delivery_state(job).unwrap(),
        Some(false)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn stalled_age_starts_at_latch_expiry_and_actionable_bypasses_it_1169() {
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = fixture(&store, policy());
    store
        .manager_inbox(config.manager_session_id, &Default::default())
        .unwrap();
    let job = event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "first",
        &json!({"record_kind":"issue_worker_result_ready"}),
    );
    deliver(&store, job);
    let delivered: String = store.conn.query_row(
        "SELECT delivered_at FROM harness_manager_notices WHERE job_id=?1 AND subject_id='first'",
        [job.to_string()], |row| row.get(0),
    ).unwrap();
    let delivered = DateTime::parse_from_rfc3339(&delivered)
        .unwrap()
        .with_timezone(&Utc);
    event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "second",
        &json!({"record_kind":"issue_worker_result_ready"}),
    );
    event_notice(
        &store,
        &config,
        &lead,
        "action_result",
        "success",
        &json!({"state":"succeeded"}),
    );
    event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "intent",
        &json!({"record_kind":"intent","payload":{"state":"dependency_wait"}}),
    );
    let expiry = delivered + chrono::Duration::seconds(MANAGER_NOTICE_REWAKE_SECS);
    assert_eq!(
        store
            .stalled_notice_count(job, expiry - chrono::Duration::nanoseconds(1))
            .unwrap(),
        0
    );
    assert_eq!(store.stalled_notice_count(job, expiry).unwrap(), 1);
    assert_eq!(
        store.stalled_notice_count(Uuid::new_v4(), expiry).unwrap(),
        0
    );

    event_notice(
        &store,
        &config,
        &lead,
        "ledger_change",
        "qa_issue:1169",
        &json!({"record_kind":"qa_issue"}),
    );
    assert_eq!(store.stalled_notice_count(job, Utc::now()).unwrap(), 1);
    assert_eq!(store.stalled_notice_count(job, expiry).unwrap(), 2);
    store
        .retrieve_manager_notices(&config, config.current_session_id.unwrap(), true, 32, None)
        .unwrap();
    assert_eq!(store.stalled_notice_count(job, expiry).unwrap(), 0);
}
