//! Tests for the weekly scorecard read (#5232): one fixture per metric, the
//! window bounds, the project filter and the caps.

use super::{
    LINEAGE_TOKENS_SQL, ScorecardLimits, agent_scorecard, apply_restart_journal,
    operator_scorecard, read, timestamp, weekly_scorecard, weekly_scorecard_with,
};
use crate::error::Result;
use crate::store::Store;
use crate::store::manager_actions::ManagerIssueBindingV1;
use crate::store::rolling_queue::NewQueueEntry;
use chrono::{DateTime, Duration, Utc};
use rsi_common::harness_manager::{ConfigureHarnessManagerRequestV1, HarnessManagerConfigV1};
use rsi_common::harness_manager_v2::{
    ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
};
use rsi_common::rolling_queue::{
    PROVISIONAL_UNPROVABLE, QUEUE_CONFLICTS_WITH_ROLLING, QUEUE_REMOTE_READ_UNAVAILABLE,
    RollingQueueBinding, RollingQueueEntryState, RollingQueueGate, RollingQueueOutcome,
};
use rsi_common::scorecard::{
    GetWeeklyScorecardParams, SCORECARD_CALLER_UNAVAILABLE, SCORECARD_NOT_AUTHORIZED,
    ScorecardDurations, ScorecardHub, ScorecardProjectRow, ScorecardQueueRefusals, WeeklyScorecard,
};
use rsi_common::types::{IssueStatus, NewIssue, Project, SessionStatus};
use rsid_store::test_support::test_session;
use rusqlite::params;
use std::collections::BTreeMap;
use std::path::PathBuf;
use uuid::Uuid;

/// The fixed end of every fixture window; events written by the real Issue
/// paths happen at the wall clock, so those tests use [`Utc::now`] instead.
fn end() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-29T06:30:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn at(hours_before_end: i64) -> String {
    timestamp(end() - Duration::hours(hours_before_end))
}

fn project(store: &Store, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    store
        .insert_project(&Project {
            id,
            name: name.into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    id
}

fn session(store: &Store, project: Uuid, tokens: [i64; 4], continued_from: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    let mut row = test_session(id, PathBuf::from("/tmp/scorecard"));
    row.project_id = Some(project);
    row.status = SessionStatus::Completed;
    row.continued_from = continued_from;
    store.insert_session(&row).unwrap();
    store
        .conn
        .execute(
            "UPDATE sessions SET total_input_tokens=?2, total_output_tokens=?3,
                total_cache_creation_tokens=?4, total_cache_read_tokens=?5 WHERE id=?1",
            params![id.to_string(), tokens[0], tokens[1], tokens[2], tokens[3]],
        )
        .unwrap();
    id
}

fn appoint(store: &Store, project: Uuid, manager: Uuid) -> HarnessManagerConfigV1 {
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: project,
            session_id: manager,
            epic_ids: None,
            group_ids: vec![],
            expected_row_version: 0,
        })
        .unwrap()
}

fn issue(store: &Store, project: Uuid, title: &str) -> (Uuid, i64) {
    let issue = store
        .create_issue(&NewIssue {
            project_id: project,
            title: title.into(),
            body: String::new(),
            priority: Some(2),
            labels: vec![],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    (issue.id, issue.display_number)
}

/// A worker launched for `issue` through the real manager-action seed path,
/// with the Issue binding journalled as the launch writes it.
fn bind_worker(store: &Store, config: &HarnessManagerConfigV1, issue: Uuid, worker: Uuid) -> Uuid {
    let number = store.get_issue(issue).unwrap().unwrap().display_number;
    let id = store
        .seed_manager_action_with_context_for_test(
            config,
            ManagerActionV2::CreateSession {
                required_mcp_connectors: None,
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: config.manager_session_id,
                kind: rsi_common::types::SessionKind::Standard,
                query: "implement the Issue".into(),
                sandbox_source: None,
                launch: ManagerLaunchChoiceV2 {
                    provider: rsi_common::types::SessionProvider::Claude,
                    model: "fixture".into(),
                    effort: None,
                },
            },
            ManagerActionStateV2::Succeeded,
            Some(worker),
            config.manager_session_id,
        )
        .unwrap();
    let mut op = store.manager_action_operation(id).unwrap().unwrap();
    op.context.issue_binding = Some(ManagerIssueBindingV1 {
        issue_id: issue,
        display_number: number,
        continue_from: None,
        qa_lane: false,
        review_of: None,
        review_source_commit: None,
        related: vec![],
        brief_refs: vec![],
        carried_related: vec![],
        skipped_related: vec![],
        capacity_retry: None,
        usage_hold_fallback: None,
        capacity_override: None,
        cap_exempt: None,
    });
    store
        .manager_v2_put_record(
            config,
            "lifecycle_context",
            &id.to_string(),
            None,
            1,
            &serde_json::to_value(&op.context).unwrap(),
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",
            params![
                id.to_string(),
                serde_json::to_string(&op.context.issue_binding).unwrap()
            ],
        )
        .unwrap();
    id
}

#[test]
fn upgraded_seed_home_reads_action_with_legacy_ticket_budget_9699() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seed.db");
    let legacy = Store::open(&path).unwrap();
    let project = project(&legacy, "legacy launch");
    let manager = session(&legacy, project, [0; 4], None);
    let worker = session(&legacy, project, [0; 4], None);
    let config = appoint(&legacy, project, manager);
    let (issue, number) = issue(&legacy, project, "legacy Issue");
    let action = bind_worker(&legacy, &config, issue, worker);
    let budget = serde_json::json!({"issue_id": issue, "limit_micro_usd": 500_000});
    for sql in [
        "UPDATE harness_manager_v2_operations
         SET payload_json=json_set(payload_json,'$.issue_binding.ticket_budget',json(?2))
         WHERE id=?1",
        "UPDATE harness_manager_v2_records
         SET payload_json=json_set(payload_json,'$.issue_binding.ticket_budget',json(?2))
         WHERE kind='lifecycle_context' AND record_key=?1",
    ] {
        assert_eq!(
            legacy
                .conn
                .execute(sql, params![action.to_string(), budget.to_string()])
                .unwrap(),
            1
        );
    }
    drop(legacy);

    let seed = Store::open_seed(&path).unwrap();
    let stored_limit: i64 = seed
        .conn
        .query_row(
            "SELECT json_extract(payload_json,'$.issue_binding.ticket_budget.limit_micro_usd')
             FROM harness_manager_v2_operations WHERE id=?1",
            [action.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_limit, 500_000);
    let action = seed.manager_action_operation(action).unwrap().unwrap();
    assert_eq!(action.context.target_session_id, Some(worker));
    let binding = action.context.issue_binding.unwrap();
    assert_eq!(binding.issue_id, issue);
    assert_eq!(binding.display_number, number);
    assert!(
        serde_json::to_value(binding)
            .unwrap()
            .get("ticket_budget")
            .is_none()
    );
}

struct Entry<'a> {
    state: &'a str,
    refusal: Option<&'a str>,
    issue: Option<i64>,
    enqueued: String,
    admitted: Option<String>,
    finished: String,
}

fn entry(store: &Store, project: Uuid, entry: &Entry<'_>) {
    entry_with_gate(store, project, entry, RollingQueueGate::Rsi);
}

fn entry_with_gate(store: &Store, project: Uuid, entry: &Entry<'_>, gate: RollingQueueGate) {
    let id = Uuid::new_v4().to_string();
    let outcome = entry
        .refusal
        .map(|refusal| serde_json::json!({"landed_sha": null, "refusal": refusal}).to_string());
    store
        .conn
        .execute(
            "INSERT INTO rolling_queue_entries(id,project_id,repo_path,source_commit,source_session_id,
                binding,hot_files_json,test_filters_json,state,outcome_json,idempotency_key,
                enqueued_at,admitted_at,finished_at,row_version,issue,gate)
             VALUES (?1,?2,'/tmp/repo',?3,?4,'unbound','[]','[]',?5,?6,?1,?7,?8,?9,1,?10,?11)",
            params![
                id,
                project.to_string(),
                format!("{:040x}", Uuid::new_v4().as_u128() >> 1),
                Uuid::new_v4().to_string(),
                entry.state,
                outcome,
                entry.enqueued,
                entry.admitted,
                entry.finished,
                entry.issue,
                gate.as_str()
            ],
        )
        .unwrap();
}

