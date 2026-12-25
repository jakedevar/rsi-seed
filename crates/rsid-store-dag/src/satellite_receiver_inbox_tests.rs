use super::*;
use crate::Store;
use chrono::{DateTime, Utc};
use rsi_common::types::Project;
use std::path::Path;
use uuid::Uuid;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

fn fingerprint(seed: char) -> String {
    seed.to_string().repeat(64)
}

fn seed_project(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    store
        .insert_project(&Project {
            id,
            name: format!("receiver-{id}"),
            path: None,
            description: None,
            color: "#89b4fa".to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    id
}

fn seed_session(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    store
        .insert_session(&rsid_store::test_support::test_session(
            id,
            std::path::PathBuf::from("/tmp/receiver-inbox"),
        ))
        .unwrap();
    id
}

fn reopen(path: &Path) -> Store {
    Store::open(path).unwrap()
}

fn row_count(store: &Store) -> i64 {
    store
        .conn
        .query_row("SELECT COUNT(*) FROM satellite_receiver_inbox", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn stored(store: &Store, hub: Uuid, attempt: Uuid) -> ReceiverInboxRow {
    store
        .satellite_receiver_inbox_row(hub, attempt)
        .unwrap()
        .expect("the inbox row is stored")
}

#[test]
fn a_restart_at_each_write_boundary_keeps_the_row_and_a_replay_returns_it() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("receiver.sqlite");
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    let (project, session) = {
        let store = reopen(&database);
        (seed_project(&store), seed_session(&store))
    };

    let offered = {
        let store = reopen(&database);
        let outcome = store
            .offer_satellite_receiver_attempt(
                hub,
                attempt,
                &fingerprint('a'),
                project,
                at("2026-12-05T10:00:00.000000001Z"),
            )
            .unwrap();
        assert!(outcome.created);
        outcome.row
    };
    assert_eq!(offered.state, ReceiverInboxState::Offered);
    assert_eq!(offered.receipt_sequence, 1);
    {
        let store = reopen(&database);
        assert_eq!(stored(&store, hub, attempt), offered);
        let replay = store
            .offer_satellite_receiver_attempt(
                hub,
                attempt,
                &fingerprint('a'),
                project,
                at("2026-12-05T10:05:00.000000000Z"),
            )
            .unwrap();
        assert!(!replay.created);
        assert_eq!(replay.row, offered);
    }

    let bound = {
        let store = reopen(&database);
        store
            .bind_satellite_receiver_session(
                hub,
                attempt,
                session,
                at("2026-12-05T10:01:00.000000002Z"),
            )
            .unwrap()
    };
    assert_eq!(bound.state, ReceiverInboxState::Bound);
    assert_eq!(bound.local_session_id, Some(session));
    {
        let store = reopen(&database);
        assert_eq!(stored(&store, hub, attempt), bound);
        let replay = store
            .bind_satellite_receiver_session(
                hub,
                attempt,
                session,
                at("2026-12-05T10:06:00.000000000Z"),
            )
            .unwrap();
        assert_eq!(replay, bound);
    }

    let recorded = {
        let store = reopen(&database);
        store
            .record_satellite_receiver_outcome(
                hub,
                attempt,
                ReceiverOutcome::Succeeded,
                Some("merged"),
                at("2026-12-05T10:02:00.000000003Z"),
            )
            .unwrap()
    };
    assert_eq!(recorded.state, ReceiverInboxState::OutcomeRecorded);
    assert_eq!(recorded.outcome, Some(ReceiverOutcome::Succeeded));
    assert_eq!(recorded.outcome_detail.as_deref(), Some("merged"));
    {
        let store = reopen(&database);
        assert_eq!(stored(&store, hub, attempt), recorded);
        let replay = store
            .record_satellite_receiver_outcome(
                hub,
                attempt,
                ReceiverOutcome::Succeeded,
                Some("merged"),
                at("2026-12-05T10:07:00.000000000Z"),
            )
            .unwrap();
        assert_eq!(replay, recorded);
    }

    let acknowledged = {
        let store = reopen(&database);
        store
            .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T10:03:00Z"))
            .unwrap()
    };
    assert_eq!(acknowledged.state, ReceiverInboxState::Acknowledged);
    assert_eq!(
        acknowledged.acknowledged_at,
        Some(at("2026-12-05T10:03:00Z"))
    );
    {
        let store = reopen(&database);
        assert_eq!(stored(&store, hub, attempt), acknowledged);
        let replay = store
            .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T10:08:00Z"))
            .unwrap();
        assert_eq!(replay, acknowledged);
        assert_eq!(row_count(&store), 1);
    }
}

#[test]
fn a_duplicate_start_returns_the_stored_row_and_creates_nothing_new() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    let first = store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint('b'),
            project,
            at("2026-12-05T11:00:00Z"),
        )
        .unwrap();
    let second = store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint('b'),
            project,
            at("2026-12-05T11:30:00Z"),
        )
        .unwrap();
    assert!(first.created);
    assert!(!second.created);
    assert_eq!(second.row, first.row);
    assert_eq!(second.row.offered_at, at("2026-12-05T11:00:00Z"));
    assert_eq!(row_count(&store), 1);

    let next_attempt = store
        .offer_satellite_receiver_attempt(
            hub,
            Uuid::new_v4(),
            &fingerprint('c'),
            project,
            at("2026-12-05T11:31:00Z"),
        )
        .unwrap();
    assert!(next_attempt.created);
    assert_eq!(next_attempt.row.receipt_sequence, 2);

    let other_hub = store
        .offer_satellite_receiver_attempt(
            Uuid::new_v4(),
            attempt,
            &fingerprint('d'),
            project,
            at("2026-12-05T11:32:00Z"),
        )
        .unwrap();
    assert!(other_hub.created);
    assert_eq!(other_hub.row.receipt_sequence, 1);
    assert_eq!(row_count(&store), 3);
}

