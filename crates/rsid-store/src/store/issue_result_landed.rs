// #8510: S7, a published queue entry closes exactly the Issues it claims; no handoff text or commit subject is read.

use super::Store;
use super::issues::IssueWriteActor;
use crate::error::Result;
use rsi_common::harness_manager::HarnessManagerConfigV1;
pub use rsi_common::issue_closure::{
    HELD_MANAGER_CLOSURE, IssueClosureHold, issue_landing_hold, manager_acknowledged_label,
};
use rsi_common::rolling_queue::provenance::QUEUE_CLAIM_VERSION;
use rsi_common::rolling_queue::{RollingQueueEntryV1, RollingQueueOutcome};
use rusqlite::params;
use serde_json::json;
use uuid::Uuid;

/// Subject prefix of the notice; the Issue's display number follows.
pub const ISSUE_RESULT_LANDED_SUBJECT_PREFIX: &str = "issue_result_landed:";
/// `record_kind` of the notice state.
const ISSUE_RESULT_LANDED: &str = "issue_result_landed";

// #8700: one closure authority; the queue settlement and a topology land both ask this.
pub fn issue_closure_hold(
    conn: &rusqlite::Connection,
    issue: &rsi_common::types::Issue,
    except_entry: Uuid,
    release: rsi_common::issue_closure::ClaimRelease,
) -> Result<Option<IssueClosureHold>> {
    // #4193: a parent depending on unfinished slices stays open; Issues have dependency edges, not a slice tree.
    // #8536: only a claim the typed reader accepts holds an Issue, so the SQL asks for its version too.
    let (open_slices, later_entry): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_deps d
           JOIN issues i ON i.id=d.depends_on_id AND i.project_id=d.project_id
           WHERE d.project_id=?1 AND d.issue_id=?2
             AND i.archived_at IS NULL AND i.status IN ('Open','InProgress')),
         EXISTS(SELECT 1 FROM rolling_queue_entries
           WHERE project_id=?1 AND id<>?4
             AND state IN ('queued','admitted','gating')
             AND (issue=?3 OR CASE WHEN json_valid(provenance_json) THEN
               json_extract(provenance_json,'$.claim.v')=?5 AND EXISTS(
               SELECT 1 FROM json_each(provenance_json, '$.claim.completes') WHERE value=?3) END))",
        params![
            issue.project_id.to_string(),
            issue.id.to_string(),
            issue.display_number,
            except_entry.to_string(),
            QUEUE_CLAIM_VERSION
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(IssueClosureHold::of(
        &issue.labels,
        open_slices,
        later_entry,
        release,
    ))
}

/// A missing, duplicate or non-green status is never complete coverage.
pub fn landed_result_is_green(handoff: &str) -> bool {
    let Some(result) = handoff
        .lines()
        .find_map(|line| line.trim().strip_prefix("RESULT "))
    else {
        return false;
    };
    let mut statuses = result
        .split_whitespace()
        .filter(|word| word.starts_with("status="));
    statuses.next() == Some("status=green") && statuses.next().is_none()
}

struct LandedNotice<'a> {
    number: i64,
    title: &'a str,
    status: &'a str,
    matched_by: &'static str,
    entry_id: Uuid,
    source_commit: &'a str,
    landed_sha: Option<&'a str>,
    issue_close: Option<&'a str>,
    unclaimed: bool,
}

// #8510: J8, with no manager scope a notice waits under the nil seat until the first appointment carries it over.
pub(crate) fn unseated_notice_config(project_id: Uuid) -> HarnessManagerConfigV1 {
    HarnessManagerConfigV1 {
        project_id,
        manager_session_id: Uuid::nil(),
        current_session_id: None,
        epic_ids: Vec::new(),
        scope_mode: Default::default(),
        selected_epic_ids: None,
        group_ids: Vec::new(),
        row_version: 1,
        updated_at: chrono::DateTime::UNIX_EPOCH,
    }
}

impl Store {
    fn result_notice_seat(&self, project: Uuid) -> Result<(HarnessManagerConfigV1, bool)> {
        let Some(config) = self.get_harness_manager_notice_config(project)? else {
            return Ok((unseated_notice_config(project), false));
        };
        let policy = self.get_harness_manager_policy(project)?;
        let live = config.current_session_id.is_some()
            && !config.is_revoked()
            && policy.is_some_and(|policy| !policy.revoked);
        Ok((config, live))
    }

    /// # Errors
    /// A store error.
    pub fn note_topology_landing_held(
        &self,
        issue: &rsi_common::types::Issue,
        entry_id: Uuid,
        source_commit: &str,
        landed_sha: Option<&str>,
    ) -> Result<()> {
        let (config, true) = self.result_notice_seat(issue.project_id)? else {
            return Ok(());
        };
        self.insert_issue_result_landed_notice(
            &config,
            true,
            &LandedNotice {
                number: issue.display_number,
                title: &issue.title,
                status: issue.status.as_str(),
                matched_by: "queue_entry_issue",
                entry_id,
                source_commit,
                landed_sha,
                issue_close: Some(if issue_landing_hold(&issue.labels) {
                    HELD_MANAGER_CLOSURE
                } else {
                    "held: manager acknowledgement required"
                }),
                unclaimed: false,
            },
        )
    }

