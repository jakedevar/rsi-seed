//! Durable DB-native review allocation, reviewer receipts, and source admission.

use super::{
    Store,
    harness_manager_v2::{ManagerAuthorityV2, fingerprint, now, refused},
    manager_actions::{ManagerActionOperationV2, ManagerActionOriginV2},
    manager_ledger::{Acceptance, WorkRecord, canonical_sha, decode},
};
#[cfg(any(test, feature = "test-seam"))]
use crate::error::DaemonError;
use crate::error::Result;
use chrono::{DateTime, Utc};
use rsi_common::{
    agent_issue_review::{IssueReviewRemoteAuthorV1, IssueReviewSubjectV1},
    harness_manager::HarnessManagerConfigV1,
    harness_manager_v2::*,
    model_control::ModelTier,
    provider_launch_switch::{self, PROVIDER_SWITCHED_OFF},
    review_model_family::{
        ReviewLaunchIdentity, ReviewModelFamily, review_model_family, same_review_model,
    },
    types::{ReviewIndependence, Session, SessionKind, SessionStatus},
};
use rsid_core::review_acceptance::{ReviewKey, accepted_review_receipt};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[cfg(test)]
mod bound_invocation_tests;
mod contributors;
#[cfg(test)]
mod launch_tests;
mod topology;
mod topology_settle;
pub use topology::{
    REVIEW_CROSS_FAMILY_REVIEWER_UNAVAILABLE, REVIEW_INDEPENDENT_REVIEWER_UNAVAILABLE,
    REVIEW_NO_MANAGER_LEDGER, TOPOLOGY_ONCALL_ACCEPTANCE, TopologyExtraRound,
    TopologyExtraRoundQuery, TopologyOncallAcceptance, TopologyReviewOutcome,
    TopologyReviewRequest, topology_review_work_key,
};
pub use topology_settle::{TopologyOpenReviewWork, TopologyReviewWorkSettled};

const MAX_ASSIGNMENTS_PER_WORK: i64 = 64;

/// The most assignments of one (work, revision) the round policy reads. The
/// limit above counts [`REVIEW_ASSIGNMENTS_COUNTED_SQL`] rows, so a node whose
/// reviewer launch was refused for a slot can hold more rows than the limit
/// (they stay as the audit trail), and the round policy must see all of them:
/// leaving one out would change how its neighbours count (a row whose successor
/// is unreadable counts as a spent round). A generous bound, never reached in
/// practice, keeps one read bounded.
const REVIEW_ROUND_WINDOW_ROWS: i64 = MAX_ASSIGNMENTS_PER_WORK * 16;

/// #1074 (hub #7239): the assignments of one (work, revision) the
/// 64-assignment limit counts (binds project, Epic, work key, revision): all but
/// a reviewer launch the manager policy refused for a slot
/// (`manager_v2_concurrency_capacity` or `manager_v2_provider_capacity`) that
/// never became a model invocation and left no receipt. A topology review node
/// waits out a capacity refusal and asks again, so a refusal must never use up
/// the node's assignments; nothing else is exempt. The refusal is in
/// `failure_code` while the row is `failed`; a re-ask of the same commit
/// supersedes the row and clears that code (the schema requires it), so the
/// launch action's recorded outcome (its code, or its `outcome_detail` behind
/// the catch-all `manager_v2_lifecycle_unconfirmed`) is read as well.
const REVIEW_ASSIGNMENTS_COUNTED_SQL: &str = "SELECT count(*) FROM manager_review_assignments a \
     WHERE a.project_id=?1 AND a.epic_id=?2 AND a.work_key=?3 AND a.spec_revision=?4 \
     AND NOT (a.state IN ('failed','superseded') \
     AND a.reviewer_invocation_id IS NULL \
     AND NOT EXISTS(SELECT 1 FROM manager_review_receipts r WHERE r.assignment_id=a.assignment_id) \
     AND (instr(coalesce(a.failure_code,''),'manager_v2_concurrency_capacity')>0 \
       OR instr(coalesce(a.failure_code,''),'manager_v2_provider_capacity')>0 \
       OR instr(coalesce(a.failure_code,''),'provider circuit is open')>0 \
       OR EXISTS(SELECT 1 FROM harness_manager_v2_operations o WHERE o.id=a.action_operation_id \
         AND (instr(coalesce(json_extract(o.outcome_json,'$.outcome'),'')||' '||coalesce(json_extract(o.outcome_json,'$.outcome_detail'),''),'manager_v2_concurrency_capacity')>0 \
           OR instr(coalesce(json_extract(o.outcome_json,'$.outcome'),'')||' '||coalesce(json_extract(o.outcome_json,'$.outcome_detail'),''),'manager_v2_provider_capacity')>0 \
           OR instr(coalesce(json_extract(o.outcome_json,'$.outcome'),'')||' '||coalesce(json_extract(o.outcome_json,'$.outcome_detail'),''),'provider circuit is open')>0))))";

const MAX_REVIEW_ROUNDS_PER_REVISION: usize = 3;
const REVIEW_RECONCILE_BATCH: usize = 16;
const MAX_INFRA_RELAUNCHES: usize = 2;
/// #2602: findings carried in a review notice, and the per-summary clip.
const REVIEW_NOTICE_MAX_FINDINGS: usize = 16;
const REVIEW_NOTICE_MAX_SUMMARY_CHARS: usize = 600;

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}
/// #967: how long an `allocating` assignment waits for its queued or running
/// launch action to create the reviewer session before failing.
const REVIEWER_ESTABLISHMENT_DEADLINE_MINUTES: i64 = 30;
/// #967: how far back the reconciler looks for failed assignments whose
/// reviewer process may still be running.
const ORPHAN_REVIEWER_LOOKBACK_MINUTES: i64 = 120;

/// The verdict a receipt effectively carries: an `accepted` receipt with a
/// blocking finding is not an acceptance (`manager_v2_accepted_source` refuses
/// it too), so it counts as `changes_requested`. Verdict routing and delta
/// eligibility both read this.
pub fn effective_review_verdict(verdict: &str, has_blocking_finding: bool) -> &str {
    if verdict == "accepted" && has_blocking_finding {
        "changes_requested"
    } else {
        verdict
    }
}

fn review_tier_rank(tier: ModelTier) -> u8 {
    match tier {
        ModelTier::Local => 0,
        ModelTier::Standard => 1,
        ModelTier::Premium => 2,
    }
}

/// #8701: the reviewers a selector may pick from an effective grant: concrete models only, Premium first, then grant order.
// #9223: excludes OpenRouter entries whose vendor has a subscription in the grant and orders z-ai/glm-5.3 ahead of flash models.
pub(super) fn ranked_review_candidates(
    store: &Store,
    mut effective: Vec<ManagerLaunchChoiceV2>,
) -> Result<Vec<ManagerLaunchChoiceV2>> {
    let covered = store.subscription_covered_families(&effective)?;
    effective.retain(|choice| {
        !choice.is_provider_wide()
            && !crate::model_control::openrouter_vendor_covered(&covered, choice)
    });
    effective.sort_by_key(|choice| {
        (
            crate::model_control::launch_tier_rank(choice),
            crate::model_control::openrouter_review_rank(choice),
        )
    });
    Ok(effective)
}

impl Store {
    /// Validate a delta round and return the previous round's reviewer
    /// session: the one session whose own contribution the delta exemption
    /// removes (a finding-focused re-review may reuse its reviewer's family).
    /// Every other contributor of that family keeps its ban.
    fn review_delta_reviewer(
        &self,
        project: Uuid,
        work: &WorkRecord,
        source_sha: &str,
        delta_of: Option<Uuid>,
        finding_keys: &[String],
    ) -> Result<Option<Uuid>> {
        let Some(prior_id) = delta_of else {
            if !finding_keys.is_empty() {
                return Err(refused("manager_review_invalid_delta"));
            }
            return Ok(None);
        };
        if finding_keys.is_empty() || finding_keys.len() > MANAGER_REVIEW_MAX_FINDINGS {
            return Err(refused("manager_review_invalid_delta"));
        }
        let prior = self
            .manager_review_assignment(prior_id)
            .map_err(|_| refused("manager_review_invalid_delta"))?;
        if prior.project_id != project
            || prior.epic_id != work.epic_id
            || prior.work_key != work.key
            || prior.spec_revision != work.spec_revision
            || Some(prior.author_session_id) != work.source_session_id
            || prior.source_sha == source_sha
            || !matches!(prior.state.as_str(), "submitted" | "superseded")
        {
            return Err(refused("manager_review_invalid_delta"));
        }
        let receipt: Option<(String, String, String, bool)> = self
            .conn
            .query_row(
                "SELECT receipt_id,verdict,reviewer_session_id,
                        EXISTS(SELECT 1 FROM manager_review_findings f
                                WHERE f.receipt_id=r.receipt_id AND f.blocking)
                   FROM manager_review_receipts r
                  WHERE assignment_id=?1 AND source_sha=?2",
                params![prior_id.to_string(), prior.source_sha],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((receipt_id, verdict, reviewer, blocking)) = receipt else {
            return Err(refused("manager_review_invalid_delta"));
        };
        // The same effective verdict that routes a topology review's outcome:
        // an accepted receipt that still carries a blocking finding is a
        // request for changes. The immutable receipt is never rewritten.
        if effective_review_verdict(&verdict, blocking) != "changes_requested"
            || prior.reviewer_session_id != Some(parse_uuid(reviewer.clone())?)
        {
            return Err(refused("manager_review_invalid_delta"));
        }
        for key in finding_keys {
            let found: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM manager_review_findings
                 WHERE receipt_id=?1 AND finding_key=?2)",
                params![receipt_id, key],
                |row| row.get(0),
            )?;
            if !found {
                return Err(refused("manager_review_invalid_delta"));
            }
        }
        Ok(Some(parse_uuid(reviewer)?))
    }

    /// #967: whether a reviewer launch action has been in flight past the
    /// establishment deadline since it was queued. An unreadable clock counts
    /// as expired so a malformed row cannot pin a review forever.
    fn manager_review_establishment_expired(&self, action_id: Uuid) -> Result<bool> {
        let since: String = self.conn.query_row(
            "SELECT created_at FROM harness_manager_v2_operations WHERE id=?1",
            [action_id.to_string()],
            |row| row.get(0),
        )?;
        Ok(DateTime::parse_from_rfc3339(&since).map_or(true, |since| {
            Utc::now().signed_duration_since(since)
                > chrono::Duration::minutes(REVIEWER_ESTABLISHMENT_DEADLINE_MINUTES)
        }))
    }

    /// #967: a DB review launch action never outlives its assignment. Once the
    /// assignment is terminal, the launch is refused before any provider turn.
    pub fn require_manager_review_launch_live(
        &self,
        action: &ManagerActionOperationV2,
    ) -> Result<()> {
        let state: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM manager_review_assignments WHERE action_operation_id=?1",
                [action.receipt.operation_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        match state.as_deref() {
            None | Some("allocating" | "active") => Ok(()),
            Some(_) => Err(refused("manager_review_assignment_terminal")),
        }
    }

    /// #967: reviewer sessions of recently failed, cancelled or superseded
    /// assignments that hold no other in-flight assignment. The caller halts
    /// any of them still running so no provider turn outlives its review.
    pub fn manager_review_orphaned_reviewers(&self) -> Result<Vec<Uuid>> {
        let since = (Utc::now() - chrono::Duration::minutes(ORPHAN_REVIEWER_LOOKBACK_MINUTES))
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT a.reviewer_session_id FROM manager_review_assignments a
              WHERE a.state IN ('failed','cancelled','superseded')
                AND a.reviewer_session_id IS NOT NULL
                AND COALESCE(a.terminal_at,a.updated_at)>=?1
                AND NOT EXISTS(SELECT 1 FROM manager_review_assignments live
                                WHERE live.reviewer_session_id=a.reviewer_session_id
                                  AND live.state IN ('reserved','allocating','active'))",
        )?;
        statement
            .query_map([since], |row| row.get::<_, String>(0))?
            .map(|id| parse_uuid(id?))
            .collect()
    }

    /// A live DB review owns this reviewer's next turn. Generic continuation
    /// has no review origin and must be refused before it interrupts the turn.
    /// The restart reconciler also uses this predicate to leave recovery with
    /// the review reconciler instead of claiming the generic restart journal.
    pub fn manager_review_has_live_reviewer(&self, session_id: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments
              WHERE reviewer_session_id=?1 AND state IN ('allocating','active'))",
            [session_id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Read durable review and source ownership at each automatic rotation gate.
    /// A failed read must defer rotation; callers must not interpret it as clear.
    pub fn automatic_rotation_protection(&self, session_id: Uuid) -> Result<Option<&'static str>> {
        let reviewer: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments
              WHERE reviewer_session_id=?1 AND state IN ('reserved','allocating','active'))",
            [session_id.to_string()],
            |row| row.get(0),
        )?;
        if reviewer {
            return Ok(Some("db_native_reviewer"));
        }
        let Some(session) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let Some(project_id) = session.project_id else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager(project_id)? else {
            return Ok(None);
        };
        for record in self.manager_v2_records(&config, "work")? {
            if record.archived {
                continue;
            }
            let work: WorkRecord = decode(&record)?;
            let Some(source_sha) = work.source_commit.as_deref() else {
                continue;
            };
            let Some(author_id) = work.source_session_id else {
                continue;
            };
            if !work.stages.iter().any(|stage| {
                stage.stage == ManagerWorkStageV2::Implementation
                    && stage.state == ManagerStageStateV2::Passed
            }) || work.acceptance.as_ref().is_some_and(|acceptance| {
                acceptance.spec_revision == work.spec_revision
                    && acceptance.source_commit == source_sha
            }) {
                continue;
            }
            let latest: Option<(String, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT a.state,r.verdict FROM manager_review_assignments a
                   LEFT JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
                  WHERE a.project_id=?1 AND a.epic_id=?2 AND a.work_key=?3
                    AND a.spec_revision=?4 AND a.source_sha=?5
                    AND a.superseded_by_assignment_id IS NULL
                  LIMIT 1",
                    params![
                        project_id.to_string(),
                        work.epic_id.to_string(),
                        work.key,
                        work.spec_revision,
                        source_sha
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let review_pending = match latest.as_ref() {
                None => !self.manager_review_enrolled(&config, &work, source_sha)?,
                Some((state, _))
                    if matches!(state.as_str(), "reserved" | "allocating" | "active") =>
                {
                    true
                }
                Some((state, Some(verdict))) if state == "submitted" && verdict == "accepted" => {
                    true
                }
                _ => false,
            };
            if !review_pending {
                continue;
            }
            let Some(author) = self.get_session(author_id)? else {
                continue;
            };
            // #1493: the author may sit under another Epic of the same
            // manager scope; `descendant_epic` still refuses out-of-scope ones.
            self.manager_v2_descendant_epic(&config, author_id)?;
            let holder = match self.manager_review_source_holder(&config, &author) {
                Ok(holder) => holder,
                Err(error)
                    if author_id == session_id
                        || (author.sandbox_root.is_some()
                            && author.sandbox_root == session.sandbox_root) =>
                {
                    return Err(error);
                }
                Err(_) => continue,
            };
            if holder.id != session_id {
                continue;
            }
            let custody = self.live_custody_for_session(holder.id)?;
            let root = std::path::Path::new(&custody.sandbox_root);
            crate::sandbox::git_worktree::review_source_custody_holds_bounded(
                root,
                &custody.sandbox_branch,
                &custody.repository_identity,
            )?;
            let (clean, head) = crate::sandbox::git_worktree::observe_clean_head_bounded(root)?;
            if !clean {
                return Err(refused("automatic_rotation_source_dirty"));
            }
            match crate::sandbox::git_worktree::review_sealed_source_holds_bounded(
                root, source_sha, &head,
            ) {
                Ok(()) => return Ok(Some("sealed_unaccepted_source")),
                Err(crate::error::DaemonError::InvalidParam(code))
                    if code.starts_with("manager_review_source_changed") =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}

#[cfg(any(test, feature = "test-seam"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagerReviewFault {
    AfterReservation,
    AfterAllocationJournal,
    BeforeReceiptCommit,
    BeforeAdmissionRead,
    AfterReviewerTerminalObservation,
}

#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static MANAGER_REVIEW_FAIL_NEXT: std::cell::Cell<Option<ManagerReviewFault>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn manager_review_fail_next(point: ManagerReviewFault) {
    MANAGER_REVIEW_FAIL_NEXT.with(|slot| slot.set(Some(point)));
}

#[cfg(any(test, feature = "test-seam"))]
fn manager_review_fault(point: ManagerReviewFault) -> Result<()> {
    if MANAGER_REVIEW_FAIL_NEXT.with(|slot| slot.get() == Some(point) && slot.take().is_some()) {
        return Err(DaemonError::Store(format!(
            "injected manager review fault: {point:?}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewAllocationRequest {
    requester_session_id: Uuid,
    fence: ManagerFenceV2,
    query: String,
    launch: ManagerLaunchChoiceV2,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    infra_retry_of: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    contributor_session_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    contributor_families: Vec<String>,
    /// #984: descendants proven path-disjoint from the sealed range. Set only
    /// by the daemon from observation, never from caller input.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unrelated_session_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    family_override_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delta_of: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    finding_keys: Vec<String>,
    /// #1641 S1b: the topology attempt this assignment serves. It makes the
    /// executor's request idempotent per attempt and is carried unchanged to
    /// infra-retry successors, so the executor can follow the chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topology_attempt_id: Option<Uuid>,
    /// #2735: the reviewer the request named was unavailable, so `launch` is
    /// the allowed alternative that replaced it. Set only by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_substitution: Option<ReviewModelSubstitution>,
    /// #6284: the reviewing topology node's `independence` rule, from its
    /// definition. `model` bars only a reviewer of a contributor's model;
    /// absent is the default vendor_family bar, so other rows keep their bytes.
    #[serde(default, skip_serializing_if = "ReviewIndependence::is_vendor_family")]
    independence: ReviewIndependence,
    // #8687: the work Issue this review judges; absent on every other assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue_review: Option<IssueReviewSubjectV1>,
    /// #8623: a closing round, whose launch, substitute and infra relaunch never run a model an earlier counted round used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    closing_round: bool,
    // #9268: the laptop session that produced the commit, in place of a local author session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_author: Option<IssueReviewRemoteAuthorV1>,
    // #9413: the explicit base pinned to a commit OID at reservation; absent means the rolling note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_base: Option<rsid_core::review_scope::ReviewScopeBase>,
}

/// #2735: why a review assignment's `launch` differs from the reviewer that
/// was requested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewModelSubstitution {
    /// The requested reviewer launch.
    pub from: ManagerLaunchChoiceV2,
    /// Always `model_unavailable`.
    pub reason: String,
    /// The first refusal of the unavailable model's episode.
    pub first_seen: DateTime<Utc>,
}

/// Inputs of the post-authorization half of a review reservation.
pub(super) struct ReviewReservation<'a> {
    pub caller: Uuid,
    pub config: &'a HarnessManagerConfigV1,
    pub fence: &'a ManagerFenceV2,
    pub work: &'a WorkRecord,
    pub work_row_version: i64,
    pub observed: &'a super::manager_ledger::LedgerObservation,
    pub expected_row_version: i64,
    pub source_commit: &'a String,
    pub query: &'a String,
    pub launch: &'a ManagerLaunchChoiceV2,
    pub delta_of: Option<Uuid>,
    pub finding_keys: &'a Vec<String>,
    pub topology: Option<&'a TopologyReservation>,
    pub issue: Option<(&'a IssueReviewSubjectV1, &'a [Uuid])>,
    pub remote_author: Option<&'a IssueReviewRemoteAuthorV1>,
    pub scope_base: Option<&'a rsid_core::review_scope::ReviewScopeBase>,
}

// #8687: a typed Issue review enters the same reservation as every other review.
pub struct IssueReviewReservation<'a> {
    pub authority: &'a ManagerAuthorityV2,
    pub work: &'a WorkRecord,
    pub work_row_version: i64,
    pub query: &'a String,
    pub launch: &'a ManagerLaunchChoiceV2,
    pub unrelated: &'a [Uuid],
    pub contributors: &'a [Uuid],
    pub subject: &'a IssueReviewSubjectV1,
    pub remote_author: Option<&'a IssueReviewRemoteAuthorV1>,
    pub scope_base: Option<&'a rsid_core::review_scope::ReviewScopeBase>,
}

/// What distinguishes a topology executor's reservation (#1641 S1b).
pub(super) struct TopologyReservation {
    /// Recorded on the ledger events: who acted.
    pub actor: Value,
    pub attempt_id: Uuid,
    /// Sessions beyond the recorded author that authored part of the
    /// reviewed source (earlier fix rounds); their families bar the reviewer.
    pub contributors: Vec<Uuid>,
    /// #6284: the review node's `independence` rule from its definition.
    pub independence: ReviewIndependence,
    /// #8623: the request is a closing round.
    pub closing: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ReviewAssignment {
    pub assignment_id: Uuid,
    pub project_id: Uuid,
    pub epic_id: Uuid,
    pub manager_session_id: Uuid,
    pub scope_version: i64,
    pub work_key: String,
    pub spec_revision: i64,
    pub author_session_id: Uuid,
    pub source_sha: String,
    pub reviewer_session_id: Option<Uuid>,
    pub reviewer_invocation_id: Option<Uuid>,
    pub reviewer_custody_id: Option<Uuid>,
    pub reviewer_custody_generation: Option<u64>,
    pub action_operation_id: Option<Uuid>,
    pub state: String,
    request: ReviewAllocationRequest,
}

impl ReviewAssignment {
    // #9413: the base the reservation pinned; no pin means the rolling note, so allocation reads no repository.
    fn pinned_scope_base(&self) -> rsid_core::review_scope::ReviewScopeBase {
        self.request
            .scope_base
            .clone()
            .unwrap_or(rsid_core::review_scope::ReviewScopeBase::Rolling)
    }
}

// #9413: the base a review of this repository measures against; the project's integration branch is tried first (display-only, no fetch), so call it outside the store lock.
#[must_use]
pub fn review_scope_base_for_repository(
    repository: &std::path::Path,
) -> rsid_core::review_scope::ReviewScopeBase {
    review_scope_base_with_timeout(repository, REVIEW_BASE_GIT_TIMEOUT)
}

const REVIEW_BASE_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn review_scope_base_with_timeout(
    repository: &std::path::Path,
    timeout: std::time::Duration,
) -> rsid_core::review_scope::ReviewScopeBase {
    // #9434: the declared branch reaches the resolver as declared, `rolling` included, so its local ref is read when origin/rolling is absent.
    let declared = crate::sandbox::git_worktree::cached_declared_integration_branch(repository);
    let mut read = |args: &[&str]| {
        review_base_git_line(
            repository,
            args,
            timeout,
            crate::sandbox::git_worktree::git_command(),
        )
    };
    rsid_core::review_scope::resolve_review_scope_base(&mut read, declared.as_deref())
}

// #9434: one read of the review base refs through the store's bounded Git capture, which kills and reaps a read that stalls at the deadline; an overrun counts as "does not resolve".
fn review_base_git_line(
    repository: &std::path::Path,
    args: &[&str],
    timeout: std::time::Duration,
    mut command: std::process::Command,
) -> Option<String> {
    command
        .current_dir(repository)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args);
    let output = crate::sandbox::git_worktree::capture_command_bounded_for(
        command,
        "resolve the review scope base",
        timeout,
    )
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug, Clone)]
pub struct ReviewSubmissionObservation {
    pub assignment_id: Uuid,
    pub reviewer_session_id: Uuid,
    pub reviewer_invocation_id: Uuid,
    pub custody: crate::store::sandbox_custody::PersistedCustody,
    pub source_sha: String,
}

fn parse_uuid(value: String) -> Result<Uuid> {
    Uuid::parse_str(&value).map_err(|_| refused("manager_review_stored_identity"))
}

fn optional_uuid(value: Option<String>) -> Result<Option<Uuid>> {
    value.map(parse_uuid).transpose()
}

fn verdict_name(verdict: ManagerReviewVerdictV1) -> &'static str {
    match verdict {
        ManagerReviewVerdictV1::Accepted => "accepted",
        ManagerReviewVerdictV1::ChangesRequested => "changes_requested",
        ManagerReviewVerdictV1::Blocked => "blocked",
    }
}

