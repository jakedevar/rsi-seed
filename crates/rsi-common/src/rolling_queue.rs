//! Wire types for the daemon-owned rolling merge queue (#1007).
//!
//! `AgentEnqueueLandingSource` admits one accepted source commit. A manager
//! also reads its own entries (`AgentListRollingQueue`) and withdraws a
//! still-`queued` one (`AgentCancelRollingQueueEntry`, #1964); the lander stays
//! the only publisher, so an admitted or gating entry is never touched. The
//! queue settings and the unfiltered queue view are operator-only
//! (`daemon_config` fields and `GetRollingQueue`).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

// #8574: the one bound on a landing candidate's changed paths; the lander refuses above it and scoped_test reports it first.
pub const LANDING_MAX_CHANGED_PATHS: usize = 1024;

/// The portion of `cargo metadata --no-deps` used by landing selection.
#[derive(Deserialize)]
pub struct WorkspaceMetadata {
    pub workspace_members: Vec<String>,
    pub packages: Vec<WorkspacePackage>,
}

/// A workspace package and its local dependencies and targets.
#[derive(Deserialize)]
pub struct WorkspacePackage {
    pub id: String,
    pub name: String,
    pub dependencies: Vec<WorkspaceDependency>,
    #[serde(default)]
    pub targets: Vec<WorkspaceTarget>,
}

/// A Cargo target's name and kinds.
#[derive(Deserialize)]
pub struct WorkspaceTarget {
    pub name: String,
    pub kind: Vec<String>,
}

/// A Cargo dependency's name and optional local path.
#[derive(Deserialize)]
pub struct WorkspaceDependency {
    pub name: String,
    pub path: Option<std::path::PathBuf>,
}

pub mod batch_fill;
mod cargo_gate;
pub mod docs_fast_path;
pub mod escape_set;
pub mod gate_chain;
pub use gate_chain::{GATE_ONLY_FROM_ARG, GATE_ONLY_ON_ARG};
pub mod host_gated;
pub mod model_control_scanner;
pub mod provenance;
pub use cargo_gate::{
    CARGO_SELECTION_LIST_PACKAGES, CARGO_SELECTION_MAX_GLOBAL_PATHS, CARGO_SELECTION_MAX_PACKAGES,
    CargoPackageSelectionV1, CargoSelectionSummaryV1, QUEUE_GENERIC_CARGO_FILTERS_UNSUPPORTED,
    RollingQueueGate,
};
pub use provenance::QueueProvenanceV1;

/// Integration destination published by the merge queue. Settlement must use
/// this destination too, regardless of the shared checkout's current branch.
pub const ROLLING_QUEUE_REMOTE: &str = "origin";
pub const ROLLING_QUEUE_BRANCH: &str = "rolling";
pub const ROLLING_QUEUE_TARGET_REF: &str = "refs/heads/rolling";

pub const ROLLING_QUEUE_MAX_TEST_FILTERS: usize = 32;
pub const ROLLING_QUEUE_MAX_FILTER_BYTES: usize = 256;
pub const ROLLING_QUEUE_MAX_IDEMPOTENCY_BYTES: usize = 128;
pub const ROLLING_QUEUE_MIN_BATCH_SIZE: u64 = 1;
pub const ROLLING_QUEUE_MAX_BATCH_SIZE: u64 = 8;
pub const ROLLING_QUEUE_DEFAULT_BATCH_SIZE: u32 = 4;
pub const ROLLING_QUEUE_LIST_MAX: usize = 200;
/// Wall-clock budget, in minutes, of ONE lander run of a batch (the full gate
/// and each bisect step each get it). Operator setting
/// `rolling_queue_gate_timeout_mins` (#1208, #3267). The default is about two
/// and a half times the slowest single gate observed under load (25 minutes),
/// so a stuck gate holds the queue for an hour at most (#1940). A batch as a
/// whole is bounded by a ceiling that scales with its bisect depth. A run past
/// its budget stops the lander; the members still suspect are refused
/// `queue_gate_timeout`, and members a red run had already left out are
/// returned to the queue.
pub const ROLLING_QUEUE_MIN_GATE_TIMEOUT_MINS: u64 = 30;
pub const ROLLING_QUEUE_MAX_GATE_TIMEOUT_MINS: u64 = 1440;
pub const ROLLING_QUEUE_DEFAULT_GATE_TIMEOUT_MINS: u32 = 60;
/// #8353: the batch filter budget, fitted to the 7-day gate walls (4k+ filters: mean 2178 s, max 2680 s).
pub const ROLLING_QUEUE_MIN_FILTER_BUDGET: u64 = 500;
pub const ROLLING_QUEUE_MAX_FILTER_BUDGET: u64 = 50_000;
pub const ROLLING_QUEUE_DEFAULT_FILTER_BUDGET: u32 = 8000;
/// Minimum minutes between two starts of the async full-library QA run
/// (`rolling-library-qa`, #2092) for one project's landings. Operator setting
/// `rolling_queue_full_qa_interval_mins` (#2112); landings published in
/// between coalesce into the next run, and 0 starts it as soon as the previous
/// run ends. The cap keeps one interval plus one 180-minute run inside the
/// eight-hour overdue deadline.
pub const ROLLING_QUEUE_MAX_FULL_QA_INTERVAL_MINS: u64 = 240;
pub const ROLLING_QUEUE_DEFAULT_FULL_QA_INTERVAL_MINS: u32 = 60;

/// Stable refusal codes; each is the whole `InvalidParam`/`PolicyDenied` text.
pub const QUEUE_DISABLED: &str = "queue_disabled";
/// An operator landing (#2055) names a source that `origin/rolling` already
/// contains; there is nothing to gate.
pub const QUEUE_SOURCE_ALREADY_ON_ROLLING: &str = "queue_source_already_on_rolling";
pub const QUEUE_SOURCE_INVALID: &str = "queue_source_invalid";
// #9027: neither the source sandbox nor the shared repository holds the commit.
pub const QUEUE_SOURCE_MISSING: &str = "queue_source_missing";
// #9027: retryable; the fetch of `source_branch` proved nothing.
pub const QUEUE_SOURCE_FETCH_FAILED: &str = "queue_source_fetch_failed";
// #8688: no accepted typed pre-merge receipt for a review-gated source.
pub const QUEUE_REVIEW_REQUIRED: &str = "queue_review_required";
// #8688: the receipt that admitted a queued entry no longer holds.
pub const QUEUE_REVIEW_PROOF_STALE: &str = "queue_review_proof_stale";
/// One accepted source carries multiple provisional declarations, which the
/// lander's per-source proof currently cannot audit as one unit.
pub const QUEUE_MULTIPLE_PROVISIONAL_MIGRATIONS: &str = "queue_multiple_provisional_migrations";
pub const QUEUE_FILTER_INVALID: &str = "queue_filter_invalid";
pub const QUEUE_KEY_INVALID: &str = "queue_idempotency_key_invalid";
/// #5675: one live (queued, admitted or gating) entry per source commit,
/// queue-wide. The refusal names the live entry (its id and state, who
/// enqueued it and, for the caller's own entry, its key) and records
/// nothing; a terminal entry never blocks a new key.
pub const QUEUE_DUPLICATE_SOURCE: &str = "queue_duplicate_source";
/// #5675: the idempotency-key prefix of the daemon's Issue-worker
/// auto-enqueue (#4080), which enqueues as the appointed manager.
pub const QUEUE_AUTO_ISSUE_KEY_PREFIX: &str = "auto-issue:";
/// A test filter selects no test (refused at enqueue, or reported by the gate
/// when "no tests to run" slips past the static check). Names the filter.
pub const QUEUE_FILTER_MATCHES_NO_TESTS: &str = "filter_matches_no_tests";
/// The lander's non-test `cargo check` of a changed crate (no
/// dev-dependencies, so no `test-seam`) failed (#1970). The refusal is
/// `release_build_failed:<crate>`; it is a red gate, attributable by bisecting.
pub const QUEUE_RELEASE_BUILD_FAILED: &str = "release_build_failed";
pub const QUEUE_NOT_AUTHORIZED: &str = "queue_not_authorized";
/// A manager or lead named a `source_session_id` outside its scope. Names the
/// field and the next step; the caller keeps its enqueue authority.
pub const QUEUE_SOURCE_SESSION_OUT_OF_SCOPE: &str = "queue_source_session_out_of_scope";
pub const QUEUE_REGATE_EXHAUSTED: &str = "queue_out_of_band_regate_exhausted";
/// #3480: the crash-loop breaker. An entry that was `gating` when the daemon
/// stopped, was re-gated after the restart, and was `gating` again at a second
/// stop is held as suspect: restart reconcile settles it `refused` with this
/// code instead of gating it a third time. Re-enqueue it alone (a new entry
/// starts with a clean count) from a lane that cannot signal the daemon.
pub const QUEUE_SUSPECT_CRASH_LOOP: &str = "queue_suspect_daemon_crash_loop";
/// #3480: daemon stops while one entry gates at which the breaker trips.
pub const QUEUE_CRASH_LOOP_STOP_LIMIT: u32 = 2;
/// #4730: stops that a watchdog restart record or a deploy restart explains do
/// not count toward [`QUEUE_CRASH_LOOP_STOP_LIMIT`]. A gate that really starves
/// or kills the hub would still trip the watchdog on every start, so the
/// breaker also trips at this many stops of any cause.
pub const QUEUE_EXPLAINED_STOP_LIMIT: u32 = 6;
/// Hub #3873: the lander could not read the remote `rolling` ref (`ls-remote`
/// or `fetch` still failing after its own retries). That says nothing about
/// the sources, so the queue returns the batch to `queued` (never bisects or
/// refuses it); this code is the requeue cause, and the terminal `failed`
/// refusal once [`QUEUE_REMOTE_READ_REQUEUE_LIMIT`] requeues were spent.
pub const QUEUE_REMOTE_READ_UNAVAILABLE: &str = "remote_read_unavailable";
/// Generic Cargo sources require a gate the queue does not yet provide.
pub const QUEUE_GENERIC_CARGO_GATE_UNAVAILABLE: &str = "queue_generic_cargo_gate_unavailable";
/// #4689 L1: a source that is neither the RSI repository nor a Cargo project
/// (Go, JS, Python, an empty tree) has no queue gate yet. Refused at enqueue,
/// before any filter derivation, and at claim, so it never reaches the RSI
/// lander.
pub const QUEUE_PROJECT_GATE_UNAVAILABLE: &str = "queue_project_gate_unavailable";
/// The lander's `failure_class=` evidence value for the same condition.
pub const LANDER_FAILURE_CLASS_REMOTE_READ: &str = "remote_read_unavailable";
/// Hub #3873: remote-read requeues one entry gets before it fails typed, so a
/// permanent outage cannot loop forever.
pub const QUEUE_REMOTE_READ_REQUEUE_LIMIT: u32 = 5;
// #7909: the lander's `failure_class=`, its message prefix and the queue's requeue/refusal code.
pub const QUEUE_ESCAPE_SET_RETRY_UNAVAILABLE: &str = "qa_escape_set_retry_unavailable";
// #7909: each requeue is a full gate, so a persistent cause gets few of them.
pub const QUEUE_ESCAPE_SET_RETRY_REQUEUE_LIMIT: u32 = 2;
// #9346: a gate the host broke (no space, quota, OOM kill, signal) is infrastructure, never a source defect.
pub const QUEUE_HOST_INFRASTRUCTURE: &str = "infrastructure_host_failure";
// #9346: each requeue is a full gate, so a persistent host fault gets few of them.
pub const QUEUE_HOST_INFRASTRUCTURE_REQUEUE_LIMIT: u32 = 2;
/// A source's merge onto the tip (or onto its batch predecessors) conflicted.
pub const QUEUE_BATCH_MERGE_CONFLICT: &str = "queue_batch_merge_conflict";
/// #2118: a typed enqueue warning, never a refusal: the new source would
/// conflict with the entry named (queued or in flight ahead of it).
pub const QUEUE_CONFLICTS_WITH_ENTRY: &str = "queue_conflicts_with_entry";
/// #2118: a typed enqueue warning: the new source conflicts with the rolling
/// tip itself, so the lander would refuse it `queue_batch_merge_conflict`.
pub const QUEUE_CONFLICTS_WITH_ROLLING: &str = "queue_conflicts_with_rolling";
/// An entry ahead already conflicts with rolling; these paths are attributed
/// to that entry rather than to the newly enqueued source.
pub const ENTRY_CONFLICTS_WITH_ROLLING: &str = "entry_conflicts_with_rolling";
/// #3336: a typed enqueue notice, NOT a conflict: the new source and the entry
/// ahead clash only on the version of the provisional migration the source
/// declares (add/add `vNNN.rs`, the `store/tests.rs` tail), which the renumber
/// tool proves and the lander resolves at landing. No action needed.
pub const QUEUE_RENUMBERABLE_WITH_ENTRY: &str = "queue_renumberable_with_entry";
/// #3336: like [`QUEUE_RENUMBERABLE_WITH_ENTRY`], against the rolling tip itself.
pub const QUEUE_RENUMBERABLE_WITH_ROLLING: &str = "queue_renumberable_with_rolling";
/// #3336: like [`QUEUE_RENUMBERABLE_WITH_ROLLING`], for an entry ahead.
pub const ENTRY_RENUMBERABLE_WITH_ROLLING: &str = "entry_renumberable_with_rolling";
/// Most conflicting paths one enqueue warning names.
pub const QUEUE_CONFLICT_WARNING_MAX_FILES: usize = 8;
/// #2907: a typed enqueue warning: the conflict scan hit its wall budget
/// before it probed every entry ahead, or a merge/renumber probe could not
/// decide. Entry-specific warnings name the entry in `entry_id` and
/// `entry_sequence`; an absent warning proves nothing for skipped probes.
pub const QUEUE_CONFLICT_SCAN_INCOMPLETE: &str = "queue_conflict_scan_incomplete";
/// #3545: infrastructure prevented the provisional proof from completing. It
/// says nothing about source validity and never settles sweep entries. #4067:
/// the agent enqueue records the entry with its proof pending
/// ([`QueueProvisionalProofState::Proving`]) and settles it in the background;
/// a proof still inconclusive after its bounded retries settles the entry
/// `refused` with this code (an infrastructure refusal: re-enqueue once the
/// named prerequisite is healthy). The synchronous operator and topology paths
/// still refuse with it and record no entry.
pub const PROVISIONAL_PROBE_INCONCLUSIVE: &str = "provisional_probe_inconclusive";
/// #2993: a retryable refusal of `AgentEnqueueLandingSource {derive_filters:true}`:
/// the rolling-tip read behind the filter derivation did not finish within the
/// call's wall bound (a slow or stalled git) and was killed. No entry was
/// recorded; call again with the same `idempotency_key`. Genuine git trouble,
/// so it stays andon friction (#2992); a derivation that is merely still
/// running is not refused at all, the entry is recorded with its filters
/// pending ([`QueueFiltersState::Deriving`]).
pub const QUEUE_TIP_READ_TIMEOUT: &str = "queue_tip_read_timeout";
/// #2993: the outcome refusal of an entry recorded with its filters pending
/// whose derivation then failed (the checker did not start, timed out or
/// printed no usable receipt). The entry settles `refused` and its enqueuer is
/// woken once with this code.
pub const QUEUE_FILTER_DERIVATION_FAILED: &str = "queue_filter_derivation_failed";
/// #2912: a retryable refusal of `AgentEnqueueLandingSource`: a git read of the
/// source probe did not finish within the call's wall bound (a slow or stalled
/// git) and was killed. No entry was recorded; call again with the same
/// `idempotency_key`.
pub const QUEUE_PROBE_TIMEOUT: &str = "queue_probe_timeout";
/// The lander's policy refused the source or its batch before any gate ran.
pub const QUEUE_BATCH_POLICY_REFUSED: &str = "queue_batch_policy_refused";
/// A migration-carrying source cannot take the next migration number in order.
pub const QUEUE_MIGRATION_OUT_OF_ORDER: &str = "queue_migration_out_of_order";
/// #3346: a `queued` source that declares a provisional migration which the
/// lander's transform, resolve and prove steps refuse against the rolling tip
/// (for example `unproved migration conflict`). The queue loop's sweep settles
/// it `refused` with the tool's reason, instead of letting it join a batch that
/// fails and bisects at gate time.
pub const PROVISIONAL_UNPROVABLE: &str = "provisional_unprovable";
/// #7946: no longer written (the compile probe only advises); stored refusals carry it.
pub const QUEUE_COMPILE_CONFLICT: &str = "queue_compile_conflict";
/// The published tip does not contain the source the batch reported landing.
pub const QUEUE_BATCH_ANCESTRY_UNVERIFIED: &str = "queue_batch_ancestry_unverified";
/// A red-batch bisect step failed to shrink the suspect window (a guard: the
/// remaining sources settle with this code rather than looping).
pub const QUEUE_BISECT_NO_PROGRESS: &str = "queue_bisect_no_progress";
/// A tree-wide static guard (for example `daemon-test-seams`) is red on the
/// base the gate fetched, not only on the candidate (hub #4269): `rolling`
/// itself is red. Every member of the batch is refused with this code, naming
/// the guard and the base SHA, instead of the bisect blaming one entry.
pub const QUEUE_BASE_RED: &str = "queue_base_red";
/// #8713: the lander's `failure_class=` for a crate-size refusal that only landings since the sources were cut explain.
pub const CRATE_SIZE_DRIFT_CLASS: &str = "crate_size_drift";
/// #8713: the queue refusal for that class; unlike `policy_refused:crate_size`, a repair retries it.
pub const QUEUE_CRATE_SIZE_DRIFT: &str = "queue_crate_size_drift";
/// The batch spent its whole gate wall-time budget
/// (`rolling_queue_gate_timeout_mins`); its unsettled members are refused
/// with this code instead of holding the queue (#1208).
pub const QUEUE_GATE_TIMEOUT: &str = "queue_gate_timeout";
/// The lander reported a source already integrated but the queue could not
/// confirm it on `origin/rolling` (#1208). A confirmed one settles published.
pub const QUEUE_SOURCE_ALREADY_INTEGRATED: &str = "queue_source_already_integrated";
/// `AgentListRollingQueue` / `AgentCancelRollingQueueEntry` (#1964): the
/// request does not match the closed schema.
pub const QUEUE_INVALID_REQUEST: &str = "queue_invalid_request";
pub const QUEUE_COMPLETES_REQUIRED: &str = "queue_completes_required";

// #8510: X8, the claim is stated by whoever enqueues, never defaulted from the link.
#[must_use]
pub fn completes_required_refusal(issue: i64) -> String {
    format!(
        "{QUEUE_COMPLETES_REQUIRED}: an enqueue that names issue {issue} states what the landing completes: `completes: [{issue}]` (plus every other Issue it fully resolves) closes it on publication, `completes: []` closes nothing (a slice, or a partial or red result)"
    )
}
/// The named entry does not exist or is outside the caller's scope (one code
/// for both, so the verb never confirms an entry the caller cannot see).
pub const QUEUE_ENTRY_NOT_FOUND: &str = "queue_entry_not_found";
/// The entry is admitted or gating: the lander owns it until it settles.
pub const QUEUE_ENTRY_IN_FLIGHT: &str = "queue_entry_in_flight";
/// The entry already settled (published, refused, failed or superseded by the
/// lander); there is nothing left to cancel.
pub const QUEUE_ENTRY_SETTLED: &str = "queue_entry_settled";
/// The cancel `reason` is empty, over [`ROLLING_QUEUE_MAX_CANCEL_REASON_BYTES`]
/// or holds a control character.
pub const QUEUE_REASON_INVALID: &str = "queue_reason_invalid";
/// The outcome refusal a cancelled entry settles with (state `superseded`).
pub const QUEUE_ENTRY_CANCELLED: &str = "queue_entry_cancelled";
/// A replacement must descend from the superseded entry's source commit.
pub const QUEUE_SUPERSEDES_NOT_DESCENDANT: &str = "queue_supersedes_not_descendant";
/// #3487: an `expedite` request from a caller that is not the current appointed
/// manager (an Epic lead, or a seat that cannot enqueue at all).
pub const QUEUE_EXPEDITE_NOT_AUTHORIZED: &str = "queue_expedite_not_authorized";
/// #3487: the `expedite.reason` is empty, over
/// [`ROLLING_QUEUE_MAX_EXPEDITE_REASON_BYTES`] or holds a control character.
pub const QUEUE_EXPEDITE_REASON_INVALID: &str = "queue_expedite_reason_invalid";
/// #3487: the project already holds [`ROLLING_QUEUE_MAX_EXPEDITED`] live expedited
/// entries; the refusal lists them. A manual `expedite` is refused with it, an
/// automatic (`qa`) expedite is never refused but stays ordinary and the enqueue
/// receipt carries this code in its `expedite_warning`.
pub const QUEUE_EXPEDITE_CAP_REACHED: &str = "queue_expedite_cap_reached";
/// #3487: most live (`queued`, `admitted` or `gating`) expedited entries one
/// project holds.
pub const ROLLING_QUEUE_MAX_EXPEDITED: usize = 2;
/// #3487: bounds of the recorded `expedite.reason`, in UTF-8 bytes.
pub const ROLLING_QUEUE_MAX_EXPEDITE_REASON_BYTES: usize = 256;
/// #3487: the label an Issue carries to make a `fixes_issue` landing expedite
/// automatically while that Issue is open.
pub const QUEUE_EXPEDITE_QA_LABEL: &str = "qa";
/// #3487: the reserved item an expedited entry is stored with inside
/// `test_filters_json` (no schema change, like the fix claims): this prefix and
/// the recorded reason.
pub const EXPEDITED_PREFIX: &str = "expedited=";
/// #7165: prefix for the daemon's enqueue-time verification refusal in `test_filters_json`.
pub const UNVERIFIED_PREFIX: &str = "unverified=";
/// #8406: ends the `unverified=` value a judgement that read the receipt's new failures recorded; a value without it predates that judgement.
/// Format: `unverified=<reason>;new_failures_judged`
pub const NEW_FAILURES_JUDGED_SUFFIX: &str = ";new_failures_judged";
/// #7165: verification refusal for a satellite source without an accepted attestation.
pub const UNVERIFIED_SATELLITE_ATTESTATION: &str = "satellite_unattested";
/// #8487: a re-merge of a verified head that only drops lines; the gate is its acceptance.
pub const UNVERIFIED_REMOVAL_ONLY_MERGE: &str = "removal_only_merge";
pub const ATTESTED_PREFIX: &str = "satellite_attested=";
/// #8510: one landing claims at most as many Issues as a `COVERS` line could name.
pub const ROLLING_QUEUE_MAX_COMPLETES: usize = 32;
pub const QUEUE_UNVERIFIED: &str = "queue_unverified";
/// #648 (hub #3721): the reserved item a descendant of an entry refused
/// `queue_conflicts_with_rolling` is stored with inside `test_filters_json` (no
/// schema change, like the expedite marker): this prefix, the refused entry's
/// queue position (its `sequence`) and `:` plus the refused entry's id. The
/// refused row is terminal and immutable and its `sequence` is the table key,
/// so the successor takes a fresh `sequence` and the admission order reads this
/// position instead.
pub const RESUME_POSITION_PREFIX: &str = "resume_position=";
/// #8405: a tip-induced refusal stays resumable by a descendant for 24 h (46 of 47 measured repairs came within 12 h).
pub const QUEUE_RESUME_WINDOW_SECS: i64 = 24 * 60 * 60;
/// #8405: the refusals the rolling tip causes, whose repair resumes the refused entry's queue position.
pub const QUEUE_TIP_INDUCED_REFUSALS: [&str; 3] = [
    QUEUE_CONFLICTS_WITH_ROLLING,
    QUEUE_BATCH_MERGE_CONFLICT,
    QUEUE_COMPILE_CONFLICT,
];
/// Terminal outcome for a queued entry replaced in place, without a wake.
pub const QUEUE_ENTRY_SUPERSEDED: &str = "queue_entry_superseded";
/// #2167: a landing that claims to fix known-red tests (`fixes_tests`,
/// `fixes_issue`) must turn every named test green in its gate. A claimed test
/// that still fails on the candidate (even where the base fails it too), or
/// that the gate's selection never ran, refuses the landing with this code.
pub const QUEUE_CLAIMED_FIX_STILL_RED: &str = "claimed_fix_still_red";
/// `fixes_issue` is not a positive display number, or `fixes_tests` holds a
/// name that is not a test name.
pub const QUEUE_FIXES_INVALID: &str = "queue_fixes_invalid";
/// The claimed tests, explicit `fixes_tests` plus those a `fixes_issue` body
/// lists, number more than [`ROLLING_QUEUE_MAX_FIXES_TESTS`] (#2175). The
/// refusal names the count and the limit; a claim set is never truncated,
/// because a partial claim would let a partial fix land.
pub const QUEUE_FIXES_TOO_MANY: &str = "queue_fixes_too_many";
/// `fixes_issue` names no Issue of the source's project.
pub const QUEUE_FIXES_ISSUE_NOT_FOUND: &str = "queue_fixes_issue_not_found";
/// `fixes_issue` names an Issue whose body has no `Failing tests:` line with a
/// test name on it: pass the names as `fixes_tests` instead.
pub const QUEUE_FIXES_ISSUE_LISTS_NO_TESTS: &str = "queue_fixes_issue_lists_no_failing_tests";
/// An exact claimed test is absent from the integrated candidate's inventory.
pub const QUEUE_FIXES_TEST_NOT_FOUND: &str = "queue_fixes_test_not_found";
/// The pinned inventory cannot be read or its bounded Rust probe cannot run.
pub const QUEUE_FIXES_INVENTORY_UNAVAILABLE: &str = "queue_fixes_inventory_unavailable";
/// Most explicit `fixes_tests` names one enqueue may carry, and the longest.
pub const ROLLING_QUEUE_MAX_FIXES_TESTS: usize = 64;
pub const ROLLING_QUEUE_MAX_TEST_NAME_BYTES: usize = 512;
/// The reserved item a fix claim is stored as inside the entry's
/// `test_filters_json` (#2167, no schema change). It names no workspace
/// package, so a lander that predates claims refuses it as an invalid filter:
/// a claim never degrades to an unchecked landing.
pub const FIX_CLAIM_FILTER_PREFIX: &str = "fixes_test=";
/// #2993: the reserved item an entry whose filter derivation is still running
/// is stored with inside `test_filters_json` (no schema change, like the fix
/// claims). The lander admits no entry carrying it; the derivation's end
/// replaces it with the filters, or settles the entry `refused`.
pub const FILTERS_DERIVING_MARKER: &str = "filters_state=deriving";
/// #3372: the reserved item an entry is stored with when its filter derivation
/// exceeded its budget (wall clock or diff size) and the entry was kept anyway:
/// no derived filters, so the lander's own bounded closure selection plus the
/// automatic full-library QA cover it. Unlike [`FILTERS_DERIVING_MARKER`] it
/// does not hold the entry back; it only records why the filters are what they
/// are.
pub const FILTERS_LANDER_SELECTS_MARKER: &str = "filters_state=lander_selects";
/// #4067: the reserved item an entry is stored with while the provisional
/// migration renumber proof of its source is still running in the background
/// (no schema change, like [`FILTERS_DERIVING_MARKER`]). The lander admits no
/// entry carrying it; the proof's end removes it (clear) or settles the entry
/// `refused` (`provisional_unprovable`, or `provisional_probe_inconclusive`
/// after its bounded retries).
pub const PROVISIONAL_PROOF_PROVING_MARKER: &str = "provisional_proof=proving";

