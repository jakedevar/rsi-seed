use super::*;

mod legacy;

#[test]
fn receipt_is_exact_private_bounded_versioned_and_bound_to_state() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (store, _) = fixture();
    let scratch = crate::test_support::disk_backed_tempdir("attest-receipt");
    let path = scratch.path().join("review.json");
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    assert!(read_receipt(&path, &reviewed.digest).is_err());
    write_receipt(&path, &reviewed).unwrap();
    assert_eq!(
        read_receipt(&path, &reviewed.digest).unwrap().digest,
        reviewed.digest
    );
    assert!(write_receipt(&path, &reviewed).is_err());
    assert!(read_receipt(&path, "sha256:wrong").is_err());
    let link = scratch.path().join("link");
    symlink(&path, &link).unwrap();
    assert!(read_receipt(&link, &reviewed.digest).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_receipt(&path, &reviewed.digest).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    for bytes in [b"broken".to_vec(), {
        let mut value = serde_json::to_value(&reviewed).unwrap();
        value["version"] = 99.into();
        serde_json::to_vec(&value).unwrap()
    }] {
        std::fs::write(&path, bytes).unwrap();
        assert!(read_receipt(&path, &reviewed.digest).is_err());
    }
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(4 * 1024 * 1024 + 1).unwrap();
    assert!(read_receipt(&path, &reviewed.digest).is_err());
    // Another DB's real held state is not interchangeable, even with the
    // original valid receipt and a syntactically valid confirmation digest.
    let (other, _) = fixture();
    let tx = other.conn.unchecked_transaction().unwrap();
    assert!(
        confirm_snapshot(&other, &tx, &reviewed.digest, &reviewed, || panic!(
            "state must refuse first"
        ))
        .unwrap_err()
        .to_string()
        .contains("changed held state")
    );
    tx.rollback().unwrap();
    assert!(crate::process_recovery::needs_cohort_proof(&other, None).unwrap());
}

#[test]
fn changed_lifecycle_journal_root_and_restore_marker_refuse_without_settlement() {
    for sql in [
        "UPDATE model_invocations SET error_class='changed'",
        "UPDATE daemon_restart_intents SET updated_at='2026-11-02T00:00:00.000000000Z'",
        "UPDATE sessions SET sandbox_root='/exclusive-new-root'",
        "INSERT INTO daemon_settings(key,value,updated_at) VALUES('daemon_incarnation_restored_at','changed','2026-11-02T00:00:00.000000000Z')",
        "INSERT INTO daemon_settings(key,value,updated_at) VALUES('daemon_incarnation_restored_os_boot_uuid','00000000-0000-0000-0000-000000000001','2026-11-02T00:00:00.000000000Z')",
    ] {
        let (store, _) = fixture();
        let reviewed = snapshot(&store, Vec::new()).unwrap();
        let accounting = counters(&store);
        store.conn.execute_batch(sql).unwrap();
        let tx = store.conn.unchecked_transaction().unwrap();
        let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
            panic!("state must refuse first")
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("changed held state"),
            "{sql}: {error}"
        );
        tx.rollback().unwrap();
        assert_eq!(counters(&store), accounting);
        assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    }
}

#[test]
fn succession_only_change_with_unchanged_holding_rows_refuses_without_side_effects() {
    succession_only_change_refuses(false);
}

#[test]
fn legacy_succession_only_change_with_unchanged_holding_rows_refuses_without_side_effects() {
    succession_only_change_refuses(true);
}

