//! #644: tell a job's owner and the appointed manager when a disk-floor hold
//! has persisted, so reclaim happens before the worker's own wake times out
//! (remainder of #582; the cargo-slot client is Python-only, so the daemon
//! watches the governor and records the notice here).
//!
//! One *hold* is one continuous stretch in which the host disk floor blocked a
//! job's governor wait; the governor's `disk_wait_started_at` names it.
//! [`Store::record_disk_hold_notice`] writes at most one notice per
//! `(job, hold)` to each recipient:
//!
//! - the job owner's agent mail, while the owner session is live;
//! - the project's manager inbox (`ledger_change`, subject
//!   `disk_floor_hold:<job>`, version = the hold start), unless the owner is
//!   that manager itself (its mail already tells it).
//!
//! Both routes are idempotent on the hold, so a repeated pass or a restarted
//! daemon records nothing new, and a later hold of the same job (a new start)
//! notifies again. Nothing here changes the floor or the job's admitted
//! timeout.

use super::Store;
use crate::error::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::agent_coordination::AgentSendMessageRequestV1;
use rsi_common::types::SessionStatus;
use rusqlite::{Transaction, TransactionBehavior, params};
use serde_json::Value;
use uuid::Uuid;

fn parse_id(raw: &str, what: &str) -> Result<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|error| crate::error::DaemonError::Store(format!("invalid {what} id: {error}")))
}

pub use rsi_common::disk_hold_report::{
    DISK_HOLD_NOTICE, DISK_HOLD_SUBJECT_PREFIX, DiskHoldReport, DiskHoldRoute,
    LAUNCH_HOLD_SUBJECT_PREFIX, LaunchHoldReport,
};

#[rsid_store_ext::store_ext(DiskHoldNoticeStore)]
impl Store {
    /// Route one persisting-hold notice (see the module docs). Idempotent per
    /// `(job, hold)`.
    ///
    /// # Errors
    /// A persistence error; the caller retries on its next pass.
    pub fn record_disk_hold_notice(&self, report: &DiskHoldReport) -> Result<DiskHoldRoute> {
        let owner = self.get_session(report.owner_session_id)?;
        let owner_live = owner.as_ref().is_some_and(|session| {
            matches!(
                session.status,
                SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
            )
        });
        let mut route = DiskHoldRoute::default();
        if owner_live {
            route.owner_mail = self.send_disk_hold_owner_mail(report)?;
        }
        let Some(project_id) = owner.and_then(|session| session.project_id) else {
            return Ok(route);
        };
        route.manager_notice = self.record_hold_manager_notice(
            project_id,
            Some(report.owner_session_id),
            &report.subject(),
            &report.hold_key(),
            &report.state(),
        )?;
        Ok(route)
    }

    /// Route one persisting launch-hold notice (#720) to the project manager.
    /// Idempotent per `(operation, hold)`; returns whether a notice was written.
    ///
    /// # Errors
    /// A persistence error; the caller retries on its next pass.
    pub fn record_launch_hold_notice(&self, report: &LaunchHoldReport) -> Result<bool> {
        self.record_hold_manager_notice(
            report.project_id,
            None,
            &report.subject(),
            &report.hold_key(),
            &report.state(),
        )
    }

