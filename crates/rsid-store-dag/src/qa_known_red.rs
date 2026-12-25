// #9254: the known-red policy rows and the `qa_deployable` mark; the tables come from the known-red policy migration in `rsid-store`.

use crate::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, Utc};
use rsi_common::qa_known_red::{
    AgentSetKnownRedPolicyReceiptV1, AgentSetKnownRedPolicyRequestV1, KNOWN_RED_NOT_FAILS_SAFE,
    KNOWN_RED_NOT_FOUND, KnownRedEntryV1, KnownRedFacts, KnownRedPolicyActionV1, KnownRedRenewalV1,
    RollingQaDeployableV1, try_accept_known_reds,
};
use rsi_common::rolling_queue::QUEUE_NOT_AUTHORIZED;
use rsid_store::store::rolling_queue::{BoundedQaLanding, record_event, stamp};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

const OWNER_ISSUE_NOT_FOUND: &str = "known_red_owner_issue_not_found";

struct DeployableRow {
    sha: Option<String>,
    at: String,
    job: Option<String>,
    through: String,
    sequence: i64,
    accepted: Option<String>,
}

fn parse_uuid(text: &str) -> Result<Uuid> {
    Uuid::parse_str(text).map_err(|error| DaemonError::Store(format!("invalid uuid: {error}")))
}