fn succession_only_change_refuses(legacy: bool) {
    for relationship in ["candidate", "predecessor", "manager", "invocation"] {
        let (store, held) = fixture();
        let held_id = Uuid::parse_str(&held).unwrap();
        let invocation = store.session_model_invocation_id(held_id).unwrap().unwrap();
        if legacy {
            store.set_session_model_invocation(held_id, None).unwrap();
        }
        let scope = legacy.then_some(held_id);
        store
            .insert_provider_turn_custody(
                &rsid_store::store::provider_turn_custody::NewProviderTurnCustody {
                    invocation_id: invocation,
                    session_id: held_id,
                    spool_dir: "/fixture/succession-spool".into(),
                    worker_scope: None,
                    pid: 7,
                    start_time: Some(100),
                    boot_id: Uuid::new_v4(),
                },
            )
            .unwrap();
        let project = store
            .get_session(held_id)
            .unwrap()
            .unwrap()
            .project_id
            .unwrap();
        let mut others = Vec::new();
        for _ in 0..3 {
            let session =
                rsid_store::test_support::test_session(Uuid::new_v4(), "/shared/project".into());
            store.insert_session(&session).unwrap();
            others.push(session.id.to_string());
        }
        let manager = if relationship == "manager" {
            &held
        } else {
            &others[0]
        };
        let predecessor = if relationship == "predecessor" {
            &held
        } else {
            &others[1]
        };
        let candidate = if relationship == "candidate" {
            &held
        } else {
            &others[2]
        };
        let lifecycle = if matches!(relationship, "candidate" | "invocation") {
            invocation.to_string()
        } else {
            Uuid::new_v4().to_string()
        };
        let operation = Uuid::new_v4().to_string();
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        // Real foreign keys, immutable-row/version fences and transition
        // triggers remain enabled throughout this semantic journal mutation.
        store.conn.execute(
            "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,state,not_before,created_at,updated_at)
             VALUES(?1,?2,?3,1,1,?1,'fixture','succeed_manager','{}','queued',?4,?4,?4)",
            params![operation, project.to_string(), manager, at],
        ).unwrap();
        store.conn.execute(
            "INSERT INTO manager_root_successions(operation_id,project_id,manager_session_id,predecessor_session_id,candidate_session_id,launch_attempt_id,model_invocation_id,scope_version,policy_version,authority_epoch,frozen_json,state,row_version,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,1,1,1,'{}','executing',1,?8,?8)",
            params![operation, project.to_string(), manager, predecessor, candidate, Uuid::new_v4().to_string(), lifecycle, at],
        ).unwrap();
        assert_eq!(
            store
                .conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let reviewed = snapshot_selected(&store, Vec::new(), scope).unwrap();
        assert!(
            reviewed
                .rows
                .iter()
                .any(|row| row["kind"] == "provider_turn_custody")
        );
        assert_eq!(
            snapshot_selected(&store, Vec::new(), scope).unwrap().digest,
            reviewed.digest
        );
        assert_eq!(store.conn.execute(
            "UPDATE manager_root_successions SET state='cleanup_required',reason='process_stop_pending',row_version=row_version+1 WHERE operation_id=?1 AND row_version=1",
            [&operation],
        ).unwrap(), 1);
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT count(*) FROM manager_root_transitions WHERE operation_id=?1",
                    [&operation],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
        assert_eq!(
            crate::process_recovery::holding_rows(&store).unwrap(),
            reviewed.rows
        );
        assert_ne!(
            snapshot_selected(&store, Vec::new(), scope)
                .unwrap()
                .state_digest,
            reviewed.state_digest
        );
        // Snapshot all fixture history, real reservations/counters, custody
        // and audit storage AFTER the legal journal update. Refusal must not
        // alter any of it (including the newly retained transition).
        let retained = || {
            let mut hash = Sha256::new();
            let mut bytes = 0;
            for table in [
                "sessions",
                "model_invocations",
                "model_budget_counters",
                "provider_turn_custody",
                "daemon_restart_intents",
                "manager_root_successions",
                "manager_root_transitions",
                "daemon_settings",
            ] {
                hash_query(
                    &store,
                    &format!("SELECT * FROM {table} ORDER BY rowid"),
                    &[],
                    &mut hash,
                    &mut bytes,
                )
                .unwrap();
            }
            hash.finalize()
        };
        let before = retained();
        assert_eq!(counters(&store), vec![1, 100, 40, 10, 5, 20, 0, 100]);
        let tx = rusqlite::Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)
            .unwrap();
        let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
            panic!("journal must refuse before scanning")
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("changed held state"),
            "{relationship}: {error}"
        );
        tx.rollback().unwrap();
        assert_eq!(retained(), before);
        assert_eq!(
            crate::process_recovery::holding_rows(&store).unwrap(),
            reviewed.rows
        );
        assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
        // A fresh review of the same journal remains usable; strict binding
        // does not prevent an unchanged-state settlement.
        let reviewed = snapshot_selected(&store, Vec::new(), scope).unwrap();
        let tx = rusqlite::Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)
            .unwrap();
        confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(Vec::new())).unwrap();
        tx.commit().unwrap();
        assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
        assert_eq!(counters(&store), vec![0; 8]);
        if legacy {
            store.conn.execute(
                "UPDATE manager_root_successions SET reason='updated_after_attestation',row_version=row_version+1 WHERE operation_id=?1 AND row_version=2",
                [&operation],
            ).unwrap();
            assert!(crate::process_recovery::needs_cohort_proof(&store, Some(held_id)).unwrap());
            assert!(
                crate::process_recovery::holding_rows_for(&store, Some(held_id))
                    .unwrap()
                    .iter()
                    .any(|row| row["kind"] == "restart_intent")
            );
        }
    }
}