/// #4067: where the provisional-migration renumber proof of an entry stands.
/// Absent on an entry whose source needs no proof or whose proof is clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueProvisionalProofState {
    /// `AgentEnqueueLandingSource` recorded the entry before the proof ran: it
    /// takes seconds (a scratch clone and two guard runs), more than the
    /// call's wall bound under load. The lander does not admit the entry
    /// meanwhile; the enqueuer gets the single outcome wake only if the proof
    /// refuses it.
    Proving,
}

/// #2993: where an entry's landing filters stand. Absent on an entry whose
/// filters are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueFiltersState {
    /// `AgentEnqueueLandingSource {derive_filters:true}` recorded the entry
    /// before the derivation finished. `test_filters` is empty until it does;
    /// the lander does not admit the entry meanwhile, and a failed derivation
    /// settles it `refused` (`queue_filter_derivation_failed`).
    Deriving,
    /// #3372: the derivation exceeded its budget (it timed out, or the diff is
    /// too wide to derive in time). The entry was recorded and is admitted with
    /// no derived filters (only the ones the caller named): the lander selects
    /// the tests itself (its bounded closure selection) and the automatic
    /// full-library QA covers the rest. Not a refusal and nothing to retry.
    LanderSelects,
}

/// Default and maximum page of `AgentListRollingQueue`.
pub const ROLLING_QUEUE_AGENT_LIST_DEFAULT: u32 = 50;
pub const ROLLING_QUEUE_AGENT_LIST_MAX: u32 = 100;
/// Longest cancel `reason` and longest outcome detail in a list row.
pub const ROLLING_QUEUE_MAX_CANCEL_REASON_BYTES: usize = 256;
pub const ROLLING_QUEUE_OUTCOME_DETAIL_BYTES: usize = 240;
/// #5382: the longest outcome detail one row carries in a `fields:full` list (a
/// gate's failing-test excerpts are 64 KiB at most), and the detail bytes one
/// whole response spends that way; rows past the budget keep the short detail.
pub const ROLLING_QUEUE_OUTCOME_FULL_DETAIL_BYTES: usize = 72 * 1024;
pub const ROLLING_QUEUE_FULL_DETAIL_RESPONSE_BYTES: usize = 512 * 1024;

/// Lifecycle of one queue entry. Strings match the SQLite CHECK exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingQueueEntryState {
    Queued,
    Admitted,
    Gating,
    Published,
    Refused,
    Failed,
    Superseded,
}

impl RollingQueueEntryState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Admitted => "admitted",
            Self::Gating => "gating",
            Self::Published => "published",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Superseded => "superseded",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => Self::Queued,
            "admitted" => Self::Admitted,
            "gating" => Self::Gating,
            "published" => Self::Published,
            "refused" => Self::Refused,
            "failed" => Self::Failed,
            "superseded" => Self::Superseded,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Published | Self::Refused | Self::Failed | Self::Superseded
        )
    }
}

/// Whether the source is bound to a ledger Work item. Reported, never required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingQueueBinding {
    Bound,
    Unbound,
}

impl RollingQueueBinding {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::Unbound => "unbound",
        }
    }
}

/// Typed per-source result delivered once to the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RollingQueueOutcome {
    pub landed_sha: Option<String>,
    /// Stable refusal code (`queue_*`, or a lander `policy_fence`).
    pub refusal: Option<String>,
    /// Failing test names the gate reported, if any.
    #[serde(default)]
    pub failing_tests: Vec<String>,
    /// Bounded tail of the lander's own message.
    pub detail: Option<String>,
    /// #3358: the entry that replaced this one in place (`supersedes`), set
    /// only on an entry settled `queue_entry_superseded`. A waiting land node
    /// follows it instead of failing. A cancel without a successor leaves it
    /// unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<Uuid>,
    // #8616: what the queue could not prove about the run behind this result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RollingQueueRunWarning>,
}

impl RollingQueueOutcome {
    pub fn warn(&mut self, warning: RollingQueueRunWarning) {
        let line = match &warning {
            RollingQueueRunWarning::LanderScopeUnconfirmed { unit } => {
                format!("queue_warning=lander_scope_unconfirmed unit={unit}")
            }
        };
        self.detail = Some(match self.detail.take() {
            Some(detail) => format!("{detail}\n{line}"),
            None => line,
        });
        self.warnings.push(warning);
    }
}

// Format: {"code":"lander_scope_unconfirmed","unit":"<unit>.scope"}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum RollingQueueRunWarning {
    LanderScopeUnconfirmed { unit: String },
}

/// One queue entry as reported to operators and enqueue receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQueueEntryV1 {
    /// Issue display number in the source project, for tracking queued work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<provenance::QueueClaimV1>,
    pub id: Uuid,
    pub sequence: i64,
    pub source_commit: String,
    pub source_session_id: Uuid,
    pub owner_epic_id: Option<Uuid>,
    pub binding: RollingQueueBinding,
    pub work_key: Option<String>,
    pub migration_version: Option<u32>,
    pub hot_files: Vec<String>,
    pub test_filters: Vec<String>,
    /// Queue-proven derived filters; absent on legacy entries, which stay strict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_test_filters: Vec<String>,
    /// The caller requested derivation, even if its result overlapped explicit
    /// filters or was empty. Legacy entries infer this from derived provenance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filter_derivation_requested: bool,
    /// #2167: the tests this landing claims to fix. The gate refuses it
    /// `claimed_fix_still_red` unless each one runs green on the candidate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixes_tests: Vec<String>,
    /// #2993: `deriving` while the derived filters are still pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters_state: Option<QueueFiltersState>,
    /// #4067: `proving` while the provisional-migration renumber proof is
    /// still running in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional_proof: Option<QueueProvisionalProofState>,
    /// #3487: why the entry is expedited (admitted into the next batch ahead of
    /// ordinary queued entries); absent on an ordinary entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expedite_reason: Option<String>,
    /// #7165: the enqueue-time verification refusal code for the exact source head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_failures_judged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
    /// #4452 S2: the gate that publishes the entry; `rsi` for every entry
    /// recorded before generic Cargo sources were admitted.
    #[serde(default)]
    pub gate: RollingQueueGate,
    /// #4452 S2: the package selection a `generic_cargo` entry was recorded
    /// with; absent while its derivation is pending and on every `rsi` entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_selection: Option<CargoPackageSelectionV1>,
    pub state: RollingQueueEntryState,
    pub outcome: Option<RollingQueueOutcome>,
    pub enqueued_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEnqueueLandingSourceRequestV1 {
    /// Issue display number in the source project, for tracking queued work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completes: Option<Vec<i64>>,
    /// Replace a queued entry in your cancellation scope with a descendant source at its
    /// queue position. Admitted/gating entries must be enqueued normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Uuid>,
    pub source_commit: String,
    // #9027: the daemon fetches this `origin` branch, so a fenced caller needs no fetch credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_branch: Option<String>,
    /// Explicit `PACKAGE=FILTER` landing filters: at most
    /// [`ROLLING_QUEUE_MAX_TEST_FILTERS`] of at most
    /// [`ROLLING_QUEUE_MAX_FILTER_BYTES`] bytes each (`queue_filter_invalid`
    /// otherwise). Prefer `derive_filters`, which has neither limit. With
    /// `derive_filters` these are extra filters: the queue gates the derived
    /// set plus these, never one in place of the other (#3264).
    #[serde(default)]
    pub test_filters: Vec<String>,
    /// #1807/#1781/#1786: let the queue derive the filters itself. The daemon
    /// runs `scripts/check-touched-shards` on the source's diff against the
    /// rolling tip, dedupes focused rsid/rsid-store filters that name the same
    /// expression across shards, and splits any filter over
    /// [`ROLLING_QUEUE_MAX_FILTER_BYTES`] into equivalent filters. A derived
    /// set over [`ROLLING_QUEUE_MAX_TEST_FILTERS`] is not refused. Combines
    /// with `test_filters` (the derived set plus those, #3264). Never copy,
    /// prune or split filters by hand. One call is enough (#2993): a derivation
    /// still running at the call's budget does not refuse the call; the entry is
    /// recorded `queued` with `filters_state: deriving`, the lander admits it
    /// once its filters land, and a derivation that fails settles it `refused`
    /// (`queue_filter_derivation_failed`) with the enqueuer's single outcome
    /// wake. Never poll or retry for the filters. #3372: a derivation that
    /// exceeds its budget (it times out, or the diff changes too many files to
    /// trace in time) is not refused either: the entry is kept with
    /// `filters_state: lander_selects` and only the filters the caller named, and
    /// the lander selects the tests itself (its bounded closure selection plus
    /// the automatic full-library QA).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub derive_filters: bool,
    /// #2167: the display number of an Issue of the source's project that
    /// this landing claims to fix. The queue adds the test names its body
    /// lists on `Failing tests:` lines (the qa Issue format) to `fixes_tests`;
    /// an Issue with no such name is refused
    /// `queue_fixes_issue_lists_no_failing_tests`. The queue resolves names
    /// against the integrated candidate inventory, independent of package hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixes_issue: Option<i64>,
    /// #2167: test names (as the gate and the QA run report them, for example
    /// `module::tests::name`) this landing claims to turn green. Its gate must
    /// run each one on the candidate and see it pass, or the landing is
    /// refused `claimed_fix_still_red`, also when the base fails it too (and
    /// when the gate did not run it). Enqueue adds exact filters for uncovered
    /// names in every matching package/target; unresolved names refuse
    /// `queue_fixes_test_not_found` before gate work. Combines with
    /// `derive_filters` or `test_filters`; at most
    /// [`ROLLING_QUEUE_MAX_FIXES_TESTS`], counting the names `fixes_issue`
    /// adds (`queue_fixes_too_many` otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixes_tests: Vec<String>,
    pub idempotency_key: String,
    /// #3487: expedite this landing, for the current appointed manager only (an
    /// Epic lead is refused `queue_expedite_not_authorized`). The entry is
    /// admitted into the next batch ahead of ordinary queued entries, in enqueue
    /// order among expedited ones; a gating batch is never preempted and the
    /// batch keeps every other policy. The reason is recorded on the entry. At
    /// most [`ROLLING_QUEUE_MAX_EXPEDITED`] live expedited entries per project
    /// (`queue_expedite_cap_reached` lists them). A `fixes_issue` naming an open
    /// Issue labelled `qa` expedites with no flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expedite: Option<QueueExpediteRequestV1>,
    /// #1235: the target project of a global manager seat acting inside its
    /// operator grant. Omitted means the caller's own project. A target the
    /// daemon checks against the grant, never caller identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    /// #1235: land from this in-reach session's sandbox instead of the
    /// caller's own. The caller's manager scope must reach the session; an
    /// explicit caller ID selects the caller's own sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<Uuid>,
}

/// #3487: the manager-only `expedite` of `AgentEnqueueLandingSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueExpediteRequestV1 {
    /// Why the landing jumps the queue, 1 to
    /// [`ROLLING_QUEUE_MAX_EXPEDITE_REASON_BYTES`] bytes, no control character;
    /// recorded on the entry and shown by `AgentListRollingQueue`.
    pub reason: String,
}

impl QueueExpediteRequestV1 {
    /// # Errors
    /// `queue_expedite_reason_invalid` for an empty, oversized or
    /// control-character reason.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.reason.trim().is_empty()
            || self.reason.len() > ROLLING_QUEUE_MAX_EXPEDITE_REASON_BYTES
            || self.reason.chars().any(char::is_control)
        {
            return Err(QUEUE_EXPEDITE_REASON_INVALID);
        }
        Ok(())
    }
}

impl AgentEnqueueLandingSourceRequestV1 {
    /// Validate the source OID, `PACKAGE=FILTER` pairs and replay key.
    ///
    /// # Errors
    /// Returns the stable `queue_*` code for the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.issue.is_some_and(|number| number < 1)
            || !valid_completes(self.completes.as_deref())
        {
            return Err(QUEUE_INVALID_REQUEST);
        }
        if !is_full_lower_hex_oid(&self.source_commit)
            || self
                .source_branch
                .as_deref()
                .is_some_and(|name| !valid_source_branch(name))
        {
            return Err(QUEUE_SOURCE_INVALID);
        }
        if self.test_filters.len() > ROLLING_QUEUE_MAX_TEST_FILTERS
            || self.test_filters.iter().any(|f| !valid_test_filter(f))
        {
            return Err(QUEUE_FILTER_INVALID);
        }
        if self.fixes_issue.is_some_and(|number| number < 1)
            || self.fixes_tests.iter().any(|name| !valid_test_name(name))
        {
            return Err(QUEUE_FIXES_INVALID);
        }
        if self.fixes_tests.len() > ROLLING_QUEUE_MAX_FIXES_TESTS {
            return Err(QUEUE_FIXES_TOO_MANY);
        }
        if let Some(expedite) = &self.expedite {
            expedite.validate()?;
        }
        let key = &self.idempotency_key;
        if key.is_empty() || key.len() > ROLLING_QUEUE_MAX_IDEMPOTENCY_BYTES || key.contains('\0') {
            return Err(QUEUE_KEY_INVALID);
        }
        Ok(())
    }
}

impl AgentEnqueueLandingSourceRequestV1 {
    /// The refusal text for a validation `code`: the stable code, then (for an
    /// over-size filter) the field path, the offending filter and the limit.
    #[must_use]
    pub fn refusal_detail(&self, code: &str) -> String {
        if code == QUEUE_FILTER_INVALID {
            if let Some(detail) = oversize_filter_detail("test_filters", &self.test_filters) {
                return format!("{code}: {detail}");
            }
        }
        if code == QUEUE_FIXES_TOO_MANY {
            return fix_claims_over_cap_detail(self.fixes_tests.len());
        }
        if code == QUEUE_SOURCE_INVALID && is_full_lower_hex_oid(&self.source_commit) {
            return format!(
                "{code}: source_branch must be a plain origin branch name, such as `rsi/<id>` (no `refs/heads/` or `origin/` prefix)"
            );
        }
        if code == QUEUE_SOURCE_INVALID {
            return format!(
                "{code}: source_commit must be a full 40-character lowercase commit id (`git rev-parse <ref>` prints one)"
            );
        }
        code.to_string()
    }
}

/// #9027: a branch name safe to put in a fetch refspec.
#[must_use]
pub fn valid_source_branch(name: &str) -> bool {
    name.len() <= 255
        && !name.starts_with("refs/")
        && !name.starts_with("origin/")
        && !name.starts_with('-')
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte))
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
        })
}

// #9027: `branch` is the `source_branch` the daemon fetched without finding `commit`.
#[must_use]
pub fn source_missing_refusal(
    commit: &str,
    repository: &std::path::Path,
    branch: Option<&str>,
) -> String {
    let repository = repository.display();
    match branch {
        Some(branch) => format!(
            "{QUEUE_SOURCE_MISSING}: origin branch `{branch}` does not hold {commit}, and neither does the shared repository {repository}; push the commit to that branch or name the branch that holds it"
        ),
        None => format!(
            "{QUEUE_SOURCE_MISSING}: {commit} is not in your sandbox or the shared repository {repository}; name its origin branch in source_branch"
        ),
    }
}

/// #5790: the `queue_source_invalid` text for a source commit that `checkout`,
/// the checkout a landing reads its source from, does not hold: the code, where
/// it looked, and how to bring the commit there or name a checkout that has it.
#[must_use]
pub fn source_not_in_checkout_refusal(commit: &str, checkout: &std::path::Path) -> String {
    let checkout = checkout.display();
    format!(
        "{QUEUE_SOURCE_INVALID}: commit {commit} is not in {checkout}, the checkout this landing reads its source from; fetch it there first (`git -C {checkout} fetch origin <branch>`; a satellite's head is pushed to origin), pass source_branch with AgentEnqueueLandingSource so the daemon fetches it, or name the session whose sandbox holds it (source_session_id, or `rsi land <session-id>` for the operator); a commit no rsid session owns lands with `rsi land <branch|commit>`, which adopts it into an RSI sandbox"
    )
}

/// The `queue_fixes_too_many` refusal text for `count` claimed tests: the code,
/// the count and the limit (#2175).
#[must_use]
pub fn fix_claims_over_cap_detail(count: usize) -> String {
    format!(
        "{QUEUE_FIXES_TOO_MANY}: {count} claimed tests, over the {ROLLING_QUEUE_MAX_FIXES_TESTS}-test limit; claim fewer tests (claims are never truncated)"
    )
}

/// #2175: refuse a claim set over [`ROLLING_QUEUE_MAX_FIXES_TESTS`] with
/// [`fix_claims_over_cap_detail`]. Applies to the combined explicit and
/// `fixes_issue`-listed claims; never truncates.
///
/// # Errors
/// The refusal text when `claims` holds more than the limit.
pub fn check_fix_claims_cap(claims: &[String]) -> Result<(), String> {
    if claims.len() > ROLLING_QUEUE_MAX_FIXES_TESTS {
        return Err(fix_claims_over_cap_detail(claims.len()));
    }
    Ok(())
}

/// Environment variable naming the directory the lander writes its gate receipt
/// to, one file per accepted source (`<full source sha>`), immediately before
/// its publish push (#4048). The file holds the gate's `gate_timing=` and
/// `claimed_fix_green=` lines, so a queue that finds the source already on
/// `origin/rolling` after a daemon restart can still report the first run's
/// gate receipt. The queue sets it; a manual landing leaves it unset.
pub const GATE_RECEIPT_DIR_ENV: &str = "SEED_LANDER_GATE_RECEIPT_DIR";

/// #6641: environment variable the queue sets for its lander, holding what the
/// batch waited for before its gate started, as [`pre_gate_wait_fields`]. The
/// lander appends the fields to every `gate_timing=` line it prints, so they
/// reach the queue outcome and the gate receipt. A manual landing leaves it
/// unset; an invalid value is ignored.
pub const PRE_GATE_WAIT_ENV: &str = "SEED_LANDER_PRE_GATE_WAIT";

// #8607: the queue's wall deadline for a lander run, so a red gate never outwaits it.
pub const GATE_DEADLINE_ENV: &str = "SEED_LANDER_GATE_DEADLINE_UNIX_MS";

const PRE_GATE_WAIT_KEYS: [&str; 3] = ["pre_gate_wait_secs", "tool_prep_secs", "slice_wait_secs"];

/// The `gate_timing=` fields of a batch's wait before its gate: the whole wait
/// from the batch's start (`pre_gate_wait_secs`), of which the lander's Rust
/// tool provisioning (`tool_prep_secs`) and the build-slice memory wait
/// (`slice_wait_secs`).
#[must_use]
pub fn pre_gate_wait_fields(total_secs: u64, tool_secs: u64, slice_secs: u64) -> String {
    format!(
        "{}={total_secs} {}={tool_secs} {}={slice_secs}",
        PRE_GATE_WAIT_KEYS[0], PRE_GATE_WAIT_KEYS[1], PRE_GATE_WAIT_KEYS[2]
    )
}

/// [`PRE_GATE_WAIT_ENV`] as the lander may print it: exactly the three
/// [`pre_gate_wait_fields`] keys, in order, each with a decimal value; anything
/// else is `None`, so the environment cannot inject other `gate_timing=` keys.
#[must_use]
pub fn parse_pre_gate_wait_fields(value: &str) -> Option<String> {
    let tokens: Vec<&str> = value.split(' ').collect();
    let valid = tokens.len() == PRE_GATE_WAIT_KEYS.len()
        && tokens.iter().zip(PRE_GATE_WAIT_KEYS).all(|(token, key)| {
            token
                .strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
                .is_some_and(|digits| {
                    !digits.is_empty()
                        && digits.len() <= 20
                        && digits.bytes().all(|b| b.is_ascii_digit())
                })
        });
    valid.then(|| value.to_owned())
}

/// #4048: write the gate's receipt `lines` into `dir`, one file per accepted
/// source. Each file is written to a sibling temp name and renamed, so a reader
/// never sees a partial receipt. Best effort: a receipt that cannot be written
/// costs the restart report its gate lines, never the landing.
pub fn write_gate_receipt(dir: &std::path::Path, sources: &[&str], lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let body = format!("{}\n", lines.join("\n"));
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!("gate receipt not persisted: {error}");
        return;
    }
    for source in sources {
        // A file name only: a source that is not a plain commit id gets no file.
        if source.is_empty() || !source.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let temp = dir.join(format!(".{source}.tmp"));
        let done = dir.join(source);
        if let Err(error) =
            std::fs::write(&temp, &body).and_then(|()| std::fs::rename(&temp, &done))
        {
            eprintln!("gate receipt not persisted for {source}: {error}");
        }
    }
}

/// The selection made for the actual merged gate candidate. For a batch it is
/// the shared selection, not a claim that each member selected every filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateFilterSelection {
    pub filters: Vec<String>,
    pub derived: Vec<String>,
    pub widened: bool,
}

/// This metadata shares the stored filter envelope but is never a test filter.
pub const GATE_SELECTION_PREFIX: &str = "gate_selection=";

/// The request must survive an empty or entirely overlapping derived result.
pub const FILTER_DERIVATION_REQUESTED_MARKER: &str = "filter_derivation=requested";

#[must_use]
pub fn split_filter_derivation_requested(stored: Vec<String>) -> (Vec<String>, bool) {
    let requested = stored
        .iter()
        .any(|item| item == FILTER_DERIVATION_REQUESTED_MARKER);
    (
        stored
            .into_iter()
            .filter(|item| item != FILTER_DERIVATION_REQUESTED_MARKER)
            .collect(),
        requested,
    )
}