fn severity_name(severity: ManagerReviewFindingSeverityV1) -> &'static str {
    match severity {
        ManagerReviewFindingSeverityV1::Info => "info",
        ManagerReviewFindingSeverityV1::Warning => "warning",
        ManagerReviewFindingSeverityV1::Error => "error",
    }
}

fn review_request_fingerprint(request: &AgentSubmitReviewReceiptRequestV1) -> Result<String> {
    let mut findings = request.findings.clone();
    findings.sort_by(|left, right| left.key.cmp(&right.key));
    fingerprint(&json!({"verdict":request.verdict,"findings":findings}))
}

const ALLOCATION_INVALIDATED_PREFIX: &str = "manager_review_allocation_invalidated: ";

enum AllocationInvalidationRecord {
    Work,
    Author,
    Grant,
}

impl AllocationInvalidationRecord {
    fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "manager_review_work_changed" | "manager_v2_work_missing" => Self::Work,
            "manager_review_author_unavailable"
            | "manager_review_author_out_of_scope"
            | "manager_review_source_changed"
            | "manager_review_self_review" => Self::Author,
            "manager_review_scope_changed"
            | "manager_v2_scope_changed"
            | "manager_v2_policy_changed"
            | "manager_v2_capability_denied"
            | "manager_v2_launch_not_granted"
            | MANAGER_LAUNCH_EFFORT_ABOVE_CEILING
            | MANAGER_LAUNCH_EFFORT_UNPINNABLE
            | "manager_v2_creation_limit" => Self::Grant,
            _ => return None,
        })
    }

    fn describe(self, assignment: &ReviewAssignment) -> String {
        match self {
            Self::Work => format!(
                "Work {} at revision {} and commit {}",
                assignment.work_key, assignment.spec_revision, assignment.source_sha
            ),
            Self::Author => format!(
                "author session {} at commit {}",
                assignment.author_session_id, assignment.source_sha
            ),
            Self::Grant => format!(
                "project {} manager grant (owner {}, scope {}, policy {}), reviewer {}",
                assignment.project_id,
                assignment.manager_session_id,
                assignment.scope_version,
                assignment.request.fence.policy_version,
                assignment.request.launch.display(),
            ),
        }
    }
}

fn terminal_allocation_failure(error: &crate::error::DaemonError) -> Option<String> {
    let crate::error::DaemonError::InvalidParam(reason) = error else {
        return None;
    };
    let (code, detail) = reason.split_once(':').unwrap_or((reason, ""));
    // K15A-1: an operation under the allocator's key already exists and
    // was not journaled by the allocator; it is never adopted or linked.
    if code == "manager_review_allocation_conflict" {
        return Some(code.to_owned());
    }
    AllocationInvalidationRecord::from_code(code)?;
    // #9051: failure_code has a 128-character limit; render record identities on read.
    let mut stored = format!("{ALLOCATION_INVALIDATED_PREFIX}{code}");
    if code == "manager_v2_launch_not_granted"
        && detail.contains(&format!("; {PROVIDER_SWITCHED_OFF}: "))
    {
        stored.push_str("; ");
        stored.push_str(PROVIDER_SWITCHED_OFF);
    }
    Some(stored)
}

fn allocation_invalidation_evidence(stored: &str, assignment: &ReviewAssignment) -> Option<String> {
    let reason = stored.strip_prefix(ALLOCATION_INVALIDATED_PREFIX)?;
    let (code, qualifier) = reason.split_once("; ").unwrap_or((reason, ""));
    let record = AllocationInvalidationRecord::from_code(code)?.describe(assignment);
    let mut evidence = format!("{ALLOCATION_INVALIDATED_PREFIX}{code}; {record}");
    if qualifier == PROVIDER_SWITCHED_OFF {
        evidence.push_str("; ");
        evidence.push_str(&provider_launch_switch::refusal(
            assignment.request.launch.provider,
        ));
    }
    Some(evidence)
}

const REVIEW_LAUNCH_QUERY_MAX: usize = 32_768;

/// #8277: the complete reviewer query the allocator launches and the request-time check measures.
fn review_launch_query(
    assignment_id: Uuid,
    source_sha: &str,
    scope_base: &rsid_core::review_scope::ReviewScopeBase,
    work_key: &str,
    spec_revision: i64,
    delta_of: Option<Uuid>,
    finding_keys: &[String],
    caller_query: &str,
) -> String {
    let query = if let Some(prior) = delta_of {
        format!(
            "Finding-focused delta review of prior assignment {prior}. Resolve finding keys: {}. Check the changed source against those findings, then perform every required review check.\n\n{caller_query}",
            finding_keys.join(", "),
        )
    } else {
        caller_query.to_string()
    };
    manager_review_launch_prompt(
        assignment_id,
        source_sha,
        scope_base,
        work_key,
        spec_revision,
        &query,
    )
}

/// #8277: refuse a review request whose complete launch prompt exceeds the create_session limit.
fn review_launch_budget_check(
    work_key: &str,
    spec_revision: i64,
    source_sha: &str,
    scope_base: &rsid_core::review_scope::ReviewScopeBase,
    delta_of: Option<Uuid>,
    finding_keys: &[String],
    caller_query: &str,
) -> Result<()> {
    let launch = review_launch_query(
        Uuid::nil(),
        source_sha,
        scope_base,
        work_key,
        spec_revision,
        delta_of,
        finding_keys,
        caller_query,
    );
    if launch.len() > REVIEW_LAUNCH_QUERY_MAX {
        let over = launch.len() - REVIEW_LAUNCH_QUERY_MAX;
        return Err(refused(&format!(
            "manager_review_query_too_large: the complete reviewer prompt would be {} bytes (limit {REVIEW_LAUNCH_QUERY_MAX}); the fixed review contract takes {} bytes, so shorten the caller query by at least {over} bytes",
            launch.len(),
            launch.len() - caller_query.len(),
        )));
    }
    Ok(())
}

/// The exact lifecycle request the allocator journals for an assignment.
fn review_allocation_request(
    assignment_id: Uuid,
    assignment: &ReviewAssignment,
    fence: &ManagerFenceV2,
    scope_base: &rsid_core::review_scope::ReviewScopeBase,
) -> AgentManagerControlRequestV2 {
    let prompt = review_launch_query(
        assignment_id,
        &assignment.source_sha,
        scope_base,
        &assignment.work_key,
        assignment.spec_revision,
        assignment.request.delta_of,
        &assignment.request.finding_keys,
        &assignment.request.query,
    );
    AgentManagerControlRequestV2 {
        ..AgentManagerControlRequestV2::new(
            fence.clone(),
            format!(
                "{}{assignment_id}",
                super::manager_actions::REVIEW_ALLOCATION_KEY_PREFIX
            ),
            ManagerActionV2::CreateSession {
                build_free: false,
                evidence_only: None,
                issue: None,
                parent_id: assignment.epic_id,
                kind: SessionKind::Research,
                query: prompt,
                launch: assignment.request.launch.clone(),
                sandbox_source: None,
                required_mcp_connectors: None,
            },
        )
    }
}

/// Review-terminal notice projection: project, Epic, work key, spec revision,
/// source, state, failure code, reviewer, receipt, verdict, finding counts, topology-owned.
type ReviewNoticeRow = (
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    bool,
);

/// Reviewer closeout budget stated in the launch prompt (#575 R1).
///
/// These are review-design constants, deliberately independent of the
/// model-control per-invocation accounting reservation (`reserved_wall_time_ms`),
/// which is an admission estimate and not a review duration. They are sized for
/// healthy Tier-2 reviews (20-45 minutes; builds alone take minutes) and are a
/// closeout rule, not a race: they are stated to the reviewer, not enforced.
/// #575 R2 will let the manager's `request_review` declare these per review.
const REVIEW_TARGET_MINUTES: u32 = 30;
/// Hard closeout deadline: submit a receipt (`blocked` if unresolved) by then.
const REVIEW_CLOSEOUT_DEADLINE_MINUTES: u32 = 60;
/// Longest a foreground test run may wait for a build slot before the reviewer
/// stops waiting and reports the admission delay as `infra_*` (#2271). Well
/// under the target so the other required checks still close out.
const REVIEW_SLOT_WAIT_MINUTES: u32 = 10;
/// Tool-call budget stated to the reviewer.
const REVIEW_TOOL_CALL_BUDGET: u32 = 150;

/// Build the reviewer launch prompt: the fixed identity line, then a bounded
/// review contract, then the caller's free-form query. The contract comes first
/// so an unbounded query cannot displace the receipt obligation (#568/#575).
fn manager_review_launch_prompt(
    assignment_id: Uuid,
    source_sha: &str,
    scope_base: &rsid_core::review_scope::ReviewScopeBase,
    work_key: &str,
    spec_revision: i64,
    query: &str,
) -> String {
    let scope = rsid_core::review_scope::review_scope_note_for(source_sha, scope_base);
    // #9413: an explicit base has no scoped-test plan and no origin/rolling, so the checks that name either carry a stated exception; the rolling prompt stays byte-identical.
    let (no_plan, baseline_base) = match scope_base {
        rsid_core::review_scope::ReviewScopeBase::Rolling => (String::new(), String::new()),
        rsid_core::review_scope::ReviewScopeBase::Explicit { oid, .. } => (
            " Exception (#9413): this repository has no scoped-test plan (the scoped-test script is not available), so do not run `scripts/scoped-test` or its `--dry-run`, and never end `blocked` because it is missing; the fixed minimum's test step is then `not available` (never `failed`): run only the repository's own declared test command if the caller request names one, otherwise say in the receipt that no test evidence was available.".to_string(),
            format!(" With the base above the baseline is {oid} (the pinned base commit) when the caller request names no deployed sha; either way the receipt must state the selected base and its OID and that no scoped-test plan was available, and no `git rev-parse origin/rolling` is run."),
        ),
    };
    format!(
        "DB-native independent review assignment {assignment_id}. Review exact source {source_sha} for manager work `{work_key}` revision {spec_revision}. Do not create or commit review artifacts. Submit exactly one immutable receipt with AgentSubmitReviewReceipt (or rsi_control_submit_review_receipt) for assignment_id {assignment_id} during this model invocation.\n\n\
Review contract (it precedes the caller request below; the budget bounds optional exploration only, never required checks):\n\
1. Required checks first: the fixed minimum (review exact source {source_sha} and its diff, run the focused tests of the touched modules, and run the gates the change is subject to) plus every check the caller request below requires. A docs-only diff (it touches no `.rs`, `Cargo.toml`, `Cargo.lock`, `build.rs`, `rust-toolchain.toml`, `package.json` or package lockfile path) has no cargo tests to run: its required checks are the static gates it is subject to, and a cargo test never makes it `blocked`. Do all required checks before any optional exploration.\n\
   Review diff: {scope} Never take a merge-base SHA from the caller request as the diff base: `git merge-base origin/rolling {source_sha}` can report several bases, and a base older than an already-landed parent source mixes that source's code into the diff (#2240). If the caller's diff lists files the Issue does not touch, compare it with this diff before charging them to the source.\n\
   Find the touched-module tests with `scripts/scoped-test --base <parent of {source_sha}> --dry-run` (it prints the derived plan; the merge queue derives the landing filters itself) and run them in the foreground with exact `cargo test` names or `scripts/scoped-test`. Exception: when the caller request below carries a `Test evidence:` policy (every topology review does), that policy replaces running the tests: the verified author and merge-queue gate receipts it names are the test evidence, so do not re-run those tests, do not run `scripts/scoped-test` (the `--dry-run` plan included), and treat the fixed minimum's test step as met by those receipts (read the receipt and the touched-module test list it records; the policy also says how to report a check that cannot run).{no_plan}\n\
   Build-slot wait (#2271): a foreground test run queues for a build slot first (`scripts/scoped-test` logs `slot-wait`; `cargo-slot` holds it). A wait over {REVIEW_SLOT_WAIT_MINUTES} minutes is an admission delay, not a test result and not a code finding. Start the run early, and when the wait passes {REVIEW_SLOT_WAIT_MINUTES} minutes stop only your own run and do not queue it again: do the other required checks, then submit verdict `blocked` with a blocking finding whose key starts with `infra_` (for example `infra_tests_unavailable`) stating the minutes waited and the tests that did not run, so the delay is reported apart from any code problem and the closeout deadline below is still met.\n\
   Your sandbox is pinned to reviewed source {source_sha}; an exact-name test job runs that source tree. Make no changes or commits.\n\
   Copy the source SHA exactly from this prompt (all 40 characters). If `git cat-file -e {source_sha}` says the object is missing, compare the SHA you typed with this prompt character by character, and check the checkout's pinned review ref, before you submit `blocked`: the receipt is immutable and a misread digit settles a healthy review as unsettled.\n\
2. Closeout budget: target {REVIEW_TARGET_MINUTES} minutes and at most {REVIEW_TOOL_CALL_BUDGET} tool calls; closeout deadline {REVIEW_CLOSEOUT_DEADLINE_MINUTES} minutes elapsed. This is a closeout rule, not a race: when you reach the target, stop optional work and submit; if required checks remain at the deadline, apply clause 5.\n\
3. Receipt first: submit your receipt as soon as all required checks (fixed minimum and caller-required) are done. Optional exploration only after the receipt is submitted, and keep it brief.\n\
4. Never run destructive cleanup (rm -rf, rm -f, git clean, forced worktree removal); the exec policy refuses it. Use cargo clean for build directories and leave scratch files in place.\n\
5. At the closeout deadline, at tool-call budget exhaustion, or on any blocker, submit verdict `blocked` listing completed checks, unchecked required checks (including caller-required ones), and the reason. Never end this invocation without a receipt.\n\
6. Verdict bar (#4949): classify every finding. A BLOCKER (`blocking: true`) is only a regression versus the currently deployed binary (behaviour that worked there and no longer does), data loss, or a security hole. Name the concrete harm. A FOLLOW-UP (`blocking: false`, severity `info` or `warning`) is any other imperfection, including one the change does not make worse than that baseline: report it in the receipt, where the review's owner files it, and it never gates. Submit `changes_requested` only when at least one finding is a BLOCKER; with only FOLLOW-UPs (or none) submit `accepted`. Use at most two review rounds; after the second, the manager decides how to resolve remaining blockers. Judge the change against the stated invariant and the baseline; do not re-derive the whole design or hold the change to a standard the deployed binary does not meet.\n\
   Baseline (required on every receipt except `blocked`): include one finding with key `baseline`, severity `info`, `blocking: false` and summary `baseline: <40-character sha>`, the deployed binary's sha when the caller request names it, else `git rev-parse origin/rolling`. It records what you compared against; it is bookkeeping, not a defect, so nobody files it.{baseline_base}\n\
   Re-review: when the caller request names an earlier review of this change (a repaired change), review only the repair delta (the diff from the earlier reviewed commit to this source) plus whether each prior finding is fixed. A new problem outside that delta, or one the repair did not make worse, is a FOLLOW-UP; do not reopen the rest of the subsystem.\n\
   Command-string guards (#7690): the kill guard and the credential guards (`kill_guard.rs`, `credential*_guard.rs`) cover plain and accidental commands; filesystem isolation (`worker_fs_isolation`), not shell parsing, is the security boundary. For a change to them, check regressions and plain forms only. A construction written to get past them (a command or file name assembled by concatenation, substitution or glob, a quoted redirection operator, escaped nested substitution, encoded program text, another shell's grammar) is not a security hole and not a finding of either tier, even when the baseline refuses it: leave it out of the receipt and file no Issue. A plain command the change newly allows or newly refuses (`cat ~/.npmrc`, grep or rg over a credential file, a diff or log of a tracked one, a `bash` heredoc script), or output that newly leaks a value, is judged by the bar above; a plain form the baseline already misses is a FOLLOW-UP.\n\n\
Caller request:\n{query}"
    )
}

/// #6140: the reviewer's bound invocation is its live turn: it is still the
/// live session's current invocation and either it is running, or it is a
/// completed Harness launch root with a daemon-admitted `session.harness.turn`
/// child in the same session. #6152: a Harness root whose first model request
/// failed is also the live turn once the loop retried that request inside the
/// turn: an admitted `session.harness.turn` child of the root in the same
/// session that is a retry of the root (`retry_of_invocation_id=root.id`). A
/// failed root with no such retry is a turn that ended.
/// #9289: a Local root admits its in-turn children as `session.openai_compatible.turn`, so the completed arm admits either purpose.
const MANAGER_REVIEW_BOUND_INVOCATION_LIVE_SQL: &str = "SELECT EXISTS(SELECT 1 FROM sessions s
      JOIN model_invocations root ON root.id=s.model_invocation_id AND root.session_id=s.id
     WHERE s.id=?1 AND s.model_invocation_id=?2
       AND s.status IN ('Starting','Running')
       AND root.admission_status='admitted'
       AND (root.status='running'
            OR (root.status='completed'
                AND EXISTS(SELECT 1 FROM model_invocations turn
                            WHERE turn.parent_invocation_id=root.id
                              AND turn.session_id=s.id
                              AND turn.purpose IN ('session.harness.turn','session.openai_compatible.turn')
                              AND turn.admission_status='admitted'))
            OR (root.status='failed'
                AND EXISTS(SELECT 1 FROM model_invocations retry
                            WHERE retry.parent_invocation_id=root.id
                              AND retry.retry_of_invocation_id=root.id
                              AND retry.session_id=s.id
                              AND retry.purpose IN ('session.harness.turn','session.openai_compatible.turn')
                              AND retry.admission_status='admitted'))))";

/// Hub #6143: the continuation proof of a `resume_lead` root. With
/// `require_live_turn` (?4) the new root must be the reviewer's live turn:
/// `running`, or `completed` with an admitted `session.harness.turn` child of
/// it in the same session (a Harness reviewer's resumed root settles after its
/// first model request, like the launch root of #6140). The `completed` arm is
/// the same text as the forward trigger's, so the two cannot drift
/// (`rebind_live_turn_clause_is_one_text_in_all_four_definitions_6143`).
/// #9289: the `completed` arm admits the `session.openai_compatible.turn` purpose too.
const MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL: &str = "SELECT EXISTS(SELECT 1 FROM model_invocations m
              JOIN harness_manager_v2_operations action
                ON m.dedup_key='manager.action:'||action.id
             WHERE m.id=?1 AND m.session_id=?2 AND m.project_id=?3
               AND m.purpose='session.continue.resume'
               AND m.trigger_source='continue_session'
               AND (?4=0 OR m.status='running'
                    OR (m.status='completed'
                        AND EXISTS(SELECT 1 FROM model_invocations turn
                          WHERE turn.parent_invocation_id=m.id
                            AND turn.session_id=m.session_id
                            AND turn.purpose IN ('session.harness.turn','session.openai_compatible.turn')
                            AND turn.admission_status='admitted')))
               AND m.admission_status='admitted'
               AND (?5 IS NULL OR m.parent_invocation_id=?5)
               AND action.target_session_id=m.session_id
               AND action.project_id=m.project_id
               AND action.kind='lifecycle_action'
               AND action.state IN ('running','succeeded')
               AND json_extract(action.payload_json,'$.request.operation.action')='resume_lead')";

/// Hub #6143: the continuation proof of a graceful-restart root; `?7` is
/// `require_live_turn`, widened exactly like [`MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL`].
/// #9289: a multi-call provider is Harness, Local, OpenRouter or Bedrock; a `completed` previous root proves a live turn only for one of them or with an admitted `session.harness.turn` child of its own.
/// #9289: a `failed` or `cancelled` previous root proves one only through a recognized interruption `error_class`, and an admitted in-turn retry of itself (`retry_of_invocation_id=previous.id`) qualifies a `failed` root only, never a cancelled one.
/// #9289: the completed continuation root's child may carry either turn purpose.
const MANAGER_REVIEW_RESTART_ROOT_SQL: &str = "SELECT EXISTS(SELECT 1 FROM model_invocations m
              JOIN sessions reviewer ON reviewer.id=m.session_id
              JOIN daemon_restart_intents intent
                ON m.dedup_key='daemon.restart:'||intent.id
              JOIN model_invocations previous ON previous.id=intent.invocation_id
             WHERE m.id=?1 AND m.session_id=?2 AND m.project_id=?3
               AND m.purpose='session.continue.resume'
               AND m.trigger_source='daemon_restart'
               AND (?7=0 OR m.status='running'
                    OR (m.status='completed'
                        AND EXISTS(SELECT 1 FROM model_invocations turn
                          WHERE turn.parent_invocation_id=m.id
                            AND turn.session_id=m.session_id
                            AND turn.purpose IN ('session.harness.turn','session.openai_compatible.turn')
                            AND turn.admission_status='admitted')))
               AND m.admission_status='admitted'
               AND intent.session_id=m.session_id
               AND (?4 IS NULL OR intent.invocation_id=?4)
               AND intent.custody_id=?5
               AND intent.custody_generation=?6
               AND m.parent_invocation_id=intent.invocation_id
               AND intent.continuation_invocation_id=m.id
               AND intent.state='delivered'
               AND intent.outcome IN ('shutdown_cancelled','restart_reconciled_interrupted')
               AND previous.session_id=m.session_id
               AND ((previous.status='completed'
                     AND (reviewer.provider IN ('Harness','Local','OpenRouter','Bedrock')
                          OR EXISTS(SELECT 1 FROM model_invocations prev_turn
                            WHERE prev_turn.parent_invocation_id=previous.id
                              AND prev_turn.session_id=m.session_id
                              AND prev_turn.purpose='session.harness.turn'
                              AND prev_turn.admission_status='admitted')))
                    OR (previous.status IN ('failed','cancelled')
                        AND (previous.error_class IN (
                            'restart_reconciled_interrupted','cancelled','operator_cancelled',
                            'stop_all','interrupted','user_cancelled',
                            'cancelled_after_restart','restart_reconciled_cancel')
                          OR (previous.status='failed' AND EXISTS(SELECT 1 FROM model_invocations retry
                            WHERE retry.parent_invocation_id=previous.id
                              AND retry.retry_of_invocation_id=previous.id
                              AND retry.session_id=m.session_id
                              AND retry.purpose IN ('session.harness.turn','session.openai_compatible.turn')
                              AND retry.admission_status='admitted'))))))";