#[test]
fn a_conflicting_replay_is_refused_and_the_stored_row_keeps_its_fingerprint() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    let original = store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint('e'),
            project,
            at("2026-12-05T12:00:00Z"),
        )
        .unwrap()
        .row;
    let refused = store.offer_satellite_receiver_attempt(
        hub,
        attempt,
        &fingerprint('f'),
        project,
        at("2026-12-05T12:01:00Z"),
    );
    assert!(refused.is_err());
    let after = stored(&store, hub, attempt);
    assert_eq!(after, original);
    assert_eq!(after.request_fingerprint, fingerprint('e'));
    assert_eq!(row_count(&store), 1);

    let malformed = store.offer_satellite_receiver_attempt(
        hub,
        Uuid::new_v4(),
        "not-a-fingerprint",
        project,
        at("2026-12-05T12:02:00Z"),
    );
    assert!(malformed.is_err());
    assert_eq!(row_count(&store), 1);
}

#[test]
fn a_cancellation_before_spawn_closes_the_attempt_and_no_session_binds_afterwards() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let session = seed_session(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint('1'),
            project,
            at("2026-12-05T13:00:00Z"),
        )
        .unwrap();
    assert!(
        store
            .record_satellite_receiver_outcome(
                hub,
                attempt,
                ReceiverOutcome::Succeeded,
                None,
                at("2026-12-05T13:00:30Z"),
            )
            .is_err(),
        "nothing ran, so nothing succeeded"
    );
    assert_eq!(
        stored(&store, hub, attempt).state,
        ReceiverInboxState::Offered
    );

    let cancelled = store
        .record_satellite_receiver_outcome(
            hub,
            attempt,
            ReceiverOutcome::Cancelled,
            Some("hub withdrew the offer"),
            at("2026-12-05T13:01:00Z"),
        )
        .unwrap();
    assert_eq!(cancelled.state, ReceiverInboxState::OutcomeRecorded);
    assert_eq!(cancelled.outcome, Some(ReceiverOutcome::Cancelled));
    assert_eq!(cancelled.local_session_id, None);

    assert!(
        store
            .bind_satellite_receiver_session(hub, attempt, session, at("2026-12-05T13:02:00Z"))
            .is_err()
    );
    let after = stored(&store, hub, attempt);
    assert_eq!(after, cancelled);

    let acknowledged = store
        .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T13:03:00Z"))
        .unwrap();
    assert_eq!(acknowledged.state, ReceiverInboxState::Acknowledged);
    assert_eq!(acknowledged.outcome, Some(ReceiverOutcome::Cancelled));
    assert_eq!(acknowledged.local_session_id, None);
}

