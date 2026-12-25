// #8688: a review-gated source is admitted only by a typed accepted pre_merge receipt for its exact commit.

use rsi_common::agent_issue_review::{IssueReviewKindV1, issue_review_work_key};
use rsi_common::review_policy_paths::declared_review_label;
use rsi_common::review_report::PreMergeReviewHold;
use rsi_common::rolling_queue::provenance::QueueReviewProofV1;
use rsi_common::rolling_queue::{QUEUE_REVIEW_PROOF_STALE, QUEUE_REVIEW_REQUIRED};
use rsid_core::review_acceptance::{ReviewKey, accepted_review_receipt};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::store::Store;

const LINEAGE_HOPS_MAX: usize = 64;

const ASSIGNMENTS_SQL: &str = "SELECT a.assignment_id,a.epic_id,a.work_key,a.spec_revision,a.state,
        r.verdict,
        (SELECT count(*) FROM manager_review_findings f
          WHERE f.receipt_id=r.receipt_id AND (f.blocking=1 OR f.severity='error')),
        invocation.completed_at IS NOT NULL,a.manager_session_id,a.scope_version
   FROM manager_review_assignments a
   LEFT JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
   LEFT JOIN model_invocations invocation ON invocation.id=a.reviewer_invocation_id
  WHERE a.project_id=?1 AND a.work_key=?2 AND a.source_sha=?3
    AND a.superseded_by_assignment_id IS NULL
    AND json_extract(a.request_json,'$.issue_review.issue_id')=?4
    AND json_extract(a.request_json,'$.issue_review.kind')='pre_merge'
  ORDER BY a.created_at DESC,a.assignment_id DESC";

const REVIEWED_ISSUES_SQL: &str =
    "SELECT DISTINCT json_extract(a.request_json,'$.issue_review.display_number')
   FROM manager_review_assignments a
  WHERE a.project_id=?1 AND a.source_sha=?2 AND a.superseded_by_assignment_id IS NULL
    AND json_extract(a.request_json,'$.issue_review.kind')='pre_merge'";

const TOPOLOGY_ISSUE_SQL: &str = "SELECT json_extract(e.input_json,'$.issue.display_number')
   FROM topology_node_attempts a
   JOIN topology_executions e ON e.id=a.execution_id
  WHERE a.session_id=?1 AND a.node_kind='session'
    AND json_type(e.input_json,'$.issue.display_number')='integer'
    AND json_extract(e.input_json,'$.issue.project_id')=e.project_id
  ORDER BY e.created_at DESC LIMIT 1";

const PROVEN_ENTRIES_SQL: &str = "SELECT id,project_id,source_commit,
        json_extract(provenance_json,'$.review')
   FROM rolling_queue_entries
  WHERE state='queued' AND json_type(provenance_json,'$.review')='object'";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreMergeReceipt {
    Missing,
    Pending { assignment: Uuid },
    Refused { assignment: Uuid, why: &'static str },
    Accepted(QueueReviewProofV1),
}

#[derive(Clone, Copy, Debug)]
pub struct LandingCandidate<'a> {
    pub project: Option<Uuid>,
    pub source_session: Uuid,
    pub tracked_issue: Option<i64>,
    // #8688: every Issue the enqueue claims, so naming another tracking number drops no hold.
    pub completes: &'a [i64],
    pub commit: &'a str,
    pub class: Option<&'a str>,
    // #8688: the daemon found the hub graph's own accepted review of this commit behind a live land node.
    pub graph_reviewed: bool,
}

fn exact_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn stored_uuid(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw).map_err(|error| DaemonError::Store(error.to_string()))
}

// #8688: bound to the assignment's own grant epoch; a seat rotation keeps both the anchor and the scope version.
fn manager_authority_stands(
    store: &Store,
    project: Uuid,
    manager: Uuid,
    scope_version: i64,
) -> Result<bool> {
    let policy = store.get_harness_manager_policy(project)?;
    let config = store.get_harness_manager(project)?;
    Ok(policy.is_some_and(|policy| {
        !policy.revoked
            && policy.manager_session_id == manager
            && policy.scope_version == scope_version
    }) && config.is_some_and(|config| {
        !config.is_revoked()
            && config.manager_session_id == manager
            && config.row_version == scope_version
    }))
}