fn turn(store: &Store, session: Uuid, created_at: &str, foreground: &str, kind: &str) {
    store
        .conn
        .execute(
            "INSERT INTO model_invocations(id,purpose,invocation_kind,foreground,paid_risk,
                admission_status,status,trigger_source,session_id,created_at)
             VALUES (?1,'session.continue.resume',?2,?3,'paid','admitted','succeeded','test',?4,?5)",
            params![
                Uuid::new_v4().to_string(),
                kind,
                foreground,
                session.to_string(),
                created_at
            ],
        )
        .unwrap();
}

fn row<'a>(card: &'a WeeklyScorecard, project: Uuid) -> &'a ScorecardProjectRow {
    card.rows
        .iter()
        .find(|row| row.project_id == project)
        .expect("project row")
}

fn queue_request(project: Uuid, owner: Uuid, source: char) -> NewQueueEntry {
    NewQueueEntry {
        project_id: Some(project),
        repo_path: "/tmp/scorecard".into(),
        source_commit: source.to_string().repeat(40),
        source_session_id: owner,
        owner_epic_id: None,
        binding: RollingQueueBinding::Unbound,
        work_key: None,
        migration_version: None,
        hot_files: vec![],
        test_filters: vec!["rsid-ops=scorecard".into()],
        fixes_tests: vec![],
        idempotency_key: source.to_string(),
    }
}

#[test]
fn queue_health_measures_the_worked_edition_with_each_batch_member() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "RSI");
    let other = project(&store, "Other");
    let owner = session(&store, rsi, [0; 4], None);
    let until = DateTime::parse_from_rfc3339("2026-11-29T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let from = until - Duration::days(7);
    let enqueued = from - Duration::hours(1);
    let publish = RollingQueueOutcome {
        landed_sha: Some("a".repeat(40)),
        ..Default::default()
    };
    for source in ['a', 'b', 'c', 'd'] {
        store
            .enqueue_rolling_queue_source(&queue_request(rsi, owner, source), enqueued)
            .unwrap();
    }
    let batch = store
        .claim_rolling_queue_batch(from - Duration::minutes(20), 4)
        .unwrap()
        .unwrap();
    assert_eq!(batch.entries.len(), 4);
    let settlements: Vec<_> = batch
        .entries
        .iter()
        .map(|entry| (entry.id, RollingQueueEntryState::Published, publish.clone()))
        .collect();
    assert_eq!(
        store
            .settle_rolling_queue_entries(&settlements, from)
            .unwrap()
            .len(),
        4
    );

    for (source, elapsed, terminal, refusal) in [
        ('e', 12, RollingQueueEntryState::Published, None),
        (
            'f',
            28,
            RollingQueueEntryState::Failed,
            Some(QUEUE_REMOTE_READ_UNAVAILABLE),
        ),
        (
            '1',
            40,
            RollingQueueEntryState::Refused,
            Some("gate_failed"),
        ),
        ('2', 50, RollingQueueEntryState::Published, None),
        ('3', 60, RollingQueueEntryState::Superseded, None),
    ] {
        let request = queue_request(rsi, owner, source);
        let (entry, _) = store
            .enqueue_rolling_queue_source(&request, enqueued)
            .unwrap();
        let start = if source == '2' {
            until - Duration::minutes(elapsed) - Duration::nanoseconds(1)
        } else {
            from + Duration::days(1)
        };
        if terminal == RollingQueueEntryState::Failed {
            let mut attempt = from + Duration::hours(1);
            for _ in 0..rsi_common::rolling_queue::QUEUE_REMOTE_READ_REQUEUE_LIMIT {
                let claim = store
                    .claim_next_rolling_queue_entry(attempt)
                    .unwrap()
                    .unwrap();
                assert_eq!(claim.entry.id, entry.id);
                assert_eq!(
                    store
                        .requeue_remote_read_rolling_queue_entries(
                            claim.batch_id,
                            &[entry.id],
                            &serde_json::json!({"reason": QUEUE_REMOTE_READ_UNAVAILABLE}),
                            attempt + Duration::minutes(1),
                        )
                        .unwrap(),
                    vec![entry.id],
                );
                attempt += Duration::hours(1);
            }
        }
        let claim = store
            .claim_next_rolling_queue_entry(start)
            .unwrap()
            .unwrap();
        assert_eq!(claim.entry.id, entry.id);
        let outcome = if terminal == RollingQueueEntryState::Published {
            publish.clone()
        } else {
            RollingQueueOutcome {
                refusal: refusal.map(str::to_owned),
                ..Default::default()
            }
        };
        let finished = start + Duration::minutes(elapsed);
        assert!(
            store
                .settle_rolling_queue_entry(entry.id, terminal, &outcome, finished)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .settle_rolling_queue_entry(entry.id, terminal, &outcome, finished)
                .unwrap(),
            None
        );
        let (replayed, deduplicated) = store
            .enqueue_rolling_queue_source(&request, enqueued)
            .unwrap();
        assert!(deduplicated);
        assert_eq!(replayed.id, entry.id);
    }
    for source in ['4', '5'] {
        let (entry, _) = store
            .enqueue_rolling_queue_source(&queue_request(rsi, owner, source), enqueued)
            .unwrap();
        store
            .refuse_queued_rolling_queue_entry_for_source(
                entry.id,
                &entry.source_commit,
                PROVISIONAL_UNPROVABLE,
                "fixture proof refusal",
                from,
            )
            .unwrap()
            .unwrap();
    }
    store
        .enqueue_rolling_queue_source(&queue_request(rsi, owner, '6'), enqueued)
        .unwrap();
    for (project, finished, gate) in [
        (rsi, until, RollingQueueGate::Rsi),
        (rsi, from - Duration::nanoseconds(1), RollingQueueGate::Rsi),
        (other, from, RollingQueueGate::Rsi),
        (rsi, from, RollingQueueGate::GenericCargo),
    ] {
        entry_with_gate(
            &store,
            project,
            &Entry {
                state: "refused",
                refusal: Some(QUEUE_REMOTE_READ_UNAVAILABLE),
                issue: None,
                enqueued: timestamp(enqueued),
                admitted: Some(timestamp(enqueued)),
                finished: timestamp(finished),
            },
            gate,
        );
    }
    let card = super::edition(
        &mut store,
        until,
        7,
        None,
        Some(rsi),
        ScorecardLimits::default(),
        until,
    )
    .unwrap();
    let rsi_row = row(&card, rsi);
    let health = rsi_row.queue_health.as_ref().unwrap();
    assert_eq!(rsi_row.landings, 6);
    assert_eq!(rsi_row.refusals, 5);
    assert_eq!(rsi_row.gate_wall.samples, 9);
    assert_eq!(row(&card, other).refusals, 1);
    assert_eq!(row(&card, other).queue_health, None);
    assert_eq!(
        health.gate_wall,
        ScorecardDurations {
            samples: 8,
            median_secs: Some(1200.0),
            p90_secs: Some(3000.0),
        }
    );
    assert_eq!(
        (
            health.timing_eligible,
            health.pre_admission,
            health.missing_timing
        ),
        (8, 2, 0)
    );
    assert_eq!(
        health.refusals,
        ScorecardQueueRefusals {
            settled: 10,
            withdrawn: 1,
            infrastructure: 1,
            source_or_policy: 2,
            other_unknown: 1,
            ..Default::default()
        }
    );
    assert!(card.markdown.contains("20m / 50m — PASS"));
    assert!(
        card.markdown
            .contains("8 / 8 timed, 2 pre-admission, 0 missing; cutoff 2026-11-29T00:00:00Z")
    );
    assert!(card.markdown.contains("10.00%–20.00% — UNGRADED"));
}