#[test]
fn state_only_moves_forward_and_a_stale_replay_never_moves_it_back() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let (session, other_session) = (seed_session(&store), seed_session(&store));
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    let fingerprint = fingerprint('2');
    store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint,
            project,
            at("2026-12-05T14:00:00Z"),
        )
        .unwrap();

    assert!(
        store
            .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T14:00:10Z"))
            .is_err(),
        "an offer with no outcome cannot be acknowledged"
    );
    store
        .bind_satellite_receiver_session(hub, attempt, session, at("2026-12-05T14:01:00Z"))
        .unwrap();
    assert!(
        store
            .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T14:01:10Z"))
            .is_err(),
        "a bound attempt with no outcome cannot be acknowledged"
    );
    assert!(
        store
            .bind_satellite_receiver_session(
                hub,
                attempt,
                other_session,
                at("2026-12-05T14:01:20Z")
            )
            .is_err(),
        "a bound session is never swapped"
    );
    store
        .record_satellite_receiver_outcome(
            hub,
            attempt,
            ReceiverOutcome::Failed,
            Some("tests red"),
            at("2026-12-05T14:02:00Z"),
        )
        .unwrap();
    assert!(
        store
            .record_satellite_receiver_outcome(
                hub,
                attempt,
                ReceiverOutcome::Succeeded,
                None,
                at("2026-12-05T14:02:10Z"),
            )
            .is_err(),
        "a recorded outcome is never rewritten"
    );
    let acknowledged = store
        .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T14:03:00Z"))
        .unwrap();

    let stale_offer = store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint,
            project,
            at("2026-12-05T14:04:00Z"),
        )
        .unwrap();
    assert!(!stale_offer.created);
    assert_eq!(stale_offer.row, acknowledged);
    let stale_bind = store
        .bind_satellite_receiver_session(hub, attempt, session, at("2026-12-05T14:04:10Z"))
        .unwrap();
    assert_eq!(stale_bind, acknowledged);
    let stale_outcome = store
        .record_satellite_receiver_outcome(
            hub,
            attempt,
            ReceiverOutcome::Failed,
            Some("tests red"),
            at("2026-12-05T14:04:20Z"),
        )
        .unwrap();
    assert_eq!(stale_outcome, acknowledged);

    for statement in [
        "UPDATE satellite_receiver_inbox SET state='offered',local_session_id=NULL,bound_at=NULL,outcome=NULL,outcome_detail=NULL,outcome_at=NULL,acknowledged_at=NULL",
        "UPDATE satellite_receiver_inbox SET state='outcome_recorded',acknowledged_at=NULL",
        "UPDATE satellite_receiver_inbox SET request_fingerprint=lower(hex(randomblob(32)))",
        "DELETE FROM satellite_receiver_inbox",
    ] {
        assert!(
            store.conn.execute(statement, []).is_err(),
            "the catalog refuses: {statement}"
        );
    }
    assert_eq!(stored(&store, hub, attempt), acknowledged);
    assert_eq!(acknowledged.state, ReceiverInboxState::Acknowledged);
}

#[test]
fn one_local_session_serves_only_one_attempt() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let session = seed_session(&store);
    let hub = Uuid::new_v4();
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    for (attempt, seed) in [(first, '3'), (second, '4')] {
        store
            .offer_satellite_receiver_attempt(
                hub,
                attempt,
                &fingerprint(seed),
                project,
                at("2026-12-05T15:00:00Z"),
            )
            .unwrap();
    }
    let bound = store
        .bind_satellite_receiver_session(hub, first, session, at("2026-12-05T15:01:00Z"))
        .unwrap();
    assert!(
        store
            .bind_satellite_receiver_session(hub, second, session, at("2026-12-05T15:02:00Z"))
            .is_err()
    );
    assert_eq!(stored(&store, hub, first), bound);
    assert_eq!(
        stored(&store, hub, second).state,
        ReceiverInboxState::Offered
    );
}

fn offer(store: &Store, hub: Uuid, attempt: Uuid, seed: char, project: Uuid) {
    store
        .offer_satellite_receiver_attempt(
            hub,
            attempt,
            &fingerprint(seed),
            project,
            at("2026-12-05T16:00:00Z"),
        )
        .unwrap();
}

fn acknowledge_cancelled(store: &Store, hub: Uuid, attempt: Uuid) -> ReceiverInboxRow {
    store
        .record_satellite_receiver_outcome(
            hub,
            attempt,
            ReceiverOutcome::Cancelled,
            Some("withdrawn"),
            at("2026-12-05T16:01:00Z"),
        )
        .unwrap();
    store
        .acknowledge_satellite_receiver_attempt(hub, attempt, at("2026-12-05T16:02:00Z"))
        .unwrap()
}

fn raw_offer_sql(verb: &str) -> String {
    format!(
        "{verb} INTO satellite_receiver_inbox
         (hub_installation_id,attempt_id,request_fingerprint,local_project_id,state,
          receipt_sequence,offered_at)
         VALUES(?1,?2,?3,?4,'offered',?5,'2026-12-05T16:05:00.000000000Z')"
    )
}

#[test]
fn an_insert_or_replace_over_a_settled_row_is_refused_and_the_stored_row_is_kept() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    offer(&store, hub, attempt, '5', project);
    let acknowledged = acknowledge_cancelled(&store, hub, attempt);
    assert_eq!(acknowledged.state, ReceiverInboxState::Acknowledged);

    let same_key = store.conn.execute(
        &raw_offer_sql("INSERT OR REPLACE"),
        rusqlite::params![
            hub.to_string(),
            attempt.to_string(),
            fingerprint('6'),
            project.to_string(),
            9
        ],
    );
    assert!(
        same_key.is_err(),
        "a replace of the same attempt is refused"
    );

    let same_sequence = store.conn.execute(
        &raw_offer_sql("INSERT OR REPLACE"),
        rusqlite::params![
            hub.to_string(),
            Uuid::new_v4().to_string(),
            fingerprint('7'),
            project.to_string(),
            acknowledged.receipt_sequence
        ],
    );
    assert!(
        same_sequence.is_err(),
        "a replace by the receipt sequence is refused"
    );

    assert_eq!(stored(&store, hub, attempt), acknowledged);
    assert_eq!(row_count(&store), 1);
}

