//! `AgentCheckLandingCandidate` (#2310): one read that tells a manager whether
//! a worker's verification job covers the commit it is about to enqueue.
//!
//! The manager used to read `agent_jobs` with raw SQL to answer four
//! questions before `AgentEnqueueLandingSource`: did the job finish, did its
//! receipt head equal the source commit, did it report new failures, and
//! which reds were already in the baseline. This verb answers them from the
//! job's typed `scoped_test` receipt and the daemon's own scope rules.
//!
//! Two kinds of "no" are kept apart on purpose:
//!
//! - a **call refusal** (`candidate_*` as the whole error text) means the
//!   caller may not ask, or the target is unknown/out of scope (the two look
//!   the same, so the verb is no oracle for foreign sessions or jobs);
//! - a **verdict refusal** (`ok: false` with `refusal` in the result) means
//!   the call worked and the candidate is not yet verified. The result still
//!   carries every fact a manager needs to decide.

use crate::agent_jobs::{AgentJobV1, JOB_ADMISSION_TIMED_OUT, JOB_START_TIMED_OUT, JobState};
use rsi_scoped_receipt::{Failure, Receipt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Call refusals (the whole `InvalidParam`/`PolicyDenied` text).
pub const CANDIDATE_INVALID_REQUEST: &str = "candidate_invalid_request";
/// The caller is not the appointed manager, a portfolio seat or an Epic lead.
pub const CANDIDATE_NOT_AUTHORIZED: &str = "candidate_not_authorized";
/// The job or session is unknown or outside the caller's scope (identical).
pub const CANDIDATE_NOT_FOUND: &str = "candidate_not_found";
/// The whole `candidate_not_found` refusal text (kaizen #254): the code, then
/// the fix. Static and identical for an unknown and an out-of-scope job or
/// session, so it is no oracle for foreign jobs. The fix names the mistake a
/// manager made twice: padding an 8-hex prefix with zeros into a UUID-shaped
/// id, which is then looked up as that (nonexistent) id.
pub const CANDIDATE_NOT_FOUND_REFUSAL: &str = "candidate_not_found: no job or session in your reach matches; send the full job id as AgentWorkerRoster latest_job.job_id shows it, or its first 8+ hex characters as they are (never padded with zeros into a UUID), or omit job_id and name the worker's source_session_id";
// #8712: the candidate_not_found refusal when the satellite attestation fallback found nothing usable, naming the missing part.
#[must_use]
pub fn candidate_not_found_attestation_refusal(
    miss: &crate::satellite_attestation::AttestationMissV1,
) -> String {
    format!(
        "{CANDIDATE_NOT_FOUND_REFUSAL}; satellite attestation: {}",
        miss.detail()
    )
}
/// A job-id prefix names more than one job inside the caller's scope.
pub const CANDIDATE_JOB_ID_AMBIGUOUS: &str = "candidate_job_id_ambiguous";

/// Verdict refusals (`result.refusal` when `ok` is false), most blocking first.
/// No `scoped_test` job exists for the session yet.
pub const CANDIDATE_NO_VERIFICATION_JOB: &str = "candidate_no_verification_job";
/// The job is still queued or running.
pub const CANDIDATE_JOB_NOT_TERMINAL: &str = "candidate_job_not_terminal";
/// The job never got a build slot or start in time (`job_admission_timed_out`
/// or `job_start_timed_out`): it verified nothing, resubmit it.
pub const CANDIDATE_ADMISSION_TIMEOUT: &str = "candidate_admission_timeout";
/// The job is not a `scoped_test` run, or it left no receipt.
pub const CANDIDATE_RECEIPT_MISSING: &str = "candidate_receipt_missing";
/// Candidate/sandbox tools (and legacy jobs without daemon provenance) are
/// tool-under-test evidence, not trusted verification.
pub const CANDIDATE_TOOL_UNTRUSTED: &str = "candidate_tool_untrusted";
/// The run failed (or was lost) before the baseline comparison could name its
/// reds, so a failure cannot be called old.
pub const CANDIDATE_JOB_NOT_GREEN: &str = "candidate_job_not_green";
/// The receipt lists failures that are not baseline reds.
pub const CANDIDATE_NEW_FAILURES: &str = "candidate_new_failures";
/// The installed generic runner predates the required contract.
pub const CANDIDATE_RUNNER_CONTRACT_STALE: &str = "candidate_runner_contract_stale";
/// The generic runner selected packages but did not complete a test.
pub const CANDIDATE_ZERO_TESTS: &str = "candidate_zero_tests";
// #8674: the same string as the runner's failure class and the review snapshot's reason.
pub const CANDIDATE_WARNING_GATE_FAILED: &str = "warning_gate_failed";
/// The receipt head is not the source commit. `docs_only_delta` says whether
/// the commits between them touch documentation only.
pub const CANDIDATE_HEAD_MISMATCH: &str = "candidate_head_mismatch";
pub const CANDIDATE_PROFILE_STALE: &str = "candidate_profile_stale";
pub const CANDIDATE_NO_COMMANDS: &str = "candidate_no_verification_commands";
/// The candidate no longer merges onto `origin/rolling` (#348): the receipt's
/// `merges_cleanly_onto_rolling` is false at the verified head, or a fresh
/// trial merge of `source_commit` onto the current rolling tip conflicts.
/// `conflict_paths` names the files. The worker merges `origin/rolling` (no
/// rebase), resolves, pushes and reruns one `scoped_test`.
pub const CANDIDATE_CONFLICTS_WITH_ROLLING: &str = "candidate_conflicts_with_rolling";
/// A stale generic receipt requires a conclusive fresh merge probe.
pub const CANDIDATE_MERGE_PROBE_INCONCLUSIVE: &str = "candidate_merge_probe_inconclusive";
// #8574: the clean trial merge changes more paths than the lander accepts.
pub const CANDIDATE_PATH_COUNT_OVER_BOUND: &str = "candidate_path_count_over_bound";

/// Apply a fresh probe, requiring proof for a generic receipt on an advanced target.
pub fn apply_candidate_merge(
    result: &mut AgentCheckLandingCandidateResultV1,
    receipt: Option<&serde_json::Value>,
    onto: Option<&str>,
    probe: &RollingMergeProbe,
) {
    result.apply_rolling_merge(probe);
    if result.ok
        && matches!(probe, RollingMergeProbe::Unknown)
        && let Some(receipt) = receipt
        && receipt["runner"].as_str() == Some("generic_cargo")
        && let Some(onto) = onto
        && receipt["base"].as_str() != Some(onto)
    {
        result.refuse(
            CANDIDATE_MERGE_PROBE_INCONCLUSIVE,
            "the fresh merge probe could not prove a clean merge onto the current integration target; retry AgentCheckLandingCandidate when the repository and probe are available",
        );
    }
}

/// A job id may be abbreviated to this many hex characters.
pub const CANDIDATE_JOB_PREFIX_MIN: usize = 8;
/// At most this many non-documentation paths of the head delta are returned.
pub const CANDIDATE_DELTA_PATHS_MAX: usize = 10;
/// At most this many failures per list are returned (the totals stay exact).
pub const CANDIDATE_FAILURES_MAX: usize = 50;
/// At most this many conflicted paths are returned (the receipt records 32).
pub const CANDIDATE_CONFLICT_PATHS_MAX: usize = 32;
/// Named `selected_not_run` filters a candidate result carries (#6814).
pub const CANDIDATE_SELECTED_NOT_RUN_MAX: usize = 8;

/// What a fresh trial merge of the candidate onto the current rolling tip found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollingMergeProbe {
    /// The merge is clean.
    Clean,
    /// The merge conflicts on these paths (possibly empty when git names none).
    Conflict(Vec<String>),
    /// The probe could not run (no rolling ref, a missing object, a timeout).
    Unknown,
    /// #8574: clean, but over the lander path bound; `exact` is false when the count stopped at the bound plus one.
    OverPathBound { count: usize, exact: bool },
}

/// #8574: the one refusal text for a candidate over the lander's path bound.
#[must_use]
pub fn path_count_over_bound_reason(count: usize, exact: bool) -> String {
    let limit = crate::rolling_queue::LANDING_MAX_CHANGED_PATHS;
    let at_least = if exact { "" } else { "at least " };
    format!(
        "{CANDIDATE_PATH_COUNT_OVER_BOUND}: the clean merge onto the rolling tip changes {at_least}{count} paths, over the lander bound of {limit}; split the change into chained slices of at most {limit} paths each"
    )
}

/// Strict request. Name the job, the worker session, or both (then the job
/// must belong to that session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCheckLandingCandidateRequestV1 {
    /// A job id, or a prefix of at least [`CANDIDATE_JOB_PREFIX_MIN`] hex
    /// characters that is unique inside your scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The worker session that ran the verification. Without `job_id`, the
    /// newest `scoped_test` job whose receipt head is `source_commit` (else
    /// the newest `scoped_test` job) owned by this session is checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<Uuid>,
    /// The full lowercase 40-hex commit you would enqueue.
    pub source_commit: String,
}

impl AgentCheckLandingCandidateRequestV1 {
    /// # Errors
    /// `candidate_invalid_request` for a malformed commit or job id, a nil
    /// session id, or a request naming neither a job nor a session.
    pub fn validate(&self) -> Result<(), &'static str> {
        let commit_ok = self.source_commit.len() == 40
            && self
                .source_commit
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        let job_ok = self.job_id.as_deref().is_none_or(valid_job_id_text);
        let session_ok = self.source_session_id.is_none_or(|id| !id.is_nil());
        if !commit_ok
            || !job_ok
            || !session_ok
            || (self.job_id.is_none() && self.source_session_id.is_none())
        {
            return Err(CANDIDATE_INVALID_REQUEST);
        }
        Ok(())
    }
}

/// A full job id or a lowercase hex prefix of at least
/// [`CANDIDATE_JOB_PREFIX_MIN`] hex characters; hyphens (as a UUID shows them)
/// are allowed and ignored.
fn valid_job_id_text(text: &str) -> bool {
    text.len() <= 36
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        && (CANDIDATE_JOB_PREFIX_MIN..=32).contains(&job_id_hex(text).len())
}

/// The hex digits of a job-id prefix: what the store compares with the
/// stored id text without its hyphens.
#[must_use]
pub fn job_id_hex(text: &str) -> String {
    text.chars().filter(|c| *c != '-').collect()
}

/// One failing test, as the `scoped_test` receipt names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateFailureV1 {
    #[serde(default)]
    pub package: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub test: String,
}

/// One package's outcome in the receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePackageV1 {
    pub package: String,
    pub status: String,
    pub completed: u64,
}

/// Advisory per-package test floor evidence from a scoped receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateTestExecutionV1 {
    pub package: String,
    pub status: String,
    pub reason: String,
    pub completed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runnable_tests_observed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

/// A package whose changed files only another OS compiles (#6220): the run
/// compiled and warning-checked them on its host but no test there could
/// execute them. Never a pass; native evidence or a manager acceptance is due.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePlatformUntestableV1 {
    #[serde(default)]
    pub package: String,
    /// `platform_untestable` when every changed file of the package is gated,
    /// else the verdict of its host-testable changes.
    pub status: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub compiles_on: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateDeferredLaneV1 {
    pub lane: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_file: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidatePlatformUnresolvedV1 {
    pub filter: String,
    pub host: String,
    pub reason: String,
}

/// #6814: the receipt's `selected_not_run`: selected filters whose listing
/// matched tests but executed none (a time-box cut, for example). Advisory:
/// named in `detail`, it adds no refusal (the merge-queue gate runs them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSelectedNotRunV1 {
    #[serde(default)]
    pub filters: u64,
    #[serde(default)]
    pub tests: u64,
    /// The largest such filters, as the receipt names them.
    #[serde(default)]
    pub named: Vec<CandidateSelectedFilterV1>,
}

/// One selected filter that executed no test.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSelectedFilterV1 {
    pub filter: String,
    #[serde(default)]
    pub selected: u64,
    #[serde(default)]
    pub executed: u64,
    /// #8711: why it ran nothing: `budget` (the lane was cut) or `filtered`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// A candidate-copy run retained alongside the trusted rolling verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateToolEvidenceV1 {
    pub job_id: Uuid,
    pub scoped_tool: Option<crate::agent_jobs::ScopedToolProvenanceV1>,
}