#[test]
fn new_authenticated_member_in_final_scan_rolls_back_all_prepared_changes() {
    let (store, session) = fixture();
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    let accounting = counters(&store);
    let before = journal(&store);
    let tx = store.conn.unchecked_transaction().unwrap();
    let mut calls = 0;
    let mut ownership = StartupProcessOwnership::for_sessions(Default::default());
    ownership.namespaced_session_ids = None;
    let environment = format!(
        "{}={}\0{}={}\0",
        rsi_common::identity::ENV_SOCKET,
        String::from_utf8_lossy(&ownership.domain.legacy_socket),
        rsi_common::identity::ENV_SESSION_ID,
        session
    );
    let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
        calls += 1;
        if calls == 2 {
            authenticate_process(
                &store,
                &mut ownership,
                7,
                environment.as_bytes(),
                Instant::now() + Duration::from_secs(2),
            )?;
        }
        Ok(Vec::new())
    })
    .unwrap_err();
    assert_eq!(calls, 2);
    assert!(
        error.to_string().contains("authenticated cohort process"),
        "{error}"
    );
    tx.rollback().unwrap();
    assert_eq!(counters(&store), accounting);
    assert_eq!(journal(&store), before);
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
}

#[test]
fn new_exclusive_root_holder_in_final_scan_rolls_back_all_prepared_changes() {
    for retained_custody in [false, true] {
        let (store, session) = fixture();
        let scratch = crate::test_support::disk_backed_tempdir("attest-new-root-holder");
        if retained_custody {
            store.conn.execute("INSERT INTO sandbox_custody_roots(custody_id,canonical_repo_dir,sandbox_root,sandbox_branch,repository_identity,source_commit,state,owner_session_id,generation,event_sequence,validation_state,validated_generation,validated_at,validation_error_code,effect_boot_id,reserved_effects,active_effects,created_at,updated_at,tombstoned_at) VALUES(?1,'/repo',?2,'rsi/fixture','repo','source','live',?3,1,1,'verified',1,?4,NULL,NULL,0,0,?4,?4,NULL)",
            params![Uuid::new_v4().to_string(),scratch.path().to_str(),session,chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos,true)]).unwrap();
        } else {
            store
                .conn
                .execute(
                    "UPDATE sessions SET sandbox_root=?2 WHERE id=?1",
                    params![session, scratch.path().to_str()],
                )
                .unwrap();
        }
        let accounting = counters(&store);
        let reviewed = snapshot(&store, Vec::new()).unwrap();
        let tx = store.conn.unchecked_transaction().unwrap();
        let mut calls = 0;
        let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
            calls += 1;
            Ok(if calls == 1 {
                vec![]
            } else {
                vec![Withheld {
                    pid: 7,
                    start_time_micros: 100,
                    executable: None,
                    cwd: scratch.path().into(),
                }]
            })
        })
        .unwrap_err();
        assert_eq!(calls, 2);
        assert!(error.to_string().contains("exclusive_root_holder"));
        tx.rollback().unwrap();
        assert_eq!(counters(&store), accounting);
        assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    }
}

fn admit(store: &Store, session: Uuid) -> Uuid {
    use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose, ModelTier};
    use rsid_store::model_control::{ExpectedUsage, ModelAdmissionRequest};
    let purpose = ModelInvocationPurpose::SessionLaunchFresh;
    let invocation = Uuid::new_v4();
    let request = ModelAdmissionRequest {
        explicit_endpoint: false,
        purpose,
        provider: Some("Codex".into()),
        model: Some("gpt-5.4".into()),
        backend: Some("Codex".into()),
        effort: Some("high".into()),
        trigger: "test".into(),
        owner: InvocationOwner {
            session_id: Some(session),
            ..Default::default()
        },
        dedup_key: Some(invocation.to_string()),
        request_fingerprint: None,
        parent_invocation_id: None,
        retry_of_invocation_id: None,
        expected_usage: Some(ExpectedUsage {
            input_tokens: 100,
            output_tokens: 40,
            cache_creation_tokens: 10,
            cache_read_tokens: 5,
            reasoning_tokens: 20,
            embedding_input_count: 0,
            wall_time_ms: 100,
        }),
        baseline_input_tokens: 0,
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens: 0,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    };
    assert_eq!(
        store
            .admit_model_invocation(
                invocation,
                *rsid_store::model_control::registry::lookup(purpose).unwrap(),
                ModelTier::Premium,
                &request
            )
            .unwrap(),
        rsid_store::store::StoreAdmissionOutcome::Admitted(invocation)
    );
    invocation
}

