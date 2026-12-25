//! #6973: the error disposition never archives a transiently failed
//! Issue-bound worker without telling the manager seat.
use super::*;
use crate::store::error_disposition::Disposition;
use crate::store::manager_actions::ACTION_KIND;
use crate::store::manager_coordinator::tests::fixture;
use crate::test_support::test_session;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::ManagerPolicyV2;
use rsi_common::topology_agent::AgentTopologyExecuteRequestV1;
use rsi_common::types::NewIssue;
use rsi_common::types::{Session, SessionProvider, SessionStatus};
use std::path::PathBuf;

struct World {
    store: Store,
    config: HarnessManagerConfigV1,
}

impl World {
    fn new() -> Self {
        let store = Store::open_in_memory().unwrap();
        let (config, _lead) = fixture(&store, ManagerPolicyV2::default());
        Self { store, config }
    }

    /// An Issue of `project` in `InProgress`, as a worker launch leaves it.
    fn issue(&self, project: Uuid) -> (Uuid, i64) {
        let issue = self
            .store
            .create_issue(&NewIssue {
                project_id: project,
                title: "stranded Issue".into(),
                body: String::new(),
                priority: None,
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
        self.store
            .update_issue_status(issue.id, IssueStatus::InProgress)
            .unwrap();
        (issue.id, issue.display_number)
    }

    /// A worker in `project`, ended with these reasons at a fixed past time.
    fn worker(
        &self,
        project: Uuid,
        status: SessionStatus,
        terminal: Option<&str>,
        stop: Option<&str>,
    ) -> Session {
        let mut s = test_session(Uuid::new_v4(), PathBuf::from("/var/tmp/stranded-worker"));
        s.project_id = Some(project);
        s.status = status;
        s.provider = SessionProvider::Claude;
        s.model = Some("claude-opus-5-5".into());
        s.effort = Some("high".into());
        s.terminal_reason = terminal.map(str::to_string);
        s.stop_reason = stop.map(str::to_string);
        s.claude_session_id = None;
        s.turn_count = Some(39);
        s.num_turns = Some(39);
        s.retry_attempt = None;
        s.max_retries = None;
        s.updated_at = DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        self.store.insert_session(&s).unwrap();
        s
    }

    fn bind(&self, project: Uuid, issue: (Uuid, i64), worker: Uuid, state: &str) {
        self.bind_launch(project, issue, Some(worker), state);
    }

    fn bind_launch(&self, project: Uuid, issue: (Uuid, i64), worker: Option<Uuid>, state: &str) {
        let manager = self.config.manager_session_id;
        let payload = json!({
            "origin": {"origin": "agent", "caller": manager.to_string()},
            "request": {"operation": {"action": "create_session"}},
            "issue_binding": {"issue_id": issue.0.to_string(), "display_number": issue.1},
        });
        let operation = Uuid::new_v4().to_string();
        let at = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.store
            .conn
            .execute(
                "INSERT INTO harness_manager_v2_operations(id,project_id,manager_session_id,
                    scope_version,policy_version,idempotency_key,fingerprint,kind,payload_json,
                    state,target_session_id,outcome_json,not_before,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,1,?1,'fixture',?5,?6,?7,?8,'{}',?9,?9,?9)",
                params![
                    operation,
                    project.to_string(),
                    manager.to_string(),
                    self.config.row_version,
                    ACTION_KIND,
                    payload.to_string(),
                    state,
                    worker.map(|w| w.to_string()),
                    at
                ],
            )
            .unwrap();
    }

    fn apply(&self, s: &Session, work: &WorkEvidence) -> Disposition {
        self.apply_with(s, work, &|_, _, issue, base, key| {
            serde_json::to_value(AgentTopologyExecuteRequestV1 {
                topology_id: Uuid::from_u128(7),
                expected_digest: format!("sha256:{}", "a".repeat(64)),
                epic_id: Uuid::from_u128(8),
                inputs: json!({"issue": issue.display_number}),
                base_commit: base,
                idempotency_key: key,
                project_id: None,
                on_call: None,
                supersedes_execution: None,
                wake: None,
                launch: None,
            })
            .map_err(|_| None)
        })
    }

    fn apply_with(
        &self,
        s: &Session,
        work: &WorkEvidence,
        stranded: &StrandedRequest<'_>,
    ) -> Disposition {
        let now = Utc::now();
        let Some(facts) = self.store.error_disposition_facts(s.id, now).unwrap() else {
            return Disposition::Hold;
        };
        self.store
            .apply_error_disposition(&facts, work, stranded, 3, 15, false, now)
            .unwrap()
    }

    fn notices(&self, worker: Uuid) -> Vec<Value> {
        let mut stmt = self
            .store
            .conn
            .prepare(
                "SELECT state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id=?1 ORDER BY sequence",
            )
            .unwrap();
        stmt.query_map([format!("{ISSUE_WORKER_STRANDED_PREFIX}{worker}")], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
        .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
        .collect()
    }

    fn status(&self, s: &Session) -> SessionStatus {
        self.store.get_session(s.id).unwrap().unwrap().status
    }
}

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn unlanded(worker: Uuid, commits: u64) -> WorkEvidence {
    WorkEvidence {
        commits: true,
        preserved_ref: Some(format!("refs/seed/preserved/{worker}")),
        unlanded_commits: Some(commits),
        unlanded_head: Some(HEAD.to_owned()),
        ..Default::default()
    }
}

/// The #6752 shape: Claude `api_error` with stop reason `success`, three
/// unlanded commits, archived by the final-failure rule.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_api_error_archive_tells_the_seat_once_with_issue_worker_ref_commits_and_call() {
    let world = World::new();
    let project = world.config.project_id;
    let issue = world.issue(project);
    let s = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, issue, s.id, "succeeded");
    let work = unlanded(s.id, 3);