/// What a manager needs to decide whether to enqueue `source_commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCheckLandingCandidateResultV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_verification: Option<crate::agent_jobs::ProfileVerificationV1>,
    /// True only when a finished `scoped_test` job's receipt head is
    /// `source_commit` and it reports no new failure.
    pub ok: bool,
    /// The verdict refusal when `ok` is false (`candidate_*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// One line saying what to do next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub source_commit: String,
    /// The session that owns the checked job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_owner_session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The job's own refusal (for example `job_admission_timed_out`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_refusal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// The commit the job verified, as its receipt records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_head: Option<String>,
    /// Daemon-written identity of the selected tool; never receipt.tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_tool: Option<crate::agent_jobs::ScopedToolProvenanceV1>,
    /// Hub #5711: the job ran an older landed rolling ancestor's tool because
    /// the daemon could not prove the rolling tip's (a stamp-spec change not
    /// yet deployed). Names the revision used and the tip it is behind; the
    /// lander still enforces the guards that tool predates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_rolling: Option<crate::agent_jobs::BehindRollingV1>,
    /// When another job supplied trusted verification, retain the requested
    /// candidate-tool run as tool-under-test evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_under_test: Option<CandidateToolEvidenceV1>,
    /// The scoped receipt's failure classification, independent of the red verdict (#516).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    /// Static guards executed by the verification job, including diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_guards: Option<serde_json::Map<String, serde_json::Value>>,
    pub head_matches: bool,
    /// When the receipt head is not `source_commit`: whether every path that
    /// differs between them is documentation (see [`is_docs_path`]). Absent
    /// when the heads match or the delta could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_only_delta: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_files: Option<u32>,
    /// Up to [`CANDIDATE_DELTA_PATHS_MAX`] delta paths that are not documentation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delta_code_paths: Vec<String>,
    /// Failures that are not baseline reds; `null` when the baseline
    /// comparison did not complete or the run never reached it.
    pub new_failures: Option<Vec<CandidateFailureV1>>,
    #[serde(default)]
    pub new_failures_total: u32,
    /// Failures that also fail on the base (the landing gate excuses them).
    pub baseline_reds: Vec<CandidateFailureV1>,
    #[serde(default)]
    pub baseline_reds_total: u32,
    /// Completed tests, summed over the receipt's packages.
    pub tests_completed: u64,
    pub packages: Vec<CandidatePackageV1>,
    /// `precise`, or `targeted_subset` when the plan was bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// True when the receipt says the merge-queue gate covers what the run left out.
    pub gate_covers_rest: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_tests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_tests: Option<u64>,
    /// Per-package floor evidence, including `unverified` owners. Advisory:
    /// projecting this field adds no candidate refusal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_execution: Vec<CandidateTestExecutionV1>,
    /// The receipt's `platform_untestable` packages (#6220); named in `detail`
    /// when the candidate is otherwise verified.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_untestable: Vec<CandidatePlatformUntestableV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_lanes: Vec<CandidateDeferredLaneV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_unresolved: Vec<CandidatePlatformUnresolvedV1>,
    /// The receipt's `selected_not_run` (#6814); named in `detail` when the
    /// candidate is otherwise verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_not_run: Option<CandidateSelectedNotRunV1>,
    /// The receipt's uncertainty marker (for example `broad_observers`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertain: Option<String>,
    /// The receipt's stale-base note: reds already present at the branch point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_base: Option<String>,
    /// The receipt's trial merge of its head onto `origin/rolling` at job end
    /// (#348): `Some(false)` means the verified commit no longer merges. Absent
    /// for a receipt that predates the field, and `null` when git could not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merges_cleanly_onto_rolling: Option<bool>,
    /// The receipt's conflicted paths (at most [`CANDIDATE_CONFLICT_PATHS_MAX`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_paths: Vec<String>,
    /// A fresh trial merge of `source_commit` onto the current `origin/rolling`:
    /// `Some(true)` clean, `Some(false)` conflicts, absent when it did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merges_cleanly_onto_rolling_now: Option<bool>,
    /// The paths the fresh trial merge conflicts on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_paths_now: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub satellite_attestation: Option<crate::satellite_attestation::AcceptedAttestationV1>,
}

impl AgentCheckLandingCandidateResultV1 {
    /// Laptop #1051: the result for a commit the hub holds no job for but a
    /// satellite daemon's attestation was accepted for. `ok` is true: the
    /// receipt half of the verdict is the satellite daemon's, which the hub
    /// verified against the peer's pin; the fresh trial merge onto rolling is
    /// the caller's own probe, not this result's.
    #[must_use]
    pub fn satellite_attested(
        source_commit: &str,
        attestation: &crate::satellite_attestation::AcceptedAttestationV1,
    ) -> Self {
        let mut result = Self::empty(source_commit);
        result.ok = true;
        result.head_matches = true;
        result.job_id = Some(attestation.job_id);
        result.job_kind = Some("scoped_test".to_owned());
        result.job_state = Some("succeeded".to_owned());
        result.exit_code = Some(0);
        result.receipt_head = Some(attestation.receipt_head.clone());
        result.detail = Some(
            "verified by a satellite daemon's attested scoped_test receipt (green, rolling tool, exact head, from the peer's pinned installation); the hub holds no job for it, and the merge-queue gate still runs every derived test"
                .to_owned(),
        );
        result.satellite_attestation = Some(attestation.clone());
        result
    }

    /// The result for a session with no `scoped_test` job.
    #[must_use]
    pub fn no_job(source_commit: &str, owner: Option<Uuid>) -> Self {
        let mut result = Self::empty(source_commit);
        result.job_owner_session_id = owner;
        result.refuse(
            CANDIDATE_NO_VERIFICATION_JOB,
            "no scoped_test job exists for this session: have the worker submit one",
        );
        result
    }

    fn empty(source_commit: &str) -> Self {
        Self {
            profile_verification: None,
            ok: false,
            refusal: None,
            detail: None,
            source_commit: source_commit.to_owned(),
            job_owner_session_id: None,
            job_id: None,
            job_kind: None,
            job_state: None,
            exit_code: None,
            job_refusal: None,
            finished_at: None,
            receipt_head: None,
            scoped_tool: None,
            behind_rolling: None,
            tool_under_test: None,
            failure_class: None,
            static_guards: None,
            head_matches: false,
            docs_only_delta: None,
            delta_files: None,
            delta_code_paths: Vec::new(),
            new_failures: None,
            new_failures_total: 0,
            baseline_reds: Vec::new(),
            baseline_reds_total: 0,
            tests_completed: 0,
            packages: Vec::new(),
            plan: None,
            gate_covers_rest: false,
            selected_tests: None,
            run_tests: None,
            test_execution: Vec::new(),
            platform_untestable: Vec::new(),
            deferred_lanes: Vec::new(),
            platform_unresolved: Vec::new(),
            selected_not_run: None,
            uncertain: None,
            stale_base: None,
            merges_cleanly_onto_rolling: None,
            conflict_paths: Vec::new(),
            merges_cleanly_onto_rolling_now: None,
            conflict_paths_now: Vec::new(),
            satellite_attestation: None,
        }
    }

    /// Fold the rolling-merge facts into the verdict. A fresh probe of
    /// `source_commit` wins over the receipt; without one, the receipt counts
    /// only while its head is `source_commit`. A conflict turns an otherwise
    /// verified candidate into the `candidate_conflicts_with_rolling` refusal
    /// (lowest precedence: it never hides an earlier blocker), and a clean fresh
    /// probe lifts that refusal when only a stale receipt raised it.
    pub fn apply_rolling_merge(&mut self, fresh: &RollingMergeProbe) {
        if let RollingMergeProbe::OverPathBound { count, exact } = fresh {
            self.apply_rolling_merge(&RollingMergeProbe::Clean);
            if self.ok {
                self.refuse(
                    CANDIDATE_PATH_COUNT_OVER_BOUND,
                    &path_count_over_bound_reason(*count, *exact),
                );
            }
            return;
        }
        match fresh {
            RollingMergeProbe::Clean | RollingMergeProbe::OverPathBound { .. } => {
                self.merges_cleanly_onto_rolling_now = Some(true);
                self.conflict_paths_now.clear();
            }
            RollingMergeProbe::Conflict(paths) => {
                self.merges_cleanly_onto_rolling_now = Some(false);
                self.conflict_paths_now = bounded_paths(paths);
            }
            RollingMergeProbe::Unknown => {}
        }
        let conflict = match self.merges_cleanly_onto_rolling_now {
            Some(false) => Some((&self.conflict_paths_now, "now")),
            Some(true) => None,
            None if self.head_matches && self.merges_cleanly_onto_rolling == Some(false) => {
                Some((&self.conflict_paths, "at the end of the verification job"))
            }
            None => None,
        };
        let Some((paths, when)) = conflict else {
            if self.refusal.as_deref() == Some(CANDIDATE_CONFLICTS_WITH_ROLLING) {
                self.lift_rolling_conflict();
            }
            return;
        };
        let mut reason = conflict_reason(paths, when);
        if self.failure_class.as_deref()
            == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_MERGE_DRIFT)
        {
            // #1000: the run was green and lost only to rolling moving.
            reason.push_str(
                "; the run is typed `merge_drift` (green, but rolling moved) and does not count toward the worker's two-run limit",
            );
        }
        let blocked_earlier = self
            .refusal
            .as_deref()
            .is_some_and(|code| code != CANDIDATE_CONFLICTS_WITH_ROLLING);
        if blocked_earlier {
            return;
        }
        self.refuse(CANDIDATE_CONFLICTS_WITH_ROLLING, &reason);
    }

    /// The conflict refusal no longer applies: the candidate is verified.
    fn lift_rolling_conflict(&mut self) {
        self.ok = true;
        self.refusal = None;
        self.detail = Some(self.verified_detail());
    }

    fn verified_detail(&self) -> String {
        // Hub #6946: a gate-covered run names the packages it left `not run`
        // (a compile-only dependent left to the gate's reverse-dependent check,
        // #6642), whatever its plan: a `precise` plan defers them too.
        let left_to_gate = if self.gate_covers_rest {
            self.packages
                .iter()
                .filter(|package| matches!(package.status.as_str(), "not run" | "incomplete"))
                .count()
        } else {
            0
        };
        let subset = self.plan.as_deref() == Some("targeted_subset") && self.gate_covers_rest;
        let mut detail = format!(
            "verified at source_commit{}",
            match (subset, left_to_gate) {
                (true, 0) => {
                    " (bounded subset; the merge-queue gate covers the rest)".to_owned()
                }
                (true, n) => format!(
                    " (bounded subset; the merge-queue gate covers the rest; {n} package(s) `not run` or `incomplete`, left to it)"
                ),
                (false, 0) => String::new(),
                (false, n) => format!(
                    " ({n} dependent package(s) `not run` or `incomplete`; the merge-queue gate covers them)"
                ),
            }
        );
        if !self.platform_untestable.is_empty() {
            let named: Vec<String> = self
                .platform_untestable
                .iter()
                .map(|entry| {
                    if let Some(filter) = &entry.filter {
                        return format!(
                            "{} [{}] ({filter}; {})",
                            entry.package,
                            entry.status,
                            entry.files.join(", ")
                        );
                    }
                    format!(
                        "{} [{}] ({}; compiles only on {})",
                        entry.package,
                        entry.status,
                        entry.files.join(", "),
                        entry.compiles_on.join("/")
                    )
                })
                .collect();
            detail.push_str(&format!(
                "; platform_untestable on this {} host, compiled and warning-checked but no test ran: {}. Not a pass: get native test evidence from that platform or accept it explicitly",
                self.platform_untestable
                    .first()
                    .map_or("", |entry| entry.host.as_str()),
                named.join("; ")
            ));
        }
        if let Some(cut) = self.selected_not_run.as_ref().filter(|cut| cut.filters > 0) {
            let named: Vec<String> = cut
                .named
                .iter()
                .map(|f| {
                    let why = if f.reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", f.reason)
                    };
                    format!(
                        "{} [{} selected, {} executed{}]",
                        f.filter, f.selected, f.executed, why
                    )
                })
                .collect();
            let more = cut.filters.saturating_sub(named.len() as u64);
            detail.push_str(&format!(
                "; selected_not_run: {} selected filter(s) ({} tests) executed no test: {}{}",
                cut.filters,
                cut.tests,
                named.join(", "),
                if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                }
            ));
        }
        detail
    }

    pub fn refuse(&mut self, code: &str, detail: &str) {
        self.ok = false;
        self.refusal = Some(code.to_owned());
        self.detail = Some(detail.to_owned());
    }

    /// #8406: the refusal the merge queue batches on: `candidate_new_failures` whenever the receipt names one, whichever refusal outranks it in the verdict.
    #[must_use]
    pub fn queue_refusal(&self) -> Option<&str> {
        let names_new_failure = self
            .new_failures
            .as_ref()
            .is_some_and(|failures| !failures.is_empty());
        if !self.ok && names_new_failure {
            Some(CANDIDATE_NEW_FAILURES)
        } else {
            self.refusal.as_deref()
        }
    }

    /// The delta between the receipt head and the source commit was too large
    /// to read (`why`: a cap or the deadline, #2344). Fails closed:
    /// `docs_only_delta` stays unset and the detail says why.
    pub fn set_delta_too_large(&mut self, why: &str) {
        if self.refusal.as_deref() == Some(CANDIDATE_HEAD_MISMATCH) {
            self.detail = Some(format!(
                "the receipt head is not source_commit and the delta was too large to classify ({why}): treat it as code and have the worker rerun scoped_test at source_commit"
            ));
        }
    }

    /// Record what differs between the receipt head and the source commit.
    /// `paths` is the full `git diff --name-only` list.
    pub fn set_delta(&mut self, paths: &[String]) {
        let code: Vec<&String> = paths.iter().filter(|path| !is_docs_path(path)).collect();
        self.delta_files = Some(u32::try_from(paths.len()).unwrap_or(u32::MAX));
        self.docs_only_delta = Some(code.is_empty());
        self.delta_code_paths = code
            .into_iter()
            .take(CANDIDATE_DELTA_PATHS_MAX)
            .cloned()
            .collect();
        if self.refusal.as_deref() == Some(CANDIDATE_HEAD_MISMATCH) {
            self.detail = Some(if paths.is_empty() {
                "the receipt head differs from source_commit but no path changed between them"
                    .to_owned()
            } else if self.docs_only_delta == Some(true) {
                format!(
                    "the receipt head is older than source_commit by a documentation-only delta ({} file(s)): your call whether to rerun",
                    paths.len()
                )
            } else {
                "the receipt head is not source_commit and the delta touches code: have the worker rerun scoped_test at source_commit"
                    .to_owned()
            });
        }
    }
}