#[test]
fn an_update_or_replace_cannot_take_a_session_another_row_holds() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let session = seed_session(&store);
    let hub = Uuid::new_v4();
    let (holder, other) = (Uuid::new_v4(), Uuid::new_v4());
    offer(&store, hub, holder, '1', project);
    offer(&store, hub, other, '2', project);
    let bound = store
        .bind_satellite_receiver_session(hub, holder, session, at("2026-12-05T16:03:00Z"))
        .unwrap();
    let untouched = stored(&store, hub, other);

    let take_session = store.conn.execute(
        "UPDATE OR REPLACE satellite_receiver_inbox
         SET local_session_id=?1,state='bound',bound_at='2026-12-05T16:04:00.000000000Z'
         WHERE attempt_id=?2",
        rusqlite::params![session.to_string(), other.to_string()],
    );
    assert!(
        take_session.is_err(),
        "a session another row holds is refused"
    );

    assert_eq!(stored(&store, hub, holder), bound);
    assert_eq!(stored(&store, hub, other), untouched);
    assert_eq!(row_count(&store), 2);
}

#[test]
fn a_session_cannot_be_written_onto_an_attempt_settled_before_spawn() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let hub = Uuid::new_v4();
    for outcome in [ReceiverOutcome::Cancelled, ReceiverOutcome::Failed] {
        let (attempt, session) = (Uuid::new_v4(), seed_session(&store));
        offer(&store, hub, attempt, '3', project);
        let settled = store
            .record_satellite_receiver_outcome(
                hub,
                attempt,
                outcome,
                Some("before spawn"),
                at("2026-12-05T16:01:00Z"),
            )
            .unwrap();
        let bind = store.conn.execute(
            "UPDATE satellite_receiver_inbox
             SET local_session_id=?1,bound_at='2026-12-05T16:02:00.000000000Z'
             WHERE attempt_id=?2",
            rusqlite::params![session.to_string(), attempt.to_string()],
        );
        assert!(
            bind.is_err(),
            "{outcome:?} before spawn never gains a session"
        );
        assert_eq!(stored(&store, hub, attempt), settled);
    }
}

#[test]
fn a_bound_session_is_permanently_purged_while_its_inbox_row_stays() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let session = seed_session(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    offer(&store, hub, attempt, '4', project);
    let bound = store
        .bind_satellite_receiver_session(hub, attempt, session, at("2026-12-05T16:03:00Z"))
        .unwrap();

    store.purge_session(session).unwrap();

    assert!(store.get_session(session).unwrap().is_none());
    assert_eq!(stored(&store, hub, attempt), bound);
}

#[test]
fn a_project_with_an_offer_is_deleted_while_its_inbox_row_stays() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let (hub, attempt) = (Uuid::new_v4(), Uuid::new_v4());
    offer(&store, hub, attempt, '8', project);
    let offered = stored(&store, hub, attempt);

    store.delete_project(project).unwrap();

    assert!(store.get_project(project).unwrap().is_none());
    assert_eq!(stored(&store, hub, attempt), offered);
}

#[test]
fn the_inbox_table_is_stored_without_rowid() {
    let store = Store::open_in_memory().unwrap();
    let without_rowid: i64 = store
        .conn
        .query_row(
            "SELECT wr FROM pragma_table_list('satellite_receiver_inbox')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(without_rowid, 1);
    assert!(
        store
            .conn
            .prepare("SELECT rowid FROM satellite_receiver_inbox")
            .is_err(),
        "a WITHOUT ROWID table has no rowid column"
    );
}

#[test]
fn fresh_offers_succeed_beside_existing_rows_with_consecutive_sequences_per_hub() {
    let store = Store::open_in_memory().unwrap();
    let project = seed_project(&store);
    let hubs = [Uuid::new_v4(), Uuid::new_v4()];
    let mut offered = Vec::new();
    for round in 0..3 {
        for hub in hubs {
            let attempt = Uuid::new_v4();
            offer(&store, hub, attempt, '9', project);
            offered.push((hub, attempt, round + 1));
        }
    }
    for (hub, attempt, sequence) in offered {
        assert_eq!(stored(&store, hub, attempt).receipt_sequence, sequence);
    }
    assert_eq!(row_count(&store), 6);
}