    assert_eq!(world.apply(&s, &work), Disposition::Archive);
    assert_eq!(world.status(&s), SessionStatus::Archived);
    let notices = world.notices(s.id);
    assert_eq!(notices.len(), 1);
    let record = &notices[0];
    assert_eq!(record["record_kind"], ISSUE_WORKER_STRANDED);
    assert_eq!(record["issue"], issue.1);
    assert_eq!(record["issue_id"], issue.0.to_string());
    assert_eq!(record["worker_session_id"], s.id.to_string());
    assert_eq!(
        record["preserved_ref"],
        format!("refs/seed/preserved/{}", s.id)
    );
    assert_eq!(record["unlanded_commits"], 3);
    assert_eq!(record["terminal_reason"], "api_error");
    let call = &record["continue_with"];
    assert_eq!(call["verb"], "AgentTopologyExecute");
    let emitted: AgentTopologyExecuteRequestV1 =
        serde_json::from_value(call["request"].clone()).unwrap();
    assert_eq!(emitted.validate(), Ok(()));
    assert_eq!(call["request"]["inputs"]["issue"], issue.1);
    assert_eq!(call["request"]["base_commit"], HEAD);
    assert_eq!(
        call["request"]["idempotency_key"],
        format!("stranded-continue-{}", s.id)
    );
    let detail = record["detail"].as_str().unwrap();
    assert!(detail.contains(&format!("Issue #{}", issue.1)), "{detail}");
    assert!(
        detail.contains("3 commit(s) not on origin/rolling"),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("AgentTopologyExecute {}", call["request"])),
        "{detail}"
    );
    // The diagnosis event names the notice, and the seat sees it as
    // actionable through the carried project subject list.
    let events = world.store.load_events(s.id).unwrap();
    assert_eq!(
        events.last().unwrap().metadata.as_ref().unwrap()["error_disposition"]["stranded_issue_notice"],
        true
    );

    // A later pass finds the archived worker settled; still one notice.
    assert_eq!(world.apply(&s, &work), Disposition::Hold);
    assert_eq!(world.notices(s.id).len(), 1);
}