    // #8510: X8, a storage error here fails the settle; closing needs no live manager seat, the notice waits for the next one.
    pub(crate) fn record_issue_result_landed(
        &self,
        tx: &rusqlite::Transaction<'_>,
        project_id: Uuid,
        entry: &RollingQueueEntryV1,
        outcome: &RollingQueueOutcome,
    ) -> Result<()> {
        let (config, live) = self.result_notice_seat(project_id)?;
        let claim = entry.claim.as_ref();
        let claimed = claim.map_or(&[][..], |claim| claim.completes.as_slice());
        let mut unclaimed: Vec<i64> = entry.issue.into_iter().collect();
        if claim.is_none()
            && let Some((project, bound)) =
                Self::bound_issue_for_worker_on(tx, entry.source_session_id)?
            && project == project_id
            && let Some(issue) = Self::get_issue_in_project_tx(tx, project_id, bound)?
        {
            unclaimed.push(issue.display_number);
        }
        unclaimed.sort_unstable();
        unclaimed.dedup();
        unclaimed.retain(|number| !claimed.contains(number));
        let named = claimed.iter().map(|number| (*number, true));
        for (number, is_claimed) in named.chain(unclaimed.into_iter().map(|number| (number, false)))
        {
            let Some(issue) = self.get_issue_by_display_number(project_id, number)? else {
                continue;
            };
            if issue.archived_at.is_some() || issue.status.is_terminal() {
                continue;
            }
            let issue_close = match claim.filter(|_| is_claimed) {
                Some(claim) => Some(Self::close_claimed_issue(
                    tx,
                    &issue,
                    claim.release(),
                    entry,
                    outcome,
                )?),
                None => None,
            };
            self.insert_issue_result_landed_notice(
                &config,
                live,
                &LandedNotice {
                    number,
                    title: &issue.title,
                    status: issue.status.as_str(),
                    matched_by: if is_claimed {
                        "queue_entry_completes"
                    } else {
                        "queue_entry_issue"
                    },
                    entry_id: entry.id,
                    source_commit: &entry.source_commit,
                    landed_sha: outcome.landed_sha.as_deref(),
                    issue_close: issue_close.as_deref(),
                    unclaimed: claim.is_none(),
                },
            )?;
        }
        Ok(())
    }

    fn close_claimed_issue(
        tx: &rusqlite::Transaction<'_>,
        issue: &rsi_common::types::Issue,
        release: rsi_common::issue_closure::ClaimRelease,
        entry: &RollingQueueEntryV1,
        outcome: &RollingQueueOutcome,
    ) -> Result<String> {
        let project = issue.project_id;
        let held = if let Some(hold) = issue_closure_hold(tx, issue, entry.id, release)? {
            hold.text()
        } else {
            let actor = IssueWriteActor::System {
                label: "merge-queue".to_owned(),
            };
            let landed = outcome
                .landed_sha
                .as_deref()
                .unwrap_or(&entry.source_commit);
            Self::update_issue_status_noted_tx(
                tx,
                Some(project),
                issue.id,
                rsi_common::types::IssueStatus::Closed,
                &actor,
                Some(landed.to_owned()),
            )?;
            "closed"
        };
        Ok(held.to_owned())
    }