fn counters(store: &Store) -> Vec<i64> {
    store
        .conn
        .query_row(
            "SELECT active_count,input_tokens,output_tokens,cache_creation_tokens,
        cache_read_tokens,reasoning_tokens,embedding_inputs,wall_time_ms FROM model_budget_counters
        WHERE scope_kind='global' AND scope_id='global' AND purpose='__all__'
        AND model_tier='__all__' AND effort='__all__'",
            [],
            |row| (0..8).map(|i| row.get(i)).collect(),
        )
        .unwrap()
}

fn fixture() -> (Store, String) {
    let store = Store::open_in_memory().unwrap();
    let mut session =
        rsid_store::test_support::test_session(Uuid::new_v4(), "/shared/project".into());
    session.status = rsi_common::types::SessionStatus::Running;
    store.insert_session(&session).unwrap();
    let invocation = admit(&store, session.id);
    store
        .set_session_model_invocation(session.id, Some(invocation))
        .unwrap();
    assert!(
        store
            .record_restart_intent(session.id, Uuid::new_v4())
            .unwrap()
    );
    (store, session.id.to_string())
}

fn journal(store: &Store) -> String {
    store.conn.query_row("SELECT json_group_array(json_object('id',id,'state',state,'updated_at',updated_at)) FROM daemon_restart_intents",
        [], |row| row.get(0)).unwrap()
}

#[test]
fn offline_database_open_does_not_migrate_and_dry_connection_refuses_writes() {
    let scratch = crate::test_support::disk_backed_tempdir("offline-attest-database");
    let database = scratch.path().join("fixture.db");
    let schema = {
        let store = Store::open_test_fixture(&database).unwrap();
        store.schema_version().unwrap()
    };
    let observer = Store::open_existing_recovery(&database, false).unwrap();
    assert_eq!(observer.schema_version().unwrap(), schema);
    assert_eq!(observer.conn.total_changes(), 0);
    assert!(
        observer
            .conn
            .execute("UPDATE sessions SET status='Interrupted'", [])
            .is_err()
    );
    drop(observer);
    let writable = Store::open_existing_recovery(&database, true).unwrap();
    assert_eq!(writable.conn.total_changes(), 0);
    writable
        .conn
        .pragma_update(None, "user_version", schema - 1)
        .unwrap();
    drop(writable);
    assert!(Store::open_existing_recovery(&database, true).is_err());
    assert_eq!(
        Store::open_existing_recovery(&database, false)
            .unwrap()
            .schema_version()
            .unwrap(),
        schema - 1
    );
}

#[test]
fn dry_snapshot_is_read_only_stable_and_row_changes_invalidate_confirmation() {
    let (store, session) = fixture();
    let changes = store.conn.total_changes();
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    assert_eq!(
        snapshot(&store, Vec::new()).unwrap().digest,
        reviewed.digest
    );
    assert_eq!(store.conn.total_changes(), changes);
    store
        .conn
        .execute(
            "UPDATE sessions SET retry_count=coalesce(retry_count,0)+1 WHERE id=?1",
            [&session],
        )
        .unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    let changed = snapshot(&store, Vec::new()).unwrap();
    assert!(
        confirm_snapshot(&store, &tx, &reviewed.digest, &changed, || Ok(Vec::new()))
            .unwrap_err()
            .to_string()
            .contains("changed_set")
    );
    tx.rollback().unwrap();
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
}

