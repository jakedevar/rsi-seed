//! Compare #554's active-set rewrite with the exact pre-rewrite eligibility SQL.
use super::*;
use rsi_common::harness_manager::{ConfigureHarnessManagerRequestV1, HarnessManagerConfigV1};
use rsi_common::manager_operator_delegation::OperatorCallV1;

#[cfg(test)]
/// The #676 per-project build-heavy cap clause: absent from the pre-#554 original.
const CAP_CLAUSE_676: &str = "             AND (?7=0 OR json_extract(o.payload_json,'$.request.operation.action')<>'create_session'\n                  OR json_extract(o.payload_json,'$.issue_binding.issue_id') IS NULL\n                  OR json_extract(o.payload_json,'$.issue_binding.continue_from') IS NOT NULL\n                  OR json_extract(o.payload_json,'$.issue_binding.capacity_override') IS NOT NULL\n                  OR json_extract(o.payload_json,'$.issue_binding.review_of') IS NOT NULL\n                  OR coalesce(json_extract(o.payload_json,'$.request.operation.build_free'),0)<>0\n                  OR (SELECT COUNT(*) FROM harness_manager_v2_operations w LEFT JOIN sessions s ON s.id=w.target_session_id\n                       WHERE w.kind=?1 AND w.project_id=o.project_id AND w.id<>o.id\n                         AND json_extract(w.payload_json,'$.issue_binding.issue_id') IS NOT NULL AND json_extract(w.payload_json,'$.issue_binding.review_of') IS NULL AND coalesce(json_extract(w.payload_json,'$.request.operation.build_free'),0)=0 AND (w.state='running' OR (w.state IN ('succeeded','uncertain') AND s.status IN ('Starting','Running','WaitingApproval'))))\n                     +(SELECT COUNT(*) FROM topology_node_attempts t JOIN topology_executions x ON x.id=t.execution_id\n                        WHERE x.project_id=o.project_id AND t.node_kind='session' AND t.status IN ('launching','running') AND t.node_id NOT IN (SELECT value FROM json_each(json_extract(x.definition_json,'$.metadata.topology_build_free'))))\n                     +COALESCE(json_extract(?8,'$.\"'||o.project_id||'\"'),0)<?7)\n";
#[cfg(test)]
const ORIGINAL_CLAIM_ELIGIBLE_SQL: &str = "WITH eligible AS (
             SELECT o.id,o.project_id,o.not_before,
                    json_extract(o.payload_json,'$.origin.origin') AS origin,
                    json_extract(o.payload_json,'$.request.operation.action') AS action
               FROM harness_manager_v2_operations o WHERE o.kind=?1 AND o.state='queued' AND o.not_before<=?2
             AND (?6=0 OR (json_extract(o.payload_json,'$.request.operation.action')='operator_call' AND json_extract(o.payload_json,'$.request.operation.call.method')='RunSandboxBuildCacheReclaim'))
             AND (?3=0 OR json_extract(o.payload_json,'$.request.operation.action') NOT IN ('create_session','replace_lead','retry_lead','resume_lead'))
             AND (?5=0 OR json_extract(o.payload_json,'$.request.operation.action')<>'create_session'
                  OR (?5 IN (1,3) AND json_extract(o.payload_json,'$.issue_binding.continue_from') IS NOT NULL)
                  OR (?5=3 AND (json_extract(o.payload_json,'$.issue_binding.review_of') IS NOT NULL OR coalesce(json_extract(o.payload_json,'$.request.operation.build_free'),0)<>0 OR substr(o.idempotency_key,1,26)='manager-review-allocation:')))
             AND NOT EXISTS(SELECT 1 FROM harness_manager_v2_operations a WHERE a.project_id=o.project_id AND a.kind=?1
                AND a.id IS NOT json_extract(o.payload_json,'$.request.operation.operation_id') AND ((a.state='running' AND NOT (((json_extract(o.payload_json,'$.request.operation.action')='operator_call' AND json_extract(o.payload_json,'$.request.operation.call.method')='RunSandboxBuildCacheReclaim') OR (json_extract(o.payload_json,'$.request.operation.action')='create_session' AND json_extract(a.payload_json,'$.request.operation.parent_id') IS NOT json_extract(o.payload_json,'$.request.operation.parent_id'))) AND json_extract(a.payload_json,'$.request.operation.action')='create_session')) OR (a.state='uncertain' AND (a.target_session_id=o.target_session_id OR (json_extract(a.payload_json,'$.request.operation.epic_id')=json_extract(o.payload_json,'$.request.operation.epic_id') AND (
    json_extract(a.payload_json,'$.request.operation.epic_id') IS NULL OR
    EXISTS(SELECT 1 FROM sessions e JOIN epic_lead_generations g ON g.epic_id=e.id
      WHERE e.id=json_extract(a.payload_json,'$.request.operation.epic_id') AND
      (e.lead_session_id=a.target_session_id OR
       (e.lead_session_id IS json_extract(a.payload_json,'$.request.operation.expected.lead_session_id')
        AND g.generation=json_extract(a.payload_json,'$.request.operation.expected.lead_generation'))))))))))
             AND (json_extract(o.payload_json,'$.request.operation.action')<>'create_session' OR (
                  (SELECT COUNT(*) FROM harness_manager_v2_operations a WHERE a.project_id=o.project_id AND a.kind=?1 AND a.state='running')<?4
              AND (NOT EXISTS(SELECT 1 FROM harness_manager_v2_operations a WHERE a.project_id=o.project_id AND a.kind=?1 AND a.state='running')
                   OR NOT EXISTS(SELECT 1 FROM harness_manager_v2_operations q WHERE q.project_id=o.project_id AND q.kind=?1 AND q.state='queued'
                        AND json_extract(q.payload_json,'$.request.operation.action')<>'create_session' AND (q.not_before,q.id)<(o.not_before,o.id)))))
             AND NOT EXISTS(SELECT 1 FROM manager_root_successions r JOIN sessions p ON p.id=r.predecessor_session_id
                WHERE r.operation_id=o.id AND r.state='reserved'
                  AND (p.status IN ('Starting','Running','WaitingApproval')
                       OR EXISTS(SELECT 1 FROM daemon_settings d WHERE d.key='manager_operator_pause:'||p.id AND d.value<>'false'))
                  AND r.authority_epoch=(SELECT epoch FROM manager_authority_epochs WHERE project_id=r.project_id)
                  AND EXISTS(SELECT 1 FROM harness_manager_scopes h WHERE h.project_id=r.project_id AND h.row_version=r.scope_version))
             ), oldest AS (SELECT * FROM eligible ORDER BY not_before,id LIMIT 1)
             SELECT e.id,e.not_before FROM eligible e CROSS JOIN oldest first
              WHERE e.id=first.id OR (
                    first.origin='operating_intent'
                AND first.action IN ('resume_lead','retry_lead','replace_lead')
                AND e.project_id=first.project_id
                AND e.origin='agent' AND e.action='create_session')
              ORDER BY CASE WHEN e.id=first.id THEN 1 ELSE 0 END,e.not_before,e.id LIMIT 1";