#[must_use]
pub fn split_gate_selection(stored: Vec<String>) -> (Vec<String>, Option<GateFilterSelection>) {
    let mut selection = None;
    let rest = stored
        .into_iter()
        .filter(|item| {
            let Some(value) = item.strip_prefix(GATE_SELECTION_PREFIX) else {
                return true;
            };
            selection = serde_json::from_str(value).ok();
            false
        })
        .collect();
    (rest, selection)
}

/// The lander's gate receipt line carrying its [`GateFilterSelection`].
pub const GATE_FILTERS_RECEIPT_PREFIX: &str = "gate_filters_json=";

impl GateFilterSelection {
    /// This selection as one gate receipt line.
    #[must_use]
    pub fn receipt_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        format!("{GATE_FILTERS_RECEIPT_PREFIX}{json}")
    }

    /// The last selection line of a gate receipt. A malformed or inconsistent
    /// one is never evidence: every filter valid, every derived filter among
    /// them, and a widened gate derives nothing.
    #[must_use]
    pub fn from_receipt(text: &str) -> Option<Self> {
        let line = text
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(GATE_FILTERS_RECEIPT_PREFIX))?;
        let selection: Self = serde_json::from_str(line).ok()?;
        (selection.filters.iter().all(|f| valid_test_filter(f))
            && selection
                .derived
                .iter()
                .all(|f| selection.filters.contains(f))
            && (!selection.widened || selection.derived.is_empty()))
        .then_some(selection)
    }
}

/// #4588: the queue derived its filters against the rolling tip at enqueue, so
/// a gate re-selects them for the candidate it actually tests. Removes the
/// request marker from `envelope` (the queue-derived set) and returns the
/// derived filters among the gate's `filters` when it must re-select. A batch
/// with an unfiltered Rust member sends no filters: that wider gate stays.
#[must_use]
pub fn gate_reselects(
    envelope: &mut std::collections::BTreeSet<String>,
    filters: &[String],
) -> Option<std::collections::BTreeSet<String>> {
    let requested = envelope.remove(FILTER_DERIVATION_REQUESTED_MARKER);
    let previous: std::collections::BTreeSet<String> = envelope
        .iter()
        .filter(|filter| filters.contains(filter))
        .cloned()
        .collect();
    (!previous.is_empty() || (requested && !filters.is_empty())).then_some(previous)
}

/// The gate's filters for its candidate: the selector's `selected` result for
/// the candidate joined with the `previous` derived ones the candidate still
/// holds (#7421: never fewer tests than the enqueue-time selection), plus the
/// caller's filters, which stay strict. `present` says whether a previous
/// filter's package and `test:`/`bin:` target still exist at the candidate
/// ([`gate_filter_target_present`]); one that does not is left out, since
/// cargo refuses a missing target before any test runs (#7424). A previous
/// lib filter whose package remains is kept: the gate drops a derived lib
/// filter that selects no test (#4241) and widens an empty `rsid`/`rsid-store`
/// shard filter to its shard. An unreadable, empty or invalid result widens
/// the gate (its crates run unfiltered) rather than carry a stale target
/// forward.
#[must_use]
pub fn reselect_gate_filters(
    filters: &[String],
    previous: &std::collections::BTreeSet<String>,
    selected: Option<Vec<String>>,
    present: impl Fn(&str) -> bool,
) -> GateFilterSelection {
    let explicit: Vec<String> = filters
        .iter()
        .filter(|filter| !previous.contains(*filter))
        .cloned()
        .collect();
    let Some(selected) = selected
        .map(normalize_test_filters)
        .filter(|s| !s.is_empty() && s.iter().all(|f| valid_test_filter(f)))
    else {
        return GateFilterSelection {
            filters: explicit,
            derived: Vec::new(),
            widened: true,
        };
    };
    // #7421: the enqueue-time derivation stays in the gate beside the
    // candidate's own selection; selection only grows at the gate, except
    // for a target the candidate no longer has (#7424).
    let selected = normalize_test_filters(
        selected
            .into_iter()
            .chain(previous.iter().filter(|f| present(f)).cloned())
            .collect(),
    );
    let derived = selected
        .iter()
        .filter(|filter| !explicit.contains(filter))
        .cloned()
        .collect();
    GateFilterSelection {
        filters: merge_filters(selected, &explicit),
        derived,
        widened: false,
    }
}

/// #7424: whether the package of `filter` is a workspace member of
/// `metadata` and, for a `PKG=test:NAME[:...]` or `PKG=bin:NAME[:...]` filter,
/// whether that package still has a target of that kind and name. Any other
/// filter shape only needs its package.
#[must_use]
pub fn gate_filter_target_present(metadata: &WorkspaceMetadata, filter: &str) -> bool {
    let Some((package, value)) = filter.split_once('=') else {
        return false;
    };
    let members: std::collections::BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let Some(found) = metadata
        .packages
        .iter()
        .find(|p| p.name == package && members.contains(p.id.as_str()))
    else {
        return false;
    };
    let target = ["test", "bin"].into_iter().find_map(|kind| {
        let rest = value.strip_prefix(kind)?.strip_prefix(':')?;
        Some((kind, rest.split(':').next().unwrap_or_default()))
    });
    let Some((kind, name)) = target else {
        return true;
    };
    found
        .targets
        .iter()
        .any(|t| t.name == name && t.kind.iter().any(|k| k == kind))
}

/// #7421: the `gate_timing=` fields that say which base a gate's derived
/// filters were selected against: `filters_derived_at=<base>` once the gate
/// re-selected them for its candidate ([`reselect_gate_filters`]), with
/// `filters_reselect=selected derived_added=<n>` (the filters the enqueue-time
/// set lacked, so a stale derivation is visible) or `filters_reselect=widened`;
/// `filters_derived_at=none` when the gate had no derived filters to re-select.
#[must_use]
pub fn filters_derived_evidence(
    reselected: Option<(
        &str,
        &std::collections::BTreeSet<String>,
        &GateFilterSelection,
    )>,
) -> String {
    let Some((base, previous, gate)) = reselected else {
        return "filters_derived_at=none".into();
    };
    if gate.widened {
        return format!("filters_derived_at={base} filters_reselect=widened");
    }
    let added = gate
        .derived
        .iter()
        .filter(|filter| !previous.contains(*filter))
        .count();
    format!("filters_derived_at={base} filters_reselect=selected derived_added={added}")
}

/// The `suggested_filters` of a `check-touched-shards --json` receipt.
#[must_use]
pub fn selector_suggested_filters(stdout: &str) -> Option<Vec<String>> {
    let receipt: serde_json::Value = serde_json::from_str(stdout).ok()?;
    receipt
        .get("suggested_filters")?
        .as_array()?
        .iter()
        .map(|filter| filter.as_str().map(str::to_owned))
        .collect()
}

/// #8576: every filter a removed path's string-literal hit selected in a selector receipt, and whether the list is complete.
#[must_use]
pub fn selector_removed_literal_filters(stdout: &str) -> Option<(Vec<String>, bool)> {
    let receipt: serde_json::Value = serde_json::from_str(stdout).ok()?;
    let mut filters = Vec::new();
    for record in receipt.get("removed_path_literals")?.as_array()? {
        let filter = record.get("filter")?.as_str()?.to_owned();
        if !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    let omitted = receipt.get("removed_path_literals_omitted")?.as_u64()?;
    Some((filters, omitted == 0))
}

/// The one-line note of a `check-touched-shards --json` receipt whose runtime-input
/// selection skipped changed crate Markdown for readers listed in
/// `tools/test-markdown-blind.json` (#1056): `None` when none was skipped. The queue and
/// the lander log it so a skip is visible outside the scoped runner's receipt.
#[must_use]
pub fn selector_markdown_blind_note(stdout: &str) -> Option<String> {
    let receipt: serde_json::Value = serde_json::from_str(stdout).ok()?;
    let skipped = receipt
        .get("markdown_blind")?
        .get("skipped_readers")?
        .as_u64()?;
    let noun = if skipped == 1 { "reader" } else { "readers" };
    (skipped > 0).then(|| format!("markdown_blind skipped {skipped} {noun}"))
}

/// A digest of a derived set, small enough for a child's environment.
#[must_use]
pub fn derived_filters_digest(derived: &std::collections::BTreeSet<String>) -> String {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    for filter in derived {
        hash.update(filter.as_bytes());
        hash.update([0]);
    }
    format!("sha256:{}", hex::encode(hash.finalize()))
}

/// `stored` (an entry's filter envelope) with `selection` as its one gate
/// selection marker.
#[must_use]
pub fn with_gate_selection(
    mut stored: Vec<String>,
    selection: &GateFilterSelection,
) -> Vec<String> {
    stored.retain(|item| !item.starts_with(GATE_SELECTION_PREFIX));
    let json = serde_json::to_string(selection).unwrap_or_default();
    stored.push(format!("{GATE_SELECTION_PREFIX}{json}"));
    stored
}

/// `text` trimmed, cut to at most `max` bytes on a char boundary, `...` marking
/// a cut.
#[must_use]
pub fn clip_evidence(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// One queue entry's stored gate record (#2727): id, source commit, state,
/// filter envelope (JSON), outcome (JSON) and finish time.
pub type GateRecordRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

/// The most bytes of the derived-filter list in the landing-gate block.
const GATE_FILTERS_MAX: usize = 1_400;
/// The most failing-test names listed in the landing-gate block.
const GATE_FAILING_MAX: usize = 8;

/// #2727, #3498: a reviewer's landing-gate block for one queue entry: the
/// derived filters its gate ran (the published gate's own selection when it
/// recorded one, #4588), the state, the landed SHA, the failing tests and the
/// gate timing. `None` when `review_commit` pins another source: another
/// source's gate is no proof for it, while its own published commit is.
#[must_use]
pub fn gate_evidence_block(row: GateRecordRow, review_commit: Option<&str>) -> Option<String> {
    let (id, source, state, filters_json, outcome_json, finished_at) = row;
    let stored: Vec<String> = serde_json::from_str(&filters_json).unwrap_or_default();
    let (stored, selection) = split_gate_selection(stored);
    // Every queue marker (fix claims, states, derivation provenance) is one.
    let filters: Vec<String> = match &selection {
        Some(gate) => gate.derived.clone(),
        None => stored
            .into_iter()
            .filter(|item| !is_reserved_queue_marker(item))
            .collect(),
    };
    let outcome: serde_json::Value = outcome_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(serde_json::Value::Null);
    let text = |key: &str| outcome.get(key).and_then(serde_json::Value::as_str);
    if review_commit.is_some_and(|commit| commit != source && text("landed_sha") != Some(commit)) {
        return None;
    }
    let failing: Vec<&str> = outcome
        .get("failing_tests")
        .and_then(serde_json::Value::as_array)
        .map(|names| names.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    let mut listed = String::new();
    let mut shown = 0usize;
    for filter in &filters {
        if listed.len() + filter.len() + 2 > GATE_FILTERS_MAX {
            break;
        }
        if shown > 0 {
            listed.push_str(", ");
        }
        listed.push_str(filter);
        shown += 1;
    }
    if shown < filters.len() {
        listed.push_str(&format!(" ... ({} more not shown)", filters.len() - shown));
    }
    let mut lines = vec![
        format!(
            "queue entry {id}: source={source} state={state} landed_sha={} refusal={} finished_at={}",
            text("landed_sha").unwrap_or("none"),
            text("refusal").unwrap_or("none"),
            finished_at.as_deref().unwrap_or("unrecorded"),
        ),
        format!(
            "derived filters ({}): {}",
            filters.len(),
            if filters.is_empty() {
                "none recorded"
            } else {
                &listed
            }
        ),
        format!(
            "failing tests ({}): {}",
            failing.len(),
            if failing.is_empty() {
                "none".to_string()
            } else {
                failing
                    .iter()
                    .take(GATE_FAILING_MAX)
                    .map(|name| clip_evidence(name, 160))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
    ];
    if let Some(selection) = selection {
        lines.push(format!(
            "gate selection: batch filters={} widened={}",
            selection.filters.len(),
            selection.widened
        ));
    }
    if let Some(timing) = text("detail").and_then(|detail| {
        detail.lines().find_map(|line| {
            line.find("gate_timing=")
                .map(|at| clip_evidence(&line[at..], 300))
        })
    }) {
        lines.push(timing);
    }
    Some(lines.join("\n"))
}

/// Environment variable naming the file that carries the queue-derived filters
/// (a JSON array of strings) to the lander (#3615). One environment string is
/// capped at `MAX_ARG_STRLEN` (128 KiB on Linux), so a large derived set cannot
/// travel inline: `execve` fails with `E2BIG` before the lander starts.
pub const DERIVED_FILTERS_FILE_ENV: &str = "SEED_LANDER_DERIVED_FILTERS_FILE";

/// Legacy inline form (a JSON array). The lander accepts it from older daemons;
/// current queue launchers remove it and send only the file.
pub const DERIVED_FILTERS_INLINE_ENV: &str = "SEED_LANDER_DERIVED_FILTERS";

/// The most bytes the lander reads from a derived-filter file; a larger file
/// is refused rather than read into memory.
pub const DERIVED_FILTERS_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Read the derived filters the queue passed: the file named by
/// [`DERIVED_FILTERS_FILE_ENV`] when set, else the inline variable. An
/// unreadable, oversize or malformed file is the typed error
/// `queue_derived_filters_invalid: ...` (never read as "no derived filters",
/// which would loosen the gate); an absent source is the empty set.
pub fn read_derived_filters(
    file: Option<&std::ffi::OsStr>,
    inline: Option<&str>,
) -> Result<std::collections::BTreeSet<String>, String> {
    use std::io::Read as _;

    let invalid = |detail: String| format!("queue_derived_filters_invalid: {detail}");
    if let Some(path) = file {
        let shown = std::path::Path::new(path).display();
        let handle = std::fs::File::open(path).map_err(|e| invalid(format!("{shown}: {e}")))?;
        let mut bytes = Vec::new();
        handle
            .take(DERIVED_FILTERS_FILE_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| invalid(format!("{shown}: {e}")))?;
        if bytes.len() as u64 > DERIVED_FILTERS_FILE_MAX_BYTES {
            return Err(invalid(format!(
                "{shown} is over the {DERIVED_FILTERS_FILE_MAX_BYTES}-byte limit"
            )));
        }
        return serde_json::from_slice(&bytes).map_err(|e| invalid(format!("{shown}: {e}")));
    }
    match inline {
        Some(raw) => serde_json::from_str(raw).map_err(|e| invalid(format!("inline: {e}"))),
        None => Ok(std::collections::BTreeSet::new()),
    }
}

/// [`read_derived_filters`] from this process's environment (the lander).
pub fn derived_filters_from_env() -> Result<std::collections::BTreeSet<String>, String> {
    read_derived_filters(
        crate::identity::env_var_os(DERIVED_FILTERS_FILE_ENV).as_deref(),
        crate::identity::env_var(DERIVED_FILTERS_INLINE_ENV)
            .ok()
            .as_deref(),
    )
}

/// Describe the first filter in `filters` over [`ROLLING_QUEUE_MAX_FILTER_BYTES`]
/// bytes: `FIELD[i] is N bytes, over the 256-byte limit: "<truncated>"`.
#[must_use]
pub fn oversize_filter_detail(field: &str, filters: &[String]) -> Option<String> {
    oversize_filter_detail_at(field, filters, ROLLING_QUEUE_MAX_FILTER_BYTES)
}

/// [`oversize_filter_detail`] with an explicit byte `limit`.
#[must_use]
pub fn oversize_filter_detail_at(field: &str, filters: &[String], limit: usize) -> Option<String> {
    let (index, filter) = filters.iter().enumerate().find(|(_, f)| f.len() > limit)?;
    let mut shown: String = filter.chars().take(80).collect();
    if shown.len() < filter.len() {
        shown.push('…');
    }
    Some(format!(
        "{field}[{index}] is {} bytes, over the {limit}-byte limit: \"{shown}\"",
        filter.len()
    ))
}

fn is_full_lower_hex_oid(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// #2167: a test name as the gate and the QA run report it (`a::tests::b`):
/// ASCII letters, digits and `_:.-`, not starting with `-`, at most
/// [`ROLLING_QUEUE_MAX_TEST_NAME_BYTES`] bytes. The lander runs an isolated
/// retry only for names of this shape.
#[must_use]
pub fn valid_test_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= ROLLING_QUEUE_MAX_TEST_NAME_BYTES
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.-".contains(&byte))
}

/// #2172: the `Failing tests:` entries of a QA Issue, from the names a run
/// reported. A run reports a failure as `<binary> <test path>` (nextest) or as
/// a bare test path (libtest), and an older satellite also left nextest's
/// progress counter in front (`_5774/8220_ rsid::bin/rsid tests::a`, the
/// hub's display-safe form of `( 5774/8220) rsid::bin/rsid tests::a`). The
/// gate and [`failing_tests_listed`] speak test paths, so each entry is
/// reduced to its last word: one clean, deduplicated, sorted path per test.
#[must_use]
pub fn failing_test_paths(reported: &[String]) -> Vec<String> {
    let paths: std::collections::BTreeSet<&str> = reported
        .iter()
        .filter_map(|name| name.split_whitespace().next_back())
        .collect();
    paths.into_iter().map(str::to_owned).collect()
}

/// #185: the QA Issue's separate `Failing outcomes:` entries, from the names a
/// run reported: `<OUTCOME> <binary> <test path>`, one per exact binary+test
/// (`FAIL`, or `TIMEOUT` for a name the run labelled so), sorted and
/// deduplicated, with an older satellite's progress counter dropped. The
/// canonical `Failing tests:` line stays path-only ([`failing_test_paths`]);
/// this list keeps what that reduction loses, which binary and which outcome.
#[must_use]
pub fn failing_test_outcomes(reported: &[String]) -> Vec<String> {
    let outcomes: std::collections::BTreeSet<String> = reported
        .iter()
        .filter_map(|name| {
            let name = name.trim();
            let (label, rest) = match name.strip_prefix("TIMEOUT ") {
                Some(rest) => ("TIMEOUT", rest),
                None => ("FAIL", name),
            };
            let identity = rest
                .split_whitespace()
                .filter(|word| !is_hub_progress_word(word))
                .collect::<Vec<_>>()
                .join(" ");
            (!identity.is_empty()).then(|| format!("{label} {identity}"))
        })
        .collect();
    outcomes.into_iter().collect()
}

/// The hub's display-safe progress counter an older satellite left in a name:
/// `_5774/8220_`.
fn is_hub_progress_word(word: &str) -> bool {
    let Some((done, total)) = word
        .strip_prefix('_')
        .and_then(|inner| inner.strip_suffix('_'))
        .and_then(|inner| inner.split_once('/'))
    else {
        return false;
    };
    let is_count = |digits: &str| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    is_count(done) && is_count(total)
}

/// #2167: the entry's stored filter list: its filters, then one reserved
/// [`FIX_CLAIM_FILTER_PREFIX`] item per claimed test. The claims live in the
/// entry's existing `test_filters_json`, so no schema change is needed.
#[must_use]
pub fn encode_fix_claims(filters: &[String], fixes: &[String]) -> Vec<String> {
    filters
        .iter()
        .cloned()
        .chain(
            fixes
                .iter()
                .map(|name| format!("{FIX_CLAIM_FILTER_PREFIX}{name}")),
        )
        .collect()
}

/// #2993/#3372: which filters-state marker ([`FILTERS_DERIVING_MARKER`] or
/// [`FILTERS_LANDER_SELECTS_MARKER`]) the stored list carries, and the list
/// without it.
#[must_use]
pub fn split_filters_state(stored: Vec<String>) -> (Vec<String>, Option<QueueFiltersState>) {
    let state = stored.iter().find_map(|item| match item.as_str() {
        FILTERS_DERIVING_MARKER => Some(QueueFiltersState::Deriving),
        FILTERS_LANDER_SELECTS_MARKER => Some(QueueFiltersState::LanderSelects),
        _ => None,
    });
    let rest = stored
        .into_iter()
        .filter(|item| item != FILTERS_DERIVING_MARKER && item != FILTERS_LANDER_SELECTS_MARKER)
        .collect();
    (rest, state)
}

/// #4067: whether the stored list carries [`PROVISIONAL_PROOF_PROVING_MARKER`],
/// and the list without it.
#[must_use]
pub fn split_provisional_proof(
    stored: Vec<String>,
) -> (Vec<String>, Option<QueueProvisionalProofState>) {
    let proving = stored
        .iter()
        .any(|item| item == PROVISIONAL_PROOF_PROVING_MARKER);
    let rest = stored
        .into_iter()
        .filter(|item| item != PROVISIONAL_PROOF_PROVING_MARKER)
        .collect();
    (rest, proving.then_some(QueueProvisionalProofState::Proving))
}

/// #3487: the stored item that marks an entry expedited with its `reason`.
#[must_use]
pub fn encode_expedite(reason: &str) -> String {
    format!("{EXPEDITED_PREFIX}{reason}")
}

/// #3487: the recorded expedite reason in a stored filter list, and the list
/// without it.
#[must_use]
pub fn split_expedite(stored: Vec<String>) -> (Vec<String>, Option<String>) {
    let mut reason = None;
    let rest = stored
        .into_iter()
        .filter(|item| match item.strip_prefix(EXPEDITED_PREFIX) {
            Some(found) => {
                reason.get_or_insert_with(|| found.to_owned());
                false
            }
            None => true,
        })
        .collect();
    (rest, reason)
}

/// Hub #7165: the stored item that marks an entry unverified for `reason`.
/// Format: `unverified=<reason>`, or `unverified=<reason>;new_failures_judged` when `new_failures_judged` (#8406)
#[must_use]
pub fn encode_unverified(reason: &str, new_failures_judged: bool) -> String {
    let judged = if new_failures_judged {
        NEW_FAILURES_JUDGED_SUFFIX
    } else {
        ""
    };
    format!("{UNVERIFIED_PREFIX}{reason}{judged}")
}

/// The one parser of the queue's single-valued verdict markers (hub #7165
/// `unverified=`, laptop #1051 `satellite_attested=`): the first non-empty value
/// after `prefix` in a stored filter list, and the list without every item that
/// carries the prefix. An empty value is dropped, never trusted as a verdict.
/// Every reader of a stored list strips these markers through this function, so
/// no verdict item can reach a test filter or a cargo command.
#[must_use]
pub fn split_reserved_value(stored: Vec<String>, prefix: &str) -> (Vec<String>, Option<String>) {
    let mut value = None;
    let rest = stored
        .into_iter()
        .filter(|item| match item.strip_prefix(prefix) {
            Some(found) => {
                if !found.is_empty() {
                    value.get_or_insert_with(|| found.to_owned());
                }
                false
            }
            None => true,
        })
        .collect();
    (rest, value)
}

/// Hub #7165: the recorded unverified reason in a stored filter list, and the
/// list without it. An empty reason is dropped, never trusted as "verified".
/// Format: `(list without the item, (reason, new_failures_judged))`
#[must_use]
pub fn split_unverified(stored: Vec<String>) -> (Vec<String>, Option<(String, bool)>) {
    let (rest, value) = split_reserved_value(stored, UNVERIFIED_PREFIX);
    let verdict = value.map(|value| {
        match value
            .strip_suffix(NEW_FAILURES_JUDGED_SUFFIX)
            .filter(|reason| !reason.is_empty())
        {
            Some(reason) => (reason.to_owned(), true),
            None => (value, false),
        }
    });
    (rest, verdict)
}

/// Laptop #1051: the stored item that marks an entry's source as attested by a
/// satellite daemon's receipt: the hub's `peer` and the satellite's `job`.
#[must_use]
pub fn encode_attested(peer: uuid::Uuid, job: uuid::Uuid) -> String {
    encode_attested_value(&format!("{peer}:{job}"))
}

/// Laptop #1051: the stored item for an already-formed `<peer>:<job>` value (an
/// entry's `attested_by`, carried through a rewrite of its stored list).
#[must_use]
pub fn encode_attested_value(value: &str) -> String {
    format!("{ATTESTED_PREFIX}{value}")
}

/// The enqueue-time verification verdict of a source, recorded on its entry as
/// one reserved marker ([`append_verdict_marker`]; no schema change).
///
/// #7165: `unverified` records why the source has no acceptable green receipt at its exact head.
///
/// Both set is a contradiction and records `unverified` only: fail closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueVerdict<'a> {
    pub unverified: Option<&'a str>,
    /// #8406: the judgement that names `unverified` read the receipt's new failures; false records the reason as an entry from before that judgement.
    pub new_failures_judged: bool,
    pub attested: Option<crate::satellite_attestation::AttestedReceipt>,
    /// #7219: the entry's provenance document (serialised
    /// [`QueueProvenanceV1`]), stored by the same insert so a crash or a claim
    /// can never see an entry without its record. Observation only.
    pub provenance_json: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for QueueVerdict<'a> {
    /// A source judged only for an unverified reason (no attestation).
    fn from(unverified: Option<&'a str>) -> Self {
        Self {
            unverified,
            new_failures_judged: false,
            attested: None,
            provenance_json: None,
        }
    }
}

impl QueueVerdict<'_> {
    /// The `<peer>:<job>` value of the accepted attestation, as stored.
    #[must_use]
    pub fn attested_value(&self) -> Option<String> {
        self.attested
            .map(|receipt| format!("{}:{}", receipt.peer_id, receipt.job_id))
    }
}

/// `stored` with the verdict marker appended: the unverified marker when the
/// entry had no acceptable green receipt at its exact head at enqueue time, else
/// the attested marker (`attested` is the `<peer>:<job>` value) when a satellite
/// attestation was accepted for it, else nothing. Every rewrite of an entry's
/// stored list that rebuilds it from its parts carries the verdict through with
/// this, or a derivation finishing would turn a gate-alone entry back into a
/// batchable one.
#[must_use]
pub fn append_verdict_marker(
    mut stored: Vec<String>,
    unverified: Option<&str>,
    new_failures_judged: bool,
    attested: Option<&str>,
) -> Vec<String> {
    match (
        unverified.filter(|reason| !reason.is_empty()),
        attested.filter(|value| !value.is_empty()),
    ) {
        (Some(reason), _) => stored.push(encode_unverified(reason, new_failures_judged)),
        (None, Some(value)) => stored.push(encode_attested_value(value)),
        (None, None) => {}
    }
    stored
}

/// Laptop #1051: the `<peer>:<job>` an entry was attested with, and the list
/// without the marker. A value that is not exactly two lowercase UUIDs is
/// dropped, never trusted.
#[must_use]
pub fn split_attested(stored: Vec<String>) -> (Vec<String>, Option<String>) {
    let (rest, value) = split_reserved_value(stored, ATTESTED_PREFIX);
    let well_formed = value.filter(|value| {
        value.split_once(':').is_some_and(|(peer, job)| {
            [peer, job].iter().all(|part| {
                uuid::Uuid::parse_str(part).is_ok_and(|id| !id.is_nil() && id.to_string() == *part)
            })
        })
    });
    (rest, well_formed)
}

#[must_use]
pub fn valid_completes(completes: Option<&[i64]>) -> bool {
    completes.is_none_or(|numbers| {
        numbers.len() <= ROLLING_QUEUE_MAX_COMPLETES && numbers.iter().all(|number| *number >= 1)
    })
}

#[must_use]
pub fn unverified_reason_text(reason: &str) -> String {
    let detail = match reason {
        UNVERIFIED_REMOVAL_ONLY_MERGE => {
            "a re-merge of a verified head that only removes lines; the merge-queue gate is its acceptance, so run no further scoped_test"
        }
        UNVERIFIED_SATELLITE_ATTESTATION => {
            "the hub has no accepted scoped_test attestation for this satellite source and does not trust the report's own claim"
        }
        crate::agent_landing_candidate::CANDIDATE_NO_VERIFICATION_JOB => {
            "no scoped_test job exists for the source's session; run one at the exact head"
        }
        crate::agent_landing_candidate::CANDIDATE_JOB_NOT_TERMINAL => {
            "the scoped_test job has not finished"
        }
        crate::agent_landing_candidate::CANDIDATE_HEAD_MISMATCH => {
            "the newest scoped_test receipt is for another commit; run one at the exact source head"
        }
        crate::agent_landing_candidate::CANDIDATE_NEW_FAILURES
        | crate::agent_landing_candidate::CANDIDATE_JOB_NOT_GREEN
        | crate::agent_landing_candidate::CANDIDATE_WARNING_GATE_FAILED => {
            "the newest scoped_test run is not green at this head"
        }
        crate::agent_landing_candidate::CANDIDATE_TOOL_UNTRUSTED => {
            "the scoped_test run used a tool copy the daemon cannot vouch for; rerun it with the rolling tool"
        }
        _ => "no acceptable green scoped_test receipt at the exact head",
    };
    format!("{QUEUE_UNVERIFIED}: {reason}: {detail}")
}

/// #648: the stored item that makes a successor resume `position` of the
/// refused entry `prior`.
#[must_use]
pub fn encode_resume_position(position: i64, prior: uuid::Uuid) -> String {
    format!("{RESUME_POSITION_PREFIX}{position}:{prior}")
}

/// #648: the `(position, refused entry)` a stored filter list resumes, and the
/// list without the marker. A malformed marker is dropped, never trusted.
#[must_use]
pub fn split_resume_position(stored: Vec<String>) -> (Vec<String>, Option<(i64, uuid::Uuid)>) {
    let mut resumed = None;
    let rest = stored
        .into_iter()
        .filter(|item| {
            let Some(found) = item.strip_prefix(RESUME_POSITION_PREFIX) else {
                return true;
            };
            if resumed.is_none() {
                resumed = found.split_once(':').and_then(|(position, prior)| {
                    Some((position.parse().ok()?, prior.parse().ok()?))
                });
            }
            false
        })
        .collect();
    (rest, resumed)
}

/// #8405: a tip-induced refusal younger than the resume window is the one settled state a descendant may supersede.
#[must_use]
pub fn resumable_conflict_refusal(
    entry: &RollingQueueEntryV1,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let conflicted = entry.state == RollingQueueEntryState::Refused
        && entry
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.refusal.as_deref())
            .is_some_and(|refusal| QUEUE_TIP_INDUCED_REFUSALS.contains(&refusal));
    let Some(finished) = entry
        .finished_at
        .as_deref()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
    else {
        return false;
    };
    let age = now.signed_duration_since(finished.with_timezone(&chrono::Utc));
    conflicted && age <= chrono::Duration::seconds(QUEUE_RESUME_WINDOW_SECS)
}

/// Provenance shares the existing filter envelope, like fix claims and pending state.
pub const DERIVED_FILTER_PREFIX: &str = "derived_filter=";

#[must_use]
pub fn split_derived_filters(stored: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut filters = Vec::new();
    let mut derived = Vec::new();
    for item in stored {
        if let Some(filter) = item.strip_prefix(DERIVED_FILTER_PREFIX) {
            derived.push(filter.to_owned());
        } else {
            filters.push(item);
        }
    }
    (filters, derived)
}

/// The inverse of [`encode_fix_claims`]: `(filters, claimed tests)`.
#[must_use]
pub fn split_fix_claims(stored: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut filters = Vec::new();
    let mut fixes = Vec::new();
    for item in stored {
        match item.strip_prefix(FIX_CLAIM_FILTER_PREFIX) {
            Some(name) => fixes.push(name.to_owned()),
            None => filters.push(item),
        }
    }
    (filters, fixes)
}

/// #2167: the test names an Issue body lists on its `Failing tests:` lines
/// (the qa Issue format: `Failing tests: a, b (and N more)`) or on the base-red
/// filer's ``Test: `<id>` `` line (#2787), first occurrence first. Anything that
/// is not a test name is dropped.
#[must_use]
pub fn failing_tests_listed(body: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches(['-', '*']).trim_start();
        let Some(list) = line.strip_prefix("Failing tests:") else {
            // #2787: the gate base-red filer's Issue names its one test as
            // ``Test: `<id>` `` (backticks required, so a prose `Test: ...`
            // line is not read as a test name).
            if let Some(name) = line
                .strip_prefix("Test:")
                .map(str::trim)
                .and_then(|value| value.strip_prefix('`')?.strip_suffix('`'))
                .filter(|name| valid_test_name(name) && !names.iter().any(|seen| seen == name))
            {
                names.push(name.to_owned());
            }
            continue;
        };
        for item in list.split(',') {
            let Some((_, name)) = failing_item(item) else {
                continue;
            };
            if !names.iter().any(|seen| *seen == name) {
                names.push(name);
            }
        }
    }
    names
}

/// One entry of a `Failing tests:` list: the bare test path, or (#712) the
/// `<package> <target> <test>` form a cloud QA report prints, whose package
/// and integration target select `PKG=test:TARGET`. The ` (and N more)` tail
/// is ignored. Returns the optional (package, target) and the test name;
/// `None` for any other shape.
fn failing_item(item: &str) -> Option<(Option<(String, String)>, String)> {
    let item = item.split(" (").next().unwrap_or(item);
    let words: Vec<&str> = item.split_whitespace().collect();
    match words.as_slice() {
        [name] if valid_test_name(name) => Some((None, (*name).to_owned())),
        [package, target, name] if valid_test_name(name) => {
            let token = |value: &str| {
                !value.is_empty()
                    && !value.starts_with('-')
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            };
            (token(package) && token(target)).then(|| {
                (
                    Some(((*package).to_owned(), (*target).to_owned())),
                    (*name).to_owned(),
                )
            })
        }
        _ => None,
    }
}

/// #712: the `PKG=test:TARGET` filter of each `<package> <target> <test>` entry
/// an Issue body lists on its `Failing tests:` lines, first occurrence first.
fn failing_item_target_filters(body: &str) -> Vec<String> {
    let mut filters: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches(['-', '*']).trim_start();
        let Some(list) = line.strip_prefix("Failing tests:") else {
            continue;
        };
        for item in list.split(',') {
            let Some((Some((package, target)), _)) = failing_item(item) else {
                continue;
            };
            let filter = format!("{package}=test:{target}");
            if valid_test_filter(&filter) && !filters.contains(&filter) {
                filters.push(filter);
            }
        }
    }
    filters
}