#[test]
fn queue_health_preserves_a_refused_entry_after_its_replacement_publishes() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "RSI");
    let owner = session(&store, rsi, [0; 4], None);
    let now = end() - Duration::hours(1);
    let (old, _) = store
        .enqueue_rolling_queue_source(&queue_request(rsi, owner, 'a'), now)
        .unwrap();
    store
        .refuse_queued_rolling_queue_entry_conflicting_with_rolling(
            old.id,
            &old.source_commit,
            "fixture tip conflict",
            now,
        )
        .unwrap()
        .unwrap();
    let (new, _) = store
        .enqueue_rolling_queue_source_superseding(
            &queue_request(rsi, owner, 'b'),
            None,
            Some((old.id, &old.source_commit)),
            now,
        )
        .unwrap();
    let claim = store.claim_next_rolling_queue_entry(now).unwrap().unwrap();
    assert_eq!(claim.entry.id, new.id);
    store
        .settle_rolling_queue_entry(
            new.id,
            RollingQueueEntryState::Published,
            &RollingQueueOutcome {
                landed_sha: Some(new.source_commit),
                ..Default::default()
            },
            now,
        )
        .unwrap()
        .unwrap();
    let card = weekly_scorecard(&mut store, end(), 7, None, Some(rsi)).unwrap();
    let health = row(&card, rsi).queue_health.as_ref().unwrap();
    assert_eq!(
        health.refusals,
        ScorecardQueueRefusals {
            settled: 2,
            unknown_conflict: 1,
            ..Default::default()
        }
    );
    assert_eq!(health.gate_wall.samples, 1);
    assert_eq!(health.pre_admission, 1);
}

#[test]
fn queue_health_only_counts_valid_timings_and_preserves_unknown_attribution() {
    let mut acc = super::QueueHealthAcc::default();
    let before_target = timestamp(end() - Duration::minutes(20) + Duration::nanoseconds(1));
    let after_target = timestamp(end() - Duration::minutes(20) - Duration::nanoseconds(1));
    let finished = timestamp(end());
    let inverted = timestamp(end() + Duration::nanoseconds(1));
    acc.record("published", None, true, Some(&before_target), &finished);
    acc.record("published", None, true, Some(&after_target), &finished);
    acc.record("published", None, true, Some(&inverted), &finished);
    acc.record("published", None, true, Some("invalid"), &finished);
    acc.record("published", None, true, Some(&finished), "invalid");
    acc.record(
        "refused",
        Some(QUEUE_CONFLICTS_WITH_ROLLING),
        true,
        None,
        &finished,
    );
    acc.record(
        "refused",
        Some(PROVISIONAL_UNPROVABLE),
        false,
        None,
        &finished,
    );
    acc.record("refused", None, false, None, &finished);

    let health = acc.into_health(false);
    assert_eq!(
        health.gate_wall,
        ScorecardDurations {
            samples: 2,
            median_secs: Some(1199.999_999_999),
            p90_secs: Some(1200.000_000_001),
        }
    );
    assert_eq!(
        (
            health.timing_eligible,
            health.pre_admission,
            health.missing_timing
        ),
        (7, 1, 5)
    );
    assert_eq!(health.refusals.unknown_conflict, 1);
    assert_eq!(health.refusals.other_unknown, 1);

    let mut acc = super::QueueHealthAcc::default();
    for code in [
        "remote_read_unavailable",
        "infrastructure_host_failure",
        "queue_tool_build_infrastructure",
        "provisional_probe_inconclusive",
        "queue_tip_read_timeout",
        "queue_write_fence_unsupported",
        "queue_base_red",
        "queue_out_of_band_regate_exhausted",
        "queue_conflicts_with_rolling",
        "queue_batch_merge_conflict",
        "queue_compile_conflict",
        "policy_refused:crate_size",
        "claimed_fix_still_red",
        "filter_matches_no_tests",
        "release_build_failed:rsid",
        "provisional_unprovable",
        "scoped_test_rust_tool_build_failed",
        "gate_failed",
        "queue_gate_timeout",
        "queue_filter_derivation_failed",
        "lander_unavailable",
        "queue_suspect_daemon_crash_loop",
        "flaky_test",
        "remote_read_unavailable:untyped",
    ] {
        acc.record("failed", Some(code), true, Some(&finished), &finished);
    }
    assert_eq!(
        acc.refusals,
        ScorecardQueueRefusals {
            settled: 24,
            infrastructure: 6,
            rolling_base_red: 1,
            external_tip_movement: 1,
            proved_flake: 0,
            source_or_policy: 6,
            unknown_conflict: 3,
            other_unknown: 7,
            withdrawn: 0,
        }
    );
}