#[test]
fn exclusive_sandbox_holder_refuses_but_shared_working_directory_is_not_a_root() {
    let (store, session) = fixture();
    let scratch = crate::test_support::disk_backed_tempdir("offline-attest-root");
    let exclusive = scratch.path().join("exclusive");
    let shared = scratch.path().join("shared");
    std::fs::create_dir(&exclusive).unwrap();
    std::fs::create_dir(&shared).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET sandbox_root=?2,working_dir=?3 WHERE id=?1",
            params![session, exclusive.to_str(), shared.to_str()],
        )
        .unwrap();
    let process = Withheld {
        pid: 7,
        start_time_micros: 100,
        executable: None,
        cwd: exclusive.clone(),
    };
    let reviewed = snapshot(&store, vec![process.clone()]).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    assert!(
        confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(vec![
            process.clone()
        ]))
        .unwrap_err()
        .to_string()
        .contains("exclusive_root_holder")
    );
    tx.rollback().unwrap();
    let unrelated = Withheld {
        cwd: shared,
        ..process
    };
    let reviewed = snapshot(&store, vec![unrelated.clone()]).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
        Ok(vec![unrelated.clone()])
    })
    .unwrap();
    tx.commit().unwrap();
    assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
}

#[test]
fn attested_churn_accepts_exit_addition_cwd_change_and_pid_reuse() {
    for change in ["exit", "addition", "cwd", "reuse"] {
        let (store, _) = fixture();
        let scratch = crate::test_support::disk_backed_tempdir("attest-churn");
        let before = Withheld {
            pid: 7,
            start_time_micros: 100,
            executable: None,
            cwd: scratch.path().into(),
        };
        let mut after = before.clone();
        let final_set = match change {
            "exit" => vec![],
            "addition" => {
                after.pid = 8;
                vec![before.clone(), after]
            }
            "cwd" => {
                after.cwd = scratch.path().join("changed");
                std::fs::create_dir(&after.cwd).unwrap();
                vec![after]
            }
            "reuse" => {
                after.start_time_micros = 101;
                vec![after]
            }
            _ => unreachable!(),
        };
        let reviewed = snapshot(&store, vec![before]).unwrap();
        assert_eq!(
            reviewed.state_digest,
            snapshot(&store, final_set.clone()).unwrap().state_digest
        );
        let tx = store.conn.unchecked_transaction().unwrap();
        let audit = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
            Ok(final_set.clone())
        })
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(audit["attestation_scope"], receipt::SCOPE);
        let changes = &audit["process_changes"];
        let expected = match change {
            "exit" => (0, 1, 0),
            "addition" => (1, 0, 0),
            "cwd" => (0, 0, 1),
            "reuse" => (1, 1, 0),
            _ => unreachable!(),
        };
        assert_eq!(
            (
                changes["additions"].as_array().unwrap().len(),
                changes["exits_or_now_foreign"].as_array().unwrap().len(),
                changes["changes"].as_array().unwrap().len()
            ),
            expected
        );
        assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    }
}

#[test]
fn unknown_final_cwd_rolls_back_prepared_accounting_and_settlement() {
    let (store, _) = fixture();
    let accounting = counters(&store);
    let scratch = crate::test_support::disk_backed_tempdir("attest-unknown-cwd");
    // A path the kernel cannot resolve for a reason other than removal stays
    // unproven (an unlinked cwd is resolved by `check_roots`, #1223).
    std::fs::write(scratch.path().join("file"), b"").unwrap();
    let unknown = Withheld {
        pid: 7,
        start_time_micros: 100,
        executable: None,
        cwd: scratch.path().join("file/below"),
    };
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    let mut calls = 0;
    let error = confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || {
        calls += 1;
        Ok(if calls == 1 {
            vec![]
        } else {
            vec![unknown.clone()]
        })
    })
    .unwrap_err();
    assert_eq!(calls, 2);
    assert!(error.to_string().contains("unknown cwd"));
    tx.rollback().unwrap();
    assert_eq!(counters(&store), accounting);
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
}