/// A seatless project cannot be told: the archive waits for a seat, and the
/// first pass after an appointment both archives and tells it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn with_no_seat_to_tell_the_archive_is_held_until_one_is_appointed() {
    let world = World::new();
    let project = world.config.project_id;
    let issue = world.issue(project);
    let s = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, issue, s.id, "succeeded");
    let seat = world.config.current_session_id.unwrap();
    world
        .store
        .conn
        .execute(
            "UPDATE sessions SET status='Archived' WHERE id=?1",
            [seat.to_string()],
        )
        .unwrap();
    let work = unlanded(s.id, 1);

    assert_eq!(world.apply(&s, &work), Disposition::Hold);
    assert_eq!(world.status(&s), SessionStatus::Failed);

    world
        .store
        .conn
        .execute(
            "UPDATE sessions SET status='Completed' WHERE id=?1",
            [seat.to_string()],
        )
        .unwrap();
    assert_eq!(world.apply(&s, &work), Disposition::Archive);
    assert_eq!(world.status(&s), SessionStatus::Archived);
    assert_eq!(world.notices(s.id).len(), 1);
}

/// Refusals, owner stops, unbound sessions and Issues another worker holds
/// are archived exactly as before, with no stranded notice.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn refusals_owner_stops_unbound_and_held_issues_archive_without_the_notice() {
    let world = World::new();
    let project = world.config.project_id;

    let refused = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some(crate::store_support::provider_defaults::PROVIDER_LOGIN_REQUIRED_STOP_REASON),
    );
    world.bind(project, world.issue(project), refused.id, "succeeded");

    let halted = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("manager_halt"),
    );
    world.bind(project, world.issue(project), halted.id, "succeeded");

    let unbound = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );

    let held_issue = world.issue(project);
    let replaced = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, held_issue, replaced.id, "succeeded");
    let successor = world.worker(project, SessionStatus::Running, None, None);
    world.bind(project, held_issue, successor.id, "succeeded");

    for s in [&refused, &halted, &unbound, &replaced] {
        assert_eq!(world.apply(s, &unlanded(s.id, 2)), Disposition::Archive);
        assert_eq!(world.status(s), SessionStatus::Archived);
        assert_eq!(world.notices(s.id).len(), 0, "{}", s.id);
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn the_transient_provider_predicate_names_api_error_but_not_refusals() {
    let world = World::new();
    let project = world.config.project_id;
    let now = Utc::now();
    let facts = |terminal: Option<&str>, stop: Option<&str>| {
        let s = world.worker(project, SessionStatus::Failed, terminal, stop);
        world
            .store
            .error_disposition_facts(s.id, now)
            .unwrap()
            .unwrap()
    };
    for (terminal, stop) in [
        (Some("api_error"), Some("success")),
        (Some("overloaded_error"), None),
        (None, Some("daemon_restart_resume:dispatch_failed")),
        (None, Some("terminal_failure:process-died")),
    ] {
        assert!(
            facts(terminal, stop).transient_provider_failure(now),
            "{terminal:?} {stop:?}"
        );
    }
    for (terminal, stop) in [
        (
            Some("api_error"),
            Some("provider_error:provider_auth_invalid"),
        ),
        (Some("api_error"), Some("provider_budget_exceeded")),
        (Some("api_error"), Some("graph_cancel")),
        (None, Some("model_unsupported")),
    ] {
        assert!(
            !facts(terminal, stop).transient_provider_failure(now),
            "{terminal:?} {stop:?}"
        );
    }
}

/// #7000: worker A fails `api_error`, the manager launches a fresh worker B
/// for the same Issue (no `continue_from`), B Completes and hands off, and
/// only then is A archived. A is no longer the Issue's newest launch, so no
/// notice points the manager back at A's obsolete branch. A later launch that
/// never made a worker (refused) does not supersede A: that A still yields
/// its one notice.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_older_worker_superseded_by_a_completed_later_launch_archives_without_the_notice() {
    let world = World::new();
    let project = world.config.project_id;

    let issue = world.issue(project);
    let a = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, issue, a.id, "succeeded");
    let b = world.worker(project, SessionStatus::Completed, None, Some("success"));
    world.bind(project, issue, b.id, "succeeded");

    assert_eq!(world.apply(&a, &unlanded(a.id, 2)), Disposition::Archive);
    assert_eq!(world.status(&a), SessionStatus::Archived);
    assert_eq!(world.notices(a.id).len(), 0);

    let refused_issue = world.issue(project);
    let newest = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, refused_issue, newest.id, "succeeded");
    world.bind_launch(project, refused_issue, None, "failed");

    assert_eq!(
        world.apply(&newest, &unlanded(newest.id, 1)),
        Disposition::Archive
    );
    let notices = world.notices(newest.id);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0]["continue_with"]["request"]["inputs"]["issue"],
        refused_issue.1
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_seat_that_cannot_start_the_plan_is_told_the_person_action_8525() {
    let world = World::new();
    let project = world.config.project_id;
    let issue = world.issue(project);
    let s = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, issue, s.id, "succeeded");
    assert_eq!(
        world.apply_with(&s, &unlanded(s.id, 2), &|_, _, _, _, _| Err(None)),
        Disposition::Archive
    );
    let notices = world.notices(s.id);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0]["continue_with"],
        json!({"action": super::STRANDED_PERSON_ACTION})
    );
    let detail = notices[0]["detail"].as_str().unwrap();
    assert!(detail.ends_with(super::STRANDED_PERSON_ACTION), "{detail}");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_waiting_restart_names_its_typed_wait_in_the_notice_8830() {
    let world = World::new();
    let project = world.config.project_id;
    let issue = world.issue(project);
    let s = world.worker(
        project,
        SessionStatus::Failed,
        Some("api_error"),
        Some("success"),
    );
    world.bind(project, issue, s.id, "succeeded");
    assert_eq!(
        world.apply_with(&s, &unlanded(s.id, 2), &|_, _, _, _, _| {
            Err(Some(super::StrandedWait {
                code: "no_independent_reviewer".into(),
                reason: "no launch can review node pre_review".into(),
            }))
        }),
        Disposition::Archive
    );
    let notices = world.notices(s.id);
    assert_eq!(
        notices[0]["continue_with"],
        json!({"waits": "no_independent_reviewer", "reason": "no launch can review node pre_review"})
    );
    let detail = notices[0]["detail"].as_str().unwrap();
    assert!(
        detail.ends_with(
            "once this wait clears, no_independent_reviewer: no launch can review node pre_review"
        ),
        "{detail}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn only_the_bound_workers_automatic_recovery_waits_for_scope_9014() {
    use rsi_common::dispatch_scope::DispatchScopeRequest;
    let world = World::new();
    let project = world.config.project_id;
    let worker = world.worker(
        project,
        SessionStatus::Interrupted,
        None,
        Some("daemon_restart_resume:dispatch_failed"),
    );
    world.bind(project, world.issue(project), worker.id, "succeeded");
    let restrict = |key: &str| {
        world
            .store
            .dispatch_scope_control(
                None,
                DispatchScopeRequest::Set {
                    project_id: Some(project),
                    initiative_ids: Default::default(),
                    issue_ids: Default::default(),
                    idempotency_key: key.into(),
                },
            )
            .unwrap();
    };
    restrict("initial");
    assert_eq!(
        world.apply(&worker, &WorkEvidence::default()),
        Disposition::Hold
    );
    world
        .store
        .dispatch_scope_control(
            None,
            DispatchScopeRequest::Clear {
                project_id: Some(project),
                idempotency_key: "clear".into(),
            },
        )
        .unwrap();
    assert_eq!(
        world.apply(&worker, &WorkEvidence::default()),
        Disposition::Resume
    );
    let mut job = world
        .store
        .list_scheduled_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.wake_session_id == Some(worker.id))
        .unwrap();
    world.store.check_error_disposition_scope(&job).unwrap();
    restrict("again");
    assert!(world.store.check_error_disposition_scope(&job).is_err());
    assert!(
        world
            .store
            .check_scheduled_wake_owner(worker.id, &[job.id])
            .is_err()
    );
    job.id = Uuid::new_v4();
    world.store.check_error_disposition_scope(&job).unwrap();
}