/// #8816: the codes of `receipt_missing_failure_code` keep the `manager_review_receipt_missing` prefix; `PROVIDER_CONFIG_REFUSED` does not.
/// Returns `None` while neither the invocation nor the session is terminal.
fn receipt_missing_failure_code(
    invocation_status: &str,
    invocation_error_class: Option<&str>,
    session_status: SessionStatus,
) -> Option<&'static str> {
    const INTERRUPTED: &str = "manager_review_receipt_missing_interrupted";
    const PROVIDER_FAILED: &str = "manager_review_receipt_missing_provider_failed";
    const BUDGET_EXCEEDED: &str = "manager_review_receipt_missing_budget_exceeded";
    const FINAL: &str = "manager_review_receipt_missing_final_without_receipt";
    match invocation_status {
        "cancelled" => return Some(INTERRUPTED),
        "failed" => {
            return Some(match invocation_error_class {
                Some(class)
                    if super::model_control::is_cancellation_terminal_error(Some(class)) =>
                {
                    INTERRUPTED
                }
                Some(class) if class.starts_with("over_budget") => BUDGET_EXCEEDED,
                _ => PROVIDER_FAILED,
            });
        }
        "completed" => return Some(FINAL),
        _ => {}
    }
    match session_status {
        SessionStatus::Interrupted => Some(INTERRUPTED),
        SessionStatus::Failed => Some(PROVIDER_FAILED),
        SessionStatus::Completed => Some(FINAL),
        _ => None,
    }
}

/// #878: a reviewer session the daemon itself stopped at a dispatch authority
/// checkpoint (stop reason `daemon_dispatch_failure:<class>`, #6084).
const RECEIPT_MISSING_DAEMON_DISPATCH_FAILURE: &str =
    "manager_review_receipt_missing_daemon_dispatch_failure";

/// #8786: the provider refused the reviewer's launch configuration; a relaunch is refused the same way, so it is not infrastructure.
const PROVIDER_CONFIG_REFUSED: &str = "manager_review_provider_config_refused";

/// The review-end code of a reviewer without a receipt. A terminal session
/// whose stop reason is a daemon dispatch failure is review infrastructure
/// whatever the invocation says: a Harness root settles `completed` after its
/// first model request (#6140), so the daemon's stop later in that turn would
/// otherwise read as a final turn without a receipt and blame the reviewer.
fn review_end_failure_code(
    invocation_status: &str,
    invocation_error_class: Option<&str>,
    session_status: SessionStatus,
    session_stop_reason: Option<&str>,
) -> Option<&'static str> {
    let session_terminal = matches!(
        session_status,
        SessionStatus::Completed | SessionStatus::Failed | SessionStatus::Interrupted
    );
    let daemon_dispatch_stop = session_stop_reason.is_some_and(|reason| {
        reason.starts_with(rsi_common::harness_manager_v2::DAEMON_DISPATCH_FAILURE_STOP_PREFIX)
    });
    if session_terminal && daemon_dispatch_stop {
        return Some(RECEIPT_MISSING_DAEMON_DISPATCH_FAILURE);
    }
    if session_terminal
        && session_stop_reason
            == Some(
                crate::store_support::provider_defaults::AGY_INVALID_MODEL_SELECTION_STOP_REASON,
            )
    {
        return Some(PROVIDER_CONFIG_REFUSED);
    }
    // #9119: a Failed session that stopped on a provider error ended on the provider, whatever its completed root says.
    if invocation_status == "completed"
        && session_status == SessionStatus::Failed
        && session_stop_reason.is_some_and(provider_outage_stop)
    {
        return Some("manager_review_receipt_missing_provider_failed");
    }
    receipt_missing_failure_code(invocation_status, invocation_error_class, session_status)
}

// #9119: every reviewer provider of the review ended on a provider error and no granted, independent reviewer of another provider remains.
const REVIEW_PROVIDER_OUTAGE_CODE: &str = "manager_review_provider_outage";
const REVIEW_PROVIDER_OUTAGE_REASON: &str = "provider_outage";

fn provider_outage_stop(reason: &str) -> bool {
    reason.starts_with("provider_error:")
        && crate::store_support::provider_defaults::model_unavailable_stop_reason_model(reason)
            .is_none()
}

fn review_provider_key(provider: rsi_common::types::SessionProvider) -> String {
    format!("{provider:?}").replace("CodexAppServer", "Codex")
}

fn is_infra_review_end(code: &str) -> bool {
    matches!(
        code,
        "manager_review_receipt_missing_interrupted"
            | "manager_review_receipt_missing_provider_failed"
            | RECEIPT_MISSING_DAEMON_DISPATCH_FAILURE
            | "manager_review_allocation_failed"
            | "manager_review_custody_unavailable"
    )
}

/// One stored assignment row of a (work, revision), as the round budget reads it.
struct ReviewAttemptRow {
    assignment_id: Uuid,
    state: String,
    launched: bool,
    superseded_by: Option<Uuid>,
    created_at: String,
    terminal_at: Option<String>,
    has_receipt: bool,
    request: ReviewAllocationRequest,
}

/// #599 A1: group rows into attempt chains (an original request plus its
/// infra-retry successors) and return the chains that spend review budget, in
/// request order. `pending_supersede` is the current same-SHA row that the
/// request being evaluated would supersede.
///
/// A chain counts when any row has a receipt, when its end is still in
/// flight, or when it launched a reviewer and was then superseded, while in
/// flight, by a new request. Chains that ended failed (or cancelled) without a
/// receipt and chains superseded before any launch are exempt.
fn counted_review_attempts(
    rows: &[ReviewAttemptRow],
    pending_supersede: Option<Uuid>,
) -> Vec<Vec<&ReviewAttemptRow>> {
    let by_id: std::collections::HashMap<Uuid, &ReviewAttemptRow> =
        rows.iter().map(|row| (row.assignment_id, row)).collect();
    let mut counted = Vec::new();
    for root in rows
        .iter()
        .filter(|row| row.request.infra_retry_of.is_none())
    {
        let mut chain = vec![root];
        let mut end = root;
        for _ in 0..rows.len() {
            let Some(next) = end.superseded_by.and_then(|id| by_id.get(&id).copied()) else {
                break;
            };
            if next.request.infra_retry_of != Some(end.assignment_id) {
                break;
            }
            chain.push(next);
            end = next;
        }
        let launched = chain.iter().any(|row| row.launched);
        let in_flight = matches!(end.state.as_str(), "reserved" | "allocating" | "active");
        // A terminal void releases its attempt, even if a receipt remains for
        // audit. A live infra-retry successor still spends the chain's round.
        // `cancelled` is the persisted v121 spelling; `voided` is reserved for
        // a future lifecycle.
        let spends = if matches!(end.state.as_str(), "cancelled" | "voided") {
            false
        } else if chain.iter().any(|row| row.has_receipt) {
            true
        } else if pending_supersede == Some(end.assignment_id) {
            in_flight && launched
        } else if in_flight {
            true
        } else if end.state == "superseded" {
            // A supersession stamps `terminal_at` with the successor's
            // `created_at`; an earlier stamp means the row had already ended
            // (failed or cancelled) before it was re-requested. An unreadable
            // successor fails closed as spent.
            end.superseded_by
                .and_then(|id| by_id.get(&id))
                .is_none_or(|successor| {
                    launched
                        && end
                            .terminal_at
                            .as_deref()
                            .is_none_or(|ended| ended >= successor.created_at.as_str())
                })
        } else {
            false
        };
        if spends {
            counted.push(chain);
        }
    }
    counted
}

