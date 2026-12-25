use super::super::legacy as legacy_evidence;
use super::*;

fn missing(store: &Store) -> Uuid {
    let mut session = rsid_store::test_support::test_session(Uuid::new_v4(), "/fixture".into());
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    session.id
}

fn review(store: &Store, session: Uuid) -> Snapshot {
    snapshot_selected(store, vec![], Some(session)).unwrap()
}

fn confirm(store: &Store, reviewed: &Snapshot) -> Value {
    let tx = store.conn.unchecked_transaction().unwrap();
    let audit = confirm_snapshot(store, &tx, &reviewed.digest, reviewed, || Ok(vec![])).unwrap();
    tx.commit().unwrap();
    audit
}

fn records(store: &Store, sql: &str) -> Vec<Vec<String>> {
    let mut query = store.conn.prepare(sql).unwrap();
    let columns = query.column_count();
    query
        .query_map([], |r| {
            (0..columns)
                .map(|i| r.get_ref(i).map(|v| format!("{v:?}")))
                .collect()
        })
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap()
}

fn retain_audits(store: &Store, audit: &Value, count: usize) {
    let tx = store.conn.unchecked_transaction().unwrap();
    for _ in 0..count {
        Store::insert_recovery_absence_attestation_in_tx(
            &tx,
            Uuid::new_v4(),
            audit,
            "2026-11-02T00:00:00.000000000Z",
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn startup_ignores_retained_audits_without_current_obligations() {
    for count in [256, 257, 600] {
        let store = Store::open_in_memory().unwrap();
        let selected = missing(&store);
        let audit = confirm(&store, &review(&store, selected));
        retain_audits(&store, &audit, count - 1);
        let history = records(&store, "SELECT * FROM daemon_settings ORDER BY key");
        assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
        assert_eq!(
            crate::process_recovery::holding_rows(&store).unwrap(),
            Vec::<Value>::new()
        );
        assert_eq!(
            legacy_evidence::settled_sessions(&store, None).unwrap(),
            BTreeSet::new()
        );
        // An explicit read of the same session still enforces its own bound:
        // past it the evidence grants no exemption (fail closed, hold retained).
        if count > 256 {
            assert_eq!(
                legacy_evidence::settled_sessions(&store, Some(selected)).unwrap(),
                BTreeSet::new()
            );
        }
        assert_eq!(
            records(&store, "SELECT * FROM daemon_settings ORDER BY key"),
            history
        );
    }
}

#[test]
fn startup_loads_only_current_sessions_and_bounds_each_independently() {
    let store = Store::open_in_memory().unwrap();
    let stale = missing(&store);
    let audit = confirm(&store, &review(&store, stale));
    retain_audits(&store, &audit, 300);
    let first = missing(&store);
    let second = missing(&store);
    let mut invalid = audit.clone();
    for session in [first, second] {
        invalid["sessions"] = serde_json::json!([session]);
        invalid["legacy_settlement"]["session_id"] = session.to_string().into();
        invalid["legacy_settlement"]["state_digest"] = "stale".into();
        retain_audits(&store, &invalid, 256);
    }
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    let rows = crate::process_recovery::holding_rows(&store).unwrap();
    let sessions: BTreeSet<_> = rows
        .iter()
        .map(|r| r["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        sessions,
        BTreeSet::from([first.to_string(), second.to_string()])
            .iter()
            .map(String::as_str)
            .collect()
    );
    // The 257th audit of one obligation exceeds only that obligation's bound:
    // its evidence grants no exemption, and startup still lists every hold.
    retain_audits(&store, &invalid, 1);
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    let rows = crate::process_recovery::holding_rows(&store).unwrap();
    let held: BTreeSet<_> = rows
        .iter()
        .map(|r| r["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        held,
        BTreeSet::from([first.to_string(), second.to_string()])
            .iter()
            .map(String::as_str)
            .collect()
    );
    let diagnostics = crate::startup_recovery::diagnostics(&store);
    assert!(diagnostics.get("holding_rows_unavailable").is_none());
    assert_eq!(diagnostics["holding_rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        records(
            &store,
            "SELECT key FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*'"
        )
        .len(),
        814
    );
}

#[test]
fn oversized_stale_audit_does_not_poison_a_different_current_session() {
    let store = Store::open_in_memory().unwrap();
    let stale = missing(&store);
    let mut audit = confirm(&store, &review(&store, stale));
    audit["legacy_settlement"]["state_digest"] = "x".repeat(4097).into();
    retain_audits(&store, &audit, 1);
    let held = missing(&store);
    assert_eq!(
        crate::process_recovery::holding_rows(&store).unwrap(),
        vec![serde_json::json!({"kind":"session","id":held,"session_id":held})]
    );
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
}

#[test]
fn current_legacy_journal_accepts_256_audits_and_holds_on_257() {
    let (store, session) = fixture();
    let session = Uuid::parse_str(&session).unwrap();
    store.set_session_model_invocation(session, None).unwrap();
    let journals = journal(&store);
    let audit = confirm(&store, &review(&store, session));
    retain_audits(&store, &audit, 255);
    assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    assert_eq!(
        crate::process_recovery::holding_rows(&store).unwrap(),
        Vec::<Value>::new()
    );
    assert_eq!(
        legacy_evidence::settled_sessions(&store, None).unwrap(),
        BTreeSet::from([session.to_string()])
    );
    retain_audits(&store, &audit, 1);
    // The 257th audit exceeds the bound: fail closed, the hold is retained.
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    assert_eq!(
        legacy_evidence::settled_sessions(&store, None).unwrap(),
        BTreeSet::new()
    );
    assert_eq!(
        crate::process_recovery::holding_rows(&store)
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        vec![session.to_string()]
    );
    assert_eq!(journal(&store), journals);
    assert_eq!(
        records(
            &store,
            "SELECT key FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*'"
        )
        .len(),
        257
    );
}

#[test]
fn missing_current_lifecycle_settles_only_selected_session_without_inventing_history() {
    let store = Store::open_in_memory().unwrap();
    let selected = missing(&store);
    let unrelated = missing(&store);
    let before = records(&store, "SELECT * FROM model_invocations ORDER BY id");
    let ordinary = snapshot(&store, vec![]).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    assert!(
        confirm_snapshot(&store, &tx, &ordinary.digest, &ordinary, || Ok(vec![]))
            .unwrap_err()
            .to_string()
            .contains("missing admitted lifecycle")
    );
    tx.rollback().unwrap();
    let reviewed = review(&store, selected);
    assert_eq!(reviewed.sessions, BTreeSet::from([selected.to_string()]));
    let audit = confirm(&store, &reviewed);
    assert_eq!(
        audit["legacy_settlement"]["session_id"],
        selected.to_string()
    );
    assert_eq!(audit["settlement"], "operator_attested_absence");
    assert_eq!(
        records(&store, "SELECT * FROM model_invocations ORDER BY id"),
        before
    );
    assert!(!crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
    assert!(crate::process_recovery::needs_cohort_proof(&store, Some(unrelated)).unwrap());
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    assert_eq!(
        crate::process_recovery::holding_rows(&store).unwrap(),
        vec![serde_json::json!({"kind":"session","id":unrelated,"session_id":unrelated})]
    );
    assert_eq!(
        store.get_session(selected).unwrap().unwrap().status,
        rsi_common::types::SessionStatus::Interrupted
    );
}

#[test]
fn unbound_restart_preserves_full_history_intent_and_foreign_reservation() {
    for status in [
        rsi_common::types::SessionStatus::Completed,
        rsi_common::types::SessionStatus::Archived,
    ] {
        let (store, selected) = fixture();
        let selected = Uuid::parse_str(&selected).unwrap();
        let old = store
            .session_model_invocation_id(selected)
            .unwrap()
            .unwrap();
        store
            .complete_model_invocation(old, &Default::default())
            .unwrap();
        let current = admit(&store, selected);
        store
            .complete_model_invocation(current, &Default::default())
            .unwrap();
        store.set_session_model_invocation(selected, None).unwrap();
        store.update_session_status(selected, status).unwrap();
        let foreign = missing(&store);
        let foreign_invocation = admit(&store, foreign);
        store
            .set_session_model_invocation(foreign, Some(foreign_invocation))
            .unwrap();
        // A real additional admitted reservation of the selected session must
        // be released even though neither historical current lifecycle is open.
        let open = admit(&store, selected);
        let history = records(
            &store,
            "SELECT * FROM model_invocations WHERE status='completed' ORDER BY id",
        );
        let journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
        let session_before = serde_json::to_value(store.get_session(selected).unwrap()).unwrap();
        assert_eq!(counters(&store), vec![2, 200, 80, 20, 10, 40, 0, 200]);
        let ordinary = snapshot(&store, vec![]).unwrap();
        let tx = store.conn.unchecked_transaction().unwrap();
        assert!(
            confirm_snapshot(&store, &tx, &ordinary.digest, &ordinary, || Ok(vec![]))
                .unwrap_err()
                .to_string()
                .contains("restart invocation mismatch")
        );
        tx.rollback().unwrap();
        confirm(&store, &review(&store, selected));
        assert_eq!(
            records(
                &store,
                "SELECT * FROM model_invocations WHERE status='completed' ORDER BY id"
            ),
            history
        );
        assert_eq!(
            records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
            journals
        );
        assert_eq!(
            serde_json::to_value(store.get_session(selected).unwrap()).unwrap(),
            session_before
        );
        assert_eq!(counters(&store), vec![1, 100, 40, 10, 5, 20, 0, 100]);
        let state: (String, String) = store
            .conn
            .query_row(
                "SELECT status,error_class FROM model_invocations WHERE id=?1",
                [open.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, ("failed".into(), "operator_attested_absence".into()));
        let foreign_status: String = store
            .conn
            .query_row(
                "SELECT status FROM model_invocations WHERE id=?1",
                [foreign_invocation.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(foreign_status, "running");
        assert!(!crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
        assert!(crate::process_recovery::needs_cohort_proof(&store, Some(foreign)).unwrap());
        let holds = crate::process_recovery::holding_rows(&store).unwrap();
        assert!(
            holds
                .iter()
                .all(|row| row["session_id"] == foreign.to_string())
        );
        assert_eq!(holds.len(), 2);
        store.conn.execute("UPDATE daemon_restart_intents SET updated_at='2026-11-02T01:00:00.000000000Z' WHERE session_id=?1", [selected.to_string()]).unwrap();
        assert!(crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
        assert!(
            crate::process_recovery::holding_rows(&store)
                .unwrap()
                .iter()
                .any(|row| row["kind"] == "restart_intent"
                    && row["session_id"] == selected.to_string())
        );
    }
}

#[test]
fn admitted_current_tuple_refuses_legacy_even_with_a_mismatched_restart() {
    for mismatch in [false, true] {
        let (store, selected) = fixture();
        let selected = Uuid::parse_str(&selected).unwrap();
        if mismatch {
            let current = admit(&store, selected);
            store
                .set_session_model_invocation(selected, Some(current))
                .unwrap();
        }
        let sessions = records(&store, "SELECT * FROM sessions ORDER BY id");
        let invocations = records(&store, "SELECT * FROM model_invocations ORDER BY id");
        let journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
        let accounting = counters(&store);
        let error = snapshot_selected(&store, vec![], Some(selected)).unwrap_err();
        assert!(
            error.to_string().contains("admitted matching lifecycle"),
            "{error}"
        );
        assert_eq!(
            records(&store, "SELECT * FROM sessions ORDER BY id"),
            sessions
        );
        assert_eq!(
            records(&store, "SELECT * FROM model_invocations ORDER BY id"),
            invocations
        );
        assert_eq!(
            records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
            journals
        );
        assert_eq!(counters(&store), accounting);
        assert!(crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
        assert_eq!(snapshot(&store, vec![]).unwrap().legacy_session, None);
    }
}

#[test]
fn changed_existing_legacy_evidence_refuses_even_when_holding_rows_are_unchanged() {
    let store = Store::open_in_memory().unwrap();
    let selected = missing(&store);
    let audit = serde_json::json!({
        "version":4,"settlement":"operator_attested_absence","actor":"offline_operator",
        "attestation_scope":receipt::SCOPE,"sessions":[selected],
        "legacy_settlement":{"version":1,"session_id":selected,"state_digest":"invalid"}
    });
    store.conn.execute(
        "INSERT INTO daemon_settings(key,value,updated_at) VALUES('recovery_absence_attestation:fixture',?1,'2026-11-02T00:00:00.000000000Z')",
        [audit.to_string()],
    ).unwrap();
    let reviewed = review(&store, selected);
    store.conn.execute(
        "UPDATE daemon_settings SET value=json_set(value,'$.legacy_settlement.state_digest','changed') WHERE key='recovery_absence_attestation:fixture'",
        [],
    ).unwrap();
    assert_eq!(
        crate::process_recovery::holding_rows_for(&store, Some(selected)).unwrap(),
        reviewed.rows
    );
    let tx = store.conn.unchecked_transaction().unwrap();
    let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
        panic!("state fence first")
    })
    .unwrap_err();
    assert!(error.to_string().contains("changed held state"), "{error}");
    tx.rollback().unwrap();
    assert_eq!(
        store.get_session(selected).unwrap().unwrap().status,
        rsi_common::types::SessionStatus::Running
    );
}

#[test]
fn legacy_receipt_refuses_missing_corrupt_stale_cross_scope_and_changed_state() {
    for sql in [
        "UPDATE sessions SET retry_count=coalesce(retry_count,0)+1",
        "UPDATE sessions SET sandbox_root='/changed-legacy-root'",
        "UPDATE daemon_restart_intents SET updated_at='2026-11-02T00:00:00.000000000Z'",
        "UPDATE model_invocations SET error_class='changed-legacy-history'",
        "INSERT INTO daemon_settings(key,value,updated_at) VALUES('daemon_incarnation_restored_os_boot_uuid','changed','2026-11-02T00:00:00.000000000Z')",
    ] {
        let (store, selected) = fixture();
        let selected = Uuid::parse_str(&selected).unwrap();
        store.set_session_model_invocation(selected, None).unwrap();
        let reviewed = review(&store, selected);
        let scratch = crate::test_support::disk_backed_tempdir("legacy-receipt");
        let path = scratch.path().join("review.json");
        assert!(read_receipt(&path, &reviewed.digest).is_err());
        write_receipt(&path, &reviewed).unwrap();
        assert_eq!(
            read_receipt(&path, &reviewed.digest)
                .unwrap()
                .legacy_session,
            Some(selected)
        );
        assert!(read_receipt(&path, "sha256:stale").is_err());
        std::fs::write(&path, b"corrupt").unwrap();
        assert!(read_receipt(&path, &reviewed.digest).is_err());
        let accounting = counters(&store);
        store.conn.execute_batch(sql).unwrap();
        let state = records(&store, "SELECT * FROM sessions ORDER BY id");
        let tx = store.conn.unchecked_transaction().unwrap();
        assert!(
            confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || panic!(
                "state fence first"
            ))
            .is_err()
        );
        tx.rollback().unwrap();
        assert_eq!(records(&store, "SELECT * FROM sessions ORDER BY id"), state);
        assert_eq!(counters(&store), accounting);
        assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    }
    let store = Store::open_in_memory().unwrap();
    let selected = missing(&store);
    let reviewed = review(&store, selected);
    let other = Store::open_in_memory().unwrap();
    other
        .insert_session(&store.get_session(selected).unwrap().unwrap())
        .unwrap();
    // Exact DB copies with identical state are distinguishable on disk by the
    // existing canonical database path fence (the native test uses fresh DBs).
    let different = missing(&other);
    let tx = other.conn.unchecked_transaction().unwrap();
    let other_review = review(&other, different);
    assert!(confirm_snapshot(&other, &tx, &reviewed.digest, &other_review, || Ok(vec![])).is_err());
    tx.rollback().unwrap();
}

#[test]
fn legacy_final_scan_safety_and_audit_failure_roll_back_real_accounting() {
    for refusal in ["root", "member", "credentials", "identity", "audit"] {
        let (store, selected) = fixture();
        let selected = Uuid::parse_str(&selected).unwrap();
        store.set_session_model_invocation(selected, None).unwrap();
        let scratch = crate::test_support::disk_backed_tempdir("legacy-final");
        store
            .conn
            .execute(
                "UPDATE sessions SET sandbox_root=?2 WHERE id=?1",
                params![selected.to_string(), scratch.path().to_str()],
            )
            .unwrap();
        if refusal == "audit" {
            store.conn.execute_batch("CREATE TRIGGER legacy_refuse_audit BEFORE INSERT ON daemon_settings WHEN NEW.key GLOB 'recovery_absence_attestation:*' BEGIN SELECT RAISE(ABORT,'fixture audit failure'); END;").unwrap();
        }
        let reviewed = review(&store, selected);
        let before = records(&store, "SELECT * FROM sessions ORDER BY id");
        let invocations = records(&store, "SELECT * FROM model_invocations ORDER BY id");
        let journals = records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id");
        let accounting = counters(&store);
        let tx = store.conn.unchecked_transaction().unwrap();
        let mut scans = 0;
        let mut ownership = StartupProcessOwnership::for_sessions(Default::default());
        ownership.namespaced_session_ids = None;
        let env = format!(
            "{}={}\0{}={}\0",
            rsi_common::identity::ENV_SOCKET,
            String::from_utf8_lossy(&ownership.domain.legacy_socket),
            rsi_common::identity::ENV_SESSION_ID,
            selected
        );
        let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
            scans += 1;
            if scans == 2 {
                match refusal {
                    "root" => {
                        return Ok(vec![Withheld {
                            pid: 7,
                            start_time_micros: 100,
                            executable: None,
                            cwd: scratch.path().into(),
                        }]);
                    }
                    "member" => authenticate_process(
                        &store,
                        &mut ownership,
                        7,
                        env.as_bytes(),
                        Instant::now() + Duration::from_secs(2),
                    )?,
                    "credentials" | "identity" => {
                        inventory::observe(
                            7,
                            || {
                                if refusal == "credentials" {
                                    Err(nix::libc::EPERM)
                                } else {
                                    Ok(rsid_core::libproc_macos::Credentials {
                                        uid: nix::unistd::geteuid().as_raw(),
                                        ruid: nix::unistd::geteuid().as_raw(),
                                        zombie: false,
                                    })
                                }
                            },
                            || Err(nix::libc::EPERM),
                            || Ok(rsid_core::libproc_macos::recovery::EnvironmentRead::Withheld),
                            || (Some(scratch.path().into()), None),
                            |_| Ok(()),
                        )?;
                    }
                    _ => {}
                }
            }
            Ok(vec![])
        })
        .unwrap_err();
        assert_eq!(scans, 2, "{error}");
        tx.rollback().unwrap();
        assert_eq!(
            records(&store, "SELECT * FROM sessions ORDER BY id"),
            before
        );
        assert_eq!(
            records(&store, "SELECT * FROM model_invocations ORDER BY id"),
            invocations
        );
        assert_eq!(
            records(&store, "SELECT * FROM daemon_restart_intents ORDER BY id"),
            journals
        );
        assert_eq!(counters(&store), accounting);
        assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
        assert!(
            records(
                &store,
                "SELECT * FROM daemon_settings WHERE key GLOB 'recovery_absence_attestation:*'"
            )
            .is_empty()
        );
    }
}

#[test]
fn cross_session_invocation_refuses_without_releasing_its_reservation() {
    let (store, foreign) = fixture();
    let foreign = Uuid::parse_str(&foreign).unwrap();
    let selected = missing(&store);
    let invocation = store.session_model_invocation_id(foreign).unwrap().unwrap();
    store
        .set_session_model_invocation(selected, Some(invocation))
        .unwrap();
    let before = counters(&store);
    assert!(
        snapshot_selected(&store, vec![], Some(selected))
            .unwrap_err()
            .to_string()
            .contains("crosses session scope")
    );
    assert_eq!(counters(&store), before);
    assert!(crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
}

#[test]
fn changed_verified_boot_refuses_after_preparation_and_preserves_all_state() {
    let (store, selected) = fixture();
    let selected = Uuid::parse_str(&selected).unwrap();
    store.set_session_model_invocation(selected, None).unwrap();
    let mut reviewed = review(&store, selected);
    reviewed.boot_uuid = Uuid::new_v4();
    reviewed.digest = reviewed.checksum().unwrap();
    let before = records(&store, "SELECT * FROM model_invocations ORDER BY id");
    let accounting = counters(&store);
    let tx = store.conn.unchecked_transaction().unwrap();
    let error =
        confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(vec![])).unwrap_err();
    assert!(error.to_string().contains("changed boot or exclusive root"));
    tx.rollback().unwrap();
    assert_eq!(
        records(&store, "SELECT * FROM model_invocations ORDER BY id"),
        before
    );
    assert_eq!(counters(&store), accounting);
    assert!(crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
}

#[test]
fn durable_legacy_audit_is_exact_and_never_exempts_new_lifecycle_or_corrupt_evidence() {
    for change in ["session", "lifecycle", "audit", "scope", "version", "root"] {
        let store = Store::open_in_memory().unwrap();
        let selected = missing(&store);
        confirm(&store, &review(&store, selected));
        assert!(!crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap());
        match change {
            "session" => {
                store
                    .conn
                    .execute("UPDATE sessions SET retry_count=1", [])
                    .unwrap();
            }
            "lifecycle" => {
                let invocation = admit(&store, selected);
                store
                    .set_session_model_invocation(selected, Some(invocation))
                    .unwrap();
            }
            "audit" => {
                store.conn.execute("UPDATE daemon_settings SET value='broken' WHERE key GLOB 'recovery_absence_attestation:*'", []).unwrap();
            }
            "scope" => {
                store.conn.execute("UPDATE daemon_settings SET value=json_set(value,'$.legacy_settlement.session_id',?1) WHERE key GLOB 'recovery_absence_attestation:*'", [Uuid::new_v4().to_string()]).unwrap();
            }
            "version" => {
                store.conn.execute("UPDATE daemon_settings SET value=json_set(value,'$.legacy_settlement.version',99) WHERE key GLOB 'recovery_absence_attestation:*'", []).unwrap();
            }
            "root" => {
                store
                    .conn
                    .execute("UPDATE sessions SET sandbox_root='/changed-root'", [])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            crate::process_recovery::needs_cohort_proof(&store, Some(selected)).unwrap(),
            "{change}"
        );
        if change == "lifecycle" {
            assert_eq!(counters(&store), vec![1, 100, 40, 10, 5, 20, 0, 100]);
        }
    }
}