fn entries_of_issue(
    conn: &Connection,
    project: Uuid,
    owner_issue: i64,
) -> Result<Vec<KnownRedEntryV1>> {
    let mut statement = conn.prepare(
        "SELECT test_id, fails_safe, reason, set_by_session, recorded_at
         FROM qa_known_red_policy WHERE project_id = ?1 AND owner_issue = ?2
         ORDER BY test_id",
    )?;
    let rows = statement
        .query_map(params![project.to_string(), owner_issue], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut renewals = conn.prepare(
        "SELECT manager_session, reason, renewed_at FROM qa_known_red_renewals
         WHERE project_id = ?1 AND owner_issue = ?2 AND test_id = ?3 ORDER BY id",
    )?;
    let mut entries = Vec::new();
    for (test_id, fails_safe, reason, set_by, recorded_at) in rows {
        let history = renewals
            .query_map(params![project.to_string(), owner_issue, test_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        entries.push(KnownRedEntryV1 {
            owner_issue,
            test_id,
            fails_safe: fails_safe == 1,
            reason,
            set_by_session: parse_uuid(&set_by)?,
            recorded_at,
            renewals: history
                .into_iter()
                .map(|(session, reason, renewed_at)| {
                    Ok(KnownRedRenewalV1 {
                        manager_session: parse_uuid(&session)?,
                        reason,
                        renewed_at,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        });
    }
    Ok(entries)
}

fn entry_named(
    conn: &Connection,
    project: Uuid,
    owner_issue: i64,
    test_id: &str,
) -> Result<Option<KnownRedEntryV1>> {
    Ok(entries_of_issue(conn, project, owner_issue)?
        .into_iter()
        .find(|entry| entry.test_id == test_id))
}

// #9254: the exact identity outranks the last-token fallback, so sort order never decides between a full-name row and a bare-name row.
fn facts_on(
    conn: &Connection,
    project: Uuid,
    owner_issue: i64,
    identity: &str,
) -> Result<KnownRedFacts> {
    let last_token = identity.split_whitespace().next_back().unwrap_or(identity);
    let entries = entries_of_issue(conn, project, owner_issue)?;
    let entry = entries
        .iter()
        .find(|entry| entry.test_id == identity)
        .or_else(|| entries.iter().find(|entry| entry.test_id == last_token))
        .cloned();
    let owner: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT status, priority FROM issues
             WHERE project_id = ?1 AND display_number = ?2 AND archived_at IS NULL",
            params![project.to_string(), owner_issue],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(KnownRedFacts {
        entry,
        owner_status: owner.as_ref().map(|(status, _)| status.clone()),
        owner_priority: owner.and_then(|(_, priority)| priority),
    })
}

#[rsid_store_ext::store_ext(QaKnownRedStore)]
impl Store {
    /// # Errors
    /// `queue_not_authorized` when the manager session has no project, otherwise as `apply_known_red_policy`.
    pub fn apply_known_red_policy_for_manager(
        &self,
        manager_session: Uuid,
        request: &AgentSetKnownRedPolicyRequestV1,
        now: DateTime<Utc>,
    ) -> Result<AgentSetKnownRedPolicyReceiptV1> {
        let project = self
            .get_session(manager_session)?
            .and_then(|row| row.project_id)
            .ok_or_else(|| DaemonError::PolicyDenied(QUEUE_NOT_AUTHORIZED.into()))?;
        let seated = self
            .get_harness_manager(project)?
            .is_some_and(|config| config.current_session_id == Some(manager_session));
        if !seated {
            return Err(DaemonError::PolicyDenied(QUEUE_NOT_AUTHORIZED.into()));
        }
        self.apply_known_red_policy(project, manager_session, request, now)
    }

    /// # Errors
    /// A persistence error.
    pub fn rolling_qa_deployable_for_agent(
        &self,
        caller: Uuid,
        project: Option<Uuid>,
    ) -> Result<Option<RollingQaDeployableV1>> {
        match project.or(self.get_session(caller)?.and_then(|row| row.project_id)) {
            Some(project) => self.rolling_qa_deployable_for_project(project),
            None => Ok(None),
        }
    }

    /// # Errors
    /// `known_red_owner_issue_not_found`, `known_red_not_found` (renewing an unknown entry), `known_red_not_fails_safe` (renewing an entry not marked fail-safe), or a persistence error.
    pub fn apply_known_red_policy(
        &self,
        project: Uuid,
        manager_session: Uuid,
        request: &AgentSetKnownRedPolicyRequestV1,
        now: DateTime<Utc>,
    ) -> Result<AgentSetKnownRedPolicyReceiptV1> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (project_text, session_text, at) =
            (project.to_string(), manager_session.to_string(), stamp(now));
        let owner_known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE project_id = ?1 AND display_number = ?2)",
            params![project_text, request.owner_issue],
            |row| row.get(0),
        )?;
        if !owner_known {
            return Err(DaemonError::InvalidParam(OWNER_ISSUE_NOT_FOUND.into()));
        }
        match request.action {
            KnownRedPolicyActionV1::SetFailsSafe | KnownRedPolicyActionV1::ClearFailsSafe => {
                let fails_safe = request.action == KnownRedPolicyActionV1::SetFailsSafe;
                tx.execute(
                    "INSERT INTO qa_known_red_policy(
                         project_id, owner_issue, test_id, fails_safe, reason, set_by_session, recorded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(project_id, owner_issue, test_id) DO UPDATE SET
                         fails_safe = excluded.fails_safe, reason = excluded.reason,
                         set_by_session = excluded.set_by_session, recorded_at = excluded.recorded_at",
                    params![
                        project_text,
                        request.owner_issue,
                        request.test_id,
                        i64::from(fails_safe),
                        request.reason,
                        session_text,
                        at
                    ],
                )?;
            }
            KnownRedPolicyActionV1::Renew => {
                let current = entry_named(&tx, project, request.owner_issue, &request.test_id)?
                    .ok_or_else(|| DaemonError::InvalidParam(KNOWN_RED_NOT_FOUND.into()))?;
                if !current.fails_safe {
                    return Err(DaemonError::InvalidParam(KNOWN_RED_NOT_FAILS_SAFE.into()));
                }
                tx.execute(
                    "INSERT INTO qa_known_red_renewals(
                         project_id, owner_issue, test_id, manager_session, reason, renewed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        project_text,
                        request.owner_issue,
                        request.test_id,
                        session_text,
                        request.reason,
                        at
                    ],
                )?;
            }
        }
        let entry = entry_named(&tx, project, request.owner_issue, &request.test_id)?
            .ok_or_else(|| DaemonError::InvalidParam(KNOWN_RED_NOT_FOUND.into()))?;
        tx.commit()?;
        let expires_at = entry.expires_at().map(stamp);
        Ok(AgentSetKnownRedPolicyReceiptV1 { entry, expires_at })
    }

    /// # Errors
    /// A persistence error.
    pub fn known_red_facts(
        &self,
        project: Uuid,
        owner_issue: i64,
        identity: &str,
    ) -> Result<KnownRedFacts> {
        facts_on(&self.conn, project, owner_issue, identity)
    }

    /// #9258: every known-red entry of one project, owner Issue then test id, for the line-health report.
    ///
    /// # Errors
    /// A persistence error.
    pub fn known_red_entries_for_project(&self, project: Uuid) -> Result<Vec<KnownRedEntryV1>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT owner_issue FROM qa_known_red_policy
             WHERE project_id = ?1 ORDER BY owner_issue",
        )?;
        let owners = statement
            .query_map([project.to_string()], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut entries = Vec::new();
        for owner_issue in owners {
            entries.extend(entries_of_issue(&self.conn, project, owner_issue)?);
        }
        Ok(entries)
    }

    /// # Errors
    /// A persistence error.
    pub fn record_cloud_qa_deployable(
        &self,
        anchor: &BoundedQaLanding,
        job_id: Uuid,
        sha: &str,
        passed_at: DateTime<Utc>,
        published_through: Option<&str>,
        known: &[String],
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let published_through = published_through.or(anchor.entry.finished_at.as_deref());
        let project = anchor
            .project_id
            .ok_or_else(|| DaemonError::InvalidParam("known_red_anchor_without_project".into()))?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let accepted = try_accept_known_reds(known, now, |issue, identity| {
            facts_on(&tx, project, issue, identity)
        })?
        .map_err(|(failing, refusal)| DaemonError::PolicyDenied(format!("{refusal}: {failing}")))?;
        let recorded: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_events
             WHERE entry_id = ?1 AND kind = 'qa_deployable_passed'
               AND json_extract(detail_json, '$.job_id') = ?2)",
            params![anchor.entry.id.to_string(), job_id.to_string()],
            |row| row.get(0),
        )?;
        if recorded {
            return Ok(false);
        }
        record_event(
            &tx,
            anchor.batch_id,
            "qa_deployable_passed",
            Some(anchor.entry.id),
            Some(serde_json::json!({
                "job_id": job_id,
                "sha": sha,
                "published_through": published_through,
                "accepted_known_reds": accepted,
            })),
            passed_at,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// # Errors
    /// A persistence error.
    pub fn rolling_qa_deployable_for_project(
        &self,
        project: Uuid,
    ) -> Result<Option<RollingQaDeployableV1>> {
        let mut statement = self.conn.prepare(
            "SELECT json_extract(e.detail_json, '$.sha'), e.at,
                    json_extract(e.detail_json, '$.job_id'),
                    COALESCE(json_extract(e.detail_json, '$.published_through'), q.finished_at, ''),
                    q.sequence,
                    json_extract(e.detail_json, '$.accepted_known_reds')
             FROM rolling_queue_events e
             JOIN rolling_queue_entries q ON q.id = e.entry_id
             WHERE q.project_id = ?1
               AND ((e.kind = 'bounded_qa_finished' AND json_extract(e.detail_json, '$.passed') = 1)
                    OR e.kind = 'qa_deployable_passed')
             ORDER BY e.id DESC LIMIT 1024",
        )?;
        let rows = statement
            .query_map([project.to_string()], |row| {
                Ok(DeployableRow {
                    sha: row.get(0)?,
                    at: row.get(1)?,
                    job: row.get(2)?,
                    through: row.get(3)?,
                    sequence: row.get(4)?,
                    accepted: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<DeployableRow>>>()?;
        let mut newest: Option<DeployableRow> = None;
        for row in rows {
            if row.sha.is_none() {
                continue;
            }
            let advances = newest.as_ref().is_none_or(|current| {
                (&row.through, row.sequence) > (&current.through, current.sequence)
            });
            if advances {
                newest = Some(row);
            }
        }
        Ok(newest.and_then(|row| {
            Some(RollingQaDeployableV1 {
                sha: row.sha?,
                passed_at: row.at,
                job_id: row.job.as_deref().and_then(|job| Uuid::parse_str(job).ok()),
                accepted_known_reds: row
                    .accepted
                    .as_deref()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or_default(),
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::qa_known_red::known_red_refusal;
    use rsi_common::types::{NewIssue, Project};

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-18T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn fixture() -> (Store, Uuid, i64) {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: "known-red".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let owner = store
            .create_issue(&NewIssue {
                project_id: project,
                title: "owner".into(),
                body: String::new(),
                priority: Some(2),
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
            .display_number;
        (store, project, owner)
    }

    fn request(
        owner: i64,
        action: KnownRedPolicyActionV1,
        reason: &str,
    ) -> AgentSetKnownRedPolicyRequestV1 {
        AgentSetKnownRedPolicyRequestV1 {
            owner_issue: owner,
            test_id: "busy::churn".into(),
            action,
            reason: reason.into(),
        }
    }

    #[test]
    fn renewal_records_the_manager_and_the_reason_and_restarts_the_window_9254() {
        let (store, project, owner) = fixture();
        let (setter, renewer) = (Uuid::new_v4(), Uuid::new_v4());
        let now = fixed_now();
        let set = store
            .apply_known_red_policy(
                project,
                setter,
                &request(
                    owner,
                    KnownRedPolicyActionV1::SetFailsSafe,
                    "keeps every root",
                ),
                now - chrono::Duration::hours(100),
            )
            .unwrap();
        assert!(set.entry.fails_safe && set.entry.renewals.is_empty());
        let facts = store
            .known_red_facts(project, owner, "rsid busy::churn")
            .unwrap();
        assert_eq!(known_red_refusal(&facts, now), Some("entry_older_than_72h"));
        let renewed = store
            .apply_known_red_policy(
                project,
                renewer,
                &request(owner, KnownRedPolicyActionV1::Renew, "still fails safe"),
                now,
            )
            .unwrap();
        assert_eq!(renewed.entry.renewals.len(), 1);
        assert_eq!(renewed.entry.renewals[0].manager_session, renewer);
        assert_eq!(renewed.entry.renewals[0].reason, "still fails safe");
        assert!(renewed.expires_at.is_some());
        let facts = store
            .known_red_facts(project, owner, "rsid busy::churn")
            .unwrap();
        assert_eq!(known_red_refusal(&facts, now), None);
    }

    // #9254: when both the bare and the full identity are on record, the exact identity decides in either write order.
    #[test]
    fn the_exact_identity_outranks_the_bare_name_in_either_order_9254() {
        let now = fixed_now();
        for (bare_safe, full_safe) in [(true, false), (false, true)] {
            let (store, project, owner) = fixture();
            let manager = Uuid::new_v4();
            let write = |test_id: &str, safe: bool| {
                let action = if safe {
                    KnownRedPolicyActionV1::SetFailsSafe
                } else {
                    KnownRedPolicyActionV1::ClearFailsSafe
                };
                store
                    .apply_known_red_policy(
                        project,
                        manager,
                        &AgentSetKnownRedPolicyRequestV1 {
                            owner_issue: owner,
                            test_id: test_id.into(),
                            action,
                            reason: "r".into(),
                        },
                        now,
                    )
                    .unwrap();
            };
            write("busy::churn", bare_safe);
            write("rsid busy::churn", full_safe);
            let facts = store
                .known_red_facts(project, owner, "rsid busy::churn")
                .unwrap();
            assert_eq!(
                facts.entry.map(|entry| entry.fails_safe),
                Some(full_safe),
                "bare={bare_safe} full={full_safe}"
            );
        }
    }

    #[test]
    fn a_non_seat_session_cannot_set_known_red_policy_9254() {
        let (store, project, owner) = fixture();
        let stranger = Uuid::new_v4();
        let mut session = rsid_store::test_support::test_session(stranger, "/tmp/known-red".into());
        session.project_id = Some(project);
        store.insert_session(&session).unwrap();
        let refused = store.apply_known_red_policy_for_manager(
            stranger,
            &request(owner, KnownRedPolicyActionV1::SetFailsSafe, "r"),
            fixed_now(),
        );
        assert!(matches!(refused, Err(DaemonError::PolicyDenied(_))));
    }

    #[test]
    fn set_and_renew_refuse_what_they_cannot_apply_9254() {
        let (store, project, owner) = fixture();
        let manager = Uuid::new_v4();
        let now = fixed_now();
        let refusal = |result: Result<AgentSetKnownRedPolicyReceiptV1>| match result {
            Err(DaemonError::InvalidParam(code)) => code,
            other => panic!("expected a refusal, got {other:?}"),
        };
        assert_eq!(
            refusal(store.apply_known_red_policy(
                project,
                manager,
                &request(owner + 100, KnownRedPolicyActionV1::SetFailsSafe, "r"),
                now
            )),
            OWNER_ISSUE_NOT_FOUND
        );
        assert_eq!(
            refusal(store.apply_known_red_policy(
                project,
                manager,
                &request(owner, KnownRedPolicyActionV1::Renew, "r"),
                now
            )),
            KNOWN_RED_NOT_FOUND
        );
        store
            .apply_known_red_policy(
                project,
                manager,
                &request(owner, KnownRedPolicyActionV1::ClearFailsSafe, "not safe"),
                now,
            )
            .unwrap();
        assert_eq!(
            refusal(store.apply_known_red_policy(
                project,
                manager,
                &request(owner, KnownRedPolicyActionV1::Renew, "r"),
                now
            )),
            KNOWN_RED_NOT_FAILS_SAFE
        );
    }

    // #9257: a mark written before entry ages existed reads its reds with the age absent.
    #[test]
    fn a_pre_upgrade_mark_reports_its_reds_with_no_entry_age_9257() {
        use rsi_common::rolling_queue::{
            RollingQueueBinding, RollingQueueEntryState, RollingQueueOutcome,
        };
        use rsid_store::store::rolling_queue::NewQueueEntry;
        let (store, project, owner) = fixture();
        let now = fixed_now();
        let sha = "a".repeat(40);
        let (entry, _) = store
            .enqueue_rolling_queue_source(
                &NewQueueEntry {
                    project_id: Some(project),
                    repo_path: "/tmp/known-red".into(),
                    source_commit: sha.clone(),
                    source_session_id: Uuid::new_v4(),
                    owner_epic_id: None,
                    binding: RollingQueueBinding::Unbound,
                    work_key: None,
                    migration_version: None,
                    hot_files: vec![],
                    test_filters: vec![],
                    fixes_tests: Vec::new(),
                    idempotency_key: "legacy-mark".into(),
                },
                now,
            )
            .unwrap();
        let batch = store.claim_rolling_queue_batch(now, 1).unwrap().unwrap();
        store
            .settle_rolling_queue_entries(
                &[(
                    entry.id,
                    RollingQueueEntryState::Published,
                    RollingQueueOutcome {
                        landed_sha: Some(sha.clone()),
                        ..Default::default()
                    },
                )],
                now,
            )
            .unwrap();
        // #9257: the event exactly as #9254 wrote it, with no `entry_age_secs` on the red.
        let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
        record_event(
            &tx,
            batch.batch_id,
            "qa_deployable_passed",
            Some(entry.id),
            Some(serde_json::json!({
                "job_id": Uuid::new_v4(),
                "sha": sha,
                "accepted_known_reds": [{"owner_issue": owner, "test_id": "busy::churn"}],
            })),
            now,
        )
        .unwrap();
        tx.commit().unwrap();
        let mark = store
            .rolling_qa_deployable_for_project(project)
            .unwrap()
            .expect("the pre-upgrade mark");
        assert_eq!(mark.sha, sha);
        assert_eq!(mark.accepted_known_reds.len(), 1);
        assert_eq!(mark.accepted_known_reds[0].owner_issue, owner);
        assert_eq!(mark.accepted_known_reds[0].test_id, "busy::churn");
        assert_eq!(mark.accepted_known_reds[0].entry_age_secs, None);
    }

    // #9258: the line-health report reads every entry of the project, owner Issue and age, renewals included.
    #[test]
    fn the_project_known_red_list_names_each_owner_issue_and_its_renewals_9258() {
        let (store, project, owner) = fixture();
        let manager = Uuid::new_v4();
        let now = fixed_now();
        let set = |owner_issue: i64, test_id: &str| {
            store
                .apply_known_red_policy(
                    project,
                    manager,
                    &AgentSetKnownRedPolicyRequestV1 {
                        owner_issue,
                        test_id: test_id.into(),
                        action: KnownRedPolicyActionV1::SetFailsSafe,
                        reason: "fails safe".into(),
                    },
                    now - chrono::Duration::hours(80),
                )
                .unwrap();
        };
        assert!(
            store
                .known_red_entries_for_project(project)
                .unwrap()
                .is_empty()
        );
        set(owner, "busy::churn");
        set(owner, "other::red");
        store
            .apply_known_red_policy(
                project,
                manager,
                &request(owner, KnownRedPolicyActionV1::Renew, "still fails safe"),
                now,
            )
            .unwrap();

        let entries = store.known_red_entries_for_project(project).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.owner_issue, entry.test_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(owner, "busy::churn"), (owner, "other::red")]
        );
        assert_eq!(entries[0].renewals.len(), 1);
        assert!(!entries[0].blocks_at(now));
        assert!(entries[1].blocks_at(now), "no renewal, so past 72 h");
    }
}