#[test]
fn queue_columns_count_landings_refusals_by_cause_and_time_percentiles() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let other = project(&store, "toolkit");
    // Published in the window: waits 10, 20, 30 minutes; gates 1, 2, 3 minutes.
    for (index, issue) in [Some(101), Some(101), None].into_iter().enumerate() {
        let minutes = (index as i64 + 1) * 10;
        let admitted = end() - Duration::hours(10);
        entry(
            &store,
            rsi,
            &Entry {
                state: "published",
                refusal: None,
                issue,
                enqueued: timestamp(admitted - Duration::minutes(minutes)),
                admitted: Some(timestamp(admitted)),
                finished: timestamp(admitted + Duration::minutes(minutes / 10)),
            },
        );
    }
    // Refusals by cause; one refused before admission has no timing sample.
    for (cause, admitted) in [
        ("gate_failed", Some(at(6))),
        ("gate_failed", Some(at(6))),
        ("queue_conflicts_with_rolling", None),
    ] {
        entry(
            &store,
            rsi,
            &Entry {
                state: "refused",
                refusal: Some(cause),
                issue: Some(102),
                enqueued: at(7),
                admitted,
                finished: at(5),
            },
        );
    }
    entry(
        &store,
        rsi,
        &Entry {
            state: "failed",
            refusal: Some("lander_unavailable"),
            issue: None,
            enqueued: at(7),
            admitted: Some(at(6)),
            finished: at(5),
        },
    );
    entry(
        &store,
        rsi,
        &Entry {
            state: "superseded",
            refusal: Some("queue_entry_superseded"),
            issue: None,
            enqueued: at(7),
            admitted: None,
            finished: at(5),
        },
    );
    // Outside the window (settled 8 days before the end): not counted.
    entry(
        &store,
        rsi,
        &Entry {
            state: "published",
            refusal: None,
            issue: Some(103),
            enqueued: at(8 * 24 + 1),
            admitted: Some(at(8 * 24)),
            finished: at(8 * 24),
        },
    );
    entry(
        &store,
        other,
        &Entry {
            state: "published",
            refusal: None,
            issue: Some(201),
            enqueued: at(3),
            admitted: Some(at(2)),
            finished: at(1),
        },
    );

    let card = weekly_scorecard(&mut store, end(), 7, None, Some(rsi)).unwrap();
    assert_eq!(card.from, end() - Duration::days(7));
    let rsi_row = row(&card, rsi);
    assert!(rsi_row.is_harness);
    assert_eq!(card.rows[0].project_id, rsi, "the harness row leads");
    assert_eq!(rsi_row.landings, 3);
    assert_eq!(rsi_row.landed_issues, 1);
    assert_eq!(rsi_row.refusals, 4);
    assert_eq!(
        rsi_row.refusals_by_cause,
        BTreeMap::from([
            ("gate_failed".to_string(), 2),
            ("lander_unavailable".to_string(), 1),
            ("queue_conflicts_with_rolling".to_string(), 1),
        ])
    );
    assert_eq!(rsi_row.withdrawn, 1);
    // Waits: 600, 1200, 1800 (published) and 3600 x3 (refused, failed).
    assert_eq!(rsi_row.queue_wait.samples, 6);
    assert_eq!(rsi_row.queue_wait.median_secs, Some(1800.0));
    assert_eq!(rsi_row.queue_wait.p90_secs, Some(3600.0));
    // Gates: 60, 120, 180 and 3600 x3.
    assert_eq!(rsi_row.gate_wall.median_secs, Some(180.0));
    assert_eq!(rsi_row.gate_wall.p90_secs, Some(3600.0));
    let other_row = row(&card, other);
    assert_eq!(other_row.landings, 1);
    assert_eq!(other_row.refusals, 0);
    assert_eq!(other_row.gate_wall.samples, 1);
    assert!(
        card.markdown
            .contains("| Rsi (harness) | 0 (0) | 0 / 0 | 3 (1) | 4 | 1 |")
    );
    assert!(card.incomplete_reasons.is_empty());

    // The project filter keeps one row; a cap marks the read incomplete.
    let filtered = weekly_scorecard(&mut store, end(), 7, Some(&[other]), Some(rsi)).unwrap();
    assert_eq!(filtered.rows.len(), 1);
    assert_eq!(filtered.rows[0].project_id, other);
    let capped = weekly_scorecard_with(
        &mut store,
        end(),
        7,
        None,
        None,
        ScorecardLimits {
            queue_entries: 2,
            ..ScorecardLimits::default()
        },
    )
    .unwrap();
    assert_eq!(capped.incomplete_reasons, vec!["queue_entries".to_string()]);
    assert!(capped.markdown.contains("**Incomplete**"));
}

#[test]
fn publication_lead_time_takes_percentiles_of_paired_published_entries() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let other = project(&store, "toolkit");
    let finished = end() - Duration::hours(1);
    for (wait, gate) in [(10, 90), (90, 10), (50, 60)] {
        let admitted = finished - Duration::minutes(gate);
        entry(
            &store,
            rsi,
            &Entry {
                state: "published",
                refusal: None,
                issue: Some(101),
                enqueued: timestamp(admitted - Duration::minutes(wait)),
                admitted: Some(timestamp(admitted)),
                finished: timestamp(finished),
            },
        );
    }
    for (project, state) in [
        (rsi, "refused"),
        (rsi, "failed"),
        (rsi, "superseded"),
        (other, "published"),
    ] {
        entry(
            &store,
            project,
            &Entry {
                state,
                refusal: None,
                issue: None,
                enqueued: at(72),
                admitted: Some(at(48)),
                finished: at(24),
            },
        );
    }

    let card = weekly_scorecard(&mut store, end(), 7, Some(&[rsi]), Some(rsi)).unwrap();
    let row = row(&card, rsi);
    assert_eq!(row.landings, 3);
    assert_eq!(row.landed_issues, 1);
    assert_eq!(row.refusals, 2);
    assert_eq!(row.withdrawn, 1);
    assert_eq!(row.queue_wait.samples, 5);
    assert_eq!(row.gate_wall.samples, 5);
    let lead_time = row.publication_lead_time.as_ref().unwrap();
    assert_eq!(lead_time.samples, 3);
    assert_eq!(lead_time.median_secs, Some(100.0 * 60.0));
    assert_eq!(lead_time.p90_secs, Some(110.0 * 60.0));
    assert!(
        card.markdown
            .contains("OVER TARGET; 3 samples / 3 published")
    );

    let capped = weekly_scorecard_with(
        &mut store,
        end(),
        7,
        Some(&[rsi]),
        Some(rsi),
        ScorecardLimits {
            queue_entries: 6,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(capped.incomplete_reasons, vec!["queue_entries"]);
    assert!(
        capped
            .markdown
            .contains("UNGRADED; 2 samples / 2 published")
    );
}

#[test]
fn publication_lead_time_reports_partial_and_empty_coverage_in_the_settlement_window() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let other = project(&store, "toolkit");
    let from = end() - Duration::days(7);
    for (enqueued, finished) in [
        (from - Duration::hours(1) - Duration::nanoseconds(1), from),
        (from + Duration::hours(2), from + Duration::hours(1)),
        (end() - Duration::hours(3), end()),
    ] {
        entry(
            &store,
            rsi,
            &Entry {
                state: "published",
                refusal: None,
                issue: None,
                enqueued: timestamp(enqueued),
                admitted: None,
                finished: timestamp(finished),
            },
        );
    }

    let card = weekly_scorecard(&mut store, end(), 7, None, Some(rsi)).unwrap();
    let rsi_row = row(&card, rsi);
    assert_eq!(rsi_row.landings, 2);
    assert_eq!(rsi_row.queue_wait.samples, 0);
    assert_eq!(rsi_row.gate_wall.samples, 0);
    let lead_time = rsi_row.publication_lead_time.as_ref().unwrap();
    assert_eq!(lead_time.samples, 1);
    assert_eq!(lead_time.median_secs, Some(3600.000_000_001));
    assert_eq!(lead_time.p90_secs, lead_time.median_secs);
    assert!(
        card.markdown
            .contains("UNGRADED; 1 samples / 2 published, partial")
    );
    assert_eq!(
        row(&card, other).publication_lead_time,
        Some(Default::default())
    );
}