    fn insert_issue_result_landed_notice(
        &self,
        config: &HarnessManagerConfigV1,
        live: bool,
        notice: &LandedNotice<'_>,
    ) -> Result<()> {
        let LandedNotice {
            number,
            status,
            source_commit,
            landed_sha,
            issue_close,
            unclaimed,
            ..
        } = *notice;
        let state = json!({
            "issue_number": number,
            "title": notice.title,
            "status": status,
            "named_sha": source_commit,
            "matched_by": notice.matched_by,
            "source_commit": source_commit,
            "landed_sha": landed_sha,
            "queue_entry_id": notice.entry_id,
            "issue_close": issue_close,
            "needs_attention": unclaimed || issue_close.is_some_and(|result|result != "closed"),
            "detail": issue_close.map_or_else(|| format!(
                "Issue #{number} ({status}) is linked to the queue entry for commit {source_commit}, \
                 which the rolling merge queue just published (rolling tip {tip}). The Issue was \
                 NOT closed: {why}. Check it and close #{number} in one call if the work is complete.",
                tip = landed_sha.unwrap_or("unknown"),
                why = if unclaimed {
                    "the entry carries no completion claim"
                } else {
                    "the entry's `completes` claim does not name it"
                },
            ), |result| format!("Issue #{number}: {result}; landed SHA {}.",
                landed_sha.unwrap_or(source_commit))),
        });
        let (job_id, _, _) = self.manager_action_watch_identity(config);
        let subject_id = format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}");
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject_id, source_commit],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(());
        }
        if live {
            self.ensure_manager_action_watch(config, source_commit)?;
        }
        let recorded_at = chrono::Utc::now();
        let mut state = state;
        state["record_kind"] = json!(ISSUE_RESULT_LANDED);
        state["digest_until_unix"] =
            json!(recorded_at.timestamp() + super::manager_notices::MANAGER_NOTICE_DIGEST_SECS);
        self.insert_ledger_notice(
            config,
            job_id,
            &subject_id,
            source_commit,
            &state,
            &recorded_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        )?;
        if live {
            self.refresh_manager_notice_job(job_id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::manager_coordinator::tests::fixture;
    use crate::store::satellite_issue_tag_tests::register_test_peer;
    use chrono::Utc;
    use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};
    use rsi_common::rolling_queue::provenance::QueueClaimV1;
    use rsi_common::rolling_queue::{
        QueueProvenanceV1, QueueVerdict, RollingQueueBinding, RollingQueueEntryState,
        RollingQueueGate,
    };
    use rsi_common::types::{IssueStatus, NewIssue};

    use crate::store::rolling_queue::NewQueueEntry;

    fn issue_without_handoff(store: &Store, project: Uuid) -> (Uuid, i64) {
        let issue = store
            .create_issue(&NewIssue {
                project_id: project,
                title: "landed work".into(),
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
        (issue.id, issue.display_number)
    }

    /// A hub Issue assigned to `assignee` (a satellite peer link, #1058).
    fn issue_assigned_to(store: &Store, project: Uuid, assignee: &str) -> (Uuid, i64) {
        let issue = store
            .create_issue(&NewIssue {
                project_id: project,
                title: "landed work".into(),
                body: String::new(),
                priority: None,
                labels: Vec::new(),
                created_by_session_id: None,
                assignee: Some(assignee.into()),
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap();
        (issue.id, issue.display_number)
    }

    fn issue_with_handoff(store: &Store, project: Uuid, handoff: &str) -> (Uuid, i64) {
        let (issue, number) = issue_without_handoff(store, project);
        let author = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO issue_handoffs
                 (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
                 VALUES(?1,1,?2,?3,'k',?4,?5)",
                params![
                    issue.to_string(),
                    project.to_string(),
                    author.to_string(),
                    handoff,
                    super::super::harness_manager_v2::now(),
                ],
            )
            .unwrap();
        (issue, number)
    }

    struct Enqueue {
        issue: Option<i64>,
        claim: Option<QueueClaimV1>,
    }

    impl From<Option<i64>> for Enqueue {
        fn from(issue: Option<i64>) -> Self {
            Self { issue, claim: None }
        }
    }

    fn stated(issue: Option<i64>, completes: &[i64]) -> Enqueue {
        Enqueue {
            issue,
            claim: Some(QueueClaimV1::new(completes.to_vec(), true)),
        }
    }

    fn produced(issue: Option<i64>, completes: &[i64]) -> Enqueue {
        Enqueue {
            issue,
            claim: Some(QueueClaimV1::new(completes.to_vec(), false)),
        }
    }

    fn reviewed(issue: Option<i64>, completes: &[i64]) -> Enqueue {
        Enqueue {
            issue,
            claim: Some(QueueClaimV1::new(completes.to_vec(), false).reviewed(true)),
        }
    }

    fn enqueue_keyed(
        store: &Store,
        project: Uuid,
        owner: Uuid,
        commit: char,
        what: impl Into<Enqueue>,
        key: String,
    ) -> RollingQueueEntryV1 {
        try_enqueue(store, project, owner, commit, what, key)
            .unwrap()
            .0
    }

    fn try_enqueue(
        store: &Store,
        project: Uuid,
        owner: Uuid,
        commit: char,
        what: impl Into<Enqueue>,
        key: String,
    ) -> Result<(RollingQueueEntryV1, bool)> {
        let Enqueue { issue, claim } = what.into();
        let document = claim.map(|claim| {
            serde_json::to_string(&QueueProvenanceV1 {
                claim: Some(claim),
                ..QueueProvenanceV1::default()
            })
            .unwrap()
        });
        store.enqueue_rolling_queue_source_verified(
            &NewQueueEntry {
                project_id: Some(project),
                repo_path: "/tmp/repo".into(),
                source_commit: commit.to_string().repeat(40),
                source_session_id: owner,
                owner_epic_id: None,
                binding: RollingQueueBinding::Unbound,
                work_key: None,
                migration_version: None,
                hot_files: Vec::new(),
                test_filters: vec!["rsid=x".into()],
                fixes_tests: Vec::new(),
                idempotency_key: key,
            },
            None,
            None,
            false,
            issue,
            &[],
            None,
            false,
            RollingQueueGate::Rsi,
            None,
            QueueVerdict {
                provenance_json: document.as_deref(),
                ..QueueVerdict::default()
            },
            Utc::now(),
        )
    }

    fn publish_linked(
        store: &Store,
        project: Uuid,
        owner: Uuid,
        commit: char,
        landed: &str,
        what: impl Into<Enqueue>,
    ) {
        enqueue_keyed(store, project, owner, commit, what, format!("k-{commit}"));
        settle_published(store, project, landed);
    }

    fn settle_published(store: &Store, _project: Uuid, landed: &str) {
        let batch = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        let outcome = RollingQueueOutcome {
            landed_sha: Some(landed.into()),
            ..RollingQueueOutcome::default()
        };
        for entry in &batch.entries {
            store
                .settle_rolling_queue_entry(
                    entry.id,
                    RollingQueueEntryState::Published,
                    &outcome,
                    Utc::now(),
                )
                .unwrap();
        }
    }

    fn status(store: &Store, issue: Uuid) -> IssueStatus {
        store.get_issue(issue).unwrap().unwrap().status
    }

    fn closes(store: &Store, number: i64) -> Vec<(String, serde_json::Value, bool)> {
        notices(
            store,
            &format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}"),
        )
        .into_iter()
        .map(|(_, state)| {
            (
                state["matched_by"].as_str().unwrap().to_owned(),
                state["issue_close"].clone(),
                state["needs_attention"].as_bool().unwrap(),
            )
        })
        .collect()
    }

    fn bind_worker(store: &Store, config: &HarnessManagerConfigV1, issue: Uuid) -> Uuid {
        use crate::store::manager_actions::ManagerIssueBindingV1;
        use rsi_common::harness_manager_v2::{
            ManagerActionStateV2, ManagerActionV2, ManagerLaunchChoiceV2,
        };
        let mut worker = crate::test_support::make_test_session();
        worker.project_id = Some(config.project_id);
        worker.status = rsi_common::types::SessionStatus::Completed;
        store.insert_session(&worker).unwrap();
        let id = store
            .seed_manager_action_with_context_for_test(
                config,
                ManagerActionV2::CreateSession {
                    required_mcp_connectors: None,
                    build_free: false,
                    evidence_only: None,
                    issue: None,
                    parent_id: config.manager_session_id,
                    kind: worker.session_kind,
                    query: "implement the Issue".into(),
                    sandbox_source: None,
                    launch: ManagerLaunchChoiceV2 {
                        provider: worker.provider,
                        model: "fixture".into(),
                        effort: None,
                    },
                },
                ManagerActionStateV2::Succeeded,
                Some(worker.id),
                config.manager_session_id,
            )
            .unwrap();
        let mut op = store.manager_action_operation(id).unwrap().unwrap();
        op.context.issue_binding = Some(ManagerIssueBindingV1 {
            ticket_budget: None,
            issue_id: issue,
            display_number: store.get_issue(issue).unwrap().unwrap().display_number,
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
        let context = serde_json::to_value(&op.context).unwrap();
        store
            .manager_v2_put_record(
                config,
                "lifecycle_context",
                &id.to_string(),
                None,
                1,
                &context,
            )
            .unwrap();
        store.conn.execute(
            "UPDATE harness_manager_v2_operations SET payload_json=json_set(payload_json,'$.issue_binding',json(?2)) WHERE id=?1",
            params![id.to_string(), serde_json::to_string(&op.context.issue_binding).unwrap()],
        ).unwrap();
        worker.id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_published_entry_closes_exactly_the_issues_its_claim_names_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let landed = "c".repeat(40);
        let closed = || vec![("queue_entry_completes".to_owned(), json!("closed"), false)];

        let (first, first_number) = issue_without_handoff(&store, project);
        let (other, other_number) = issue_without_handoff(&store, project);
        let both = stated(Some(first_number), &[first_number, other_number]);
        publish_linked(&store, project, manager, 'a', &landed, both);
        for (issue, number) in [(first, first_number), (other, other_number)] {
            assert_eq!(status(&store, issue), IssueStatus::Closed);
            assert_eq!(closes(&store, number), closed());
        }
        let note: String = store
            .conn
            .query_row(
                "SELECT json_extract(request_json,'$.note') FROM issue_events
                 WHERE issue_id=?1 AND operation='status_updated'",
                [other.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(note, landed);

        let (unlinked, unlinked_number) = issue_without_handoff(&store, project);
        let named = stated(None, &[unlinked_number]);
        publish_linked(&store, project, manager, 'b', &landed, named);
        assert_eq!(status(&store, unlinked), IssueStatus::Closed);

        let (green, green_number) = issue_without_handoff(&store, project);
        let producer = produced(Some(green_number), &[green_number]);
        publish_linked(&store, project, manager, 'd', &landed, producer);
        assert_eq!(status(&store, green), IssueStatus::Closed);

        let (in_prose, prose_number) = issue_without_handoff(&store, project);
        let report = format!(
            "PIPELINE HANDOFF — IMPLEMENTATION:\nRESULT {} status=green\nCOVERS #{prose_number}",
            "e".repeat(40)
        );
        let (slice, slice_number) = issue_with_handoff(&store, project, &report);
        let nothing = stated(Some(slice_number), &[]);
        publish_linked(&store, project, manager, 'e', &landed, nothing);
        assert_eq!(status(&store, slice), IssueStatus::Open);
        assert_eq!(status(&store, in_prose), IssueStatus::Open);
        assert_eq!(
            closes(&store, slice_number),
            [(
                "queue_entry_issue".to_owned(),
                serde_json::Value::Null,
                false
            )]
        );
        assert!(closes(&store, prose_number).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_entry_with_no_claim_closes_nothing_and_raises_one_durable_notice_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let landed = "c".repeat(40);
        let unclaimed = || {
            vec![(
                "queue_entry_issue".to_owned(),
                serde_json::Value::Null,
                true,
            )]
        };

        let (linked, linked_number) = issue_without_handoff(&store, project);
        let old_row = enqueue_keyed(
            &store,
            project,
            manager,
            'a',
            Some(linked_number),
            "a".into(),
        );
        assert_eq!(old_row.claim, None);
        settle_published(&store, project, &landed);
        assert_eq!(status(&store, linked), IssueStatus::Open);
        assert_eq!(closes(&store, linked_number), unclaimed());

        let (bound, bound_number) = issue_without_handoff(&store, project);
        let worker = bind_worker(&store, &config, bound);
        publish_linked(&store, project, worker, 'b', &landed, None);
        assert_eq!(status(&store, bound), IssueStatus::Open);
        assert_eq!(closes(&store, bound_number), unclaimed());

        let (apart, apart_number) = issue_without_handoff(&store, project);
        publish_linked(&store, project, manager, 'd', &landed, None);
        assert_eq!(status(&store, apart), IssueStatus::Open);
        assert!(closes(&store, apart_number).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_claim_keeps_every_hold_and_only_a_stated_one_releases_acknowledgement_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let landed = "c".repeat(40);
        let mut commits = "0123456789abdef".chars();
        let mut land = |what: Enqueue| {
            let commit = commits.next().unwrap();
            publish_linked(&store, project, manager, commit, &landed, what);
        };
        let held = |number: i64| closes(&store, number)[0].1.clone();
        for label in [
            "chronic",
            "standing",
            "efficiency-plan",
            "e19",
            "multi-slice",
        ] {
            let (issue, number) = issue_without_handoff(&store, project);
            set_labels(&store, issue, label);
            land(stated(Some(number), &[number]));
            assert_eq!(status(&store, issue), IssueStatus::Open, "{label}");
            assert_eq!(held(number), HELD_MANAGER_CLOSURE, "{label}");
        }
        for label in [
            "operator-request",
            "review",
            "review:plan",
            "review-required",
        ] {
            let (issue, number) = issue_without_handoff(&store, project);
            set_labels(&store, issue, label);
            land(produced(Some(number), &[number]));
            assert_eq!(status(&store, issue), IssueStatus::Open, "{label}");
            assert_eq!(held(number), "held: manager acknowledgement required");
            land(stated(Some(number), &[number]));
            assert_eq!(status(&store, issue), IssueStatus::Closed, "{label}");
        }
        let (slice, _) = issue_without_handoff(&store, project);
        let (parent, number) = issue_without_handoff(&store, project);
        store.add_issue_dep(parent, slice).unwrap();
        land(stated(None, &[number]));
        assert_eq!(status(&store, parent), IssueStatus::Open);
        assert_eq!(held(number), "held: Issue has open slices or dependencies");
        store
            .update_issue_status_in_project(project, slice, IssueStatus::Closed)
            .unwrap();
        land(stated(None, &[number]));
        assert_eq!(status(&store, parent), IssueStatus::Closed);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_reviewed_claim_closes_review_labels_and_keeps_every_other_hold_9144() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let landed = "c".repeat(40);
        let mut commits = "0123456789abdef".chars();
        let mut land = |what: Enqueue| {
            let commit = commits.next().unwrap();
            publish_linked(&store, project, manager, commit, &landed, what);
        };
        let held = |number: i64| closes(&store, number)[0].1.clone();
        for label in ["review", "review:required", "review-required"] {
            let (issue, number) = issue_without_handoff(&store, project);
            set_labels(&store, issue, label);
            land(reviewed(Some(number), &[number]));
            assert_eq!(status(&store, issue), IssueStatus::Closed, "{label}");
            assert_eq!(held(number), "closed", "{label}");
        }
        let (issue, number) = issue_without_handoff(&store, project);
        set_labels(&store, issue, "review:required");
        land(produced(Some(number), &[number]));
        assert_eq!(status(&store, issue), IssueStatus::Open);
        assert_eq!(held(number), "held: manager acknowledgement required");
        let (other, other_number) = issue_without_handoff(&store, project);
        set_labels(&store, other, "review:required");
        land(reviewed(Some(other_number), &[]));
        assert_eq!(status(&store, other), IssueStatus::Open);
        let (operator, operator_number) = issue_without_handoff(&store, project);
        set_labels(&store, operator, "operator-request");
        land(reviewed(Some(operator_number), &[operator_number]));
        assert_eq!(status(&store, operator), IssueStatus::Open);
        assert_eq!(
            held(operator_number),
            "held: manager acknowledgement required"
        );
        for label in ["chronic", "standing", "multi-slice"] {
            let (issue, number) = issue_without_handoff(&store, project);
            set_labels(&store, issue, label);
            land(reviewed(Some(number), &[number]));
            assert_eq!(status(&store, issue), IssueStatus::Open, "{label}");
            assert_eq!(held(number), HELD_MANAGER_CLOSURE, "{label}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_issue_stays_open_until_its_last_live_entry_publishes_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let (issue, number) = issue_without_handoff(&store, project);
        let (other, other_number) = issue_without_handoff(&store, project);
        let claim = stated(Some(number), &[number]);
        let older = enqueue_keyed(&store, project, manager, 'a', claim, "a".into());
        let both = stated(Some(other_number), &[other_number, number]);
        let newer = enqueue_keyed(&store, project, manager, 'b', both, "b".into());
        let batch = store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        assert_eq!(batch.entries.len(), 2);
        let outcome = RollingQueueOutcome {
            landed_sha: Some("c".repeat(40)),
            ..RollingQueueOutcome::default()
        };
        let publish = |entry: Uuid| {
            let state = RollingQueueEntryState::Published;
            store
                .settle_rolling_queue_entry(entry, state, &outcome, Utc::now())
                .unwrap();
        };
        publish(older.id);
        assert_eq!(status(&store, issue), IssueStatus::Open);
        assert_eq!(
            closes(&store, number)[0].1,
            "held: another queue entry for this Issue is still live"
        );
        publish(newer.id);
        assert_eq!(status(&store, issue), IssueStatus::Closed);
        assert_eq!(status(&store, other), IssueStatus::Closed);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn closing_needs_no_live_manager_seat_and_the_notice_waits_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let (issue, number) = issue_without_handoff(&store, project);
        enqueue_keyed(
            &store,
            project,
            manager,
            'a',
            stated(Some(number), &[number]),
            "a".into(),
        );
        store
            .conn
            .execute(
                "UPDATE sessions SET status='Archived' WHERE id=?1",
                [manager.to_string()],
            )
            .unwrap();
        let seat = store.result_notice_seat(project).unwrap();
        assert!(!seat.1, "the seat is not live");
        settle_published(&store, project, &"c".repeat(40));
        assert_eq!(status(&store, issue), IssueStatus::Closed);
        assert_eq!(
            closes(&store, number),
            [("queue_entry_completes".to_owned(), json!("closed"), false)]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_claim_is_stored_names_only_project_issues_and_is_part_of_the_replay_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let (_, number) = issue_without_handoff(&store, project);
        let enqueue =
            |commit, what: Enqueue| try_enqueue(&store, project, manager, commit, what, "k".into());
        let (entry, replayed) = enqueue('a', stated(Some(number), &[number])).unwrap();
        assert!(!replayed);
        assert_eq!(entry.claim, Some(QueueClaimV1::new(vec![number], true)));
        assert_eq!(entry.test_filters, ["rsid=x"]);
        let read = store.get_rolling_queue_entry(entry.id).unwrap().unwrap();
        assert_eq!(read.claim, entry.claim);
        assert!(enqueue('a', stated(Some(number), &[number])).unwrap().1);
        let conflict = enqueue('a', stated(Some(number), &[])).unwrap_err();
        assert!(conflict.to_string().contains("queue_idempotency_conflict"));
        let foreign = stated(None, &[number + 99]);
        let refused =
            try_enqueue(&store, project, manager, 'b', foreign, "other".into()).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("is not an Issue of this project"),
            "{refused}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn with_no_manager_scope_the_unclaimed_notice_waits_and_reaches_the_first_seat_8510() {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        use rsi_common::types::{Project, SessionKind, SessionStatus};
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        store
            .insert_project(&Project {
                id: project,
                name: "unseated".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .unwrap();
        let mut manager = crate::test_support::make_test_session();
        manager.project_id = Some(project);
        manager.session_kind = SessionKind::Standard;
        manager.status = SessionStatus::Completed;
        store.insert_session(&manager).unwrap();
        let (issue, number) = issue_without_handoff(&store, project);
        publish_linked(
            &store,
            project,
            manager.id,
            'a',
            &"c".repeat(40),
            Some(number),
        );
        assert_eq!(status(&store, issue), IssueStatus::Open);
        let unclaimed = (
            "queue_entry_issue".to_owned(),
            serde_json::Value::Null,
            true,
        );
        assert_eq!(closes(&store, number), [unclaimed]);

        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                group_ids: Vec::new(),
                project_id: project,
                session_id: manager.id,
                epic_ids: None,
                expected_row_version: 0,
            })
            .unwrap();
        store.reconcile_manager_notice_scope_retirements().unwrap();
        let seat: String = store
            .conn
            .query_row(
                "SELECT manager_session_id FROM harness_manager_notices
                 WHERE subject_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                [format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(seat, manager.id.to_string());
    }

    fn unseated(store: &Store) -> (Uuid, Uuid) {
        use rsi_common::types::{Project, SessionKind, SessionStatus};
        let project = Uuid::new_v4();
        store
            .insert_project(&Project {
                id: project,
                name: "unseated".into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .unwrap();
        let mut manager = crate::test_support::make_test_session();
        manager.project_id = Some(project);
        manager.session_kind = SessionKind::Standard;
        manager.status = SessionStatus::Completed;
        store.insert_session(&manager).unwrap();
        (project, manager.id)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_notice_under_the_nil_seat_outlives_the_orphan_bound_8536() {
        let store = Store::open_in_memory().unwrap();
        let (project, _) = unseated(&store);
        let old = "2020-01-01T00:00:00.000000000Z";
        store
            .conn
            .execute(
                "INSERT INTO harness_manager_notices
                 (id,job_id,project_id,manager_session_id,scope_version,epic_id,direction,
                  source_session_id,recipient_session_id,kind,subject_id,subject_version,
                  state_json,recorded_at,queued_at)
                 VALUES(?1,?2,?3,?4,1,NULL,'to_manager',NULL,?4,'ledger_change',
                  'issue_result_landed:1','abc','{}',?5,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    project.to_string(),
                    Uuid::nil().to_string(),
                    old
                ],
            )
            .unwrap();
        assert_eq!(store.retire_orphaned_manager_notices().unwrap(), 0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn an_appointment_after_a_first_revocation_still_gets_the_nil_seat_notice_8536() {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
        let store = Store::open_in_memory().unwrap();
        let (project, manager) = unseated(&store);
        let (_, number) = issue_without_handoff(&store, project);
        let landed = "c".repeat(40);
        publish_linked(&store, project, manager, 'a', &landed, Some(number));
        let configure = |epic_ids, expected_row_version| {
            store
                .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                    group_ids: Vec::new(),
                    project_id: project,
                    session_id: manager,
                    epic_ids,
                    expected_row_version,
                })
                .unwrap()
        };
        let revoked = configure(Some(Vec::new()), 0);
        configure(None, revoked.row_version);
        store.reconcile_manager_notice_scope_retirements().unwrap();
        let seat: String = store
            .conn
            .query_row(
                "SELECT manager_session_id FROM harness_manager_notices
                 WHERE subject_id=?1 AND retired_at IS NULL AND settled_at IS NULL",
                [format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(seat, manager.to_string());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_live_claim_of_another_version_holds_no_issue_open_8536() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        let (issue, number) = issue_without_handoff(&store, project);
        let claim = stated(Some(number), &[number]);
        let older = enqueue_keyed(&store, project, manager, 'a', claim, "a".into());
        let newer = enqueue_keyed(&store, project, manager, 'b', None, "b".into());
        let later = json!({"claim": {"v": 2, "completes": [number], "stated": true}});
        store
            .conn
            .execute(
                "UPDATE rolling_queue_entries SET provenance_json=?2 WHERE id=?1",
                params![newer.id.to_string(), later.to_string()],
            )
            .unwrap();
        let read = store.get_rolling_queue_entry(newer.id).unwrap().unwrap();
        assert_eq!(read.claim, None);
        store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        let outcome = RollingQueueOutcome {
            landed_sha: Some("c".repeat(40)),
            ..RollingQueueOutcome::default()
        };
        let state = RollingQueueEntryState::Published;
        store
            .settle_rolling_queue_entry(older.id, state, &outcome, Utc::now())
            .unwrap();
        assert_eq!(status(&store, issue), IssueStatus::Closed);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn only_a_stored_claim_object_is_a_claim_and_no_stored_shape_stops_admission_8510() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (project, manager) = (config.project_id, config.manager_session_id);
        for (shape, commit) in "0123456".chars().enumerate() {
            let (issue, number) = issue_without_handoff(&store, project);
            let object = serde_json::to_value(QueueClaimV1::new(vec![number], true)).unwrap();
            let (member, claimed) = match shape {
                0 => (object, true),
                1 => (json!(object.to_string()), false),
                2 => (json!(number), false),
                3 => (json!(1.5), false),
                4 => (json!(true), false),
                5 => (json!([object]), false),
                _ => (serde_json::Value::Null, false),
            };
            let entry = enqueue_keyed(
                &store,
                project,
                manager,
                commit,
                Some(number),
                shape.to_string(),
            );
            store
                .conn
                .execute(
                    "UPDATE rolling_queue_entries SET provenance_json=?2 WHERE id=?1",
                    params![entry.id.to_string(), json!({ "claim": member }).to_string()],
                )
                .unwrap();
            let read = store.get_rolling_queue_entry(entry.id).unwrap().unwrap();
            assert_eq!(read.claim.is_some(), claimed, "{member}");
            settle_published(&store, project, &"c".repeat(40));
            let expected = if claimed {
                IssueStatus::Closed
            } else {
                IssueStatus::Open
            };
            assert_eq!(status(&store, issue), expected, "{member}");
        }
    }

    fn notices(store: &Store, subject: &str) -> Vec<(String, serde_json::Value)> {
        let mut stmt = store
            .conn
            .prepare(
                "SELECT subject_version,state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id=?1 ORDER BY sequence",
            )
            .unwrap();
        stmt.query_map([subject], |row| {
            Ok((
                row.get::<_, String>(0)?,
                serde_json::from_str(&row.get::<_, String>(1)?).unwrap(),
            ))
        })
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
    }

    fn closing_policy() -> ManagerPolicyV2 {
        ManagerPolicyV2 {
            capabilities: vec![
                ManagerCapabilityV2::WorkPlan,
                ManagerCapabilityV2::IssueCoordinate,
            ],
            ..Default::default()
        }
    }

    fn set_labels(store: &Store, issue: Uuid, label: &str) {
        store
            .conn
            .execute(
                "UPDATE issues SET labels=?2 WHERE id=?1",
                params![
                    issue.to_string(),
                    serde_json::to_string(&vec![label]).unwrap()
                ],
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn refused_linked_entry_closes_nothing_4277() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, closing_policy());
        let (covered, covered_number) = issue_without_handoff(&store, config.project_id);
        let (issue, number) = issue_without_handoff(&store, config.project_id);
        let entry = enqueue_keyed(
            &store,
            config.project_id,
            config.manager_session_id,
            'a',
            stated(Some(number), &[number, covered_number]),
            "k-a".into(),
        );
        store
            .claim_rolling_queue_batch(Utc::now(), 4)
            .unwrap()
            .unwrap();
        store
            .settle_rolling_queue_entry(
                entry.id,
                RollingQueueEntryState::Refused,
                &RollingQueueOutcome {
                    landed_sha: Some("c".repeat(40)),
                    ..Default::default()
                },
                Utc::now(),
            )
            .unwrap();
        for target in [issue, covered] {
            assert_eq!(
                store.get_issue(target).unwrap().unwrap().status,
                IssueStatus::Open
            );
        }
        assert!(
            notices(
                &store,
                &format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}")
            )
            .is_empty()
        );
    }

    /// #7019: one rule for both enqueue paths. A satellite ENQUEUE intake
    /// entry tagged `issue=#N` (the hub Issue since #3984) closes hub #N with
    /// the landed SHA and notices the manager, exactly as a manager's
    /// `AgentEnqueueLandingSource {issue}` does (#4277). Held labels still hold.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_satellite_intake_entry_closes_its_hub_issue_under_the_manager_rules_7019() {
        use rsi_common::satellite_intake::{intake_key, parse_enqueue_claim};

        for label in ["", "review", "review:plan", "operator-request", "chronic"] {
            let store = Store::open_in_memory().unwrap();
            let (config, _) = fixture(&store, closing_policy());
            let project = config.project_id;
            // #1058: the hub Issue is linked to the reporting peer (assigned to
            // it), the only way a satellite's `issue=#N` is kept.
            let peer = register_test_peer(&store, "arch-laptop");
            let (issue, number) =
                issue_assigned_to(&store, project, "satellite:arch-laptop #1058 (worker)");
            if !label.is_empty() {
                set_labels(&store, issue, label);
            }
            let source = "b".repeat(40);
            let claim =
                parse_enqueue_claim(&format!("ENQUEUE {source} branch=rsi/x issue=#{number}"))
                    .unwrap();
            assert_eq!(claim.issue, Some(number));
            let report = Uuid::new_v4();
            assert!(
                store
                    .insert_enqueue_intake(peer, report, project, &claim, None)
                    .unwrap()
            );
            // The intake enqueues as the manager seat under its stable key, with
            // the row's effective tag, and records the entry id on its row, as
            // `enqueue_intake` does.
            let row = store.get_enqueue_intake(peer, report).unwrap().unwrap();
            assert_eq!(row.issue, Some(number), "{label}: the link keeps the tag");
            let entry = enqueue_keyed(
                &store,
                project,
                config.manager_session_id,
                'b',
                produced(row.issue, &[number]),
                intake_key(peer, report, "enqueue"),
            );
            store
                .conn
                .execute(
                    "UPDATE satellite_enqueue_intakes SET queue_entry_id=?1 WHERE source_commit=?2",
                    params![entry.id.to_string(), source],
                )
                .unwrap();
            let landed = "d".repeat(40);
            settle_published(&store, project, &landed);

            let status = store.get_issue(issue).unwrap().unwrap().status;
            let rows = notices(
                &store,
                &format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}"),
            );
            assert_eq!(rows.len(), 1, "{label}: {rows:?}");
            assert_eq!(rows[0].1["matched_by"], "queue_entry_completes", "{label}");
            assert_eq!(rows[0].1["named_sha"], source, "{label}");
            if label.is_empty() {
                assert_eq!(status, IssueStatus::Closed);
                assert_eq!(rows[0].1["issue_close"], "closed");
                let note: String = store
                    .conn
                    .query_row(
                        "SELECT json_extract(request_json,'$.note') FROM issue_events
                         WHERE issue_id=?1 AND operation='status_updated'
                         ORDER BY sequence DESC LIMIT 1",
                        [issue.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(note, landed);
            } else {
                assert_eq!(status, IssueStatus::Open, "{label} stays for the manager");
                let held = if label == "chronic" {
                    HELD_MANAGER_CLOSURE
                } else {
                    "held: manager acknowledgement required"
                };
                assert_eq!(rows[0].1["issue_close"], held, "{label}");
            }
        }
    }

    /// #1058 (hub #7194): a satellite's `issue=#N` is a claim. The laptop sent its
    /// local #1016 for a commit, and an open hub #1016 would have been closed by
    /// the wrong landing. An ENQUEUE that names a closed hub Issue, or an open one
    /// no link ties to the peer, is enqueued untagged: publication closes
    /// nothing and notices nothing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_satellite_intake_naming_an_unlinked_hub_issue_lands_untagged_and_closes_nothing_1058() {
        use rsi_common::satellite_intake::{IssueTagDropsV1, intake_key, parse_enqueue_claim};

        for scenario in ["open_unrelated", "closed_but_assigned", "bare_and_explicit"] {
            let store = Store::open_in_memory().unwrap();
            let (config, _) = fixture(&store, closing_policy());
            let project = config.project_id;
            let peer = register_test_peer(&store, "arch-laptop");
            let (issue, number) = if scenario == "closed_but_assigned" {
                let made = issue_assigned_to(&store, project, "satellite:arch-laptop");
                store
                    .update_issue_status(made.0, IssueStatus::Closed)
                    .unwrap();
                made
            } else {
                issue_without_handoff(&store, project)
            };
            let source = "b".repeat(40);
            let spellings: &[&str] = if scenario == "bare_and_explicit" {
                &["issue=#", "hub=#", "issue=hub#"]
            } else {
                &["issue=#"]
            };
            for (index, spelling) in spellings.iter().enumerate() {
                let claim = parse_enqueue_claim(&format!(
                    "ENQUEUE {source} branch=rsi/x {spelling}{number}"
                ))
                .unwrap();
                assert_eq!(
                    claim.issue,
                    Some(number),
                    "{scenario}: the report claims it"
                );
                let report = Uuid::new_v4();
                assert!(
                    store
                        .insert_enqueue_intake(peer, report, project, &claim, None)
                        .unwrap()
                );
                let row = store.get_enqueue_intake(peer, report).unwrap().unwrap();
                assert_eq!(row.issue, None, "{scenario}/{spelling}: dropped");
                assert!(!IssueTagDropsV1::recorded(row.outcome.as_ref()).is_empty());
                let entry = enqueue_keyed(
                    &store,
                    project,
                    config.manager_session_id,
                    char::from(b'b' + u8::try_from(index).unwrap()),
                    row.issue,
                    intake_key(peer, report, "enqueue"),
                );
                assert_eq!(
                    entry.issue, None,
                    "{scenario}/{spelling}: enqueued untagged"
                );
            }
            settle_published(&store, project, &"d".repeat(40));

            let expected = if scenario == "closed_but_assigned" {
                IssueStatus::Closed
            } else {
                IssueStatus::Open
            };
            assert_eq!(
                store.get_issue(issue).unwrap().unwrap().status,
                expected,
                "{scenario}: nothing is closed or reopened"
            );
            let subject = format!("{ISSUE_RESULT_LANDED_SUBJECT_PREFIX}{number}");
            assert!(notices(&store, &subject).is_empty(), "{scenario}");
        }
    }
}