#[test]
fn successful_attestation_is_scoped_audited_and_preserves_restart_journal() {
    let (store, session) = fixture();
    let invocation = admit(&store, Uuid::parse_str(&session).unwrap());
    assert_eq!(counters(&store), vec![2, 200, 80, 20, 10, 40, 0, 200]);
    store
        .insert_provider_turn_custody(
            &rsid_store::store::provider_turn_custody::NewProviderTurnCustody {
                invocation_id: invocation,
                session_id: Uuid::parse_str(&session).unwrap(),
                spool_dir: "/fixture/attestation-spool".into(),
                worker_scope: None,
                pid: 7,
                start_time: Some(100),
                boot_id: Uuid::new_v4(),
            },
        )
        .unwrap();
    let before = journal(&store);
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    let tx =
        rusqlite::Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
    confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(Vec::new())).unwrap();
    tx.commit().unwrap();
    assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    assert_eq!(journal(&store), before);
    assert_eq!(
        store
            .get_provider_turn_custody(invocation)
            .unwrap()
            .unwrap()
            .state,
        rsid_store::store::provider_turn_custody::ProviderTurnCustodyState::Abandoned
    );
    let provider_status: String = store
        .conn
        .query_row(
            "SELECT status FROM model_invocations WHERE id=?1",
            [invocation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider_status, "failed");
    assert_eq!(counters(&store), vec![0; 8]);
    assert_eq!(
        store
            .get_session(Uuid::parse_str(&session).unwrap())
            .unwrap()
            .unwrap()
            .status,
        rsi_common::types::SessionStatus::Interrupted
    );
    let (key, audit): (String, String) = store
        .conn
        .query_row(
            "SELECT key,value FROM daemon_settings WHERE key LIKE 'recovery_absence_attestation:%'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let audit: Value = serde_json::from_str(&audit).unwrap();
    assert!(Uuid::parse_str(key.strip_prefix("recovery_absence_attestation:").unwrap()).is_ok());
    assert_eq!(audit["digest"], reviewed.digest);
    assert_eq!(audit["actor"], "offline_operator");
    assert_eq!(audit["settlement"], "operator_attested_absence");
    assert_eq!(audit["audit_storage"], "unique_key");
}

#[test]
fn audit_failure_rolls_back_every_scoped_lifecycle_change() {
    let (store, _) = fixture();
    let before = journal(&store);
    let accounting = counters(&store);
    assert_eq!(accounting, vec![1, 100, 40, 10, 5, 20, 0, 100]);
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER fixture_refuse_audit BEFORE INSERT ON daemon_settings
        WHEN NEW.key LIKE 'recovery_absence_attestation:%'
        BEGIN SELECT RAISE(ABORT,'fixture audit failure'); END;",
        )
        .unwrap();
    let reviewed = snapshot(&store, Vec::new()).unwrap();
    let tx = store.conn.unchecked_transaction().unwrap();
    assert!(confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(Vec::new())).is_err());
    tx.rollback().unwrap();
    assert!(crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    assert_eq!(journal(&store), before);
    assert_eq!(counters(&store), accounting);
}