#[test]
fn issue_columns_count_distinct_opened_closed_and_cancelled_in_the_window() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let (closed, _) = issue(&store, rsi, "closed twice");
    let (cancelled, _) = issue(&store, rsi, "cancelled");
    issue(&store, rsi, "still open");
    store
        .update_issue_status(closed, IssueStatus::Closed)
        .unwrap();
    store
        .update_issue_status(closed, IssueStatus::Open)
        .unwrap();
    store
        .update_issue_status(closed, IssueStatus::Closed)
        .unwrap();
    store
        .update_issue_status(cancelled, IssueStatus::Cancelled)
        .unwrap();

    let last_event: String = store
        .conn
        .query_row("SELECT MAX(occurred_at) FROM issue_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    let until = super::parse(&last_event).unwrap() + Duration::minutes(1);
    let card = weekly_scorecard(&mut store, until, 7, None, None).unwrap();
    let rsi_row = row(&card, rsi);
    assert_eq!(rsi_row.issues_opened, 3);
    assert_eq!(
        rsi_row.issues_closed, 1,
        "an Issue closed twice counts once"
    );
    assert_eq!(rsi_row.issues_cancelled, 1);

    // A window that ended before the events counts none of them.
    let earlier = weekly_scorecard(&mut store, until - Duration::days(2), 1, None, None).unwrap();
    let earlier_row = row(&earlier, rsi);
    assert_eq!(
        (earlier_row.issues_opened, earlier_row.issues_closed),
        (0, 0)
    );
    assert!(earlier_row.is_idle());
    let idle_line = earlier
        .markdown
        .lines()
        .find(|line| line.starts_with("No activity: "))
        .expect("an idle line");
    assert!(idle_line.contains("Rsi"), "{idle_line}");
}

#[test]
fn tokens_per_landed_issue_sum_bound_sessions_and_their_successors_only() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let manager = session(&store, rsi, [1_000_000, 0, 0, 0], None);
    let config = appoint(&store, rsi, manager);
    let (first, first_number) = issue(&store, rsi, "first");
    let (second, second_number) = issue(&store, rsi, "second");
    let (_, unbound_number) = issue(&store, rsi, "landed by the manager");
    let (unlanded, _) = issue(&store, rsi, "not landed");
    // Issue one: a worker and its rotation successor; Issue two: one worker.
    let worker = session(&store, rsi, [100, 10, 20, 1_000], None);
    let _successor = session(&store, rsi, [200, 20, 0, 2_000], Some(worker));
    let second_worker = session(&store, rsi, [300, 30, 0, 0], None);
    let idle_worker = session(&store, rsi, [9_999, 0, 0, 0], None);
    bind_worker(&store, &config, first, worker);
    bind_worker(&store, &config, second, second_worker);
    bind_worker(&store, &config, unlanded, idle_worker);
    for number in [first_number, second_number, unbound_number] {
        entry(
            &store,
            rsi,
            &Entry {
                state: "published",
                refusal: None,
                issue: Some(number),
                enqueued: at(3),
                admitted: Some(at(2)),
                finished: at(1),
            },
        );
    }

    let card = weekly_scorecard(&mut store, end(), 7, None, None).unwrap();
    let tokens = &row(&card, rsi).tokens;
    assert_eq!(tokens.landed_issues_bound, 2);
    assert_eq!(tokens.landed_issues_unbound, 1);
    assert_eq!(tokens.sessions, 3, "{tokens:?}");
    assert_eq!(tokens.input_tokens, 600);
    assert_eq!(tokens.output_tokens, 60);
    assert_eq!(tokens.cache_creation_tokens, 20);
    assert_eq!(tokens.cache_read_tokens, 3_000);
    assert_eq!(tokens.per_landed_issue, Some(3_680 / 2));
    assert!(card.markdown.contains("1.8k (2 of 3 bound)"));

    // No bound session: unknown, never zero.
    let bare = project(&store, "bare");
    let (_, bare_number) = issue(&store, bare, "pushed by a manager");
    entry(
        &store,
        bare,
        &Entry {
            state: "published",
            refusal: None,
            issue: Some(bare_number),
            enqueued: at(3),
            admitted: Some(at(2)),
            finished: at(1),
        },
    );
    let card = weekly_scorecard(&mut store, end(), 7, None, None).unwrap();
    let bare_tokens = &row(&card, bare).tokens;
    assert_eq!(bare_tokens.per_landed_issue, None);
    assert_eq!(bare_tokens.landed_issues_unbound, 1);
}

fn pipeline_node(store: &Store, execution: &str, node: &str, session: Option<Uuid>) {
    store
        .conn
        .execute(
            "INSERT INTO topology_node_attempts(id,execution_id,node_id,iteration,attempt_no,node_kind,
                status,dedup_key,session_id,input_json,created_at,updated_at)
             VALUES (?1,?2,?3,0,1,'session','succeeded',?1,?4,'{}',?5,?5)",
            params![
                Uuid::new_v4().to_string(),
                execution,
                node,
                session.map(|id| id.to_string()),
                at(4)
            ],
        )
        .unwrap();
}

fn pipeline_execution(store: &Store, project: Uuid, number: i64) -> String {
    let id = Uuid::new_v4().to_string();
    let input = serde_json::json!({"issue": {"project_id": project, "display_number": number}});
    store
        .conn
        .execute(
            "INSERT INTO topology_executions(id,topology_name_snapshot,workflow_id,definition_json,
                definition_digest,project_id,requested_by_kind,repo_root,base_commit,
                custody_plan_json,status,input_json,created_at,updated_at)
             VALUES (?1,'issue-pipeline','w','{}','d',?2,'manager','/tmp/repo','abc','{}',
                'succeeded',?3,?4,?4)",
            params![id, project.to_string(), input.to_string(), at(4)],
        )
        .unwrap();
    id
}