impl Store {
    /// Load at most `REVIEW_ROUND_WINDOW_ROWS` rows of one (work, revision):
    /// every assignment the limit counts and every capacity-refused one.
    fn review_attempt_rows(
        &self,
        project_id: Uuid,
        epic_id: Uuid,
        work_key: &str,
        spec_revision: i64,
    ) -> Result<Vec<ReviewAttemptRow>> {
        let mut statement = self.conn.prepare(
            "SELECT a.assignment_id,a.state,a.reviewer_session_id IS NOT NULL,
                    a.superseded_by_assignment_id,a.created_at,a.terminal_at,
                    EXISTS(SELECT 1 FROM manager_review_receipts r
                            WHERE r.assignment_id=a.assignment_id),
                    a.request_json
               FROM manager_review_assignments a
              WHERE a.project_id=?1 AND a.epic_id=?2 AND a.work_key=?3 AND a.spec_revision=?4
              ORDER BY a.created_at,a.assignment_id LIMIT ?5",
        )?;
        let raw = statement
            .query_map(
                params![
                    project_id.to_string(),
                    epic_id.to_string(),
                    work_key,
                    spec_revision,
                    REVIEW_ROUND_WINDOW_ROWS
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, bool>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.into_iter()
            .map(
                |(id, state, launched, superseded_by, created_at, terminal_at, receipt, json)| {
                    // #2570: a receipt that only reports an unavailable check
                    // is no review of the code and spends no round.
                    let receipt = receipt && self.review_has_substantive_receipt(&id)?;
                    Ok(ReviewAttemptRow {
                        assignment_id: parse_uuid(id)?,
                        state,
                        launched,
                        superseded_by: optional_uuid(superseded_by)?,
                        created_at,
                        terminal_at,
                        has_receipt: receipt,
                        request: serde_json::from_str(&json)
                            .map_err(|_| refused("manager_review_stored_request"))?,
                    })
                },
            )
            .collect()
    }

    /// Whether `assignment_id` has a receipt that is a verdict on the code: any
    /// receipt but a non-accepting one whose only blocking findings report an
    /// infrastructure outcome (#2570).
    fn review_has_substantive_receipt(&self, assignment_id: &str) -> Result<bool> {
        let mut receipts = self.conn.prepare(
            "SELECT receipt_id,verdict FROM manager_review_receipts WHERE assignment_id=?1",
        )?;
        let receipts = receipts
            .query_map([assignment_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut findings = self.conn.prepare(
            "SELECT finding_key,blocking FROM manager_review_findings WHERE receipt_id=?1",
        )?;
        // #2809: a `blocked` receipt from a reviewer a hub deploy cut off is
        // the closeout of an interrupted turn, not a verdict on the code.
        let interrupted = self.review_reviewer_deploy_interrupted(assignment_id)?;
        for (receipt_id, verdict) in receipts {
            if interrupted && verdict == "blocked" {
                continue;
            }
            let keys = findings
                .query_map([receipt_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // An acceptance with nothing blocking is a verdict on the code.
            if verdict == "accepted" && keys.iter().all(|(_, blocking)| !blocking) {
                return Ok(true);
            }
            if !rsi_common::harness_manager_v2::review_receipt_is_infrastructure_only(
                keys.iter().map(|(key, blocking)| (key.as_str(), *blocking)),
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// #2809: whether the reviewer session of `assignment_id` is one a hub
    /// deploy recorded as interrupted mid-turn (`interrupt_workers`,
    /// `agent_deploys.interrupted_sessions`). False for an assignment with no
    /// reviewer session.
    pub(crate) fn review_reviewer_deploy_interrupted(&self, assignment_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM manager_review_assignments a
                  JOIN agent_deploys d ON d.interrupted_sessions IS NOT NULL
                  JOIN json_each(d.interrupted_sessions) j ON j.value=a.reviewer_session_id
                 WHERE a.assignment_id=?1)",
            [assignment_id],
            |row| row.get(0),
        )?)
    }

    /// #599 A1: the manager may supersede any row; anyone else only rows its
    /// own rotation lineage requested.
    fn require_review_supersede_owner(
        &self,
        config: &HarnessManagerConfigV1,
        caller: Uuid,
        requester: Uuid,
    ) -> Result<()> {
        if config.current_session_id == Some(caller) || requester == caller {
            return Ok(());
        }
        match self.manager_lineage_tip(requester) {
            Ok(tip) if tip == caller => Ok(()),
            _ => Err(refused("manager_review_manager_owned")),
        }
    }

    /// The family and (#6284) model identity a session ran: its recorded
    /// model, else the newest model invocation's.
    fn recorded_reviewer(&self, session_id: Uuid) -> Result<ReviewLaunchIdentity> {
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| refused("manager_review_author_unavailable"))?;
        let model = if session
            .model
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty())
        {
            session.model
        } else {
            self.conn
                .query_row(
                    "SELECT model FROM model_invocations
                      WHERE session_id=?1 AND model IS NOT NULL AND trim(model)<>''
                      ORDER BY created_at DESC,id DESC LIMIT 1",
                    [session_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?
        };
        Ok(ReviewLaunchIdentity::of(session.provider, model.as_deref()))
    }

    pub(crate) fn manager_review_requested_by_topology(&self, operation: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments
              WHERE action_operation_id=?1
                AND json_extract(request_json,'$.topology_attempt_id') IS NOT NULL)",
            [operation.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Only the action journaled for a live DB review assignment may collect
    /// evidence while an operator acceptance decision is pending.
    pub fn manager_review_evidence_action(
        &self,
        action: &ManagerActionOperationV2,
    ) -> Result<bool> {
        let (
            ManagerActionV2::CreateSession {
                parent_id,
                kind: SessionKind::Research,
                ..
            },
            Some(reviewer),
            Some(source),
        ) = (
            &action.context.request.operation,
            action.context.target_session_id,
            action.context.source.as_ref(),
        )
        else {
            return Ok(false);
        };
        let assignment: Option<(String, i64, String, String)> = self
            .conn
            .query_row(
                "SELECT work_key,spec_revision,source_sha,author_session_id
               FROM manager_review_assignments
              WHERE action_operation_id=?1 AND project_id=?2 AND epic_id=?3
                AND reviewer_session_id=?4 AND state IN ('allocating','active')",
                params![
                    action.receipt.operation_id.to_string(),
                    action.project_id.to_string(),
                    parent_id.to_string(),
                    reviewer.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((key, revision, sha, author)) = assignment else {
            return Ok(false);
        };
        if source.commit != sha {
            return Ok(false);
        }
        let config = self
            .get_harness_manager(action.project_id)?
            .ok_or_else(|| refused("manager_review_scope_changed"))?;
        if source.session_id.to_string() != author
            && !self
                .manager_review_source_is_rotation_holder(&config, *parent_id, &author, source)?
            && !self.manager_review_execution_source_matches(&config, *parent_id, action, source)?
        {
            return Ok(false);
        }
        let (_, work) = self.manager_v2_work(&config, &key)?;
        Ok(work.epic_id == *parent_id
            && work.spec_revision == revision
            && work.source_commit.as_deref() == Some(&sha))
    }

    fn manager_review_execution_source_matches(
        &self,
        config: &HarnessManagerConfigV1,
        epic: Uuid,
        action: &ManagerActionOperationV2,
        source: &super::manager_actions::ManagerActionSourceV2,
    ) -> Result<bool> {
        let mut statement = self.conn.prepare(
                "SELECT p.session_id FROM manager_review_assignments m
               JOIN topology_node_attempts r ON r.id=json_extract(m.request_json,'$.topology_attempt_id')
               JOIN topology_node_attempts p ON p.execution_id=r.execution_id
              WHERE m.action_operation_id=?1 AND p.node_kind='session' AND p.result_commit=?2 AND p.session_id IS NOT NULL",
        )?;
        let producers = statement.query_map(
            params![action.receipt.operation_id.to_string(), source.commit],
            |row| row.get::<_, String>(0),
        )?;
        for producer in producers {
            let producer = producer?;
            if producer == source.session_id.to_string()
                || self.manager_review_source_is_rotation_holder(config, epic, &producer, source)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// #599 S1: allocation forks a DB review from the author's verified
    /// rotation tip when the author no longer holds its custody. The action
    /// source may name that tip only while it is still the exact holder the
    /// resolver proves (same custody root, unbroken transfer chain, same
    /// Epic) at the same sandbox root and custody generation; never any other
    /// session.
    fn manager_review_source_is_rotation_holder(
        &self,
        config: &HarnessManagerConfigV1,
        _epic: Uuid,
        author: &str,
        source: &super::manager_actions::ManagerActionSourceV2,
    ) -> Result<bool> {
        let Ok(author) = Uuid::parse_str(author) else {
            return Ok(false);
        };
        let Some(author) = self.get_session(author)? else {
            return Ok(false);
        };
        let Ok(holder) = self.manager_review_source_holder(config, &author) else {
            return Ok(false);
        };
        // Callers reach here only when the source is not the author, so a
        // holder equal to the author can never match.
        let forked_from = source.session_id;
        Ok(holder.id == forked_from
            && holder.sandbox_root == source.sandbox_root
            && self.manager_action_custody_generation(holder.id)? == source.custody_generation)
    }

    pub fn manager_review_enrolled(
        &self,
        config: &HarnessManagerConfigV1,
        work: &WorkRecord,
        source_sha: &str,
    ) -> Result<bool> {
        // #2939: any assignment, current or superseded. The table's CHECK makes
        // `superseded_by_assignment_id IS NULL` and `state='superseded'` an exact
        // partition, so each half is an index search (the current one through
        // the partial `one_current` index) instead of a table scan per work row.
        Ok(self.conn.prepare_cached(REVIEW_ENROLLED_SQL)?.query_row(
            params![
                config.project_id.to_string(),
                work.epic_id.to_string(),
                work.key,
                work.spec_revision,
                source_sha
            ],
            |row| row.get(0),
        )?)
    }

    fn manager_review_assignment(&self, assignment_id: Uuid) -> Result<ReviewAssignment> {
        let row: Option<(
            String,
            String,
            String,
            i64,
            String,
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
            String,
            i64,
            String,
        )> = self
            .conn
            .query_row(
                "SELECT project_id,epic_id,manager_session_id,scope_version,work_key,
                        spec_revision,author_session_id,source_sha,reviewer_session_id,
                        reviewer_invocation_id,reviewer_custody_id,
                        reviewer_custody_generation,action_operation_id,state,row_version,
                        request_json
                   FROM manager_review_assignments WHERE assignment_id=?1",
                [assignment_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                        row.get(13)?,
                        row.get(14)?,
                        row.get(15)?,
                    ))
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Err(refused("manager_review_assignment_missing"));
        };
        Ok(ReviewAssignment {
            assignment_id,
            project_id: parse_uuid(row.0)?,
            epic_id: parse_uuid(row.1)?,
            manager_session_id: parse_uuid(row.2)?,
            scope_version: row.3,
            work_key: row.4,
            spec_revision: row.5,
            author_session_id: parse_uuid(row.6)?,
            source_sha: row.7,
            reviewer_session_id: optional_uuid(row.8)?,
            reviewer_invocation_id: optional_uuid(row.9)?,
            reviewer_custody_id: optional_uuid(row.10)?,
            reviewer_custody_generation: row.11.map(|value| value as u64),
            action_operation_id: optional_uuid(row.12)?,
            state: row.13,
            request: serde_json::from_str(&row.15)
                .map_err(|_| refused("manager_review_stored_request"))?,
        })
    }

    // #9153: daemon-created replacement reviews survive a manager seat change when the new seat keeps the project and grant.
    fn resolve_manager_review_authority(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<(HarnessManagerConfigV1, HarnessManagerPolicyConfigV2)> {
        let mut config = self
            .get_harness_manager(assignment.project_id)?
            .ok_or_else(|| refused("manager_review_scope_changed"))?;
        let same_seat = config.manager_session_id == assignment.manager_session_id
            && config.row_version == assignment.scope_version;
        if same_seat {
            let policy = self
                .get_harness_manager_policy(assignment.project_id)?
                .filter(|policy| {
                    !policy.revoked
                        && policy.manager_session_id == config.manager_session_id
                        && policy.scope_version == config.row_version
                        && policy.row_version == assignment.request.fence.policy_version
                })
                .ok_or_else(|| refused("manager_v2_policy_changed"))?;
            debug_assert_eq!(policy.scope_version, assignment.request.fence.scope_version);
            return Ok((config, policy));
        }
        if assignment.request.infra_retry_of.is_none() {
            return Err(refused("manager_review_scope_changed"));
        }
        let policy = self
            .get_harness_manager_policy(assignment.project_id)?
            .filter(|policy| {
                !policy.revoked
                    && policy.manager_session_id == config.manager_session_id
                    && policy.scope_version == config.row_version
            })
            .ok_or_else(|| refused("manager_v2_policy_changed"))?;
        if !policy
            .policy
            .capabilities
            .contains(&ManagerCapabilityV2::WorkPlan)
            || !policy
                .policy
                .capabilities
                .contains(&ManagerCapabilityV2::SessionCreate)
        {
            return Err(refused("manager_v2_capability_denied"));
        }
        config.epic_ids = self.manager_direct_epics(&config, config.manager_session_id)?;
        config.selected_epic_ids = Some(config.epic_ids.clone());
        if !config.epic_ids.contains(&assignment.epic_id) {
            return Err(refused("manager_review_scope_changed"));
        }
        self.manager_launch_policy_gate(
            &config,
            &policy.policy.allowed_launches,
            policy.policy.max_effort.as_deref(),
            &assignment.request.launch,
        )?;
        Ok((config, policy))
    }

    fn require_current_manager_review_authority(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<()> {
        self.resolve_manager_review_authority(assignment)?;
        Ok(())
    }

    // #9153: re-prove a queued or active replacement review's launch action under the project's new manager seat.
    pub(super) fn manager_replacement_review_action_authority(
        &self,
        op: &ManagerActionOperationV2,
    ) -> Result<Option<ManagerAuthorityV2>> {
        let ManagerActionV2::CreateSession {
            parent_id,
            kind: SessionKind::Research,
            ..
        } = &op.context.request.operation
        else {
            return Ok(None);
        };
        let assignment_id: Option<String> = self
            .conn
            .query_row(
                "SELECT assignment_id FROM manager_review_assignments
                  WHERE action_operation_id=?1 AND project_id=?2
                    AND state IN ('allocating','active')",
                params![
                    op.receipt.operation_id.to_string(),
                    op.project_id.to_string()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(assignment_id) = assignment_id else {
            return Ok(None);
        };
        let assignment = self.manager_review_assignment(parse_uuid(assignment_id)?)?;
        if assignment.request.infra_retry_of.is_none()
            || *parent_id != assignment.epic_id
            || op.context.target_session_id != assignment.reviewer_session_id
        {
            return Ok(None);
        }
        let (config, grant) = self.resolve_manager_review_authority(&assignment)?;
        let fence = ManagerFenceV2 {
            scope_version: config.row_version,
            policy_version: grant.row_version,
        };
        let capability = Some(op.context.request.operation.capability());
        let authority = match op.context.origin {
            ManagerActionOriginV2::Agent { .. } => {
                let caller = config
                    .current_session_id
                    .ok_or_else(|| refused("manager_review_manager_unavailable"))?;
                self.manager_v2_authorize_in(
                    caller,
                    op.context.request.project_id,
                    &fence,
                    capability,
                )?
            }
            ManagerActionOriginV2::Project { project_id } => {
                if project_id != op.project_id {
                    return Err(refused("manager_review_scope_changed"));
                }
                let anchor = config.manager_session_id;
                let authority =
                    self.manager_v2_grant_authority(config, anchor, true, &fence, capability)?;
                if authority.grant.policy.mode != ManagerOperatingModeV2::Execute {
                    return Err(refused("manager_v2_execute_required"));
                }
                authority
            }
            ManagerActionOriginV2::OperatingIntent { .. } => return Ok(None),
        };
        if authority.config.project_id != op.project_id || !authority.is_manager {
            return Err(refused("manager_review_scope_changed"));
        }
        self.manager_v2_require_epic(&authority, assignment.epic_id)?;
        if authority.grant.policy.paused
            || authority
                .grant
                .policy
                .paused_epic_ids
                .contains(&assignment.epic_id)
        {
            return Err(refused("manager_v2_policy_paused"));
        }
        Ok(Some(authority))
    }

    pub(crate) fn manager_review_reserve_on(
        &self,
        caller: Uuid,
        config: &HarnessManagerConfigV1,
        request: &AgentManagerUpdateRequestV2,
        work: &WorkRecord,
        work_row_version: i64,
        observed: &super::manager_ledger::LedgerObservation,
    ) -> Result<ManagerMutationReceiptV2> {
        let ManagerUpdateV2::RequestReview {
            expected_row_version,
            source_commit,
            query,
            launch,
            delta_of,
            finding_keys,
            ..
        } = &request.change
        else {
            return Err(refused("manager_review_request_required"));
        };
        if work
            .key
            .starts_with(rsi_common::agent_issue_review::ISSUE_REVIEW_WORK_PREFIX)
        {
            return Err(refused("manager_review_issue_work_use_launch_issue_review"));
        }
        // Reservation is also called directly by retry/tests. Bind a lead to
        // the Work's Epic at the effect boundary, even without ledger prepare.
        if config.current_session_id != Some(caller) {
            let authority = self.manager_v2_authorize(caller, &request.fence, None)?;
            if authority.config.project_id != config.project_id
                || authority.config.row_version != config.row_version
            {
                return Err(refused("manager_v2_scope_changed"));
            }
            self.manager_v2_require_epic(&authority, work.epic_id)?;
        }
        self.manager_review_reserve_authorized(&ReviewReservation {
            caller,
            config,
            fence: &request.fence,
            work,
            work_row_version,
            observed,
            expected_row_version: *expected_row_version,
            source_commit,
            query,
            launch,
            delta_of: *delta_of,
            finding_keys,
            topology: None,
            issue: None,
            remote_author: None,
            scope_base: None,
        })
    }

    /// # Errors
    /// The ordinary review reservation checks refuse it.
    pub fn manager_review_reserve_for_issue(
        &self,
        input: IssueReviewReservation<'_>,
    ) -> Result<Uuid> {
        let config = &input.authority.config;
        let source = input
            .work
            .source_commit
            .clone()
            .ok_or_else(|| refused("manager_review_source_changed"))?;
        let receipt = self.manager_review_reserve_authorized(&ReviewReservation {
            caller: input.authority.caller,
            config,
            fence: &ManagerFenceV2 {
                scope_version: config.row_version,
                policy_version: input.authority.grant.row_version,
            },
            work: input.work,
            work_row_version: input.work_row_version,
            observed: &super::manager_ledger::LedgerObservation {
                source_commit: Some(source.clone()),
                review_unrelated: input.unrelated.to_vec(),
                ..Default::default()
            },
            expected_row_version: input.work_row_version,
            source_commit: &source,
            query: input.query,
            launch: input.launch,
            delta_of: None,
            finding_keys: &Vec::new(),
            topology: None,
            issue: Some((input.subject, input.contributors)),
            remote_author: input.remote_author,
            scope_base: input.scope_base,
        })?;
        // #8687: archived at once, so the review's Work row is never open work.
        self.conn.execute(
            "UPDATE harness_manager_v2_work_facts
                SET archived=1,row_version=row_version+1,updated_at=?3
              WHERE project_id=?1 AND kind='work' AND record_key=?2 AND archived=0",
            params![config.project_id.to_string(), input.work.key, now()],
        )?;
        parse_uuid(receipt.key)
    }

    /// The post-authorization half of a review reservation, shared by the
    /// manager's `RequestReview` and the topology executor's review effect
    /// (#1641 S1b): the same source, tier, family, limit and round checks
    /// run for both; only who is authorized differs.
    pub(super) fn manager_review_reserve_authorized(
        &self,
        input: &ReviewReservation<'_>,
    ) -> Result<ManagerMutationReceiptV2> {
        let ReviewReservation {
            caller,
            config,
            fence,
            work,
            work_row_version,
            observed,
            expected_row_version,
            source_commit,
            query,
            launch,
            delta_of,
            finding_keys,
            topology,
            issue,
            remote_author,
            scope_base,
        } = *input;
        let expected_row_version = &expected_row_version;
        let delta_of = &delta_of;
        // #2735: a reviewer model the provider refused is replaced by an
        // allowed alternative before any check or launch; the assignment
        // records the substitution.
        let closing = topology.is_some_and(|topology| topology.closing);
        let avoid: Vec<String> = if closing {
            let (_, used) = self.topology_counted_rounds(
                config.project_id,
                work.epic_id,
                &work.key,
                work.spec_revision,
                source_commit,
                None,
            )?;
            used.into_iter().collect()
        } else {
            Vec::new()
        };
        let (substituted, substitution) =
            match self.review_launch_substitute_avoiding(config.project_id, launch, &avoid)? {
                Some((choice, substitution)) => (Some(choice), Some(substitution)),
                None => (None, None),
            };
        let launch = substituted.as_ref().unwrap_or(launch);
        // #1493: a delta round may carry a revised commit. The ledger
        // observation already proved it sealed in the author's custody and
        // authored after the base; it replaces the Work's recorded source below
        // (old and new SHAs are recorded on the events).
        let previous_source = match work.source_commit.as_ref() {
            Some(current) if current != source_commit && delta_of.is_some() => {
                Some(current.clone())
            }
            _ => None,
        };
        if (previous_source.is_none() && work.source_commit.as_ref() != Some(source_commit))
            || observed.source_commit.as_ref() != Some(source_commit)
            || !canonical_sha(source_commit)
        {
            return Err(refused("manager_review_source_changed"));
        }
        if *expected_row_version != work_row_version {
            // Name the current version so a retry needs no second read; the
            // same row is listed by AgentManagerInspect `section:"work"`.
            return Err(refused(&format!(
                "manager_review_work_version_changed: current_row_version={work_row_version}"
            )));
        }
        if work.risk_tier == ManagerWorkRiskTierV2::Tier2 {
            let policy = self
                .get_harness_manager_policy(config.project_id)?
                .filter(|policy| policy.row_version == fence.policy_version)
                .ok_or_else(|| refused("manager_v2_policy_changed"))?;
            let tier =
                crate::model_control::admission_model_tier(launch.provider, Some(&launch.model));
            if review_tier_rank(tier) < review_tier_rank(policy.policy.minimum_tier2_reviewer_tier)
            {
                return Err(refused("manager_review_reviewer_tier_below_minimum"));
            }
        }
        let author = work
            .source_session_id
            .ok_or_else(|| refused("manager_review_author_missing"))?;
        // #1493: any Epic of this manager scope; out-of-scope authors are
        // refused by `descendant_epic` itself.
        self.manager_v2_descendant_epic(config, author)
            .map_err(|_| refused("manager_review_author_out_of_scope"))?;
        let total_count: i64 = self.conn.query_row(
            REVIEW_ASSIGNMENTS_COUNTED_SQL,
            params![
                config.project_id.to_string(),
                work.epic_id.to_string(),
                work.key,
                work.spec_revision
            ],
            |row| row.get(0),
        )?;
        if total_count >= MAX_ASSIGNMENTS_PER_WORK {
            return Err(refused("manager_review_assignment_limit"));
        }
        // #9413: a caller that already resolved the base outside the store lock pins it; every other path resolves one bounded read here.
        let scope_base_for_budget = scope_base
            .cloned()
            .unwrap_or_else(|| self.review_scope_base(work.epic_id));
        let pinned_scope_base = match &scope_base_for_budget {
            rsid_core::review_scope::ReviewScopeBase::Rolling => None,
            explicit => Some(explicit.clone()),
        };
        review_launch_budget_check(
            &work.key,
            work.spec_revision,
            source_commit,
            &scope_base_for_budget,
            *delta_of,
            finding_keys,
            query,
        )?;
        let assignment_id = Uuid::new_v4();
        let stamp = now();
        let prior: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT assignment_id,row_version,request_json
                   FROM manager_review_assignments
                  WHERE project_id=?1 AND epic_id=?2 AND work_key=?3
                    AND spec_revision=?4 AND source_sha=?5
                    AND superseded_by_assignment_id IS NULL",
                params![
                    config.project_id.to_string(),
                    work.epic_id.to_string(),
                    work.key,
                    work.spec_revision,
                    source_commit
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let prior = match prior {
            Some((prior_id, prior_version, prior_json)) => {
                let prior_request: ReviewAllocationRequest = serde_json::from_str(&prior_json)
                    .map_err(|_| refused("manager_review_stored_request"))?;
                if topology.is_none() {
                    self.require_review_supersede_owner(
                        config,
                        caller,
                        prior_request.requester_session_id,
                    )?;
                }
                Some((parse_uuid(prior_id)?, prior_version))
            }
            None => None,
        };
        // #599 A1: the budget counts attempt chains across supersession; a
        // same-SHA re-request starts a new attempt.
        let rows = self.review_attempt_rows(
            config.project_id,
            work.epic_id,
            &work.key,
            work.spec_revision,
        )?;
        let counted = counted_review_attempts(&rows, prior.map(|(id, _)| id));
        if counted.len() >= MAX_REVIEW_ROUNDS_PER_REVISION {
            return Err(refused("manager_review_round_budget"));
        }
        if (counted.len() + 1 == MAX_REVIEW_ROUNDS_PER_REVISION || closing)
            && counted
                .iter()
                .flatten()
                .any(|row| same_review_model(&row.request.launch.model, &launch.model))
        {
            return Err(refused("manager_review_closure_specialist_required"));
        }
        // The previous reviewer's own contribution is the only provenance the
        // delta exemption removes; fix authors keep their family bans.
        let exempt_reviewer = self.review_delta_reviewer(
            config.project_id,
            work,
            source_commit,
            *delta_of,
            finding_keys,
        )?;
        let contributors = self.review_contributors(
            config.project_id,
            author,
            remote_author,
            &observed
                .review_unrelated
                .iter()
                .copied()
                .collect::<BTreeSet<Uuid>>(),
            topology.map_or_else(
                || issue.map_or(&[][..], |(_, workers)| workers),
                |topology| topology.contributors.as_slice(),
            ),
            &[],
            exempt_reviewer,
        )?;
        let override_key =
            self.review_family_override(config, &work.key, work.spec_revision, None)?;
        // #6284: a topology review node's rule comes from its definition; a
        // manager's own review keeps the vendor_family bar.
        let independence = topology.map(|t| t.independence).unwrap_or_default();
        self.require_review_contributor_independence(
            config.project_id,
            &work.key,
            work.spec_revision,
            &contributors,
            override_key.as_deref(),
            independence,
            &launch.review_identity(),
        )?;
        if previous_source.is_some() {
            let mut rebound = work.clone();
            rebound.source_commit = Some(source_commit.clone());
            rebound.acceptance = None;
            rebound.integration = None;
            rebound.pending_acceptance = None;
            for stage in &mut rebound.stages {
                stage.admission = None;
            }
            let value = serde_json::to_value(&rebound)?;
            let row = self.manager_v2_put_record(
                config,
                "work",
                &work.key,
                Some(work.epic_id),
                work_row_version,
                &value,
            )?;
            self.manager_v2_event(
                config,
                Some(caller),
                "work",
                &work.key,
                row.row_version,
                &value,
            )?;
        }
        if let Some((prior_id, prior_version)) = prior {
            self.conn.execute(
                "UPDATE manager_review_assignments
                    SET state='superseded',row_version=?2,
                        superseded_by_assignment_id=?3,failure_code=NULL,
                        updated_at=?4,terminal_at=COALESCE(terminal_at,?4)
                  WHERE assignment_id=?1",
                params![
                    prior_id.to_string(),
                    prior_version + 1,
                    assignment_id.to_string(),
                    stamp
                ],
            )?;
        }
        let allocation = ReviewAllocationRequest {
            requester_session_id: caller,
            fence: fence.clone(),
            query: query.clone(),
            launch: launch.clone(),
            infra_retry_of: None,
            contributor_session_ids: contributors.sessions.iter().copied().collect(),
            contributor_families: contributors.families.iter().cloned().collect(),
            unrelated_session_ids: observed.review_unrelated.clone(),
            family_override_key: override_key,
            delta_of: *delta_of,
            finding_keys: finding_keys.clone(),
            topology_attempt_id: topology.map(|topology| topology.attempt_id),
            model_substitution: substitution,
            independence,
            issue_review: issue.map(|(subject, _)| subject.clone()),
            closing_round: closing,
            remote_author: remote_author.cloned(),
            scope_base: pinned_scope_base,
        };
        let request_json = serde_json::to_value(&allocation)?;
        self.conn.execute(
            "INSERT INTO manager_review_assignments(
                assignment_id,project_id,epic_id,manager_session_id,scope_version,work_key,
                spec_revision,author_session_id,source_sha,state,row_version,request_json,
                request_fingerprint,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'reserved',1,?10,?11,?12,?12)",
            params![
                assignment_id.to_string(),
                config.project_id.to_string(),
                work.epic_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                work.key,
                work.spec_revision,
                author.to_string(),
                source_commit,
                serde_json::to_string(&request_json)?,
                fingerprint(&request_json)?,
                stamp
            ],
        )?;
        let receipt = ManagerMutationReceiptV2 {
            event_sequence: self.manager_v2_event(
                config,
                Some(caller),
                "review_assignment",
                &assignment_id.to_string(),
                1,
                &{
                    let mut event = json!({"assignment_id":assignment_id,"work_key":work.key,"spec_revision":work.spec_revision,"source_commit":source_commit,"previous_source_commit":previous_source,"state":"reserved"});
                    if let Some(substitution) = allocation.model_substitution.as_ref() {
                        event["model_substitution"] = json!(substitution);
                    }
                    if let Some(topology) = topology {
                        event["actor"] = topology.actor.clone();
                    }
                    event
                },
            )?,
            key: assignment_id.to_string(),
            row_version: 1,
            deduplicated: false,
        };
        #[cfg(any(test, feature = "test-seam"))]
        manager_review_fault(ManagerReviewFault::AfterReservation)?;
        Ok(receipt)
    }

    /// Test fixture: the exact request (key and payload) the allocator would
    /// journal, as a manager could reconstruct it from its own request.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn manager_review_allocation_request_for_test(
        &self,
        assignment_id: Uuid,
    ) -> Result<AgentManagerControlRequestV2> {
        let assignment = self.manager_review_assignment(assignment_id)?;
        let scope_base = assignment.pinned_scope_base();
        Ok(review_allocation_request(
            assignment_id,
            &assignment,
            &assignment.request.fence,
            &scope_base,
        ))
    }

    /// Test fixture: reserve the infra-retry successor exactly as an infra
    /// death does, without the live-custody seal probe.
    #[cfg(test)]
    pub(crate) fn manager_review_infra_retry_for_test(&self, assignment_id: Uuid) -> Result<Uuid> {
        let assignment = self.manager_review_assignment(assignment_id)?;
        let config = self
            .get_harness_manager(assignment.project_id)?
            .ok_or_else(|| refused("manager_review_scope_changed"))?;
        let tx = self.conn.unchecked_transaction()?;
        let contributors = self.admissible_review_contributors_for_assignment(&assignment)?;
        let reviewer = assignment.request.launch.review_identity();
        self.require_assignment_independence(&assignment, &contributors, &reviewer)?;
        self.reserve_manager_review_retry_on(&assignment, &config, &contributors, false)?;
        tx.commit()?;
        let next: String = self.conn.query_row(
            "SELECT superseded_by_assignment_id FROM manager_review_assignments
              WHERE assignment_id=?1",
            [assignment_id.to_string()],
            |row| row.get(0),
        )?;
        parse_uuid(next)
    }

    pub fn allocate_manager_review_assignment(&self, assignment_id: Uuid) -> Result<bool> {
        self.allocate_manager_review_assignment_inner(assignment_id, true)
    }

    #[cfg(test)]
    pub(crate) fn allocate_synthetic_review_assignment(&self, assignment_id: Uuid) -> Result<bool> {
        self.allocate_manager_review_assignment_inner(assignment_id, false)
    }

    fn allocate_manager_review_assignment_inner(
        &self,
        assignment_id: Uuid,
        check_retry_seal: bool,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let assignment = self.manager_review_assignment(assignment_id)?;
        if assignment.state != "reserved" {
            tx.commit()?;
            return Ok(false);
        }
        let (config, policy) = self.resolve_manager_review_authority(&assignment)?;
        let issue_run = match assignment.request.topology_attempt_id {
            Some(attempt) => self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM topology_node_attempts a
                   JOIN topology_executions e ON e.id=a.execution_id
                   JOIN issues i ON i.project_id=e.project_id
                    AND i.display_number=json_extract(e.input_json,'$.issue.display_number')
                  WHERE a.id=?1 AND e.project_id=?2
                    AND json_type(e.input_json,'$.issue.display_number')='integer'
                    AND json_extract(e.input_json,'$.issue.project_id')=e.project_id)",
                params![attempt.to_string(), assignment.project_id.to_string()],
                |row| row.get(0),
            )?,
            None => false,
        };
        let origin = if issue_run {
            ManagerActionOriginV2::Project {
                project_id: assignment.project_id,
            }
        } else {
            ManagerActionOriginV2::Agent {
                caller: config
                    .current_session_id
                    .ok_or_else(|| refused("manager_review_manager_unavailable"))?,
            }
        };
        let fence = ManagerFenceV2 {
            scope_version: config.row_version,
            policy_version: policy.row_version,
        };
        let scope_base = assignment.pinned_scope_base();
        let control = review_allocation_request(assignment_id, &assignment, &fence, &scope_base);
        let authority = self.manager_action_authority(&origin, &control)?;
        if !authority
            .grant
            .policy
            .capabilities
            .contains(&ManagerCapabilityV2::WorkPlan)
        {
            return Err(refused("manager_v2_capability_denied"));
        }
        let (_, work) = self.manager_v2_work(&config, &assignment.work_key)?;
        if work.epic_id != assignment.epic_id
            || work.spec_revision != assignment.spec_revision
            || work.source_session_id != Some(assignment.author_session_id)
            || work.source_commit.as_deref() != Some(&assignment.source_sha)
        {
            return Err(refused("manager_review_work_changed"));
        }
        let author = self
            .get_session(assignment.author_session_id)?
            .filter(|session| {
                session.project_id == Some(assignment.project_id)
                    && (rsi_common::is_leaf_kind(session.session_kind)
                        || assignment.request.remote_author.is_some())
            })
            .ok_or_else(|| refused("manager_review_author_unavailable"))?;
        // #599 S1: the author remains the review identity; a rotation tip
        // may hold the live source custody used for the reviewer fork.
        // #9136: the proof that reserved this reviewer launches it; the author stays the identity.
        let sha = &assignment.source_sha;
        // #9316: a same-SHA replacement of a commit no session node produced keeps the historical-source launch it had before #9264.
        let replaces_same_commit = check_retry_seal
            && self.manager_review_replaces_same_commit(&assignment)?
            && self.manager_review_execution_has_producer(&assignment, sha)?;
        let prove_source_again = check_retry_seal
            && (assignment.request.infra_retry_of.is_some() || replaces_same_commit);
        let source = self
            .manager_review_source_holder(&config, &author)
            .map_err(|_| refused("manager_review_author_unavailable"))
            .and_then(|holder| {
                if prove_source_again
                    && let Some(code) = self.manager_review_holder_seal(&config, &author, sha)?
                {
                    return Err(refused(&code));
                }
                Ok(holder)
            })
            .and_then(|holder| self.manager_action_historical_source(&holder, sha))
            .or_else(|error| {
                self.manager_review_execution_source(&config, &assignment, &author, sha)?
                    .ok_or(error)
            })?;
        let action =
            self.enqueue_manager_action_with_source_on(origin, control, Some(&source), None, None)?;
        #[cfg(any(test, feature = "test-seam"))]
        manager_review_fault(ManagerReviewFault::AfterAllocationJournal)?;
        let reviewer = action
            .target_session_id
            .ok_or_else(|| refused("manager_review_reviewer_unavailable"))?;
        if reviewer == assignment.author_session_id {
            return Err(refused("manager_review_self_review"));
        }
        self.conn.execute(
            "UPDATE manager_review_assignments
                SET reviewer_session_id=?2,action_operation_id=?3,state='allocating',
                    row_version=row_version+1,updated_at=?4
              WHERE assignment_id=?1 AND state='reserved'",
            params![
                assignment_id.to_string(),
                reviewer.to_string(),
                action.operation_id.to_string(),
                now()
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn fail_manager_review_assignment(
        &self,
        assignment: &ReviewAssignment,
        code: &str,
    ) -> Result<bool> {
        if !matches!(
            assignment.state.as_str(),
            "reserved" | "allocating" | "active"
        ) {
            return Ok(false);
        }
        let changed = self.conn.execute(
            "UPDATE manager_review_assignments
                SET state='failed',row_version=row_version+1,failure_code=?2,
                    updated_at=?3,terminal_at=?3
              WHERE assignment_id=?1 AND state=?4",
            params![
                assignment.assignment_id.to_string(),
                code,
                now(),
                assignment.state
            ],
        )?;
        if changed == 1 {
            self.record_manager_review_terminal_notice(assignment.assignment_id)?;
        }
        Ok(changed == 1)
    }

    /// Record the durable `to_manager` notice for an assignment that has just
    /// become `submitted` or `failed`, inside the caller's transition
    /// transaction. No resolvable live manager, in-scope Epic, or lead skips
    /// the notice without failing the transition.
    fn record_manager_review_terminal_notice(&self, assignment_id: Uuid) -> Result<Option<Uuid>> {
        let row: Option<ReviewNoticeRow> = self
            .conn
            .query_row(
                "SELECT a.project_id,a.epic_id,a.work_key,a.spec_revision,a.source_sha,a.state,
                        a.failure_code,a.reviewer_session_id,r.receipt_id,r.verdict,
                        COALESCE((SELECT count(*) FROM manager_review_findings f
                                  WHERE f.receipt_id=r.receipt_id),0),
                        COALESCE((SELECT count(*) FROM manager_review_findings f
                                  WHERE f.receipt_id=r.receipt_id AND f.blocking=1),0),
                        json_extract(a.request_json,'$.topology_attempt_id') IS NOT NULL
                   FROM manager_review_assignments a
                   LEFT JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
                  WHERE a.assignment_id=?1",
                [assignment_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            project,
            epic,
            work_key,
            spec_revision,
            source_sha,
            state,
            failure_code,
            reviewer,
            receipt_id,
            verdict,
            finding_count,
            blocking_finding_count,
            topology_owned,
        )) = row
        else {
            return Ok(None);
        };
        if !matches!(state.as_str(), "submitted" | "failed") {
            return Ok(None);
        }
        let mut notice = json!({
            "assignment_id":assignment_id,
            "work_key":work_key,
            "record_key":format!("work:{work_key}"),
            "spec_revision":spec_revision,
            "source_commit":source_sha,
            "state":state,
            "failure_code":failure_code,
            "reviewer_session_id":reviewer,
        });
        if topology_owned {
            // #2606: a review a topology execution owns reaches the manager
            // once, through that execution's settled wake and its outcome
            // digest. The notice stays readable but never wakes by itself
            // (`ROUTINE_NOTICE_PREDICATE`). A standalone review still wakes.
            notice["topology_owned"] = json!(true);
        }
        if state == "submitted" {
            notice["receipt_id"] = json!(receipt_id);
            notice["verdict"] = json!(verdict);
            notice["finding_count"] = json!(finding_count);
            notice["blocking_finding_count"] = json!(blocking_finding_count);
            // #2602: the manager decides from the notice alone, so carry the
            // findings (blocking first) instead of forcing a store query.
            if let Some(receipt_id) = receipt_id.as_deref() {
                let (findings, truncated) = self.review_notice_findings(receipt_id)?;
                notice["findings"] = findings;
                notice["findings_truncated"] = json!(truncated);
            }
        }
        self.publish_issue_review_record(assignment_id, &notice)?;
        self.record_manager_review_notice(
            parse_uuid(project)?,
            parse_uuid(epic)?,
            assignment_id,
            &state,
            &notice,
        )
    }

    // #8687: one daemon record per ended Issue review, in the intake class every result reader skips.
    fn publish_issue_review_record(&self, assignment_id: Uuid, notice: &Value) -> Result<()> {
        let assignment = self.manager_review_assignment(assignment_id)?;
        let Some(subject) = &assignment.request.issue_review else {
            return Ok(());
        };
        self.conn.execute(
            "INSERT INTO issue_handoffs
             (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
             SELECT ?1,COALESCE(MAX(sequence),0)+1,?2,?3,?4,?5,?6 FROM issue_handoffs WHERE issue_id=?1",
            params![
                subject.issue_id.to_string(),
                assignment.project_id.to_string(),
                Uuid::nil().to_string(),
                format!("kaizen-intake:v1:issue-review:{assignment_id}"),
                rsi_common::agent_issue_review::issue_review_record_body(subject, notice),
                now()
            ],
        )?;
        Ok(())
    }

    /// Bounded finding projection for a review notice: blocking findings
    /// first, then by key, at most `REVIEW_NOTICE_MAX_FINDINGS` with a
    /// truncation flag, each summary clipped to `REVIEW_NOTICE_MAX_SUMMARY_CHARS`.
    fn review_notice_findings(&self, receipt_id: &str) -> Result<(Value, bool)> {
        let mut statement = self.conn.prepare(
            "SELECT finding_key,severity,blocking,summary,location
               FROM manager_review_findings
              WHERE receipt_id=?1
              ORDER BY blocking DESC,finding_key
              LIMIT ?2",
        )?;
        let mut findings = statement
            .query_map(
                params![receipt_id, REVIEW_NOTICE_MAX_FINDINGS as i64 + 1],
                |row| {
                    let summary: String = row.get(3)?;
                    Ok(json!({
                        "key":row.get::<_,String>(0)?,
                        "severity":row.get::<_,String>(1)?,
                        "blocking":row.get::<_,i64>(2)? == 1,
                        "summary":clip_chars(&summary, REVIEW_NOTICE_MAX_SUMMARY_CHARS),
                        "location":row.get::<_,Option<String>>(4)?,
                    }))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let truncated = findings.len() > REVIEW_NOTICE_MAX_FINDINGS;
        findings.truncate(REVIEW_NOTICE_MAX_FINDINGS);
        Ok((Value::Array(findings), truncated))
    }

    /// Reserve a fresh V121 successor for an infrastructure death. The outer
    /// refresh transaction makes supersession and reservation atomic; normal
    /// allocation then performs the same policy and resource checks as a
    /// manager-requested review.
    fn retry_manager_review_after_infra(&self, assignment: &ReviewAssignment) -> Result<bool> {
        let mut retry_count = 0;
        let mut current = assignment.clone();
        for _ in 0..MAX_ASSIGNMENTS_PER_WORK {
            let predecessor: Option<String> = self
                .conn
                .query_row(
                    "SELECT assignment_id FROM manager_review_assignments
                      WHERE superseded_by_assignment_id=?1",
                    [current.assignment_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(predecessor) = predecessor else {
                break;
            };
            let predecessor = parse_uuid(predecessor)?;
            if current.request.infra_retry_of == Some(predecessor) {
                retry_count += 1;
            }
            current = self.manager_review_assignment(predecessor)?;
        }
        // #9119: a spent budget still lets a provider death move once to an unused provider; without one it names the outage.
        let exhausted = retry_count >= MAX_INFRA_RELAUNCHES;
        if exhausted && self.review_provider_outage(assignment)?.is_empty() {
            return self.fail_manager_review_assignment(
                assignment,
                "manager_review_infra_retry_exhausted",
            );
        }

        let Some(config) = self.get_harness_manager(assignment.project_id)? else {
            return self.fail_manager_review_assignment(
                assignment,
                "manager_review_infra_relaunch_refused",
            );
        };
        let contributors = match self.admissible_review_contributors_for_assignment(assignment) {
            Ok(set) => set,
            Err(crate::error::DaemonError::InvalidParam(code)) => {
                return self.fail_manager_review_assignment(assignment, &code);
            }
            Err(error) => return Err(error),
        };
        let reviewer = assignment.request.launch.review_identity();
        match self.require_assignment_independence(assignment, &contributors, &reviewer) {
            Err(crate::error::DaemonError::InvalidParam(code)) => {
                return self.fail_manager_review_assignment(assignment, &code);
            }
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        if let Some(code) = self.manager_review_retry_seal_failure(assignment, &config)? {
            return self.fail_manager_review_assignment(assignment, &code);
        }
        match self.reserve_manager_review_retry_on(assignment, &config, &contributors, exhausted) {
            Err(crate::error::DaemonError::InvalidParam(code)) => {
                self.fail_manager_review_assignment(assignment, &code)
            }
            other => other.map(|()| true),
        }
    }

    // #9413: the path that did not resolve the base outside the lock; an unreadable repository keeps the rolling note.
    fn review_scope_base(&self, epic_id: Uuid) -> rsid_core::review_scope::ReviewScopeBase {
        match self.get_session(epic_id) {
            Ok(Some(epic)) => review_scope_base_for_repository(&epic.working_dir),
            _ => rsid_core::review_scope::ReviewScopeBase::Rolling,
        }
    }

    // #9268: a laptop commit has no local author custody; the project's repository holds it and the launch's pin names it for the fork.
    fn manager_review_remote_source(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<super::manager_actions::ManagerActionSourceV2> {
        let epic = self
            .get_session(assignment.epic_id)?
            .ok_or_else(|| refused("manager_review_author_unavailable"))?;
        let repository = epic.working_dir.clone();
        let pin_ref = rsi_common::agent_issue_review::remote_review_pin_ref(&assignment.source_sha);
        let commit = assignment.source_sha.clone();
        crate::sandbox::git_worktree::review_execution_pin_holds_bounded(
            &repository,
            &pin_ref,
            &commit,
        )?;
        Ok(super::manager_actions::ManagerActionSourceV2 {
            session_id: epic.id,
            working_dir: epic.working_dir,
            commit,
            historical_commit: true,
            execution_pin: Some(super::manager_actions::ManagerExecutionPinSourceV1 {
                repository,
                pin_ref,
            }),
            ..Default::default()
        })
    }

    fn manager_review_retry_seal_failure(
        &self,
        assignment: &ReviewAssignment,
        config: &HarnessManagerConfigV1,
    ) -> Result<Option<String>> {
        let Ok((_, work)) = self.manager_v2_work(config, &assignment.work_key) else {
            return Ok(Some("manager_review_source_changed".into()));
        };
        if work.epic_id != assignment.epic_id
            || work.spec_revision != assignment.spec_revision
            || work.source_session_id != Some(assignment.author_session_id)
            || work.source_commit.as_deref() != Some(&assignment.source_sha)
        {
            return Ok(Some("manager_review_source_changed".into()));
        }
        let Some(author) = self.get_session(assignment.author_session_id)? else {
            return Ok(Some("manager_review_infra_relaunch_refused".into()));
        };
        // #9116, #9136: the author's custody is one candidate holder; a repair round's fix node or pin holds it too.
        if let Some(code) =
            self.manager_review_holder_seal(config, &author, &assignment.source_sha)?
        {
            match self.manager_review_execution_source(
                config,
                assignment,
                &author,
                &assignment.source_sha,
            ) {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(Some(code)),
                Err(crate::error::DaemonError::InvalidParam(code)) => return Ok(Some(code)),
                Err(error) => return Err(error),
            }
        }
        let count: i64 = self.conn.query_row(
            REVIEW_ASSIGNMENTS_COUNTED_SQL,
            params![
                assignment.project_id.to_string(),
                assignment.epic_id.to_string(),
                assignment.work_key,
                assignment.spec_revision
            ],
            |row| row.get(0),
        )?;
        if count >= MAX_ASSIGNMENTS_PER_WORK {
            return Ok(Some("manager_review_infra_relaunch_refused".into()));
        }
        Ok(None)
    }

    /// #9116: `None` when the session's custody still holds `commit`, else the code to report.
    fn manager_review_holder_seal(
        &self,
        config: &HarnessManagerConfigV1,
        source: &Session,
        commit: &str,
    ) -> Result<Option<String>> {
        let proof = (|| {
            let holder = self.manager_review_source_holder(config, source)?;
            if let Some(reclaimed) = self.manager_review_reclaimed_source(&holder)? {
                return reclaimed.verify(commit);
            }
            let custody = self.live_custody_for_session(holder.id)?;
            let root = std::path::Path::new(&custody.sandbox_root);
            crate::sandbox::git_worktree::review_source_custody_holds_bounded(
                root,
                &custody.sandbox_branch,
                &custody.repository_identity,
            )
            .map_err(|_| refused("manager_review_infra_relaunch_refused"))?;
            // #599 A1: the reviewer forks the sealed commit object, so a dirty author tree cannot change it.
            let head = crate::sandbox::git_worktree::observe_head_bounded(root)?;
            crate::sandbox::git_worktree::review_sealed_source_holds_bounded(root, commit, &head)
        })();
        Ok(match proof {
            Ok(()) => None,
            Err(crate::error::DaemonError::InvalidParam(code))
                if code.starts_with("manager_review_source_changed") =>
            {
                Some(code)
            }
            Err(_) => Some("manager_review_infra_relaunch_refused".to_owned()),
        })
    }

    /// #9264, #9316: a re-request keeps author and commit but supersedes the prior row of the same execution, so the replacement proves its source again.
    fn manager_review_replaces_same_commit(&self, assignment: &ReviewAssignment) -> Result<bool> {
        let Some(attempt) = assignment.request.topology_attempt_id else {
            return Ok(false);
        };
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments m
               JOIN topology_node_attempts p ON p.id=json_extract(m.request_json,'$.topology_attempt_id')
               JOIN topology_node_attempts c ON c.id=?3
              WHERE m.superseded_by_assignment_id=?1 AND m.source_sha=?2
                AND p.execution_id=c.execution_id)",
            params![
                assignment.assignment_id.to_string(),
                assignment.source_sha,
                attempt.to_string()
            ],
            |row| row.get(0),
        )?)
    }

    /// #9316: whether a session node of this review's execution produced `commit`; with none, a failed holder seal has no producer to fall back on.
    fn manager_review_execution_has_producer(
        &self,
        assignment: &ReviewAssignment,
        commit: &str,
    ) -> Result<bool> {
        let Some((execution, _)) = self.manager_review_sealed_execution(assignment)? else {
            return Ok(false);
        };
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM topology_node_attempts
              WHERE execution_id=?1 AND node_kind='session' AND result_commit=?2)",
            params![execution.to_string(), commit],
            |row| row.get(0),
        )?)
    }

    /// #9116, #9136: the frozen source a session node or the pin of the execution that sealed this review proves.
    fn manager_review_execution_source(
        &self,
        config: &HarnessManagerConfigV1,
        assignment: &ReviewAssignment,
        author: &Session,
        commit: &str,
    ) -> Result<Option<super::manager_actions::ManagerActionSourceV2>> {
        if assignment.request.remote_author.is_some() {
            return self.manager_review_remote_source(assignment).map(Some);
        }
        let Some((execution, repository)) = self.manager_review_sealed_execution(assignment)?
        else {
            return Ok(None);
        };
        let mut statement = self.conn.prepare(
            "SELECT session_id,pin_ref FROM topology_node_attempts
              WHERE execution_id=?1 AND node_kind='session' AND result_commit=?2
              ORDER BY iteration,attempt_no",
        )?;
        let producers: Vec<(Option<String>, Option<String>)> = statement
            .query_map(params![execution.to_string(), commit], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (session_id, pin_ref) in producers {
            if let Some(id) = session_id.and_then(|id| Uuid::parse_str(&id).ok())
                && let Some(session) = self.get_session(id)?
                && self
                    .manager_review_holder_seal(config, &session, commit)?
                    .is_none()
                && let Ok(holder) = self.manager_review_source_holder(config, &session)
                && let Ok(source) = self.manager_action_historical_source(&holder, commit)
            {
                return Ok(Some(source));
            }
            if let Some(pin_ref) = pin_ref
                && crate::sandbox::git_worktree::review_execution_pin_holds_bounded(
                    &repository,
                    &pin_ref,
                    commit,
                )
                .is_ok()
            {
                return Ok(Some(super::manager_actions::ManagerActionSourceV2 {
                    session_id: author.id,
                    working_dir: author.working_dir.clone(),
                    sandbox_root: author.sandbox_root.clone(),
                    commit: commit.to_string(),
                    historical_commit: true,
                    execution_pin: Some(super::manager_actions::ManagerExecutionPinSourceV1 {
                        repository,
                        pin_ref,
                    }),
                    ..Default::default()
                }));
            }
        }
        Err(refused("manager_review_source_changed"))
    }

    /// #9116: the execution of the attempt this assignment was reserved for, absent for a DB review.
    fn manager_review_sealed_execution(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<Option<(Uuid, std::path::PathBuf)>> {
        const SEALED_EXECUTION_BY_ATTEMPT: &str = "SELECT a.execution_id,e.repo_root
               FROM topology_node_attempts a JOIN topology_executions e ON e.id=a.execution_id
              WHERE a.id=?1";
        let Some(attempt) = assignment.request.topology_attempt_id else {
            return Ok(None);
        };
        self.conn
            .query_row(SEALED_EXECUTION_BY_ATTEMPT, [attempt.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?
            .map(|(execution, repository)| Ok((parse_uuid(execution)?, repository.into())))
            .transpose()
    }

    /// #877: refuse a requested reviewer launch outside the scope's
    /// `allowed_launches` while the request is still synchronous, with the
    /// same `manager_v2_launch_not_granted: allowed_launches=[...]` refusal the
    /// allocation gate (`manager_action_resources`) would otherwise settle
    /// terminally, so the requester sees the allowed list instead of an
    /// accepted request that fails later. The gate judges the launch the
    /// reservation will use: an unavailable model is first replaced by an
    /// allowed substitute (#2735), so a substitution never trips it. The
    /// asynchronous gate stays as defence in depth.
    pub fn require_review_launch_granted(
        &self,
        authority: &ManagerAuthorityV2,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        // #885: an allowlisted but malformed launch (empty or oversized effort)
        // is refused here with the validation code, not at allocation.
        launch
            .validate_fields("change.launch")
            .map_err(|msg| refused(&msg))?;
        let substituted = self.review_launch_substitute(authority.config.project_id, launch)?;
        let effective = substituted.as_ref().map_or(launch, |(choice, _)| choice);
        let policy = &authority.grant.policy;
        self.manager_launch_policy_gate(
            &authority.config,
            &policy.allowed_launches,
            policy.max_effort.as_deref(),
            effective,
        )
    }

    /// #2735: the allowed reviewer that replaces `launch` when the provider
    /// refused its model, else `None`. Candidates are the manager policy's
    /// allowed launches whose model is available: the requested reviewer's own
    /// family first (a stronger independence guarantee than any other), then the
    /// next allowed family; the reservation's family checks still apply to
    /// whatever is chosen. The effort stays the requested one when the grant
    /// admits it, otherwise the grant's own.
    pub(crate) fn review_launch_substitute(
        &self,
        project_id: Uuid,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<Option<(ManagerLaunchChoiceV2, ReviewModelSubstitution)>> {
        self.review_launch_substitute_avoiding(project_id, launch, &[])
    }

    /// #8623: [`Self::review_launch_substitute`] that never substitutes a model in `avoid` (a closing round's earlier rounds).
    pub(crate) fn review_launch_substitute_avoiding(
        &self,
        project_id: Uuid,
        launch: &ManagerLaunchChoiceV2,
        avoid: &[String],
    ) -> Result<Option<(ManagerLaunchChoiceV2, ReviewModelSubstitution)>> {
        let at = Utc::now();
        let unavailable = self.models_unavailable(at)?;
        let is_unavailable = |provider: rsi_common::types::SessionProvider, model: &str| {
            let provider = review_provider_key(provider);
            unavailable
                .iter()
                .find(|episode| episode.provider == provider && episode.model == model)
        };
        let Some(episode) = is_unavailable(launch.provider, &launch.model) else {
            return Ok(None);
        };
        let Some(grant) = self.get_harness_manager_policy(project_id)? else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager(project_id)? else {
            return Ok(None);
        };
        let family = review_model_family(launch.provider, Some(launch.model.as_str()));
        let usable = |choice: &&ManagerLaunchChoiceV2| {
            is_unavailable(choice.provider, &choice.model).is_none()
                && !avoid
                    .iter()
                    .any(|model| same_review_model(model, &choice.model))
        };
        let allowed = &ranked_review_candidates(
            self,
            self.manager_effective_launches(&config, &grant.policy.allowed_launches)?,
        )?;
        let same_family = allowed.iter().filter(usable).filter(|choice| {
            review_model_family(choice.provider, Some(choice.model.as_str())) == family
        });
        let other_family = allowed.iter().filter(usable).filter(|choice| {
            review_model_family(choice.provider, Some(choice.model.as_str())) != family
        });
        let Some(chosen) = same_family.chain(other_family).next() else {
            if avoid.is_empty() {
                return Ok(None);
            }
            return Err(refused("manager_review_closure_specialist_required"));
        };
        let requested = ManagerLaunchChoiceV2 {
            provider: chosen.provider,
            model: chosen.model.clone(),
            effort: launch.effort.clone(),
        };
        let replacement = if chosen.allows(&requested) {
            requested
        } else {
            ManagerLaunchChoiceV2 {
                provider: chosen.provider,
                model: chosen.model.clone(),
                effort: chosen.effort.clone().or_else(|| launch.effort.clone()),
            }
        };
        Ok(Some((
            replacement,
            ReviewModelSubstitution {
                from: launch.clone(),
                reason: crate::store_support::provider_defaults::MODEL_UNAVAILABLE_CODE.to_string(),
                first_seen: episode.first_seen,
            },
        )))
    }

    // #9119: providers whose reviewers died on a provider outage; empty unless this assignment itself died on one, and once a receipt exists.
    fn review_provider_outage(&self, assignment: &ReviewAssignment) -> Result<Vec<String>> {
        let died = |current: &ReviewAssignment| -> Result<bool> {
            let Some(reviewer) = current.reviewer_session_id else {
                return Ok(false);
            };
            Ok(self
                .get_session(reviewer)?
                .and_then(|session| session.stop_reason)
                .is_some_and(|reason| provider_outage_stop(&reason)))
        };
        let receipt: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_receipts WHERE assignment_id=?1)",
            [assignment.assignment_id.to_string()],
            |row| row.get(0),
        )?;
        if receipt || !died(assignment)? {
            return Ok(Vec::new());
        }
        let mut providers: Vec<String> = Vec::new();
        let mut current = assignment.clone();
        for _ in 0..MAX_ASSIGNMENTS_PER_WORK {
            let key = review_provider_key(current.request.launch.provider);
            if died(&current)? && !providers.contains(&key) {
                providers.push(key);
            }
            let previous = current.request.infra_retry_of;
            let Some(previous) = previous.and_then(|id| self.manager_review_assignment(id).ok())
            else {
                break;
            };
            current = previous;
        }
        Ok(providers)
    }

    // #9119: the next granted, independent, admitted reviewer outside the outage providers; None when there is none.
    fn review_outage_substitute(
        &self,
        assignment: &ReviewAssignment,
        config: &HarnessManagerConfigV1,
        contributors: &contributors::ContributorSet,
        outage: &[String],
        avoid: &[String],
    ) -> Result<Option<(ManagerLaunchChoiceV2, ReviewModelSubstitution)>> {
        let Some(grant) = self.get_harness_manager_policy(assignment.project_id)? else {
            return Ok(None);
        };
        // #9119: a Tier-2 work keeps the operator's reviewer tier floor; a work that cannot be read is held to it.
        let floor = self
            .manager_v2_work(config, &assignment.work_key)
            .map_or(true, |(_, work)| {
                work.risk_tier == ManagerWorkRiskTierV2::Tier2
            })
            .then_some(review_tier_rank(grant.policy.minimum_tier2_reviewer_tier));
        let at = Utc::now();
        let unavailable = self.models_unavailable(at)?;
        let policy = &grant.policy;
        let candidates = ranked_review_candidates(
            self,
            self.manager_effective_launches(config, &policy.allowed_launches)?,
        )?;
        let launch = &assignment.request.launch;
        let gate = |launch: &ManagerLaunchChoiceV2| {
            let (allowed, ceiling) = (&policy.allowed_launches, policy.max_effort.as_deref());
            self.manager_launch_policy_gate(config, allowed, ceiling, launch)
                .is_ok()
        };
        for choice in &candidates {
            let key = review_provider_key(choice.provider);
            let tier =
                crate::model_control::admission_model_tier(choice.provider, Some(&choice.model));
            if outage.contains(&key)
                || floor.is_some_and(|rank| review_tier_rank(tier) < rank)
                || unavailable
                    .iter()
                    .any(|episode| episode.provider == key && episode.model == choice.model)
                || avoid
                    .iter()
                    .any(|model| same_review_model(model, &choice.model))
                || self
                    .require_assignment_independence(
                        assignment,
                        contributors,
                        &choice.review_identity(),
                    )
                    .is_err()
            {
                continue;
            }
            for effort in [launch.effort.clone(), choice.effort.clone(), None] {
                let replacement = self.manager_pinned_launch(
                    config,
                    policy.max_effort.as_deref(),
                    &ManagerLaunchChoiceV2 {
                        provider: choice.provider,
                        model: choice.model.clone(),
                        effort,
                    }
                    .at_model_effort(),
                )?;
                if gate(&replacement) {
                    let (from, reason) = (launch.clone(), REVIEW_PROVIDER_OUTAGE_REASON.to_owned());
                    let first_seen = at;
                    return Ok(Some((
                        replacement,
                        ReviewModelSubstitution {
                            from,
                            reason,
                            first_seen,
                        },
                    )));
                }
            }
        }
        Ok(None)
    }

    fn reserve_manager_review_retry_on(
        &self,
        assignment: &ReviewAssignment,
        config: &HarnessManagerConfigV1,
        contributors: &contributors::ContributorSet,
        exhausted: bool,
    ) -> Result<()> {
        // #9119: the closure bar is the one the initial reservation applies, from the counted rounds and the topology flag.
        let (counted, used) = self.topology_counted_rounds(
            assignment.project_id,
            assignment.epic_id,
            &assignment.work_key,
            assignment.spec_revision,
            &assignment.source_sha,
            Some(assignment.assignment_id),
        )?;
        let closure =
            assignment.request.closing_round || counted + 1 >= MAX_REVIEW_ROUNDS_PER_REVISION;
        let avoid: Vec<String> = if closure {
            used.into_iter().collect()
        } else {
            Vec::new()
        };
        let outage = self.review_provider_outage(assignment)?;
        let outage_substitute = if outage.is_empty() {
            None
        } else {
            self.review_outage_substitute(assignment, config, contributors, &outage, &avoid)?
        };
        if exhausted && outage_substitute.is_none() {
            return Err(refused(REVIEW_PROVIDER_OUTAGE_CODE));
        }
        let substitute = match outage_substitute {
            None => self.review_launch_substitute_avoiding(
                assignment.project_id,
                &assignment.request.launch,
                &avoid,
            )?,
            found => found,
        };
        let next_id = Uuid::new_v4();
        let stamp = now();
        self.conn.execute(
            "UPDATE manager_review_assignments
                SET state='superseded',row_version=row_version+1,
                    superseded_by_assignment_id=?2,failure_code=NULL,
                    updated_at=?3,terminal_at=COALESCE(terminal_at,?3)
              WHERE assignment_id=?1 AND state=?4",
            params![
                assignment.assignment_id.to_string(),
                next_id.to_string(),
                stamp,
                assignment.state
            ],
        )?;
        let mut request = assignment.request.clone();
        request.infra_retry_of = Some(assignment.assignment_id);
        // #2735: never relaunch a reviewer model the provider has since refused.
        if let Some((choice, substitution)) = substitute {
            request.launch = choice;
            // Keep the original request's own record when it already has one.
            request.model_substitution.get_or_insert(substitution);
        }
        request.contributor_session_ids = contributors.sessions.iter().copied().collect();
        request.contributor_families = contributors.families.iter().cloned().collect();
        let request_json = serde_json::to_value(&request)?;
        self.conn.execute(
            "INSERT INTO manager_review_assignments(
                assignment_id,project_id,epic_id,manager_session_id,scope_version,work_key,
                spec_revision,author_session_id,source_sha,state,row_version,request_json,
                request_fingerprint,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'reserved',1,?10,?11,?12,?12)",
            params![
                next_id.to_string(),
                assignment.project_id.to_string(),
                assignment.epic_id.to_string(),
                assignment.manager_session_id.to_string(),
                assignment.scope_version,
                assignment.work_key,
                assignment.spec_revision,
                assignment.author_session_id.to_string(),
                assignment.source_sha,
                serde_json::to_string(&request_json)?,
                fingerprint(&request_json)?,
                stamp
            ],
        )?;
        self.manager_v2_event(
            config,
            None,
            "review_assignment",
            &next_id.to_string(),
            1,
            &json!({"assignment_id":next_id,"infra_retry_of":assignment.assignment_id,
                "work_key":assignment.work_key,"spec_revision":assignment.spec_revision,
                "source_commit":assignment.source_sha,"state":"reserved",
                "model_substitution":request.model_substitution}),
        )?;
        Ok(())
    }

    /// Prove a successor invocation from persisted daemon ownership. A prompt,
    /// caller-supplied prefix, or a bare trigger label cannot rebind a review.
    fn manager_review_owned_invocation(
        &self,
        assignment: &ReviewAssignment,
        prior_invocation: Option<Uuid>,
        invocation: Uuid,
        require_live_turn: bool,
    ) -> Result<bool> {
        let reviewer = assignment
            .reviewer_session_id
            .ok_or_else(|| refused("manager_review_reviewer_unavailable"))?;
        let manager_action: bool = self.conn.query_row(
            MANAGER_REVIEW_RESUME_LEAD_ROOT_SQL,
            params![
                invocation.to_string(),
                reviewer.to_string(),
                assignment.project_id.to_string(),
                require_live_turn,
                prior_invocation.map(|value| value.to_string()),
            ],
            |row| row.get(0),
        )?;
        if manager_action {
            return Ok(true);
        }

        // The forward migration owns this table. Until it is installed, a
        // restart label has no durable witness and cannot authorize a rebind.
        let has_journal: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
              WHERE type='table' AND name='daemon_restart_intents')",
            [],
            |row| row.get(0),
        )?;
        if !has_journal {
            return Ok(false);
        }
        let custody_id = assignment
            .reviewer_custody_id
            .ok_or_else(|| refused("manager_review_custody_changed"))?;
        let custody_generation = assignment
            .reviewer_custody_generation
            .ok_or_else(|| refused("manager_review_custody_changed"))?;
        let custody_generation = i64::try_from(custody_generation)
            .map_err(|_| refused("manager_review_custody_changed"))?;
        Ok(self.conn.query_row(
            MANAGER_REVIEW_RESTART_ROOT_SQL,
            params![
                invocation.to_string(),
                reviewer.to_string(),
                assignment.project_id.to_string(),
                prior_invocation.map(|value| value.to_string()),
                custody_id.to_string(),
                custody_generation,
                require_live_turn,
            ],
            |row| row.get(0),
        )?)
    }

    /// #6140: whether the reviewer's bound invocation is its live turn. A CLI
    /// provider's bound invocation runs for the whole turn. A Harness-engine
    /// reviewer's launch invocation settles `completed` after its first model
    /// request, and each later request is admitted as a `session.harness.turn`
    /// child of that root in the same session, while
    /// `sessions.model_invocation_id` stays on the root. Such a root is still
    /// the reviewer's turn when the live session points at it and the daemon
    /// admitted at least one such child under it. Lineage is session plus
    /// parent: a child of another session, another root or another purpose
    /// proves nothing, and a resumed turn (a new root) still needs the
    /// continuation proof of [`Self::manager_review_owned_invocation`].
    /// #6152: a root whose first model request failed is still the turn once
    /// the loop admitted that request's in-turn retry (a child that is
    /// `retry_of` the root); without one the failed root ended the turn.
    fn manager_review_bound_invocation_live(
        &self,
        reviewer: Uuid,
        invocation: Uuid,
    ) -> Result<bool> {
        Ok(self.conn.query_row(
            MANAGER_REVIEW_BOUND_INVOCATION_LIVE_SQL,
            params![reviewer.to_string(), invocation.to_string()],
            |row| row.get(0),
        )?)
    }

    /// #6140: whether a completed bound root is a Harness reviewer between
    /// model requests rather than a finished turn: the root has a
    /// `session.harness.turn` child, or the session's provider can run on the
    /// Harness engine and no child has been admitted yet (the first tool batch
    /// after the first model request). It only holds the
    /// final-without-receipt verdict while the session is live; it never
    /// authorizes a receipt.
    fn manager_review_harness_turn_pending(
        &self,
        session: &rsi_common::types::Session,
        invocation: Uuid,
    ) -> Result<bool> {
        use rsi_common::types::SessionProvider;
        if !matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        ) || self.session_model_invocation_id(session.id)? != Some(invocation)
        {
            return Ok(false);
        }
        if matches!(
            session.provider,
            SessionProvider::Harness | SessionProvider::OpenRouter | SessionProvider::Bedrock
        ) {
            return Ok(true);
        }
        self.manager_review_bound_invocation_live(session.id, invocation)
    }

    pub fn refresh_manager_review_assignment(&self, assignment_id: Uuid) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let assignment = self.manager_review_assignment(assignment_id)?;
        if !matches!(assignment.state.as_str(), "allocating" | "active") {
            tx.commit()?;
            return Ok(false);
        }
        self.require_current_manager_review_authority(&assignment)?;
        let reviewer = assignment
            .reviewer_session_id
            .ok_or_else(|| refused("manager_review_reviewer_unavailable"))?;
        let action_id = assignment
            .action_operation_id
            .ok_or_else(|| refused("manager_review_action_missing"))?;
        let action_state: Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT state,json_extract(outcome_json,'$.outcome') FROM harness_manager_v2_operations
                  WHERE id=?1 AND target_session_id=?2 AND kind='lifecycle_action'",
                params![action_id.to_string(), reviewer.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if action_state.as_ref().is_some_and(|(state, _)| {
            matches!(
                state.as_str(),
                "failed" | "blocked" | "uncertain" | "revoked"
            )
        }) {
            let code = action_state
                .as_ref()
                .and_then(|(_, outcome)| outcome.as_deref())
                .unwrap_or("manager_review_allocation_failed");
            // A blocked launch is a policy/resource refusal, not an
            // infrastructure death. Preserve its exact #541 diagnostic.
            if action_state
                .as_ref()
                .is_some_and(|(state, _)| state == "blocked")
            {
                let changed = self.fail_manager_review_assignment(&assignment, code)?;
                tx.commit()?;
                return Ok(changed);
            }
            let changed = self.retry_manager_review_after_infra(&assignment)?;

            tx.commit()?;
            return Ok(changed);
        }
        let Some(session) = self.get_session(reviewer)? else {
            // #967: the reserved reviewer has no session row until its launch
            // action creates it. While that action is still queued or running
            // the review is pending, not failed. Fail only once the launch
            // settled without a session or the establishment deadline passed,
            // and name the observed launch state in the failure code.
            let launch = action_state.as_ref().map(|(state, _)| state.as_str());
            let in_flight = matches!(launch, Some("queued" | "running"));
            if in_flight && !self.manager_review_establishment_expired(action_id)? {
                tx.commit()?;
                return Ok(false);
            }
            let code = match launch {
                Some(state) if in_flight => {
                    format!("manager_review_reviewer_unavailable_launch_{state}_timeout")
                }
                Some(state) => format!("manager_review_reviewer_unavailable_launch_{state}"),
                None => "manager_review_reviewer_unavailable_launch_missing".to_owned(),
            };
            let changed = self.fail_manager_review_assignment(&assignment, &code)?;
            tx.commit()?;
            return Ok(changed);
        };
        if session.project_id != Some(assignment.project_id)
            || session.parent_id != Some(assignment.epic_id)
            || !rsi_common::is_leaf_kind(session.session_kind)
            || reviewer == assignment.author_session_id
        {
            let changed = self
                .fail_manager_review_assignment(&assignment, "manager_review_identity_changed")?;
            tx.commit()?;
            return Ok(changed);
        }
        if matches!(
            session.status,
            SessionStatus::Archived | SessionStatus::Deleted
        ) {
            let changed = self
                .fail_manager_review_assignment(&assignment, "manager_review_reviewer_archived")?;
            tx.commit()?;
            return Ok(changed);
        }
        let current_invocation = self.session_model_invocation_id(reviewer)?;
        let invocation = if assignment.state == "active" {
            assignment.reviewer_invocation_id
        } else {
            current_invocation
        };
        let Some(invocation) = invocation else {
            tx.commit()?;
            return Ok(false);
        };
        let invocation_state: Option<(String, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT status,error_class,dedup_key FROM model_invocations
                  WHERE id=?1 AND session_id=?2 AND project_id=?3
                    AND admission_status='admitted'
                    AND (?4='active' OR dedup_key=?5)",
                params![
                    invocation.to_string(),
                    reviewer.to_string(),
                    assignment.project_id.to_string(),
                    assignment.state,
                    format!("manager.action:{action_id}")
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((invocation_state, invocation_error_class, invocation_dedup_key)) =
            invocation_state
        else {
            tx.commit()?;
            return Ok(false);
        };
        let allocation_key = format!("manager.action:{action_id}");
        if assignment.state == "active"
            && invocation_dedup_key.as_deref() != Some(allocation_key.as_str())
            && !self.manager_review_owned_invocation(&assignment, None, invocation, false)?
        {
            tx.commit()?;
            return Ok(false);
        }
        let custody = match self.live_custody_for_session(reviewer) {
            Ok(custody) => custody,
            Err(_) => {
                if matches!(
                    session.status,
                    SessionStatus::Failed | SessionStatus::Interrupted
                ) {
                    let changed = self.retry_manager_review_after_infra(&assignment)?;
                    tx.commit()?;
                    return Ok(changed);
                }
                if session.status == SessionStatus::Completed {
                    let changed = self.fail_manager_review_assignment(
                        &assignment,
                        "manager_review_custody_unavailable",
                    )?;
                    tx.commit()?;
                    return Ok(changed);
                }
                tx.commit()?;
                return Ok(false);
            }
        };
        if custody.source_commit != assignment.source_sha {
            let changed =
                self.fail_manager_review_assignment(&assignment, "manager_review_source_mismatch")?;
            tx.commit()?;
            return Ok(changed);
        }
        if assignment.state == "active"
            && (assignment.reviewer_custody_id != Some(custody.custody_id)
                || assignment.reviewer_custody_generation != Some(custody.generation))
        {
            let changed =
                self.fail_manager_review_assignment(&assignment, "manager_review_custody_changed")?;
            tx.commit()?;
            return Ok(changed);
        }
        if assignment.state == "allocating" {
            self.conn.execute(
                "UPDATE manager_review_assignments
                    SET reviewer_invocation_id=?2,reviewer_custody_id=?3,
                        reviewer_custody_generation=?4,state='active',
                        row_version=row_version+1,updated_at=?5
                  WHERE assignment_id=?1 AND state='allocating'",
                params![
                    assignment_id.to_string(),
                    invocation.to_string(),
                    custody.custody_id.to_string(),
                    custody.generation as i64,
                    now()
                ],
            )?;
            tx.commit()?;
            return Ok(true);
        }
        if let Some(next) = current_invocation.filter(|next| *next != invocation) {
            if !matches!(
                invocation_state.as_str(),
                "failed" | "cancelled" | "completed"
            ) {
                tx.commit()?;
                return Ok(false);
            }
            if matches!(
                session.status,
                SessionStatus::Starting | SessionStatus::Running
            ) {
                if self.manager_review_owned_invocation(
                    &assignment,
                    Some(invocation),
                    next,
                    true,
                )? {
                    let changed = self.conn.execute(
                        "UPDATE manager_review_assignments
                            SET reviewer_invocation_id=?2,row_version=row_version+1,
                                updated_at=?3
                          WHERE assignment_id=?1 AND state='active'
                            AND reviewer_invocation_id=?4
                            AND NOT EXISTS(SELECT 1 FROM manager_review_receipts
                                            WHERE assignment_id=?1)",
                        params![
                            assignment_id.to_string(),
                            next.to_string(),
                            now(),
                            invocation.to_string()
                        ],
                    )?;
                    tx.commit()?;
                    return Ok(changed == 1);
                }
                let next_completed: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM model_invocations WHERE id=?1 AND status='completed')",
                    [next.to_string()],
                    |row| row.get(0),
                )?;
                if next_completed
                    && self.manager_review_owned_invocation(
                        &assignment,
                        Some(invocation),
                        next,
                        false,
                    )?
                    && self.manager_review_harness_turn_pending(&session, next)?
                {
                    tx.commit()?;
                    return Ok(false);
                }
                let changed = self.fail_manager_review_assignment(
                    &assignment,
                    "manager_review_unproven_continuation",
                )?;
                tx.commit()?;
                return Ok(changed);
            }
        }
        // A graceful restart owns this exact interrupted turn. Keep its
        // active assignment so startup can claim and rebind the continuation,
        // rather than racing it with an infrastructure retry (#1504).
        if session.status == SessionStatus::Interrupted
            && current_invocation == Some(invocation)
            && self.restart_intent_owns_session(reviewer)?
        {
            tx.commit()?;
            return Ok(false);
        }
        // #6140: a Harness reviewer's root settles after its first model
        // request while the turn goes on as `session.harness.turn` children.
        // Its turn ends when the session does, not when the root settles.
        // #6152: a root whose first model request failed and was retried
        // inside the turn is still that turn while the session is live; a
        // failed root with no in-turn retry settles as before.
        let turn_live = current_invocation == Some(invocation)
            && match invocation_state.as_str() {
                "completed" => self.manager_review_harness_turn_pending(&session, invocation)?,
                "failed" => self.manager_review_bound_invocation_live(session.id, invocation)?,
                _ => false,
            };
        if turn_live {
            tx.commit()?;
            return Ok(false);
        }
        if let Some(code) = review_end_failure_code(
            &invocation_state,
            invocation_error_class.as_deref(),
            session.status,
            session.stop_reason.as_deref(),
        ) {
            let changed = if is_infra_review_end(code) {
                self.retry_manager_review_after_infra(&assignment)?
            } else {
                self.fail_manager_review_assignment(&assignment, code)?
            };
            tx.commit()?;
            return Ok(changed);
        }
        tx.commit()?;
        Ok(false)
    }

    /// Undelivered review-terminal notice transport for one assignment, for
    /// post-commit `ManagerNoticeQueued` publication.
    pub fn manager_review_notice_job(
        &self,
        assignment_id: Uuid,
        terminal_state: &str,
    ) -> Result<Option<Uuid>> {
        self.manager_notice_job_for_subject(
            "ledger_change",
            &format!("review:{assignment_id}"),
            terminal_state,
        )
    }

    /// One bounded reconciliation pass. Returns the changed-assignment count
    /// and every review-terminal notice transport queued by this pass, which
    /// the caller publishes after the store lock is released.
    pub fn reconcile_manager_review_assignments_once(&self) -> Result<(usize, Vec<Uuid>)> {
        self.reconcile_manager_review_assignments(false)
    }

    /// Journal reserved reviewer launches before manager actions claim the
    /// available slot. Allocating and active assignments still refresh after
    /// the action loop has had a chance to establish the reviewer session.
    pub fn reconcile_reserved_manager_reviews_once(&self) -> Result<(usize, Vec<Uuid>)> {
        self.reconcile_manager_review_assignments(true)
    }

    fn reconcile_manager_review_assignments(
        &self,
        reserved_only: bool,
    ) -> Result<(usize, Vec<Uuid>)> {
        let ids = {
            let mut statement = self.conn.prepare(
                "SELECT assignment_id,state FROM manager_review_assignments
                  WHERE state IN ('reserved','allocating','active')
                    AND (?2=0 OR state='reserved')
                  ORDER BY created_at,assignment_id LIMIT ?1",
            )?;
            statement
                .query_map(
                    params![REVIEW_RECONCILE_BATCH as i64, reserved_only],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut changed = 0;
        let mut notice_jobs = Vec::new();
        for (id, state) in ids {
            let id = parse_uuid(id)?;
            let outcome = if state == "reserved" {
                self.allocate_manager_review_assignment(id)
            } else {
                self.refresh_manager_review_assignment(id)
            };
            match outcome {
                Ok(true) => {
                    changed += 1;
                    notice_jobs.extend(self.manager_review_notice_job(id, "failed")?);
                }
                Ok(false) => {}
                Err(error) => {
                    let assignment = self.manager_review_assignment(id)?;
                    let code = if assignment.request.infra_retry_of.is_some() {
                        match &error {
                            crate::error::DaemonError::InvalidParam(reason) => Some(
                                if reason.starts_with("manager_review_source_changed")
                                    || reason == "manager_review_work_changed"
                                {
                                    "manager_review_source_changed"
                                } else {
                                    "manager_review_infra_relaunch_refused"
                                }
                                .to_owned(),
                            ),
                            _ => None,
                        }
                    } else {
                        terminal_allocation_failure(&error)
                    };
                    if let Some(code) = code {
                        // The failed transition and its durable manager notice
                        // commit together.
                        let tx =
                            Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
                        let assignment = self.manager_review_assignment(id)?;
                        let failed = self.fail_manager_review_assignment(&assignment, &code)?;
                        tx.commit()?;
                        if failed {
                            changed += 1;
                            notice_jobs.extend(self.manager_review_notice_job(id, "failed")?);
                        }
                        tracing::warn!(assignment_id=%id,%error,"manager review allocation failed terminally");
                    } else {
                        tracing::warn!(assignment_id=%id,%error,"manager review reconciliation deferred");
                    }
                }
            }
        }
        notice_jobs.sort_unstable();
        notice_jobs.dedup();
        Ok((changed, notice_jobs))
    }

    fn manager_review_existing_receipt(
        &self,
        caller: Uuid,
        request: &AgentSubmitReviewReceiptRequestV1,
    ) -> Result<Option<ManagerReviewReceiptV1>> {
        let fingerprint = review_request_fingerprint(request)?;
        let conflicting_assignment: Option<String> = self
            .conn
            .query_row(
                "SELECT assignment_id FROM manager_review_receipts
                  WHERE reviewer_session_id=?1 AND idempotency_key=?2",
                params![caller.to_string(), request.idempotency_key],
                |row| row.get(0),
            )
            .optional()?;
        if conflicting_assignment
            .as_deref()
            .is_some_and(|assignment| assignment != request.assignment_id.to_string())
        {
            return Err(refused("manager_review_idempotency_conflict"));
        }
        let row: Option<(String, String, String, String, String)> = self
            .conn
            .query_row(
                "SELECT receipt_id,source_sha,verdict,request_fingerprint,created_at
                   FROM manager_review_receipts
                  WHERE assignment_id=?1 AND reviewer_session_id=?2",
                params![request.assignment_id.to_string(), caller.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, source, verdict, stored_fingerprint, created)) = row else {
            return Ok(None);
        };
        let stored_key: String = self.conn.query_row(
            "SELECT idempotency_key FROM manager_review_receipts WHERE receipt_id=?1",
            [&id],
            |row| row.get(0),
        )?;
        if stored_key != request.idempotency_key || stored_fingerprint != fingerprint {
            return Err(refused("manager_review_idempotency_conflict"));
        }
        let verdict = match verdict.as_str() {
            "accepted" => ManagerReviewVerdictV1::Accepted,
            "changes_requested" => ManagerReviewVerdictV1::ChangesRequested,
            "blocked" => ManagerReviewVerdictV1::Blocked,
            _ => return Err(refused("manager_review_stored_verdict")),
        };
        Ok(Some(ManagerReviewReceiptV1 {
            receipt_id: parse_uuid(id)?,
            assignment_id: request.assignment_id,
            source_commit: source,
            verdict,
            request_fingerprint: stored_fingerprint,
            created_at: DateTime::parse_from_rfc3339(&created)
                .map_err(|_| refused("manager_review_stored_timestamp"))?
                .with_timezone(&Utc),
            deduplicated: true,
        }))
    }

    /// Resolve the assignment a reviewer is submitting against (#3213).
    ///
    /// A reviewer session is bound to its own assignment rows
    /// (`reviewer_session_id`), so `supplied` may be nil (omitted) and is then
    /// taken from that binding. A supplied id the caller is not bound to is
    /// refused with the caller's own live assignment id in the detail, and a
    /// superseded assignment names its successor, so a model that mistyped the
    /// id or lost its assignment mid-review can retry once instead of ending
    /// the run. A supplied id with no better answer passes through unchanged:
    /// the submission path then refuses it exactly as before.
    pub fn resolve_manager_review_assignment_id(
        &self,
        caller: Uuid,
        supplied: Uuid,
    ) -> Result<Uuid> {
        let mut statement = self.conn.prepare(
            "SELECT assignment_id,state,superseded_by_assignment_id
               FROM manager_review_assignments
              WHERE reviewer_session_id=?1
              ORDER BY CASE state WHEN 'active' THEN 0 WHEN 'allocating' THEN 1
                                  WHEN 'submitted' THEN 2 ELSE 3 END,
                       updated_at DESC
              LIMIT 16",
        )?;
        let bound = statement
            .query_map([caller.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let bound = bound
            .into_iter()
            .map(|(id, state, successor)| Ok((parse_uuid(id)?, state, optional_uuid(successor)?)))
            .collect::<Result<Vec<_>>>()?;
        // A scope or policy change outranks supersession (a rotated manager
        // supersedes its reviews): that refusal keeps its own code.
        let superseded = |id: Uuid, successor: Option<Uuid>| {
            let assignment = match self.manager_review_assignment(id) {
                Ok(assignment) => assignment,
                Err(error) => return error,
            };
            if let Err(error) = self.require_current_manager_review_authority(&assignment) {
                return error;
            }
            refused(&format!(
                "manager_review_assignment_superseded: assignment_id={id} superseded_by={}",
                successor.map_or_else(|| "unknown".to_string(), |next| next.to_string())
            ))
        };
        let live = bound.iter().find(|row| row.1 == "active");
        if supplied.is_nil() {
            if let Some(row) = live {
                return Ok(row.0);
            }
            return match bound.first() {
                Some((id, state, successor)) if state == "superseded" => {
                    Err(superseded(*id, *successor))
                }
                Some((id, _, _)) => Ok(*id),
                None => Err(refused(
                    "manager_review_assignment_missing: no assignment is bound to this session",
                )),
            };
        }
        if let Some((id, state, successor)) = bound.iter().find(|row| row.0 == supplied) {
            return if state == "superseded" {
                Err(superseded(*id, *successor))
            } else {
                Ok(supplied)
            };
        }
        let Some(live) = live else {
            return Ok(supplied);
        };
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_review_assignments WHERE assignment_id=?1)",
            [supplied.to_string()],
            |row| row.get(0),
        )?;
        let code = if exists {
            "manager_review_reviewer_required"
        } else {
            "manager_review_assignment_missing"
        };
        Err(refused(&format!(
            "{code}: supplied_assignment_id={supplied} your_assignment_id={}",
            live.0
        )))
    }

    pub fn prepare_manager_review_submission(
        &self,
        caller: Uuid,
        request: &AgentSubmitReviewReceiptRequestV1,
    ) -> Result<ReviewSubmissionObservation> {
        request.validate().map_err(refused)?;
        if self
            .manager_review_existing_receipt(caller, request)?
            .is_some()
        {
            return Err(refused("manager_review_receipt_already_submitted"));
        }
        let assignment = self.manager_review_assignment(request.assignment_id)?;
        self.require_current_manager_review_authority(&assignment)?;
        if assignment.state != "active"
            || assignment.reviewer_session_id != Some(caller)
            || caller == assignment.author_session_id
        {
            return Err(refused("manager_review_reviewer_required"));
        }
        let invocation = assignment
            .reviewer_invocation_id
            .ok_or_else(|| refused("manager_review_invocation_unavailable"))?;
        let session = self
            .get_session(caller)?
            .filter(|session| {
                session.project_id == Some(assignment.project_id)
                    && session.parent_id == Some(assignment.epic_id)
                    && matches!(
                        session.status,
                        SessionStatus::Starting | SessionStatus::Running
                    )
            })
            .ok_or_else(|| refused("manager_review_reviewer_changed"))?;
        if self.session_model_invocation_id(caller)? != Some(invocation) {
            return Err(refused("manager_review_reviewer_changed"));
        }
        if !self.manager_review_bound_invocation_live(session.id, invocation)? {
            return Err(refused("manager_review_invocation_unfinished"));
        }
        let custody = self.live_custody_for_session(caller)?;
        if assignment.reviewer_custody_id != Some(custody.custody_id)
            || assignment.reviewer_custody_generation != Some(custody.generation)
            || custody.source_commit != assignment.source_sha
        {
            return Err(refused("manager_review_custody_changed"));
        }
        self.review_receipt_contributor_gate(&assignment, caller)?;
        Ok(ReviewSubmissionObservation {
            assignment_id: assignment.assignment_id,
            reviewer_session_id: caller,
            reviewer_invocation_id: invocation,
            source_sha: assignment.source_sha,
            custody,
        })
    }

    pub fn manager_review_receipt_replay(
        &self,
        caller: Uuid,
        request: &AgentSubmitReviewReceiptRequestV1,
    ) -> Result<Option<ManagerReviewReceiptV1>> {
        request.validate().map_err(refused)?;
        self.manager_review_existing_receipt(caller, request)
    }

    pub fn commit_manager_review_submission(
        &self,
        caller: Uuid,
        request: &AgentSubmitReviewReceiptRequestV1,
        observed: &ReviewSubmissionObservation,
    ) -> Result<ManagerReviewReceiptV1> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(receipt) = self.manager_review_existing_receipt(caller, request)? {
            tx.commit()?;
            return Ok(receipt);
        }
        let assignment = self.manager_review_assignment(request.assignment_id)?;
        self.require_current_manager_review_authority(&assignment)?;
        if assignment.state != "active"
            || assignment.assignment_id != observed.assignment_id
            || assignment.reviewer_session_id != Some(caller)
            || assignment.reviewer_invocation_id != Some(observed.reviewer_invocation_id)
            || assignment.reviewer_custody_id != Some(observed.custody.custody_id)
            || assignment.reviewer_custody_generation != Some(observed.custody.generation)
            || assignment.source_sha != observed.source_sha
            || caller != observed.reviewer_session_id
            || caller == assignment.author_session_id
        {
            return Err(refused("manager_review_assignment_changed"));
        }
        let current = self.live_custody_for_session(caller)?;
        if current.custody_id != observed.custody.custody_id
            || current.generation != observed.custody.generation
            || current.source_commit != observed.source_sha
        {
            return Err(refused("manager_review_custody_changed"));
        }
        if !self.manager_review_bound_invocation_live(caller, observed.reviewer_invocation_id)? {
            return Err(refused("manager_review_invocation_changed"));
        }
        self.review_receipt_contributor_gate(&assignment, caller)?;
        let fingerprint = review_request_fingerprint(request)?;
        let receipt_id = Uuid::new_v4();
        let stamp = now();
        self.conn.execute(
            "INSERT INTO manager_review_receipts(
                receipt_id,assignment_id,source_sha,reviewer_session_id,
                reviewer_invocation_id,reviewer_custody_id,
                reviewer_custody_generation,verdict,idempotency_key,
                request_fingerprint,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                receipt_id.to_string(),
                assignment.assignment_id.to_string(),
                assignment.source_sha,
                caller.to_string(),
                observed.reviewer_invocation_id.to_string(),
                observed.custody.custody_id.to_string(),
                observed.custody.generation as i64,
                verdict_name(request.verdict),
                request.idempotency_key,
                &fingerprint,
                &stamp
            ],
        )?;
        let mut findings = request.findings.clone();
        findings.sort_by(|left, right| left.key.cmp(&right.key));
        for finding in findings {
            self.conn.execute(
                "INSERT INTO manager_review_findings(
                    receipt_id,finding_key,severity,summary,location,blocking)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    receipt_id.to_string(),
                    finding.key,
                    severity_name(finding.severity),
                    finding.summary,
                    finding.location,
                    finding.blocking
                ],
            )?;
        }
        let submitted = self.conn.execute(
            "UPDATE manager_review_assignments
                SET state='submitted',row_version=row_version+1,updated_at=?2,terminal_at=?2
              WHERE assignment_id=?1 AND state='active'",
            params![assignment.assignment_id.to_string(), stamp],
        )?;
        if submitted == 1 {
            self.record_manager_review_terminal_notice(assignment.assignment_id)?;
        }
        #[cfg(any(test, feature = "test-seam"))]
        manager_review_fault(ManagerReviewFault::BeforeReceiptCommit)?;
        tx.commit()?;
        Ok(ManagerReviewReceiptV1 {
            receipt_id,
            assignment_id: assignment.assignment_id,
            source_commit: observed.source_sha.clone(),
            verdict: request.verdict,
            request_fingerprint: fingerprint,
            created_at: DateTime::parse_from_rfc3339(&stamp)
                .map_err(|_| refused("manager_review_stored_timestamp"))?
                .with_timezone(&Utc),
            deduplicated: false,
        })
    }

    /// Single representation-neutral admission seam consumed by integration.
    /// The receipt is bound to its own completed invocation, the reviewer
    /// session and the custody generation (#3218), not to the session's
    /// current invocation: a later same-session turn (a nudge, a wake) that
    /// submits no new receipt and leaves source and custody alone cannot
    /// revoke an accepted, immutable receipt.
    /// Enrollment of this exact work/spec/source makes DB state authoritative;
    /// only never-enrolled sources delegate to the retained legacy projection.
    pub fn manager_v2_accepted_source(
        &self,
        config: &HarnessManagerConfigV1,
        work: &WorkRecord,
        source_sha: &str,
    ) -> Result<Option<Acceptance>> {
        if work.source_commit.as_deref() != Some(source_sha) || !canonical_sha(source_sha) {
            return Ok(None);
        }
        let enrolled = self.manager_review_enrolled(config, work, source_sha)?;
        if !enrolled {
            return Ok(work.acceptance.clone().filter(|acceptance| {
                acceptance.spec_revision == work.spec_revision
                    && acceptance.source_commit == source_sha
            }));
        }
        #[cfg(any(test, feature = "test-seam"))]
        manager_review_fault(ManagerReviewFault::BeforeAdmissionRead)?;
        let (project, epic) = (config.project_id.to_string(), work.epic_id.to_string());
        let key = ReviewKey {
            project_id: &project,
            epic_id: &epic,
            work_key: &work.key,
            spec_revision: work.spec_revision,
            source_sha,
        };
        let Some(found) = accepted_review_receipt(&self.conn, key)? else {
            return Ok(None);
        };
        #[cfg(any(test, feature = "test-seam"))]
        manager_review_fault(ManagerReviewFault::AfterReviewerTerminalObservation)?;
        Ok(Some(Acceptance {
            source_commit: source_sha.to_string(),
            spec_revision: work.spec_revision,
            evidence_digest: found.request_fingerprint,
            method: "db_review_receipt".into(),
            accepted_at: found.accepted_at,
        }))
    }

    pub fn manager_review_projection(
        &self,
        config: &HarnessManagerConfigV1,
        work: &WorkRecord,
    ) -> Result<Value> {
        let Some(source) = work.source_commit.as_deref() else {
            return Ok(json!({"mode":"legacy","current":null,"historical":[]}));
        };
        let accepted = self
            .manager_v2_accepted_source(config, work, source)?
            .is_some();
        self.manager_review_projection_with_accepted(config, work, accepted)
    }

    pub(crate) fn manager_review_projection_with_accepted(
        &self,
        config: &HarnessManagerConfigV1,
        work: &WorkRecord,
        accepted: bool,
    ) -> Result<Value> {
        let Some(source) = work.source_commit.as_deref() else {
            return Ok(json!({"mode":"legacy","current":null,"historical":[]}));
        };
        // #2939: the two halves of the CHECK-enforced partition (current,
        // superseded) are index searches; the unrestricted key scanned the table.
        let mut statement = self.conn.prepare_cached(REVIEW_PROJECTION_SQL)?;
        let raw = statement
            .query_map(
                params![
                    config.project_id.to_string(),
                    work.epic_id.to_string(),
                    work.key,
                    work.spec_revision,
                    MAX_ASSIGNMENTS_PER_WORK
                ],
                |row| {
                    let superseded_by = row.get::<_, Option<String>>(8)?;
                    Ok(json!({
                        "assignment_id":row.get::<_,String>(0)?,
                        "source_commit":row.get::<_,String>(1)?,
                        "state":row.get::<_,String>(2)?,
                        "row_version":row.get::<_,i64>(3)?,
                        "reviewer_session_id":row.get::<_,Option<String>>(4)?,
                        "reviewer_invocation_id":row.get::<_,Option<String>>(5)?,
                        "reviewer_custody_id":row.get::<_,Option<String>>(6)?,
                        "reviewer_custody_generation":row.get::<_,Option<i64>>(7)?,
                        "current":superseded_by.is_none(),
                        "superseded_by_assignment_id":superseded_by,
                        "failure_code":row.get::<_,Option<String>>(9)?,
                        "created_at":row.get::<_,String>(10)?,
                        "terminal_at":row.get::<_,Option<String>>(11)?,
                        "receipt_id":row.get::<_,Option<String>>(12)?,
                        "verdict":row.get::<_,Option<String>>(13)?,
                        "request_fingerprint":row.get::<_,Option<String>>(14)?,
                        "receipt_created_at":row.get::<_,Option<String>>(15)?,
                        "finding_count":row.get::<_,i64>(16)?,
                        "blocking_finding_count":row.get::<_,i64>(17)?,
                    }))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut current = None;
        let mut historical = Vec::new();
        for mut row in raw {
            let is_current = row["current"] == true && row["source_commit"] == source;
            row["eligible"] = json!(is_current && accepted);
            if is_current && current.is_none() {
                current = Some(row);
            } else {
                historical.push(row);
            }
        }
        Ok(json!({
            "mode":if current.is_some() || !historical.is_empty() {"db_native"} else {"legacy"},
            "source_commit":source,
            "accepted":accepted,
            "current":current,
            "historical":historical,
        }))
    }
}

/// #2939: whether any assignment (current or superseded) exists for one exact
/// work/spec/source. The table's CHECK makes `superseded_by_assignment_id IS
/// NULL` and `state='superseded'` an exact partition, so each half is an index
/// search (the current half through the partial `one_current` index). The
/// unrestricted key scanned the whole table once per work row of every pass.
const REVIEW_ENROLLED_SQL: &str = "SELECT EXISTS(SELECT 1 FROM manager_review_assignments
              WHERE project_id=?1 AND epic_id=?2 AND work_key=?3
                AND spec_revision=?4 AND source_sha=?5
                AND superseded_by_assignment_id IS NULL
             UNION ALL SELECT 1 FROM manager_review_assignments
              WHERE state='superseded' AND project_id=?1 AND epic_id=?2
                AND work_key=?3 AND spec_revision=?4 AND source_sha=?5)";

/// #2939: one work's assignments with their receipts, newest first; the same
/// two-index partition as [`REVIEW_ENROLLED_SQL`].
const REVIEW_PROJECTION_SQL: &str = "SELECT a.assignment_id,a.source_sha,a.state,a.row_version,
                    a.reviewer_session_id,a.reviewer_invocation_id,
                    a.reviewer_custody_id,a.reviewer_custody_generation,
                    a.superseded_by_assignment_id,a.failure_code,a.created_at,a.terminal_at,
                    r.receipt_id,r.verdict,r.request_fingerprint,r.created_at,
                    COALESCE((SELECT count(*) FROM manager_review_findings f
                              WHERE f.receipt_id=r.receipt_id),0),
                    COALESCE((SELECT count(*) FROM manager_review_findings f
                              WHERE f.receipt_id=r.receipt_id AND f.blocking=1),0)
               FROM (SELECT * FROM manager_review_assignments
                      WHERE project_id=?1 AND epic_id=?2 AND work_key=?3
                        AND spec_revision=?4 AND superseded_by_assignment_id IS NULL
                     UNION ALL SELECT * FROM manager_review_assignments
                      WHERE state='superseded' AND project_id=?1 AND epic_id=?2
                        AND work_key=?3 AND spec_revision=?4) a
               LEFT JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
              ORDER BY a.created_at DESC,a.assignment_id DESC LIMIT ?5";

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_core::review_scope::ReviewScopeBase;

    /// #2939: both review-assignment reads are index searches, never a scan
    /// of the table (once per work row of every manager pass before).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn review_assignment_reads_never_scan_the_table_2939() {
        let store = crate::store::Store::open_in_memory().unwrap();
        for sql in [REVIEW_ENROLLED_SQL, REVIEW_PROJECTION_SQL] {
            let mut statement = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let count = statement.parameter_count();
            let plan = statement
                .query_map(
                    rusqlite::params_from_iter((0..count).map(|_| rusqlite::types::Value::Null)),
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|step| step.contains("manager_review_assignments_one_current")),
                "{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|step| step.starts_with("SCAN manager_review_assignments")),
                "{plan:?}"
            );
        }
    }

    use rsi_common::types::SessionProvider;

    fn attempt_row(state: &str, launched: bool, has_receipt: bool) -> ReviewAttemptRow {
        ReviewAttemptRow {
            assignment_id: Uuid::new_v4(),
            state: state.into(),
            launched,
            superseded_by: None,
            created_at: "2026-01-01T00:00:00.000000000Z".into(),
            terminal_at: None,
            has_receipt,
            request: ReviewAllocationRequest {
                requester_session_id: Uuid::nil(),
                fence: ManagerFenceV2 {
                    scope_version: 1,
                    policy_version: 1,
                },
                query: String::new(),
                launch: ManagerLaunchChoiceV2 {
                    provider: SessionProvider::Claude,
                    model: "claude-sonnet-5".into(),
                    effort: None,
                },
                infra_retry_of: None,
                contributor_session_ids: Vec::new(),
                contributor_families: Vec::new(),
                unrelated_session_ids: Vec::new(),
                family_override_key: None,
                delta_of: None,
                finding_keys: vec![],
                topology_attempt_id: None,
                model_substitution: None,
                independence: ReviewIndependence::VendorFamily,
                issue_review: None,
                closing_round: false,
                remote_author: None,
                scope_base: None,
            },
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn voided_review_attempts_do_not_consume_rounds_even_with_a_receipt() {
        let rows = [
            attempt_row("cancelled", true, true),
            attempt_row("voided", true, true),
        ];
        assert!(counted_review_attempts(&rows, None).is_empty());

        let mut cancelled = attempt_row("cancelled", true, true);
        let mut active_retry = attempt_row("active", true, false);
        cancelled.superseded_by = Some(active_retry.assignment_id);
        active_retry.request.infra_retry_of = Some(cancelled.assignment_id);
        assert_eq!(
            counted_review_attempts(&[cancelled, active_retry], None).len(),
            1
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn receipt_missing_code_types_each_terminal_cause() {
        let cases = [
            // Interrupted (daemon restart / operator stop): invocation settles
            // failed/interrupted from the session status.
            (
                "failed",
                Some("interrupted"),
                SessionStatus::Interrupted,
                "manager_review_receipt_missing_interrupted",
            ),
            (
                "cancelled",
                Some("operator_cancelled"),
                SessionStatus::Interrupted,
                "manager_review_receipt_missing_interrupted",
            ),
            (
                "failed",
                Some("cancelled_after_restart"),
                SessionStatus::Failed,
                "manager_review_receipt_missing_interrupted",
            ),
            // Provider failure such as a 403 key-limit ends the session Failed.
            (
                "failed",
                Some("failed"),
                SessionStatus::Failed,
                "manager_review_receipt_missing_provider_failed",
            ),
            (
                "failed",
                Some("over_budget_actual_exceeded"),
                SessionStatus::Completed,
                "manager_review_receipt_missing_budget_exceeded",
            ),
            // Normal final turn that never submitted a receipt.
            (
                "completed",
                None,
                SessionStatus::Completed,
                "manager_review_receipt_missing_final_without_receipt",
            ),
            // Session observed terminal before invocation settlement.
            (
                "running",
                None,
                SessionStatus::Interrupted,
                "manager_review_receipt_missing_interrupted",
            ),
            (
                "running",
                None,
                SessionStatus::Failed,
                "manager_review_receipt_missing_provider_failed",
            ),
            (
                "running",
                None,
                SessionStatus::Completed,
                "manager_review_receipt_missing_final_without_receipt",
            ),
        ];
        for (status, class, session, expected) in cases {
            assert_eq!(
                receipt_missing_failure_code(status, class, session),
                Some(expected),
                "{status}/{class:?}/{session:?}"
            );
            assert!(expected.starts_with("manager_review_receipt_missing_"));
            assert!(expected.len() <= 128, "failure_code column bound");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn receipt_missing_code_keeps_final_without_receipt_even_after_tool_denials() {
        for (status, session) in [
            ("completed", SessionStatus::Completed),
            ("running", SessionStatus::Completed),
        ] {
            assert_eq!(
                receipt_missing_failure_code(status, None, session),
                Some("manager_review_receipt_missing_final_without_receipt")
            );
        }
        assert_eq!(
            receipt_missing_failure_code("failed", Some("interrupted"), SessionStatus::Interrupted),
            Some("manager_review_receipt_missing_interrupted")
        );
    }

    /// #878: a reviewer the daemon stopped at a dispatch checkpoint is review
    /// infrastructure, even when its Harness root already settled `completed`;
    /// a genuine final turn without a receipt still blames the reviewer, and a
    /// live session is still awaited.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn daemon_dispatch_stop_is_review_infrastructure_not_final_without_receipt_878() {
        let stop = "daemon_dispatch_failure:launch_dispatch_authority_revoked";
        for (status, class, session) in [
            ("completed", None, SessionStatus::Failed),
            ("completed", None, SessionStatus::Completed),
            ("running", None, SessionStatus::Failed),
            ("failed", Some("failed"), SessionStatus::Failed),
        ] {
            let code = review_end_failure_code(status, class, session, Some(stop));
            assert_eq!(
                code,
                Some("manager_review_receipt_missing_daemon_dispatch_failure"),
                "{status}/{class:?}/{session:?}"
            );
            assert!(is_infra_review_end(code.unwrap()));
        }
        for (stop_reason, session) in [
            (None, SessionStatus::Completed),
            (
                Some("provider_error:unclassified"),
                SessionStatus::Completed,
            ),
        ] {
            let code = review_end_failure_code("completed", None, session, stop_reason);
            assert_eq!(
                code,
                Some("manager_review_receipt_missing_final_without_receipt")
            );
            assert!(!is_infra_review_end(code.unwrap()));
        }
        assert_eq!(
            review_end_failure_code("running", None, SessionStatus::Running, Some(stop)),
            None
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn agy_invalid_model_selection_fails_the_review_without_an_infra_retry_8786() {
        let stop = crate::store_support::provider_defaults::AGY_INVALID_MODEL_SELECTION_STOP_REASON;
        for session in [SessionStatus::Failed, SessionStatus::Completed] {
            let code = review_end_failure_code("failed", Some("failed"), session, Some(stop));
            assert_eq!(code, Some("manager_review_provider_config_refused"));
            assert!(!is_infra_review_end(code.unwrap()));
        }
        let turn_failed = review_end_failure_code(
            "failed",
            Some("failed"),
            SessionStatus::Failed,
            Some("provider_error:agy_turn_failed"),
        );
        assert!(is_infra_review_end(turn_failed.unwrap()));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn receipt_missing_code_waits_while_review_is_live() {
        for session in [
            SessionStatus::Starting,
            SessionStatus::Running,
            SessionStatus::WaitingApproval,
        ] {
            assert_eq!(receipt_missing_failure_code("running", None, session), None);
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn reviewer_prompt_states_bounded_receipt_first_contract_before_query() {
        let assignment_id = Uuid::new_v4();
        let source = "a".repeat(40);
        let query = "CALLER-QUERY: also check rendering";
        let prompt = manager_review_launch_prompt(
            assignment_id,
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            3,
            query,
        );
        for clause in [
            format!("DB-native independent review assignment {assignment_id}."),
            format!("Review exact source {source} for manager work `product` revision 3."),
            "the budget bounds optional exploration only, never required checks".to_string(),
            "Required checks first: the fixed minimum".to_string(),
            "run the focused tests of the touched modules".to_string(),
            "when the caller request below carries a `Test evidence:` policy (every topology review does), that policy replaces running the tests"
                .to_string(),
            "do not run `scripts/scoped-test` (the `--dry-run` plan included)".to_string(),
            "Build-slot wait (#2271): a foreground test run queues for a build slot first".to_string(),
            "A wait over 10 minutes is an admission delay, not a test result and not a code finding".to_string(),
            "key starts with `infra_`".to_string(),
            format!("scripts/scoped-test --base <parent of {source}> --dry-run"),
            format!("review_scope {source} origin/rolling"),
            "Never take a merge-base SHA from the caller request as the diff base".to_string(),
            format!("Copy the source SHA exactly from this prompt (all 40 characters). If `git cat-file -e {source}` says the object is missing"),
            "A docs-only diff (it touches no `.rs`, `Cargo.toml`".to_string(),
            "its required checks are the static gates it is subject to, and a cargo test never makes it `blocked`"
                .to_string(),
            "plus every check the caller request below requires".to_string(),
            "Do all required checks before any optional exploration.".to_string(),
            "if required checks remain at the deadline, apply clause 5".to_string(),
            "Closeout budget: target 30 minutes and at most 150 tool calls".to_string(),
            "closeout deadline 60 minutes elapsed".to_string(),
            "This is a closeout rule, not a race: when you reach the target, stop optional work and submit"
                .to_string(),
            "At the closeout deadline, at tool-call budget exhaustion, or on any blocker, submit verdict `blocked`"
                .to_string(),
            "submit your receipt as soon as all required checks (fixed minimum and caller-required) are done"
                .to_string(),
            "Optional exploration only after the receipt is submitted".to_string(),
            "Never run destructive cleanup (rm -rf".to_string(),
            "Use cargo clean for build directories and leave scratch files in place".to_string(),
            "submit verdict `blocked` listing completed checks, unchecked required checks (including caller-required ones), and the reason"
                .to_string(),
            "Never end this invocation without a receipt.".to_string(),
            "regression versus the currently deployed binary (behaviour that worked there and no longer does), data loss, or a security hole. Name the concrete harm.".to_string(),
            "Use at most two review rounds; after the second, the manager decides how to resolve remaining blockers.".to_string(),
            "Submit `changes_requested` only when at least one finding is a BLOCKER".to_string(),
            "key `baseline`, severity `info`, `blocking: false` and summary `baseline: <40-character sha>`".to_string(),
            "review only the repair delta (the diff from the earlier reviewed commit to this source) plus whether each prior finding is fixed".to_string(),
        ] {
            assert!(
                prompt.contains(&clause),
                "missing clause: {clause}\n{prompt}"
            );
        }
        let contract = prompt.find("Review contract");
        let caller = prompt.find(query);
        assert!(
            matches!((contract, caller), (Some(contract), Some(caller)) if contract < caller),
            "fixed contract precedes caller query"
        );
        assert!(prompt.ends_with(query));
    }

    fn explicit_base(oid: &str) -> ReviewScopeBase {
        ReviewScopeBase::Explicit {
            reference: "origin/main".to_string(),
            oid: oid.to_string(),
            origin: rsid_core::review_scope::ScopeBaseOrigin::Conventional,
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn launch_prompt_names_the_explicit_base_when_rolling_is_absent_9413() {
        let source = "d".repeat(40);
        let oid = "a".repeat(40);
        let prompt = manager_review_launch_prompt(
            Uuid::new_v4(),
            &source,
            &explicit_base(&oid),
            "product",
            1,
            "q",
        );
        assert!(
            prompt.contains(&format!("review_scope {source} {oid}")),
            "{prompt}"
        );
        assert!(
            prompt.contains("No scoped-test plan is available"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Exception (#9413): this repository has no scoped-test plan"),
            "{prompt}"
        );
        assert!(
            prompt.contains("the receipt must state the selected base and its OID"),
            "{prompt}"
        );
        let rolling = manager_review_launch_prompt(
            Uuid::nil(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            1,
            "q",
        );
        assert!(rolling.contains(&format!("review_scope {source} origin/rolling")));
        assert!(!rolling.contains("No scoped-test plan is available"));
        assert!(!rolling.contains("#9413"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn the_allocation_request_replays_the_pinned_base_without_reading_a_repository_9413() {
        let source = "d".repeat(40);
        let pinned = "b".repeat(40);
        let mut request = attempt_row("reserved", false, false).request;
        request.scope_base = Some(explicit_base(&pinned));
        let json = serde_json::to_string(&request).unwrap();
        let restored: ReviewAllocationRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.scope_base, Some(explicit_base(&pinned)));
        let rolling = attempt_row("reserved", false, false).request;
        assert!(
            !serde_json::to_string(&rolling)
                .unwrap()
                .contains("scope_base")
        );
        let assignment = ReviewAssignment {
            assignment_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            epic_id: Uuid::new_v4(),
            manager_session_id: Uuid::new_v4(),
            scope_version: 1,
            work_key: "product".into(),
            spec_revision: 1,
            author_session_id: Uuid::new_v4(),
            source_sha: source.clone(),
            reviewer_session_id: None,
            reviewer_invocation_id: None,
            reviewer_custody_id: None,
            reviewer_custody_generation: None,
            action_operation_id: None,
            state: "reserved".into(),
            request: restored,
        };
        let fence = assignment.request.fence.clone();
        let control = review_allocation_request(
            assignment.assignment_id,
            &assignment,
            &fence,
            &assignment.pinned_scope_base(),
        );
        let ManagerActionV2::CreateSession { query, .. } = &control.operation else {
            panic!("a review allocation creates a session");
        };
        assert!(
            query.contains(&format!("review_scope {source} {pinned}")),
            "{query}"
        );
        assert_eq!(
            ReviewAssignment {
                request: rolling,
                ..assignment
            }
            .pinned_scope_base(),
            ReviewScopeBase::Rolling
        );
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    // #9413: a profile on the default branch declaring `integration`, published as origin/<integration>.
    fn init_repo(branch: &str, integration: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("repository");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| run_git(&dir, args);
        git(&["init", "-q", "-b", branch]);
        std::fs::create_dir(dir.join(".rsi")).unwrap();
        std::fs::write(
            dir.join(".rsi/project.toml"),
            format!("version = 1\n[integration]\nbranch = \"{integration}\"\nmode = \"queue\"\n"),
        )
        .unwrap();
        git(&["add", ".rsi/project.toml"]);
        git(&["commit", "-qm", "declare the integration branch"]);
        let default_tip = git(&["rev-parse", "HEAD"]);
        let default_ref = format!("refs/remotes/origin/{branch}");
        git(&["update-ref", &default_ref, &default_tip]);
        git(&["symbolic-ref", "refs/remotes/origin/HEAD", &default_ref]);
        std::fs::write(dir.join(format!("{integration}.txt")), integration).unwrap();
        git(&["add", &format!("{integration}.txt")]);
        git(&["commit", "-qm", "integration work"]);
        let integration_tip = git(&["rev-parse", "HEAD"]);
        git(&[
            "update-ref",
            &format!("refs/remotes/origin/{integration}"),
            &integration_tip,
        ]);
        git(&["reset", "-q", "--hard", &default_tip]);
        assert_ne!(default_tip, integration_tip);
        (root, dir)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn the_repository_base_prefers_the_declared_integration_branch_over_origin_head_9413() {
        let (_root, dir) = init_repo("main", "develop");
        let tip = |reference: &str| {
            let output = std::process::Command::new("git")
                .current_dir(&dir)
                .args(["rev-parse", reference])
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        assert!(matches!(
            review_scope_base_for_repository(&dir),
            ReviewScopeBase::Explicit { oid, reference, .. }
                if oid == tip("refs/remotes/origin/develop") && reference == "origin/develop"
        ));
        std::process::Command::new("git")
            .current_dir(&dir)
            .args(["update-ref", "refs/remotes/origin/rolling", &tip("HEAD")])
            .output()
            .unwrap();
        assert_eq!(
            review_scope_base_for_repository(&dir),
            ReviewScopeBase::Rolling
        );
    }

    // #9434: a profile declaring `rolling` on the default branch, with a local rolling ref and no origin/rolling.
    fn init_repo_declaring_local_rolling() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("repository");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| run_git(&dir, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir(dir.join(".rsi")).unwrap();
        std::fs::write(
            dir.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"rolling\"\nmode = \"queue\"\n",
        )
        .unwrap();
        git(&["add", ".rsi/project.toml"]);
        git(&["commit", "-qm", "declare rolling"]);
        let main_tip = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &main_tip]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        std::fs::write(dir.join("rolling.txt"), "rolling").unwrap();
        git(&["add", "rolling.txt"]);
        git(&["commit", "-qm", "integration work"]);
        let rolling_tip = git(&["rev-parse", "HEAD"]);
        git(&["branch", "rolling", &rolling_tip]);
        git(&["reset", "-q", "--hard", &main_tip]);
        assert_ne!(main_tip, rolling_tip);
        (root, dir)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn the_repository_base_reads_local_rolling_when_the_profile_declares_it_9434() {
        let (_root, dir) = init_repo_declaring_local_rolling();
        let rolling_tip = run_git(&dir, &["rev-parse", "refs/heads/rolling"]);
        let main_tip = run_git(&dir, &["rev-parse", "refs/heads/main"]);
        assert_ne!(main_tip, rolling_tip);
        let absent = std::process::Command::new("git")
            .current_dir(&dir)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/remotes/origin/rolling^{commit}",
            ])
            .output()
            .unwrap();
        assert!(
            !absent.status.success(),
            "the fixture has no origin/rolling"
        );
        assert_eq!(
            run_git(&dir, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
            "refs/remotes/origin/main"
        );
        let base = review_scope_base_for_repository(&dir);
        assert!(
            matches!(&base, ReviewScopeBase::Explicit { reference, oid, origin }
                if reference == "rolling"
                    && *oid == rolling_tip
                    && *origin == rsid_core::review_scope::ScopeBaseOrigin::Integration),
            "{base:?}"
        );
    }

    // #9434: a read that stalls is killed and reaped at the deadline, so no reader process outlives it.
    #[cfg(unix)]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn a_stalled_review_base_read_is_killed_and_reaped_at_the_deadline_9434() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("reader.pid");
        let mut stall = std::process::Command::new("sh");
        stall
            .env("PID_FILE", &pid_file)
            .args(["-c", "printf %s $$ > \"$PID_FILE\"; exec sleep 60"]);
        let started = std::time::Instant::now();
        assert_eq!(
            review_base_git_line(root.path(), &[], std::time::Duration::from_secs(1), stall),
            None
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the read returned at its deadline"
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("the stalled read published its pid")
            .trim()
            .parse()
            .expect("a pid");
        let gone = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(25));
            !process_is_alive(pid)
        });
        assert!(gone, "stalled read {pid} outlived its deadline");
    }

    #[cfg(unix)]
    fn process_is_alive(pid: i32) -> bool {
        !matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        )
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn reviewer_contract_limits_command_guard_findings_to_plain_forms_7690() {
        let source = "c".repeat(40);
        let prompt = manager_review_launch_prompt(
            Uuid::new_v4(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            1,
            "q",
        );
        let (contract, _) = prompt
            .split_once("Caller request:")
            .expect("the contract precedes the caller request");
        for clause in [
            "filesystem isolation (`worker_fs_isolation`), not shell parsing, is the security boundary",
            "check regressions and plain forms only",
            "is not a security hole and not a finding of either tier, even when the baseline refuses it",
            "leave it out of the receipt and file no Issue",
            "A plain command the change newly allows or newly refuses",
            "a plain form the baseline already misses is a FOLLOW-UP",
        ] {
            assert!(
                contract.contains(clause),
                "missing clause: {clause}\n{contract}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn complete_reviewer_prompt_is_budgeted_at_request_time_8277() {
        let source = "a".repeat(40);
        let fixed = review_launch_query(
            Uuid::nil(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            3,
            None,
            &[],
            "x",
        )
        .len()
            - 1;
        let largest = REVIEW_LAUNCH_QUERY_MAX - fixed;
        let at_limit = "q".repeat(largest);
        review_launch_budget_check(
            "product",
            3,
            &source,
            &ReviewScopeBase::Rolling,
            None,
            &[],
            &at_limit,
        )
        .expect("the largest query that fits is admitted");
        let prompt = review_launch_query(
            Uuid::new_v4(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            3,
            None,
            &[],
            &at_limit,
        );
        assert_eq!(prompt.len(), REVIEW_LAUNCH_QUERY_MAX);
        assert!(rsi_common::harness_manager_v2::text(&prompt, REVIEW_LAUNCH_QUERY_MAX).is_ok());

        let one_over = "q".repeat(largest + 1);
        let error = review_launch_budget_check(
            "product",
            3,
            &source,
            &ReviewScopeBase::Rolling,
            None,
            &[],
            &one_over,
        )
        .expect_err("one byte over is refused");
        assert!(
            error.to_string().contains(
                "manager_review_query_too_large: the complete reviewer prompt would be 32769 bytes"
            ),
            "{error}"
        );

        let caller_maximum = "q".repeat(25_000);
        let error = review_launch_budget_check(
            "product",
            3,
            &source,
            &ReviewScopeBase::Rolling,
            None,
            &[],
            &caller_maximum,
        )
        .expect_err("the shared guidance leaves less than the caller maximum");
        assert!(
            error
                .to_string()
                .contains("shorten the caller query by at least"),
            "{error}"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn delta_preface_counts_against_the_reviewer_prompt_budget_8277() {
        let source = "b".repeat(40);
        let prior = Uuid::new_v4();
        let keys: Vec<String> = (0..MANAGER_REVIEW_MAX_FINDINGS)
            .map(|i| format!("{i:0>64}"))
            .collect();
        let plain = review_launch_query(
            Uuid::nil(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            3,
            None,
            &[],
            "x",
        )
        .len()
            - 1;
        let delta = review_launch_query(
            Uuid::nil(),
            &source,
            &ReviewScopeBase::Rolling,
            "product",
            3,
            Some(prior),
            &keys,
            "x",
        )
        .len()
            - 1;
        assert!(delta > plain + 4_000, "{delta} {plain}");
        let fits = "q".repeat(REVIEW_LAUNCH_QUERY_MAX - delta);
        review_launch_budget_check(
            "product",
            3,
            &source,
            &ReviewScopeBase::Rolling,
            Some(prior),
            &keys,
            &fits,
        )
        .expect("a delta query that fits is admitted");
        let over = "q".repeat(REVIEW_LAUNCH_QUERY_MAX - delta + 1);
        assert!(
            review_launch_budget_check(
                "product",
                3,
                &source,
                &ReviewScopeBase::Rolling,
                Some(prior),
                &keys,
                &over
            )
            .is_err()
        );
        assert!(
            review_launch_budget_check(
                "product",
                3,
                &source,
                &ReviewScopeBase::Rolling,
                None,
                &[],
                &over
            )
            .is_ok()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-02"))]
    #[test]
    fn ranked_review_candidates_excludes_subscription_covered_openrouter_and_prefers_glm_9223() {
        let store = crate::store::Store::open_in_memory().unwrap();
        let choice = |provider, model: &str| ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: None,
        };
        let effective = vec![
            choice(SessionProvider::Claude, "claude-opus-5-5"),
            choice(SessionProvider::Codex, "gpt-6.2-sol"),
            choice(SessionProvider::Antigravity, "gemini-4-carbon-high"),
            choice(SessionProvider::OpenRouter, "google/gemini-4-carbon"),
            choice(SessionProvider::OpenRouter, "openai/gpt-6.2-sol"),
            choice(SessionProvider::OpenRouter, "anthropic/claude-haiku-5.5"),
            choice(SessionProvider::OpenRouter, "deepseek/deepseek-v4.1-flash"),
            choice(SessionProvider::OpenRouter, "z-ai/glm-5.3"),
        ];
        let ranked = ranked_review_candidates(&store, effective).unwrap();
        let openrouter: Vec<&str> = ranked
            .iter()
            .filter(|c| c.provider == SessionProvider::OpenRouter)
            .map(|c| c.model.as_str())
            .collect();
        assert_eq!(
            openrouter,
            vec!["z-ai/glm-5.3", "deepseek/deepseek-v4.1-flash"]
        );

        let without_antigravity = vec![
            choice(SessionProvider::Claude, "claude-opus-5-5"),
            choice(SessionProvider::OpenRouter, "deepseek/deepseek-v4.1-flash"),
            choice(SessionProvider::OpenRouter, "google/gemini-4-carbon"),
            choice(SessionProvider::OpenRouter, "z-ai/glm-5.3"),
        ];
        let ranked_no_agy = ranked_review_candidates(&store, without_antigravity).unwrap();
        let openrouter_no_agy: Vec<&str> = ranked_no_agy
            .iter()
            .filter(|c| c.provider == SessionProvider::OpenRouter)
            .map(|c| c.model.as_str())
            .collect();
        assert_eq!(
            openrouter_no_agy,
            vec![
                "google/gemini-4-carbon",
                "z-ai/glm-5.3",
                "deepseek/deepseek-v4.1-flash",
            ]
        );
    }
}