    /// The due queued `create_session` operations of every project, oldest
    /// first, bounded by `limit` (the launches host admission or the sandbox
    /// allocator can hold, including `continue_from` continuations).
    ///
    /// # Errors
    /// A persistence error.
    pub fn queued_create_launches(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<(Uuid, Uuid)>> {
        let mut statement = self.conn.prepare(
            "SELECT o.id,o.project_id
               FROM harness_manager_v2_operations o
              WHERE o.kind=?1 AND o.state='queued' AND o.not_before<=?2
                AND json_extract(o.payload_json,'$.request.operation.action')='create_session'
              ORDER BY o.not_before,o.id LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![
                rsid_store::store::manager_actions::ACTION_KIND,
                now.to_rfc3339_opts(SecondsFormat::Nanos, true),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.map(|row| {
            let (id, project) = row?;
            Ok((parse_id(&id, "operation")?, parse_id(&project, "project")?))
        })
        .collect()
    }

    fn send_disk_hold_owner_mail(&self, report: &DiskHoldReport) -> Result<bool> {
        let owner = report.owner_session_id;
        let idempotency_key = format!("disk-floor-hold:{}:{}", report.job_id, report.hold_key());
        if self.agent_message_key_accepted(owner, &idempotency_key)? {
            return Ok(false);
        }
        let outcome = self.accept_agent_message(
            owner,
            None,
            &AgentSendMessageRequestV1 {
                target_session_id: owner,
                message: report.detail(),
                idempotency_key,
                expires_at: None,
            },
        )?;
        Ok(matches!(
            outcome,
            rsid_store::store::agent_coordination::AcceptAgentMessageOutcome::Accepted(_)
        ))
    }

    /// One `ledger_change` notice to the project manager, idempotent on
    /// `(subject, version)`. `skip_manager` is an owner that already learned
    /// of the hold by mail and is the manager itself.
    fn record_hold_manager_notice(
        &self,
        project_id: Uuid,
        skip_manager: Option<Uuid>,
        subject: &str,
        version: &str,
        state: &Value,
    ) -> Result<bool> {
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(false);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
            || skip_manager == Some(config.manager_session_id)
        {
            return Ok(false);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            tx.commit()?;
            return Ok(false);
        }
        self.ensure_manager_action_watch(&config, &format!("{subject}:{version}"))?; // sql-dynamic-ok: watch signature, not SQL
        self.insert_ledger_notice(
            &config,
            job_id,
            subject,
            version,
            state,
            &rsid_store::store::harness_manager_v2::now(),
        )?;
        self.refresh_manager_notice_job(job_id)?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use rsi_common::agent_jobs::JobHoldReservationV1;
    use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};
    use rsid_store::store::manager_coordinator::tests::fixture;
    use rsid_store::store::{NOTICE_ACTIONABLE_FIELD, NOTICE_ROUTINE_REASON_FIELD};
    use rsid_store::test_support::make_test_session;

    fn report(owner: Uuid, job: Uuid, held_since: DateTime<Utc>) -> DiskHoldReport {
        DiskHoldReport {
            job_id: job,
            owner_session_id: owner,
            held_since,
            held_secs: 200,
            free_bytes: 19_000_000_000,
            floor_bytes: 32_212_254_720,
            reclaimable_candidates: 2,
            projected_free_bytes: 19_000_000_000,
            requested_growth_bytes: 0,
            reserved_bytes: 0,
            reservation_count: 0,
            reservations: Vec::new(),
            reclaim: None,
            owner_target_bytes: None,
            unsatisfiable: false,
        }
    }

    fn count(store: &Store, sql: &str, arg: &str) -> i64 {
        store.conn.query_row(sql, [arg], |row| row.get(0)).unwrap()
    }

    fn mail_count(store: &Store, owner: Uuid) -> i64 {
        count(
            store,
            "SELECT COUNT(*) FROM agent_messages WHERE target_session_id=?1",
            &owner.to_string(),
        )
    }

    fn manager_count(store: &Store, job: Uuid) -> i64 {
        count(
            store,
            "SELECT COUNT(*) FROM harness_manager_notices
             WHERE kind='ledger_change' AND subject_id=?1",
            &format!("{DISK_HOLD_SUBJECT_PREFIX}{job}"),
        )
    }

    fn running_owner(store: &Store, project: Option<Uuid>) -> Uuid {
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        session.project_id = project;
        store.insert_session(&session).unwrap();
        session.id
    }

    #[test]
    fn one_hold_notifies_owner_and_manager_once_and_a_second_hold_again_644() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(
            &store,
            ManagerPolicyV2 {
                capabilities: vec![ManagerCapabilityV2::WorkPlan],
                ..Default::default()
            },
        );
        let owner = running_owner(&store, Some(config.project_id));
        let job = Uuid::new_v4();
        let first = report(owner, job, Utc::now() - Duration::minutes(4));

        let route = store.record_disk_hold_notice(&first).unwrap();
        assert_eq!(
            route,
            DiskHoldRoute {
                owner_mail: true,
                manager_notice: true
            }
        );
        // A repeated pass and a changed reading of the same hold add nothing.
        let mut grown = first.clone();
        grown.held_secs = 900;
        grown.free_bytes = 1;
        assert!(!store.record_disk_hold_notice(&first).unwrap().any());
        assert!(!store.record_disk_hold_notice(&grown).unwrap().any());
        assert_eq!(mail_count(&store, owner), 1);
        assert_eq!(manager_count(&store, job), 1);

        let state: String = store
            .conn
            .query_row(
                "SELECT state_json FROM harness_manager_notices WHERE subject_id=?1",
                [format!("{DISK_HOLD_SUBJECT_PREFIX}{job}")],
                |row| row.get(0),
            )
            .unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["record_kind"], DISK_HOLD_NOTICE);
        assert_eq!(state["job_id"], job.to_string());
        assert_eq!(state["free_bytes"], 19_000_000_000_u64);
        assert_eq!(state["floor_bytes"], 32_212_254_720_u64);
        assert_eq!(state["reclaimable_candidates"], 2);

        // The same job held again later is a new hold and notifies again.
        let second = report(owner, job, Utc::now());
        assert_eq!(
            store.record_disk_hold_notice(&second).unwrap(),
            DiskHoldRoute {
                owner_mail: true,
                manager_notice: true
            }
        );
        assert_eq!(mail_count(&store, owner), 2);
        assert_eq!(manager_count(&store, job), 2);
    }

    #[test]
    fn the_mail_text_names_the_job_the_free_space_the_floor_and_the_candidates_644() {
        let detail = report(Uuid::new_v4(), Uuid::from_u128(9), Utc::now()).detail();
        for needle in [
            &Uuid::from_u128(9).to_string(),
            "17.7 GiB free",
            "30.0 GiB floor",
            "2 reclaimable",
            "3 min",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
    }

    #[test]
    fn an_owner_without_a_manager_is_mailed_and_nothing_else_is_recorded_644() {
        let store = Store::open_in_memory().unwrap();
        let owner = running_owner(&store, Some(Uuid::new_v4()));
        let job = Uuid::new_v4();
        let route = store
            .record_disk_hold_notice(&report(owner, job, Utc::now()))
            .unwrap();
        assert_eq!(
            route,
            DiskHoldRoute {
                owner_mail: true,
                manager_notice: false
            }
        );
        assert_eq!(manager_count(&store, job), 0);
    }

    /// #4046: free space above the floor, held on 40 GiB of running reservations.
    fn reserved_hold(owner: Uuid, job: Uuid) -> DiskHoldReport {
        const GIB: u64 = 1_073_741_824;
        let holder = Uuid::from_u128(77);
        DiskHoldReport {
            free_bytes: 72 * GIB,
            floor_bytes: 30 * GIB,
            projected_free_bytes: 20 * GIB,
            requested_growth_bytes: 12 * GIB,
            reserved_bytes: 40 * GIB,
            reservation_count: 3,
            reservations: vec![JobHoldReservationV1 {
                job_id: Some(holder),
                label: None,
                remaining_bytes: 25 * GIB,
            }],
            ..report(owner, job, Utc::now())
        }
    }

    #[test]
    fn a_reservation_hold_reports_the_projection_and_says_to_wait_4046() {
        let report = reserved_hold(Uuid::new_v4(), Uuid::from_u128(9));
        assert!(report.explained_by_reservations());
        let detail = report.detail();
        for needle in [
            "projected free 20.0 GiB (10.0 GiB short of the 30.0 GiB floor)",
            "72.0 GiB free, 40.0 GiB reserved by 3 running builds, 12.0 GiB requested by this job",
            &Uuid::from_u128(77).to_string(),
            "25.0 GiB",
            "+2 more",
            "wait for the running builds",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
        assert!(
            detail.contains("do not free space by hand"),
            "advice: {detail}"
        );
        assert!(!detail.contains("scripts/clean-target"), "{detail}");
        let state = report.state();
        assert_eq!(state["projected_free_bytes"], 20_u64 * 1_073_741_824);
        assert_eq!(state["requested_growth_bytes"], 12_u64 * 1_073_741_824);
        assert_eq!(state["reserved_bytes"], 40_u64 * 1_073_741_824);
        assert_eq!(state["reservation_count"], 3);
        assert_eq!(
            state["reservations"][0]["job_id"],
            Uuid::from_u128(77).to_string()
        );
        assert_eq!(state["free_bytes"], 72_u64 * 1_073_741_824);
    }

    #[test]
    fn a_real_shortage_still_suggests_freeing_space_4046() {
        let report = report(Uuid::new_v4(), Uuid::from_u128(9), Utc::now());
        assert!(!report.explained_by_reservations());
        let detail = report.detail();
        assert!(
            detail.contains("projected free 17.7 GiB (12.3 GiB short of the 30.0 GiB floor)"),
            "{detail}"
        );
        assert!(detail.contains("0 running builds"), "{detail}");
        let mut zero = report.clone();
        zero.projected_free_bytes = 0;
        let zero = zero.detail();
        assert!(
            zero.contains("projected free 0.0 GiB (30.0 GiB short of the 30.0 GiB floor)"),
            "{zero}"
        );
        assert!(detail.contains("free space or let it run"), "{detail}");
        let mut none = report.clone();
        none.reclaimable_candidates = 0;
        assert!(
            none.detail().contains("free space by hand"),
            "{}",
            none.detail()
        );
        assert!(!detail.contains("wait for the running builds"), "{detail}");
    }

    fn launch_report(project: Uuid, op: Uuid, held_since: DateTime<Utc>) -> LaunchHoldReport {
        LaunchHoldReport {
            filesystem: "sandbox filesystem".into(),
            operation_id: op,
            project_id: project,
            held_since,
            held_secs: 190,
            reason: "sandbox_free_space".into(),
            free_bytes: 19_000_000_000,
            needed_bytes: 39_000_000_000,
        }
    }

    #[test]
    fn queued_create_launches_selects_ready_creates_and_continuations_727() {
        use rsi_common::harness_manager_v2::{
            ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
        };
        use rsi_common::types::{SessionKind, SessionProvider};

        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, ManagerPolicyV2::default());
        let create = || ManagerActionV2::CreateSession {
            required_mcp_connectors: None,
            build_free: false,
            evidence_only: None,
            issue: None,
            parent_id: config.epic_ids[0],
            kind: SessionKind::Task,
            query: "test".into(),
            launch: ManagerLaunchChoiceV2 {
                provider: SessionProvider::default(),
                model: "fixture".into(),
                effort: None,
            },
            sandbox_source: None,
        };
        let seed = |action, state| {
            store
                .seed_manager_action_with_context_for_test(
                    &config,
                    action,
                    state,
                    None,
                    config.manager_session_id,
                )
                .unwrap()
        };
        let fresh = seed(create(), ManagerActionStateV2::Queued);
        let continuation = seed(create(), ManagerActionStateV2::Queued);
        store.conn.execute("UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding.continue_from',?2) WHERE id=?1", params![continuation.to_string(), Uuid::new_v4().to_string()]).unwrap();
        seed(create(), ManagerActionStateV2::Succeeded);
        seed(
            ManagerActionV2::CreateContainer {
                parent_id: None,
                kind: SessionKind::Group,
                name: "group".into(),
                tags: vec![],
            },
            ManagerActionStateV2::Queued,
        );
        let other_kind = seed(create(), ManagerActionStateV2::Queued);
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET kind='other' WHERE id=?1",
                [other_kind.to_string()],
            )
            .unwrap();
        let future = seed(create(), ManagerActionStateV2::Queued);
        let now = Utc::now();
        store
            .conn
            .execute(
                "UPDATE harness_manager_v2_operations SET not_before=?2 WHERE id=?1",
                params![
                    future.to_string(),
                    (now + Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Nanos, true)
                ],
            )
            .unwrap();
        let mut actual = store.queued_create_launches(now, 64).unwrap();
        actual.sort_unstable();
        let mut expected = vec![
            (fresh, config.project_id),
            (continuation, config.project_id),
        ];
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn a_held_launch_notifies_the_manager_once_per_hold_and_names_the_numbers_720() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(
            &store,
            ManagerPolicyV2 {
                capabilities: vec![ManagerCapabilityV2::WorkPlan],
                ..Default::default()
            },
        );
        let op = Uuid::new_v4();
        let first = launch_report(config.project_id, op, Utc::now() - Duration::minutes(4));
        assert!(store.record_launch_hold_notice(&first).unwrap());
        let mut grown = first.clone();
        grown.held_secs = 900;
        grown.free_bytes = 1;
        assert!(!store.record_launch_hold_notice(&first).unwrap());
        assert!(!store.record_launch_hold_notice(&grown).unwrap());
        let subject = format!("{LAUNCH_HOLD_SUBJECT_PREFIX}{op}");
        let state: String = store
            .conn
            .query_row(
                "SELECT state_json FROM harness_manager_notices WHERE subject_id=?1",
                [&subject],
                |row| row.get(0),
            )
            .unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["operation_id"], op.to_string());
        assert_eq!(state["free_bytes"], 19_000_000_000_u64);
        assert_eq!(state["needed_bytes"], 39_000_000_000_u64);
        let detail = state["detail"].as_str().unwrap();
        for needle in [
            &op.to_string(),
            "19000000000 free bytes",
            "39000000000 needed bytes",
        ] {
            assert!(detail.contains(needle), "{needle} missing: {detail}");
        }
        // The same launch held again later is a new hold and notifies again.
        let second = launch_report(config.project_id, op, Utc::now());
        assert!(store.record_launch_hold_notice(&second).unwrap());
        let total: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM harness_manager_notices WHERE subject_id=?1",
                [&subject],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(total, 2);
    }

