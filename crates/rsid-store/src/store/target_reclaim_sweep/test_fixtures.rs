use super::{PrepareTargetReclaimIntentResult, Store, TargetReclaimIntent};
use crate::store::sandbox_custody::{CustodyCause, NewCustodyRoot, SessionCustodyBinding};
use crate::test_support::make_test_session;
use chrono::Utc;
use rsi_common::types::{SandboxCleanupState, SandboxKind, SessionStatus};
use std::path::Path;
use uuid::Uuid;

pub fn seed_candidate(store: &mut Store, fixture: &Path, ordinal: u32) -> Uuid {
    let mut session = make_test_session();
    session.id = Uuid::from_u128(u128::from(ordinal) + 1);
    session.status = SessionStatus::Completed;
    session.created_at = chrono::DateTime::parse_from_rfc3339("2026-09-13T12:00:00.000000000Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        + chrono::Duration::minutes(i64::from(ordinal));
    session.updated_at = session.created_at;
    session.working_dir = fixture.join("repository");
    session.sandbox_kind = Some(SandboxKind::GitWorktree);
    session.sandbox_root = Some(fixture.join(format!("sandbox-{ordinal}")));
    session.sandbox_branch = Some(format!("seed/v119-{ordinal}"));
    session.sandbox_cleanup_state = Some(SandboxCleanupState::Live);
    let custody_id = Uuid::from_u128(u128::from(ordinal) + 10_000);
    store
        .insert_session_with_custody(
            &session,
            SessionCustodyBinding::New(NewCustodyRoot {
                custody_id,
                canonical_repo_dir: session.working_dir.to_string_lossy().into_owned(),
                sandbox_root: session
                    .sandbox_root
                    .as_ref()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                sandbox_branch: session.sandbox_branch.clone().unwrap(),
                repository_identity: "repo:v119-fixture".into(),
                source_commit: "a".repeat(40),
                cause: CustodyCause::FreshLaunch,
            }),
        )
        .unwrap();
    session.id
}

pub fn seed_intent(store: &mut Store, fixture: &Path, ordinal: u32) -> TargetReclaimIntent {
    seed_candidate(store, fixture, ordinal);
    let PrepareTargetReclaimIntentResult::Active(intent) = store
        .prepare_target_reclaim_intent(
            Uuid::from_u128(u128::from(ordinal) + 10_000),
            1,
            1,
            u64::from(ordinal) + 1,
        )
        .unwrap()
    else {
        panic!("new target reclaim fixture was not prepared");
    };
    intent
}

pub fn arm_enabled_resume_wake(store: &Store, owner: Uuid) {
    use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
    let now = Utc::now();
    store
        .insert_scheduled_job(&ScheduledJob {
            id: Uuid::new_v4(),
            name: "continuation".into(),
            message: "continue after work settles".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: now,
            },
            last_fired_at: None,
            next_fire_at: now,
            enabled: true,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: now,
            updated_at: now,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(owner),
        })
        .unwrap();
}

/// Arm an enabled wake of `owner` firing `fires_in` from now.
pub fn arm_wake_in(
    store: &Store,
    owner: Uuid,
    mode: rsi_common::types::WakeMode,
    fires_in: chrono::Duration,
    predicate: bool,
) -> Uuid {
    use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob};
    use rsi_common::wake_predicate::{WakePredicate, WakeWhenState};
    let now = Utc::now();
    let job = ScheduledJob {
        id: Uuid::new_v4(),
        name: "parked".into(),
        message: "continue".into(),
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: now,
        },
        last_fired_at: None,
        next_fire_at: now + fires_in,
        enabled: true,
        working_dir: None,
        provider: None,
        model: None,
        project_id: None,
        created_at: now,
        updated_at: now,
        wake_mode: mode,
        wake_session_id: Some(owner),
    };
    if predicate {
        store
            .insert_wake_when(
                &job,
                &WakeWhenState {
                    predicate: WakePredicate {
                        jobs_terminal: None,
                        sha_on_rolling: Some("a".repeat(40)),
                        shas_on_rolling: None,
                        issue_closed: None,
                        todo_closed: None,
                        topology_execution_settled: None,
                        health_anomaly: None,
                        settlement_run_settled: None,
                        sha_deployed: None,
                        project_id: None,
                        qa_green: None,
                        fire: None,
                    },
                    armed_at: now,
                    deadline: None,
                    repo_dir: None,
                    delivered_shas: Vec::new(),
                },
                false,
            )
            .unwrap();
    } else {
        store.insert_scheduled_job(&job).unwrap();
    }
    job.id
}

pub fn has_reclaim_target(store: &Store, custody: Uuid) -> bool {
    store
        .reclaim_terminal_target_locked(custody, 1)
        .unwrap()
        .is_some()
}

pub fn parked_wake_horizon() -> chrono::Duration {
    chrono::Duration::hours(crate::store::sandbox_custody::PARKED_WAKE_RECLAIM_HORIZON_HOURS)
}

pub fn arm_message_watch(store: &Store, owner: Uuid, watched: Uuid) {
    let tx =
        rusqlite::Transaction::new_unchecked(&store.conn, rusqlite::TransactionBehavior::Immediate)
            .unwrap();
    assert!(
        crate::store::agent_coordination::arm_agent_message_watch_in_tx(
            &tx,
            owner,
            watched,
            Utc::now()
        )
        .unwrap()
    );
    tx.commit().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn resume_wake_fences_only_its_seeded_owner() {
        let fixture = crate::test_support::disk_backed_tempdir("reclaim-fixture-wake");
        let mut store = Store::open_in_memory().unwrap();
        let owner = seed_candidate(&mut store, fixture.path(), 0);
        seed_candidate(&mut store, fixture.path(), 1);
        let custody = Uuid::from_u128(10_000);
        let other_custody = Uuid::from_u128(10_001);

        assert!(has_reclaim_target(&store, custody));
        arm_enabled_resume_wake(&store, owner);
        assert_eq!(
            store.target_reclaim_live_consumer(custody, 1).unwrap(),
            Some("enabled_wake")
        );
        assert!(has_reclaim_target(&store, other_custody));
    }
}