#[test]
fn tokens_per_landed_issue_count_pipeline_node_sessions_once_each() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let (_, number) = issue(&store, rsi, "landed by a pipeline");
    let (_, other_number) = issue(&store, rsi, "pipeline for another project");
    let implement = session(&store, rsi, [100, 10, 0, 0], None);
    let fix = session(&store, rsi, [200, 20, 0, 1_000], None);
    let review = session(&store, rsi, [300, 30, 0, 0], None);
    let execution = pipeline_execution(&store, rsi, number);
    pipeline_node(&store, &execution, "implement", Some(implement));
    pipeline_node(&store, &execution, "fix", Some(fix));
    pipeline_node(&store, &execution, "fix_again", Some(fix));
    pipeline_node(&store, &execution, "review", Some(review));
    pipeline_node(&store, &execution, "land", None);
    let other = project(&store, "Other");
    let foreign = session(&store, other, [9_999, 0, 0, 0], None);
    let foreign_execution = pipeline_execution(&store, other, other_number);
    pipeline_node(&store, &foreign_execution, "implement", Some(foreign));
    entry(
        &store,
        rsi,
        &Entry {
            state: "published",
            refusal: None,
            issue: Some(number),
            enqueued: at(3),
            admitted: Some(at(2)),
            finished: at(1),
        },
    );

    let card = weekly_scorecard(&mut store, end(), 7, None, None).unwrap();
    let tokens = &row(&card, rsi).tokens;
    assert_eq!(tokens.landed_issues_bound, 1, "{tokens:?}");
    assert_eq!(tokens.landed_issues_unbound, 0);
    assert_eq!(tokens.sessions, 3, "{tokens:?}");
    assert_eq!(tokens.input_tokens, 600);
    assert_eq!(tokens.output_tokens, 60);
    assert_eq!(tokens.cache_read_tokens, 1_000);
    assert_eq!(tokens.per_landed_issue, Some(1_660));
}

#[test]
fn manager_turns_follow_the_seat_lineage_and_retired_appointments_in_the_window() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let seat = session(&store, rsi, [0; 4], None);
    appoint(&store, rsi, seat);
    // The seat rotated: an archived predecessor with a committed edge.
    let successor = session(&store, rsi, [0; 4], Some(seat));
    store
        .conn
        .execute(
            "UPDATE sessions SET status='Archived' WHERE id=?1",
            [seat.to_string()],
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO harness_manager_rotation_edges(predecessor_session_id,successor_session_id,committed_at)
             VALUES (?1,?2,?3)",
            params![seat.to_string(), successor.to_string(), at(30)],
        )
        .unwrap();
    // An appointment retired inside the window, and one retired before it.
    let retired = session(&store, rsi, [0; 4], None);
    let long_retired = session(&store, rsi, [0; 4], None);
    for (manager, retired_at) in [(retired, at(48)), (long_retired, at(24 * 9))] {
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_retired_appointments(project_id,manager_session_id,retired_at)
                 VALUES (?1,?2,?3)",
                params![rsi.to_string(), manager.to_string(), retired_at],
            )
            .unwrap();
    }
    let worker = session(&store, rsi, [0; 4], None);
    for (session, created_at) in [
        (seat, at(40)),
        (successor, at(20)),
        (successor, at(10)),
        (retired, at(60)),
        // Outside the window, a non-seat session, a long-retired seat.
        (successor, at(24 * 8)),
        (worker, at(10)),
        (long_retired, at(10)),
    ] {
        turn(
            &store,
            session,
            &created_at,
            "foreground",
            "session_lifecycle",
        );
    }
    // A background title call is not a turn.
    turn(&store, successor, &at(5), "background", "background");

    let card = weekly_scorecard(&mut store, end(), 7, None, None).unwrap();
    let rsi_row = row(&card, rsi);
    assert_eq!(rsi_row.manager_turns, Some(4));
    assert_eq!(rsi_row.manager_sessions, 3);

    let empty = project(&store, "no manager");
    let card = weekly_scorecard(&mut store, end(), 7, None, None).unwrap();
    assert_eq!(row(&card, empty).manager_turns, Some(0));
}

#[test]
fn hub_counts_deploy_restarts_incidents_watchdog_trips_and_forced_shutdowns() {
    let mut store = Store::open_in_memory().unwrap();
    let deploy = |state: &str, reason: Option<&str>, restarted: Option<String>, settled: String| {
        store
            .conn
            .execute(
                "INSERT INTO agent_deploys(id,idempotency_digest,request_fingerprint,sha,manifest_json,
                    state,reason,created_at,deadline_at,restarted_at,settled_at,origin)
                 VALUES (?1,?2,?2,?3,'{}',?4,?5,?6,?6,?7,?8,'operator')",
                params![
                    Uuid::new_v4().to_string(),
                    format!("{:064x}", Uuid::new_v4().as_u128()),
                    format!("{:040x}", Uuid::new_v4().as_u128() >> 1),
                    state,
                    reason,
                    settled,
                    restarted,
                    settled
                ],
            )
            .unwrap();
    };
    deploy("succeeded", None, Some(at(30)), at(30));
    deploy("succeeded", None, Some(at(20)), at(20));
    deploy(
        "failed",
        Some("Policy denied: deploy_not_authorized"),
        None,
        at(10),
    );
    deploy(
        "timed_out",
        Some("quiet point not reached: landing_in_progress"),
        None,
        at(9),
    );
    deploy("failed", Some("Something odd"), None, at(8));
    // Before the window.
    deploy("succeeded", None, Some(at(24 * 8)), at(24 * 8));
    for observed in [at(5), at(24 * 9)] {
        store
            .conn
            .execute(
                "INSERT INTO daemon_restart_records(id,version,observed_at,last_healthy_at,failed_probes_json)
                 VALUES (?1,1,?2,?2,'[\"rpc_timeout\"]')",
                params![Uuid::new_v4().to_string(), observed],
            )
            .unwrap();
    }
    for (signature, recorded) in [
        ("forced_shutdown:signal:sigterm", at(4)),
        ("lander:refused:gate_failed", at(4)),
    ] {
        store
            .conn
            .execute(
                "INSERT INTO friction_events(signature,recorded_at) VALUES (?1,?2)",
                params![signature, recorded],
            )
            .unwrap();
    }

    let hub = weekly_scorecard(&mut store, end(), 7, None, None)
        .unwrap()
        .hub;
    assert_eq!(hub.daemon_restarts, None, "no durable boot record");
    assert_eq!(hub.deploy_restarts, 2);
    assert_eq!(hub.watchdog_restarts, 1);
    assert_eq!(hub.restarts_lower_bound, 3);
    assert_eq!(hub.forced_shutdowns, 1);
    assert_eq!(
        (
            hub.deploys_succeeded,
            hub.deploys_failed,
            hub.deploys_timed_out
        ),
        (2, 2, 1)
    );
    assert_eq!(hub.incidents, 5);
    assert_eq!(
        hub.deploy_failures_by_reason,
        BTreeMap::from([
            ("deploy_not_authorized".to_string(), 1),
            ("landing_in_progress".to_string(), 1),
            ("other".to_string(), 1),
        ])
    );
}