/// The grammar a `Failing tests:` line accepts, with an example, for the
/// `queue_fixes_issue_lists_no_failing_tests` refusal (#712).
pub const FAILING_TESTS_GRAMMAR: &str = "accepted: a line `Failing tests: ENTRY[, ENTRY...]` where ENTRY is a test path (`a::b::c`) or `<package> <target> <test>` (the cloud QA form; selects PKG=test:TARGET), optionally ending `(and N more)`; or a ``Test: `<id>` `` line. Example: `Failing tests: rsi tui_integration snap_session_browser_200x58, rsid store::tests::red`";

/// #2167: `explicit` then each name of `listed` not already in it.
#[must_use]
pub fn union_fix_claims(explicit: &[String], listed: &[String]) -> Vec<String> {
    let mut claims = explicit.to_vec();
    for name in listed {
        if !claims.contains(name) {
            claims.push(name.clone());
        }
    }
    claims
}

/// #3264: the landing filters that select the tests an Issue names through its
/// `Shard command:` lines (the qa and gate base-red Issue format, the command
/// the gate ran when it saw the red). A `cargo test -p PKG --test NAME` command
/// selects `PKG=test:NAME` and `--bin NAME` selects `PKG=bin:NAME`; any other
/// command shape (a shard script, nextest, an `unrecorded` command) selects
/// nothing and is skipped. #3905: a `cargo test -p PKG --lib [<filter>]` command
/// (the lander's own base-red Issue format) selects the exact lib test
/// `PKG=test(=<path>)` of each test the body names on its `Failing tests:` or
/// ``Test: `<id>` `` lines, whatever the filter word was, when the body holds
/// one such package (several would not say which package owns which test). The queue adds these to the landing's filters
/// so a `fixes_issue` claim is never refused for a selection the Issue itself
/// names. First occurrence first, no duplicates, every filter queue-valid.
#[must_use]
pub fn shard_command_filters(body: &str) -> Vec<String> {
    let mut filters: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches(['-', '*']).trim_start();
        let Some(command) = line
            .strip_prefix("Shard command:")
            .map(str::trim)
            .map(|value| value.trim_matches('`'))
        else {
            continue;
        };
        let Some(filter) = cargo_test_target_filter(command) else {
            continue;
        };
        if valid_test_filter(&filter) && !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    for filter in failing_item_target_filters(body) {
        if !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    if let [package] = lib_packages(body).as_slice() {
        for name in failing_tests_listed(body) {
            let filter = format!("{package}=test(={name})");
            if valid_test_filter(&filter) && !filters.contains(&filter) {
                filters.push(filter);
            }
        }
    }
    filters
}

/// The distinct packages of the `Shard command:` lines shaped
/// `cargo test -p PKG --lib [<filter>] [-- ...]`, in order.
fn lib_packages(body: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches(['-', '*']).trim_start();
        let Some(command) = line
            .strip_prefix("Shard command:")
            .map(str::trim)
            .map(|value| value.trim_matches('`'))
        else {
            continue;
        };
        if let Some(package) = cargo_test_lib_package(command) {
            if !packages.iter().any(|seen| seen == package) {
                packages.push(package.to_owned());
            }
        }
    }
    packages
}

/// `PKG` of `cargo test -p PKG --lib [...]`; `None` for every other command
/// (including one that also names `--test` or `--bin`).
fn cargo_test_lib_package(command: &str) -> Option<&str> {
    let mut words = command.split_whitespace().take_while(|word| *word != "--");
    if words.next()? != "cargo" || words.next()? != "test" {
        return None;
    }
    let (mut package, mut lib) = (None, false);
    while let Some(word) = words.next() {
        match word {
            "-p" | "--package" => package = words.next(),
            "--lib" => lib = true,
            "--test" | "--bin" => return None,
            _ => {}
        }
    }
    let package = package?;
    (lib && !package.starts_with('-')
        && !package.is_empty()
        && package
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)))
    .then_some(package)
}

/// #3748: the exact lib filters for the tests an Issue names on its
/// `Failing outcomes:` lines (the full-library QA Issue format, which has no
/// `Shard command:` line). An entry `FAIL|TIMEOUT <pkg> <path>` whose binary id
/// is a bare package name is that package's lib test, so it selects
/// `PKG=test(=PATH)`; a `<pkg>::bin/NAME` or `<pkg>::test/NAME` binary, a bare
/// libtest path and any malformed entry select nothing and are skipped.
/// The `(and N more)` tail is ignored. First occurrence first, no duplicates,
/// every filter queue-valid.
#[must_use]
pub fn failing_outcome_lib_filters(body: &str) -> Vec<String> {
    failing_outcome_filters(body, |_, _| false)
}

fn failing_outcome_filters(
    body: &str,
    mut is_integration_target: impl FnMut(&str, &str) -> bool,
) -> Vec<String> {
    let mut filters: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = line.trim().trim_start_matches(['-', '*']).trim_start();
        let Some(list) = line.strip_prefix("Failing outcomes:") else {
            continue;
        };
        for item in list.split(',') {
            let item = item.split(" (").next().unwrap_or(item);
            let mut words = item.split_whitespace();
            let (Some(label), Some(package), Some(path), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                continue;
            };
            if !matches!(label, "FAIL" | "TIMEOUT") || !valid_test_name(path) {
                continue;
            }
            let token = |value: &str| {
                !value.is_empty()
                    && !value.starts_with('-')
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            };
            let filter = if token(package) {
                format!("{package}=test(={path})")
            } else if let Some((package, binary)) = package.split_once("::") {
                if !token(package) || !token(binary) || !is_integration_target(package, binary) {
                    continue;
                }
                format!("{package}=test:{binary}")
            } else {
                continue;
            };
            if valid_test_filter(&filter) && !filters.contains(&filter) {
                filters.push(filter);
            }
        }
    }
    filters
}

/// #3264, #3748: every filter an Issue's body selects for its tests: the
/// `Shard command:` targets, then the exact lib tests of its `Failing outcomes:`.
#[must_use]
pub fn issue_selecting_filters(body: &str) -> Vec<String> {
    issue_selecting_filters_with_targets(body, |_, _| false)
}

/// The Issue's shard and lib filters, plus `PKG=test:BIN` for each failing
/// `PKG::BIN` outcome whose integration target the caller confirms (#4166).
/// Target lookup belongs to the caller so this parser stays independent of
/// the checkout and can validate against the exact source commit.
#[must_use]
pub fn issue_selecting_filters_with_targets(
    body: &str,
    is_integration_target: impl FnMut(&str, &str) -> bool,
) -> Vec<String> {
    merge_filters(
        shard_command_filters(body),
        &failing_outcome_filters(body, is_integration_target),
    )
}

/// `PKG=test:NAME` or `PKG=bin:NAME` for `cargo test -p PKG --test|--bin NAME
/// [-- ...]`; `None` for every other command.
fn cargo_test_target_filter(command: &str) -> Option<String> {
    let mut words = command.split_whitespace().take_while(|word| *word != "--");
    if words.next()? != "cargo" || words.next()? != "test" {
        return None;
    }
    let (mut package, mut target) = (None, None);
    while let Some(word) = words.next() {
        match word {
            "-p" | "--package" => package = words.next(),
            "--test" => target = words.next().map(|name| ("test", name)),
            "--bin" => target = words.next().map(|name| ("bin", name)),
            _ => {}
        }
    }
    let (kind, name) = target?;
    let package = package?;
    let well_formed = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    };
    (well_formed(package)
        && well_formed(name)
        && !package.starts_with('-')
        && !name.starts_with('-'))
    .then(|| format!("{package}={kind}:{name}"))
}

/// #3264: `derived` then each filter of `extra` it does not already hold, so a
/// landing that asked for derivation and named its own filters gates both.
#[must_use]
pub fn merge_filters(derived: Vec<String>, extra: &[String]) -> Vec<String> {
    let mut merged = derived;
    for filter in extra {
        if !merged.contains(filter) {
            merged.push(filter.clone());
        }
    }
    merged
}

/// Queue metadata stored alongside filters is written by the daemon only.
#[must_use]
pub fn is_reserved_queue_marker(value: &str) -> bool {
    [
        EXPEDITED_PREFIX,
        DERIVED_FILTER_PREFIX,
        GATE_SELECTION_PREFIX,
        "filter_derivation=",
        "filters_state=",
        "provisional_proof=",
        FIX_CLAIM_FILTER_PREFIX,
        RESUME_POSITION_PREFIX,
        UNVERIFIED_PREFIX,
        ATTESTED_PREFIX,
    ]
    .iter()
    .any(|prefix| value.starts_with(prefix))
}

/// `PACKAGE=FILTER`, both non-empty, neither starting with `-` (the lander
/// refuses the same shapes; refusing here gives the owner an immediate answer).
#[must_use]
pub fn valid_test_filter(value: &str) -> bool {
    let Some((package, filter)) = value.split_once('=') else {
        return false;
    };
    value.len() <= ROLLING_QUEUE_MAX_FILTER_BYTES
        && !package.is_empty()
        && !filter.is_empty()
        && !package.starts_with('-')
        && !filter.starts_with('-')
        && !value.chars().any(char::is_control)
        && !is_reserved_queue_marker(value)
}

/// Make a derived filter set queue-valid: drop duplicates, drop focused
/// `rsid`/`rsid-store` filters that name an expression an earlier one already
/// names (a focused filter runs on one unsharded lib build of both packages,
/// so the shard and the package do not change what it selects), and split each
/// filter over [`ROLLING_QUEUE_MAX_FILTER_BYTES`] into equivalent filters.
/// The count is never capped; the first occurrence keeps its position.
#[must_use]
pub fn normalize_test_filters(filters: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for filter in filters {
        let key = focused_filter_key(&filter).unwrap_or_else(|| filter.clone());
        if !seen.insert(key) {
            continue;
        }
        for part in split_test_filter(&filter) {
            if !out.contains(&part) {
                out.push(part);
            }
        }
    }
    out
}

/// The expression a focused `rsid`/`rsid-store` filter selects, shard and
/// package stripped; `None` for a whole-shard filter or another package.
fn focused_filter_key(filter: &str) -> Option<String> {
    let (package, value) = filter.split_once('=')?;
    if !matches!(package, "rsid" | "rsid-store") {
        return None;
    }
    // Only a focused lib filter (`shard:S:EXPR` or a plain name) merges across
    // the two packages; target selectors such as `test:NAME` and `bin:NAME`
    // are per package and never merge.
    let expr = match value.strip_prefix("shard:") {
        Some(rest) => rest.split_once(':')?.1,
        None if value.contains(['(', ':']) => return None,
        None => value,
    };
    if expr.is_empty() {
        return None;
    }
    // A plain name is the substring filter `test(name)`.
    Some(if expr.contains(['(', ':']) {
        format!("focused:{expr}")
    } else {
        format!("focused:test({expr})")
    })
}

/// Split `filter` into equivalent filters of at most
/// [`ROLLING_QUEUE_MAX_FILTER_BYTES`] bytes. A filter that fits, or whose
/// shape cannot be split, is returned whole. Splits the alternatives of a
/// named-set regex `test(/^prefix(?:a|b|c)$/)` and top-level `|` unions of
/// `test(..)` atoms; the parts select exactly the union the whole selects.
#[must_use]
pub fn split_test_filter(filter: &str) -> Vec<String> {
    let whole = || vec![filter.to_owned()];
    if filter.len() <= ROLLING_QUEUE_MAX_FILTER_BYTES {
        return whole();
    }
    let Some((package, value)) = filter.split_once('=') else {
        return whole();
    };
    let (head, expr) = match value.strip_prefix("shard:").and_then(|r| r.split_once(':')) {
        Some((shard, expr)) => (format!("{package}=shard:{shard}:"), expr),
        None => (format!("{package}="), value),
    };
    let Some(shape) = SplitShape::parse(expr) else {
        return whole();
    };
    let pack = |parts: &[String]| {
        format!(
            "{head}{}{}{}",
            shape.open,
            parts.join(shape.sep),
            shape.close
        )
    };
    let mut out = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for part in &shape.parts {
        let mut trial = current.clone();
        trial.push(part.clone());
        if !current.is_empty() && pack(&trial).len() > ROLLING_QUEUE_MAX_FILTER_BYTES {
            out.push(pack(&current));
            current = vec![part.clone()];
        } else {
            current = trial;
        }
    }
    if !current.is_empty() {
        out.push(pack(&current));
    }
    if out.len() < 2 {
        return whole();
    }
    out
}

/// A filter expression as `open + parts.join(sep) + close`.
struct SplitShape {
    open: String,
    sep: &'static str,
    close: &'static str,
    parts: Vec<String>,
}

impl SplitShape {
    fn parse(expr: &str) -> Option<Self> {
        let union = split_top_level(expr, " | ");
        if union.len() > 1 && union.iter().all(|p| p.starts_with("test(")) {
            return Some(Self {
                open: String::new(),
                sep: " | ",
                close: "",
                parts: union,
            });
        }
        let body = expr
            .strip_prefix("test(/")?
            .strip_suffix("$/)")?
            .strip_suffix(')')?;
        let open = group_start(body)?;
        let parts = split_top_level(&body[open + 3..], "|");
        (parts.len() > 1).then(|| Self {
            open: format!("test(/{}(?:", &body[..open]),
            sep: "|",
            close: ")$/)",
            parts,
        })
    }
}

/// Byte index of the `(?:` that opens the group closed by the final `)` of
/// `body_without_close` (the text before the closing paren).
fn group_start(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut stack = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'(' => {
                stack.push(i);
                depth += 1;
            }
            b')' => {
                stack.pop()?;
                depth = depth.checked_sub(1)?;
            }
            _ => {}
        }
        i += 1;
    }
    let open = stack.pop()?;
    (stack.is_empty() && depth == 1 && body[open..].starts_with("(?:")).then_some(open)
}

/// Split `text` at `sep` occurrences outside any `(...)` and not escaped.
fn split_top_level(text: &str, sep: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let (mut depth, mut start, mut i) = (0i32, 0usize, 0usize);
    let mut parts = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if depth == 0 && text[i..].starts_with(sep) => {
                parts.push(text[start..i].to_owned());
                start = i + sep.len();
                i = start;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(text[start..].to_owned());
    parts
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEnqueueLandingSourceReceiptV1 {
    pub entry: RollingQueueEntryV1,
    /// True when an identical earlier request was replayed.
    pub replayed: bool,
    /// #2118: merges the queue would refuse `queue_batch_merge_conflict`,
    /// found by an in-memory `git merge-tree` of the source against the
    /// rolling tip and each live entry ahead of it, including those entries'
    /// existing conflicts with rolling. The entry is queued
    /// regardless (an entry ahead may still be withdrawn or refused); the
    /// enqueuer can have the worker merge first, or withdraw the entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_warnings: Vec<QueueConflictWarningV1>,
    /// #3487: set when the entry qualified for the automatic `qa` expedite but
    /// the project already held [`ROLLING_QUEUE_MAX_EXPEDITED`] live expedited
    /// entries, so it stayed ordinary: [`QUEUE_EXPEDITE_CAP_REACHED`] and the
    /// live expedited entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expedite_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_warning: Option<String>,
}

/// One predicted integration conflict found while enqueueing a source (#2118).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConflictWarningV1 {
    /// [`QUEUE_CONFLICTS_WITH_ENTRY`], [`QUEUE_CONFLICTS_WITH_ROLLING`],
    /// [`ENTRY_CONFLICTS_WITH_ROLLING`], [`QUEUE_CONFLICT_SCAN_INCOMPLETE`], or
    /// the non-conflict notices [`QUEUE_RENUMBERABLE_WITH_ENTRY`],
    /// [`QUEUE_RENUMBERABLE_WITH_ROLLING`] and [`ENTRY_RENUMBERABLE_WITH_ROLLING`]
    /// (#3336: a version clash the lander renumbers away).
    pub code: String,
    /// The entry ahead involved in the conflict, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_sequence: Option<i64>,
    /// The conflicting paths, at most [`QUEUE_CONFLICT_WARNING_MAX_FILES`].
    pub files: Vec<String>,
    pub detail: String,
}

/// Bounded outcome of a settled entry as `AgentListRollingQueue` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQueueOutcomeSummaryV1 {
    pub landed_sha: Option<String>,
    /// Stable refusal code (`queue_*`, or a lander `policy_fence`).
    pub refusal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_test_count: Option<u32>,
    /// The lander's message tail, cut to [`ROLLING_QUEUE_OUTCOME_DETAIL_BYTES`].
    pub detail: Option<String>,
}