/// # Errors
/// Store failure.
pub fn issue_receipt(
    store: &Store,
    project: Uuid,
    issue: i64,
    commit: &str,
) -> Result<PreMergeReceipt> {
    if !exact_commit(commit) {
        return Ok(PreMergeReceipt::Missing);
    }
    let Some(found) = store.get_issue_by_display_number(project, issue)? else {
        return Ok(PreMergeReceipt::Missing);
    };
    let project_text = project.to_string();
    let work_key = issue_review_work_key(issue, IssueReviewKindV1::PreMerge, commit);
    let mut statement = store.conn.prepare(ASSIGNMENTS_SQL)?;
    let rows = statement
        .query_map(
            params![project_text, work_key, commit, found.id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<bool>>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let (mut refused, mut pending, mut accepted) = (None, None, None);
    for (raw, epic, key, spec_revision, state, verdict, blockers, completed, manager, scope) in rows
    {
        let assignment = stored_uuid(&raw)?;
        let manager = stored_uuid(&manager)?;
        match state.as_str() {
            "reserved" | "allocating" | "active" => {
                pending.get_or_insert(assignment);
            }
            "submitted" => {
                // #8825: only a submitted, accepted assignment releases; an `error` finding is not one here.
                let effective = match verdict.as_deref() {
                    Some("accepted") if blockers > 0 => Some("changes_requested"),
                    other => other,
                };
                if PreMergeReviewHold::from_assignment(assignment, state, effective).is_some() {
                    let why = match verdict.as_deref() {
                        Some("accepted") => "accepted with a blocking or error finding",
                        Some("changes_requested") => "returned changes_requested",
                        Some("blocked") => "returned blocked",
                        _ => "has no receipt",
                    };
                    refused.get_or_insert((assignment, why));
                    continue;
                }
                let proof = accepted_review_receipt(
                    &store.conn,
                    ReviewKey {
                        project_id: &project_text,
                        epic_id: &epic,
                        work_key: &key,
                        spec_revision,
                        source_sha: commit,
                    },
                )?
                .filter(|receipt| receipt.assignment_id == raw);
                match proof {
                    Some(receipt) if manager_authority_stands(store, project, manager, scope)? => {
                        accepted.get_or_insert(QueueReviewProofV1 {
                            issue,
                            assignment_id: assignment,
                            receipt_fingerprint: receipt.request_fingerprint,
                        });
                    }
                    Some(_) => {
                        refused.get_or_insert((
                            assignment,
                            "ran under manager authority that is now revoked",
                        ));
                    }
                    None if completed != Some(true) => {
                        pending.get_or_insert(assignment);
                    }
                    None => {
                        refused.get_or_insert((
                            assignment,
                            "no longer matches its reviewer's independence, invocation or custody",
                        ));
                    }
                }
            }
            // #8825: `failed` or `cancelled` is a non-accepting review of this commit and holds it.
            _ => {
                refused.get_or_insert((assignment, "ended without an accepted receipt"));
            }
        }
    }
    Ok(match (refused, pending, accepted) {
        (Some((assignment, why)), ..) => PreMergeReceipt::Refused { assignment, why },
        (None, Some(assignment), _) => PreMergeReceipt::Pending { assignment },
        (None, None, Some(proof)) => PreMergeReceipt::Accepted(proof),
        (None, None, None) => PreMergeReceipt::Missing,
    })
}

/// # Errors
/// Store failure.
pub fn commit_hold(
    store: &Store,
    project: Uuid,
    commit: &str,
) -> Result<Option<(i64, PreMergeReceipt)>> {
    let mut statement = store.conn.prepare(REVIEWED_ISSUES_SQL)?;
    let issues = statement
        .query_map(params![project.to_string(), commit], |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for issue in issues {
        let receipt = issue_receipt(store, project, issue, commit)?;
        if matches!(
            receipt,
            PreMergeReceipt::Pending { .. } | PreMergeReceipt::Refused { .. }
        ) {
            return Ok(Some((issue, receipt)));
        }
    }
    Ok(None)
}

/// # Errors
/// Store failure.
pub fn source_issue(store: &Store, session: Uuid) -> Result<Option<i64>> {
    let mut next = Some(session);
    for _ in 0..LINEAGE_HOPS_MAX {
        let Some(id) = next else {
            break;
        };
        if let Some(number) = Store::bound_issue_display_for_worker_on(&store.conn, id)? {
            return Ok(Some(i64::from(number)));
        }
        let topology = store
            .conn
            .query_row(TOPOLOGY_ISSUE_SQL, [id.to_string()], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?;
        if topology.is_some() {
            return Ok(topology);
        }
        next = store.get_session(id)?.and_then(|row| row.continued_from);
    }
    Ok(None)
}

fn required(issue: Option<i64>, commit: &str, why: &str) -> DaemonError {
    let issue = issue.map_or_else(|| "none".to_owned(), |number| format!("#{number}"));
    DaemonError::InvalidParam(format!(
        "{QUEUE_REVIEW_REQUIRED}: Issue {issue}, source {commit}: {why}"
    ))
}

fn held(issue: i64, commit: &str, reason: &str, receipt: &PreMergeReceipt) -> DaemonError {
    let why = match receipt {
        PreMergeReceipt::Pending { assignment } => format!(
            "{reason}review assignment {assignment} has not finished; enqueue after its accepted receipt"
        ),
        PreMergeReceipt::Refused { assignment, why } => format!(
            "{reason}review assignment {assignment} {why}; repair, commit and have the new commit reviewed"
        ),
        PreMergeReceipt::Missing | PreMergeReceipt::Accepted(_) => format!(
            "{reason}no accepted pre_merge review receipt; launch AgentManagerLaunchIssueReview {{issue:{issue}, kind:\"pre_merge\", source_commit:\"{commit}\"}} and enqueue after it is accepted"
        ),
    };
    required(Some(issue), commit, &why)
}

// #8688: a number naming no Issue of the project is refused by the insert as `queue_invalid_request`.
fn label_reason(store: &Store, project: Uuid, issue: i64) -> Result<Option<String>> {
    Ok(store
        .get_issue_by_display_number(project, issue)?
        .and_then(|found| declared_review_label(&found.labels))
        .map(|label| format!("Issue #{issue} is labelled {label}")))
}

/// # Errors
/// `queue_review_required`, or a store failure.
pub fn admit(store: &Store, candidate: LandingCandidate<'_>) -> Result<Option<QueueReviewProofV1>> {
    let LandingCandidate {
        project,
        source_session,
        tracked_issue,
        completes,
        commit,
        class,
        graph_reviewed,
    } = candidate;
    let bound = source_issue(store, source_session)?;
    let work = bound.or(tracked_issue);
    let Some(project) = project else {
        return class.map_or(Ok(None), |why| {
            Err(required(
                work,
                commit,
                &format!("{why} and has no project to review it in"),
            ))
        });
    };
    if let Some((issue, receipt)) = commit_hold(store, project, commit)? {
        return Err(held(issue, commit, "", &receipt));
    }
    if graph_reviewed {
        return Ok(None);
    }
    let mut reason = class.map(str::to_owned);
    for issue in [bound, tracked_issue].into_iter().flatten() {
        if reason.is_none() {
            reason = label_reason(store, project, issue)?;
        }
    }
    let mut proven = None;
    if let Some(reason) = reason {
        if let (Some(bound), Some(tracked)) = (bound, tracked_issue)
            && bound != tracked
        {
            return Err(required(
                Some(bound),
                commit,
                &format!(
                    "{reason}; the source session is bound to Issue #{bound} but the enqueue names #{tracked}"
                ),
            ));
        }
        let Some(issue) = work else {
            return Err(required(
                None,
                commit,
                &format!("{reason}; name the work Issue (`issue` and `completes`)"),
            ));
        };
        proven = Some(accepted_proof(store, project, issue, commit, &reason)?);
    }
    // #8688: a claimed Issue's held label needs its own receipt, whatever number tracks the entry.
    for &issue in completes {
        if proven.as_ref().is_some_and(|proof| proof.issue == issue) {
            continue;
        }
        if let Some(reason) = label_reason(store, project, issue)? {
            let proof = accepted_proof(store, project, issue, commit, &reason)?;
            proven.get_or_insert(proof);
        }
    }
    Ok(proven)
}

fn accepted_proof(
    store: &Store,
    project: Uuid,
    issue: i64,
    commit: &str,
    reason: &str,
) -> Result<QueueReviewProofV1> {
    match issue_receipt(store, project, issue, commit)? {
        PreMergeReceipt::Accepted(proof) => Ok(proof),
        receipt => Err(held(issue, commit, &format!("{reason}; "), &receipt)),
    }
}

/// # Errors
/// Store failure; the claim must not proceed.
pub fn refuse_stale_proofs(store: &Store) -> Result<()> {
    let mut statement = store.conn.prepare(PROVEN_ENTRIES_SQL)?;
    let entries = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (entry, project, commit, proof) in entries {
        let holds = match (
            project.as_deref().and_then(|raw| Uuid::parse_str(raw).ok()),
            serde_json::from_str::<QueueReviewProofV1>(&proof),
        ) {
            (Some(project), Ok(proof)) => {
                commit_hold(store, project, &commit)?.is_none()
                    && issue_receipt(store, project, proof.issue, &commit)?
                        == PreMergeReceipt::Accepted(proof)
            }
            _ => false,
        };
        if !holds {
            store.refuse_queued_rolling_queue_entry_for_source(
                stored_uuid(&entry)?,
                &commit,
                QUEUE_REVIEW_PROOF_STALE,
                "the accepted pre_merge review that admitted this entry no longer holds; review the commit again and enqueue with a new key",
                chrono::Utc::now(),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{NewIssue, Project};

    const COMMIT: &str = "fd80685722b3239a56663f20087d21ee8e421b13";

    fn issue(store: &Store, project: Uuid, labels: &[&str]) -> i64 {
        store
            .create_issue(&NewIssue {
                project_id: project,
                title: "work".into(),
                body: String::new(),
                labels: labels.iter().map(|label| (*label).to_owned()).collect(),
                priority: None,
                created_by_session_id: None,
                assignee: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
            })
            .unwrap()
            .display_number
    }

    fn world() -> (Store, Uuid) {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: Uuid::new_v4(),
            name: "receipts".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        store.insert_project(&project).unwrap();
        (store, project.id)
    }

    fn candidate(project: Uuid, tracked: Option<i64>) -> LandingCandidate<'static> {
        LandingCandidate {
            project: Some(project),
            source_session: Uuid::new_v4(),
            tracked_issue: tracked,
            completes: &[],
            commit: COMMIT,
            class: None,
            graph_reviewed: false,
        }
    }

    fn refusal(store: &Store, candidate: LandingCandidate<'_>) -> String {
        admit(store, candidate).unwrap_err().to_string()
    }

    #[test]
    fn an_ordinary_source_with_no_held_label_needs_no_receipt_8688() {
        let (store, project) = world();
        let number = issue(&store, project, &["bug"]);
        assert_eq!(
            admit(&store, candidate(project, Some(number))).unwrap(),
            None
        );
        assert_eq!(admit(&store, candidate(project, None)).unwrap(), None);
    }

    #[test]
    fn a_gated_source_without_a_receipt_or_an_issue_is_refused_8688() {
        let (store, project) = world();
        let number = issue(&store, project, &["review:required"]);
        let labelled = refusal(&store, candidate(project, Some(number)));
        assert!(labelled.contains(QUEUE_REVIEW_REQUIRED), "{labelled}");
        assert!(
            labelled.contains("labelled review:required")
                && labelled.contains("AgentManagerLaunchIssueReview")
                && labelled.contains(COMMIT),
            "{labelled}"
        );
        let classified = refusal(
            &store,
            LandingCandidate {
                class: Some("the source changes the merge queue"),
                ..candidate(project, None)
            },
        );
        assert!(
            classified.contains("Issue none") && classified.contains("name the work Issue"),
            "{classified}"
        );
        assert_eq!(
            admit(&store, candidate(project, Some(number + 40))).unwrap(),
            None
        );
    }

    #[test]
    fn only_an_exact_commit_can_name_a_receipt_8688() {
        let (store, project) = world();
        let number = issue(&store, project, &[]);
        for commit in [&COMMIT[..12], "FD80685722B3239A56663F20087D21EE8E421B13"] {
            assert_eq!(
                issue_receipt(&store, project, number, commit).unwrap(),
                PreMergeReceipt::Missing,
                "{commit}"
            );
        }
        assert_eq!(commit_hold(&store, project, COMMIT).unwrap(), None);
        assert_eq!(source_issue(&store, Uuid::new_v4()).unwrap(), None);
        refuse_stale_proofs(&store).unwrap();
    }
}