struct Fixture {
    store: Store,
    config: HarnessManagerConfigV1,
}

impl Fixture {
    fn new() -> Self {
        let store = Store::open_in_memory().unwrap();
        let project = rsi_common::types::Project {
            id: Uuid::new_v4(),
            name: format!("claim eligibility {}", Uuid::new_v4()),
            path: None,
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        store.insert_project(&project).unwrap();
        let mut manager = crate::test_support::make_test_session();
        manager.project_id = Some(project.id);
        store.insert_session(&manager).unwrap();
        let config = store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project.id,
                session_id: manager.id,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
        Self { store, config }
    }

    fn seed(
        &self,
        operation: ManagerActionV2,
        state: ManagerActionStateV2,
        target: Option<Uuid>,
    ) -> Uuid {
        let id = self
            .store
            .seed_manager_action_with_context_for_test(
                &self.config,
                operation,
                state,
                target,
                self.config.manager_session_id,
            )
            .unwrap();
        let operation = self.store.manager_action_operation(id).unwrap().unwrap();
        assert_eq!(operation.context.target_session_id, target);
        id
    }

    fn assert_selection(&self, expected: Option<Uuid>, holds: [bool; 3]) {
        // Fix the timestamp for both statements, including not_before in the
        // comparison. Exercise all three admission flags independently.
        let at = now();
        let args = params![
            ACTION_KIND,
            at,
            i64::from(holds[0]),
            MANAGER_CREATE_PARALLELISM,
            i64::from(holds[1]),
            i64::from(holds[2]),
        ];
        // #676: the cap (?7) is off here, so the rewrite must still agree.
        let capped_args = params![
            ACTION_KIND,
            at,
            i64::from(holds[0]),
            MANAGER_CREATE_PARALLELISM,
            i64::from(holds[1]),
            i64::from(holds[2]),
            0,
            "{}",
        ];
        let original: Option<(String, String)> = self
            .store
            .conn
            .query_row(ORIGINAL_CLAIM_ELIGIBLE_SQL, args, |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .unwrap();
        let rewritten: Option<(String, String)> = self
            .store
            .conn
            .query_row(CLAIM_ELIGIBLE_SQL, capped_args, |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .unwrap();
        assert_eq!(rewritten, original, "admission flags {holds:?}");
        assert_eq!(
            rewritten.map(|row| row.0),
            expected.map(|id| id.to_string())
        );
    }
}

fn create(parent_id: Uuid) -> ManagerActionV2 {
    ManagerActionV2::CreateSession {
        required_mcp_connectors: None,
        build_free: false,
        evidence_only: None,
        issue: None,
        parent_id,
        kind: SessionKind::Task,
        query: "eligibility fixture".into(),
        launch: ManagerLaunchChoiceV2 {
            provider: rsi_common::types::SessionProvider::Codex,
            model: "fixture".into(),
            effort: None,
        },
        sandbox_source: None,
    }
}

fn operator_call(method: &str) -> ManagerActionV2 {
    ManagerActionV2::OperatorCall {
        call: OperatorCallV1 {
            method: method.into(),
            params: if method == "RunSandboxBuildCacheReclaim" {
                json!({"dry_run": true})
            } else {
                json!({})
            },
        },
        expected: None,
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_changes_only_the_three_conflict_sources_554() {
    let restored = CLAIM_ELIGIBLE_SQL
        .replacen(
            "WITH active AS MATERIALIZED (\n             SELECT * FROM harness_manager_v2_operations\n              WHERE kind=?1 AND state IN ('running','uncertain')\n             ), eligible AS (",
            "WITH eligible AS (",
            1,
        )
        .replace("FROM active a WHERE", "FROM harness_manager_v2_operations a WHERE")
        .replacen(CAP_CLAUSE_676, "", 1);
    assert_eq!(restored, ORIGINAL_CLAIM_ELIGIBLE_SQL);
    assert_eq!(CLAIM_ELIGIBLE_SQL.matches("FROM active a WHERE").count(), 3);
    assert!(CLAIM_ELIGIBLE_SQL.contains(CAP_CLAUSE_676));
    // This fence is shared with other queries; the static SQL copy must track it.
    assert!(CLAIM_ELIGIBLE_SQL.contains(UNCERTAINTY_CURRENT_AUTHORITY));
}

/// #9247: both queries read the review prefix exactly as `launch_build` does, not by case-folding `LIKE`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn review_prefix_is_compared_exactly_in_sql_9247() {
    let exact = format!(
        "substr(o.idempotency_key,1,{})='{REVIEW_ALLOCATION_KEY_PREFIX}'",
        REVIEW_ALLOCATION_KEY_PREFIX.len()
    );
    assert!(CLAIM_ELIGIBLE_SQL.contains(&exact), "claim selection");
    assert!(
        QUEUED_MANAGER_CREATE_SESSIONS_SQL.contains(&exact),
        "queued create view"
    );
    assert!(
        !CLAIM_ELIGIBLE_SQL.contains("idempotency_key LIKE")
            && !QUEUED_MANAGER_CREATE_SESSIONS_SQL.contains("idempotency_key LIKE"),
        "a case-folding comparison survives"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_matches_history_holds_due_time_and_ordering_554() {
    let f = Fixture::new();
    for state in [
        ManagerActionStateV2::Succeeded,
        ManagerActionStateV2::Failed,
        ManagerActionStateV2::Blocked,
        ManagerActionStateV2::Revoked,
    ] {
        f.seed(operator_call("ListSessions"), state, None);
    }
    let first = f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Queued, None);
    let second = f.seed(
        operator_call("ListSessions"),
        ManagerActionStateV2::Queued,
        None,
    );
    for drain in [false, true] {
        for hold_creates in [false, true] {
            for reclaim_only in [false, true] {
                let expected = if reclaim_only {
                    None
                } else if drain || hold_creates {
                    Some(second)
                } else {
                    Some(first)
                };
                f.assert_selection(expected, [drain, hold_creates, reclaim_only]);
            }
        }
    }
    f.store.conn.execute(
        "UPDATE harness_manager_v2_operations SET not_before='2999-01-01T00:00:00.000000000Z' WHERE id=?1",
        [first.to_string()],
    ).unwrap();
    f.assert_selection(Some(second), [false; 3]);
    // Equal due times still use id as the tie breaker, regardless of insertion order.
    f.store.conn.execute(
        "UPDATE harness_manager_v2_operations SET not_before='2000-01-01T00:00:00.000000000Z' WHERE state='queued'",
        [],
    ).unwrap();
    f.assert_selection(Some(first.min(second)), [false; 3]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_matches_running_parent_parallelism_and_reclaim_fences_554() {
    for running in 0..=MANAGER_CREATE_PARALLELISM {
        for same_parent in [false, true] {
            let f = Fixture::new();
            let parent = Uuid::new_v4();
            for _ in 0..running {
                f.seed(
                    create(if same_parent { parent } else { Uuid::new_v4() }),
                    ManagerActionStateV2::Running,
                    None,
                );
            }
            let candidate = f.seed(create(parent), ManagerActionStateV2::Queued, None);
            let expected = if running == MANAGER_CREATE_PARALLELISM || (running > 0 && same_parent)
            {
                None
            } else {
                Some(candidate)
            };
            f.assert_selection(expected, [false; 3]);
            // The earlier create cannot pass the reclaim, but reclaim can pass
            // all running creates, even at the create parallelism limit.
            let reclaim = f.seed(
                operator_call("RunSandboxBuildCacheReclaim"),
                ManagerActionStateV2::Queued,
                None,
            );
            f.assert_selection(Some(reclaim), [false, false, true]);
            f.assert_selection(Some(reclaim), [true, true, true]);
        }
    }
    for method in ["ListSessions", "RunSandboxBuildCacheReclaim"] {
        let f = Fixture::new();
        f.seed(operator_call(method), ManagerActionStateV2::Running, None);
        f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Queued, None);
        f.seed(
            operator_call("RunSandboxBuildCacheReclaim"),
            ManagerActionStateV2::Queued,
            None,
        );
        f.assert_selection(None, [false; 3]);
        f.assert_selection(None, [false, false, true]);
    }
    // Earlier queued non-creates retain priority when another create is running.
    let f = Fixture::new();
    f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Running, None);
    f.seed(
        operator_call("ListSessions"),
        ManagerActionStateV2::Queued,
        None,
    );
    f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Queued, None);
    f.assert_selection(None, [false; 3]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_matches_uncertain_targets_and_project_scope_554() {
    for state in [
        ManagerActionStateV2::Running,
        ManagerActionStateV2::Uncertain,
    ] {
        for same_project in [false, true] {
            for same_target in [false, true] {
                let f = Fixture::new();
                let foreign = Fixture::new();
                let mut scope = if same_project {
                    f.config.clone()
                } else {
                    // A real second project and manager in this same Store.
                    let project = foreign
                        .store
                        .get_project(foreign.config.project_id)
                        .unwrap()
                        .unwrap();
                    f.store.insert_project(&project).unwrap();
                    let manager = foreign
                        .store
                        .get_session(foreign.config.manager_session_id)
                        .unwrap()
                        .unwrap();
                    f.store.insert_session(&manager).unwrap();
                    foreign.config.clone()
                };
                // Prior scope/manager generations still fence within a project.
                scope.row_version += 1;
                let target = Uuid::new_v4();
                let active = f
                    .store
                    .seed_manager_action_with_context_for_test(
                        &scope,
                        operator_call("ListSessions"),
                        state,
                        Some(target),
                        scope.manager_session_id,
                    )
                    .unwrap();
                let candidate = f.seed(
                    operator_call("ListSessions"),
                    ManagerActionStateV2::Queued,
                    Some(if same_target { target } else { Uuid::new_v4() }),
                );
                let conflict =
                    same_project && (state == ManagerActionStateV2::Running || same_target);
                f.assert_selection(if conflict { None } else { Some(candidate) }, [false; 3]);
                // Settling this exact uncertain operation bypasses its own fence.
                if state == ManagerActionStateV2::Uncertain && same_project && same_target {
                    let settle = f.seed(
                        ManagerActionV2::SettleUncertainAction {
                            operation_id: active,
                            expected_row_version: 1,
                        },
                        ManagerActionStateV2::Queued,
                        Some(target),
                    );
                    f.assert_selection(Some(settle), [false; 3]);
                }
            }
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_uses_a_state_bounded_search_on_bundled_sqlite_554() {
    // #686: derived from the production constant, so it cannot drift.
    let explain_claim_eligible_sql = format!("EXPLAIN QUERY PLAN {CLAIM_ELIGIBLE_SQL}");
    let f = Fixture::new();
    for _ in 0..64 {
        f.seed(
            operator_call("ListSessions"),
            ManagerActionStateV2::Succeeded,
            None,
        );
    }
    f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Running, None);
    f.seed(
        operator_call("ListSessions"),
        ManagerActionStateV2::Uncertain,
        Some(Uuid::new_v4()),
    );
    let candidate = f.seed(create(Uuid::new_v4()), ManagerActionStateV2::Queued, None);
    f.assert_selection(Some(candidate), [false; 3]);
    let mut statement = f.store.conn.prepare(&explain_claim_eligible_sql).unwrap();
    let plan = statement
        .query_map(
            params![
                ACTION_KIND,
                now(),
                0,
                MANAGER_CREATE_PARALLELISM,
                0,
                0,
                0,
                "{}"
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    eprintln!("bundled SQLite {} plan: {plan:#?}", rusqlite::version());
    let materialization = plan
        .iter()
        .find(|row| row.2 == "MATERIALIZE active")
        .expect("active rows must be materialized once")
        .0;
    let sources: Vec<_> = plan.iter().filter(|row| row.1 == materialization).collect();
    assert_eq!(sources.len(), 1, "active materialization source: {plan:#?}");
    assert!(
        sources[0]
            .2
            .starts_with("SEARCH harness_manager_v2_operations "),
        "{plan:#?}"
    );
    assert!(
        sources[0].2.contains("(state=?)"),
        "active source must be state-bounded: {plan:#?}"
    );
    // SQLite can inline eligible into both consumers (six conflict nodes),
    // or materialize it (three). Every conflict node still reads the active
    // set through its automatic index, independent of that planner choice.
    let conflicts: Vec<_> = plan
        .iter()
        .filter(|row| row.2.starts_with("SEARCH a ") || row.2 == "SCAN a")
        .collect();
    assert!(conflicts.len() >= 3, "{plan:#?}");
    assert!(
        conflicts
            .iter()
            .all(|row| row.2.starts_with("SEARCH a USING AUTOMATIC")),
        "{plan:#?}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn active_rewrite_matches_uncertain_current_lead_generation_fences_554() {
    for installed_target in [false, true] {
        for current_generation in [false, true] {
            for same_epic in [false, true] {
                let f = Fixture::new();
                let mut epic = crate::test_support::make_test_session();
                epic.project_id = Some(f.config.project_id);
                epic.session_kind = SessionKind::Epic;
                epic.lead_session_id = Some(f.config.manager_session_id);
                f.store.insert_session(&epic).unwrap();
                let mut other_epic = epic.clone();
                other_epic.id = Uuid::new_v4();
                f.store.insert_session(&other_epic).unwrap();
                let generation: i64 = f
                    .store
                    .conn
                    .query_row(
                        "SELECT generation FROM epic_lead_generations WHERE epic_id=?1",
                        [epic.id.to_string()],
                        |r| r.get(0),
                    )
                    .unwrap();
                let expected = ManagerLeadFenceV2 {
                    lead_session_id: Some(f.config.manager_session_id),
                    lead_generation: if current_generation {
                        generation
                    } else {
                        generation + 1
                    },
                    event_sequence: 0,
                    custody_generation: None,
                };
                f.seed(
                    ManagerActionV2::PauseLead {
                        epic_id: epic.id,
                        expected: expected.clone(),
                        reason: "uncertain predecessor".into(),
                    },
                    ManagerActionStateV2::Uncertain,
                    Some(if installed_target {
                        f.config.manager_session_id
                    } else {
                        Uuid::new_v4()
                    }),
                );
                let candidate = f.seed(
                    ManagerActionV2::PauseLead {
                        epic_id: if same_epic { epic.id } else { other_epic.id },
                        expected,
                        reason: "candidate".into(),
                    },
                    ManagerActionStateV2::Queued,
                    Some(Uuid::new_v4()),
                );
                let conflict = same_epic && (installed_target || current_generation);
                f.assert_selection(if conflict { None } else { Some(candidate) }, [false; 3]);
            }
        }
    }
}

/// #684: the cap count and the claim clause repeat one predicate.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn build_heavy_count_and_claim_clause_share_one_predicate_684() {
    let marker = "json_extract(w.payload_json,'$.issue_binding.issue_id') IS NOT NULL";
    let workers = &BUILD_HEAVY_WORKERS_SQL[BUILD_HEAVY_WORKERS_SQL.find(marker).unwrap()..];
    assert!(workers.contains("review_of') IS NULL"));
    assert!(CLAIM_ELIGIBLE_SQL.contains(workers));
    let topology = "t.node_kind='session' AND t.status IN ('launching','running') AND t.node_id NOT IN (SELECT value FROM json_each(json_extract(x.definition_json,'$.metadata.topology_build_free')))";
    assert!(BUILD_HEAVY_TOPOLOGY_SQL.contains(topology));
    assert!(CLAIM_ELIGIBLE_SQL.contains(topology));
    assert!(CLAIM_ELIGIBLE_SQL.contains("COALESCE(json_extract(?8,'$.\"'||o.project_id||'\"'),0)"));
}

impl Fixture {
    fn session(&self, status: SessionStatus) -> Uuid {
        let mut session = crate::test_support::make_test_session();
        session.project_id = Some(self.config.project_id);
        session.status = status;
        self.store.insert_session(&session).unwrap();
        session.id
    }

    /// An Issue-bound `create_session` in `state` whose target is `target`.
    fn worker(
        &self,
        state: ManagerActionStateV2,
        target: Option<Uuid>,
        flags: (bool, bool, bool),
    ) -> Uuid {
        let (review, qa_lane, build_free) = flags;
        let mut operation = create(Uuid::new_v4());
        if let ManagerActionV2::CreateSession { build_free: b, .. } = &mut operation {
            *b = build_free;
        }
        let id = self.seed(operation, state, target);
        let binding = ManagerIssueBindingV1 {
            ticket_budget: None,
            issue_id: Uuid::new_v4(),
            display_number: 1,
            continue_from: None,
            qa_lane,
            capacity_override: None,
            cap_exempt: None,
            review_of: review.then_some(2),
            review_source_commit: None,
            related: vec![],
            brief_refs: vec![],
            carried_related: vec![],
            skipped_related: vec![],
            capacity_retry: None,
            usage_hold_fallback: None,
        };
        self.store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",
                params![id.to_string(), serde_json::to_string(&binding).unwrap()],
            )
            .unwrap();
        id
    }

    fn topology_attempt(&self, project: Uuid, kind: &str, status: &str) {
        self.topology_attempt_of(project, kind, status, "{}");
    }

    fn topology_attempt_of(&self, project: Uuid, kind: &str, status: &str, definition: &str) {
        let execution = Uuid::new_v4();
        let now = "2026-10-25T00:00:00.000000000Z";
        self.store
            .conn
            .execute(
                "INSERT INTO topology_executions (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,status,created_at,updated_at)
                 VALUES (?1,'pipeline','wf',?4,'d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?3)",
                params![execution.to_string(), project.to_string(), now, definition],
            )
            .unwrap();
        self.store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,'n',0,1,?3,?4,?5,?6,'{}',?7,?7)",
                params![
                    Uuid::new_v4().to_string(),
                    execution.to_string(),
                    kind,
                    status,
                    format!("dedup-{execution}"),
                    Uuid::new_v4().to_string(),
                    now
                ],
            )
            .unwrap();
    }

    /// Whether the claim would pick `candidate` at `cap` (state flips to
    /// `succeeded` with no target afterwards, so it counts for nothing).
    fn claims_at(&self, cap: i64) -> Option<String> {
        let claim_now = Utc::now();
        let claim_now_text = claim_now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let receiver_counts = if cap > 0 {
            self.store
                .live_satellite_receiver_project_counts_json(claim_now)
                .unwrap()
        } else {
            "{}".to_owned()
        };
        self.store
            .conn
            .query_row(
                CLAIM_ELIGIBLE_SQL,
                params![
                    ACTION_KIND,
                    claim_now_text,
                    0,
                    MANAGER_CREATE_PARALLELISM,
                    0,
                    0,
                    cap,
                    receiver_counts
                ],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn build_heavy_slot_movement_follows_issue_worker_starts_8627() {
    let f = Fixture::new();
    let project = f.config.project_id;
    assert_eq!(
        f.store.project_build_heavy_slot_moved_at(project).unwrap(),
        None
    );
    let worker = f.session(SessionStatus::Running);
    f.worker(
        ManagerActionStateV2::Succeeded,
        Some(worker),
        (false, false, false),
    );
    let started = f.store.get_session(worker).unwrap().unwrap().created_at;
    assert_eq!(
        f.store.project_build_heavy_slot_moved_at(project).unwrap(),
        Some(started)
    );
}

/// #684 (hub #4156/#4157/#4158): `Store::project_build_heavy_active` and the
/// claim clause count the same launches: plain and `qa_lane` Issue workers (#688),
/// live topology session attempts and `uncertain` launches whose session is
/// live; never review, `build_free`, a dead or absent `uncertain` session, a
/// topology review node, a settled attempt or another project.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn build_heavy_count_and_claim_agree_on_what_counts_684() {
    use ManagerActionStateV2::{Queued, Running, Succeeded, Uncertain};
    let f = Fixture::new();
    let live = |f: &Fixture| f.session(SessionStatus::Running);
    let dead = |f: &Fixture| f.session(SessionStatus::Completed);
    let plain = (false, false, false);
    // Counted: a launched worker, an uncertain launch with a live session, a
    // claimed launch still running, and a live topology session.
    f.worker(Succeeded, Some(live(&f)), plain);
    f.worker(Uncertain, Some(live(&f)), plain);
    f.worker(Running, None, plain);
    // #688: a qa_lane worker counts like an implementer.
    f.worker(Succeeded, Some(live(&f)), (false, true, false));
    f.worker(Running, None, (false, true, false));
    f.topology_attempt(f.config.project_id, "session", "launching");
    let counted = 6;
    // Not counted.
    f.worker(Succeeded, Some(live(&f)), (true, false, false));
    f.worker(Succeeded, Some(live(&f)), (false, false, true));
    f.worker(Uncertain, Some(dead(&f)), plain);
    f.worker(Uncertain, None, plain);
    f.worker(Succeeded, Some(dead(&f)), plain);
    f.topology_attempt(f.config.project_id, "review", "running");
    f.topology_attempt(f.config.project_id, "session", "succeeded");
    f.topology_attempt(Uuid::new_v4(), "session", "running");

    let candidate = f.worker(Queued, None, plain);
    assert_eq!(
        f.store
            .project_build_heavy_active(f.config.project_id, candidate)
            .unwrap(),
        counted
    );
    let candidate_id = candidate.to_string();
    for cap in 0..=8_i64 {
        let admitted = cap == 0 || counted < u32::try_from(cap).unwrap();
        assert_eq!(
            f.claims_at(cap).as_deref() == Some(candidate_id.as_str()),
            admitted,
            "cap {cap}"
        );
    }
    // The Issue-worker count alone leaves the topology attempt out.
    assert_eq!(
        f.store
            .project_build_heavy_issue_workers(f.config.project_id, candidate)
            .unwrap(),
        counted - 1
    );
    // A review or build_free launch is never held, even over the cap.
    for flags in [(true, false, false), (false, false, true)] {
        f.store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET state='succeeded',target_session_id=NULL WHERE id=?1",
                [&candidate_id],
            )
            .unwrap();
        let exempt = f.worker(Queued, None, flags).to_string();
        assert_eq!(
            f.claims_at(1).as_deref(),
            Some(exempt.as_str()),
            "{flags:?}"
        );
        f.store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET state='succeeded' WHERE id=?1",
                [&exempt],
            )
            .unwrap();
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn qa_lane_launch_waits_under_the_cap_and_override_admits_it_688() {
    use ManagerActionStateV2::{Queued, Running};
    let f = Fixture::new();
    f.worker(Running, None, (false, false, false));
    let qa = f.worker(Queued, None, (false, true, false)).to_string();
    assert_eq!(f.claims_at(1), None);
    assert_eq!(f.claims_at(2).as_deref(), Some(qa.as_str()));
    f.store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding.capacity_override','pm needs the lane') WHERE id=?1",
            [&qa],
        )
        .unwrap();
    assert_eq!(f.claims_at(1).as_deref(), Some(qa.as_str()));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_build_free_topology_session_takes_no_heavy_slot_8879() {
    use ManagerActionStateV2::Queued;
    let f = Fixture::new();
    let project = f.config.project_id;
    let candidate = f.worker(Queued, None, (false, false, false)).to_string();
    f.topology_attempt_of(
        project,
        "session",
        "running",
        r#"{"metadata":{"topology_build_free":"[\"n\"]"}}"#,
    );
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET started_at='2026-10-25T00:00:00Z'",
            [],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(
        f.store.project_build_heavy_slot_moved_at(project).unwrap(),
        None
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));

    f.topology_attempt(project, "session", "running");
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        1
    );
    assert_eq!(f.claims_at(1), None);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn receiver_claim_reads_only_bound_rows_for_due_cap_projects_9209() {
    let f = Fixture::new();
    let project = f.config.project_id;
    let other_project = Uuid::new_v4();
    let hub = Uuid::new_v4();
    let session = Uuid::new_v4();
    let at = "2026-10-25T00:00:00.000000000Z";
    let fingerprint = "a".repeat(64);
    for sequence in 1..=1000 {
        f.store.conn.execute(
            "INSERT INTO satellite_receiver_inbox
             (hub_installation_id,attempt_id,request_fingerprint,local_project_id,state,receipt_sequence,offered_at,outcome,outcome_at,acknowledged_at)
             VALUES (?1,?2,?3,?4,'acknowledged',?5,?6,'failed',?6,?6)",
            params![hub.to_string(), Uuid::new_v4().to_string(), fingerprint, project.to_string(), sequence, at],
        ).unwrap();
    }
    for (sequence, project_id, session_id) in [
        (1001, project, session),
        (1002, other_project, Uuid::new_v4()),
    ] {
        f.store.conn.execute(
            "INSERT INTO satellite_receiver_inbox
             (hub_installation_id,attempt_id,request_fingerprint,local_project_id,local_session_id,state,receipt_sequence,offered_at,bound_at)
             VALUES (?1,?2,?3,?4,?5,'bound',?6,?7,?7)",
            params![hub.to_string(), Uuid::new_v4().to_string(), fingerprint, project_id.to_string(), session_id.to_string(), sequence, at],
        ).unwrap();
    }
    let read = || {
        let now_text = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut stmt = f.store.conn.prepare(CLAIM_RECEIVER_ROWS_SQL).unwrap();
        let rows = stmt
            .query_map(params![ACTION_KIND, now_text], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
        (rows, steps)
    };
    f.worker(ManagerActionStateV2::Queued, None, (false, false, true));
    assert_eq!(read().0.len(), 0);
    let candidate = f.worker(ManagerActionStateV2::Queued, None, (false, false, false));
    let (rows, steps) = read();
    assert_eq!(rows, vec![(project.to_string(), session.to_string())]);
    assert!(
        steps < 500,
        "lookup took {steps} VM steps over 1000 settled rows"
    );
    let _launch = f.store.register_in_flight_receiver_launch(session);
    assert_eq!(
        f.store
            .live_satellite_receiver_project_counts_json(Utc::now())
            .unwrap(),
        format!("{{\"{project}\":1}}")
    );
    f.store.conn.execute("UPDATE harness_manager_v2_operations SET not_before='9999-01-01T00:00:00.000000000Z' WHERE id=?1", [candidate.to_string()]).unwrap();
    assert_eq!(read().0.len(), 0);
    assert_eq!(
        f.store
            .live_satellite_receiver_project_counts_json(Utc::now())
            .unwrap(),
        "{}"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn receiver_reservations_count_against_build_heavy_cap_and_claim_9114() {
    use ManagerActionStateV2::Queued;
    let f = Fixture::new();
    let project = f.config.project_id;
    let hub = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let session = Uuid::new_v4();
    let candidate = f.worker(Queued, None, (false, false, false)).to_string();
    let at = "2026-10-25T00:00:00.000000000Z";
    let fp = "a".repeat(64);

    f.store
        .conn
        .execute(
            "INSERT INTO satellite_receiver_inbox
                 (hub_installation_id,attempt_id,request_fingerprint,local_project_id,
                  local_session_id,state,receipt_sequence,offered_at)
             VALUES (?1,?2,?3,?4,NULL,'offered',1,?5)",
            params![
                hub.to_string(),
                attempt.to_string(),
                fp,
                project.to_string(),
                at
            ],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));

    f.store
        .conn
        .execute(
            "UPDATE satellite_receiver_inbox SET state='bound',local_session_id=?2,bound_at=?3
             WHERE attempt_id=?1",
            params![attempt.to_string(), session.to_string(), at],
        )
        .unwrap();
    // #9114: an unlaunched reservation with no in-flight launch (lost hub / restart) does not wedge local admission.
    assert_eq!(
        f.store
            .project_build_heavy_issue_workers(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));

    let in_flight = f.store.register_in_flight_receiver_launch(session);
    assert_eq!(
        f.store
            .project_build_heavy_issue_workers(project, Uuid::nil())
            .unwrap(),
        1
    );
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        1
    );
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1), None);
    drop(in_flight);
    assert_eq!(
        f.store
            .project_build_heavy_issue_workers(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));

    let mut row = crate::test_support::make_test_session();
    row.id = session;
    row.project_id = Some(project);
    row.status = SessionStatus::Running;
    f.store.insert_session(&row).unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        1
    );
    assert_eq!(f.claims_at(1), None);

    f.store
        .update_session_status(session, SessionStatus::Completed)
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));

    f.store
        .insert_agent_job(
            &crate::store::agent_jobs::NewAgentJob {
                id: Uuid::new_v4(),
                owner_session_id: session,
                project_id: Some(project),
                name: None,
                params: serde_json::from_value(json!({
                    "kind": "test", "scoped_test": {"base": "origin/rolling"}
                }))
                .unwrap(),
                cwd: "/tmp".into(),
                unit_name: format!("seed-job-cap-{session}"),
                log_path: "/tmp/l".into(),
                status_path: "/tmp/s".into(),
                idempotency_key: None,
                wake: rsi_common::agent_jobs::JobWake::Owner,
            },
            Utc::now(),
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        1
    );
    assert_eq!(f.claims_at(1), None);

    f.store
        .conn
        .execute(
            "UPDATE satellite_receiver_inbox SET state='outcome_recorded',outcome='succeeded',outcome_at=?2
             WHERE attempt_id=?1",
            params![attempt.to_string(), at],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_active(project, Uuid::nil())
            .unwrap(),
        0
    );
    assert_eq!(f.claims_at(1).as_deref(), Some(candidate.as_str()));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn local_reservations_count_parallel_session_attempts_and_unstarted_runs_9114() {
    let f = Fixture::new();
    let project = f.config.project_id;
    let at = "2026-10-25T00:00:00.000000000Z";
    let parallel_exec = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_executions
                 (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,
                  requested_by_kind,repo_root,base_commit,custody_plan_json,status,created_at,updated_at)
             VALUES (?1,'custom','wf',?4,'d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','running',?3,?3)",
            params![
                parallel_exec.to_string(),
                project.to_string(),
                at,
                r#"{"metadata":{"topology_build_free":"[\"free_node\"]"}}"#,
            ],
        )
        .unwrap();
    for (node_id, kind, status) in [
        ("worker_a", "session", "running"),
        ("worker_b", "session", "running"),
        ("free_node", "session", "running"),
        ("review_node", "review", "running"),
    ] {
        f.store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts
                     (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,?3,0,1,?4,?5,?6,?7,'{}',?8,?8)",
                params![
                    Uuid::new_v4().to_string(),
                    parallel_exec.to_string(),
                    node_id,
                    kind,
                    status,
                    format!("dedup-{parallel_exec}-{node_id}"),
                    Uuid::new_v4().to_string(),
                    at,
                ],
            )
            .unwrap();
    }
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        2
    );

    let accepted_exec = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_executions
                 (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,project_id,
                  requested_by_kind,repo_root,base_commit,custody_plan_json,status,created_at,updated_at)
             VALUES (?1,'custom','wf','{}','d',?2,'manager','/tmp/repo','0000000000000000000000000000000000000000','{}','accepted',?3,?3)",
            params![accepted_exec.to_string(), project.to_string(), at],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        3
    );

    let reserved_attempt = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts
                 (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,'worker_c',0,1,'session','reserved',?3,?4,'{}',?5,?5)",
            params![
                reserved_attempt.to_string(),
                accepted_exec.to_string(),
                format!("dedup-{accepted_exec}-worker_c"),
                Uuid::new_v4().to_string(),
                at,
            ],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        3
    );

    let insert_hold = |seq: i64, kind: &str| {
        f.store
            .conn
            .execute(
                "INSERT INTO topology_events (execution_id,execution_seq,attempt_id,kind,actor_kind,payload_json,created_at)
                 VALUES (?1,?2,?3,'admission_hold','daemon',?4,?5)",
                params![
                    accepted_exec.to_string(),
                    seq,
                    reserved_attempt.to_string(),
                    json!({"detail": {"kind": kind}}).to_string(),
                    at,
                ],
            )
            .unwrap();
    };
    insert_hold(1, "waiting_on_provider");
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        2
    );
    insert_hold(2, "provider_capacity");
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        2
    );
    insert_hold(3, "build_heavy_cap");
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        3
    );
    insert_hold(4, "waiting_on_provider");
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        2
    );
    f.store
        .conn
        .execute(
            "UPDATE topology_node_attempts SET status='launching' WHERE id=?1",
            params![reserved_attempt.to_string()],
        )
        .unwrap();
    assert_eq!(
        f.store
            .project_build_heavy_local_reservations(project)
            .unwrap(),
        3
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn receiver_cap_counts_resume_grace_final_handoff_and_unrelated_predecessor_9114() {
    use ManagerActionStateV2::Queued;
    let f = Fixture::new();
    let project = f.config.project_id;
    let hub = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let candidate = f.worker(Queued, None, (false, false, false)).to_string();
    let now_dt = Utc::now();
    let fmt = |at: chrono::DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);

    let mut predecessor = crate::test_support::make_test_session();
    predecessor.project_id = Some(project);
    predecessor.status = SessionStatus::Completed;
    predecessor.sandbox_root = Some(std::path::PathBuf::from("/tmp/pred-sandbox"));
    f.store.insert_session(&predecessor).unwrap();

    let mut worker = crate::test_support::make_test_session();
    worker.project_id = Some(project);
    worker.status = SessionStatus::Completed;
    worker.continued_from = Some(predecessor.id);
    f.store.insert_session(&worker).unwrap();

    f.store
        .conn
        .execute(
            "INSERT INTO satellite_receiver_inbox
                 (hub_installation_id,attempt_id,request_fingerprint,local_project_id,
                  local_session_id,state,receipt_sequence,offered_at,bound_at)
             VALUES (?1,?2,?3,?4,?5,'bound',1,?6,?6)",
            params![
                hub.to_string(),
                attempt.to_string(),
                "b".repeat(64),
                project.to_string(),
                worker.id.to_string(),
                fmt(now_dt),
            ],
        )
        .unwrap();
    let assert_receiver_live = |expected: bool| {
        let session = f.store.get_session(worker.id).unwrap();
        assert_eq!(
            f.store
                .satellite_receiver_worker_live(worker.id, session.as_ref(), Utc::now())
                .unwrap(),
            expected
        );
        assert_eq!(
            f.store
                .project_build_heavy_issue_workers(project, Uuid::nil())
                .unwrap(),
            u32::from(expected)
        );
        assert_eq!(
            f.claims_at(1).as_deref(),
            (!expected).then_some(candidate.as_str())
        );
    };
    assert_receiver_live(false);

    // #9114: a bare continued_from link without a published same-Issue custody chain never inherits predecessor jobs.
    let pred_job = Uuid::new_v4();
    f.store
        .insert_agent_job(
            &crate::store::agent_jobs::NewAgentJob {
                id: pred_job,
                owner_session_id: predecessor.id,
                project_id: Some(project),
                name: None,
                params: serde_json::from_value(json!({
                    "kind": "test", "scoped_test": {"base": "origin/rolling"}
                }))
                .unwrap(),
                cwd: "/tmp/pred-sandbox".into(),
                unit_name: format!("seed-job-pred-{pred_job}"),
                log_path: "/tmp/l".into(),
                status_path: "/tmp/s".into(),
                idempotency_key: None,
                wake: rsi_common::agent_jobs::JobWake::Owner,
            },
            now_dt,
        )
        .unwrap();
    assert_receiver_live(false);

    let fixed_past = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let fixed_past_text = "2026-01-01T00:00:00.000000000Z";
    let fixed_expired_text = "2026-01-01T00:00:20.000000000Z";
    let fixed_resumed_text = "2099-01-01T00:00:00.000000000Z";

    f.store
        .conn
        .execute(
            "INSERT INTO conversation_events(session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,1,'Message','Assistant','waiting for job',?2)",
            params![worker.id.to_string(), fixed_past_text],
        )
        .unwrap();
    let expired_job = Uuid::new_v4();
    f.store
        .insert_agent_job(
            &crate::store::agent_jobs::NewAgentJob {
                id: expired_job,
                owner_session_id: worker.id,
                project_id: Some(project),
                name: None,
                params: serde_json::from_value(json!({
                    "kind": "test", "scoped_test": {"base": "origin/rolling"}
                }))
                .unwrap(),
                cwd: "/tmp".into(),
                unit_name: format!("seed-job-expired-{expired_job}"),
                log_path: "/tmp/l".into(),
                status_path: "/tmp/s".into(),
                idempotency_key: None,
                wake: rsi_common::agent_jobs::JobWake::Owner,
            },
            fixed_past,
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE agent_jobs SET state='succeeded',finished_at=?2 WHERE id=?1",
            params![expired_job.to_string(), fixed_expired_text],
        )
        .unwrap();
    assert_receiver_live(false);

    let grace_job = Uuid::new_v4();
    f.store
        .insert_agent_job(
            &crate::store::agent_jobs::NewAgentJob {
                id: grace_job,
                owner_session_id: worker.id,
                project_id: Some(project),
                name: None,
                params: serde_json::from_value(json!({
                    "kind": "test", "scoped_test": {"base": "origin/rolling"}
                }))
                .unwrap(),
                cwd: "/tmp".into(),
                unit_name: format!("seed-job-grace-{grace_job}"),
                log_path: "/tmp/l".into(),
                status_path: "/tmp/s".into(),
                idempotency_key: None,
                wake: rsi_common::agent_jobs::JobWake::Owner,
            },
            now_dt,
        )
        .unwrap();
    f.store
        .conn
        .execute(
            "UPDATE agent_jobs SET state='succeeded',finished_at=?2 WHERE id=?1",
            params![grace_job.to_string(), fmt(now_dt)],
        )
        .unwrap();
    assert_receiver_live(true);

    f.store
        .conn
        .execute(
            "INSERT INTO conversation_events(session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,2,'Message','Assistant','resumed and parked',?2)",
            params![worker.id.to_string(), fixed_resumed_text],
        )
        .unwrap();
    assert_receiver_live(false);

    let wake_id = Uuid::new_v4();
    f.store
        .conn
        .execute(
            "INSERT INTO scheduled_jobs
                 (id,name,message,schedule_json,next_fire_at,enabled,wake_session_id,wake_mode,created_at,updated_at)
             VALUES (?1,'receiver-wake','resume','{\"kind\":\"Once\",\"at\":\"2099-01-01T00:00:00Z\"}','2099-01-01T00:00:00.000000000Z',1,?2,'resume',?3,?3)",
            params![wake_id.to_string(), worker.id.to_string(), fmt(now_dt)],
        )
        .unwrap();
    assert_receiver_live(true);

    // #9114: a final PIPELINE HANDOFF ends a Completed worker even when an armed resume wake remains.
    f.store
        .conn
        .execute(
            "INSERT INTO conversation_events(session_id,sequence,event_type,role,content,created_at)
             VALUES (?1,3,'Message','Assistant','PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT 1111111111111111111111111111111111111111 status=green',?2)",
            params![worker.id.to_string(), fixed_resumed_text],
        )
        .unwrap();
    assert_receiver_live(false);
}