impl RollingQueueOutcomeSummaryV1 {
    #[must_use]
    pub fn of(outcome: &RollingQueueOutcome) -> Self {
        Self::with_detail_limit(outcome, ROLLING_QUEUE_OUTCOME_DETAIL_BYTES)
    }

    /// [`Self::of`] keeping up to `max_detail` bytes of the detail.
    #[must_use]
    pub fn with_detail_limit(outcome: &RollingQueueOutcome, max_detail: usize) -> Self {
        Self {
            landed_sha: outcome.landed_sha.clone(),
            refusal: outcome.refusal.clone(),
            failing_test_count: Some(
                u32::try_from(outcome.failing_tests.len()).unwrap_or(u32::MAX),
            ),
            detail: outcome
                .detail
                .as_deref()
                .map(|detail| truncate_utf8(detail, max_detail)),
        }
    }

    /// Compact manager read: retain the refusal's first line, never timing or
    /// test detail. Full/state-filtered reads retain the existing summary.
    pub fn clip_for_default(&mut self) {
        self.failing_test_count = None;
        self.detail = self.detail.as_deref().and_then(|detail| {
            detail
                .lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| truncate_utf8(line.trim(), 160))
        });
    }
}

fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// One queue entry as `AgentListRollingQueue` and `AgentCancelRollingQueueEntry`
/// report it: bounded (no hot-file or filter lists), with the project, batch
/// and delivery identity a manager needs to track an entry across a seat
/// rotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRollingQueueEntryV1 {
    /// Issue display number in the source project, for tracking queued work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<i64>,
    pub id: Uuid,
    pub sequence: i64,
    pub state: RollingQueueEntryState,
    pub source_commit: String,
    pub project_id: Option<Uuid>,
    /// The session that enqueued it (immutable identity).
    pub enqueuer_session_id: Uuid,
    /// Where the outcome wake goes when it is not the enqueuer: the owning
    /// manager of a topology landing, or the successor after a seat rotation.
    pub wake_session_id: Option<Uuid>,
    pub owner_epic_id: Option<Uuid>,
    /// The batch that claimed it; `None` while still queued.
    pub batch_id: Option<Uuid>,
    pub migration_version: Option<u32>,
    pub test_filter_count: u32,
    /// #3487: the entry is admitted into the next batch ahead of ordinary
    /// queued entries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expedited: bool,
    /// #3487: why it is expedited, as the enqueuer recorded it (or the
    /// automatic `qa` rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expedite_reason: Option<String>,
    /// #7165: the enqueue-time verification refusal code for the exact source head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
    /// #4452 S2: the gate that publishes the entry, named only when it is not
    /// `rsi`.
    #[serde(default, skip_serializing_if = "RollingQueueGate::is_rsi")]
    pub gate: RollingQueueGate,
    /// #4452 S2: the recorded package selection of a `generic_cargo` entry,
    /// bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_selection: Option<CargoSelectionSummaryV1>,
    /// #4850: on a `queued` entry, the latest claim that admitted later
    /// entries ahead of it; absent when none ever did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overtaken: Option<RollingQueueOvertakenV1>,
    /// #7219: what the queue recorded about the source at enqueue (producing
    /// session, `scoped_test` receipt, changed files, line counts and crates).
    /// Read only by a `fields: full` listing; absent for an entry recorded before
    /// it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<provenance::QueueProvenanceV1>,
    pub outcome: Option<RollingQueueOutcomeSummaryV1>,
    pub enqueued_at: String,
    pub finished_at: Option<String>,
}

impl AgentRollingQueueEntryV1 {
    /// Fit this row's outcome to the read. A compact read clips it. A `full`
    /// read (#5382) keeps the stored detail, a red gate's failing-test excerpts
    /// (64 KiB at most), up to [`ROLLING_QUEUE_OUTCOME_FULL_DETAIL_BYTES`]; the
    /// whole response spends at most `budget` bytes of detail beyond the short
    /// cut, newest rows first, and a row past it keeps the short detail.
    /// `stored` is the entry's full outcome.
    pub fn fit_outcome(
        &mut self,
        stored: Option<&RollingQueueOutcome>,
        full: bool,
        budget: &mut usize,
    ) {
        if let (Some(view), Some(stored)) = (&mut self.outcome, stored) {
            view.fit(stored, full, budget);
        }
    }
}

impl RollingQueueOutcomeSummaryV1 {
    /// [`AgentRollingQueueEntryV1::fit_outcome`] for one summary and the
    /// `stored` outcome it summarizes.
    pub fn fit(&mut self, stored: &RollingQueueOutcome, full: bool, budget: &mut usize) {
        if !full {
            self.clip_for_default();
            return;
        }
        let max = (*budget)
            .min(ROLLING_QUEUE_OUTCOME_FULL_DETAIL_BYTES)
            .max(ROLLING_QUEUE_OUTCOME_DETAIL_BYTES);
        *self = Self::with_detail_limit(stored, max);
        let kept = self.detail.as_ref().map_or(0, String::len);
        *budget = budget.saturating_sub(kept.saturating_sub(ROLLING_QUEUE_OUTCOME_DETAIL_BYTES));
    }
}

/// #4850: why a queued entry is still waiting while later entries gate: the
/// latest claim that passed it. `reason` is `expedited` (only expedited
/// entries passed it), `other_project` or `other_repository` (a batch of
/// another project or repository took later entries), or `lane_not_disjoint`
/// (a lane beside a gating batch took later entries whose packages it could
/// gate). The entry keeps its queue position; it is claimed when it heads the
/// admission order.
/// #7705: `batch_admission` means the entry did not fit the first lane's batch.
/// #8076: `awaiting_preparation` means its filters or provisional proof were not finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQueueOvertakenV1 {
    /// How many claims have passed it.
    pub count: u32,
    /// The batch of the latest one.
    pub batch_id: Option<Uuid>,
    pub reason: String,
    /// How many members of that batch were behind it.
    pub passed_by: u32,
    pub at: String,
}

/// `AgentListRollingQueue` (#1964): the caller's own scope of the queue,
/// newest first. Authority is derived from the transport-bound caller, never
/// from this request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListRollingQueueRequestV1 {
    /// `full` restores historical entries and the existing outcome detail.
    /// An explicit `state` also restores both, for targeted diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<RollingQueueFieldsV1>,
    /// Only entries in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<RollingQueueEntryState>,
    /// Narrow to one project inside your scope (a portfolio seat: one covered
    /// project). Omitted means every entry in your scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    /// Page size, [`ROLLING_QUEUE_AGENT_LIST_MAX`] at most (default
    /// [`ROLLING_QUEUE_AGENT_LIST_DEFAULT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Page cursor: only entries with a smaller sequence (the previous
    /// page's `next_before_sequence`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sequence: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingQueueFieldsV1 {
    Summary,
    Full,
}

impl AgentListRollingQueueRequestV1 {
    #[must_use]
    pub fn full_output(&self) -> bool {
        self.fields == Some(RollingQueueFieldsV1::Full) || self.state.is_some()
    }
    /// # Errors
    /// `queue_invalid_request` for an out-of-range limit or cursor.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .limit
            .is_some_and(|limit| limit == 0 || limit > ROLLING_QUEUE_AGENT_LIST_MAX)
            || self.before_sequence.is_some_and(|cursor| cursor < 1)
            || self.project_id.is_some_and(|project| project.is_nil())
        {
            return Err(QUEUE_INVALID_REQUEST);
        }
        Ok(())
    }

    /// The page size this request asks for.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.limit.unwrap_or(ROLLING_QUEUE_AGENT_LIST_DEFAULT) as usize
    }
}

/// The newest `rolling` commit a full-library QA run proved green with every
/// landing it owed covered (#2646). Read from the queue's own `bounded_qa_finished`
/// receipts: there is no pointer file to land, so it cannot go stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQaGreenV1 {
    /// The full commit the run tested (the pinned rolling snapshot).
    pub sha: String,
    /// When the passing receipt was recorded (RFC3339).
    pub passed_at: String,
    /// The QA job that ran it (the hub's, or the satellite's run id binding).
    pub job_id: Option<Uuid>,
}

/// Longest `open_qa_issues` list one health snapshot carries.
pub const ROLLING_HEALTH_MAX_QA_ISSUES: usize = 8;
/// Most failing test names a QA notice carries.
pub const QA_NOTICE_MAX_FAILING_TESTS: usize = 8;
/// The receipt warning code of a deploy whose SHA no full-library QA run
/// proved green (#2743).
pub const DEPLOY_WARNING_NOT_QA_GREEN: &str = "not_qa_green";

/// One open `qa` Issue: a full-library QA red, a red a gate saw on the base,
/// or incomplete QA coverage (#2743).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQaIssueV1 {
    pub number: i64,
    pub title: String,
    /// `Open` or `InProgress`.
    pub status: String,
    pub priority: Option<u8>,
    /// RFC3339.
    pub created_at: String,
}

/// Whether `rolling` is known good (#2743): the open `qa` Issues of a project
/// and the newest full-library-green SHA with its age. A manager reads it
/// before it chooses work or a deploy SHA; a red `rolling` is the first thing
/// the seat must act on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingHealthV1 {
    /// Why the latest full-library placement fell back to the hub, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_hub_fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_qa_lane_suspended: Option<crate::cloud_qa_lane::CloudQaLaneSuspensionV1>,
    /// The newest SHA a full-library QA run proved green; `None` before one.
    #[serde(default)]
    pub qa_green: Option<RollingQaGreenV1>,
    /// Whole seconds since `qa_green.passed_at`, read when this snapshot was
    /// taken; `None` without a green SHA.
    #[serde(default)]
    pub qa_green_age_secs: Option<i64>,
    /// Open `qa` Issues, lowest priority number first, then oldest.
    #[serde(default)]
    pub open_qa_issues: Vec<RollingQaIssueV1>,
    /// How many open `qa` Issues exist (`open_qa_issues` is capped at
    /// `ROLLING_HEALTH_MAX_QA_ISSUES`).
    #[serde(default)]
    pub open_qa_issues_total: u32,
    /// #6993: how many of the project's bounded-QA obligations were retired
    /// (`bounded_qa_retired`: no run can ever cover the landing). A retired
    /// landing marks nothing green; its overdue Issue is closed. #7002: only
    /// retirements from the last 7 days count; older ones age out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub qa_retired_total: u32,
    /// #6993: the newest of those retirements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_latest_retirement: Option<RollingQaRetirementV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_lane: Option<RollingShadowCoverageV1>,
}

// #8657: counted apart, so `compared` is read against the RSI verdicts only.
pub const SHADOW_SKIP_OTHER_GATE: &str = "other_gate";

// #8657: the project's shadow-lane verdicts of the last `window_days`, so a seat sees coverage without SQL.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingShadowCoverageV1 {
    pub window_days: u32,
    pub verdicts: u32,
    pub compared: u32,
    #[serde(default)]
    pub skipped: std::collections::BTreeMap<String, u32>,
}

impl RollingShadowCoverageV1 {
    #[must_use]
    pub fn rsi_verdicts(&self) -> u32 {
        let other = self.skipped.get(SHADOW_SKIP_OTHER_GATE).copied();
        self.verdicts.saturating_sub(other.unwrap_or(0))
    }

    fn render_line(&self) -> String {
        let skipped: Vec<String> = self
            .skipped
            .iter()
            .map(|(reason, count)| format!("{reason}={count}"))
            .collect();
        let skipped = match skipped.is_empty() {
            true => "none".to_owned(),
            false => skipped.join(", "),
        };
        format!(
            "shadow lane ({}d): compared {} of {} RSI verdicts; skipped: {skipped}\n",
            self.window_days,
            self.compared,
            self.rsi_verdicts()
        )
    }
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// #6993: one `bounded_qa_retired` receipt, as the rolling health shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQaRetirementV1 {
    /// The queue entry whose obligation was retired.
    pub entry_id: Uuid,
    /// The typed reason (`never_coverable`).
    pub reason: String,
    /// The receipt's git evidence; `None` where the receipt lacks it.
    #[serde(default)]
    pub source_commit: Option<String>,
    #[serde(default)]
    pub landed_sha: Option<String>,
    #[serde(default)]
    pub rolling_sha: Option<String>,
    /// When the receipt was written (RFC3339).
    pub retired_at: String,
}

impl RollingHealthV1 {
    /// A project with no open `qa` Issue and a green SHA is not red; anything
    /// else deserves the seat's attention.
    #[must_use]
    pub fn is_red(&self) -> bool {
        self.open_qa_issues_total > 0
    }

    /// The plain-text block a successor's launch prompt carries.
    #[must_use]
    pub fn render_block(&self) -> String {
        let mut text = String::from("## Rolling health\n\n");
        match (&self.qa_green, self.qa_green_age_secs) {
            (Some(green), Some(age)) => text.push_str(&format!(
                "qa_green: {} (passed {}, {} ago)\n",
                green.sha,
                green.passed_at,
                human_age(age)
            )),
            (Some(green), None) => {
                text.push_str(&format!(
                    "qa_green: {} (passed {})\n",
                    green.sha, green.passed_at
                ));
            }
            _ => text.push_str("qa_green: none recorded\n"),
        }
        if let Some(reason) = &self.qa_hub_fallback_reason {
            text.push_str(&format!("latest full-library QA routed to hub: {reason}\n"));
        }
        if let Some(suspension) = &self.cloud_qa_lane_suspended {
            text.push_str(&format!(
                "cloud QA lane suspended: {}; full-library QA runs on the hub until a GREEN or RED cloud verdict (the daily probe, or a QA cloud_sweep a manager or the operator submits) re-arms it\n",
                suspension.summary()
            ));
        }
        if self.open_qa_issues_total == 0 {
            text.push_str("open qa Issues: none\n");
        } else {
            text.push_str(&format!(
                "open qa Issues: {} (rolling is red or QA coverage is incomplete; act on these before choosing other work or a deploy SHA)\n",
                self.open_qa_issues_total
            ));
            for issue in &self.open_qa_issues {
                text.push_str(&format!(
                    "- #{} [{}] {}\n",
                    issue.number, issue.status, issue.title
                ));
            }
            let hidden = usize::try_from(self.open_qa_issues_total)
                .unwrap_or(usize::MAX)
                .saturating_sub(self.open_qa_issues.len());
            if hidden > 0 {
                text.push_str(&format!("- ... and {hidden} more\n"));
            }
        }
        if self.qa_retired_total > 0 {
            text.push_str(&format!(
                "retired QA obligations (no run can cover them; nothing marked green): {}\n",
                self.qa_retired_total
            ));
            if let Some(newest) = &self.qa_latest_retirement {
                let sha = |sha: &Option<String>| sha.clone().unwrap_or_else(|| "unknown".into());
                text.push_str(&format!(
                    "- newest: entry {} {} at {} (source {}, landed {}, rolling {})\n",
                    newest.entry_id,
                    newest.reason,
                    newest.retired_at,
                    sha(&newest.source_commit),
                    sha(&newest.landed_sha),
                    sha(&newest.rolling_sha),
                ));
            }
        }
        if let Some(shadow) = &self.shadow_lane {
            text.push_str(&shadow.render_line());
        }
        text
    }
}

fn human_age(secs: i64) -> String {
    let secs = secs.max(0);
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m", secs / 60)
    }
}

/// A receipt warning on `AgentRequestDeploy` (#2743): the SHA is not covered
/// by the latest full-library-green SHA. The deploy still proceeds; the
/// caller sees why it may be shipping an unproven build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployQaWarningV1 {
    /// `not_qa_green`.
    pub code: String,
    /// The SHA being deployed.
    pub sha: String,
    /// The newest green SHA, `None` when no QA run ever passed.
    pub qa_green: Option<RollingQaGreenV1>,
    pub qa_green_age_secs: Option<i64>,
    /// The project's open `qa` Issues (red or incomplete coverage).
    pub open_qa_issues: Vec<RollingQaIssueV1>,
    pub open_qa_issues_total: u32,
    /// Plain-language explanation.
    pub detail: String,
}

impl DeployQaWarningV1 {
    /// The warning for deploying `sha`, or `None` when the latest
    /// full-library-green SHA covers it: `sha` is that SHA or one of its
    /// ancestors (`is_ancestor_of_green` is asked only for another SHA).
    #[must_use]
    pub fn for_deploy(
        sha: &str,
        health: &RollingHealthV1,
        is_ancestor_of_green: impl FnOnce(&str) -> bool,
    ) -> Option<Self> {
        if let Some(green) = &health.qa_green
            && (green.sha == sha || is_ancestor_of_green(&green.sha))
        {
            return None;
        }
        let detail = match (&health.qa_green, health.open_qa_issues_total) {
            (None, 0) => "no full-library QA run has passed, so no SHA is proven green".to_string(),
            (None, open) => format!(
                "no full-library QA run has passed and {open} qa Issue(s) are open: rolling is red or unproven"
            ),
            (Some(green), 0) => format!(
                "{sha} is not covered by qa_green {} (full-library QA has not yet proven it)",
                green.sha
            ),
            (Some(green), open) => format!(
                "{sha} is not covered by qa_green {} and {open} qa Issue(s) are open: rolling is red or unproven",
                green.sha
            ),
        };
        Some(Self {
            code: DEPLOY_WARNING_NOT_QA_GREEN.into(),
            sha: sha.into(),
            qa_green: health.qa_green.clone(),
            qa_green_age_secs: health.qa_green_age_secs,
            open_qa_issues: health.open_qa_issues.clone(),
            open_qa_issues_total: health.open_qa_issues_total,
            detail,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListRollingQueueReceiptV1 {
    /// Newest first (descending sequence).
    pub entries: Vec<AgentRollingQueueEntryV1>,
    /// Set when older entries exist: pass it as `before_sequence` for the
    /// next page.
    pub next_before_sequence: Option<i64>,
    /// The latest full-library-green `rolling` SHA among the entries in your
    /// scope (and `project_id`, when given); `None` before any passing run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_green: Option<RollingQaGreenV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_deployable: Option<crate::qa_known_red::RollingQaDeployableV1>,
    /// Set while a staged hub deploy holds queue admission (#3885): the batch
    /// already gating finishes, but no queued entry is admitted before
    /// `release_by`, when the deploy settles or its deadline passes. Entries keep
    /// their order and expedite flags. Absent when the queue admits normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_for_deploy: Option<QueueDeployHoldV1>,
}

/// Why the merge queue admits nothing new (`held_for_deploy`, #3885).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueDeployHoldV1 {
    pub deploy_id: Uuid,
    /// RFC3339 time the hold ends at the latest (the deploy's deadline).
    pub release_by: String,
}

/// `AgentCancelRollingQueueEntry` (#1964): withdraw one still-`queued` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCancelRollingQueueEntryRequestV1 {
    pub entry_id: Uuid,
    /// Why, recorded in the entry's outcome detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AgentCancelRollingQueueEntryRequestV1 {
    /// # Errors
    /// `queue_invalid_request` for a nil id, `queue_reason_invalid` for an
    /// empty, oversized or control-character reason.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.entry_id.is_nil() {
            return Err(QUEUE_INVALID_REQUEST);
        }
        if let Some(reason) = &self.reason
            && (reason.trim().is_empty()
                || reason.len() > ROLLING_QUEUE_MAX_CANCEL_REASON_BYTES
                || reason.chars().any(char::is_control))
        {
            return Err(QUEUE_REASON_INVALID);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCancelRollingQueueEntryReceiptV1 {
    /// The entry after the cancel: `superseded`, outcome refusal
    /// `queue_entry_cancelled`.
    pub entry: AgentRollingQueueEntryV1,
    /// True when an earlier cancel of this entry was replayed.
    pub replayed: bool,
}

/// Operator-only read of the queue and its live settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetRollingQueueParams {
    #[serde(default)]
    pub state: Option<RollingQueueEntryState>,
    #[serde(default)]
    pub limit: Option<u32>,
    /// #2068: read exactly these entries by id (at most
    /// [`ROLLING_QUEUE_WATCH_IDS_MAX`]) instead of the newest page, so a
    /// watched landing stays visible however many records follow it. When
    /// set, `state` and `limit` are ignored.
    #[serde(default)]
    pub entry_ids: Vec<Uuid>,
}

/// The most entry ids one [`GetRollingQueueParams::entry_ids`] read names.
pub const ROLLING_QUEUE_WATCH_IDS_MAX: usize = 64;

/// #5790: an operator adoption (`EnqueueRollingQueueSource` with `adopt`) whose
/// project could not be resolved from `project_id` or `repo`; nothing was
/// allocated or queued.
pub const QUEUE_ADOPT_PROJECT_UNRESOLVED: &str = "queue_adopt_project_unresolved";

/// #5790: the namespace of [`adopted_source_session_id`].
const ADOPTED_SOURCE_NAMESPACE: Uuid = Uuid::from_u128(0x5790_a0d0_7000_4000_8000_7273_6961_646f);

/// #5790: the id of the session an operator adoption of `commit` into
/// `project_id` creates. Derived, not random, so adopting the same commit again
/// (a retry, a second `rsi land`) finds and reuses that session's sandbox and
/// custody record instead of allocating another.
#[must_use]
pub fn adopted_source_session_id(project_id: Uuid, commit: &str) -> Uuid {
    adopted_source_session_id_generation(project_id, commit, 0)
}

/// #7041: the id of the `generation`th adoption of `commit` into `project_id`.
/// Generation 0 is [`adopted_source_session_id`]; a later generation names the
/// replacement for an adoption whose sandbox is gone (tombstoned) or whose
/// session was archived, so a retry gets a live sandbox instead of falling back
/// to the project checkout.
#[must_use]
pub fn adopted_source_session_id_generation(
    project_id: Uuid,
    commit: &str,
    generation: u32,
) -> Uuid {
    let name = if generation == 0 {
        format!("{project_id}:{commit}")
    } else {
        format!("{project_id}:{commit}:{generation}")
    };
    Uuid::new_v5(&ADOPTED_SOURCE_NAMESPACE, name.as_bytes())
}

/// Operator-only `EnqueueRollingQueueSource` (#2055): land a session's branch
/// through the merge queue instead of a manual `git merge` and push. Exactly
/// one of `session_id` and `branch` names the source (a branch resolves to the
/// session that owns it); `commit` defaults to the tip of that sandbox. The
/// daemon runs the same probe, filter derivation and insert as
/// `AgentEnqueueLandingSource`. `dry_run` resolves and reports the source
/// without enqueueing, so a client can confirm with the operator first.
///
/// #5790: with `adopt`, a `branch` no session owns (a branch, `origin/<branch>`
/// or a full commit id in the project's repository: a fix made outside rsid)
/// is adopted into a new RSI-owned sandbox at that commit and landed from there
/// through the same queue, instead of refused `queue_source_invalid`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnqueueRollingQueueSourceParams {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Full lowercase OID; defaults to the sandbox HEAD.
    #[serde(default)]
    pub commit: Option<String>,
    /// Default true. The operator path takes derived or explicit filters, not both.
    #[serde(default = "default_true")]
    pub derive_filters: bool,
    #[serde(default)]
    pub test_filters: Vec<String>,
    /// Required unless `dry_run`; the replay key of the entry.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// #5790: adopt `branch` when no rsid session owns it. Takes `branch`,
    /// never `session_id`, and the project: `project_id` or `repo`. A branch a
    /// session owns lands from that session, as without it.
    #[serde(default)]
    pub adopt: bool,
    /// #5790: the project an adopted commit lands in (with `adopt`).
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// #5790: an absolute path in a checkout of the project's repository; names
    /// the project when `project_id` is absent (with `adopt`; `rsi land` sends
    /// its working directory).
    #[serde(default)]
    pub repo: Option<String>,
}

const fn default_true() -> bool {
    true
}

impl EnqueueRollingQueueSourceParams {
    /// Why the source fields name no source, if they do not (#5790): the
    /// reason half of the `queue_source_invalid` refusal, in validation order.
    fn source_refusal_reason(&self) -> Option<&'static str> {
        if self.session_id.is_some() == self.branch.is_some() {
            return Some("name exactly one of session_id and branch");
        }
        if self.adopt && self.session_id.is_some() {
            return Some("adopt takes the branch or commit to adopt in branch, never a session_id");
        }
        if !self.adopt && (self.project_id.is_some() || self.repo.is_some()) {
            return Some(
                "project_id and repo only name the project of an adopted commit; pass adopt (rsi land does)",
            );
        }
        if self.adopt && self.project_id.is_none() && self.repo.is_none() {
            return Some(
                "adopt needs the project: project_id, or repo (an absolute path in a checkout of the project's repository)",
            );
        }
        if self.repo.as_deref().is_some_and(|repo| {
            !std::path::Path::new(repo).is_absolute() || repo.chars().any(char::is_control)
        }) {
            return Some("repo must be an absolute path without control characters");
        }
        if self.branch.as_deref().is_some_and(|branch| {
            branch.is_empty() || branch.starts_with('-') || branch.chars().any(char::is_control)
        }) {
            return Some(
                "branch must be a non-empty ref name that does not start with '-' and has no control characters",
            );
        }
        if self
            .commit
            .as_deref()
            .is_some_and(|commit| !is_full_lower_hex_oid(commit))
        {
            return Some(
                "commit must be a full 40-character lowercase commit id (`git rev-parse <ref>` prints one)",
            );
        }
        None
    }