/// Whether `path` is documentation for the docs-only delta test: outside
/// `crates/` and `scripts/` and either under `docs/`, `thoughts/` or a Markdown
/// file. A build file, tool config or workflow is never documentation.
#[must_use]
pub fn is_docs_path(path: &str) -> bool {
    if path.starts_with("crates/") || path.starts_with("scripts/") {
        return false;
    }
    path.starts_with("docs/")
        || path.starts_with("thoughts/")
        || std::path::Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// Whether `job` is a `scoped_test` run.
#[must_use]
pub fn is_scoped_test_job(job: &AgentJobV1) -> bool {
    matches!(&job.params, crate::agent_jobs::JobParams::Test(params) if params.is_scoped_test())
}

/// Whether the daemon stamped `job` as run with a trusted tool copy: the
/// rolling tool, or (#4425) the deploy-installed guard that verifies a Cargo
/// project which ships no RSI tool. A missing (legacy) stamp, a candidate or a
/// sandbox tool copy is not trusted: the tool under test cannot vouch for its
/// own receipt. The one predicate every verification judge shares with
/// [`assess_candidate`].
#[must_use]
pub fn has_rolling_provenance(job: &AgentJobV1) -> bool {
    use crate::agent_jobs::ScopedToolSource;
    job.result
        .as_ref()
        .and_then(|result| result.scoped_tool.as_ref())
        .is_some_and(|tool| {
            matches!(
                tool.source,
                ScopedToolSource::Rolling | ScopedToolSource::Harness | ScopedToolSource::Installed
            )
        })
}

/// The head commit a finished job's receipt records.
#[must_use]
pub fn receipt_head(job: &AgentJobV1) -> Option<&str> {
    if let Some(profile) = job.result.as_ref()?.profile_verification.as_ref() {
        return Some(&profile.binding.head);
    }
    Receipt::new(job.result.as_ref()?.receipt.as_ref()?).head()
}

/// Judge a generic Cargo receipt against independently resolved commits.
///
/// The receipt and its tool identity must come from a trusted execution; this
/// function checks the receipt contents, not the provenance of the process.
///
/// # Errors
/// Returns a stable refusal code when any required evidence is missing or red.
pub fn generic_cargo_receipt_verdict(
    receipt: &serde_json::Value,
    base: &str,
    head: &str,
) -> Result<(), &'static str> {
    if receipt["schema"].as_u64() != Some(1) || receipt["runner"].as_str() != Some("generic_cargo")
    {
        return Err("generic_cargo_receipt_invalid");
    }
    if receipt["contract"]
        .as_u64()
        .is_none_or(|version| version < 2)
    {
        return Err("generic_cargo_runner_contract_stale");
    }
    if Receipt::new(receipt)
        .platform_unresolved()
        .is_some_and(|entries| !entries.is_empty())
    {
        return Err("generic_cargo_platform_unresolved");
    }
    if receipt["ok"].as_bool() != Some(true) || receipt["exit_code"].as_i64() != Some(0) {
        return Err("generic_cargo_not_green");
    }
    let full_oid = |oid: &str| {
        matches!(oid.len(), 40 | 64)
            && oid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if !full_oid(base)
        || !full_oid(head)
        || receipt["base"].as_str() != Some(base)
        || receipt["head"].as_str() != Some(head)
    {
        return Err("generic_cargo_commit_mismatch");
    }
    if receipt["source_verified"].as_bool() != Some(true)
        || !receipt["new_failures"]
            .as_array()
            .is_some_and(Vec::is_empty)
        || !receipt["failure_class"].is_null()
        || !receipt["warnings"]["status"]
            .as_str()
            .is_some_and(crate::verdict::warning_gate_passes)
    {
        return Err("generic_cargo_receipt_invalid");
    }
    let Some(packages) = receipt["selection"]["packages"].as_array() else {
        return Err("generic_cargo_receipt_invalid");
    };
    let Some(run_tests) = receipt["run_tests"].as_u64() else {
        return Err("generic_cargo_receipt_invalid");
    };
    // Contract 2 predates per-package empty evidence. Preserve the deployed
    // aggregate rule for durable receipts without extending the empty exemption.
    if receipt["contract"].as_u64() == Some(2) {
        return if !packages.is_empty() && run_tests == 0 {
            Err("generic_cargo_zero_tests")
        } else {
            Ok(())
        };
    }
    if let Some(entries) = receipt["test_execution"].as_array() {
        if entries.len() != packages.len() {
            return Err("generic_cargo_receipt_invalid");
        }
        let mut total = 0u64;
        let mut names = std::collections::BTreeSet::new();
        for package in packages {
            let Some(name) = package.as_str() else {
                return Err("generic_cargo_receipt_invalid");
            };
            if !names.insert(name) {
                return Err("generic_cargo_receipt_invalid");
            }
            let matches: Vec<_> = entries
                .iter()
                .filter(|entry| entry["package"].as_str() == Some(name))
                .collect();
            if matches.len() != 1 {
                return Err("generic_cargo_receipt_invalid");
            }
            let entry = matches[0];
            if entry["status"] != "satisfied"
                || !(entry["completed"].as_u64().is_some_and(|n| n > 0)
                    || (entry["completed"] == 0 && entry["reason"] == "proven_empty"))
            {
                return Err("generic_cargo_zero_tests");
            }
            total = total
                .checked_add(entry["completed"].as_u64().unwrap())
                .ok_or("generic_cargo_receipt_invalid")?;
        }
        if total != run_tests {
            return Err("generic_cargo_zero_tests");
        }
    } else {
        return Err("generic_cargo_receipt_invalid");
    }
    Ok(())
}

/// Includes profile recipe jobs without treating arbitrary recipe output as
/// evidence. Only the daemon can populate profile_verification in stored rows.
#[must_use]
pub fn is_verification_job(job: &AgentJobV1) -> bool {
    is_scoped_test_job(job)
        || job
            .result
            .as_ref()
            .is_some_and(|r| r.profile_verification.is_some())
}

fn failures(list: Option<Vec<Failure<'_>>>) -> Option<Vec<CandidateFailureV1>> {
    Some(
        list?
            .into_iter()
            .filter_map(|item| serde_json::from_value(item.value().clone()).ok())
            .collect(),
    )
}

/// True when a red receipt's every failure is a named baseline red and no package
/// ended in a non-test phase (`build_failed`, `list_failed`, a timeout, ...).
/// A failed package with no recorded `phase` is read as a test failure.
fn baseline_only_red(receipt: Receipt<'_>) -> bool {
    let reds: Vec<_> = receipt
        .baseline_reds()
        .unwrap_or_default()
        .into_iter()
        .map(|red| red.value().clone())
        .collect();
    if reds.is_empty() {
        return false;
    }
    let all_named = receipt
        .failures()
        .is_none_or(|list| list.iter().all(|failure| reds.contains(failure.value())));
    let packages_ok = receipt.packages().is_none_or(|packages| {
        packages
            .iter()
            .all(|package| match package.status().unwrap_or_default() {
                "failed" => package.phase().is_none_or(|phase| phase == "test_failed"),
                "pending" | "incomplete" | "timed out" => false,
                _ => true,
            })
    });
    all_named && packages_ok
}

/// Longest first-line excerpt kept for a passing static guard (#4900).
const PASSING_GUARD_DETAIL_MAX: usize = 200;

/// Project the receipt's static guards for a manager: a passing guard keeps
/// only a one-line excerpt of its detail (the stored receipt keeps the full
/// text for audits); any other status keeps its complete, actionable detail.
fn project_static_guards(
    guards: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut projected = guards.clone();
    for entry in projected.values_mut() {
        if entry["status"] != "ok" {
            continue;
        }
        let Some(detail) = entry["detail"].as_str() else {
            continue;
        };
        let first = detail.lines().next().unwrap_or("");
        if first.len() == detail.len() && detail.len() <= PASSING_GUARD_DETAIL_MAX {
            continue;
        }
        let mut end = first.len().min(PASSING_GUARD_DETAIL_MAX);
        while !first.is_char_boundary(end) {
            end -= 1;
        }
        entry["detail"] = serde_json::Value::String(format!(
            "{}… (passing; full detail in the stored receipt)",
            &first[..end]
        ));
    }
    projected
}

fn bounded(mut list: Vec<CandidateFailureV1>) -> (Vec<CandidateFailureV1>, u32) {
    let total = u32::try_from(list.len()).unwrap_or(u32::MAX);
    list.truncate(CANDIDATE_FAILURES_MAX);
    (list, total)
}

/// Judge one job against `source_commit` from its stored state and typed
/// receipt. Pure: the git delta is added afterwards with
/// [`AgentCheckLandingCandidateResultV1::set_delta`].
///
/// Precedence, most blocking first: not terminal, admission/start timeout,
/// missing receipt, run not green with no baseline comparison, new failures,
/// head mismatch. A run that exits non-zero only on baseline reds is `ok`:
/// the landing gate is "no new failures relative to rolling".
#[must_use]
pub fn assess_candidate(
    job: &AgentJobV1,
    source_commit: &str,
) -> AgentCheckLandingCandidateResultV1 {
    let mut result = AgentCheckLandingCandidateResultV1::empty(source_commit);
    result.job_owner_session_id = Some(job.owner_session_id);
    result.job_id = Some(job.id);
    result.job_kind = Some(job.kind.as_str().to_owned());
    result.job_state = Some(job.state.as_str().to_owned());
    result.exit_code = job.exit_code;
    result.finished_at = job.finished_at.clone();
    let job_result = job.result.as_ref();
    result.job_refusal = job_result.and_then(|r| r.refusal.clone());
    result.scoped_tool = job_result.and_then(|r| r.scoped_tool.clone());
    result.behind_rolling = result
        .scoped_tool
        .as_ref()
        .and_then(|tool| tool.behind_rolling.clone());
    if let Some(profile) = job_result.and_then(|r| r.profile_verification.as_ref()) {
        result.profile_verification = Some(profile.clone());
        result.receipt_head = Some(profile.binding.head.clone());
        result.head_matches = profile.binding.head == source_commit;
        if matches!(job.state, JobState::Queued | JobState::Running) {
            result.refuse(
                CANDIDATE_JOB_NOT_TERMINAL,
                "wait for the profile verification job to finish",
            );
        } else if profile.binding.version != 1
            || !profile.binding.clean
            || profile.binding.cwd != job.cwd
            || profile.binding.warning_policy != "generic"
            || profile.binding.profile_digest.len() != 64
            || profile.binding.tools.is_empty()
            || profile.binding.tools.iter().any(|tool| {
                !std::path::Path::new(&tool.path).is_absolute()
                    || tool.blob.as_ref().is_none_or(|digest| digest.len() != 64)
            })
        {
            result.refuse(
                CANDIDATE_TOOL_UNTRUSTED,
                "missing or invalid daemon profile/tool binding; rerun verification",
            );
        } else if profile.binding.commands == 0 {
            result.refuse(
                CANDIDATE_NO_COMMANDS,
                "the profile executed no verification command",
            );
        } else if job.state != JobState::Succeeded
            || job.exit_code != Some(0)
            || job_result.is_none_or(|r| r.refusal.is_some() || r.exit_code != Some(0))
            || profile.completed_commands != profile.binding.commands
            || profile.warning_verdict != "generic_command_exit"
            || job.finished_at.is_none()
        {
            result.refuse(
                CANDIDATE_JOB_NOT_GREEN,
                "profile verification did not finish successfully; read the job refusal and rerun",
            );
        } else if !result.head_matches {
            result.refuse(
                CANDIDATE_HEAD_MISMATCH,
                "profile verification is for another source commit; rerun at source_commit",
            );
        } else {
            result.ok = true;
            result.detail = Some("verified declared project commands at source_commit; generic warning policy applies (no Rust baseline)".into());
        }
        return result;
    }

    let receipt = job_result
        .and_then(|r| r.receipt.as_ref())
        .map(Receipt::new);
    if let Some(receipt) = receipt {
        result.receipt_head = receipt.head().map(str::to_owned);
        result.head_matches = result.receipt_head.as_deref() == Some(source_commit);
        let (reds, reds_total) = bounded(failures(receipt.baseline_reds()).unwrap_or_default());
        result.baseline_reds = reds;
        result.baseline_reds_total = reds_total;
        if let Some(list) = failures(receipt.new_failures()) {
            let (list, total) = bounded(list);
            result.new_failures = Some(list);
            result.new_failures_total = total;
        }
        result.packages = receipt
            .packages()
            .map(|packages| {
                packages
                    .into_iter()
                    .map(|package| CandidatePackageV1 {
                        package: package.package().unwrap_or_default().to_owned(),
                        status: package.status().unwrap_or_default().to_owned(),
                        completed: package.completed().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        result.tests_completed = result.packages.iter().map(|p| p.completed).sum();
        result.failure_class = receipt.failure_class().map(str::to_owned);
        result.static_guards = receipt.static_guards().map(project_static_guards);
        result.plan = receipt.plan().map(str::to_owned);
        result.uncertain = receipt.uncertain().map(str::to_owned);
        result.stale_base = receipt.stale_base().map(str::to_owned);
        result.gate_covers_rest = receipt.gate_covers_rest().unwrap_or(false);
        result.selected_tests = receipt.selected_tests();
        result.run_tests = receipt.run_tests();
        result.test_execution = receipt
            .test_execution()
            .into_iter()
            .flatten()
            .map(|entry| CandidateTestExecutionV1 {
                package: entry["package"].as_str().unwrap_or_default().to_owned(),
                status: entry["status"].as_str().unwrap_or_default().to_owned(),
                reason: entry["reason"].as_str().unwrap_or_default().to_owned(),
                completed: entry["completed"].as_u64().unwrap_or(0),
                runnable_tests_observed: entry["runnable_tests_observed"].as_u64(),
                remediation: entry["remediation"].as_str().map(str::to_owned),
            })
            .collect();
        result.platform_untestable = receipt
            .platform_untestable()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let mut row: CandidatePlatformUntestableV1 =
                    serde_json::from_value(entry.clone()).ok()?;
                if row.package.is_empty()
                    && let Some((package, _)) =
                        row.filter.as_deref().and_then(|s| s.split_once('='))
                {
                    row.package = package.to_owned();
                }
                Some(row)
            })
            .collect();
        result.deferred_lanes = receipt
            .deferred_lanes()
            .into_iter()
            .flatten()
            .take(CANDIDATE_FAILURES_MAX)
            .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
            .collect();
        result.platform_unresolved = receipt
            .platform_unresolved()
            .into_iter()
            .flatten()
            .map(|entry| CandidatePlatformUnresolvedV1 {
                filter: entry.filter().unwrap_or_default().to_owned(),
                host: entry.host().unwrap_or_default().to_owned(),
                reason: entry.reason().unwrap_or_default().to_owned(),
            })
            .collect();
        result.selected_not_run = receipt.selected_not_run().and_then(|cut| {
            let mut cut: CandidateSelectedNotRunV1 =
                serde_json::from_value(serde_json::Value::Object(cut.clone())).ok()?;
            cut.named.truncate(CANDIDATE_SELECTED_NOT_RUN_MAX);
            Some(cut)
        });
        result.merges_cleanly_onto_rolling = receipt.merges_cleanly_onto_rolling();
        result.conflict_paths = receipt
            .conflict_paths()
            .map(|paths| {
                paths
                    .into_iter()
                    .take(CANDIDATE_CONFLICT_PATHS_MAX)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
    }

    if matches!(job.state, JobState::Queued | JobState::Running) {
        result.refuse(
            CANDIDATE_JOB_NOT_TERMINAL,
            "the job has not finished: wait for its wake, then check again",
        );
        return result;
    }
    if matches!(
        result.job_refusal.as_deref(),
        Some(JOB_ADMISSION_TIMED_OUT | JOB_START_TIMED_OUT)
    ) {
        result.refuse(
            CANDIDATE_ADMISSION_TIMEOUT,
            "the job never got a build slot or start in time, so it verified nothing: have the worker resubmit scoped_test",
        );
        return result;
    }
    if !is_scoped_test_job(job) || receipt.is_none() {
        result.refuse(
            CANDIDATE_RECEIPT_MISSING,
            "the job left no scoped_test receipt: have the worker submit scoped_test",
        );
        return result;
    }
    if !has_rolling_provenance(job) {
        result.refuse(
            CANDIDATE_TOOL_UNTRUSTED,
            "daemon provenance does not identify a rolling tool copy: rerun scoped_test with the rolling tool copy (params.scoped_test.rolling_tool:true); this run remains tool-under-test evidence",
        );
        return result;
    }
    if let Some(entry) = result.platform_unresolved.first() {
        let detail = format!(
            "a changed-test selector is unresolved on {}: {} ({})",
            entry.host, entry.filter, entry.reason
        );
        result.refuse(CANDIDATE_JOB_NOT_GREEN, &detail);
        return result;
    }
    let receipt_ok = receipt.is_some_and(Receipt::is_green);
    if result.failure_class.as_deref() == Some("infrastructure_interrupted") {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "compile/test processes died by signal: rerun once at the same committed head; this interruption does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_BUDGET_EXHAUSTED)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the run's time budget ran out before every package finished (receipt `budget_exhausted` names the unrun packages and each lane's elapsed time); every finished lane was green: rerun once at the same committed head, which does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_MIDRUN_ADMISSION_TIMEOUT)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "a test-pool wait or a build-slot re-admission timed out after compile work had finished and no earlier lane was red (receipt `midrun_admission_timeout` names the pool, the package and the earlier packages that compiled; after a red lane the run stays a counted `scoped_test_timeout`): rerun once at the same committed head, which does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref() == Some("static_guard_only") {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "only a static guard failed and nothing compiled: fix the guard (`scripts/repo-guard scoped-static` runs the same guards in the foreground), commit and rerun; this does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_PRE_COMPILE_REFUSED)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the runner refused the source before compiling anything (the receipt `diagnostic` names why, for example a provisional migration renumber it could not perform): fix that, commit and rerun; this does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_BASE_BEHIND_ROLLING)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the only red is `changed_package_zero_tests` on inputs this head's own change does not carry: the run was planned against a base behind origin/rolling and took work rolling already holds as the worker's (receipt `base_behind_rolling` names the packages and inputs): if this head lacks origin/rolling, merge it (no rebase), commit and push; a merge that brings nothing means rerun at the same head; this does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_PROVENANCE_UNVERIFIED)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the runner could not re-verify the pinned source before the run settled (its Git probes did not finish; receipt `source_provenance` names the unknown probes), and nothing proved the source moved: rerun once at the same committed head, which does not count toward the worker's two-run limit; an unverified source is never accepted",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_BROWSER_INFRASTRUCTURE)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the only red is the desktop lane, and every failing test failed only with headless-Chrome infrastructure errors (CDP or Chrome startup timeouts; the desktop entry's `browser_infrastructure` record names each test): rerun once at the same committed head, which does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_NETWORK_INFRASTRUCTURE)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "the only red is the desktop lane's `npm ci`, which could not reach the package registry (the desktop entry's `registry_error` names the npm error code): rerun once at the same committed head, which does not count toward the worker's two-run limit",
        );
        return result;
    }
    if result.failure_class.as_deref()
        == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_OFFLINE_UNAVAILABLE)
    {
        result.refuse(
            CANDIDATE_JOB_NOT_GREEN,
            "offline mode could not be guaranteed and no test ran (the receipt `diagnostic` and `offline` block name why, for example no network-free resolution, an older rustup or a lane that cannot be pinned): rerun once at the same committed head without `offline`, which does not count toward the worker's two-run limit",
        );
        return result;
    }
    match &result.new_failures {
        Some(new) if !new.is_empty() => {
            result.refuse(
                CANDIDATE_NEW_FAILURES,
                "the run reports failures that are not baseline reds: fix them or file them against the base",
            );
            return result;
        }
        // `null` new_failures is the green path only when the run itself was
        // green (no failure needed a baseline comparison).
        None if !receipt_ok => {
            result.refuse(
                CANDIDATE_JOB_NOT_GREEN,
                "the run failed before the baseline comparison could classify its failures: read the job log and rerun",
            );
            return result;
        }
        // A red receipt with no new failures is acceptable only when every
        // failure is a named baseline red (#4453): `[]` alone also describes a
        // package that did not build, unmatched filters or a failed gate.
        Some(_) if !receipt_ok && !receipt.is_some_and(baseline_only_red) => {
            result.refuse(
                CANDIDATE_JOB_NOT_GREEN,
                "the run is red for a reason other than named baseline reds (a package failed to build or list, unmatched filters, a failed gate): read the job log and rerun",
            );
            return result;
        }
        _ => {}
    }
    if !result.head_matches {
        result.refuse(
            CANDIDATE_HEAD_MISMATCH,
            "the receipt head is not source_commit: have the worker rerun scoped_test at source_commit",
        );
        return result;
    }
    if let Some(value) = job_result.and_then(|r| r.receipt.as_ref())
        && value["runner"].as_str() == Some("generic_cargo")
    {
        // A candidate check has no independently resolved current tip. The
        // lander binds this same verdict to its freshly fetched tip.
        let base = value["base"].as_str().unwrap_or("");
        let verdict = generic_cargo_receipt_verdict(value, base, source_commit);
        if let Err(reason) = verdict {
            let refusal = match reason {
                "generic_cargo_runner_contract_stale" => CANDIDATE_RUNNER_CONTRACT_STALE,
                "generic_cargo_zero_tests" => CANDIDATE_ZERO_TESTS,
                _ => CANDIDATE_JOB_NOT_GREEN,
            };
            result.refuse(refusal, reason);
            return result;
        }
        if job.state != JobState::Succeeded || job.exit_code != Some(0) {
            result.refuse(CANDIDATE_JOB_NOT_GREEN, "generic Cargo job did not succeed");
            return result;
        }
    }
    if receipt
        .and_then(Receipt::warning_status)
        .is_some_and(|status| !crate::verdict::warning_gate_passes(status))
    {
        result.refuse(
            CANDIDATE_WARNING_GATE_FAILED,
            "the receipt's compiler-warning gate did not pass: fix the warnings, commit and rerun scoped_test",
        );
        return result;
    }
    result.ok = true;
    result.detail = Some(result.verified_detail());
    result.apply_rolling_merge(&RollingMergeProbe::Unknown);
    result
}

/// Supplement an untrusted tool run only with an independently acceptable
/// rolling-tool job at the same head, owned by the same session. All reported
/// verification fields then come from that trusted job, never the forged run.
#[must_use]
pub fn assess_candidate_with_alternatives<'a>(
    job: &AgentJobV1,
    alternatives: impl IntoIterator<Item = &'a AgentJobV1>,
    source_commit: &str,
) -> AgentCheckLandingCandidateResultV1 {
    let result = assess_candidate(job, source_commit);
    if result.refusal.as_deref() != Some(CANDIDATE_TOOL_UNTRUSTED) {
        return result;
    }
    for alternative in alternatives {
        if alternative.owner_session_id != job.owner_session_id || alternative.id == job.id {
            continue;
        }
        // This Rust-tool substitution has no live profile recheck. Profile
        // evidence must take the daemon's dedicated candidate path instead.
        if !is_scoped_test_job(alternative) || !has_rolling_provenance(alternative) {
            continue;
        }
        let mut trusted = assess_candidate(alternative, source_commit);
        if trusted.ok {
            trusted.tool_under_test = Some(CandidateToolEvidenceV1 {
                job_id: job.id,
                scoped_tool: result.scoped_tool,
            });
            return trusted;
        }
    }
    result
}

/// A session's newest jobs searched for its verification runs, by
/// `AgentCheckLandingCandidate` and by the queue's enqueue-time verification
/// check (hub #7165) alike, so both read the same window.
pub const CANDIDATE_SESSION_JOB_SCAN_LIMIT: usize = 100;

/// The index of the one job to judge for `commit` out of a session's
/// verification jobs (`jobs` already filtered to [`is_verification_job`] and
/// ordered newest first): the newest whose receipt head is `commit`, else the
/// newest (so a rerun still in flight, or a run at an older head, is reported
/// rather than hidden). `None` for an empty list. Shared by the verb and the
/// queue so they cannot disagree.
#[must_use]
pub fn candidate_job_index<'a>(
    jobs: impl IntoIterator<Item = &'a AgentJobV1>,
    commit: &str,
) -> Option<usize> {
    let mut first = None;
    for (index, job) in jobs.into_iter().enumerate() {
        if receipt_head(job) == Some(commit) {
            return Some(index);
        }
        first.get_or_insert(index);
    }
    first
}

/// The pure verdict `AgentCheckLandingCandidate` gives for `commit` from one
/// session's own jobs (any order, any kind): the newest verification job at
/// `commit`, else the newest one, judged by [`assess_candidate_with_alternatives`].
/// No job at all is [`CANDIDATE_NO_VERIFICATION_JOB`]. It is the receipt half of
/// the verb's answer: the verb adds the profile-binding recheck and the fresh
/// trial merge onto rolling (git facts the queue's enqueue path must not spend
/// its wall bound on, and which the queue judges separately as conflicts).
#[must_use]
pub fn assess_session_jobs(
    jobs: &[AgentJobV1],
    source_commit: &str,
) -> AgentCheckLandingCandidateResultV1 {
    let mut verification: Vec<&AgentJobV1> =
        jobs.iter().filter(|job| is_verification_job(job)).collect();
    verification.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let Some(index) = candidate_job_index(verification.iter().copied(), source_commit) else {
        return AgentCheckLandingCandidateResultV1::no_job(source_commit, None);
    };
    assess_candidate_with_alternatives(
        verification[index],
        verification.iter().copied(),
        source_commit,
    )
}

fn bounded_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .take(CANDIDATE_CONFLICT_PATHS_MAX)
        .cloned()
        .collect()
}

/// The refusal text: what conflicts, when it was seen and what the worker does.
fn conflict_reason(paths: &[String], when: &str) -> String {
    let named = if paths.is_empty() {
        "git named no path".to_owned()
    } else {
        format!("conflicting paths: {}", paths.join(", "))
    };
    format!(
        "source_commit does not merge onto origin/rolling ({when}; {named}): have the worker merge origin/rolling (no rebase), resolve, push and rerun one scoped_test"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn profile_verification_requires_completed_bound_commands_and_generic_warning_verdict() {
        use crate::agent_jobs::{
            ProfileVerificationBindingV1, ProfileVerificationV1, ScopedToolFileV1,
        };
        let mut job = job(
            JobState::Succeeded,
            Some(0),
            Some(AgentJobResultV1 {
                exit_code: Some(0),
                ..AgentJobResultV1::default()
            }),
        );
        job.result.as_mut().unwrap().profile_verification = Some(ProfileVerificationV1 {
            binding: ProfileVerificationBindingV1 {
                version: 1,
                head: COMMIT.into(),
                cwd: job.cwd.clone(),
                clean: true,
                profile_digest: "a".repeat(64),
                tools: vec![ScopedToolFileV1 {
                    path: "/usr/bin/make".into(),
                    blob: Some("b".repeat(64)),
                }],
                argv: vec!["/bin/sh".into()],
                commands: 1,
                warning_policy: "generic".into(),
            },
            completed_commands: 1,
            warning_verdict: "generic_command_exit".into(),
        });
        assert!(assess_candidate(&job, COMMIT).ok);
        assert_eq!(
            assess_candidate(&job, OTHER).refusal.as_deref(),
            Some(CANDIDATE_HEAD_MISMATCH)
        );
        for mutation in 0..7 {
            let mut invalid = job.clone();
            let evidence = invalid
                .result
                .as_mut()
                .unwrap()
                .profile_verification
                .as_mut()
                .unwrap();
            match mutation {
                0 => evidence.binding.commands = 0,
                1 => evidence.completed_commands = 0,
                2 => evidence.warning_verdict = "rust_waiver".into(),
                3 => evidence.binding.clean = false,
                4 => invalid.state = JobState::Failed,
                5 => invalid.exit_code = Some(1),
                _ => invalid.finished_at = None,
            }
            assert!(
                !assess_candidate(&invalid, COMMIT).ok,
                "mutation {mutation}"
            );
        }
        let mut forged = job.clone();
        forged.result.as_mut().unwrap().profile_verification = None;
        forged.result.as_mut().unwrap().receipt = Some(
            json!({"profile_verification": job.result.as_ref().unwrap().profile_verification.clone()}),
        );
        assert!(!assess_candidate(&forged, COMMIT).ok);
        let mut untrusted = forged.clone();
        untrusted.id = Uuid::new_v4();
        untrusted.result.as_mut().unwrap().receipt = Some(green_receipt(COMMIT));
        assert_eq!(
            assess_candidate_with_alternatives(&untrusted, [&job], COMMIT)
                .refusal
                .as_deref(),
            Some(CANDIDATE_TOOL_UNTRUSTED)
        );
    }
    #[test]
    fn not_found_refusal_leads_with_its_code_and_names_the_fix() {
        let (code, fix) = CANDIDATE_NOT_FOUND_REFUSAL
            .split_once(": ")
            .expect("code: detail");
        assert_eq!(code, CANDIDATE_NOT_FOUND);
        assert!(fix.contains("latest_job.job_id"), "{fix}");
        assert!(fix.contains("never padded with zeros"), "{fix}");
        assert!(fix.contains("source_session_id"), "{fix}");
    }

    use super::*;
    use crate::agent_jobs::{
        AgentJobResultV1, JobKind, JobParams, JobWake, ScopedTestParams, TestJobParams,
    };
    use serde_json::{Value, json};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn scoped_params() -> JobParams {
        JobParams::Test(TestJobParams {
            scoped_test: Some(ScopedTestParams {
                base: "origin/rolling".into(),
                head: None,
                rolling_tool: None,
                comparison: None,
                resume_from: None,
                compile_dependents: false,
                offline: false,
            }),
            ..serde_json::from_value(json!({})).expect("default test params")
        })
    }

    fn job(
        state: JobState,
        exit_code: Option<i32>,
        result: Option<AgentJobResultV1>,
    ) -> AgentJobV1 {
        AgentJobV1 {
            id: Uuid::new_v4(),
            kind: JobKind::Test,
            name: None,
            state,
            owner_session_id: Uuid::new_v4(),
            unit_name: "unit".into(),
            cwd: "/tmp".into(),
            log_path: "/tmp/log".into(),
            params: scoped_params(),
            exit_code,
            result,
            created_at: "2026-10-13T00:00:00.000000000Z".into(),
            started_at: None,
            finished_at: Some("2026-10-13T00:10:00.000000000Z".into()),
            held: None,
            hold: None,
            wake: JobWake::Owner,
        }
    }

    fn with_receipt(receipt: Value) -> AgentJobResultV1 {
        AgentJobResultV1 {
            exit_code: Some(0),
            receipt: Some(receipt),
            scoped_tool: Some(crate::agent_jobs::ScopedToolProvenanceV1 {
                source: crate::agent_jobs::ScopedToolSource::Rolling,
                path: "/daemon/tool/scripts/scoped-test".into(),
                rev: Some(OTHER.into()),
                files: vec![crate::agent_jobs::ScopedToolFileV1 {
                    path: "/daemon/tool/scripts/scoped-test".into(),
                    blob: Some(COMMIT.into()),
                }],
                behind_rolling: None,
            }),
            ..AgentJobResultV1::default()
        }
    }

    fn green_receipt(head: &str) -> Value {
        json!({
            "ok": true, "exit_code": 0, "head": head, "plan": "targeted_subset",
            "gate_covers_rest": true, "new_failures": null, "baseline_reds": [],
            "packages": [
                {"package": "rsid-store", "status": "not applicable", "completed": 0},
                {"package": "rsid", "status": "passed", "completed": 481}
            ],
            "selected_tests": 481, "run_tests": 481
        })
    }

    #[test]
    fn candidate_projects_deferred_browser_obligation_1454() {
        let mut receipt = green_receipt(COMMIT);
        receipt["deferred_lanes"] = json!([{"lane":"desktop", "reason_code":"macos_unsupported", "owner":"lander", "platform_required":"linux"}]);
        let assessed = assess_candidate(&job_with(receipt), COMMIT);
        assert_eq!(assessed.deferred_lanes[0].lane, "desktop");
        assert_eq!(assessed.deferred_lanes[0].owner.as_deref(), Some("lander"));
        assert_eq!(
            assessed.deferred_lanes[0].platform_required.as_deref(),
            Some("linux")
        );
    }

    #[test]
    fn platform_selector_rows_reach_candidate_assessment_and_lander_verdict_1444() {
        let filter = "rsid=bin:rsid:test(=native::changed)";
        let mut receipt = green_receipt(COMMIT);
        receipt["platform_untestable"] = json!([
            {"package":"rsid","filter":filter,"status":"platform_untestable","host":"linux","files":["native.rs"]},
            {"filter":"other=test(=legacy)","status":"platform_untestable","host":"linux","files":["old.rs"]}
        ]);
        let assessed = assess_candidate(&job_with(receipt.clone()), COMMIT);
        assert_eq!(assessed.platform_untestable[0].package, "rsid");
        assert_eq!(
            assessed.platform_untestable[0].filter.as_deref(),
            Some(filter)
        );
        assert_eq!(assessed.platform_untestable[1].package, "other");
        assert!(assessed.detail.unwrap().contains(filter));

        let reason = "effective target cfg unavailable";
        receipt["platform_unresolved"] = json!([{"filter":filter,"host":"linux","reason":reason}]);
        let assessed = assess_candidate(&job_with(receipt.clone()), COMMIT);
        assert_eq!(assessed.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert_eq!(
            assessed.platform_unresolved,
            [CandidatePlatformUnresolvedV1 {
                filter: filter.into(),
                host: "linux".into(),
                reason: reason.into()
            }]
        );
        assert!(assessed.detail.unwrap().contains(reason));
        receipt["schema"] = json!(1);
        receipt["runner"] = json!("generic_cargo");
        receipt["contract"] = json!(3);
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Err("generic_cargo_platform_unresolved")
        );
    }

    #[test]
    fn unverified_execution_is_visible_without_a_new_candidate_refusal() {
        let mut receipt = green_receipt(COMMIT);
        receipt["test_execution"] = json!([
            {"package":"omitted","status":"unverified","reason":"runnability_unverified","completed":0,"runnable_tests_observed":0},
            {"package":"rsid","status":"satisfied","reason":"tests_executed","completed":481}
        ]);
        let job = job(JobState::Succeeded, Some(0), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.refusal, None);
        assert_eq!(result.test_execution[0].package, "omitted");
        assert_eq!(result.test_execution[0].status, "unverified");
        assert_eq!(result.test_execution[0].reason, "runnability_unverified");
        assert_eq!(result.test_execution[0].runnable_tests_observed, Some(0));
        let serialized = serde_json::to_value(&result).unwrap();
        assert_eq!(serialized["test_execution"][0]["status"], "unverified");
    }

    /// #6220: a green run whose only changed files of a package compile on
    /// another OS is not a new failure, and the detail says it is no pass.
    #[test]
    fn platform_untestable_packages_are_named_in_the_detail_without_a_refusal() {
        let mut receipt = green_receipt(COMMIT);
        receipt["packages"][1] = json!({"package": "rsid", "status": "passed", "phase": "platform_untestable", "completed": 0});
        receipt["test_execution"] = json!([
            {"package":"rsid","status":"platform_untestable","reason":"platform_untestable","completed":0}
        ]);
        receipt["platform_untestable"] = json!([{
            "package": "rsid", "status": "platform_untestable", "host": "linux",
            "compiles_on": ["macos"], "files": ["crates/rsid/src/session/reaper/holders_macos.rs"]
        }]);
        let job = job(JobState::Succeeded, Some(0), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.refusal, None);
        assert_eq!(result.platform_untestable[0].package, "rsid");
        assert_eq!(result.platform_untestable[0].compiles_on, ["macos"]);
        assert_eq!(result.test_execution[0].status, "platform_untestable");
        let detail = result.detail.unwrap();
        assert!(
            detail.contains("platform_untestable on this linux host")
                && detail.contains(
                    "rsid [platform_untestable] (crates/rsid/src/session/reaper/holders_macos.rs; compiles only on macos)"
                )
                && detail.contains("Not a pass"),
            "{detail}"
        );
        // Without the field the detail is the ordinary one.
        let plain = assess_candidate(&job_with(green_receipt(COMMIT)), COMMIT);
        assert_eq!(
            plain.detail.as_deref(),
            Some(
                "verified at source_commit (bounded subset; the merge-queue gate covers the rest)"
            )
        );
    }

    /// #6814 (job 95b23c0c): a green bounded subset whose box cut the whole
    /// `rsid=test:it` filter to 0 executed names it, counts included, in the
    /// result and its detail, without a refusal.
    #[test]
    fn selected_filters_that_executed_no_test_are_named_in_the_detail_6814() {
        let mut receipt = green_receipt(COMMIT);
        receipt["selected_not_run"] = json!({"filters": 9, "tests": 1500, "named": [
            {"filter": "rsid=test:it", "selected": 207, "executed": 0}
        ]});
        let result = assess_candidate(&job_with(receipt), COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.refusal, None);
        let cut = result.selected_not_run.as_ref().unwrap();
        assert_eq!((cut.filters, cut.tests), (9, 1500));
        assert_eq!(cut.named[0].filter, "rsid=test:it");
        assert_eq!((cut.named[0].selected, cut.named[0].executed), (207, 0));
        let detail = result.detail.clone().unwrap();
        assert!(
            detail.contains(
                "selected_not_run: 9 selected filter(s) (1500 tests) executed no test: rsid=test:it [207 selected, 0 executed] (+8 more)"
            ),
            "{detail}"
        );
        let serialized = serde_json::to_value(&result).unwrap();
        assert_eq!(serialized["selected_not_run"]["named"][0]["selected"], 207);
    }

    /// #8711: a named filter carries why it ran nothing into the candidate detail.
    #[test]
    fn a_selected_filter_that_ran_nothing_names_its_reason_in_the_detail_8711() {
        let mut receipt = green_receipt(COMMIT);
        receipt["selected_not_run"] = json!({"filters": 2, "tests": 62, "named": [
            {"filter": "rsid=test:it", "selected": 58, "executed": 0, "reason": "budget"},
            {"filter": "rsid=other", "selected": 4, "executed": 0, "reason": "filtered"}
        ]});
        let result = assess_candidate(&job_with(receipt), COMMIT);
        assert!(result.ok, "{result:?}");
        let detail = result.detail.clone().unwrap();
        assert!(
            detail.contains(
                "rsid=test:it [58 selected, 0 executed: budget], rsid=other [4 selected, 0 executed: filtered]"
            ),
            "{detail}"
        );
    }

    /// Hub #6946 item 4: a `precise` run whose compile-only dependents were left
    /// to the gate before any compile reads "verified" with packages `not run`;
    /// the detail names how many, so a reader sees what the receipt did not build.
    #[test]
    fn a_precise_run_names_the_packages_it_left_to_the_gate_6946() {
        let mut receipt = green_receipt(COMMIT);
        receipt["plan"] = json!("precise");
        receipt["packages"] = json!([
            {"package": "rsid", "status": "passed", "completed": 481},
            {"package": "rsid-ops", "status": "not run", "phase": "compile_deferred_to_gate", "completed": 0},
            {"package": "rsid-store-dag", "status": "not run", "phase": "compile_deferred_to_gate", "completed": 0}
        ]);
        receipt["compile_deferred_to_gate"] = json!({
            "packages": ["rsid-ops", "rsid-store-dag"], "before_compile": true
        });
        let result = assess_candidate(&job_with(receipt.clone()), COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(
            result.detail.as_deref(),
            Some(
                "verified at source_commit (2 dependent package(s) `not run` or `incomplete`; the merge-queue gate covers them)"
            )
        );
        // A bounded subset keeps its own wording and adds the count.
        receipt["plan"] = json!("targeted_subset");
        let result = assess_candidate(&job_with(receipt), COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(
            result.detail.as_deref(),
            Some(
                "verified at source_commit (bounded subset; the merge-queue gate covers the rest; 2 package(s) `not run` or `incomplete`, left to it)"
            )
        );
        // A precise run with nothing left to the gate is the ordinary text.
        let mut plain = green_receipt(COMMIT);
        plain["plan"] = json!("precise");
        plain["gate_covers_rest"] = json!(false);
        let result = assess_candidate(&job_with(plain), COMMIT);
        assert_eq!(result.detail.as_deref(), Some("verified at source_commit"));
        let mut tail = green_receipt(COMMIT);
        tail["plan"] = json!("precise");
        tail["packages"] = json!([
            {"package": "rsid", "status": "passed", "completed": 481},
            {"package": "rsid-ops", "status": "incomplete", "phase": "dependency_tail_cut", "completed": 3}
        ]);
        let result = assess_candidate(&job_with(tail), COMMIT);
        assert_eq!(
            result.detail.as_deref(),
            Some(
                "verified at source_commit (1 dependent package(s) `not run` or `incomplete`; the merge-queue gate covers them)"
            )
        );
    }

    fn job_with(receipt: Value) -> AgentJobV1 {
        job(JobState::Succeeded, Some(0), Some(with_receipt(receipt)))
    }

    /// #3460 S1: a GREEN cloud `scoped` lane run is evidence only. Its receipt
    /// sits in `sweep.scoped`, the job is no verification job, and even when it
    /// is named by id the candidate check does not accept it.
    #[test]
    fn a_green_cloud_scoped_receipt_is_never_landing_acceptance_3460() {
        use crate::agent_jobs::{
            CloudScopedReceiptV1, CloudSweepJobParams, CloudSweepResultV1, SweepLane, SweepVerdict,
        };
        let mut cloud = job(
            JobState::Succeeded,
            Some(0),
            Some(AgentJobResultV1 {
                exit_code: Some(0),
                sweep: Some(CloudSweepResultV1 {
                    verdict: SweepVerdict::Green,
                    sha: COMMIT.into(),
                    results_dir: "/r".into(),
                    new_failures: Vec::new(),
                    known_failures: Vec::new(),
                    failing_tests_omitted: 0,
                    build: None,
                    scoped: Some(CloudScopedReceiptV1 {
                        base: OTHER.into(),
                        head: COMMIT.into(),
                        receipt: Some(green_receipt(COMMIT)),
                        ..CloudScopedReceiptV1::default()
                    }),
                }),
                ..AgentJobResultV1::default()
            }),
        );
        cloud.kind = JobKind::CloudSweep;
        cloud.params = JobParams::CloudSweep(CloudSweepJobParams {
            sha: COMMIT.into(),
            lane: SweepLane::Scoped,
            base: Some(OTHER.into()),
            caps: None,
            tool: None,
        });
        assert!(!is_scoped_test_job(&cloud));
        assert!(!is_verification_job(&cloud));
        assert_eq!(receipt_head(&cloud), None);
        let result = assess_candidate(&cloud, COMMIT);
        assert!(!result.ok, "{result:?}");
        assert!(result.refusal.is_some(), "{result:?}");
        assert_eq!(result.receipt_head, None);
    }

    /// #3649: every receipt the Python runner printed in a real job (the
    /// rsi-scoped-receipt golden corpus) is judged without a panic, and a
    /// verdict that accepts one agrees with the receipt it read.
    #[test]
    fn every_golden_receipt_is_assessed_and_an_accepted_one_is_green_at_its_head() {
        let goldens = rsi_scoped_receipt::corpus::goldens();
        assert!(goldens.len() >= 20, "{} goldens", goldens.len());
        for golden in goldens {
            let receipt = &golden.receipt;
            let head = receipt["head"].as_str().unwrap_or(COMMIT).to_owned();
            let green = receipt["ok"] == json!(true);
            let job = job(
                if green {
                    JobState::Succeeded
                } else {
                    JobState::Failed
                },
                receipt["exit_code"]
                    .as_i64()
                    .and_then(|c| i32::try_from(c).ok()),
                Some(with_receipt(receipt.clone())),
            );
            let result = assess_candidate(&job, &head);
            assert_eq!(
                result.receipt_head.as_deref(),
                receipt["head"].as_str(),
                "job {}",
                golden.job_id
            );
            if result.ok {
                assert!(result.head_matches, "job {}", golden.job_id);
                assert!(
                    result.new_failures.as_ref().is_none_or(Vec::is_empty),
                    "job {}",
                    golden.job_id
                );
                assert!(
                    green || result.new_failures.is_some(),
                    "job {}",
                    golden.job_id
                );
                continue;
            }
            // #1010: a golden that is not accepted is refused with a code, and the
            // two typed classes carry the code their consumers read.
            assert!(result.refusal.is_some(), "job {}", golden.job_id);
            let class = receipt["failure_class"].as_str();
            let expected = match class {
                Some(rsi_scoped_receipt::contract::FAILURE_CLASS_MERGE_DRIFT) => {
                    Some(CANDIDATE_CONFLICTS_WITH_ROLLING)
                }
                Some(rsi_scoped_receipt::contract::FAILURE_CLASS_BASE_BEHIND_ROLLING) => {
                    Some(CANDIDATE_JOB_NOT_GREEN)
                }
                _ => None,
            };
            let Some(expected) = expected else {
                continue;
            };
            assert_eq!(
                result.failure_class.as_deref(),
                class,
                "job {}",
                golden.job_id
            );
            assert_eq!(
                result.refusal.as_deref(),
                Some(expected),
                "job {}",
                golden.job_id
            );
        }
    }

    /// Hub #5711 requirement 2: a run on an older rolling ancestor (the tip's
    /// stamp specification unknown to the daemon) stays trusted and is
    /// flagged, naming the revision used and the tip it is behind; older
    /// provenance without the field still reads.
    #[test]
    fn a_run_behind_rolling_is_flagged_with_both_revisions_5711() {
        use crate::agent_jobs::{BehindRollingV1, ScopedToolProvenanceV1};
        let mut result = with_receipt(green_receipt(COMMIT));
        let plain = assess_candidate(
            &job(JobState::Succeeded, Some(0), Some(result.clone())),
            COMMIT,
        );
        assert!(plain.ok && plain.behind_rolling.is_none(), "{plain:?}");
        let behind = BehindRollingV1 {
            used_rev: OTHER.into(),
            rolling_rev: COMMIT.into(),
        };
        result.scoped_tool.as_mut().unwrap().behind_rolling = Some(behind.clone());
        assert!(has_rolling_provenance(&job(
            JobState::Succeeded,
            Some(0),
            Some(result.clone())
        )));
        let verdict = assess_candidate(&job(JobState::Succeeded, Some(0), Some(result)), COMMIT);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(verdict.behind_rolling, Some(behind.clone()));
        let wire = serde_json::to_value(&verdict).unwrap();
        assert_eq!(wire["behind_rolling"]["used_rev"], OTHER);
        assert_eq!(wire["behind_rolling"]["rolling_rev"], COMMIT);
        assert_eq!(wire["scoped_tool"]["behind_rolling"]["used_rev"], OTHER);
        // A stamp stored before the field existed deserializes without it.
        let legacy: ScopedToolProvenanceV1 = serde_json::from_value(json!({
            "source": "rolling", "path": "/t", "rev": null, "files": []
        }))
        .unwrap();
        assert_eq!(legacy.behind_rolling, None);
    }

    #[test]
    fn the_installed_generic_cargo_guard_verifies_and_its_red_receipts_never_pass_4425() {
        use crate::agent_jobs::ScopedToolSource;
        let generic = |receipt: Value, state: JobState, exit: i32| {
            let mut result = with_receipt(receipt);
            result.exit_code = Some(exit);
            result.scoped_tool.as_mut().unwrap().source = ScopedToolSource::Installed;
            job(state, Some(exit), Some(result))
        };
        let green = json!({
            "schema": 1, "runner": "generic_cargo", "contract": 3, "ok": true, "exit_code": 0, "head": COMMIT,
            "base": OTHER, "dry_run": false, "plan": "precise", "new_failures": [], "baseline_reds": [],
            "source_verified": true, "warnings": {"status":"ok"},
            "selection": {"packages":["alpha"]}, "run_tests": 3,
            "test_execution": [{"package":"alpha","status":"satisfied","reason":"tests_executed","completed":3}],
            "merges_cleanly_onto_rolling": true,
            "packages": [{"package": "alpha", "status": "passed", "phase": "complete", "completed": 3}],
        });
        let verdict = assess_candidate(&generic(green.clone(), JobState::Succeeded, 0), COMMIT);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(verdict.tests_completed, 3);
        assert_eq!(
            verdict.scoped_tool.unwrap().source,
            ScopedToolSource::Installed
        );
        let mut harness_job = generic(green.clone(), JobState::Succeeded, 0);
        let tool = harness_job
            .result
            .as_mut()
            .unwrap()
            .scoped_tool
            .as_mut()
            .unwrap();
        tool.source = ScopedToolSource::Harness;
        tool.rev = Some(OTHER.into());
        let verdict = assess_candidate(&harness_job, COMMIT);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(
            verdict.scoped_tool.unwrap().source,
            ScopedToolSource::Harness
        );
        let mut zero = green.clone();
        zero["run_tests"] = json!(0);
        let verdict = assess_candidate(&generic(zero, JobState::Succeeded, 0), COMMIT);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_ZERO_TESTS));
        let mut stale = green.clone();
        stale["contract"] = Value::Null;
        let verdict = assess_candidate(&generic(stale, JobState::Succeeded, 0), COMMIT);
        assert_eq!(
            verdict.refusal.as_deref(),
            Some(CANDIDATE_RUNNER_CONTRACT_STALE)
        );
        // A build failure or an incomplete run prints `new_failures: null`.
        let mut red = green.clone();
        red["ok"] = json!(false);
        red["exit_code"] = json!(2);
        red["new_failures"] = Value::Null;
        red["failure_class"] = json!("build_failed");
        let verdict = assess_candidate(&generic(red, JobState::Failed, 2), COMMIT);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        let mut new = green;
        new["ok"] = json!(false);
        new["exit_code"] = json!(1);
        new["new_failures"] =
            json!([{"package": "alpha", "kind": "lib", "target": "alpha", "test": "t::fails"}]);
        let verdict = assess_candidate(&generic(new, JobState::Failed, 1), COMMIT);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_NEW_FAILURES));
    }

    #[test]
    fn generic_receipt_requires_each_bound_and_complete_field() {
        let valid = json!({
            "schema": 1, "runner": "generic_cargo", "contract": 3,
            "ok": true, "exit_code": 0, "base": OTHER, "head": COMMIT,
            "source_verified": true, "new_failures": [], "warnings": {"status": "ok"},
            "selection": {"packages": ["alpha"]}, "run_tests": 1,
            "test_execution": [{"package":"alpha","status":"satisfied","reason":"tests_executed","completed":1}]
        });
        assert_eq!(generic_cargo_receipt_verdict(&valid, OTHER, COMMIT), Ok(()));
        for (key, bad) in [
            ("schema", json!(2)),
            ("runner", json!("other")),
            ("contract", json!(1)),
            ("ok", json!(false)),
            ("exit_code", json!(1)),
            ("base", json!(COMMIT)),
            ("head", json!(OTHER)),
            ("source_verified", json!(false)),
            ("new_failures", Value::Null),
            ("new_failures", json!(["failure"])),
            ("failure_class", json!("build_failed")),
            ("warnings", json!({"status":"failed"})),
            ("selection", json!({})),
            ("run_tests", Value::Null),
            ("run_tests", json!(0)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = bad;
            assert!(
                generic_cargo_receipt_verdict(&invalid, OTHER, COMMIT).is_err(),
                "{key}"
            );
        }
        let mut empty = valid;
        empty["selection"]["packages"] = json!([]);
        empty["run_tests"] = json!(0);
        empty["test_execution"] = json!([]);
        assert_eq!(generic_cargo_receipt_verdict(&empty, OTHER, COMMIT), Ok(()));
    }

    #[test]
    fn generic_receipt_warning_gate_follows_the_shared_predicate_8661() {
        let mut receipt = json!({
            "schema": 1, "runner": "generic_cargo", "contract": 3,
            "ok": true, "exit_code": 0, "base": OTHER, "head": COMMIT,
            "source_verified": true, "new_failures": [],
            "selection": {"packages": []}, "run_tests": 0, "test_execution": []
        });
        for status in ["ok", "not_measured", "not_applicable"] {
            receipt["warnings"] = json!({"status": status});
            assert_eq!(
                generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
                Ok(()),
                "{status}"
            );
        }
        for status in ["failed", "new_warnings", "baseline_raised", "unavailable"] {
            receipt["warnings"] = json!({"status": status});
            assert_eq!(
                generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
                Err("generic_cargo_receipt_invalid"),
                "{status}"
            );
        }
    }

    #[test]
    fn a_green_bit_over_a_failed_warning_gate_is_not_a_green_candidate_8674() {
        let mut receipt = green_receipt(COMMIT);
        for status in ["ok", "not_measured", "not_applicable"] {
            receipt["warnings"] = json!({"status": status});
            let assessed = assess_candidate(&job_with(receipt.clone()), COMMIT);
            assert!(assessed.ok, "{status}: {assessed:?}");
        }
        for status in ["new_warnings", "baseline_raised", "unavailable", "novel"] {
            receipt["warnings"] = json!({"status": status});
            let assessed = assess_candidate(&job_with(receipt.clone()), COMMIT);
            assert!(!assessed.ok, "{status}: {assessed:?}");
            assert_eq!(
                assessed.refusal.as_deref(),
                Some(CANDIDATE_WARNING_GATE_FAILED),
                "{status}"
            );
        }
    }

    #[test]
    fn generic_receipt_contract_versions_preserve_deployed_compatibility() {
        let mut receipt = json!({
            "schema":1, "runner":"generic_cargo", "contract":2, "ok":true, "exit_code":0,
            "base":OTHER, "head":COMMIT, "source_verified":true, "new_failures":[],
            "warnings":{"status":"ok"}, "selection":{"packages":["demo"]}, "run_tests":1
        });
        // Old writer, new consumer: contract 2 never required per-package evidence.
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Ok(())
        );
        receipt["run_tests"] = json!(0);
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Err("generic_cargo_zero_tests")
        );

        // New writer, old consumer: the deployed contract-2 minimum and aggregate
        // rule accept positive runs but cannot grant the new empty exemption.
        receipt["contract"] = json!(3);
        receipt["run_tests"] = json!(1);
        receipt["test_execution"] = json!([{"package":"demo","status":"satisfied","reason":"tests_executed","completed":1}]);
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Ok(())
        );
        let deployed_accepts = |r: &Value| {
            r["contract"].as_u64().is_some_and(|v| v >= 2)
                && (r["selection"]["packages"].as_array().unwrap().is_empty()
                    || r["run_tests"].as_u64().unwrap() > 0)
        };
        assert!(deployed_accepts(&receipt));
        receipt["run_tests"] = json!(0);
        receipt["test_execution"][0]["completed"] = json!(0);
        receipt["test_execution"][0]["reason"] = json!("proven_empty");
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Ok(())
        );
        assert!(!deployed_accepts(&receipt));
    }

    #[test]
    fn generic_receipt_requires_positive_evidence_for_each_package() {
        let mut receipt = json!({
            "schema":1, "runner":"generic_cargo", "contract":3, "ok":true, "exit_code":0,
            "base":OTHER, "head":COMMIT, "source_verified":true, "new_failures":[],
            "warnings":{"status":"ok"}, "selection":{"packages":["empty"]}, "run_tests":0,
            "test_execution":[{"package":"empty","status":"satisfied","reason":"proven_empty","completed":0}]
        });
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Ok(())
        );
        receipt["selection"]["packages"] = json!(["empty", "runnable"]);
        receipt["run_tests"] = json!(3);
        receipt["test_execution"] = json!([
            {"package":"empty","status":"satisfied","reason":"tests_executed","completed":3},
            {"package":"runnable","status":"unverified","reason":"runnability_unverified","completed":0}
        ]);
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Err("generic_cargo_zero_tests")
        );
        receipt["test_execution"][1] = json!({"package":"runnable","status":"failed","reason":"changed_package_zero_tests","completed":0});
        assert_eq!(
            generic_cargo_receipt_verdict(&receipt, OTHER, COMMIT),
            Err("generic_cargo_zero_tests")
        );
    }

    #[test]
    fn matching_head_and_no_failures_is_ok() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.refusal, None);
        assert!(result.head_matches);
        assert_eq!(result.tests_completed, 481);
        assert_eq!(result.plan.as_deref(), Some("targeted_subset"));
        assert!(result.gate_covers_rest);
        assert_eq!(result.job_id, Some(job.id));
        assert_eq!(result.receipt_head.as_deref(), Some(COMMIT));
    }

    fn session_job(
        owner: Uuid,
        created_at: &str,
        state: JobState,
        exit_code: Option<i32>,
        receipt: Option<Value>,
    ) -> AgentJobV1 {
        let mut job = job(state, exit_code, receipt.map(with_receipt));
        job.owner_session_id = owner;
        job.created_at = created_at.into();
        job
    }

    /// Hub #7165: the queue's enqueue-time check (`assess_session_jobs`) judges
    /// the job `AgentCheckLandingCandidate` would pick for the session, and a
    /// green receipt at the exact head is `ok` whatever ran after it at another
    /// head.
    #[test]
    fn a_green_receipt_at_the_exact_head_verifies_a_session_for_the_queue_7165() {
        let owner = Uuid::new_v4();
        let at_head = session_job(
            owner,
            "2026-10-13T00:00:01.000000000Z",
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(COMMIT)),
        );
        let later_other_head = session_job(
            owner,
            "2026-10-13T00:00:09.000000000Z",
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(OTHER)),
        );
        let jobs = [later_other_head.clone(), at_head.clone()];
        let verdict = assess_session_jobs(&jobs, COMMIT);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(verdict.job_id, Some(at_head.id));
        assert_eq!(verdict.refusal, None);
        // The same window judged for the other head picks the later run.
        let verdict = assess_session_jobs(&jobs, OTHER);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(verdict.job_id, Some(later_other_head.id));
        // The order the rows arrive in never changes the pick.
        let reversed = [at_head.clone(), later_other_head];
        assert_eq!(
            assess_session_jobs(&reversed, COMMIT).job_id,
            Some(at_head.id)
        );
    }

    /// Hub #7165, the incident: a source nobody verified at its exact head is
    /// `ok: false` with the verb's own refusal code, which the queue records as
    /// the entry's reason.
    #[test]
    fn a_source_without_a_green_receipt_at_its_exact_head_is_unverified_for_the_queue_7165() {
        let owner = Uuid::new_v4();
        let at = |second: u8| format!("2026-10-13T00:00:0{second}.000000000Z");

        // No job at all ("no scoped_test job exists for this session").
        let none = assess_session_jobs(&[], COMMIT);
        assert!(!none.ok);
        assert_eq!(none.refusal.as_deref(), Some(CANDIDATE_NO_VERIFICATION_JOB));

        // Only a run at another head.
        let other = session_job(
            owner,
            &at(1),
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(OTHER)),
        );
        let verdict = assess_session_jobs(&[other], COMMIT);
        assert!(!verdict.ok);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));

        // A red run at the head.
        let mut red = green_receipt(COMMIT);
        red["ok"] = json!(false);
        red["exit_code"] = json!(1);
        red["new_failures"] = json!([
            {"package": "rsid", "kind": "lib", "target": "rsid", "test": "a::b"}
        ]);
        let red = session_job(owner, &at(2), JobState::Failed, Some(1), Some(red));
        let verdict = assess_session_jobs(&[red], COMMIT);
        assert!(!verdict.ok);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_NEW_FAILURES));

        // A run still in flight at the head.
        let running = session_job(owner, &at(3), JobState::Running, None, None);
        let verdict = assess_session_jobs(&[running], COMMIT);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_TERMINAL));

        // A green receipt from a tool copy the daemon cannot vouch for.
        let mut untrusted = session_job(
            owner,
            &at(5),
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(COMMIT)),
        );
        untrusted.result.as_mut().unwrap().scoped_tool = None;
        let verdict = assess_session_jobs(&[untrusted.clone()], COMMIT);
        assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_TOOL_UNTRUSTED));
        // An older trusted rolling-tool run of the same owner at the head supplies it.
        let trusted = session_job(
            owner,
            &at(4),
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(COMMIT)),
        );
        let verdict = assess_session_jobs(&[untrusted, trusted.clone()], COMMIT);
        assert!(verdict.ok, "{verdict:?}");
        assert_eq!(verdict.job_id, Some(trusted.id));

        // A job that is not a verification run is no evidence.
        let mut build = session_job(
            owner,
            &at(6),
            JobState::Succeeded,
            Some(0),
            Some(green_receipt(COMMIT)),
        );
        build.params =
            JobParams::Test(serde_json::from_value(json!({})).expect("default test params"));
        let verdict = assess_session_jobs(&[build], COMMIT);
        assert_eq!(
            verdict.refusal.as_deref(),
            Some(CANDIDATE_NO_VERIFICATION_JOB)
        );
    }

    #[test]
    fn only_daemon_rolling_provenance_can_verify_a_synthetic_green_receipt() {
        use crate::agent_jobs::ScopedToolSource;
        for source in [ScopedToolSource::Candidate, ScopedToolSource::Sandbox] {
            for claimed_tool in [Value::Null, json!({"source": "rolling", "rev": OTHER})] {
                let mut receipt = green_receipt(COMMIT);
                if !claimed_tool.is_null() {
                    receipt["tool"] = claimed_tool;
                }
                let mut result = with_receipt(receipt);
                result.scoped_tool.as_mut().unwrap().source = source.clone();
                let untrusted = job(JobState::Succeeded, Some(0), Some(result));
                let verdict = assess_candidate(&untrusted, COMMIT);
                assert_eq!(verdict.ok, false);
                assert_eq!(verdict.refusal.as_deref(), Some(CANDIDATE_TOOL_UNTRUSTED));
                assert_eq!(verdict.scoped_tool.as_ref().unwrap().source, source);
                assert!(
                    verdict
                        .detail
                        .unwrap()
                        .contains("rerun scoped_test with the rolling tool copy")
                );

                let mut rolling = job(
                    JobState::Succeeded,
                    Some(0),
                    Some(with_receipt(green_receipt(COMMIT))),
                );
                rolling.owner_session_id = untrusted.owner_session_id;
                let verified = assess_candidate_with_alternatives(&untrusted, [&rolling], COMMIT);
                assert!(verified.ok, "{verified:?}");
                assert_eq!(verified.job_id, Some(rolling.id));
                assert_eq!(
                    verified.scoped_tool.unwrap().source,
                    ScopedToolSource::Rolling
                );
                let evidence = verified.tool_under_test.unwrap();
                assert_eq!(evidence.job_id, untrusted.id);
                assert_eq!(evidence.scoped_tool.unwrap().source, source);

                rolling.owner_session_id = Uuid::new_v4();
                assert_eq!(
                    assess_candidate_with_alternatives(&untrusted, [&rolling], COMMIT)
                        .refusal
                        .as_deref(),
                    Some(CANDIDATE_TOOL_UNTRUSTED)
                );
                rolling.owner_session_id = untrusted.owner_session_id;
                rolling.result.as_mut().unwrap().receipt.as_mut().unwrap()["head"] = json!(OTHER);
                assert_eq!(
                    assess_candidate_with_alternatives(&untrusted, [&rolling], COMMIT)
                        .refusal
                        .as_deref(),
                    Some(CANDIDATE_TOOL_UNTRUSTED)
                );
            }
        }
        let mut legacy = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        legacy.result.as_mut().unwrap().scoped_tool = None;
        assert_eq!(
            assess_candidate(&legacy, COMMIT).refusal.as_deref(),
            Some(CANDIDATE_TOOL_UNTRUSTED)
        );
    }

    #[test]
    fn head_mismatch_is_refused_and_the_delta_decides_docs_only() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(OTHER))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));
        assert!(!result.head_matches);
        assert_eq!(result.docs_only_delta, None);

        result.set_delta(&[
            "docs/agent-control.md".into(),
            "thoughts/shared/x.md".into(),
        ]);
        assert_eq!(result.docs_only_delta, Some(true));
        assert_eq!(result.delta_files, Some(2));
        assert!(result.delta_code_paths.is_empty());
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));
        assert!(!result.ok);

        result.set_delta(&["docs/a.md".into(), "crates/rsid/src/lib.rs".into()]);
        assert_eq!(result.docs_only_delta, Some(false));
        assert_eq!(result.delta_code_paths, vec!["crates/rsid/src/lib.rs"]);
    }

    #[test]
    fn a_delta_too_large_to_read_leaves_docs_only_unset_and_says_why() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(OTHER))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        result.set_delta_too_large("deadline");
        assert_eq!(result.docs_only_delta, None);
        assert_eq!(result.delta_files, None);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));
        assert!(!result.ok);
        let detail = result.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("too large") && detail.contains("deadline"),
            "{detail}"
        );
    }

    #[test]
    fn docs_paths_exclude_code_build_files_and_crate_docs() {
        for docs in [
            "docs/a.png",
            "thoughts/shared/n.txt",
            "README.md",
            ".claude/skills/x/SKILL.md",
        ] {
            assert!(is_docs_path(docs), "{docs}");
        }
        for code in [
            "crates/rsid/src/lib.rs",
            "crates/rsid/AGENTS.md",
            "scripts/scoped-test",
            "scripts/notes.md",
            "Cargo.toml",
            "Cargo.lock",
            "tools/released-migrations.json",
            ".config/nextest.toml",
        ] {
            assert!(!is_docs_path(code), "{code}");
        }
    }

    #[test]
    fn a_new_failure_is_refused_before_a_head_mismatch() {
        let mut receipt = green_receipt(OTHER);
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["new_failures"] = json!([
            {"package": "rsid", "kind": "lib", "target": "rsid", "test": "a::b"}
        ]);
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_NEW_FAILURES));
        assert_eq!(result.new_failures_total, 1);
        assert_eq!(result.new_failures.as_ref().expect("list")[0].test, "a::b");
    }

    #[test]
    fn a_receipt_naming_a_new_failure_records_it_whichever_refusal_outranks_it_8406() {
        let outranking: [(&str, fn(&mut Value)); 4] = [
            ("unresolved platform selector", |receipt| {
                receipt["platform_unresolved"] = json!([{
                    "filter": "rsid=bin:rsid:test(=native::changed)",
                    "host": "linux",
                    "reason": "effective target cfg unavailable"
                }]);
            }),
            ("interrupted run", |receipt| {
                receipt["failure_class"] = json!("infrastructure_interrupted");
            }),
            ("exhausted budget", |receipt| {
                receipt["failure_class"] =
                    json!(rsi_scoped_receipt::contract::FAILURE_CLASS_BUDGET_EXHAUSTED);
            }),
            ("static guard only", |receipt| {
                receipt["failure_class"] = json!("static_guard_only");
            }),
        ];
        for (case, outrank) in outranking {
            let mut receipt = green_receipt(COMMIT);
            receipt["ok"] = json!(false);
            receipt["exit_code"] = json!(1);
            receipt["new_failures"] = json!([]);
            outrank(&mut receipt);
            let judged = |receipt: &Value| {
                let job = job(
                    JobState::Failed,
                    Some(1),
                    Some(with_receipt(receipt.clone())),
                );
                assess_candidate(&job, COMMIT)
            };
            let quiet = judged(&receipt);
            assert_eq!(
                quiet.queue_refusal(),
                Some(CANDIDATE_JOB_NOT_GREEN),
                "{case}"
            );

            receipt["new_failures"] =
                json!([{"package": "rsid", "kind": "lib", "target": "rsid", "test": "a::b"}]);
            let mixed = judged(&receipt);
            assert_eq!(
                mixed.refusal.as_deref(),
                Some(CANDIDATE_JOB_NOT_GREEN),
                "{case}: the candidate verdict keeps its precedence"
            );
            assert_eq!(mixed.new_failures_total, 1, "{case}");
            assert_eq!(
                mixed.queue_refusal(),
                Some(CANDIDATE_NEW_FAILURES),
                "{case}"
            );
        }
        assert_eq!(
            assess_candidate(&job_with(green_receipt(COMMIT)), COMMIT).queue_refusal(),
            None
        );
    }

    fn red_receipt_with_baseline_red() -> Value {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["new_failures"] = json!([]);
        let red = json!({"package": "rsid", "kind": "lib", "target": "rsid", "test": "old::red"});
        receipt["failures"] = json!([red.clone()]);
        receipt["baseline_reds"] = json!([red]);
        receipt
    }

    #[test]
    fn a_red_receipt_that_is_not_baseline_only_is_refused_4453() {
        let cases: [(&str, fn(&mut Value)); 5] = [
            ("build_failed package", |r| {
                r["packages"][1] = json!({"package": "rsid", "status": "failed", "phase": "build_failed", "completed": 0});
            }),
            ("list_failed package", |r| {
                r["packages"][1] = json!({"package": "rsid", "status": "failed", "phase": "list_failed", "completed": 0});
            }),
            ("failure not named as a baseline red", |r| {
                r["failures"] = json!([
                    {"package": "rsid", "kind": "lib", "target": "rsid", "test": "old::red"},
                    {"package": "rsid", "kind": "lib", "target": "rsid", "test": "new::red"}
                ]);
            }),
            (
                "no baseline red at all (warning gate, unmatched filter)",
                |r| {
                    r["baseline_reds"] = json!([]);
                    r["failures"] = json!([]);
                },
            ),
            ("incomplete package", |r| {
                r["packages"][1] = json!({"package": "rsid", "status": "incomplete", "phase": "incomplete", "completed": 0});
            }),
        ];
        for (name, apply) in cases {
            let mut receipt = red_receipt_with_baseline_red();
            apply(&mut receipt);
            let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
            let result = assess_candidate(&job, COMMIT);
            assert!(!result.ok, "{name}: {result:?}");
            assert_eq!(
                result.refusal.as_deref(),
                Some(CANDIDATE_JOB_NOT_GREEN),
                "{name}"
            );
        }
        // The runner's own shape for a non-test red: new_failures is null.
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["packages"][1] =
            json!({"package": "rsid", "status": "failed", "phase": "build_failed", "completed": 0});
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
    }

    #[test]
    fn a_baseline_only_red_with_a_test_failed_package_still_passes_4453() {
        let mut receipt = red_receipt_with_baseline_red();
        receipt["packages"][1] = json!({"package": "rsid", "status": "failed", "phase": "test_failed", "completed": 480});
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.baseline_reds_total, 1);
    }

    #[test]
    fn baseline_reds_alone_do_not_block() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["new_failures"] = json!([]);
        receipt["baseline_reds"] = json!([
            {"package": "rsid", "kind": "lib", "target": "rsid", "test": "old::red"}
        ]);
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.baseline_reds_total, 1);
        assert_eq!(result.baseline_reds[0].test, "old::red");
        assert_eq!(result.new_failures, Some(Vec::new()));
    }

    #[test]
    fn a_red_run_without_a_baseline_comparison_is_not_green() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert_eq!(result.new_failures, None);
    }

    #[test]
    fn an_admission_timeout_is_its_own_refusal() {
        for code in [JOB_ADMISSION_TIMED_OUT, JOB_START_TIMED_OUT] {
            let result = AgentJobResultV1 {
                refusal: Some(code.into()),
                ..AgentJobResultV1::default()
            };
            let job = job(JobState::Failed, None, Some(result));
            let verdict = assess_candidate(&job, COMMIT);
            assert!(!verdict.ok);
            assert_eq!(
                verdict.refusal.as_deref(),
                Some(CANDIDATE_ADMISSION_TIMEOUT)
            );
            assert_eq!(verdict.job_refusal.as_deref(), Some(code));
        }
    }

    #[test]
    fn running_jobs_and_receipt_less_jobs_are_refused() {
        let running = job(JobState::Running, None, None);
        assert_eq!(
            assess_candidate(&running, COMMIT).refusal.as_deref(),
            Some(CANDIDATE_JOB_NOT_TERMINAL)
        );
        let bare = job(
            JobState::Succeeded,
            Some(0),
            Some(AgentJobResultV1::default()),
        );
        assert_eq!(
            assess_candidate(&bare, COMMIT).refusal.as_deref(),
            Some(CANDIDATE_RECEIPT_MISSING)
        );
        let mut plain = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        plain.params =
            JobParams::Test(serde_json::from_value(json!({})).expect("default test params"));
        assert_eq!(
            assess_candidate(&plain, COMMIT).refusal.as_deref(),
            Some(CANDIDATE_RECEIPT_MISSING)
        );
    }

    #[test]
    fn candidate_reports_static_guard_failure_text() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["static_guards"] =
            json!({"shard_gates": {"status": "fail", "detail": "ungated test at example.rs:4"}});
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.static_guards.unwrap()["shard_gates"]["detail"],
            "ungated test at example.rs:4"
        );
    }

    #[test]
    fn candidate_trims_passing_guard_detail_and_keeps_failing_detail() {
        let table = "x".repeat(6000);
        let passing =
            format!("crate-size metric: rsid code 10 -> 21 (delta +11), ceiling 172712\n{table}");
        let failing =
            format!("crate-size: rsid code 172800 -> 172900 (delta +100), ceiling 172712\n{table}");
        let mut receipt = green_receipt(COMMIT);
        receipt["static_guards"] = json!({
            "crate_size": {"status": "ok", "detail": passing},
            "shard_gates": {"status": "ok"},
            "other": {"status": "fail", "detail": failing},
        });
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let guards = assess_candidate(&job, COMMIT).static_guards.unwrap();
        let ok_detail = guards["crate_size"]["detail"].as_str().unwrap();
        assert!(ok_detail.len() < 300, "{} bytes", ok_detail.len());
        assert!(
            ok_detail.contains("(delta +11), ceiling 172712"),
            "{ok_detail}"
        );
        assert!(guards["shard_gates"].get("detail").is_none());
        let bad = guards["other"]["detail"].as_str().unwrap();
        assert!(
            bad.contains("rsid") && bad.contains("delta +100") && bad.contains("ceiling 172712")
        );
        assert_eq!(bad, failing);
    }

    #[test]
    fn no_job_is_a_verdict_with_the_owner_named() {
        let owner = Uuid::new_v4();
        let result = AgentCheckLandingCandidateResultV1::no_job(COMMIT, Some(owner));
        assert!(!result.ok);
        assert_eq!(
            result.refusal.as_deref(),
            Some(CANDIDATE_NO_VERIFICATION_JOB)
        );
        assert_eq!(result.job_owner_session_id, Some(owner));
    }

    #[test]
    fn request_validation_pins_the_shapes() {
        let ok = |job_id: Option<&str>, session: Option<Uuid>, commit: &str| {
            AgentCheckLandingCandidateRequestV1 {
                job_id: job_id.map(str::to_owned),
                source_session_id: session,
                source_commit: commit.into(),
            }
            .validate()
            .is_ok()
        };
        let session = Some(Uuid::new_v4());
        assert!(ok(None, session, COMMIT));
        assert!(ok(Some("a7f23944"), None, COMMIT));
        assert!(ok(Some("a7f23944-81a6"), None, COMMIT));
        assert!(ok(
            Some("a7f23944-81a6-4232-8ad0-e59a04269330"),
            session,
            COMMIT
        ));
        assert!(!ok(None, None, COMMIT));
        assert!(!ok(Some("a7f2394"), None, COMMIT));
        assert!(!ok(Some("A7F23944"), None, COMMIT));
        assert!(!ok(Some("a7f23944%"), None, COMMIT));
        assert!(ok(Some("a7f2394481a6"), None, COMMIT));
        assert!(!ok(Some("a7f2-394"), None, COMMIT));
        assert!(!ok(None, Some(Uuid::nil()), COMMIT));
        assert!(!ok(None, session, "0123"));
        assert!(!ok(None, session, &COMMIT.to_uppercase()));
        assert!(
            serde_json::from_value::<AgentCheckLandingCandidateRequestV1>(
                json!({"source_commit": COMMIT, "source_session_id": Uuid::new_v4(), "extra": 1})
            )
            .is_err()
        );
    }

    #[test]
    fn long_failure_lists_are_bounded_with_exact_totals() {
        let reds: Vec<Value> = (0..CANDIDATE_FAILURES_MAX + 7)
            .map(|index| json!({"package": "rsid", "kind": "lib", "target": "rsid", "test": format!("t{index}")}))
            .collect();
        let mut receipt = green_receipt(COMMIT);
        receipt["new_failures"] = json!([]);
        receipt["baseline_reds"] = json!(reds);
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert_eq!(result.baseline_reds.len(), CANDIDATE_FAILURES_MAX);
        assert_eq!(
            result.baseline_reds_total as usize,
            CANDIDATE_FAILURES_MAX + 7
        );
    }

    fn conflicting_receipt(head: &str) -> Value {
        let mut receipt = green_receipt(head);
        receipt["merges_cleanly_onto_rolling"] = json!(false);
        receipt["conflict_paths"] = json!(["crates/a.rs", "docs/b.md"]);
        receipt
    }

    #[test]
    fn a_signal_interruption_carries_its_class_and_stays_red_516() {
        for new_failures in [Value::Null, json!([])] {
            let mut receipt = green_receipt(COMMIT);
            receipt["ok"] = json!(false);
            receipt["new_failures"] = new_failures;
            receipt["failure_class"] = json!("infrastructure_interrupted");
            let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
            let result = assess_candidate(&job, COMMIT);
            assert!(!result.ok);
            assert_eq!(
                result.failure_class.as_deref(),
                Some("infrastructure_interrupted")
            );
            assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
            let wire = serde_json::to_value(&result).unwrap();
            assert_eq!(wire["failure_class"], "infrastructure_interrupted");
        }
    }

    #[test]
    fn a_budget_exhausted_run_carries_its_class_and_stays_red_754() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("infrastructure_budget_exhausted");
        let job = job(JobState::Failed, Some(124), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.failure_class.as_deref(),
            Some("infrastructure_budget_exhausted")
        );
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
    }

    #[test]
    fn a_midrun_admission_timeout_carries_its_class_and_stays_red_6661() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("infrastructure_midrun_admission_timeout");
        let job = job(JobState::Failed, Some(124), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.failure_class.as_deref(),
            Some("infrastructure_midrun_admission_timeout")
        );
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert!(
            result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("does not count toward the worker's two-run limit")),
            "{:?}",
            result.detail
        );
    }

    #[test]
    fn a_midrun_admission_timeout_after_a_red_lane_stays_a_counted_timeout_6661() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["midrun_admission_timeout"] = json!({"earlier_lane_red": true});
        let job = job(JobState::Failed, Some(124), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert_ne!(
            result.failure_class.as_deref(),
            Some("infrastructure_midrun_admission_timeout")
        );
        assert!(
            !result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("does not count toward")),
            "{:?}",
            result.detail
        );
    }

    #[test]
    fn a_network_red_carries_its_class_and_stays_red_uncounted_8859() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("infrastructure_network");
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.failure_class.as_deref(),
            Some("infrastructure_network")
        );
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert!(
            result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("rerun once") && d.contains("does not count toward")),
            "{result:?}"
        );
    }

    #[test]
    fn a_browser_infrastructure_red_carries_its_class_and_stays_red_uncounted_4762() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("infrastructure_browser");
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.failure_class.as_deref(),
            Some("infrastructure_browser")
        );
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert!(
            result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("rerun once") && d.contains("does not count toward")),
            "{result:?}"
        );
        assert_eq!(
            serde_json::to_value(&result).unwrap()["failure_class"],
            "infrastructure_browser"
        );
    }

    #[test]
    fn a_static_guard_only_red_carries_its_class_and_stays_red_739() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("static_guard_only");
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.failure_class.as_deref(), Some("static_guard_only"));
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
    }

    /// #1000: a zero-tests red on inputs rolling already holds is refused, red,
    /// and says it does not count.
    #[test]
    fn a_base_behind_rolling_red_carries_its_class_and_stays_red_1000() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("base_behind_rolling");
        let job = job(JobState::Failed, Some(1), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.failure_class.as_deref(), Some("base_behind_rolling"));
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert!(
            result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("does not count toward")),
            "{result:?}"
        );
    }

    #[test]
    fn a_pre_compile_refusal_carries_its_class_and_stays_red_759() {
        let mut receipt = green_receipt(COMMIT);
        receipt["ok"] = json!(false);
        receipt["new_failures"] = Value::Null;
        receipt["failure_class"] = json!("pre_compile_refused");
        let job = job(JobState::Failed, Some(2), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.failure_class.as_deref(), Some("pre_compile_refused"));
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_JOB_NOT_GREEN));
        assert!(
            result
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("does not count toward")),
            "{result:?}"
        );
    }

    #[test]
    fn a_receipt_without_the_merge_fields_still_parses_and_verifies() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.merges_cleanly_onto_rolling, None);
        assert!(result.conflict_paths.is_empty());
        let wire = serde_json::to_value(&result).unwrap();
        assert!(wire.get("merges_cleanly_onto_rolling").is_none());
        let old: AgentCheckLandingCandidateResultV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(old, result);
    }

    #[test]
    fn a_receipt_that_merges_cleanly_stays_ok() {
        let mut receipt = green_receipt(COMMIT);
        receipt["merges_cleanly_onto_rolling"] = json!(true);
        receipt["conflict_paths"] = json!([]);
        let job = job(JobState::Succeeded, Some(0), Some(with_receipt(receipt)));
        let result = assess_candidate(&job, COMMIT);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.merges_cleanly_onto_rolling, Some(true));
    }

    #[test]
    fn a_receipt_that_conflicts_is_refused_naming_the_paths() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(conflicting_receipt(COMMIT))),
        );
        let result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        assert_eq!(
            result.refusal.as_deref(),
            Some(CANDIDATE_CONFLICTS_WITH_ROLLING)
        );
        assert_eq!(result.merges_cleanly_onto_rolling, Some(false));
        assert_eq!(result.conflict_paths, ["crates/a.rs", "docs/b.md"]);
        let detail = result.detail.unwrap();
        assert!(detail.contains("crates/a.rs, docs/b.md"), "{detail}");
        assert!(
            detail.contains("merge origin/rolling (no rebase)"),
            "{detail}"
        );
    }

    /// #954: a green receipt typed `merge_drift` is still refused as a conflict
    /// with rolling (its `ok` stays true), and it reports the class.
    #[test]
    fn a_merge_drift_receipt_still_refuses_as_a_conflict_with_rolling_954() {
        let mut receipt = conflicting_receipt(COMMIT);
        receipt["failure_class"] = json!("merge_drift");
        let typed_job = job(JobState::Succeeded, Some(0), Some(with_receipt(receipt)));
        let result = assess_candidate(&typed_job, COMMIT);
        assert!(!result.ok);
        assert_eq!(result.failure_class.as_deref(), Some("merge_drift"));
        assert_eq!(
            result.refusal.as_deref(),
            Some(CANDIDATE_CONFLICTS_WITH_ROLLING)
        );
        assert_eq!(result.conflict_paths, ["crates/a.rs", "docs/b.md"]);
        // #1000: the refusal says the run is uncounted; an untyped one does not.
        let detail = result.detail.unwrap();
        assert!(detail.contains("does not count toward"), "{detail}");
        let untyped = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(conflicting_receipt(COMMIT))),
        );
        let plain = assess_candidate(&untyped, COMMIT);
        assert!(!plain.detail.unwrap().contains("does not count"));
    }

    #[test]
    fn a_stale_receipt_conflict_does_not_block_a_different_head() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(conflicting_receipt(OTHER))),
        );
        let result = assess_candidate(&job, COMMIT);
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));
    }

    #[test]
    fn a_clean_merge_over_the_path_bound_is_refused_with_the_limit_8574() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        assert!(result.ok);
        result.apply_rolling_merge(&RollingMergeProbe::OverPathBound {
            count: 5481,
            exact: true,
        });
        assert!(!result.ok);
        assert_eq!(
            result.refusal.as_deref(),
            Some(CANDIDATE_PATH_COUNT_OVER_BOUND)
        );
        let detail = result.detail.clone().unwrap();
        assert!(detail.contains("5481"), "{detail}");
        assert!(detail.contains("1024"), "{detail}");
        assert_eq!(result.merges_cleanly_onto_rolling_now, Some(true));
    }

    #[test]
    fn an_inexact_count_says_at_least_and_an_earlier_blocker_wins_8574() {
        let reason = path_count_over_bound_reason(1025, false);
        assert!(reason.contains("at least 1025"), "{reason}");
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(OTHER))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        let earlier = result.refusal.clone();
        assert!(earlier.is_some());
        result.apply_rolling_merge(&RollingMergeProbe::OverPathBound {
            count: 1025,
            exact: false,
        });
        assert_eq!(result.refusal, earlier);
    }

    #[test]
    fn a_fresh_conflict_refuses_a_verified_candidate() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        result.apply_rolling_merge(&RollingMergeProbe::Conflict(vec!["x.rs".into()]));
        assert!(!result.ok);
        assert_eq!(
            result.refusal.as_deref(),
            Some(CANDIDATE_CONFLICTS_WITH_ROLLING)
        );
        assert_eq!(result.merges_cleanly_onto_rolling_now, Some(false));
        assert_eq!(result.conflict_paths_now, ["x.rs"]);
        assert!(result.detail.unwrap().contains("x.rs"));
    }

    #[test]
    fn a_fresh_clean_probe_lifts_a_stale_receipt_conflict() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(conflicting_receipt(COMMIT))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        assert!(!result.ok);
        result.apply_rolling_merge(&RollingMergeProbe::Clean);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.refusal, None);
        assert_eq!(result.merges_cleanly_onto_rolling_now, Some(true));
        assert_eq!(result.merges_cleanly_onto_rolling, Some(false));
    }

    #[test]
    fn a_fresh_conflict_never_hides_an_earlier_blocker() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(OTHER))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        result.apply_rolling_merge(&RollingMergeProbe::Conflict(vec!["x.rs".into()]));
        assert_eq!(result.refusal.as_deref(), Some(CANDIDATE_HEAD_MISMATCH));
        assert_eq!(result.conflict_paths_now, ["x.rs"]);
    }

    #[test]
    fn an_unreadable_probe_leaves_the_verdict_alone() {
        let job = job(
            JobState::Succeeded,
            Some(0),
            Some(with_receipt(green_receipt(COMMIT))),
        );
        let mut result = assess_candidate(&job, COMMIT);
        result.apply_rolling_merge(&RollingMergeProbe::Unknown);
        assert!(result.ok);
        assert_eq!(result.merges_cleanly_onto_rolling_now, None);
    }
}
