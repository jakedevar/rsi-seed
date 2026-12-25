use super::*;
use rsid_store::store::provider_turn_custody::{NewProviderTurnCustody, ProviderTurnCustodyState};

fn turn(store: &Store) -> NewProviderTurnCustody {
    let mut session = rsid_store::test_support::make_test_session();
    session.id = Uuid::new_v4();
    session.project_id = None;
    store.insert_session(&session).unwrap();
    let invocation_id = invocation(store, session.id);
    NewProviderTurnCustody {
        worker_scope: None,
        invocation_id,
        session_id: session.id,
        spool_dir: std::env::temp_dir()
            .join("rsi-custody-test")
            .join(invocation_id.to_string()),
        pid: 12345,
        start_time: Some(98765),
        boot_id: Uuid::new_v4(),
    }
}

fn invocation(store: &Store, session_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    store.conn.execute(
        "INSERT INTO model_invocations
         (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,created_at)
         VALUES(?1,'session.launch','session','foreground','paid','admitted','running','launch_session',?2,?3)",
        params![id.to_string(),session_id.to_string(),now()],
    ).unwrap();
    id
}

fn get(store: &Store, turn: &NewProviderTurnCustody) -> ProviderTurnCustody {
    store
        .get_provider_turn_custody(turn.invocation_id)
        .unwrap()
        .unwrap()
}

#[test]
fn failed_adoption_transfer_holds_the_lock_and_commits_evidence_atomically_5546() {
    let store = Store::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap(); // tmpfs-fixture-ok: spool only
    let mut turn = turn(&store);
    turn.spool_dir = dir.path().join(turn.invocation_id.to_string());
    std::fs::create_dir(&turn.spool_dir).unwrap();
    std::fs::write(turn.spool_dir.join("output.json"), "invalid decoder").unwrap();
    store.insert_provider_turn_custody(&turn).unwrap();
    store.conn.execute(
        "UPDATE sessions SET status='Running',model_invocation_id=?2,stop_reason='detached_turn:adoption_restore_failed' WHERE id=?1",
        params![turn.session_id.to_string(), turn.invocation_id.to_string()],
    ).unwrap();
    let row = get(&store, &turn);
    let boot = Uuid::new_v4();
    assert!(
        !store
            .transfer_ended_failed_adoption_to_restart(&row, boot)
            .unwrap(),
        "exit evidence is required"
    );
    std::fs::write(turn.spool_dir.join("exit.json"), r#"{"exit_code":0}"#).unwrap();
    let lock = std::fs::File::create(turn.spool_dir.join("alive.lock")).unwrap();
    lock.lock().unwrap();
    assert!(
        !store
            .transfer_ended_failed_adoption_to_restart(&row, boot)
            .unwrap(),
        "a live shim keeps custody"
    );
    assert_eq!(get(&store, &turn).state, ProviderTurnCustodyState::Live);
    drop(lock);
    assert!(
        !store
            .transfer_ended_failed_adoption_to_restart(&row, row.boot_id)
            .unwrap(),
        "current-boot ownership is preserved"
    );
    let stale = ProviderTurnCustody {
        boot_id: Uuid::new_v4(),
        ..row.clone()
    };
    assert!(
        !store
            .transfer_ended_failed_adoption_to_restart(&stale, boot)
            .unwrap(),
        "custody CAS fences stale rows"
    );

    // The last write fails, after journal, retention decision and event insert.
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER refuse_failed_adoption_clear BEFORE UPDATE OF stop_reason ON sessions
        WHEN NEW.stop_reason IS NULL BEGIN SELECT RAISE(ABORT,'fixture transfer failure'); END",
        )
        .unwrap();
    assert!(
        store
            .transfer_ended_failed_adoption_to_restart(&row, boot)
            .is_err()
    );
    assert_eq!(get(&store, &turn).state, ProviderTurnCustodyState::Live);
    assert_eq!(
        store
            .get_session(turn.session_id)
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("detached_turn:adoption_restore_failed")
    );
    assert!(store.load_events(turn.session_id).unwrap().is_empty());
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT count(*) FROM daemon_restart_intents WHERE session_id=?1",
                [turn.session_id.to_string()],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    let key = format!("detached_turn_adoption_failure.{}", turn.invocation_id);
    assert_eq!(store.get_daemon_setting(&key).unwrap(), None);

    store
        .conn
        .execute_batch("DROP TRIGGER refuse_failed_adoption_clear")
        .unwrap();
    assert!(
        store
            .transfer_ended_failed_adoption_to_restart(&row, boot)
            .unwrap()
    );
    assert_eq!(
        get(&store, &turn).state,
        ProviderTurnCustodyState::Abandoned
    );
    assert_eq!(
        store.get_daemon_setting(&key).unwrap().as_deref(),
        Some("restart_transferred")
    );
    let event = store.load_events(turn.session_id).unwrap().pop().unwrap();
    assert_eq!(
        event.metadata.unwrap()["outcome"],
        "detached_turn_adoption_restart_transferred"
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT invocation_id FROM daemon_restart_intents WHERE session_id=?1",
                [turn.session_id.to_string()],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        turn.invocation_id.to_string()
    );
    assert_eq!(
        store
            .get_session(turn.session_id)
            .unwrap()
            .unwrap()
            .stop_reason,
        None
    );
    assert!(
        !store
            .transfer_ended_failed_adoption_to_restart(&row, boot)
            .unwrap()
    );
    store.cleanup_ended_provider_turn_spools().unwrap();
    assert_eq!(
        std::fs::read_to_string(turn.spool_dir.join("output.json")).unwrap(),
        "invalid decoder"
    );
}