    /// The refusal text for a validation `code`: the stable code, then (for
    /// `queue_source_invalid`, #5790) which source field is wrong and how.
    #[must_use]
    pub fn refusal_detail(&self, code: &str) -> String {
        match self.source_refusal_reason() {
            Some(reason) if code == QUEUE_SOURCE_INVALID => format!("{code}: {reason}"),
            _ => code.to_string(),
        }
    }

    /// The `queue_source_invalid` text when no session owns the named session
    /// id or branch (#5790): what was looked up, and the routes that do land.
    #[must_use]
    pub fn unowned_source_refusal(&self) -> String {
        match (self.session_id, self.branch.as_deref()) {
            (Some(id), _) => format!(
                "{QUEUE_SOURCE_INVALID}: no session has id {id}; name an existing session id or the sandbox branch it owns (seed-rpc ListSessions)"
            ),
            (None, Some(branch)) => format!(
                "{QUEUE_SOURCE_INVALID}: no rsid session's sandbox branch is `{branch}`; name the session that owns the commit (`rsi land <session-id>`) or its rsi/<id> branch, or, for a commit made outside rsid, adopt it into an RSI sandbox: `rsi land {branch}` (EnqueueRollingQueueSource adopt:true with project_id or repo)"
            ),
            (None, None) => {
                format!("{QUEUE_SOURCE_INVALID}: name exactly one of session_id and branch")
            }
        }
    }

    /// # Errors
    /// The stable `queue_*` code for the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.source_refusal_reason().is_some() {
            return Err(QUEUE_SOURCE_INVALID);
        }
        if self.derive_filters && !self.test_filters.is_empty() {
            return Err(QUEUE_FILTER_INVALID);
        }
        if self.test_filters.len() > ROLLING_QUEUE_MAX_TEST_FILTERS
            || self.test_filters.iter().any(|f| !valid_test_filter(f))
        {
            return Err(QUEUE_FILTER_INVALID);
        }
        match self.idempotency_key.as_deref() {
            None if self.dry_run => {}
            Some(key)
                if !key.is_empty()
                    && key.len() <= ROLLING_QUEUE_MAX_IDEMPOTENCY_BYTES
                    && !key.contains('\0') => {}
            _ => return Err(QUEUE_KEY_INVALID),
        }
        Ok(())
    }
}

/// What the operator sees about a source before and after it is queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandSourceStatusV1 {
    pub session_id: Uuid,
    pub branch: Option<String>,
    pub commit: String,
    /// Commits the source has that the local `origin/rolling` does not.
    pub ahead: Option<u32>,
    /// The source is already an ancestor of `origin/rolling`.
    pub on_rolling: bool,
    /// The sandbox has uncommitted changes that the queued commit omits.
    pub dirty: bool,
    pub title: Option<String>,
    /// #5790: the branch or commit name no rsid session owned, adopted into
    /// `session_id`'s RSI sandbox (on a dry run, the session the landing
    /// creates). `None` for a session's own source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_from: Option<String>,
}

impl LandSourceStatusV1 {
    /// One line for a confirmation: what would be queued and where it stands.
    #[must_use]
    pub fn summary(&self) -> String {
        let name = self
            .adopted_from
            .clone()
            .or_else(|| self.branch.clone())
            .or_else(|| self.title.clone())
            .unwrap_or_else(|| self.session_id.to_string());
        let short = &self.commit[..self.commit.len().min(9)];
        let position = if self.on_rolling {
            "already on rolling".to_owned()
        } else {
            match self.ahead {
                Some(1) => "unmerged, 1 commit ahead of rolling".to_owned(),
                Some(count) => format!("unmerged, {count} commits ahead of rolling"),
                None => "unmerged".to_owned(),
            }
        };
        let dirty = if self.dirty {
            ", sandbox has uncommitted changes the landing omits"
        } else {
            ""
        };
        let adopted = if self.adopted_from.is_some() {
            format!(
                "; no rsid session owned it, so it lands from RSI sandbox session {}",
                self.session_id
            )
        } else {
            String::new()
        };
        format!("{name} @ {short}: {position}{dirty}{adopted}")
    }

    /// Why this source cannot be queued, if it cannot.
    #[must_use]
    pub const fn blocker(&self) -> Option<&'static str> {
        if self.on_rolling {
            Some("already on rolling; nothing to land")
        } else {
            None
        }
    }
}