#[test]
fn restart_journal_counts_starts_and_crashes_only_when_it_covers_the_window() {
    use crate::daemon_lifecycle::JournalRecord;
    let start = |hours: i64| JournalRecord::Start {
        pid: 1,
        at: at(hours),
        boot_id: None,
    };
    let stop = |hours: i64, reason: &str| JournalRecord::Stop {
        pid: 1,
        at: at(hours),
        reason: reason.into(),
        active: vec![],
        detail: None,
    };
    let from = end() - Duration::days(7);
    // Covers the window: a start before it, a drained restart and a crash
    // (a start with no stop before the next start) inside it.
    let covering = vec![
        start(24 * 8),
        stop(30, "drain_restart"),
        start(29),
        start(10),
    ];
    let mut hub = ScorecardHub {
        restarts_lower_bound: 1,
        incidents: 2,
        ..ScorecardHub::default()
    };
    apply_restart_journal(&mut hub, &covering, from, end());
    assert_eq!(hub.daemon_restarts, Some(2));
    assert_eq!(hub.crash_stops, Some(1));
    assert_eq!(hub.restarts_lower_bound, 2);
    assert_eq!(hub.incidents, 3);

    // A trimmed journal that starts inside the window is a floor only.
    let trimmed = vec![start(30), start(29), start(28)];
    let mut hub = ScorecardHub {
        restarts_lower_bound: 1,
        ..ScorecardHub::default()
    };
    apply_restart_journal(&mut hub, &trimmed, from, end());
    assert_eq!(hub.daemon_restarts, None);
    assert_eq!(hub.crash_stops, None);
    assert_eq!(hub.restarts_lower_bound, 3);
}

#[test]
fn agent_read_sees_its_own_project_and_the_operator_read_every_project() {
    let mut store = Store::open_in_memory().unwrap();
    let own = project(&store, "own");
    let foreign = project(&store, "foreign");
    let caller = session(&store, own, [0; 4], None);
    let now = end();
    let code = |result: Result<WeeklyScorecard>| match result {
        Err(crate::error::DaemonError::InvalidParam(code)) => code,
        other => panic!("expected a refusal, got {other:?}"),
    };

    let card = agent_scorecard(&mut store, caller, &Default::default(), now, None, &[]).unwrap();
    assert_eq!(
        card.rows
            .iter()
            .map(|row| row.project_id)
            .collect::<Vec<_>>(),
        vec![own]
    );
    assert!(
        card.markdown.contains("No activity: own."),
        "{}",
        card.markdown
    );
    let foreign_only = GetWeeklyScorecardParams {
        project_id: Some(foreign),
        ..Default::default()
    };
    assert_eq!(
        code(agent_scorecard(
            &mut store,
            caller,
            &foreign_only,
            now,
            None,
            &[]
        )),
        SCORECARD_NOT_AUTHORIZED
    );
    assert_eq!(
        code(agent_scorecard(
            &mut store,
            Uuid::new_v4(),
            &Default::default(),
            now,
            None,
            &[]
        )),
        SCORECARD_CALLER_UNAVAILABLE
    );
    let wide = GetWeeklyScorecardParams {
        days: Some(32),
        ..Default::default()
    };
    assert_eq!(
        code(agent_scorecard(&mut store, caller, &wide, now, None, &[])),
        rsi_common::scorecard::SCORECARD_INVALID_REQUEST
    );

    let operator =
        operator_scorecard(&mut store, &Default::default(), now, Some(own), &[]).unwrap();
    // The store also seeds its home project; every registered project is a row.
    let ids: Vec<Uuid> = operator.rows.iter().map(|row| row.project_id).collect();
    assert!(ids.contains(&foreign), "{ids:?}");
    assert_eq!(operator.rows[0].project_id, own, "the harness row leads");
    let one = operator_scorecard(&mut store, &foreign_only, now, None, &[]).unwrap();
    assert_eq!(one.rows.len(), 1);
    assert_eq!(one.rows[0].project_id, foreign);
}

#[test]
fn health_card_reads_count_disk_holds_operator_todos_and_the_previous_token_window() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "RSI");
    let manager = session(&store, rsi, [0; 4], None);
    let config = appoint(&store, rsi, manager);
    for (hours, tokens) in [(24, 100), (24 * 9, 400)] {
        let (id, number) = issue(&store, rsi, &format!("landed {hours}h ago"));
        let worker = session(&store, rsi, [tokens, 0, 0, 0], None);
        bind_worker(&store, &config, id, worker);
        entry(
            &store,
            rsi,
            &Entry {
                state: "published",
                refusal: None,
                issue: Some(number),
                enqueued: at(hours + 2),
                admitted: Some(at(hours + 1)),
                finished: at(hours),
            },
        );
    }
    let hold = |slot: i64, first: i64, last: i64| {
        store
            .conn
            .execute(
                "INSERT INTO disk_reserve_job_holds
                 (slot,job_id,owner_session_id,first_held_at,last_held_at,hold_json)
                 VALUES (?1,?2,?3,?4,?5,'{}')",
                params![
                    slot,
                    Uuid::new_v4().to_string(),
                    manager.to_string(),
                    at(first),
                    at(last)
                ],
            )
            .unwrap();
    };
    hold(0, 24 * 10, 24 * 9);
    hold(1, 24 * 8, 24 * 6);
    hold(2, 5, 4);
    // #9365: a hold filed on the unmeasured-filesystem sentinel is a pending probe, never a measured disk hold, so it never counts.
    store
        .conn
        .execute(
            "INSERT INTO disk_reserve_job_holds
             (slot,job_id,owner_session_id,first_held_at,last_held_at,hold_json)
             VALUES (3,?1,?2,?3,?4,?5)",
            params![
                Uuid::new_v4().to_string(),
                manager.to_string(),
                at(6),
                at(5),
                "{\"filesystem_id\":18446744073709551615,\"floor_bytes\":32212254720,\"free_bytes\":0}"
            ],
        )
        .unwrap();
    // #9379: the unreadable placeholder is no measured hold either, while a measured id still counts.
    for (slot, id) in [(4, "18446744073709551614"), (5, "4611686018427387905")] {
        store
            .conn
            .execute(
                "INSERT INTO disk_reserve_job_holds
                 (slot,job_id,owner_session_id,first_held_at,last_held_at,hold_json)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    slot,
                    Uuid::new_v4().to_string(),
                    manager.to_string(),
                    at(6),
                    at(5),
                    format!(
                        "{{\"filesystem_id\":{id},\"floor_bytes\":32212254720,\"free_bytes\":0}}"
                    )
                ],
            )
            .unwrap();
    }
    let todo = |key: &str, scope: &str, by: &str, created: i64, closed: Option<i64>| {
        store
            .conn
            .execute(
                "INSERT INTO operator_todos(id,scope,todo_key,title,how,added_by,status,
                    created_at,updated_at,closed_at,closed_by)
                 VALUES (?1,?2,?3,'t','h',?4,?5,?6,?6,?7,?8)",
                params![
                    Uuid::new_v4().to_string(),
                    scope,
                    key,
                    by,
                    if closed.is_some() {
                        "dismissed"
                    } else {
                        "open"
                    },
                    at(created),
                    closed.map(at),
                    closed.map(|_| "operator")
                ],
            )
            .unwrap();
    };
    let agent = format!("session:{manager}");
    todo("old-open", "p", &agent, 24 * 20, None);
    todo("old-closed", "p", &agent, 24 * 19, Some(24 * 18));
    todo("login", "p", &agent, 48, Some(40));
    todo("login-reopened", "p", &agent, 48, None);
    todo("notice", "operator", "operator", 30, Some(20));

    let read = |store: &mut Store| weekly_scorecard(store, end(), 7, None, Some(rsi)).unwrap();
    let card = read(&mut store);
    let rsi_row = row(&card, rsi);
    assert_eq!(rsi_row.tokens.per_landed_issue, Some(100));
    assert_eq!(
        rsi_row
            .previous_tokens
            .as_ref()
            .and_then(|tokens| tokens.per_landed_issue),
        Some(400)
    );
    let todos = card.hub.operator_todos.unwrap();
    assert_eq!(
        (
            todos.raised_by_agents,
            todos.raised_otherwise,
            todos.open_at_cutoff
        ),
        (1, 1, 2)
    );
    let holds = card.hub.disk_holds.unwrap();
    assert_eq!((holds.jobs, holds.complete), (3, false));

    store
        .conn
        .execute(
            "INSERT INTO disk_reserve_hours(slot,hour_start,first_sample_at,last_sample_at,
                minimum_free_bytes,sample_count,coverage_gap)
             VALUES (0,?1,?1,?1,1,1,0)",
            params![at(24 * 8)],
        )
        .unwrap();
    let holds = read(&mut store).hub.disk_holds.unwrap();
    assert_eq!((holds.jobs, holds.complete), (3, true));
}