#[test]
fn completed_and_archived_sessions_with_live_custody_preserve_settled_history() {
    for status in [
        rsi_common::types::SessionStatus::Completed,
        rsi_common::types::SessionStatus::Archived,
    ] {
        let (store, session) = fixture();
        let id = Uuid::parse_str(&session).unwrap();
        let invocation = store.session_model_invocation_id(id).unwrap().unwrap();
        store
            .complete_model_invocation(invocation, &Default::default())
            .unwrap();
        store.update_session_status(id, status).unwrap();
        store
            .insert_provider_turn_custody(
                &rsid_store::store::provider_turn_custody::NewProviderTurnCustody {
                    invocation_id: invocation,
                    session_id: id,
                    spool_dir: "/fixture/history-spool".into(),
                    worker_scope: None,
                    pid: 7,
                    start_time: Some(100),
                    boot_id: Uuid::new_v4(),
                },
            )
            .unwrap();
        let session_before = serde_json::to_value(store.get_session(id).unwrap()).unwrap();
        let lifecycle = || {
            store
                .conn
                .query_row(
                    "SELECT status,error_class,completed_at FROM model_invocations WHERE id=?1",
                    [invocation.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        let lifecycle_before = lifecycle();
        assert_eq!(lifecycle_before.0, "completed");
        assert_eq!(lifecycle_before.1, None);
        assert!(!lifecycle_before.2.is_empty());
        let reviewed = snapshot(&store, Vec::new()).unwrap();
        assert!(
            reviewed
                .rows
                .iter()
                .any(|row| row["kind"] == "provider_turn_custody")
        );
        let tx = rusqlite::Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)
            .unwrap();
        confirm_snapshot(&store, &tx, &reviewed.digest, &reviewed, || Ok(Vec::new())).unwrap();
        tx.commit().unwrap();
        assert_eq!(lifecycle(), lifecycle_before);
        assert_eq!(
            serde_json::to_value(store.get_session(id).unwrap()).unwrap(),
            session_before
        );
        assert_eq!(
            store
                .get_provider_turn_custody(invocation)
                .unwrap()
                .unwrap()
                .state,
            rsid_store::store::provider_turn_custody::ProviderTurnCustodyState::Abandoned
        );
        assert_eq!(counters(&store), vec![0; 8]);
        assert!(!crate::process_recovery::needs_cohort_proof(&store, None).unwrap());
    }
}

#[test]
fn unique_audit_key_refuses_collision_without_replacing_the_record() {
    let store = Store::open_in_memory().unwrap();
    let id = Uuid::new_v4();
    let tx = store.conn.unchecked_transaction().unwrap();
    let original =
        serde_json::json!({"settlement":"operator_attested_absence","audit_storage":"unique_key"});
    let at = "2026-11-01T00:00:00.000000000Z";
    Store::insert_recovery_absence_attestation_in_tx(&tx, id, &original, at).unwrap();
    assert!(
        Store::insert_recovery_absence_attestation_in_tx(
            &tx,
            id,
            &serde_json::json!({"replacement":true}),
            at
        )
        .is_err()
    );
    tx.commit().unwrap();
    let value: String = store
        .conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key=?1",
            [format!("recovery_absence_attestation:{id}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&value).unwrap(), original);
}

#[test]
fn an_unlinked_cwd_only_refuses_when_it_holds_a_root_and_other_errors_stay_unproven() {
    let scratch = crate::test_support::disk_backed_tempdir("attest-unlinked-cwd");
    let base = scratch.path().canonicalize().unwrap();
    let process = |cwd: PathBuf| Withheld {
        pid: 7,
        start_time_micros: 1,
        executable: None,
        cwd,
    };
    let root = base.join("root");
    let roots = BTreeSet::from([root.clone()]);
    // Unlinked cwd outside every root: provably not a root holder.
    check_roots(&roots, &[process(base.join("gone/work"))]).unwrap();
    // Unlinked cwd below a removed root still holds that root.
    let error = check_roots(&roots, &[process(root.join("work"))]).unwrap_err();
    assert!(error.to_string().contains("exclusive_root_holder pid 7"));
    // Any other unreadable path stays unproven rather than skipped.
    let file = base.join("file");
    std::fs::write(&file, b"").unwrap();
    let error = check_roots(&roots, &[process(file.join("below"))]).unwrap_err();
    assert!(error.to_string().contains("unknown cwd pid 7"));
}

#[cfg(unix)]
#[test]
fn an_unlinked_cwd_behind_a_dangling_prefix_symlink_is_never_cleared_past_a_root() {
    use std::os::unix::fs::symlink;
    // Invariant (#1223 residual, hub #6479): an unlinked cwd is never allowed
    // past a live exclusive root because a prefix symlink that was live when
    // the process chdir'd is dangling now. A live symlink still resolves.
    let scratch = crate::test_support::disk_backed_tempdir("attest-dangling-cwd");
    let base = scratch.path().canonicalize().unwrap();
    let process = |cwd: PathBuf| Withheld {
        pid: 9,
        start_time_micros: 1,
        executable: None,
        cwd,
    };
    let real = base.join("real");
    std::fs::create_dir(&real).unwrap();
    // The root is recorded under its canonical spelling and is later removed;
    // the symlink outside it survives and now dangles.
    let root = real.join("root");
    let roots = BTreeSet::from([root.clone()]);
    symlink(&root, base.join("link")).unwrap();
    let error = check_roots(&roots, &[process(base.join("link/work"))]).unwrap_err();
    assert!(
        error.to_string().contains("cwd aliasing unproven pid 9"),
        "{error}"
    );
    // The dangling symlink itself as the cwd spelling is equally unproven.
    let error = check_roots(&roots, &[process(base.join("link"))]).unwrap_err();
    assert!(error.to_string().contains("cwd aliasing unproven pid 9"));
    // A live symlink to the root's parent still resolves to the holder.
    symlink(&real, base.join("live")).unwrap();
    let error = check_roots(&roots, &[process(base.join("live/root/work"))]).unwrap_err();
    assert!(error.to_string().contains("exclusive_root_holder pid 9"));
    // A live symlink to elsewhere resolves outside every root and stays allowed.
    let other = base.join("other");
    std::fs::create_dir(&other).unwrap();
    symlink(&other, base.join("elsewhere")).unwrap();
    check_roots(&roots, &[process(base.join("elsewhere/gone/work"))]).unwrap();
}