impl RollingQueueEntryV1 {
    /// One line for the entry's state and outcome.
    #[must_use]
    pub fn status_line(&self) -> String {
        let short = &self.source_commit[..self.source_commit.len().min(9)];
        let detail = self.outcome.as_ref().and_then(|outcome| {
            outcome
                .landed_sha
                .as_deref()
                .map(|sha| format!("landed {}", &sha[..sha.len().min(9)]))
                .or_else(|| outcome.refusal.clone())
                .or_else(|| outcome.detail.clone())
        });
        // #3487: an expedited entry says so, with the reason it was recorded with.
        let expedited = self
            .expedite_reason
            .as_deref()
            .map(|reason| format!(" [expedited: {reason}]"))
            .unwrap_or_default();
        // #4452 S2: a generic Cargo entry names its gate and its selection.
        let expedited = match (self.gate, &self.cargo_selection) {
            (RollingQueueGate::Rsi, _) => expedited,
            (RollingQueueGate::GenericCargo, Some(selection)) => format!(
                "{expedited} [generic_cargo: {} package(s){}]",
                selection.packages.len(),
                if selection.all_members {
                    ", all members"
                } else {
                    ""
                }
            ),
            (RollingQueueGate::GenericCargo, None) => {
                format!("{expedited} [generic_cargo: deriving]")
            }
        };
        match detail {
            Some(detail) => format!(
                "queue #{} {short}{expedited}: {} ({detail})",
                self.sequence,
                self.state.as_str()
            ),
            None => format!(
                "queue #{} {short}{expedited}: {}",
                self.sequence,
                self.state.as_str()
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueueRollingQueueSourceResponse {
    pub source: LandSourceStatusV1,
    /// `None` for a `dry_run`.
    pub entry: Option<RollingQueueEntryV1>,
    #[serde(default)]
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollingQueueResponse {
    pub enabled: bool,
    pub batch_size: u32,
    /// The batch gate wall-time budget in minutes (#1208).
    #[serde(default)]
    pub gate_timeout_mins: u32,
    /// #8353: most test filters one batch may sum.
    #[serde(default)]
    pub filter_budget: u32,
    pub entries: Vec<RollingQueueEntryV1>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn crate_wide_inputs_are_relative_to_the_workspace_root() {
        use super::crate_wide_input;

        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain",
            "rust-toolchain.toml",
            ".cargo/config.toml",
        ] {
            assert!(crate_wide_input(path), "{path}");
        }
        assert!(!crate_wide_input("crates/rsi-common/Cargo.toml"));
    }

    /// #6641: the pre-gate wait fields round-trip; anything else is refused.
    #[test]
    fn pre_gate_wait_fields_parse_only_their_own_shape_6641() {
        use super::{parse_pre_gate_wait_fields, pre_gate_wait_fields};
        let fields = pre_gate_wait_fields(1600, 1540, 60);
        assert_eq!(
            fields,
            "pre_gate_wait_secs=1600 tool_prep_secs=1540 slice_wait_secs=60"
        );
        assert_eq!(
            parse_pre_gate_wait_fields(&fields).as_deref(),
            Some(fields.as_str())
        );
        for bad in [
            "",
            "pre_gate_wait_secs=1",
            "pre_gate_wait_secs=1 tool_prep_secs=2 slice_wait_secs=x",
            "pre_gate_wait_secs=1 tool_prep_secs=2 slice_wait_secs=3 wall_secs=0",
            "tool_prep_secs=2 pre_gate_wait_secs=1 slice_wait_secs=3",
            "pre_gate_wait_secs=1\ntool_prep_secs=2 slice_wait_secs=3",
        ] {
            assert_eq!(parse_pre_gate_wait_fields(bad), None, "{bad:?}");
        }
    }

    fn health(green: Option<&str>, open: &[i64]) -> RollingHealthV1 {
        RollingHealthV1 {
            qa_hub_fallback_reason: None,
            qa_green: green.map(|sha| RollingQaGreenV1 {
                sha: sha.into(),
                passed_at: "2026-10-14T18:33:00Z".into(),
                job_id: None,
            }),
            qa_green_age_secs: green.map(|_| 108_000),
            open_qa_issues: open
                .iter()
                .map(|number| RollingQaIssueV1 {
                    number: *number,
                    title: "Full library QA test red".into(),
                    status: "Open".into(),
                    priority: Some(1),
                    created_at: "2026-10-15T22:33:00Z".into(),
                })
                .collect(),
            open_qa_issues_total: u32::try_from(open.len()).unwrap(),
            ..RollingHealthV1::default()
        }
    }

    /// #2743: a deploy of a SHA the green SHA covers carries no warning; any
    /// other SHA carries `not_qa_green` with the open qa Issues and the green
    /// SHA's age, and the ancestry probe runs only for a different SHA.
    #[test]
    fn a_deploy_not_covered_by_qa_green_warns_with_the_open_qa_issues() {
        let green = "d".repeat(40);
        let sha = "5".repeat(40);
        let covered = health(Some(&green), &[]);
        assert_eq!(
            DeployQaWarningV1::for_deploy(&green, &covered, |_| panic!("same sha needs no probe")),
            None
        );
        assert_eq!(
            DeployQaWarningV1::for_deploy(&sha, &covered, |g| g == green),
            None,
            "an ancestor of the green SHA is covered"
        );

        let red = health(Some(&green), &[2736]);
        let warning = DeployQaWarningV1::for_deploy(&sha, &red, |_| false).unwrap();
        assert_eq!(warning.code, DEPLOY_WARNING_NOT_QA_GREEN);
        assert_eq!(warning.sha, sha);
        assert_eq!(warning.qa_green.as_ref().unwrap().sha, green);
        assert_eq!(warning.qa_green_age_secs, Some(108_000));
        assert_eq!(warning.open_qa_issues[0].number, 2736);
        assert!(warning.detail.contains("1 qa Issue"), "{}", warning.detail);

        let never_green = DeployQaWarningV1::for_deploy(&sha, &health(None, &[]), |_| {
            panic!("no green SHA, nothing to probe")
        })
        .unwrap();
        assert!(never_green.qa_green.is_none());
        assert!(never_green.detail.contains("no full-library QA run"));
    }

    /// #2743: the successor's prompt block names the open qa Issues and the
    /// green SHA with its age.
    #[test]
    fn the_health_block_names_open_qa_issues_and_the_green_age() {
        let block = health(Some(&"d".repeat(40)), &[2736]).render_block();
        assert!(block.contains("#2736"), "{block}");
        assert!(block.contains(&"d".repeat(40)), "{block}");
        assert!(block.contains("30h00m"), "{block}");
        assert!(health(None, &[]).render_block().contains("none recorded"));
        assert!(!health(None, &[]).is_red());
    }

    #[test]
    fn the_health_block_names_a_suspended_cloud_qa_lane_and_its_reason_7712() {
        let suspended = RollingHealthV1 {
            cloud_qa_lane_suspended: Some(crate::cloud_qa_lane::CloudQaLaneSuspensionV1 {
                reason: "spot_price_above_cap".into(),
                failure: "spot_price_above_cap".into(),
                failures: 1,
                first_failure_at: "2026-11-24T00:00:00Z".into(),
                last_job_id: Uuid::nil(),
                last_attempt_at: "2026-11-24T00:00:00Z".into(),
                last_verdict_at: None,
                next_probe_at: "2026-11-25T00:00:00Z".into(),
                probe_due: false,
            }),
            ..health(None, &[])
        };
        let block = suspended.render_block();
        assert!(
            block.contains(
                "cloud QA lane suspended: spot_price_above_cap (failure spot_price_above_cap x1"
            ),
            "{block}"
        );
        assert!(block.contains("next probe 2026-11-25T00:00:00Z"), "{block}");
    }

    use super::*;

    fn request() -> AgentEnqueueLandingSourceRequestV1 {
        AgentEnqueueLandingSourceRequestV1 {
            completes: None,
            issue: None,
            supersedes: None,
            project_id: None,
            source_session_id: None,
            source_commit: "a".repeat(40),
            source_branch: None,
            test_filters: vec!["rsid=rolling_queue".into()],
            derive_filters: false,
            fixes_issue: None,
            fixes_tests: Vec::new(),
            idempotency_key: "k1".into(),
            expedite: None,
        }
    }

    #[test]
    fn source_branch_admits_only_a_plain_branch_name_9027() {
        for name in ["seed/17634186-5c7e", "main", "feature/a_b.c"] {
            assert!(valid_source_branch(name), "{name}");
        }
        for name in [
            "",
            "-x",
            "a:b",
            "+a",
            "a b",
            "a..b",
            "a//b",
            "a/",
            "a.lock",
            "refs/heads/a",
            "origin/a",
        ] {
            let mut refused = request();
            refused.source_branch = Some(name.into());
            assert_eq!(refused.validate(), Err(QUEUE_SOURCE_INVALID), "{name}");
            let detail = refused.refusal_detail(QUEUE_SOURCE_INVALID);
            assert!(detail.contains("source_branch"), "{detail}");
        }
    }

    #[test]
    fn oversize_filter_detail_names_field_filter_and_limit() {
        let long = format!("rsid={}", "x".repeat(300));
        let detail = oversize_filter_detail("test_filters", &["rsid=ok".into(), long.clone()])
            .expect("detail");
        assert!(
            detail.starts_with("test_filters[1] is 305 bytes"),
            "{detail}"
        );
        assert!(detail.contains("256-byte limit"), "{detail}");
        assert!(detail.contains("rsid=xxx"), "{detail}");
        assert!(detail.len() < 200, "{detail}");
        let request: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(serde_json::json!({
                "source_commit": "a".repeat(40), "idempotency_key": "k", "test_filters": [long]
            }))
            .unwrap();
        let code = request.validate().unwrap_err();
        let text = request.refusal_detail(code);
        assert!(
            text.starts_with("queue_filter_invalid: test_filters[0] is 305"),
            "{text}"
        );
        assert!(text.contains("256-byte limit"), "{text}");
    }

    #[test]
    fn valid_request_passes_and_unknown_fields_are_refused() {
        assert_eq!(request().validate(), Ok(()));
        let forged = serde_json::json!({
            "source_commit": "a".repeat(40), "idempotency_key": "k", "owner": "x"
        });
        assert!(serde_json::from_value::<AgentEnqueueLandingSourceRequestV1>(forged).is_err());
    }

    #[test]
    fn source_filter_and_key_are_validated() {
        let mut r = request();
        r.source_commit = "A".repeat(40);
        assert_eq!(r.validate(), Err(QUEUE_SOURCE_INVALID));
        r.source_commit = "abc".into();
        assert_eq!(r.validate(), Err(QUEUE_SOURCE_INVALID));
        for bad in ["nofilter", "=x", "p=", "-p=x", "p=-x"] {
            let mut r = request();
            r.test_filters = vec![bad.into()];
            assert_eq!(r.validate(), Err(QUEUE_FILTER_INVALID), "{bad}");
        }
        let mut r = request();
        r.idempotency_key = String::new();
        assert_eq!(r.validate(), Err(QUEUE_KEY_INVALID));
    }

    /// #5790: adopting one commit into one project always names the same
    /// session, and the operator's confirmation line says the commit lands from
    /// an adopted RSI sandbox.
    #[test]
    fn an_adopted_source_has_a_stable_session_and_says_so_5790() {
        let (project, commit) = (Uuid::from_u128(1), "c".repeat(40));
        let session = adopted_source_session_id(project, &commit);
        assert_eq!(session, adopted_source_session_id(project, &commit));
        assert_ne!(
            session,
            adopted_source_session_id(Uuid::from_u128(2), &commit)
        );
        assert_ne!(session, adopted_source_session_id(project, &"d".repeat(40)));
        // #7041: generation 0 is the base id; each replacement generation is distinct.
        assert_eq!(
            session,
            adopted_source_session_id_generation(project, &commit, 0)
        );
        let replacement = adopted_source_session_id_generation(project, &commit, 1);
        assert_ne!(session, replacement);
        assert_ne!(
            replacement,
            adopted_source_session_id_generation(project, &commit, 2)
        );
        let status = LandSourceStatusV1 {
            session_id: session,
            branch: None,
            commit: commit.clone(),
            ahead: Some(2),
            on_rolling: false,
            dirty: false,
            title: None,
            adopted_from: Some("fix/outside".into()),
        };
        assert_eq!(
            status.summary(),
            format!(
                "fix/outside @ ccccccccc: unmerged, 2 commits ahead of rolling; no rsid session owned it, so it lands from RSI sandbox session {session}"
            )
        );
        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["adopted_from"], "fix/outside");
        let owned = LandSourceStatusV1 {
            adopted_from: None,
            ..status
        };
        assert!(
            serde_json::to_value(&owned)
                .unwrap()
                .get("adopted_from")
                .is_none()
        );
    }

    /// #5790: `queue_source_invalid` is never the bare code: each refusal names
    /// the field that is wrong and how to name a source correctly.
    #[test]
    fn source_refusals_name_the_field_and_the_fix_5790() {
        let mut agent = request();
        agent.source_commit = "abc".into();
        let code = agent.validate().unwrap_err();
        assert_eq!(
            agent.refusal_detail(code),
            "queue_source_invalid: source_commit must be a full 40-character lowercase commit id (`git rev-parse <ref>` prints one)"
        );

        let operator =
            |session_id: Option<uuid::Uuid>, branch: Option<&str>, commit: Option<&str>| {
                EnqueueRollingQueueSourceParams {
                    session_id,
                    branch: branch.map(str::to_owned),
                    commit: commit.map(str::to_owned),
                    derive_filters: true,
                    test_filters: Vec::new(),
                    idempotency_key: None,
                    dry_run: true,
                    adopt: false,
                    project_id: None,
                    repo: None,
                }
            };
        let id = uuid::Uuid::from_u128(7);
        let adopting =
            |session_id: Option<uuid::Uuid>, project: Option<uuid::Uuid>, repo: Option<&str>| {
                EnqueueRollingQueueSourceParams {
                    adopt: true,
                    project_id: project,
                    repo: repo.map(str::to_owned),
                    ..operator(
                        session_id,
                        session_id.is_none().then_some("fix/outside"),
                        None,
                    )
                }
            };
        assert_eq!(adopting(None, Some(id), None).validate(), Ok(()));
        assert_eq!(
            adopting(None, None, Some("/home/op/rsi")).validate(),
            Ok(())
        );
        for (params, reason) in [
            (
                adopting(Some(id), Some(id), None),
                "adopt takes the branch or commit to adopt in branch, never a session_id",
            ),
            (
                adopting(None, None, None),
                "adopt needs the project: project_id, or repo (an absolute path in a checkout of the project's repository)",
            ),
            (
                adopting(None, None, Some("rsi")),
                "repo must be an absolute path without control characters",
            ),
            (
                EnqueueRollingQueueSourceParams {
                    project_id: Some(id),
                    ..operator(None, Some("fix/outside"), None)
                },
                "project_id and repo only name the project of an adopted commit; pass adopt (rsi land does)",
            ),
        ]
        .into_iter()
        .chain([
            (
                operator(None, None, None),
                "name exactly one of session_id and branch",
            ),
            (
                operator(Some(id), Some("seed/x"), None),
                "name exactly one of session_id and branch",
            ),
            (
                operator(None, Some("-x"), None),
                "branch must be a non-empty ref name that does not start with '-' and has no control characters",
            ),
            (
                operator(None, Some("fix/outside"), Some("ABC")),
                "commit must be a full 40-character lowercase commit id (`git rev-parse <ref>` prints one)",
            ),
        ]) {
            let code = params.validate().unwrap_err();
            assert_eq!(code, QUEUE_SOURCE_INVALID);
            assert_eq!(params.refusal_detail(code), format!("{code}: {reason}"));
        }
        assert_eq!(
            operator(None, Some("fix/outside"), None).unowned_source_refusal(),
            "queue_source_invalid: no rsid session's sandbox branch is `fix/outside`; name the session that owns the commit (`rsi land <session-id>`) or its rsi/<id> branch, or, for a commit made outside rsid, adopt it into an RSI sandbox: `rsi land fix/outside` (EnqueueRollingQueueSource adopt:true with project_id or repo)"
        );
        assert!(
            operator(Some(id), None, None)
                .unowned_source_refusal()
                .starts_with(&format!("queue_source_invalid: no session has id {id};"))
        );
    }

    fn assert_caller_marker_is_refused(marker: &str) {
        for value in [marker.to_owned(), format!("{marker}forged")] {
            assert!(is_reserved_queue_marker(&value), "{value}");
            assert!(!valid_test_filter(&value), "{value}");
            for derive_filters in [false, true] {
                let mut r = request();
                r.derive_filters = derive_filters;
                r.test_filters = vec![value.clone()];
                assert_eq!(r.validate(), Err(QUEUE_FILTER_INVALID), "{value}");
                r.test_filters = request().test_filters;
                r.fixes_tests = vec![value.clone()];
                assert_eq!(r.validate(), Err(QUEUE_FIXES_INVALID), "{value}");
            }
        }
        // Only the reserved prefix is rejected, not text in a real filter.
        assert!(valid_test_filter(&format!("rsid={marker}forged")));
    }

    #[test]
    fn caller_expedited_marker_is_refused_655() {
        assert_caller_marker_is_refused("expedited=");
    }

    #[test]
    fn caller_derived_filter_marker_is_refused_655() {
        assert_caller_marker_is_refused("derived_filter=");
    }

    #[test]
    fn caller_gate_selection_marker_is_refused() {
        assert_caller_marker_is_refused(GATE_SELECTION_PREFIX);
        assert_caller_marker_is_refused("filter_derivation=");
    }

    #[test]
    fn selector_receipts_parse_to_their_suggested_filters() {
        assert_eq!(
            selector_suggested_filters("{\"suggested_filters\": [\"rsid=bin:rsid\", \"rsi=x\"]}"),
            Some(vec!["rsid=bin:rsid".to_owned(), "rsi=x".to_owned()])
        );
        assert_eq!(
            selector_suggested_filters("{\"suggested_filters\": []}"),
            Some(Vec::new())
        );
        for unreadable in ["", "not json", "{}", "{\"suggested_filters\": [1]}"] {
            assert_eq!(selector_suggested_filters(unreadable), None, "{unreadable}");
        }
    }

    #[test]
    fn selector_receipts_list_every_filter_a_removed_path_selected() {
        let receipt = r#"{"removed_path_literals": [{"path": "a", "filter": "p=m", "added": false}, {"path": "b", "filter": "p=m", "added": true}, {"path": "c", "filter": "q", "added": true}], "removed_path_literals_omitted": 0}"#;
        assert_eq!(
            selector_removed_literal_filters(receipt),
            Some((vec!["p=m".to_owned(), "q".to_owned()], true))
        );
        assert_eq!(
            selector_removed_literal_filters(
                r#"{"removed_path_literals": [], "removed_path_literals_omitted": 3}"#
            ),
            Some((Vec::new(), false))
        );
        for unreadable in [
            "",
            "{}",
            r#"{"removed_path_literals": []}"#,
            r#"{"removed_path_literals": [{}], "removed_path_literals_omitted": 0}"#,
        ] {
            assert_eq!(
                selector_removed_literal_filters(unreadable),
                None,
                "{unreadable}"
            );
        }
    }

    #[test]
    fn selector_receipts_name_the_markdown_blind_skips() {
        assert_eq!(
            selector_markdown_blind_note(
                "{\"suggested_filters\": [], \"markdown_blind\": {\"skipped_readers\": 9}}"
            )
            .as_deref(),
            Some("markdown_blind skipped 9 readers")
        );
        assert_eq!(
            selector_markdown_blind_note("{\"markdown_blind\": {\"skipped_readers\": 1}}")
                .as_deref(),
            Some("markdown_blind skipped 1 reader")
        );
        for none in [
            "",
            "not json",
            "{}",
            "{\"markdown_blind\": {\"skipped_readers\": 0}}",
        ] {
            assert_eq!(selector_markdown_blind_note(none), None, "{none}");
        }
    }

    /// #7424: an enqueue-time `test:`/`bin:` target, or a package, that a
    /// landing renamed or removed while the entry waited is left out of the
    /// gate (cargo would refuse it before any test ran); the targets and
    /// packages the candidate still has stay.
    #[test]
    fn a_previous_target_the_candidate_no_longer_has_is_dropped_not_refused() {
        use std::collections::BTreeSet;
        let metadata: WorkspaceMetadata = serde_json::from_value(serde_json::json!({
            "workspace_members": ["common 0.1.0", "lander 0.1.0"],
            "packages": [
                {"id": "common 0.1.0", "name": "rsi-common", "dependencies": [], "targets": [
                    {"name": "rsi_common", "kind": ["lib"]},
                    {"name": "renamed_guard", "kind": ["test"]},
                ]},
                {"id": "lander 0.1.0", "name": "rsi-lander", "dependencies": [], "targets": [
                    {"name": "rsi-rolling-land", "kind": ["bin"]},
                ]},
                {"id": "outside 0.1.0", "name": "outside", "dependencies": [], "targets": [
                    {"name": "it", "kind": ["test"]},
                ]},
            ],
        }))
        .unwrap();
        let present = |filter: &str| gate_filter_target_present(&metadata, filter);
        for kept in [
            "rsi-common=kill_guard",
            "rsi-common=test:renamed_guard",
            "rsi-common=test:renamed_guard:test(reads)",
            "rsi-lander=bin:rsi-rolling-land",
            "rsi-lander=bin:rsi-rolling-land:gate",
        ] {
            assert!(present(kept), "{kept}");
        }
        for gone in [
            "rsi-common=test:manifest_dir_guard",
            "rsi-common=bin:renamed_guard",
            "rsi-lander=bin:old-land",
            "rsi-lander=test:rsi-rolling-land",
            "removed=queue",
            "removed=test:it",
            "outside=test:it",
            "no-package",
        ] {
            assert!(!present(gone), "{gone}");
        }

        let stored: Vec<String> = [
            "rsi-common=test:manifest_dir_guard",
            "rsi-lander=bin:rsi-rolling-land",
            "removed=test:it",
            "rsi-common=kill_guard",
            "rsid=queue",
        ]
        .map(String::from)
        .to_vec();
        let mut envelope: BTreeSet<String> = stored[..4].iter().cloned().collect();
        let previous = gate_reselects(&mut envelope, &stored).unwrap();
        let selected = vec!["rsi-common=test:renamed_guard".to_string()];
        let gate = reselect_gate_filters(&stored, &previous, Some(selected), present);
        assert_eq!(
            gate.filters,
            vec![
                "rsi-common=test:renamed_guard",
                "rsi-common=kill_guard",
                "rsi-lander=bin:rsi-rolling-land",
                "rsid=queue",
            ]
        );
        assert_eq!(
            gate.derived,
            vec![
                "rsi-common=test:renamed_guard",
                "rsi-common=kill_guard",
                "rsi-lander=bin:rsi-rolling-land",
            ]
        );
        assert!(!gate.widened);
    }

    /// #4588: an entry derived against an older rolling tip is gated with the
    /// selection for its actual candidate; caller filters stay. #7421: the
    /// enqueue-time derived filters stay beside it (never fewer tests).
    #[test]
    fn candidate_selection_joins_stale_targets_and_keeps_batch_explicit_filters() {
        use std::collections::BTreeSet;
        let old = "rsi-common=test:old".to_string();
        let explicit = "rsid=queue".to_string();
        let stored = vec![old.clone(), explicit.clone()];
        let mut envelope = BTreeSet::from([old.clone(), "rsi=other".to_string()]);
        let previous = gate_reselects(&mut envelope, &stored).unwrap();
        assert_eq!(previous, BTreeSet::from([old]));
        // A landing added a test while the entry waited. The candidate
        // selector returns it, and the enqueue-time target stays (the gate
        // drops a derived filter that selects no test, #4241).
        let selected = vec!["rsi-common=test:it".to_string(), explicit.clone()];
        let gate = reselect_gate_filters(&stored, &previous, Some(selected), |_| true);
        assert_eq!(
            gate.filters,
            vec!["rsi-common=test:it", "rsid=queue", "rsi-common=test:old"]
        );
        assert_eq!(
            gate.derived,
            vec!["rsi-common=test:it", "rsi-common=test:old"]
        );
        assert_eq!(
            filters_derived_evidence(Some(("abc123", &previous, &gate))),
            "filters_derived_at=abc123 filters_reselect=selected derived_added=1"
        );
        assert!(!gate.widened);
        assert_eq!(
            GateFilterSelection::from_receipt(&format!("other=1\n{}\n", gate.receipt_line())),
            Some(gate)
        );
        // An unreadable, empty or invalid selection cannot carry the stale
        // target forward: the gate widens and keeps the caller's filter.
        for selection in [None, Some(Vec::new()), Some(vec!["not-a-filter".into()])] {
            let gate = reselect_gate_filters(&stored, &previous, selection, |_| true);
            assert_eq!(gate.filters, vec![explicit.clone()]);
            assert!(gate.derived.is_empty() && gate.widened);
            assert_eq!(
                filters_derived_evidence(Some(("abc123", &previous, &gate))),
                "filters_derived_at=abc123 filters_reselect=widened"
            );
        }
        // A requested derivation whose result the caller also named by hand.
        let overlap = vec!["rsi-common=test:old".to_string()];
        let mut marker = BTreeSet::from([FILTER_DERIVATION_REQUESTED_MARKER.to_string()]);
        let previous = gate_reselects(&mut marker, &overlap).unwrap();
        assert!(previous.is_empty() && marker.is_empty());
        let gate = reselect_gate_filters(
            &overlap,
            &previous,
            Some(vec!["rsi-common=test:it".into()]),
            |_| true,
        );
        assert_eq!(
            gate.filters,
            vec!["rsi-common=test:it", "rsi-common=test:old"]
        );
        assert_eq!(gate.derived, vec!["rsi-common=test:it"]);
        // Nothing derived for the gate's filters, or no filters at all (an
        // unfiltered batch member): the gate keeps what it was sent.
        assert_eq!(
            gate_reselects(&mut BTreeSet::from(["rsi=x".into()]), &stored),
            None
        );
        let mut requested = BTreeSet::from([FILTER_DERIVATION_REQUESTED_MARKER.to_string()]);
        assert_eq!(gate_reselects(&mut requested, &[]), None);
        assert_eq!(filters_derived_evidence(None), "filters_derived_at=none");
    }

    /// #4048: the gate receipt is written, one file per accepted commit id,
    /// before the push; a source that is not a plain commit id gets no file and
    /// an empty receipt writes nothing.
    #[test]
    fn the_gate_receipt_is_written_per_source_before_the_push() {
        let dir = tempfile::tempdir().unwrap();
        let receipts = dir.path().join("gate-receipts");
        let lines = vec![
            "gate_timing=shards=1 wall_secs=7".to_string(),
            "claimed_fix_green=a::b".to_string(),
        ];
        let first = "a".repeat(40);
        let second = "b".repeat(40);
        write_gate_receipt(&receipts, &[&first, &second, "../escape", ""], &lines);
        for source in [&first, &second] {
            assert_eq!(
                std::fs::read_to_string(receipts.join(source)).unwrap(),
                "gate_timing=shards=1 wall_secs=7\nclaimed_fix_green=a::b\n"
            );
        }
        assert_eq!(std::fs::read_dir(&receipts).unwrap().count(), 2);
        assert!(!dir.path().join("escape").exists());
        let untouched = dir.path().join("none");
        write_gate_receipt(&untouched, &[&first], &[]);
        assert!(!untouched.exists());
    }

    #[test]
    fn gate_receipt_selection_is_evidence_only_when_consistent() {
        let line = |json: &str| format!("{GATE_FILTERS_RECEIPT_PREFIX}{json}");
        for bad in [
            line("{\"filters\":[\"x\"],\"derived\":[],\"widened\":false}"),
            line("{\"filters\":[\"a=b\"],\"derived\":[\"c=d\"],\"widened\":false}"),
            line("{\"filters\":[\"a=b\"],\"derived\":[\"a=b\"],\"widened\":true}"),
            line("not json"),
            "gate_timing=shards=1".to_string(),
        ] {
            assert_eq!(GateFilterSelection::from_receipt(&bad), None, "{bad}");
        }
        assert_eq!(
            derived_filters_digest(&std::collections::BTreeSet::new()),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn caller_filters_state_marker_is_refused_655() {
        assert_caller_marker_is_refused("filters_state=");
    }

    #[test]
    fn caller_provisional_proof_marker_is_refused_4067() {
        assert_caller_marker_is_refused(PROVISIONAL_PROOF_PROVING_MARKER);
    }

    /// #4067: the proving marker rides in the stored list beside the other
    /// reserved items and comes back out as `provisional_proof`, leaving the
    /// filters, the claims and the filters-state marker as they were.
    #[test]
    fn the_provisional_proof_marker_round_trips_through_the_stored_filter_list_4067() {
        let mut stored =
            encode_fix_claims(&["rsid=queue".to_string()], &["tests::red".to_string()]);
        stored.push(FILTERS_DERIVING_MARKER.to_owned());
        assert_eq!(
            split_provisional_proof(stored.clone()),
            (stored.clone(), None)
        );
        stored.push(PROVISIONAL_PROOF_PROVING_MARKER.to_owned());
        let (rest, proof) = split_provisional_proof(stored);
        assert_eq!(proof, Some(QueueProvisionalProofState::Proving));
        let (rest, filters) = split_filters_state(rest);
        assert_eq!(filters, Some(QueueFiltersState::Deriving));
        assert_eq!(
            split_fix_claims(rest),
            (
                vec!["rsid=queue".to_string()],
                vec!["tests::red".to_string()]
            )
        );
        assert_eq!(
            serde_json::to_string(&QueueProvisionalProofState::Proving).unwrap(),
            "\"proving\""
        );
    }

    #[test]
    fn caller_fixes_test_marker_is_refused_655() {
        assert_caller_marker_is_refused("fixes_test=");
    }

    #[test]
    fn caller_resume_position_marker_is_refused_655() {
        assert_caller_marker_is_refused("resume_position=");
    }

    /// #2167: a fix claim names positive Issue numbers and test names only.
    #[test]
    fn fix_claims_are_validated() {
        let mut r = request();
        r.fixes_issue = Some(2143);
        r.fixes_tests = vec!["tests::scans_cli_spawn".into(), "a::b-c.d".into()];
        assert_eq!(r.validate(), Ok(()));
        r.derive_filters = true;
        r.test_filters.clear();
        assert_eq!(r.validate(), Ok(()), "claims combine with derive_filters");
        for bad in ["", "-x", "a b", "a;b", "a=b"] {
            let mut r = request();
            r.fixes_tests = vec![bad.into()];
            assert_eq!(r.validate(), Err(QUEUE_FIXES_INVALID), "{bad:?}");
        }
        let mut r = request();
        r.fixes_issue = Some(0);
        assert_eq!(r.validate(), Err(QUEUE_FIXES_INVALID));
        let mut r = request();
        r.fixes_tests = (0..ROLLING_QUEUE_MAX_FIXES_TESTS)
            .map(|i| format!("t{i}"))
            .collect();
        assert_eq!(r.validate(), Ok(()), "exactly the cap is accepted");
        r.fixes_tests.push("t_over".into());
        assert_eq!(r.validate(), Err(QUEUE_FIXES_TOO_MANY));
        let detail = r.refusal_detail(QUEUE_FIXES_TOO_MANY);
        assert!(detail.starts_with(QUEUE_FIXES_TOO_MANY), "{detail}");
        assert!(detail.contains("65 claimed tests"), "{detail}");
        assert!(detail.contains("64-test limit"), "{detail}");
    }

    /// #2175: a body listing more than the cap parses to more than the cap
    /// (the parser stays total) and the combined-claims check refuses it.
    #[test]
    fn combined_fix_claims_over_the_cap_are_refused_not_truncated() {
        let names: Vec<String> = (0..=ROLLING_QUEUE_MAX_FIXES_TESTS)
            .map(|i| format!("m::t{i}"))
            .collect();
        let body = format!("Failing tests: {}", names.join(", "));
        let listed = failing_tests_listed(&body);
        assert_eq!(listed.len(), ROLLING_QUEUE_MAX_FIXES_TESTS + 1);
        assert!(check_fix_claims_cap(&listed[..ROLLING_QUEUE_MAX_FIXES_TESTS]).is_ok());
        let err = check_fix_claims_cap(&union_fix_claims(&[], &listed)).unwrap_err();
        assert!(err.starts_with(QUEUE_FIXES_TOO_MANY), "{err}");
        assert!(err.contains("65 claimed tests"), "{err}");
        assert!(err.contains("64-test limit"), "{err}");
    }

    /// #2993: the pending-derivation marker rides in the stored filter list
    /// beside fix claims and comes back out as `filters_state`, leaving filters
    /// and claims exactly as they were.
    #[test]
    fn the_deriving_marker_round_trips_through_the_stored_filter_list() {
        let mut stored = encode_fix_claims(&[], &["tests::red".to_string()]);
        assert_eq!(split_filters_state(stored.clone()), (stored.clone(), None));
        stored.push(FILTERS_DERIVING_MARKER.to_owned());
        let (rest, state) = split_filters_state(stored);
        assert_eq!(state, Some(QueueFiltersState::Deriving));
        assert_eq!(
            split_fix_claims(rest),
            (Vec::new(), vec!["tests::red".to_string()])
        );
        assert_eq!(
            serde_json::to_string(&QueueFiltersState::Deriving).unwrap(),
            "\"deriving\""
        );
    }

    /// #3372: the lander-selects marker rides in the stored list like the
    /// deriving one, and leaves the caller's filters and claims untouched.
    #[test]
    fn the_lander_selects_marker_round_trips_through_the_stored_filter_list() {
        let mut stored =
            encode_fix_claims(&["rsid=queue".to_string()], &["tests::red".to_string()]);
        stored.push(FILTERS_LANDER_SELECTS_MARKER.to_owned());
        let (rest, state) = split_filters_state(stored);
        assert_eq!(state, Some(QueueFiltersState::LanderSelects));
        assert_eq!(
            split_fix_claims(rest),
            (
                vec!["rsid=queue".to_string()],
                vec!["tests::red".to_string()]
            )
        );
        assert_eq!(
            serde_json::to_string(&QueueFiltersState::LanderSelects).unwrap(),
            "\"lander_selects\""
        );
    }

    /// #2167: claims ride in the stored filter list and come back out of it
    /// unchanged, leaving the filters exactly as they were.
    #[test]
    fn fix_claims_round_trip_through_the_stored_filter_list() {
        let filters = vec!["rsid=rolling_queue".to_string()];
        let fixes = vec!["tests::red".to_string(), "x::y".to_string()];
        let stored = encode_fix_claims(&filters, &fixes);
        assert_eq!(
            stored,
            vec![
                "rsid=rolling_queue".to_string(),
                "fixes_test=tests::red".into(),
                "fixes_test=x::y".into()
            ]
        );
        assert_eq!(split_fix_claims(stored), (filters.clone(), fixes));
        assert_eq!(
            split_fix_claims(encode_fix_claims(&filters, &[])),
            (filters, Vec::new())
        );
    }

    /// #2172: the exact names the satellite run of #2172 reported (progress
    /// counter and binary id included, each test twice) reduce to one valid
    /// test path per test, and `failing_tests_listed` reads them back.
    #[test]
    fn failing_test_paths_are_one_clean_path_per_test() {
        let reported: Vec<String> = [
            "_5774/8220_ rsid::bin/rsid tests::startup_real_daemon_accepts_health",
            "_5938/8220_ rsid-store model_control::call_control::tests::unwritable_abandonment",
            "model_control::call_control::tests::unwritable_abandonment",
            "rsid migrations v9::replays",
            "tests::startup_real_daemon_accepts_health",
            "",
        ]
        .map(String::from)
        .into();
        let paths = failing_test_paths(&reported);
        assert_eq!(
            paths,
            vec![
                "model_control::call_control::tests::unwritable_abandonment".to_string(),
                "tests::startup_real_daemon_accepts_health".into(),
                "v9::replays".into(),
            ]
        );
        assert!(paths.iter().all(|path| valid_test_name(path)));
        let body = format!("Failing tests: {}\nRefusal: none", paths.join(", "));
        assert_eq!(failing_tests_listed(&body), paths);
        assert!(failing_test_paths(&[]).is_empty());
    }

    /// #185: the `Failing outcomes:` entries keep binary and outcome, one per
    /// exact binary+test, and drop an older satellite's progress counter.
    #[test]
    fn failing_outcomes_keep_the_binary_and_the_timeout_class() {
        let reported: Vec<String> = [
            "TIMEOUT rsid::bin/rsid tests::same",
            "rsid-store tests::same",
            "_5774/8220_ rsid-store tests::same",
            "libtest::only",
            "  ",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            failing_test_outcomes(&reported),
            [
                "FAIL libtest::only",
                "FAIL rsid-store tests::same",
                "TIMEOUT rsid::bin/rsid tests::same",
            ]
        );
        assert_eq!(
            failing_test_paths(&reported),
            ["libtest::only", "tests::same"]
        );
    }

    /// #2167: the qa Issue lists its reds as `Failing tests: a, b (and N more)`.
    #[test]
    fn failing_tests_read_the_package_target_test_form() {
        let body = "Failing tests: rsi tui_integration snap_session_browser_200x58, rsi tui_integration snap_session_browser_240x70";
        assert_eq!(
            failing_tests_listed(body),
            vec![
                "snap_session_browser_200x58".to_string(),
                "snap_session_browser_240x70".into()
            ]
        );
        assert_eq!(
            shard_command_filters(body),
            vec!["rsi=test:tui_integration".to_string()]
        );
        // Mixed with a bare path, a tail and a duplicate; malformed entries drop.
        let mixed = "- Failing tests: a::b, rsid store_it c::d, rsid store_it c::d, two words, -x y z, rsi t u v (and 2 more)";
        assert_eq!(
            failing_tests_listed(mixed),
            vec!["a::b".to_string(), "c::d".into()]
        );
        assert_eq!(
            shard_command_filters(mixed),
            vec!["rsid=test:store_it".to_string()]
        );
        assert_eq!(
            failing_tests_listed("Failing tests: rsi tui_integration snap_x (and 3 more)"),
            vec!["snap_x".to_string()]
        );
        assert!(shard_command_filters("Failing tests: a::b, c::d").is_empty());
        assert!(FAILING_TESTS_GRAMMAR.contains("<package> <target> <test>"));
        assert!(FAILING_TESTS_GRAMMAR.contains("Example: "));
    }

    #[test]
    fn failing_tests_are_read_from_an_issue_body() {
        let body = "Automatic run.\n\nRan on the hub.\nJob 1, state Failed, exit Some(1); log /x\nFailing tests: tests::a, b::c (and 3 more)\nRefusal: none\n\n- Failing tests: b::c, d::e\nFailing tests: \n";
        assert_eq!(
            failing_tests_listed(body),
            vec!["tests::a".to_string(), "b::c".into(), "d::e".into()]
        );
        assert!(failing_tests_listed("no list here").is_empty());
        // #2787: the gate base-red filer's ``Test: `<id>` `` line is read too;
        // an unquoted prose `Test:` line is not.
        let base_red = "Intro.\n\nTest: `demo::red`\nShard command: `x`\n";
        assert_eq!(
            failing_tests_listed(base_red),
            vec!["demo::red".to_string()]
        );
        assert!(failing_tests_listed("Test: demo::red\nTest: `two words`\nTest: ``\n").is_empty());
        assert_eq!(
            failing_tests_listed("Failing tests: a::b\nTest: `a::b`\nTest: `c::d`"),
            vec!["a::b".to_string(), "c::d".into()]
        );
        assert_eq!(
            union_fix_claims(&["d::e".into(), "z".into()], &failing_tests_listed(body)),
            vec![
                "d::e".to_string(),
                "z".into(),
                "tests::a".into(),
                "b::c".into()
            ]
        );
    }

    fn named_set(count: usize) -> String {
        let names: Vec<String> = (0..count).map(|i| format!("test_number_{i:03}")).collect();
        format!(
            "rsid=shard:session-01:test(/^session::tests::(?:\\w+::)*(?:{})$/)",
            names.join("|")
        )
    }

    #[test]
    fn long_named_set_splits_into_valid_equivalent_filters() {
        let long = named_set(40);
        assert!(long.len() > ROLLING_QUEUE_MAX_FILTER_BYTES);
        let parts = split_test_filter(&long);
        assert!(parts.len() > 1);
        let mut names = Vec::new();
        for part in &parts {
            assert!(valid_test_filter(part), "{part}");
            assert!(
                part.starts_with("rsid=shard:session-01:test(/^session::tests::(?:\\w+::)*(?:")
            );
            assert!(part.ends_with(")$/)"));
            let group = part
                .rsplit_once("*(?:")
                .unwrap()
                .1
                .strip_suffix(")$/)")
                .unwrap();
            names.extend(group.split('|').map(str::to_owned));
        }
        let expected: Vec<String> = (0..40).map(|i| format!("test_number_{i:03}")).collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn long_union_splits_and_short_or_unsplittable_stay_whole() {
        let atoms: Vec<String> = (0..30)
            .map(|i| format!("test(name_number_{i:03})"))
            .collect();
        let long = format!("rsid=shard:store-01:{}", atoms.join(" | "));
        let parts = split_test_filter(&long);
        assert!(parts.len() > 1 && parts.iter().all(|p| valid_test_filter(p)));
        assert_eq!(parts.join(" ").matches("test(name_number_").count(), 30);
        assert_eq!(split_test_filter("rsid=short"), vec!["rsid=short"]);
        let opaque = format!("rsi={}", "x".repeat(300));
        assert_eq!(split_test_filter(&opaque), vec![opaque.clone()]);
        assert!(!valid_test_filter(&opaque));
    }

    #[test]
    fn normalize_dedupes_focused_filters_across_shards_and_packages_without_a_cap() {
        let mut input = vec![
            "rsid=shard:store-01:test(foo)".to_owned(),
            "rsid=shard:session-02:test(foo)".to_owned(),
            "rsid-store=shard:store-01:test(foo)".to_owned(),
            "rsid=foo".to_owned(),
            "rsid=shard:store-01".to_owned(),
            "rsid=shard:store-01".to_owned(),
            "rsi=foo".to_owned(),
            "rsi-common=foo".to_owned(),
        ];
        assert_eq!(
            normalize_test_filters(input.clone()),
            vec![
                "rsid=shard:store-01:test(foo)",
                "rsid=shard:store-01",
                "rsi=foo",
                "rsi-common=foo"
            ]
        );
        input = (0..49).map(|i| format!("rsi=module_{i}")).collect();
        input.push(named_set(40));
        let out = normalize_test_filters(input);
        assert!(out.len() > ROLLING_QUEUE_MAX_TEST_FILTERS);
        assert!(out.iter().all(|f| valid_test_filter(f)));
    }

    #[test]
    fn normalize_keeps_same_named_target_selectors_in_each_package() {
        for pair in [
            ["rsid=test:shared", "rsid-store=test:shared"],
            ["rsid=bin:shared", "rsid-store=bin:shared"],
        ] {
            let input: Vec<String> = pair.iter().map(|f| (*f).to_owned()).collect();
            assert_eq!(normalize_test_filters(input.clone()), input);
        }
        // A repeated target selector inside one package is still a duplicate.
        assert_eq!(
            normalize_test_filters(vec!["rsid=test:shared".into(), "rsid=test:shared".into()]),
            vec!["rsid=test:shared"]
        );
    }

    /// #3264: `derive_filters` combines with explicit `test_filters` (the derived
    /// set plus those); the explicit ones are still validated.
    #[test]
    fn derive_filters_combines_with_explicit_filters_and_defaults_off() {
        let mut r = request();
        r.derive_filters = true;
        assert!(!r.test_filters.is_empty(), "the fixture names a filter");
        assert_eq!(r.validate(), Ok(()), "derived plus explicit filters");
        r.test_filters = vec!["rsi-common=test:manifest_dir_guard".into()];
        assert_eq!(r.validate(), Ok(()));
        r.test_filters = vec!["not-a-filter".into()];
        assert_eq!(r.validate(), Err(QUEUE_FILTER_INVALID));
        let parsed: AgentEnqueueLandingSourceRequestV1 = serde_json::from_value(
            serde_json::json!({"source_commit": "a".repeat(40), "idempotency_key": "k"}),
        )
        .unwrap();
        assert!(!parsed.derive_filters);
    }

    /// #3264: a `Shard command:` line of cargo test with a named target selects
    /// that target; every other shape selects nothing.
    #[test]
    fn shard_command_lines_name_the_filters_that_select_their_tests() {
        let body = "Failing tests: manifest_dir_guard::a\nTest: `manifest_dir_guard::a`\n\
                    Shard command: `cargo test -p rsi-common --test manifest_dir_guard`\n\
                    Base SHA: `abc`\n";
        assert_eq!(
            shard_command_filters(body),
            ["rsi-common=test:manifest_dir_guard"]
        );
        let many = "Shard command: `cargo test -p rsid --bin rsid -- --test-threads=4`\n\
                    - Shard command: `cargo test -p rsi --test e2e_tui`\n\
                    Shard command: `cargo test -p rsid --bin rsid`\n";
        assert_eq!(
            shard_command_filters(many),
            ["rsid=bin:rsid", "rsi=test:e2e_tui"],
            "deduped, in order, the arguments after `--` are not read"
        );
        // #3905: a `--lib` command selects the exact lib filter of each test
        // the body names, never the coarse module word; two lib packages do
        // not say which owns which test, so they select nothing.
        let lib = "Failing tests: m::t::a, m::t::b (and 2 more)\nTest: `m::t::a`\n\
                   Shard command: `cargo test -p rsi-common --lib m -- --test-threads=4`\n";
        assert_eq!(
            shard_command_filters(lib),
            ["rsi-common=test(=m::t::a)", "rsi-common=test(=m::t::b)"]
        );
        let two = format!("{lib}Shard command: `cargo test -p rsid --lib m`\n");
        assert!(shard_command_filters(&two).is_empty());
        for none in [
            "Shard command: `unrecorded`",
            "Shard command: `cargo test -p rsid --lib some::test`",
            "Shard command: `scripts/run-rsid-test-shards.sh store-01`",
            "Shard command: `cargo nextest run --filterset 'test(demo::red)'`",
            "Shard command: `cargo test --test only_target`",
            "Shard command: `cargo test -p rsi-common --test -x`",
            "Shard command: `cargo test -p rsi-common --test a;b`",
            "prose: Shard command: `cargo test -p x --test y`",
        ] {
            assert!(shard_command_filters(none).is_empty(), "{none:?}");
        }
    }

    /// #3748: the full-library QA Issue has `Failing outcomes:` and no
    /// `Shard command:`; its lib tests select an exact `PKG=test(=PATH)` filter.
    #[test]
    fn failing_outcomes_name_the_exact_lib_filters_that_select_their_tests() {
        let body = "Ran on the hub.\n\
                    Failing tests: process_memory::tests::a, session::b, c::d\n\
                    Failing outcomes: FAIL rsid process_memory::tests::a, \
                    TIMEOUT rsid-store store::tests::slow, FAIL rsid::bin/rsid c::d, \
                    FAIL rsid process_memory::tests::a, FAIL libtest::only (and 2 more)\n\
                    Refusal: x\n";
        assert_eq!(
            failing_outcome_lib_filters(body),
            [
                "rsid=test(=process_memory::tests::a)",
                "rsid-store=test(=store::tests::slow)"
            ],
            "lib tests only, deduped, in order; bin/test targets and bare paths select nothing"
        );
        for none in [
            "Failing outcomes: FAIL rsid::test/e2e a::b",
            "Failing outcomes: FAIL -p a::b",
            "Failing outcomes: PASS rsid a::b",
            "Failing outcomes: FAIL rsid",
            "Failing outcomes: FAIL rsid a::b extra",
            "prose: Failing outcomes: FAIL rsid a::b",
            "Failing tests: a::b",
        ] {
            assert!(failing_outcome_lib_filters(none).is_empty(), "{none:?}");
        }
        assert_eq!(
            issue_selecting_filters(&format!(
                "{body}Shard command: `cargo test -p rsid --bin rsid`\n"
            )),
            [
                "rsid=bin:rsid",
                "rsid=test(=process_memory::tests::a)",
                "rsid-store=test(=store::tests::slow)"
            ],
            "the Shard command targets come first, then the lib tests"
        );
    }

    #[test]
    fn failing_outcomes_select_confirmed_integration_targets_and_keep_lib_filters() {
        let body = "Failing outcomes: FAIL rsi-common::research_corpus every_research_json_sidecar_validates\n\
                    Failing outcomes: FAIL rsid process_memory::tests::a, \
                    TIMEOUT rsi-common::research_corpus another_test (and 2 more)\n";
        assert_eq!(
            issue_selecting_filters_with_targets(body, |package, binary| {
                package == "rsi-common" && binary == "research_corpus"
            }),
            [
                "rsi-common=test:research_corpus",
                "rsid=test(=process_memory::tests::a)"
            ]
        );
        assert_eq!(
            issue_selecting_filters_with_targets(body, |_, _| false),
            ["rsid=test(=process_memory::tests::a)"]
        );
        for malformed in [
            "FAIL rsi-common::../research_corpus a",
            "FAIL rsi-common::research_corpus::extra a",
            "FAIL rsi-common::test/research_corpus a",
            "FAIL -pkg::research_corpus a",
            "FAIL rsi-common::-target a",
            "FAIL ::research_corpus a",
            "FAIL rsi-common:: a",
            "PASS rsi-common::research_corpus a",
            "FAIL rsi-common::research_corpus a extra",
        ] {
            assert!(
                issue_selecting_filters_with_targets(
                    &format!("Failing outcomes: {malformed}"),
                    |_, _| panic!("malformed outcome must not reach target lookup: {malformed}")
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn merged_filters_keep_the_derived_set_first_without_duplicates() {
        let derived = vec!["rsid=test:e2e_seed".to_owned(), "rsi=a".to_owned()];
        let extra = vec![
            "rsi=a".to_owned(),
            "rsi-common=test:manifest_dir_guard".to_owned(),
        ];
        assert_eq!(
            merge_filters(derived, &extra),
            [
                "rsid=test:e2e_seed",
                "rsi=a",
                "rsi-common=test:manifest_dir_guard"
            ]
        );
    }

    #[test]
    fn issue_link_is_optional_positive_and_independent_of_fix_claims() {
        let original = serde_json::json!({"source_commit": "a".repeat(40), "idempotency_key": "k"});
        let mut parsed: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(original).unwrap();
        assert_eq!(parsed.issue, None);
        parsed.issue = Some(422);
        assert_eq!(parsed.validate(), Ok(()));
        assert_eq!(parsed.fixes_issue, None);
        let roundtrip: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(serde_json::to_value(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip.issue, Some(422));
        for invalid in [0, -1] {
            parsed.issue = Some(invalid);
            assert_eq!(parsed.validate(), Err(QUEUE_INVALID_REQUEST));
        }
    }

    #[test]
    fn supersedes_is_optional_and_accepts_only_an_entry_uuid() {
        let mut value =
            serde_json::json!({"source_commit": "a".repeat(40), "idempotency_key": "k"});
        let default: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(default.supersedes, None);
        let id = Uuid::new_v4();
        value["supersedes"] = serde_json::json!(id);
        let replacement: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(replacement.supersedes, Some(id));
        assert_eq!(replacement.validate(), Ok(()));
        value["supersedes"] = serde_json::json!("a".repeat(40));
        assert!(serde_json::from_value::<AgentEnqueueLandingSourceRequestV1>(value).is_err());
    }

    /// #3487: `expedite` is optional, closed, and bounded: a reason is 1 to 256
    /// bytes with no control character, and it round-trips through the wire.
    #[test]
    fn expedite_reason_is_required_bounded_and_closed_3487() {
        let mut r = request();
        assert_eq!(r.expedite, None, "ordinary by default");
        r.expedite = Some(QueueExpediteRequestV1 {
            reason: "hub rsid SIGINT loop".into(),
        });
        assert_eq!(r.validate(), Ok(()));
        let parsed: AgentEnqueueLandingSourceRequestV1 =
            serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(parsed.expedite, r.expedite);
        for bad in ["", "   ", "line\nbreak", &"x".repeat(257)] {
            r.expedite = Some(QueueExpediteRequestV1 { reason: bad.into() });
            assert_eq!(r.validate(), Err(QUEUE_EXPEDITE_REASON_INVALID), "{bad:?}");
        }
        r.expedite = Some(QueueExpediteRequestV1 {
            reason: "x".repeat(256),
        });
        assert_eq!(r.validate(), Ok(()), "256 bytes is the limit");
        let unknown = serde_json::json!({
            "source_commit": "a".repeat(40),
            "idempotency_key": "k",
            "expedite": {"reason": "why", "priority": 9},
        });
        assert!(serde_json::from_value::<AgentEnqueueLandingSourceRequestV1>(unknown).is_err());
        let missing = serde_json::json!({
            "source_commit": "a".repeat(40),
            "idempotency_key": "k",
            "expedite": {},
        });
        assert!(serde_json::from_value::<AgentEnqueueLandingSourceRequestV1>(missing).is_err());
    }

    /// #3487: the reserved item shares the filter envelope with the other
    /// reserved items and splits back out without touching them.
    #[test]
    fn the_expedite_item_splits_out_of_the_stored_filters_3487() {
        let mut stored = encode_fix_claims(&["rsid=a".to_string()], &["t::x".to_string()]);
        stored.insert(1, encode_expedite("qa Issue #3474: red 47 h"));
        let (rest, reason) = split_expedite(stored);
        assert_eq!(reason.as_deref(), Some("qa Issue #3474: red 47 h"));
        assert_eq!(
            split_fix_claims(rest),
            (vec!["rsid=a".to_string()], vec!["t::x".to_string()])
        );
        assert_eq!(
            split_expedite(vec!["rsid=a".to_string()]),
            (vec!["rsid=a".to_string()], None)
        );
    }

    /// Hub #7165: the unverified verdict shares the filter envelope with the other
    /// reserved items, splits back out without touching them, and a caller can
    /// never name it (that would forge a "verified" entry out of an unverified one
    /// by omission, or hide a real filter behind the marker).
    #[test]
    fn the_unverified_item_splits_out_of_the_stored_filters_7165() {
        let mut stored = encode_fix_claims(&["rsid=a".to_string()], &["t::x".to_string()]);
        stored.insert(1, encode_unverified("candidate_head_mismatch", false));
        stored.push(encode_expedite("qa"));
        let (rest, reason) = split_unverified(stored);
        assert_eq!(reason, Some(("candidate_head_mismatch".to_owned(), false)));
        let (rest, expedite) = split_expedite(rest);
        assert_eq!(expedite.as_deref(), Some("qa"));
        assert_eq!(
            split_fix_claims(rest),
            (vec!["rsid=a".to_string()], vec!["t::x".to_string()])
        );
        assert_eq!(
            split_unverified(vec!["rsid=a".to_string()]),
            (vec!["rsid=a".to_string()], None)
        );
        // An empty reason is dropped, never read as a recorded one.
        assert_eq!(
            split_unverified(vec![encode_unverified("", false)]),
            (Vec::new(), None)
        );
    }

    #[test]
    fn caller_unverified_marker_is_refused_7165() {
        assert_caller_marker_is_refused(UNVERIFIED_PREFIX);
    }

    #[test]
    fn the_verdict_marker_records_one_verdict_and_fails_closed_1051() {
        let filters = || vec!["rsid=a".to_string()];
        let attested = format!("{}:{}", uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        assert_eq!(
            append_verdict_marker(filters(), None, false, None),
            filters()
        );
        assert_eq!(
            append_verdict_marker(filters(), Some(""), true, Some("")),
            filters()
        );
        let with =
            |unverified, attested| append_verdict_marker(filters(), unverified, false, attested);
        assert_eq!(
            with(None, Some(&attested)),
            [filters(), vec![encode_attested_value(&attested)]].concat()
        );
        let both = with(Some("candidate_head_mismatch"), Some(&attested));
        assert_eq!(
            both,
            [
                filters(),
                vec![encode_unverified("candidate_head_mismatch", false)]
            ]
            .concat()
        );
        // And the same list splits back to exactly the verdict that was written.
        let (rest, reason) = split_unverified(both);
        assert_eq!(
            (rest, reason),
            (
                filters(),
                Some(("candidate_head_mismatch".to_owned(), false))
            )
        );
        let receipt = crate::satellite_attestation::AttestedReceipt {
            peer_id: uuid::Uuid::from_u128(1),
            job_id: uuid::Uuid::from_u128(2),
        };
        let verdict = QueueVerdict {
            unverified: None,
            new_failures_judged: false,
            attested: Some(receipt),
            provenance_json: None,
        };
        assert_eq!(verdict.attested_value().as_deref(), Some(attested.as_str()));
        assert_eq!(QueueVerdict::from(Some("x")).attested_value(), None);
    }
    /// Laptop #1051: a caller can never forge an attested entry out of an
    /// unattested one by naming the daemon's marker in its own filters.
    #[test]
    fn caller_attested_marker_is_refused_1051() {
        assert_caller_marker_is_refused(ATTESTED_PREFIX);
    }

    #[test]
    fn a_completes_claim_is_bounded_and_read_only_at_its_own_version_8510() {
        use provenance::QueueClaimV1;
        let mut r = request();
        r.completes = Some(vec![7, 0]);
        assert_eq!(r.validate(), Err(QUEUE_INVALID_REQUEST));
        r.completes = Some((1..=33).collect());
        assert_eq!(r.validate(), Err(QUEUE_INVALID_REQUEST));
        r.completes = Some(vec![]);
        assert_eq!(r.validate(), Ok(()));
        let claim = QueueClaimV1::new(vec![9, 7, 9], true);
        assert_eq!(claim.completes, [7, 9]);
        let stored = serde_json::to_string(&claim).unwrap();
        assert_eq!(QueueClaimV1::read(Some(&stored)), Some(claim.clone()));
        let newer = stored.replace("\"v\":1", "\"v\":2");
        assert_eq!(QueueClaimV1::read(Some(&newer)), None);
        assert_eq!(QueueClaimV1::read(Some("{")), None);
        assert_eq!(QueueClaimV1::read(None), None);
        #[derive(serde::Deserialize)]
        struct DecoderBeforeTheClaim {
            diff_unavailable: Option<String>,
        }
        let document = QueueProvenanceV1 {
            diff_unavailable: Some("gate_not_rsi".into()),
            claim: Some(claim),
            ..QueueProvenanceV1::default()
        };
        let row = serde_json::to_string(&document).unwrap();
        let older: DecoderBeforeTheClaim = serde_json::from_str(&row).unwrap();
        assert_eq!(older.diff_unavailable.as_deref(), Some("gate_not_rsi"));
    }

    /// Laptop #1051 (hub PM ruling): the `unverified=` and `satellite_attested=`
    /// markers go through ONE reserved-prefix parser. Each is stripped from a
    /// stored list whatever its place, an empty or malformed value is dropped
    /// (never read as a verdict) and the filters around it are untouched, so
    /// neither can reach a test filter or a cargo command.
    #[test]
    fn the_attested_marker_shares_the_one_reserved_prefix_split_1051() {
        let peer = uuid::Uuid::from_u128(0xa11ce);
        let job = uuid::Uuid::from_u128(0xb0b);
        let marker = encode_attested(peer, job);
        assert_eq!(marker, format!("satellite_attested={peer}:{job}"));
        assert!(is_reserved_queue_marker(&marker));

        let mut stored = vec!["rsid=a".to_string(), "fixes_test=t::x".to_string()];
        stored.insert(1, marker.clone());
        stored.push(encode_unverified("candidate_head_mismatch", false));
        let (rest, attested) = split_attested(stored.clone());
        assert_eq!(attested, Some(format!("{peer}:{job}")));
        assert_eq!(
            rest,
            vec![
                "rsid=a".to_string(),
                "fixes_test=t::x".to_string(),
                encode_unverified("candidate_head_mismatch", false)
            ],
            "only the attested item leaves; the other verdict marker is the other split's"
        );
        // Both verdict markers leave the list; what remains is the filters.
        let (rest, unverified) = split_unverified(rest);
        assert_eq!(
            unverified,
            Some(("candidate_head_mismatch".to_owned(), false))
        );
        assert_eq!(
            rest,
            vec!["rsid=a".to_string(), "fixes_test=t::x".to_string()]
        );
        // The generic parser is the unverified split's own implementation.
        let (kept, verdict) = split_unverified(stored.clone());
        assert_eq!(
            split_reserved_value(stored, UNVERIFIED_PREFIX),
            (kept, verdict.map(|(reason, _)| reason))
        );
        // Malformed values are stripped from the list and never trusted.
        for bad in [
            format!("{ATTESTED_PREFIX}"),
            format!("{ATTESTED_PREFIX}not-a-uuid"),
            format!("{ATTESTED_PREFIX}{peer}"),
            format!("{ATTESTED_PREFIX}{peer}:{}", uuid::Uuid::nil()),
            format!("{ATTESTED_PREFIX}{}:{job}", peer.to_string().to_uppercase()),
        ] {
            assert_eq!(
                split_attested(vec!["rsid=a".to_string(), bad.clone()]),
                (vec!["rsid=a".to_string()], None),
                "{bad}"
            );
        }
        // The gate-evidence reader (what a reviewer's brief lists) drops it too.
        let stored = serde_json::to_string(&[
            "rsid=queue".to_string(),
            marker,
            encode_unverified("satellite_unattested", false),
        ])
        .unwrap();
        let block = gate_evidence_block(
            (
                "id".to_string(),
                "a".repeat(40),
                "published".to_string(),
                stored,
                None,
                None,
            ),
            None,
        )
        .unwrap();
        assert!(block.contains("rsid=queue"), "{block}");
        assert!(!block.contains("satellite_attested"), "{block}");
        assert!(!block.contains("unverified="), "{block}");
    }

    #[test]
    fn unverified_warnings_report_the_reason_8516() {
        use crate::agent_landing_candidate::{
            CANDIDATE_NEW_FAILURES, CANDIDATE_NO_VERIFICATION_JOB, CANDIDATE_TOOL_UNTRUSTED,
        };
        for (code, detail) in [
            (
                CANDIDATE_NEW_FAILURES,
                "the newest scoped_test run is not green",
            ),
            (CANDIDATE_NO_VERIFICATION_JOB, "no scoped_test job exists"),
            (
                UNVERIFIED_REMOVAL_ONLY_MERGE,
                "a re-merge of a verified head that only removes lines",
            ),
            (
                CANDIDATE_TOOL_UNTRUSTED,
                "the scoped_test run used a tool copy the daemon cannot vouch for",
            ),
            (
                UNVERIFIED_SATELLITE_ATTESTATION,
                "the hub has no accepted scoped_test attestation",
            ),
            (
                "candidate_a_future_refusal",
                "no acceptable green scoped_test receipt",
            ),
        ] {
            let text = unverified_reason_text(code);
            assert!(
                text.starts_with(&format!("{QUEUE_UNVERIFIED}: {code}: {detail}")),
                "{text}"
            );
        }
    }

    #[test]
    fn unverified_markers_round_trip_with_and_without_the_judgement_suffix() {
        use crate::agent_landing_candidate::CANDIDATE_JOB_NOT_GREEN;

        let recorded_before = "unverified=candidate_job_not_green".to_owned();
        assert_eq!(
            encode_unverified(CANDIDATE_JOB_NOT_GREEN, false),
            recorded_before
        );
        assert_eq!(
            split_unverified(vec!["rsid=a".to_owned(), recorded_before]),
            (
                vec!["rsid=a".to_owned()],
                Some((CANDIDATE_JOB_NOT_GREEN.to_owned(), false))
            )
        );
        let judged = encode_unverified(CANDIDATE_JOB_NOT_GREEN, true);
        assert_eq!(
            judged,
            "unverified=candidate_job_not_green;new_failures_judged"
        );
        assert!(is_reserved_queue_marker(&judged));
        assert_eq!(
            append_verdict_marker(Vec::new(), Some(CANDIDATE_JOB_NOT_GREEN), true, None),
            vec![judged.clone()]
        );
        assert_eq!(
            split_unverified(vec![judged, "rsid=a".to_owned()]),
            (
                vec!["rsid=a".to_owned()],
                Some((CANDIDATE_JOB_NOT_GREEN.to_owned(), true))
            )
        );
        let suffix_alone = format!("{UNVERIFIED_PREFIX}{NEW_FAILURES_JUDGED_SUFFIX}");
        let (_, verdict) = split_unverified(vec![suffix_alone]);
        assert_eq!(
            verdict,
            Some((NEW_FAILURES_JUDGED_SUFFIX.to_owned(), false)),
            "a value that names no reason is an unknown code, never a judged verdict"
        );
    }

    #[test]
    fn state_strings_round_trip() {
        for state in [
            RollingQueueEntryState::Queued,
            RollingQueueEntryState::Admitted,
            RollingQueueEntryState::Gating,
            RollingQueueEntryState::Published,
            RollingQueueEntryState::Refused,
            RollingQueueEntryState::Failed,
            RollingQueueEntryState::Superseded,
        ] {
            assert_eq!(RollingQueueEntryState::parse(state.as_str()), Some(state));
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(state.as_str())
            );
        }
    }

    /// #5382: a `full` read keeps a red gate's failing-test excerpts within one
    /// response budget; a compact read clips; the short cut is the floor.
    #[test]
    fn full_outcome_detail_keeps_the_assertion_text_within_one_response_budget() {
        let assertion = "assertion `left == right` failed\n  left: 0\n right: 1";
        let stored = RollingQueueOutcome {
            refusal: Some("gate_failed".into()),
            failing_tests: vec!["a::red".into()],
            detail: Some(format!(
                "failing test: a::red\n{}\n{assertion}",
                "x".repeat(60 * 1024)
            )),
            ..RollingQueueOutcome::default()
        };
        let mut budget = ROLLING_QUEUE_FULL_DETAIL_RESPONSE_BYTES;
        let mut rows = Vec::new();
        for _ in 0..12 {
            let mut row = RollingQueueOutcomeSummaryV1::of(&stored);
            row.fit(&stored, true, &mut budget);
            rows.push(row);
        }
        let whole = stored.detail.as_deref().unwrap();
        assert_eq!(rows[0].detail.as_deref(), Some(whole));
        assert!(whole.ends_with(assertion));
        let spent: usize = rows
            .iter()
            .map(|row| row.detail.as_ref().unwrap().len() - ROLLING_QUEUE_OUTCOME_DETAIL_BYTES)
            .sum();
        assert!(spent <= ROLLING_QUEUE_FULL_DETAIL_RESPONSE_BYTES, "{spent}");
        let last = rows.last().unwrap().detail.as_ref().unwrap();
        assert_eq!(last.len(), ROLLING_QUEUE_OUTCOME_DETAIL_BYTES);
        let mut compact = RollingQueueOutcomeSummaryV1::of(&stored);
        compact.fit(&stored, false, &mut 0);
        assert_eq!(compact.detail.as_deref(), Some("failing test: a::red"));
    }
}
pub fn crate_wide_input(path: &str) -> bool {
    matches!(
        path,
        "Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml"
    ) || path.starts_with(".cargo/")
}

/// Whether a diff can be observed by integration tests that walk workspace sources.
pub fn workspace_source_changed<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    paths.into_iter().any(|path| {
        path.strip_prefix("crates/")
            .and_then(|path| path.split_once("/src/"))
            .is_some()
    })
}