#[test]
fn review_issues_are_not_counted_in_the_issue_columns() {
    let mut store = Store::open_in_memory().unwrap();
    let rsi = project(&store, "Rsi");
    let (work, _) = issue(&store, rsi, "work");
    let review = store
        .create_issue(&NewIssue {
            project_id: rsi,
            title: "review of work".into(),
            body: String::new(),
            priority: Some(2),
            labels: vec!["review".into()],
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .unwrap();
    for id in [work, review.id] {
        store.update_issue_status(id, IssueStatus::Closed).unwrap();
    }

    let last_event: String = store
        .conn
        .query_row("SELECT MAX(occurred_at) FROM issue_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    let until = super::parse(&last_event).unwrap() + Duration::minutes(1);
    let card = weekly_scorecard(&mut store, until, 7, None, Some(rsi)).unwrap();
    let rsi_row = row(&card, rsi);
    assert_eq!((rsi_row.issues_opened, rsi_row.issues_closed), (1, 1));
    assert!(
        card.markdown
            .contains("Reviews: 0 accepted / 0 changes requested (not counted as Issues)"),
        "{}",
        card.markdown
    );
}

/// #9344: the walk must probe `continued_from` per hop, not scan the project once per lineage row.
#[test]
fn lineage_tokens_walks_continued_from_not_the_whole_project() {
    let store = Store::open_in_memory().unwrap();
    let mut statement = store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {LINEAGE_TOKENS_SQL}"))
        .unwrap();
    let nulls = vec![rusqlite::types::Value::Null; statement.parameter_count()];
    let lines = statement
        .query_map(rusqlite::params_from_iter(nulls), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let joined = lines.join("\n");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("idx_sessions_continued_from")),
        "the lineage walk must seek idx_sessions_continued_from:\n{joined}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("manager_project_scope_candidates")),
        "the lineage walk must not scan the project's sessions per lineage row:\n{joined}"
    );
}

/// #9344: 100,000 sessions and 2,000 lineage roots answer the walk in milliseconds; the project-index plan took 10.6 s.
#[test]
fn lineage_tokens_answers_hub_scale_within_a_second() {
    let store = Store::open_in_memory().unwrap();
    store
        .conn
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
             INSERT INTO sessions (id, project_id, query, working_dir, status, created_at,
                                   updated_at, continued_from, total_input_tokens)
             SELECT printf('00000000-0000-4000-8000-%012d', i), 'scale', 'q', '/tmp', 'Completed',
                    '2026-12-01T00:00:00.000000000Z', '2026-12-01T00:00:00.000000000Z',
                    CASE WHEN i % 100 = 0
                         THEN printf('00000000-0000-4000-8000-%012d', i - 50) END, i
             FROM n",
        )
        .unwrap();
    let seeds = serde_json::to_string(
        &(1..=2000)
            .map(|i| format!("00000000-0000-4000-8000-{i:012}"))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let (count, input, ..): (u64, i64, i64, i64, i64) = store
        .conn
        .query_row(LINEAGE_TOKENS_SQL, params![seeds, 16i64, "scale"], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(count, 2000, "every root is reached");
    assert_eq!(input, 2_001_000, "the roots' lifetime input tokens");
    assert!(
        elapsed <= std::time::Duration::from_secs(1),
        "the hub-scale lineage walk took {elapsed:?}"
    );
}

/// #9344: opt-in measurement of the whole read on a copy of a hub-sized store.
/// Usage: SEED_SCORECARD_BENCH_DB=/tmp/hub.db cargo test -p rsid-ops --lib -- --ignored hub_store_scorecard_answers_within_ten_seconds
#[test]
#[ignore = "opt-in measurement: SEED_SCORECARD_BENCH_DB names a copy of the hub seed.db"]
fn hub_store_scorecard_answers_within_ten_seconds() {
    let path = std::env::var("SEED_SCORECARD_BENCH_DB")
        .expect("SEED_SCORECARD_BENCH_DB must name a copy of the hub seed.db");
    let mut store = Store::open_read_only_observer(std::path::Path::new(&path)).unwrap();
    let latest: String = store
        .conn
        .query_row("SELECT MAX(occurred_at) FROM issue_events", [], |row| {
            row.get(0)
        })
        .expect("the fixture must hold Issue events");
    let anchor = super::parse(&latest).unwrap();
    let (from, to) = (
        timestamp(anchor - Duration::days(7)),
        timestamp(anchor + Duration::minutes(1)),
    );
    let harness: String = store
        .conn
        .query_row(
            "SELECT project_id FROM issue_events
             WHERE occurred_at >= ?1 AND occurred_at < ?2
             GROUP BY project_id ORDER BY COUNT(*) DESC LIMIT 1",
            params![from, to],
            |row| row.get(0),
        )
        .expect("the fixture must hold a week of Issue events");
    let caller: String = store
        .conn
        .query_row(
            "SELECT id FROM sessions WHERE project_id = ?1 LIMIT 1",
            [&harness],
            |row| row.get(0),
        )
        .expect("the fixture must hold a session in that project");
    let harness = Uuid::parse_str(&harness).unwrap();
    let harness_path = store
        .load_projects()
        .unwrap()
        .into_iter()
        .find(|project| project.id == harness)
        .and_then(|project| project.path);
    let started = std::time::Instant::now();
    let card = read(
        &mut store,
        Some(Uuid::parse_str(&caller).unwrap()),
        &GetWeeklyScorecardParams {
            days: Some(7),
            ..Default::default()
        },
        harness_path.as_deref(),
        &[],
    )
    .unwrap();
    let elapsed = started.elapsed();
    assert!(
        !card.rows.is_empty(),
        "the fixture must answer project rows: {path}"
    );
    assert!(
        elapsed <= std::time::Duration::from_secs(10),
        "AgentGetScorecard took {elapsed:?} over {} rows",
        card.rows.len()
    );
}
