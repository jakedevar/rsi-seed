use super::Store;
use crate::error::Result;
use rsid_store::store::migration_allocation::migration_allocation_view;
pub use rsid_store::store::migration_allocation::{
    MigrationAllocationClaim, MigrationAllocationHead,
};

#[rsid_store_ext::store_ext(MigrationAllocationStore)]
impl Store {
    pub fn migration_allocation_view(
        &self,
        repository: &str,
    ) -> Result<(
        Option<MigrationAllocationHead>,
        Vec<MigrationAllocationClaim>,
    )> {
        migration_allocation_view(&self.conn, repository)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use rsid_store::store::LATEST_SCHEMA_VERSION;
    use rsid_store::test_support::{
        MigrationAllocationChange, MigrationAllocationRequest, migration_allocation_apply,
        migration_allocation_apply_at_for_test, migration_allocation_events,
    };
    use std::sync::{Arc, Barrier};
    use uuid::Uuid;

    fn base() -> u32 {
        (LATEST_SCHEMA_VERSION - 1) as u32
    }

    fn source(n: char) -> String {
        std::iter::repeat_n(n, 40).collect()
    }
    fn seal(
        repo: &str,
        key: &str,
        source_commit: String,
        work_key: &str,
        epic_id: Uuid,
        version: u32,
        expires_at: DateTime<Utc>,
    ) -> MigrationAllocationRequest {
        MigrationAllocationRequest {
            repository: repo.into(),
            idempotency_key: key.into(),
            change: MigrationAllocationChange::Seal {
                source_commit,
                work_key: work_key.into(),
                epic_id,
                remote_tip: source('a'),
                landed_version: version,
                expires_at,
            },
        }
    }

    #[test]
    fn seal_order_release_and_replay_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allocation.db");
        let store = Store::open(&path).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let epic = Uuid::new_v4();
        let first = seal(
            "repo",
            "first",
            source('b'),
            "work-a",
            epic,
            base(),
            now + Duration::hours(1),
        );
        let second = seal(
            "repo",
            "second",
            source('c'),
            "work-b",
            epic,
            base(),
            now + Duration::hours(1),
        );
        let a = migration_allocation_apply_at_for_test(&store.conn, &first, now).unwrap();
        let b = migration_allocation_apply_at_for_test(&store.conn, &second, now).unwrap();
        assert_eq!(a.claim.as_ref().unwrap().assigned_version, base() + 1);
        assert_eq!(b.claim.as_ref().unwrap().assigned_version, base() + 2);
        assert_eq!(
            migration_allocation_apply_at_for_test(&store.conn, &first, now).unwrap(),
            a
        );
        drop(store);
        let store = Store::open(&path).unwrap();
        let a = a.claim.unwrap();
        let released = migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "release".into(),
                change: MigrationAllocationChange::Release {
                    claim_id: a.id,
                    source_commit: a.source_commit,
                    work_key: a.work_key,
                    epic_id: epic,
                    expected_row_version: a.row_version,
                },
            },
            now,
        )
        .unwrap();
        assert_eq!(released.claim.unwrap().state, "released");
        let (_, claims) = store.migration_allocation_view("repo").unwrap();
        assert_eq!(claims[1].assigned_version, base() + 1);
        assert_eq!(claims[1].row_version, 2);
    }

    #[test]
    fn publish_requires_queue_head_and_settlement_preserves_reviewed_source() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let epic = Uuid::new_v4();
        let a = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "first",
                source('b'),
                "a",
                epic,
                base(),
                now + Duration::hours(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let b = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "second",
                source('c'),
                "b",
                epic,
                base(),
                now + Duration::hours(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let begin = |claim: &MigrationAllocationClaim, key: &str| MigrationAllocationRequest {
            repository: "repo".into(),
            idempotency_key: key.into(),
            change: MigrationAllocationChange::BeginPublish {
                claim_id: claim.id,
                source_commit: claim.source_commit.clone(),
                work_key: claim.work_key.clone(),
                epic_id: epic,
                expected_row_version: claim.row_version,
                remote_tip: source('a'),
                candidate_commit: source('d'),
            },
        };
        assert!(
            migration_allocation_apply_at_for_test(&store.conn, &begin(&b, "early"), now).is_err()
        );
        let publishing =
            migration_allocation_apply_at_for_test(&store.conn, &begin(&a, "begin"), now)
                .unwrap()
                .claim
                .unwrap();
        assert!(
            migration_allocation_apply_at_for_test(
                &store.conn,
                &MigrationAllocationRequest {
                    repository: "repo".into(),
                    idempotency_key: "release-publishing".into(),
                    change: MigrationAllocationChange::Release {
                        claim_id: publishing.id,
                        source_commit: publishing.source_commit.clone(),
                        work_key: publishing.work_key.clone(),
                        epic_id: epic,
                        expected_row_version: publishing.row_version,
                    },
                },
                now
            )
            .is_err()
        );
        let consumed = migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "settle".into(),
                change: MigrationAllocationChange::SettlePublish {
                    claim_id: publishing.id,
                    source_commit: publishing.source_commit.clone(),
                    work_key: publishing.work_key.clone(),
                    epic_id: epic,
                    expected_row_version: publishing.row_version,
                    candidate_commit: source('d'),
                    published: true,
                    observed_tip: source('d'),
                    observed_version: base() + 1,
                },
            },
            now,
        )
        .unwrap();
        assert_eq!(consumed.claim.unwrap().state, "consumed");
        assert_eq!(consumed.head.landed_version, base() + 1);
        let (_, claims) = store.migration_allocation_view("repo").unwrap();
        assert_eq!(claims[0].source_commit, source('b'));
        assert_eq!(claims[1].assigned_version, base() + 2);
    }

    #[test]
    fn expiry_and_transfer_have_audit_and_fences() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let epic = Uuid::new_v4();
        let first = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "first",
                source('b'),
                "a",
                epic,
                base(),
                now + Duration::minutes(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let transfer = MigrationAllocationRequest {
            repository: "repo".into(),
            idempotency_key: "transfer".into(),
            change: MigrationAllocationChange::Transfer {
                claim_id: first.id,
                source_commit: first.source_commit.clone(),
                work_key: first.work_key.clone(),
                epic_id: epic,
                expected_row_version: first.row_version,
                new_source_commit: source('c'),
                new_work_key: "new-work".into(),
                new_epic_id: epic,
                expires_at: now + Duration::minutes(3),
            },
        };
        let moved = migration_allocation_apply_at_for_test(&store.conn, &transfer, now).unwrap();
        assert_eq!(moved.claim.as_ref().unwrap().source_commit, source('c'));
        let audit = migration_allocation_events(&store.conn, "repo", 0, 16).unwrap();
        assert_eq!(audit[1].action, "transfer");
        assert_eq!(audit[1].detail.as_ref().unwrap()["old_work_key"], "a");
        assert_eq!(
            audit[1].detail.as_ref().unwrap()["new_work_key"],
            "new-work"
        );
        assert!(
            migration_allocation_apply_at_for_test(
                &store.conn,
                &MigrationAllocationRequest {
                    repository: "repo".into(),
                    idempotency_key: "stale".into(),
                    change: MigrationAllocationChange::Release {
                        claim_id: first.id,
                        source_commit: first.source_commit,
                        work_key: first.work_key,
                        epic_id: epic,
                        expected_row_version: first.row_version,
                    },
                },
                now
            )
            .is_err()
        );
        migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "sweep".into(),
                change: MigrationAllocationChange::SweepExpired,
            },
            now + Duration::minutes(4),
        )
        .unwrap();
        assert_eq!(
            store.migration_allocation_view("repo").unwrap().1[0].state,
            "expired"
        );
        let events: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM migration_allocation_events WHERE repository='repo'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 3);
    }

    #[test]
    fn concurrent_seals_receive_distinct_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.db");
        // Create and migrate once before the two independent Store connections race.
        drop(Store::open(&path).unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let epic = Uuid::new_v4();
        let handles = ['b', 'c']
            .into_iter()
            .map(|letter| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = Store::open(&path).unwrap();
                    barrier.wait();
                    migration_allocation_apply(
                        &store.conn,
                        &seal(
                            "repo",
                            &format!("seal-{letter}"),
                            source(letter),
                            &format!("work-{letter}"),
                            epic,
                            base(),
                            Utc.with_ymd_and_hms(2099, 1, 1, 0, 0, 0).unwrap(),
                        ),
                    )
                    .unwrap()
                    .claim
                    .unwrap()
                    .assigned_version
                })
            })
            .collect::<Vec<_>>();
        let mut versions = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        versions.sort_unstable();
        assert_eq!(versions, vec![base() + 1, base() + 2]);
    }

    #[test]
    fn publishing_claim_survives_restart_and_requires_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uncertain.db");
        let store = Store::open(&path).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let epic = Uuid::new_v4();
        let sealed = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "seal",
                source('b'),
                "work",
                epic,
                base(),
                now + Duration::minutes(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let publishing = migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "begin".into(),
                change: MigrationAllocationChange::BeginPublish {
                    claim_id: sealed.id,
                    source_commit: sealed.source_commit.clone(),
                    work_key: sealed.work_key.clone(),
                    epic_id: epic,
                    expected_row_version: sealed.row_version,
                    remote_tip: source('a'),
                    candidate_commit: source('d'),
                },
            },
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "sweep".into(),
                change: MigrationAllocationChange::SweepExpired,
            },
            now + Duration::minutes(2),
        )
        .unwrap();
        assert_eq!(
            store.migration_allocation_view("repo").unwrap().1[0].state,
            "publishing"
        );
        let settled = migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "settle".into(),
                change: MigrationAllocationChange::SettlePublish {
                    claim_id: publishing.id,
                    source_commit: publishing.source_commit,
                    work_key: publishing.work_key,
                    epic_id: epic,
                    expected_row_version: publishing.row_version,
                    candidate_commit: source('d'),
                    published: true,
                    observed_tip: source('e'),
                    observed_version: base() + 1,
                },
            },
            now + Duration::minutes(2),
        )
        .unwrap();
        assert_eq!(settled.claim.unwrap().state, "consumed");
        assert_eq!(settled.head.remote_tip, source('e'));
    }

    #[test]
    fn observed_landing_consumes_claim_before_next_seal() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let epic = Uuid::new_v4();
        let first = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "first",
                source('b'),
                "work-a",
                epic,
                base(),
                now + Duration::hours(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let second = migration_allocation_apply_at_for_test(
            &store.conn,
            &seal(
                "repo",
                "second",
                source('c'),
                "work-b",
                epic,
                base(),
                now + Duration::hours(1),
            ),
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        let reconcile = MigrationAllocationRequest {
            repository: "repo".into(),
            idempotency_key: "observed-landing".into(),
            change: MigrationAllocationChange::ReconcileHead {
                expected_tip: source('a'),
                observed_tip: source('d'),
                observed_version: base() + 1,
                published_sources: vec![first.source_commit.clone()],
            },
        };
        assert_eq!(
            migration_allocation_apply_at_for_test(&store.conn, &reconcile, now)
                .unwrap()
                .head
                .landed_version,
            base() + 1
        );
        assert_eq!(
            migration_allocation_apply_at_for_test(&store.conn, &reconcile, now)
                .unwrap()
                .head
                .landed_version,
            base() + 1
        );
        let (_, claims) = store.migration_allocation_view("repo").unwrap();
        assert_eq!(claims[0].state, "consumed");
        assert_eq!(claims[1].id, second.id);
        assert_eq!(claims[1].assigned_version, base() + 2);
        let third = migration_allocation_apply_at_for_test(
            &store.conn,
            &MigrationAllocationRequest {
                repository: "repo".into(),
                idempotency_key: "third".into(),
                change: MigrationAllocationChange::Seal {
                    source_commit: source('e'),
                    work_key: "work-c".into(),
                    epic_id: epic,
                    remote_tip: source('d'),
                    landed_version: base() + 1,
                    expires_at: now + Duration::hours(1),
                },
            },
            now,
        )
        .unwrap()
        .claim
        .unwrap();
        assert_eq!(third.assigned_version, base() + 3);
    }
}