    /// The wake-worthy (non-routine) undelivered notices on the transport that
    /// carries `job`'s hold notice.
    fn wake_count_of(store: &Store, job: Uuid) -> i64 {
        let notice_job: String = store
            .conn
            .query_row(
                "SELECT job_id FROM harness_manager_notices WHERE subject_id=?1",
                [format!("{DISK_HOLD_SUBJECT_PREFIX}{job}")],
                |row| row.get(0),
            )
            .unwrap();
        store
            .manager_notice_undelivered_wake_count(Uuid::parse_str(&notice_job).unwrap())
            .unwrap()
    }

    /// #4475: a hold the manager cannot act on (reservations explain it, or
    /// the reclaim sweep has targets) is a routine notice that never wakes
    /// the manager on its own; a real shortage with nothing to reclaim still
    /// wakes it. Both are recorded and readable.
    #[test]
    fn only_a_hold_the_manager_can_act_on_wakes_it_4475() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(
            &store,
            ManagerPolicyV2 {
                capabilities: vec![ManagerCapabilityV2::WorkPlan],
                ..Default::default()
            },
        );
        store
            .manager_inbox(config.manager_session_id, &Default::default())
            .unwrap();
        let owner = running_owner(&store, Some(config.project_id));

        let reserved_job = Uuid::new_v4();
        let reserved = reserved_hold(owner, reserved_job);
        assert!(!reserved.manager_actionable());
        assert_eq!(reserved.state()[NOTICE_ACTIONABLE_FIELD], false);
        assert!(
            reserved.state()[NOTICE_ROUTINE_REASON_FIELD]
                .as_str()
                .unwrap()
                .contains("reservations")
        );
        assert!(
            store
                .record_disk_hold_notice(&reserved)
                .unwrap()
                .manager_notice
        );
        assert_eq!(wake_count_of(&store, reserved_job), 0);

