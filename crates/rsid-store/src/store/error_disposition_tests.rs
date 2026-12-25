use super::*;
use crate::test_support::test_session;
use rsi_common::types::Session;
use std::path::PathBuf;

fn failed(store: &Store, status: SessionStatus, reason: Option<&str>, turns: u32) -> Session {
    let mut s = test_session(Uuid::new_v4(), PathBuf::from("/var/tmp/error-disposition"));
    s.status = status;
    s.stop_reason = reason.map(str::to_string);
    s.claude_session_id = None;
    s.turn_count = Some(turns);
    s.num_turns = Some(turns);
    s.retry_attempt = None;
    s.max_retries = None;
    s.updated_at = Utc::now() - chrono::Duration::hours(48);
    store.insert_session(&s).unwrap();
    s
}

fn apply(store: &Store, s: &Session, work: &WorkEvidence, draining: bool) -> Disposition {
    let now = Utc::now();
    let Some(facts) = store.error_disposition_facts(s.id, now).unwrap() else {
        return Disposition::Hold;
    };
    store
        .apply_error_disposition(
            &facts,
            work,
            &|_, _, _, _, _| Err(None),
            3,
            15,
            draining,
            now,
        )
        .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn never_started_is_soft_deleted_with_diagnosis_once() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Failed,
        Some("provider_spawn_failed"),
        0,
    );
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Delete
    );
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Deleted
    );
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Hold
    );
    let events = store.load_events(s.id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].metadata.as_ref().unwrap()["error_disposition"]["rule"],
        "Delete"
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT count(*) FROM friction_events WHERE session_id=?1",
                [s.id.to_string()],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn restart_interruption_resumes_once_and_drain_holds_without_spending() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("daemon_restart_resume:dispatch_failed"),
        5,
    );
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), true),
        Disposition::Hold
    );
    assert_eq!(store.list_scheduled_jobs().unwrap().len(), 0);
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Resume
    );
    let jobs = store.list_scheduled_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].wake_mode, WakeMode::Resume);
    assert_eq!(jobs[0].wake_session_id, Some(s.id));
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Hold
    );
    let facts = store
        .error_disposition_facts(s.id, Utc::now())
        .unwrap()
        .unwrap();
    assert_eq!(facts.attempts.len(), 1);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn final_failure_archives_and_keeps_preservation_ref_in_diagnosis() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(&store, SessionStatus::Failed, Some("model_unsupported"), 23);
    let reference = format!("refs/seed/preserved/{}", s.id);
    let work = WorkEvidence {
        commits: true,
        preserved_ref: Some(reference.clone()),
        ..Default::default()
    };
    assert_eq!(apply(&store, &s, &work, false), Disposition::Archive);
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Archived
    );
    assert_eq!(
        store.load_events(s.id).unwrap()[0]
            .metadata
            .as_ref()
            .unwrap()["error_disposition"]["preserved_ref"],
        reference
    );
    assert_eq!(apply(&store, &s, &work, false), Disposition::Hold);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn superseded_non_tip_archives_after_grace() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(&store, SessionStatus::Interrupted, None, 0);
    let mut successor = test_session(Uuid::new_v4(), s.working_dir.clone());
    successor.continued_from = Some(s.id);
    store.insert_session(&successor).unwrap();
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Superseded
    );
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Archived
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn human_gates_eval_retry_and_containers_remain_with_their_owners() {
    let store = Store::open_in_memory().unwrap();
    for mode in ["eval", "retry", "pause", "question", "container"] {
        let mut s = failed(&store, SessionStatus::Failed, Some("model_unsupported"), 0);
        match mode {
            "eval" => store
                .conn
                .execute(
                    "UPDATE sessions SET is_eval=1 WHERE id=?1",
                    [s.id.to_string()],
                )
                .unwrap(),
            "retry" => store
                .conn
                .execute(
                    "UPDATE sessions SET max_retries=3,retry_attempt=0 WHERE id=?1",
                    [s.id.to_string()],
                )
                .unwrap(),
            "pause" => {
                store
                    .set_daemon_setting(&format!("manager_operator_pause:{}", s.id), "true")
                    .unwrap();
                0
            }
            "question" => {
                store
                    .update_session_pending_question_json(s.id, Some(r#"{"questions":[]}"#))
                    .unwrap();
                0
            }
            "container" => {
                s.session_kind = rsi_common::types::SessionKind::Epic;
                store
                    .conn
                    .execute(
                        "UPDATE sessions SET session_kind='Epic' WHERE id=?1",
                        [s.id.to_string()],
                    )
                    .unwrap()
            }
            _ => unreachable!(),
        };
        assert_eq!(
            apply(&store, &s, &WorkEvidence::default(), false),
            Disposition::Hold,
            "{mode}"
        );
        assert_eq!(
            store.get_session(s.id).unwrap().unwrap().status,
            SessionStatus::Failed
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn unclassified_produces_one_manager_notice_and_protected_seats_survive() {
    use crate::store::manager_coordinator::tests::fixture;
    use rsi_common::harness_manager_v2::ManagerPolicyV2;
    let store = Store::open_in_memory().unwrap();
    let (config, lead) = fixture(&store, ManagerPolicyV2::default());
    let mut s = failed(&store, SessionStatus::Interrupted, None, 3);
    s.project_id = Some(config.project_id);
    store
        .conn
        .execute(
            "UPDATE sessions SET project_id=?2 WHERE id=?1",
            params![s.id.to_string(), config.project_id.to_string()],
        )
        .unwrap();
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Notice
    );
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Hold
    );
    let notices: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE subject_id=?1",
            [format!("error_disposition:{}", s.id)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(notices, 1);
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    // The shared manager fixture starts with an open retry budget. Exhaust it
    // so this assertion specifically exercises protected seats, not retry ownership.
    for id in [lead.id, config.current_session_id.unwrap()] {
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Failed',stop_reason='model_unsupported',
                    max_retries=0,retry_attempt=0 WHERE id=?1",
                [id.to_string()],
            )
            .unwrap();
        let facts = store
            .error_disposition_facts(id, Utc::now())
            .unwrap()
            .unwrap();
        assert!(facts.protected);
        assert_eq!(
            facts.classify(&WorkEvidence::default(), 3, Utc::now()),
            Disposition::Notice
        );
        assert_eq!(
            store.get_session(id).unwrap().unwrap().status,
            SessionStatus::Failed
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn budget_spent_settled_and_landed_work_archive_instead_of_resuming() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("daemon_restart_resume:dispatch_failed"),
        4,
    );
    let now = Utc::now();
    let mut facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
    facts.attempts = vec![now; 3];
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::Archive
    );
    facts.attempts.clear();
    facts.settled = true;
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::Archive
    );
    facts.settled = false;
    assert_eq!(
        facts.classify(
            &WorkEvidence {
                commits: true,
                landed: true,
                ..Default::default()
            },
            3,
            now
        ),
        Disposition::Archive
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn page_is_bounded_and_uses_cursor_and_grace() {
    let store = Store::open_in_memory().unwrap();
    for _ in 0..PAGE_SIZE + 3 {
        failed(&store, SessionStatus::Failed, None, 0);
    }
    let now = Utc::now();
    let page = store
        .error_disposition_page(None, now - chrono::Duration::minutes(15))
        .unwrap();
    assert_eq!(page.len(), PAGE_SIZE);
    let tail = store
        .error_disposition_page(page.last().copied(), now)
        .unwrap();
    assert_eq!(tail.len(), 3);
    assert_eq!(
        store
            .error_disposition_page(None, now - chrono::Duration::days(3))
            .unwrap()
            .len(),
        0
    );
}

/// #3800: an 84-day-old Interrupted session with no stop reason, no work to
/// keep and no owner is archived as stale, not paged; the same session with
/// preserved, dirty or unlanded work, or still inside the age window, still
/// pages the manager.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_stale_errored_session_with_nothing_to_keep_is_archived_not_paged_3800() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(&store, SessionStatus::Interrupted, None, 9);
    let now = Utc::now();
    let mut facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
    // Inside the window it is unclassified: the manager hears of it.
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::Notice
    );
    facts.terminal_at = now - chrono::Duration::days(84);
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::Archive
    );
    assert_eq!(
        facts.classify(
            &WorkEvidence {
                commits: true,
                landed: true,
                ..Default::default()
            },
            3,
            now
        ),
        Disposition::Archive,
        "landed work leaves nothing to keep"
    );
    for work in [
        WorkEvidence {
            preserved_ref: Some("refs/seed/preserved/x".into()),
            ..Default::default()
        },
        WorkEvidence {
            dirty: true,
            ..Default::default()
        },
        WorkEvidence {
            commits: true,
            ..Default::default()
        },
    ] {
        assert_eq!(
            facts.classify(&work, 3, now),
            Disposition::Notice,
            "{work:?} still pages"
        );
    }
    facts.terminal_at = now - chrono::Duration::days(STALE_ERROR_AGE_DAYS - 1);
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::Notice
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_launch_revoked_by_a_policy_change_before_any_work_is_archived_not_paged_7700() {
    let store = Store::open_in_memory().unwrap();
    let now = Utc::now();
    for (reason, turns) in [
        (
            "daemon_dispatch_failure:launch_dispatch_authority_revoked",
            1,
        ),
        ("sandbox_custody:manager_action_launch_unconfirmed", 0),
    ] {
        let s = failed(&store, SessionStatus::Interrupted, Some(reason), turns);
        let mut facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
        facts.session.claude_session_id = Some("dispatched".into());
        assert!(facts.launch_revoked_before_work());
        let commits = WorkEvidence {
            commits: true,
            ..Default::default()
        };
        assert_eq!(
            facts.classify(&commits, 3, now),
            Disposition::Archive,
            "{reason}"
        );
        let unknown = WorkEvidence {
            unknown: true,
            ..Default::default()
        };
        assert_eq!(
            facts.classify(&unknown, 3, now),
            Disposition::Notice,
            "{reason}"
        );
        let dirty = WorkEvidence {
            dirty: true,
            ..Default::default()
        };
        assert_eq!(
            facts.classify(&dirty, 3, now),
            Disposition::Notice,
            "{reason}"
        );
        facts.protected = true;
        assert_eq!(
            facts.classify(&WorkEvidence::default(), 3, now),
            Disposition::Notice,
            "{reason}"
        );
        facts.protected = false;
        facts.turns = 2;
        assert!(!facts.launch_revoked_before_work());
        assert_eq!(
            facts.classify(&WorkEvidence::default(), 3, now),
            Disposition::Notice,
            "{reason}: a session that worked is not covered"
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_provider_refused_launch_configuration_is_archived_not_paged_8786() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Failed,
        Some(crate::store_support::provider_defaults::AGY_INVALID_MODEL_SELECTION_STOP_REASON),
        1,
    );
    let now = Utc::now();
    let facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
    assert!(facts.launch_revoked_before_work());
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::Archive
    );
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Archived
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn applying_a_revoked_launch_archives_it_without_a_manager_notice_7700() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("daemon_dispatch_failure:launch_dispatch_authority_revoked"),
        1,
    );
    let work = WorkEvidence {
        commits: true,
        preserved_ref: Some(format!("refs/seed/preserved/{}", s.id)),
        ..Default::default()
    };
    assert_eq!(apply(&store, &s, &work, false), Disposition::Archive);
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Archived
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT count(*) FROM daemon_settings WHERE key=?1",
                [format!("error_disposition_notice:{}", s.id)],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn credit_exhausted_stop_gets_one_typed_notice_naming_the_route_8185() {
    use crate::store::manager_coordinator::tests::fixture;
    use rsi_common::harness_manager_v2::ManagerPolicyV2;
    let store = Store::open_in_memory().unwrap();
    let (config, _lead) = fixture(&store, ManagerPolicyV2::default());
    let s = failed(
        &store,
        SessionStatus::Failed,
        Some("provider_error:harness:credit_exhausted:credit_exhausted"),
        0,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET project_id=?2,model='claude-fable-5-2' WHERE id=?1",
            params![s.id.to_string(), config.project_id.to_string()],
        )
        .unwrap();
    let now = Utc::now();
    let facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
    assert_eq!(facts.credit_exhausted_key_class(), Some("credit_exhausted"));
    assert_eq!(
        facts.classify(&WorkEvidence::default(), 3, now),
        Disposition::CreditExhausted
    );
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::CreditExhausted
    );
    let state: String = store
        .conn
        .query_row(
            "SELECT state_json FROM harness_manager_notices WHERE subject_id=?1",
            [format!("error_disposition:{}", s.id)],
            |r| r.get(0),
        )
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    assert_eq!(state["diagnosis"]["rule"], "CreditExhausted");
    assert_eq!(
        state["diagnosis"]["credit_exhausted"]["route"],
        "claude-fable-5-2"
    );
    assert_eq!(state["diagnosis"]["credit_exhausted"]["retryable"], false);
    assert!(
        state["detail"]
            .as_str()
            .unwrap()
            .starts_with("Credit exhausted: Do not retry on claude-fable-5-2")
    );
    assert_ne!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::CreditExhausted
    );
    let notices: i64 = store
        .conn
        .query_row(
            "SELECT count(*) FROM harness_manager_notices WHERE subject_id=?1",
            [format!("error_disposition:{}", s.id)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(notices, 1);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn credit_exhausted_key_class_reads_only_the_credit_stop_shapes_8185() {
    let store = Store::open_in_memory().unwrap();
    for (stop, expected) in [
        (
            "provider_error:harness:credit_exhausted:credit_exhausted",
            Some("credit_exhausted"),
        ),
        ("provider_error:credit_exhausted", Some("credit_exhausted")),
        ("provider_error:harness:rate_limited:rate_limited", None),
        ("provider_error:harness:credit_exhaustedX", None),
        ("model_unsupported", None),
    ] {
        let s = failed(&store, SessionStatus::Failed, Some(stop), 1);
        let facts = store
            .error_disposition_facts(s.id, Utc::now())
            .unwrap()
            .unwrap();
        assert_eq!(facts.credit_exhausted_key_class(), expected, "{stop}");
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn stream_credit_exhausted_gets_the_same_disposition_through_classify_stop_reason_8298() {
    use crate::store::provider_status::{ProviderErrorKind, classify_stop_reason};
    let store = Store::open_in_memory().unwrap();
    let now = Utc::now();
    let mut dispositions = Vec::new();
    for stop in [
        "provider_error:harness:credit_exhausted:credit_exhausted",
        "provider_error:harness:credit_exhausted:stream_credit_exhausted",
        "provider_error:harness:stream_credit_exhausted",
    ] {
        assert_eq!(classify_stop_reason(stop), Some(ProviderErrorKind::Credit));
        let s = failed(&store, SessionStatus::Failed, Some(stop), 0);
        let facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
        assert!(facts.credit_exhausted_key_class().is_some(), "{stop}");
        dispositions.push(facts.classify(&WorkEvidence::default(), 3, now));
    }
    assert_eq!(dispositions, vec![Disposition::CreditExhausted; 3]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn credit_exhausted_notice_names_an_alternative_route_8298() {
    use crate::store::manager_coordinator::tests::fixture;
    use rsi_common::harness_manager_v2::ManagerPolicyV2;
    let store = Store::open_in_memory().unwrap();
    let (config, _lead) = fixture(&store, ManagerPolicyV2::default());
    let s = failed(
        &store,
        SessionStatus::Failed,
        Some("provider_error:harness:stream_credit_exhausted"),
        0,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET project_id=?2 WHERE id=?1",
            params![s.id.to_string(), config.project_id.to_string()],
        )
        .unwrap();
    assert_eq!(
        apply(&store, &s, &WorkEvidence::default(), false),
        Disposition::CreditExhausted
    );
    let state: String = store
        .conn
        .query_row(
            "SELECT state_json FROM harness_manager_notices WHERE subject_id=?1",
            [format!("error_disposition:{}", s.id)],
            |r| r.get(0),
        )
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    let detail = state["detail"].as_str().unwrap();
    assert!(detail.contains("Claude Code or Codex seat"), "{detail}");
    assert!(detail.contains("OpenRouter"), "{detail}");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_graph_cancelled_node_session_with_unreadable_git_evidence_archives_without_a_notice_8193() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:graph_cancel"),
        14,
    );
    let unknown = WorkEvidence {
        unknown: true,
        ..Default::default()
    };
    assert_eq!(apply(&store, &s, &unknown, false), Disposition::Archive);
    assert_eq!(
        store.get_session(s.id).unwrap().unwrap().status,
        SessionStatus::Archived
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT count(*) FROM daemon_settings WHERE key=?1",
                [format!("error_disposition_notice:{}", s.id)],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn only_a_cancelled_unprotected_node_skips_the_unknown_evidence_notice_8193() {
    let store = Store::open_in_memory().unwrap();
    let now = Utc::now();
    let unknown = WorkEvidence {
        unknown: true,
        ..Default::default()
    };
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:other"),
        14,
    );
    let mut facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
    assert!(!facts.cancelled_node());
    assert_eq!(facts.classify(&unknown, 3, now), Disposition::Notice);
    facts.node_attempt_settled = true;
    assert!(facts.cancelled_node());
    assert_eq!(facts.classify(&unknown, 3, now), Disposition::Archive);
    facts.protected = true;
    assert_eq!(facts.classify(&unknown, 3, now), Disposition::Notice);
    facts.protected = false;
    facts.session.status = SessionStatus::Failed;
    assert!(!facts.cancelled_node());
    assert_eq!(facts.classify(&unknown, 3, now), Disposition::Notice);
}

fn seat_project(store: &Store) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    store
        .insert_project(&rsi_common::types::Project {
            id,
            name: format!("seat {id}"),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    id
}

fn appoint(store: &Store, project: Uuid, seat: Uuid) {
    let expected_row_version = store
        .get_harness_manager(project)
        .unwrap()
        .map_or(0, |config| config.row_version);
    store
        .configure_harness_manager(
            &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: seat,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version,
            },
        )
        .unwrap();
}

fn interrupted_seat(store: &Store, project: Uuid) -> Session {
    let s = failed(
        store,
        SessionStatus::Interrupted,
        Some("daemon_restart_resume:dispatch_failed"),
        5,
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET project_id=?2 WHERE id=?1",
            params![s.id.to_string(), project.to_string()],
        )
        .unwrap();
    s
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_interrupted_manager_whose_seat_moved_is_not_resumed_9218() {
    let store = Store::open_in_memory().unwrap();
    let project = seat_project(&store);
    let old = interrupted_seat(&store, project);
    appoint(&store, project, old.id);
    let facts = store
        .error_disposition_facts(old.id, Utc::now())
        .unwrap()
        .unwrap();
    assert!(!facts.seat_displaced);

    let successor = interrupted_seat(&store, project);
    appoint(&store, project, successor.id);
    let facts = store
        .error_disposition_facts(old.id, Utc::now())
        .unwrap()
        .unwrap();
    assert!(facts.seat_displaced);
    assert_ne!(
        facts.classify(&WorkEvidence::default(), 3, Utc::now()),
        Disposition::Resume
    );
    assert_ne!(
        apply(&store, &old, &WorkEvidence::default(), false),
        Disposition::Resume
    );
    assert!(
        store
            .list_scheduled_jobs()
            .unwrap()
            .iter()
            .all(|job| job.wake_session_id != Some(old.id))
    );

    let queued_at = Utc::now();
    let wake = ScheduledJob {
        id: recovery_job_id(old.id, queued_at),
        name: "Error disposition".into(),
        message: String::new(),
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: queued_at,
        },
        last_fired_at: None,
        next_fire_at: queued_at,
        enabled: true,
        working_dir: None,
        provider: None,
        model: None,
        project_id: Some(project),
        created_at: queued_at,
        updated_at: queued_at,
        wake_mode: WakeMode::Resume,
        wake_session_id: Some(old.id),
    };
    assert!(store.check_error_disposition_scope(&wake).is_err());

    appoint(&store, project, old.id);
    let facts = store
        .error_disposition_facts(old.id, Utc::now())
        .unwrap()
        .unwrap();
    assert!(!facts.seat_displaced);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_interrupted_manager_that_still_holds_its_seat_is_resumed_9218() {
    let store = Store::open_in_memory().unwrap();
    let project = seat_project(&store);
    let seat = interrupted_seat(&store, project);
    appoint(&store, project, seat.id);
    assert_eq!(
        apply(&store, &seat, &WorkEvidence::default(), false),
        Disposition::Resume
    );
    assert!(
        store
            .list_scheduled_jobs()
            .unwrap()
            .iter()
            .any(|job| job.wake_session_id == Some(seat.id))
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn auto_archive_provenance_admits_only_prior_cursor_and_rejects_extra_events_or_human_archive_8763()
{
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:operator"),
        4,
    );
    for seq in 0..=2 {
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: s.id,
                sequence: seq,
                event_type: EventType::Message,
                role: Some(rsi_common::types::Role::User),
                content: format!("turn {seq}"),
                created_at: chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                offload_id: None,
                tool_name: None,
                tool_input: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
    }

    assert_eq!(
        apply(
            &store,
            &s,
            &WorkEvidence {
                dirty: true,
                ..Default::default()
            },
            false
        ),
        Disposition::Archive
    );
    let prior_status = store
        .error_disposition_archive_restorable_for_cursor(s.id, 2)
        .unwrap()
        .expect("prior cursor immediately before auto-archive must be restorable");
    assert_eq!(prior_status, SessionStatus::Interrupted);
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(s.id, 3)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(s.id, 1)
            .unwrap()
            .is_none()
    );

    store
        .insert_event(&ConversationEvent {
            id: 0,
            session_id: s.id,
            sequence: 4,
            event_type: EventType::System,
            role: None,
            content: "unrelated later event".into(),
            created_at: Utc::now(),
            offload_id: None,
            tool_name: None,
            tool_input: None,
            tool_use_id: None,
            metadata: None,
        })
        .unwrap();
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(s.id, 2)
            .unwrap()
            .is_none()
    );

    let human = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:operator"),
        4,
    );
    store
        .archive_and_resolve_c5_autofile_pending(human.id)
        .unwrap();
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(human.id, 0)
            .unwrap()
            .is_none()
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn failed_sandbox_cleanup_is_never_auto_restored_9251() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:operator"),
        4,
    );
    assert_eq!(
        apply(
            &store,
            &s,
            &WorkEvidence {
                dirty: true,
                ..Default::default()
            },
            false
        ),
        Disposition::Archive
    );
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(s.id, 0)
            .unwrap()
            .is_some(),
        "the automatic archive itself is restorable"
    );
    store
        .conn
        .execute(
            "UPDATE sessions SET sandbox_cleanup_state='Failed' WHERE id=?1",
            [s.id.to_string()],
        )
        .unwrap();
    assert!(
        store
            .error_disposition_archive_restorable_for_cursor(s.id, 0)
            .unwrap()
            .is_none(),
        "a Failed sandbox cleanup leaves the on-disk state unknown"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn purge_drops_the_auto_archive_provenance_row_9251() {
    let store = Store::open_in_memory().unwrap();
    let s = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:operator"),
        4,
    );
    assert_eq!(
        apply(
            &store,
            &s,
            &WorkEvidence {
                dirty: true,
                ..Default::default()
            },
            false
        ),
        Disposition::Archive
    );
    let key = crate::store::error_disposition::error_disposition_archived_key(s.id);
    assert!(store.get_daemon_setting(&key).unwrap().is_some());
    store.purge_session(s.id).unwrap();
    assert!(
        store.get_daemon_setting(&key).unwrap().is_none(),
        "a purged session leaves no automatic-archive provenance row"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn continuation_effect_claim_before_disposition_holds_disposition_8763() {
    use crate::store::manager_actions::fence::ContinuationAuthorityV1;

    let store = Store::open_in_memory().unwrap();
    let caller = test_session(Uuid::new_v4(), PathBuf::from("/var/tmp/error-disposition"));
    store.insert_session(&caller).unwrap();
    let mut child = failed(
        &store,
        SessionStatus::Interrupted,
        Some("interrupted:operator"),
        4,
    );
    child.parent_id = Some(caller.id);
    store
        .conn
        .execute(
            "UPDATE sessions SET parent_id=?1 WHERE id=?2",
            params![caller.id.to_string(), child.id.to_string()],
        )
        .unwrap();
    let now = Utc::now();
    let snapshot = store
        .error_disposition_facts(child.id, now)
        .unwrap()
        .unwrap();
    let fence = store
        .capture_continuation_fence(
            child.id,
            ContinuationAuthorityV1::AgentChild { caller: caller.id },
        )
        .unwrap()
        .unwrap();
    store.claim_continuation_effect(&fence, &[]).unwrap();

    assert_eq!(
        store
            .apply_error_disposition(
                &snapshot,
                &WorkEvidence {
                    dirty: true,
                    ..Default::default()
                },
                &|_, _, _, _, _| Err(None),
                3,
                15,
                false,
                now,
            )
            .unwrap(),
        Disposition::Hold
    );
    assert_eq!(
        store.get_session(child.id).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert!(store.load_events(child.id).unwrap().is_empty());
}