        let sweepable_job = Uuid::new_v4();
        let sweepable = report(owner, sweepable_job, Utc::now());
        assert!(sweepable.reclaimable_candidates > 0);
        assert!(!sweepable.manager_actionable());
        assert!(
            store
                .record_disk_hold_notice(&sweepable)
                .unwrap()
                .manager_notice
        );
        assert_eq!(wake_count_of(&store, sweepable_job), 0);

        // A real shortage with nothing to reclaim needs a hand: it wakes.
        let stuck_job = Uuid::new_v4();
        let stuck = DiskHoldReport {
            reclaimable_candidates: 0,
            ..report(owner, stuck_job, Utc::now())
        };
        assert!(stuck.manager_actionable());
        assert_eq!(stuck.state()[NOTICE_ACTIONABLE_FIELD], true);
        assert!(stuck.state().get(NOTICE_ROUTINE_REASON_FIELD).is_none());
        assert!(
            store
                .record_disk_hold_notice(&stuck)
                .unwrap()
                .manager_notice
        );
        assert_eq!(wake_count_of(&store, stuck_job), 1);
        // The routine holds stay readable on the manager's next inbox read.
        let (notices, _) = store
            .retrieve_manager_notices(&config, config.current_session_id.unwrap(), true, 32, None)
            .unwrap();
        let subjects: Vec<&str> = notices.iter().map(|n| n.subject_id.as_str()).collect();
        for job in [reserved_job, sweepable_job, stuck_job] {
            let subject = format!("{DISK_HOLD_SUBJECT_PREFIX}{job}");
            assert!(subjects.contains(&subject.as_str()), "{subjects:?}");
        }
    }

    /// #4518: the text names the projected free space and the shortfall.
    #[test]
    fn the_notice_names_projected_free_space_and_the_shortfall_4518() {
        const GIB: u64 = 1_073_741_824;
        let held = DiskHoldReport {
            free_bytes: 56 * GIB,
            floor_bytes: 30 * GIB,
            projected_free_bytes: 671_567_872,
            reserved_bytes: 50 * GIB,
            reservation_count: 2,
            ..report(Uuid::new_v4(), Uuid::from_u128(9), Utc::now())
        };
        assert_eq!(held.shortfall_bytes(), 30 * GIB - 671_567_872);
        let detail = held.detail();
        assert!(
            detail.contains("projected free 0.6 GiB (29.4 GiB short of the 30.0 GiB floor"),
            "{detail}"
        );
        // A projection above the floor reports no shortfall.
        let clear = DiskHoldReport {
            projected_free_bytes: 31 * GIB,
            ..held
        };
        assert_eq!(clear.shortfall_bytes(), 0);
        assert!(
            clear
                .detail()
                .contains("(0.0 GiB short of the 30.0 GiB floor"),
            "{}",
            clear.detail()
        );
    }
}
