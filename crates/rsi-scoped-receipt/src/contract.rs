//! The receipt fields daemon decisions read, and the checks built on them.
//!
//! A field outside [`FIELDS`] is diagnostic: a runner may print it (`tool`,
//! `log_dir`, `selection`, ...), but no daemon decision depends on it, so two
//! runners may disagree on it. A field inside the table must have its shape,
//! and two runners given the same inputs must agree on its value
//! ([`consumer_projection`], [`compare`]).

use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::fmt;

/// The JSON shape a field has when it is present and not null.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    /// A non-negative integer.
    Count,
    /// Any integer.
    Integer,
    Text,
    /// An array of strings.
    TextList,
    /// An array of test failures: objects whose `package`, `kind`, `target`
    /// and `test`, when present, are strings.
    FailureList,
    /// An array of package outcomes: objects with a `package` and a `status`
    /// string, and, when present, a `completed` count and a `phase` string.
    PackageList,
    /// An array of anything.
    List,
    /// An object of anything.
    Object,
    /// An array of lane outcomes (residual, python, desktop): the projection keeps
    /// each entry's `status` and `lane`.
    LaneList,
    /// The warning gate: an object whose `status`, when present, is a string.
    WarningGate,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Bool => "a bool",
            Self::Count => "a non-negative integer",
            Self::Integer => "an integer",
            Self::Text => "a string",
            Self::TextList => "an array of strings",
            Self::FailureList => "an array of failure objects",
            Self::PackageList => "an array of package objects",
            Self::List | Self::LaneList => "an array",
            Self::Object | Self::WarningGate => "an object",
        }
    }
}

/// Who writes a field into the stored receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writer {
    /// The verification tool prints it in its receipt line.
    Runner,
    /// The daemon adds it to the stored receipt after the run
    /// (`agent_jobs`); a runner never prints it.
    Daemon,
}

/// One field of the contract.
#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub key: &'static str,
    pub kind: Kind,
    /// Whether `null` is an accepted value.
    pub nullable: bool,
    /// Whether every receipt a runner prints carries it.
    pub required: bool,
    pub writer: Writer,
    /// The daemon code whose decision reads it; empty for a field every
    /// receipt carries that no decision reads.
    pub readers: &'static [&'static str],
}

const fn field(key: &'static str, kind: Kind, readers: &'static [&'static str]) -> Field {
    Field {
        key,
        kind,
        nullable: false,
        required: false,
        writer: Writer::Runner,
        readers,
    }
}

const fn required(mut field: Field) -> Field {
    field.required = true;
    field
}

const fn nullable(mut field: Field) -> Field {
    field.nullable = true;
    field
}

const fn daemon(mut field: Field) -> Field {
    field.writer = Writer::Daemon;
    field
}

const CHECK: &str = "rsi_scoped_receipt::contract::check";
const ASSESS: &str = "rsi_common::agent_landing_candidate::assess_candidate";
const CLASSIFY: &str = "rsid::agent_jobs::classify_scoped_test";
const REVIEW: &str = "rsid::topology::review_receipts";
const VERIFY: &str = "rsid::topology::verify";
const HEAD: &str = "rsi_common::agent_landing_candidate::receipt_head";
const SUMMARY: &str = "rsid::agent_jobs::scoped_receipt_summary";
const FAILING: &str = "rsid::agent_jobs::scoped_receipt_failing_tests";

/// Every receipt field a daemon decision reads (schema [`crate::SCHEMA`]).
///
/// The table also lists every field the daemon itself stamps on a stored
/// receipt ([`Writer::Daemon`], written only by [`crate::stamp::stamp`]). Consumers read
/// them only through [`crate::view::Receipt`] (#3649), whose accessors read
/// nothing outside this table.
pub const FIELDS: &[Field] = &[
    required(field(
        "schema",
        Kind::Count,
        &["rsi_scoped_receipt::contract::check"],
    )),
    required(field("ok", Kind::Bool, &[CLASSIFY, ASSESS, REVIEW])),
    required(field("exit_code", Kind::Integer, &[])),
    required(nullable(field("head", Kind::Text, &[HEAD, ASSESS, VERIFY]))),
    required(nullable(field("base", Kind::Text, &[]))),
    required(field("dry_run", Kind::Bool, &[])),
    required(field(
        "packages",
        Kind::PackageList,
        &[ASSESS, VERIFY, SUMMARY],
    )),
    field(
        "failures",
        Kind::FailureList,
        &[CLASSIFY, FAILING, VERIFY, REVIEW],
    ),
    nullable(field("new_failures", Kind::FailureList, &[ASSESS])),
    field("baseline_reds", Kind::FailureList, &[ASSESS]),
    field("failure_class", Kind::Text, &[ASSESS]),
    // #1005: the proof a `base_behind_rolling` class stands on; the contract's own
    // check reads it, and a projection without it would fail that check.
    field(
        "base_behind_rolling",
        Kind::Object,
        &["rsi_scoped_receipt::contract::check"],
    ),
    // #1010: the inputs the `base_behind_rolling` check re-derives the runner's
    // verdict from; a projection without them would fail that check.
    nullable(field("source_verified", Kind::Bool, &[CHECK])),
    nullable(field("unmatched_filters", Kind::TextList, &[CHECK])),
    nullable(field("changed_package_inputs", Kind::Object, &[CHECK])),
    nullable(field("compile_deferred_to_gate", Kind::Object, &[CHECK])),
    nullable(field("residual", Kind::LaneList, &[CHECK])),
    nullable(field("python", Kind::LaneList, &[CHECK])),
    nullable(field("desktop", Kind::LaneList, &[CHECK])),
    field("plan", Kind::Text, &[ASSESS, VERIFY, REVIEW]),
    field("uncertain", Kind::Text, &[ASSESS]),
    field("stale_base", Kind::Text, &[ASSESS]),
    field("gate_covers_rest", Kind::Bool, &[ASSESS, REVIEW]),
    nullable(field("selected_tests", Kind::Count, &[ASSESS, REVIEW])),
    nullable(field("run_tests", Kind::Count, &[ASSESS])),
    field("test_execution", Kind::List, &[ASSESS]),
    // #6220: changed files only another OS compiles (never a pass).
    field("platform_untestable", Kind::List, &[ASSESS]),
    field("deferred_lanes", Kind::List, &[ASSESS]),
    field("platform_unresolved", Kind::List, &[ASSESS]),
    // #6814: selected filters that executed no test (a time-box cut), named.
    field("selected_not_run", Kind::Object, &[ASSESS]),
    nullable(field("merges_cleanly_onto_rolling", Kind::Bool, &[ASSESS])),
    field("conflict_paths", Kind::TextList, &[ASSESS]),
    nullable(field("derive_failure", Kind::List, &[VERIFY])),
    field("warnings", Kind::WarningGate, &[ASSESS, REVIEW]),
    field("static_guards", Kind::Object, &[ASSESS]),
    daemon(field("partial", Kind::Bool, &[VERIFY])),
    daemon(field("termination", Kind::Object, &[])),
    daemon(field("job_timeout_minutes", Kind::Count, &[])),
    daemon(field("queue_wait_sec", Kind::Count, &[])),
    daemon(field("acceptance", Kind::Bool, &[])),
    daemon(field("verdict", Kind::Text, &[])),
    daemon(field("cancellation", Kind::Object, &[])),
];

/// The table entry for `key`.
#[must_use]
pub fn field_named(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|field| field.key == key)
}

/// Where a receipt was read: the runner's own line, or the daemon's stored
/// copy, which may also carry the [`Writer::Daemon`] fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Runner,
    Stored,
}

/// One way a receipt breaks the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// A JSON path such as `packages[2].status`.
    pub path: String,
    pub problem: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.problem)
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a bool",
        Value::Number(number) if number.is_i64() || number.is_u64() => "an integer",
        Value::Number(_) => "a float",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

struct Checker {
    found: Vec<Violation>,
}

impl Checker {
    fn report(&mut self, path: String, problem: String) {
        self.found.push(Violation { path, problem });
    }

    fn expect(&mut self, path: &str, value: &Value, kind: Kind) {
        let fits = match kind {
            Kind::Bool => value.is_boolean(),
            Kind::Count => value.is_u64(),
            Kind::Integer => value.is_i64() || value.is_u64(),
            Kind::Text => value.is_string(),
            Kind::TextList
            | Kind::FailureList
            | Kind::PackageList
            | Kind::List
            | Kind::LaneList => value.is_array(),
            Kind::Object | Kind::WarningGate => value.is_object(),
        };
        if !fits {
            self.report(
                path.to_owned(),
                format!("expected {}, found {}", kind.name(), json_type(value)),
            );
            return;
        }
        match kind {
            Kind::TextList => {
                for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                    self.expect(&format!("{path}[{index}]"), item, Kind::Text);
                }
            }
            Kind::FailureList => {
                for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                    self.entry(&format!("{path}[{index}]"), item, FAILURE_KEYS, &[]);
                }
            }
            Kind::PackageList => {
                for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                    let at = format!("{path}[{index}]");
                    let texts: Vec<&str> = PACKAGE_KEYS
                        .iter()
                        .copied()
                        .filter(|key| *key != "completed")
                        .collect();
                    self.entry(&at, item, &texts, &["completed"]);
                    if let Some(entry) = item.as_object() {
                        for key in ["package", "status"] {
                            if !entry.contains_key(key) {
                                self.report(format!("{at}.{key}"), "missing".into());
                            }
                        }
                    }
                }
            }
            Kind::WarningGate => {
                if let Some(status) = value.get("status") {
                    self.expect(&format!("{path}.status"), status, Kind::Text);
                }
            }
            _ => {}
        }
    }

    /// An object whose `texts` keys, when present, are strings and whose
    /// `counts` keys, when present, are non-negative integers.
    fn entry(&mut self, path: &str, value: &Value, texts: &[&str], counts: &[&str]) {
        let Some(entry) = value.as_object() else {
            self.report(
                path.to_owned(),
                format!("expected an object, found {}", json_type(value)),
            );
            return;
        };
        for (keys, kind) in [(texts, Kind::Text), (counts, Kind::Count)] {
            for key in keys {
                if let Some(item) = entry.get(*key) {
                    self.expect(&format!("{path}.{key}"), item, kind);
                }
            }
        }
    }
}

/// The keys of a failure-list entry the daemon reads.
pub(crate) const FAILURE_KEYS: &[&str] = &["package", "kind", "target", "test"];

/// The keys of a `packages` entry the daemon reads (`completed` a count, the
/// rest strings).
pub(crate) const PACKAGE_KEYS: &[&str] = &["package", "status", "completed", "phase"];

/// The keys of a lane entry the daemon reads.
pub(crate) const LANE_KEYS: &[&str] = &["status", "lane"];

/// Every way `receipt` breaks the contract; empty when it conforms.
///
/// Checked: the receipt is an object of schema [`crate::SCHEMA`]; every
/// required field is present; every present field of [`FIELDS`] has its kind
/// (or is null where the table allows it); a runner's own line carries no
/// daemon-owned field; and the verdict agrees with itself: a green receipt
/// (`ok` true) names no new failure and no interrupted infrastructure.
#[must_use]
pub fn check(receipt: &Value, origin: Origin) -> Vec<Violation> {
    let mut checker = Checker { found: Vec::new() };
    let Some(object) = receipt.as_object() else {
        checker.report(
            "$".into(),
            format!("expected an object, found {}", json_type(receipt)),
        );
        return checker.found;
    };
    for field in FIELDS {
        match object.get(field.key) {
            // Required fields are runner-written, so a stored copy needs them too.
            None if field.required => {
                checker.report(field.key.into(), "missing".into());
            }
            None => {}
            Some(_) if origin == Origin::Runner && field.writer == Writer::Daemon => {
                checker.report(
                    field.key.into(),
                    "the daemon writes this field after the run; a runner never prints it".into(),
                );
            }
            Some(Value::Null) if field.nullable => {}
            Some(value) => checker.expect(field.key, value, field.kind),
        }
    }
    if let Some(schema) = object.get("schema").and_then(Value::as_u64)
        && schema != crate::SCHEMA
    {
        checker.report(
            "schema".into(),
            format!("schema {schema}; this contract is schema {}", crate::SCHEMA),
        );
    }
    if object.get("ok").and_then(Value::as_bool) == Some(true) {
        if object
            .get("new_failures")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
        {
            checker.report("ok".into(), "true while new_failures names failures".into());
        }
        let class = object.get("failure_class").and_then(Value::as_str);
        if class == Some("infrastructure_interrupted") {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_interrupted".into(),
            );
        }
        if let Some(class @ (FAILURE_CLASS_BUDGET_EXHAUSTED | FAILURE_CLASS_CRATE_WIDE_TRUNCATED)) =
            class
        {
            checker.report("ok".into(), format!("true with failure_class {class}"));
        }
        if class == Some(FAILURE_CLASS_MIDRUN_ADMISSION_TIMEOUT) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_midrun_admission_timeout".into(),
            );
        }
        if class == Some(FAILURE_CLASS_PROVENANCE_UNVERIFIED) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_provenance_unverified".into(),
            );
        }
        if class == Some(FAILURE_CLASS_BROWSER_INFRASTRUCTURE) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_browser".into(),
            );
        }
        if class == Some(FAILURE_CLASS_NETWORK_INFRASTRUCTURE) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_network".into(),
            );
        }
        if class == Some(FAILURE_CLASS_OFFLINE_UNAVAILABLE) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_offline_unavailable".into(),
            );
        }
        if class == Some(FAILURE_CLASS_GUARD_SKEW) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_guard_skew".into(),
            );
        }
        if class == Some(FAILURE_CLASS_GUARD_LANDER_SKEW) {
            checker.report(
                "ok".into(),
                "true with failure_class infrastructure_guard_lander_skew".into(),
            );
        }
    }
    if object.get("failure_class").and_then(Value::as_str) == Some(FAILURE_CLASS_STATIC_GUARD_ONLY)
        && !static_guard_only(receipt)
    {
        checker.report(
            "failure_class".into(),
            "static_guard_only without a red static guard and empty packages, failures and lanes"
                .into(),
        );
    }
    if object.get("failure_class").and_then(Value::as_str)
        == Some(FAILURE_CLASS_PRE_COMPILE_REFUSED)
        && !pre_compile_refused(receipt)
    {
        checker.report(
            "failure_class".into(),
            "pre_compile_refused with a green flag or package, failure or lane evidence".into(),
        );
    }
    if object.get("failure_class").and_then(Value::as_str) == Some(FAILURE_CLASS_MERGE_DRIFT)
        && !merge_drift(receipt)
    {
        checker.report(
            "failure_class".into(),
            "merge_drift without a green verdict and merges_cleanly_onto_rolling false".into(),
        );
    }
    if object.get("failure_class").and_then(Value::as_str)
        == Some(FAILURE_CLASS_BASE_BEHIND_ROLLING)
        && !base_behind_rolling(receipt)
    {
        checker.report(
            "failure_class".into(),
            "base_behind_rolling without a red, non-dry run whose failed packages are all \
             changed_package_zero_tests entries named in its block with rolling and an input"
                .into(),
        );
    }
    checker.found
}

/// #754: the `failure_class` of a run whose total budget (the job timeout minus
/// a minute) ran out while a compile or listing was still going, or before a
/// package started, with every finished lane green. Nothing failed to build and
/// no runner was missing: the host was slow. Like `infrastructure_interrupted`
/// it is not green and not accepted, and it does not count toward the worker's
/// two-run verification limit: rerun once at the same committed head. The
/// receipt's `budget_exhausted` block names the unrun packages and each lane's
/// elapsed seconds. A finished red lane keeps the ordinary `scoped_test_timeout`.
pub const FAILURE_CLASS_BUDGET_EXHAUSTED: &str = "infrastructure_budget_exhausted";

pub const FAILURE_CLASS_CRATE_WIDE_TRUNCATED: &str = "crate_wide_selection_truncated";

/// Hub #6661: the `failure_class` of a run whose wait for a test-pool lease (or for
/// a build slot after the test pool released it) timed out AFTER compile work had
/// finished. It is not `infrastructure_admission_timeout` (the job daemon types
/// that for a run that never got a slot, so "nothing compiled or ran"): the
/// receipt names the pool, the package, whether its compile finished and the
/// earlier packages that compiled (`midrun_admission_timeout`), and the package
/// entry is settled `failed` with phase `test_pool_admission_timeout` or
/// `build_readmission_timeout`. Like `infrastructure_budget_exhausted` it is not
/// green, not accepted and does not count toward the worker's two-run limit:
/// the host was starved of capacity. Rerun once at the same committed head.
/// The runner sets it only when every earlier lane was green: a wait that times
/// out after a lane already finished red (a desktop red, a package that failed to
/// build or test) keeps the counted `scoped_test_timeout`, with the same
/// `midrun_admission_timeout` block (`earlier_lane_red: true`).
pub const FAILURE_CLASS_MIDRUN_ADMISSION_TIMEOUT: &str = "infrastructure_midrun_admission_timeout";

/// #6450: the `failure_class` of a run whose pinned source could not be re-verified
/// before it settled: every final Git probe ran past its deadline or returned
/// incomplete output, so nothing proved the source moved (a proven move stays
/// `job_source_moved`). Like `infrastructure_interrupted` it is not green and not
/// accepted (`source_verified` is false and the receipt's `source_provenance`
/// block names the unknown probes), and it does not count toward the worker's
/// two-run verification limit: rerun once at the same committed head.
pub const FAILURE_CLASS_PROVENANCE_UNVERIFIED: &str = "infrastructure_provenance_unverified";

/// #4762: the `failure_class` of a red run whose only red is the desktop lane's
/// `npm test`, in which every failing test failed only with headless-Chrome
/// infrastructure errors (a CDP command or socket timeout, a Chrome that never
/// opened DevTools, or node's own test timeout in a browser test file on a run
/// showing such errors), with no assertion failure; the desktop entry's
/// `browser_infrastructure` record names each test and why. A real assertion,
/// or a mix of assertions and timeouts, stays an ordinary red. Like
/// `infrastructure_interrupted` it is not green and not accepted, and it does
/// not count toward the worker's two-run verification limit: rerun once at the
/// same committed head.
pub const FAILURE_CLASS_BROWSER_INFRASTRUCTURE: &str = "infrastructure_browser";

// #8859: red only because the desktop lane's `npm ci` could not reach the registry.
pub const FAILURE_CLASS_NETWORK_INFRASTRUCTURE: &str = "infrastructure_network";

/// #7294: an offline run whose guarantee could not be established; nothing ran and it is not counted.
pub const FAILURE_CLASS_OFFLINE_UNAVAILABLE: &str = "infrastructure_offline_unavailable";

/// #739: the `failure_class` of a red run whose only failures are static
/// guards and in which nothing compiled or ran (`packages: []`). Like
/// `infrastructure_interrupted` it is not green and not accepted, but it does
/// not count toward the worker's two-run verification limit: fix the guard
/// (`scripts/repo-guard scoped-static` runs the same guards in the foreground),
/// commit and rerun.
pub const FAILURE_CLASS_STATIC_GUARD_ONLY: &str = "static_guard_only";

// #8626: red only because the host's installed guard predates a guard change in the base.
pub const FAILURE_CLASS_GUARD_SKEW: &str = "infrastructure_guard_skew";
// #8834: the package lanes ran green and only the lander's guard version disagrees on a gate; never ok, not counted.
// #8834: no skew is visible while neither the runner's guard nor the installed one knows a new path.
pub const FAILURE_CLASS_GUARD_LANDER_SKEW: &str = "infrastructure_guard_lander_skew";

/// #759: the `failure_class` of a run the scoped runner refused by policy before it
/// planned or compiled anything (today a provisional migration renumber it cannot
/// perform, such as docs naming a provisional number): `ok` false, `packages: []`.
/// Like `static_guard_only` it is not green and not accepted, and it does not count
/// toward the worker's two-run verification limit: fix what `diagnostic` names,
/// commit and rerun. The refusal's own name stays in `diagnostic` and `renumber`.
pub const FAILURE_CLASS_PRE_COMPILE_REFUSED: &str = "pre_compile_refused";

/// #954: the `failure_class` of a run that is otherwise green (`ok` true, every
/// lane passed) whose head no longer merges onto `origin/rolling`
/// (`merges_cleanly_onto_rolling` false): `rolling` moved during the run, so the
/// loss is the base's, not the worker's change. `ok` stays true (the verification
/// itself is real), and `AgentCheckLandingCandidate` still refuses the head as
/// `candidate_conflicts_with_rolling`. It does not count toward the worker's
/// two-run limit: merge `origin/rolling` (no rebase), resolve `conflict_paths`,
/// commit, push and rerun.
pub const FAILURE_CLASS_MERGE_DRIFT: &str = "merge_drift";

/// Whether `receipt` is a green run whose only blemish is that its head no longer
/// merges onto `origin/rolling`: `ok` true, a conflicting trial merge, and no new
/// failure.
#[must_use]
pub fn merge_drift(receipt: &Value) -> bool {
    receipt.get("ok").and_then(Value::as_bool) == Some(true)
        && receipt
            .get("merges_cleanly_onto_rolling")
            .and_then(Value::as_bool)
            == Some(false)
        && !receipt
            .get("new_failures")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
}

/// The `failure_class` of a run whose pinned worktree went dirty while it ran (hub
/// #4761): it proves nothing about the commit.
pub const FAILURE_CLASS_SOURCE_DIRTIED: &str = "source_dirtied_during_run";

// #9444: the key of a budget cut that finished no package; a daemon that reads only `resumable` runs a fresh rerun, never a refused resume.
pub const RESUMABLE_CUT_KEY: &str = "resumable_cut";

#[must_use]
pub fn resume_block(receipt: &Value) -> Option<&Value> {
    receipt
        .get("resumable")
        .or_else(|| receipt.get(RESUMABLE_CUT_KEY))
}

/// Hub #7123 review: whether `receipt` is of a run that stopped INSIDE the package
/// loop on a source it still vouches for. Only such a receipt's `resumable` set
/// may be taken by a rerun, which takes the finished packages without running
/// them and so must not be able to hide a red it would have met: `warnings` is set
/// only by the gates after the loop (warnings, unmatched filters, the baseline
/// replay), which have then judged every package; a dirtied or unverifiable source
/// proves nothing about any package. The runner applies it when it writes
/// `resumable`, and the daemon again to the earlier job's stored receipt, which an
/// older runner may have written without it.
#[must_use]
pub fn stopped_in_the_loop(receipt: &Value) -> bool {
    receipt.get("warnings").is_none()
        && receipt.get("source_dirtied").is_none()
        && !matches!(
            receipt.get("failure_class").and_then(Value::as_str),
            Some(FAILURE_CLASS_SOURCE_DIRTIED | FAILURE_CLASS_PROVENANCE_UNVERIFIED)
        )
}

/// #1000: the `failure_class` of a red run whose only red is
/// `changed_package_zero_tests`, on changed inputs the worker's own change does not
/// carry. The plan was derived against a base behind `origin/rolling`, so it
/// counted work that `rolling` already holds (a sibling that landed during the
/// run) as the worker's, and derived no filters for it; the run's
/// `base_behind_rolling` block names the packages and the inputs, none of which
/// is in the head's own delta over `merge-base(head, origin/rolling)`. `ok` is
/// false and the head is not accepted, but the loss is the base's, not the
/// worker's change: it does not count toward the two-run limit. Merge
/// `origin/rolling` (no rebase) and commit when the merge brings anything; a
/// no-op merge means rerun at the same head. A zero-test input that the worker's
/// own delta carries keeps `changed_package_zero_tests` and counts, and so does a
/// plan base that is not an ancestor of the rolling commit the delta was read
/// against (#1005): the block's `base` is that plan base.
pub const FAILURE_CLASS_BASE_BEHIND_ROLLING: &str = "base_behind_rolling";

// #8504: every `ok_reason` a runner writes for a pass whose only reds are baseline reds.
pub const OK_REASON_BASELINE_REDS_ONLY: &str = "baseline_reds_only";
pub const OK_REASON_BASELINE_CONFIRMED_WITHOUT_SNAPSHOT: &str =
    "baseline_confirmed_without_snapshot";
pub const OK_REASON_BASELINE_FIXED_AFTER_BASE: &str = "baseline_fixed_after_base";
pub const OK_REASON_BASELINE_ROLLING_RED: &str = "baseline_rolling_red";
pub const OK_REASON_BASELINE_KNOWN_FAILURE: &str = "baseline_known_failure";
pub const BASELINE_ONLY_OK_REASONS: [&str; 5] = [
    OK_REASON_BASELINE_REDS_ONLY,
    OK_REASON_BASELINE_CONFIRMED_WITHOUT_SNAPSHOT,
    OK_REASON_BASELINE_FIXED_AFTER_BASE,
    OK_REASON_BASELINE_ROLLING_RED,
    OK_REASON_BASELINE_KNOWN_FAILURE,
];

/// The phase of a package entry that ran no test although its crate changed.
pub const ZERO_TESTS_PHASE: &str = "changed_package_zero_tests";

/// The `packages` phase of a compile-only dependent the run left to the gate (#6837).
pub const GATE_COMPILE_PHASE: &str = "compile_deferred_to_gate";

// #6642: a dependency-only lane whose test phase the run budget cut with no test failed.
pub const DEPENDENCY_TAIL_CUT_PHASE: &str = "dependency_tail_cut";

#[must_use]
pub fn dependency_tail_cut(receipt: &Value, entry: &Value) -> bool {
    entry.get("status").and_then(Value::as_str) == Some("incomplete")
        && entry.get("phase").and_then(Value::as_str) == Some(DEPENDENCY_TAIL_CUT_PHASE)
        && receipt
            .get(GATE_COMPILE_PHASE)
            .and_then(|block| block.get("dependency_tail_cut"))
            .and_then(Value::as_array)
            .is_some_and(|named| {
                entry
                    .get("package")
                    .is_some_and(|name| named.contains(name))
            })
}

/// The status of a residual entry the lander, not this run, accepts.
pub const DEFERRED_STATUS: &str = "deferred_to_lander";

pub fn lane_entry_deferred(entry: &Value) -> bool {
    entry["status"] == DEFERRED_STATUS
        && (entry["lane"] == "residual"
            || (entry["lane"] == "desktop"
                && entry["reason_code"] == "macos_unsupported"
                && entry["browser_obligation"] == "outstanding"
                && entry["platform"] == "macos"))
}

/// Most inputs the `base_behind_rolling` block names.
pub const BASE_BEHIND_INPUT_LIMIT: usize = 32;

/// Whether `receipt` is the red [`FAILURE_CLASS_BASE_BEHIND_ROLLING`] run, held to
/// what the runner proves before it types one (#1005, #1010): it is the receipt the
/// runner's own verdict would call green once its `changed_package_zero_tests`
/// entries are waived. So `ok` is false, not a dry run, source verified, no test
/// failure, no unmatched filter, every package entry `passed`, a gate-covered
/// `not run`, or a named zero-tests failure (the block's `packages` exactly those),
/// every residual, python and desktop entry `passed` or deferred, the warning gate
/// `ok`, `not_measured` or `not_applicable`, every execution entry satisfied (or
/// the zero-tests failure), every REQUIRED static guard present and `ok`, and a
/// block that names the `rolling` commit, its `base` and inputs the receipt's own
/// `changed_package_inputs` record for those packages.
#[must_use]
pub fn base_behind_rolling(receipt: &Value) -> bool {
    let Some(block) = receipt.get("base_behind_rolling") else {
        return false;
    };
    let any = |key: &str| {
        receipt
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
    };
    let flag = |key: &str| receipt.get(key).and_then(Value::as_bool);
    let Some(failed) = zero_test_packages(receipt) else {
        return false;
    };
    flag("ok") == Some(false)
        && flag("dry_run") == Some(false)
        && flag("source_verified") == Some(true)
        && !any("failures")
        && !any("new_failures")
        && names_commit(block, "rolling")
        && names_commit(block, "base")
        && !failed.is_empty()
        && block_packages(block).is_some_and(|named| named == failed)
        && inputs_tied_to_receipt(receipt, block)
        && unmatched_filters_empty(receipt)
        && warning_gate_ok(receipt)
        && execution_ok(receipt)
        && guards_and_lanes_green(receipt)
}

fn names_commit(block: &Value, key: &str) -> bool {
    block
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|commit| !commit.is_empty())
}

/// The packages of the receipt's `changed_package_zero_tests` failures, or `None`
/// when any package entry is neither that, `passed`, nor a gate-covered `not run`
/// (the runner's `verdict` conjunct for `packages`): a `timed_out`, `incomplete`
/// or other red entry is never skipped.
fn zero_test_packages(receipt: &Value) -> Option<std::collections::BTreeSet<&str>> {
    let gate_covers_rest = receipt.get("gate_covers_rest").and_then(Value::as_bool) == Some(true);
    let mut packages = std::collections::BTreeSet::new();
    for entry in receipt.get("packages")?.as_array()? {
        let status = entry.get("status").and_then(Value::as_str);
        let phase = entry.get("phase").and_then(Value::as_str);
        if status == Some("passed") {
            continue;
        }
        if status == Some("failed") && phase == Some(ZERO_TESTS_PHASE) {
            packages.insert(entry.get("package")?.as_str()?);
            continue;
        }
        if gate_covers_rest && status == Some("not run") && gate_left_it(receipt, entry, phase) {
            continue;
        }
        if gate_covers_rest && dependency_tail_cut(receipt, entry) {
            continue;
        }
        return None;
    }
    Some(packages)
}

/// A `not run` entry the merge-queue gate covers: a time box that expired, or a
/// compile-only dependent the receipt's own `compile_deferred_to_gate` block names.
fn gate_left_it(receipt: &Value, entry: &Value, phase: Option<&str>) -> bool {
    if phase == Some("time_box_expired") {
        return true;
    }
    phase == Some(GATE_COMPILE_PHASE)
        && receipt
            .get(GATE_COMPILE_PHASE)
            .and_then(|block| block.get("packages"))
            .and_then(Value::as_array)
            .is_some_and(|named| {
                entry
                    .get("package")
                    .is_some_and(|name| named.contains(name))
            })
}

/// The block's `packages` as a set of names, or `None` when it is not a list of names.
fn block_packages(block: &Value) -> Option<std::collections::BTreeSet<&str>> {
    block
        .get("packages")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect()
}

/// The block's `inputs` are the receipt's own `changed_package_inputs` of the
/// block's packages, as the runner writes them: deduplicated and cut at
/// [`BASE_BEHIND_INPUT_LIMIT`], with `inputs_total` the uncut count.
fn inputs_tied_to_receipt(receipt: &Value, block: &Value) -> bool {
    let (Some(packages), Some(named)) = (
        block_packages(block),
        block.get("inputs").and_then(Value::as_array),
    ) else {
        return false;
    };
    let mut recorded = std::collections::BTreeSet::new();
    for package in packages {
        let Some(paths) = receipt
            .get("changed_package_inputs")
            .and_then(|inputs| inputs.get(package))
            .and_then(Value::as_array)
            .filter(|paths| !paths.is_empty())
        else {
            return false;
        };
        recorded.extend(paths.iter().filter_map(Value::as_str));
    }
    let Some(named): Option<std::collections::BTreeSet<&str>> =
        named.iter().map(Value::as_str).collect()
    else {
        return false;
    };
    let total_agrees = block
        .get("inputs_total")
        .is_none_or(|total| total.as_u64() == Some(recorded.len() as u64));
    !named.is_empty()
        && named.is_subset(&recorded)
        && named.len() == recorded.len().min(BASE_BEHIND_INPUT_LIMIT)
        && total_agrees
}

/// No selected filter went unmatched (an absent list is the runner's red too).
fn unmatched_filters_empty(receipt: &Value) -> bool {
    receipt
        .get("unmatched_filters")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
}

#[must_use]
pub fn warning_gate_passes(status: &str) -> bool {
    matches!(status, "ok" | "not_measured" | "not_applicable")
}

fn warning_gate_ok(receipt: &Value) -> bool {
    receipt
        .get("warnings")
        .and_then(|gate| gate.get("status"))
        .and_then(Value::as_str)
        .is_some_and(warning_gate_passes)
}

/// Every execution entry is satisfied, unverified or platform-untestable; the
/// zero-tests failure the class waives is the only red one.
fn execution_ok(receipt: &Value) -> bool {
    let Some(entries) = receipt.get("test_execution") else {
        return true;
    };
    let Some(entries) = entries.as_array() else {
        return entries.is_null();
    };
    entries.iter().all(|entry| {
        let status = entry.get("status").and_then(Value::as_str);
        let reason = entry.get("reason").and_then(Value::as_str);
        matches!(
            status,
            Some("satisfied" | "unverified" | "platform_untestable")
        ) || (status == Some("failed") && reason == Some(ZERO_TESTS_PHASE))
    })
}

/// Every REQUIRED static guard is recorded `ok` (and every other recorded guard
/// too), and every residual, python and desktop entry `passed` or deferred. The
/// residual and desktop lists are always written; a run without them is no proof.
fn guards_and_lanes_green(receipt: &Value) -> bool {
    let guards = receipt
        .get("static_guards")
        .and_then(Value::as_object)
        .is_some_and(|guards| {
            crate::static_guards::REQUIRED.iter().all(|name| {
                guards
                    .get(*name)
                    .is_some_and(|guard| guard["status"] == "ok")
            }) && guards.values().all(|guard| guard["status"] == "ok")
        });
    let lane_ok = |entry: &Value| entry["status"] == "passed" || lane_entry_deferred(entry);
    let lanes = [("residual", true), ("python", false), ("desktop", true)]
        .iter()
        .all(
            |(key, required)| match receipt.get(*key).and_then(Value::as_array) {
                Some(entries) => entries.iter().all(lane_ok),
                None => !required,
            },
        );
    guards && lanes
}

/// Whether `receipt` is a red run in which nothing compiled or ran: `ok` false and
/// no package, failure, residual, python or desktop evidence. A dry run still counts.
#[must_use]
pub fn pre_compile_refused(receipt: &Value) -> bool {
    let empty = |key: &str| match receipt.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    };
    receipt.get("ok").and_then(Value::as_bool) == Some(false)
        && empty("packages")
        && ["failures", "residual", "python", "desktop"]
            .iter()
            .all(|key| empty(key))
}

/// Whether `receipt` is red only because a static guard failed: `ok` false, at
/// least one static guard not `ok`, and no package, failure, test or lane
/// evidence. Any compile or test failure, and any run that got past the guards,
/// is not static-guard-only.
#[must_use]
pub fn static_guard_only(receipt: &Value) -> bool {
    let empty = |key: &str| match receipt.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    };
    receipt.get("ok").and_then(Value::as_bool) == Some(false)
        && receipt.get("dry_run").and_then(Value::as_bool) != Some(true)
        && receipt
            .get("packages")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && ["failures", "residual", "python", "desktop"]
            .iter()
            .all(|key| empty(key))
        && receipt
            .get("static_guards")
            .and_then(Value::as_object)
            .is_some_and(|guards| guards.values().any(|g| g["status"] != "ok"))
}

/// The runner-written contract fields of `receipt`, in a canonical form.
///
/// List entries keep only their contract keys; failure lists, package lists and
/// conflict paths are sorted; the warning gate keeps only its `status`; an
/// absent failure list reads as what consumers read it as ([`absent_as`]). Two
/// runners given the same inputs must produce equal projections; fields outside
/// the table are left out.
#[must_use]
pub fn consumer_projection(receipt: &Value) -> Value {
    let Some(object) = receipt.as_object() else {
        return Value::Object(Map::new());
    };
    Value::Object(sorted_map(
        FIELDS
            .iter()
            .filter(|field| field.writer == Writer::Runner)
            .filter_map(|field| {
                let value = object
                    .get(field.key)
                    .cloned()
                    .or_else(|| absent_as(field.key))?;
                Some((field.key.to_owned(), canonical(field.kind, &value)))
            })
            .collect(),
    ))
}

/// The value a consumer decides on when a field is absent (#3651): the
/// failing-test list flattens an absent `failures`, the landing assessment
/// defaults an absent `baseline_reds` to empty and an absent `gate_covers_rest`
/// to false, and an absent `new_failures` reads like `null`, "no comparison
/// ran". A dry run of the Python runner omits them where the Rust runner prints
/// the empty value; neither changes a decision.
fn absent_as(key: &str) -> Option<Value> {
    match key {
        "failures" | "baseline_reds" => Some(Value::Array(Vec::new())),
        "new_failures" => Some(Value::Null),
        "gate_covers_rest" => Some(Value::Bool(false)),
        _ => None,
    }
}

/// A map built in key order, so it serializes the same whether or not another
/// crate of the build turns on `serde_json`'s `preserve_order`.
fn sorted_map(mut entries: Vec<(String, Value)>) -> Map<String, Value> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.into_iter().collect()
}

fn keep(value: &Value, keys: &[&str]) -> Value {
    value.as_object().map_or_else(
        || value.clone(),
        |entry| {
            Value::Object(sorted_map(
                keys.iter()
                    .filter_map(|key| Some(((*key).to_owned(), entry.get(*key)?.clone())))
                    .collect(),
            ))
        },
    )
}

fn sorted(mut items: Vec<Value>) -> Value {
    items.sort_by(order);
    Value::Array(items)
}

/// A total order over JSON values that only needs to be deterministic.
fn order(a: &Value, b: &Value) -> Ordering {
    a.to_string().cmp(&b.to_string())
}

fn canonical(kind: Kind, value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return match (kind, value) {
            (Kind::WarningGate, Value::Object(_)) => keep(value, &["status"]),
            _ => value.clone(),
        };
    };
    match kind {
        Kind::FailureList => sorted(items.iter().map(|item| keep(item, FAILURE_KEYS)).collect()),
        Kind::PackageList => sorted(items.iter().map(|item| keep(item, PACKAGE_KEYS)).collect()),
        Kind::LaneList => sorted(items.iter().map(|item| keep(item, LANE_KEYS)).collect()),
        Kind::TextList => sorted(items.clone()),
        _ => value.clone(),
    }
}

/// One field on which two receipts disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub field: &'static str,
    /// The field in the reference receipt (`None`: absent).
    pub expected: Option<Value>,
    /// The field in the receipt under test (`None`: absent).
    pub actual: Option<Value>,
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |value: &Option<Value>| {
            value
                .as_ref()
                .map_or_else(|| "absent".to_owned(), Value::to_string)
        };
        write!(
            f,
            "{}: expected {}, found {}",
            self.field,
            show(&self.expected),
            show(&self.actual)
        )
    }
}

/// The contract fields on which `actual` differs from `expected`, in table
/// order, compared through [`consumer_projection`]. `derive_failure` is compared
/// by presence: its one reader (topology `unfinished`) acts on whether it is there
/// and only shows the text, which each runner words for its own cause (#3651).
#[must_use]
pub fn compare(expected: &Value, actual: &Value) -> Vec<Difference> {
    let (expected, actual) = (consumer_projection(expected), consumer_projection(actual));
    FIELDS
        .iter()
        .filter_map(|field| {
            let (left, right) = (expected.get(field.key), actual.get(field.key));
            let differs = if field.key == "derive_failure" {
                left.is_some() != right.is_some()
            } else {
                left != right
            };
            differs.then(|| Difference {
                field: field.key,
                expected: left.cloned(),
                actual: right.cloned(),
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn green() -> Value {
        json!({
            "schema": 1, "ok": true, "exit_code": 0, "head": "a".repeat(40),
            "base": "origin/rolling", "dry_run": false,
            "packages": [{"package": "rsid", "status": "passed", "completed": 3}],
            "failures": [], "new_failures": null, "baseline_reds": [],
            "plan": "precise", "merges_cleanly_onto_rolling": true, "conflict_paths": [],
            "warnings": {"status": "ok", "packages": {}}, "tool": {"source": "rolling"}
        })
    }

    fn problems(receipt: &Value, origin: Origin) -> Vec<String> {
        check(receipt, origin)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_complete_green_receipt_conforms_from_the_runner_and_as_stored() {
        assert_eq!(problems(&green(), Origin::Runner), Vec::<String>::new());
        let mut stored = green();
        stored["job_timeout_minutes"] = json!(60);
        stored["queue_wait_sec"] = json!(12);
        assert_eq!(problems(&stored, Origin::Stored), Vec::<String>::new());
    }

    #[test]
    fn the_staged_runner_receipt_without_a_head_conforms() {
        // The shape the #423 staged runner prints: head and base unknown, red.
        let staged = json!({
            "schema": 1, "ok": false, "exit_code": 2, "dry_run": true, "head": null,
            "base": null, "packages": [], "failure_class": "runner_unavailable",
            "new_failures": null, "staged": true
        });
        assert_eq!(problems(&staged, Origin::Runner), Vec::<String>::new());
    }

    #[test]
    fn missing_required_fields_and_wrong_shapes_are_named_by_path() {
        let mut receipt = green();
        let object = receipt.as_object_mut().unwrap();
        object.remove("head");
        object.insert("ok".into(), json!("yes"));
        object.insert("selected_tests".into(), json!(-1));
        object.insert("conflict_paths".into(), json!(["a.rs", 7]));
        object.insert(
            "packages".into(),
            json!([{"package": "rsid", "completed": "3"}, "rsi"]),
        );
        object.insert("new_failures".into(), json!([{"test": 5}]));
        object.insert("warnings".into(), json!({"status": false}));
        assert_eq!(
            problems(&receipt, Origin::Runner),
            [
                "ok: expected a bool, found a string",
                "head: missing",
                "packages[0].completed: expected a non-negative integer, found a string",
                "packages[0].status: missing",
                "packages[1]: expected an object, found a string",
                "new_failures[0].test: expected a string, found an integer",
                "selected_tests: expected a non-negative integer, found an integer",
                "conflict_paths[1]: expected a string, found an integer",
                "warnings.status: expected a string, found a bool",
            ]
        );
    }

    #[test]
    fn a_runner_line_never_carries_daemon_stamps_or_another_schema() {
        let mut receipt = green();
        receipt["queue_wait_sec"] = json!(5);
        receipt["partial"] = json!(true);
        receipt["schema"] = json!(2);
        assert_eq!(
            problems(&receipt, Origin::Runner),
            [
                "partial: the daemon writes this field after the run; a runner never prints it",
                "queue_wait_sec: the daemon writes this field after the run; a runner never prints it",
                "schema: schema 2; this contract is schema 1",
            ]
        );
    }

    #[test]
    fn a_green_verdict_with_new_failures_or_interrupted_infrastructure_contradicts_itself() {
        let mut receipt = green();
        receipt["new_failures"] =
            json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a::b"}]);
        receipt["failure_class"] = json!("infrastructure_interrupted");
        assert_eq!(
            problems(&receipt, Origin::Runner),
            [
                "ok: true while new_failures names failures",
                "ok: true with failure_class infrastructure_interrupted",
            ]
        );
        assert_eq!(
            problems(&json!([1]), Origin::Stored),
            ["$: expected an object, found an array"]
        );
    }

    #[test]
    fn a_green_receipt_that_no_longer_merges_is_merge_drift_954() {
        let mut receipt = green();
        receipt["merges_cleanly_onto_rolling"] = json!(false);
        receipt["conflict_paths"] = json!(["crates/rsid-jobs/src/lib.rs"]);
        receipt["failure_class"] = json!(FAILURE_CLASS_MERGE_DRIFT);
        assert!(merge_drift(&receipt));
        assert!(problems(&receipt, Origin::Stored).is_empty());
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn merge_drift_needs_a_green_verdict_a_conflict_and_no_new_failure_954() {
        let drifted = |edit: &dyn Fn(&mut Value)| {
            let mut receipt = green();
            receipt["merges_cleanly_onto_rolling"] = json!(false);
            edit(&mut receipt);
            receipt
        };
        let cases = [
            ("red", drifted(&|r| r["ok"] = json!(false))),
            (
                "new failure",
                drifted(&|r| {
                    r["new_failures"] =
                        json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a::b"}]);
                }),
            ),
            ("clean merge", green()),
            ("unknown merge", {
                let mut r = green();
                r["merges_cleanly_onto_rolling"] = Value::Null;
                r
            }),
        ];
        for (name, mut receipt) in cases {
            assert!(!merge_drift(&receipt), "{name}");
            receipt["failure_class"] = json!(FAILURE_CLASS_MERGE_DRIFT);
            assert!(
                problems(&receipt, Origin::Stored)
                    .iter()
                    .any(|p| p.starts_with("failure_class: merge_drift")),
                "{name}: {:?}",
                problems(&receipt, Origin::Stored)
            );
        }
    }

    fn behind() -> Value {
        let mut receipt = green();
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["new_failures"] = json!([]);
        receipt["failure_class"] = json!(FAILURE_CLASS_BASE_BEHIND_ROLLING);
        receipt["packages"] = json!([
            {"package": "rsid", "status": "failed", "phase": "changed_package_zero_tests"},
            {"package": "other", "status": "passed", "completed": 3}
        ]);
        receipt["static_guards"] = json!(
            crate::static_guards::REQUIRED
                .iter()
                .map(|name| ((*name).to_owned(), json!({"status": "ok"})))
                .collect::<Map<String, Value>>()
        );
        receipt["residual"] = json!([{"status": "passed"}]);
        receipt["desktop"] = json!([]);
        receipt["python"] = json!([{"status": "passed", "runner": "unittest"}]);
        receipt["unmatched_filters"] = json!([]);
        receipt["source_verified"] = json!(true);
        receipt["test_execution"] = json!([
            {"package": "rsid", "status": "failed", "reason": "changed_package_zero_tests"},
            {"package": "other", "status": "satisfied"}
        ]);
        receipt["changed_package_inputs"] = json!({"rsid": ["crates/rsid/src/lib.rs"]});
        receipt["base_behind_rolling"] = json!({
            "rolling": "b".repeat(40), "base": "c".repeat(40),
            "packages": ["rsid"], "inputs": ["crates/rsid/src/lib.rs"], "inputs_total": 1
        });
        receipt
    }

    #[test]
    fn desktop_deferral_parity_requires_every_typed_field_1454() {
        let mut receipt = behind();
        let mut entry = json!({"lane":"desktop", "status":DEFERRED_STATUS, "reason_code":"macos_unsupported", "browser_obligation":"outstanding", "platform":"macos"});
        receipt["desktop"] = json!([entry.clone()]);
        assert!(guards_and_lanes_green(&receipt));
        for (key, value) in [
            ("status", "runner_unavailable"),
            ("reason_code", "node_missing"),
            ("browser_obligation", "satisfied"),
            ("platform", "linux"),
        ] {
            let original = entry[key].clone();
            entry[key] = json!(value);
            receipt["desktop"] = json!([entry.clone()]);
            assert!(!guards_and_lanes_green(&receipt), "{key}");
            entry[key] = original;
        }
    }

    #[test]
    fn a_zero_tests_red_on_inputs_rolling_holds_is_base_behind_rolling_1000() {
        let receipt = behind();
        assert!(base_behind_rolling(&receipt));
        assert!(problems(&receipt, Origin::Stored).is_empty());
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn base_behind_rolling_accepts_what_the_runner_calls_green_when_waived_1010() {
        let mut receipt = behind();
        receipt["gate_covers_rest"] = json!(true);
        receipt["packages"][1] =
            json!({"package": "other", "status": "not run", "phase": "time_box_expired"});
        receipt["packages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"package": "dep", "status": "not run", "phase": GATE_COMPILE_PHASE}));
        receipt[GATE_COMPILE_PHASE] = json!({"packages": ["dep"]});
        receipt["residual"] =
            json!([{"status": DEFERRED_STATUS, "lane": "residual"}, {"status": "passed"}]);
        receipt["warnings"] = json!({"status": "not_measured", "packages": {}});
        receipt["test_execution"][1] = json!({"package": "other", "status": "unverified"});
        assert!(base_behind_rolling(&receipt));
        assert!(problems(&receipt, Origin::Stored).is_empty());
    }

    #[test]
    fn a_dependency_tail_cut_is_gate_covered_only_when_the_receipt_names_it_6642() {
        let mut receipt = behind();
        receipt["gate_covers_rest"] = json!(true);
        receipt["packages"][1] =
            json!({"package": "other", "status": "incomplete", "phase": DEPENDENCY_TAIL_CUT_PHASE});
        receipt["test_execution"][1] = json!({"package": "other", "status": "satisfied"});
        assert!(!base_behind_rolling(&receipt), "unnamed");
        receipt[GATE_COMPILE_PHASE] =
            json!({"packages": ["other"], "dependency_tail_cut": ["other"]});
        assert!(base_behind_rolling(&receipt), "named");
        assert!(dependency_tail_cut(&receipt, &receipt["packages"][1]));
        let mut other_phase = receipt.clone();
        other_phase["packages"][1]["phase"] = json!("timed_out");
        assert!(
            !base_behind_rolling(&other_phase),
            "another incomplete phase"
        );
        assert!(!dependency_tail_cut(
            &other_phase,
            &other_phase["packages"][1]
        ));
        let mut covered = receipt.clone();
        covered["gate_covers_rest"] = json!(false);
        assert!(
            !base_behind_rolling(&covered),
            "gate does not cover the rest"
        );
    }

    #[test]
    fn base_behind_rolling_is_held_to_the_runners_proof_1000_1005() {
        let cases: [(&str, Box<dyn Fn(&mut Value)>); 33] = [
            ("green", Box::new(|r| r["ok"] = json!(true))),
            ("dry run", Box::new(|r| r["dry_run"] = json!(true))),
            (
                "a package that did not build",
                Box::new(|r| {
                    r["packages"][1] =
                        json!({"package": "other", "status": "failed", "phase": "build_failed"});
                }),
            ),
            (
                "a failed package the block does not name",
                Box::new(|r| {
                    r["packages"][1] = json!({
                        "package": "other", "status": "failed",
                        "phase": "changed_package_zero_tests"
                    });
                }),
            ),
            (
                "a named package that did not fail",
                Box::new(|r| r["packages"][0]["status"] = json!("passed")),
            ),
            (
                "a red guard",
                Box::new(|r| r["static_guards"]["whitespace"] = json!({"status": "fail"})),
            ),
            (
                "a red lane",
                Box::new(|r| r["residual"] = json!([{"status": "failed"}])),
            ),
            (
                "no rolling commit",
                Box::new(|r| {
                    r["base_behind_rolling"]
                        .as_object_mut()
                        .unwrap()
                        .remove("rolling");
                }),
            ),
            (
                "an unnamed package",
                Box::new(|r| r["base_behind_rolling"]["packages"] = json!([])),
            ),
            (
                "new failure",
                Box::new(|r| {
                    r["new_failures"] =
                        json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a::b"}]);
                }),
            ),
            (
                "failure",
                Box::new(|r| {
                    r["failures"] =
                        json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a::b"}]);
                }),
            ),
            (
                "no inputs",
                Box::new(|r| r["base_behind_rolling"]["inputs"] = json!([])),
            ),
            (
                "no block",
                Box::new(|r| {
                    r.as_object_mut().unwrap().remove("base_behind_rolling");
                }),
            ),
            (
                "a timed out package",
                Box::new(|r| {
                    r["packages"][1] =
                        json!({"package": "other", "status": "timed_out", "phase": "test_run"});
                }),
            ),
            (
                "an incomplete package",
                Box::new(|r| {
                    r["packages"][1] =
                        json!({"package": "other", "status": "incomplete", "phase": "listed"});
                }),
            ),
            (
                "a not run package without gate cover",
                Box::new(|r| {
                    r["packages"][1] = json!({
                        "package": "other", "status": "not run", "phase": "time_box_expired"
                    });
                }),
            ),
            (
                "a not run compile-only package the receipt does not name",
                Box::new(|r| {
                    r["gate_covers_rest"] = json!(true);
                    r["packages"][1] = json!({
                        "package": "other", "status": "not run",
                        "phase": GATE_COMPILE_PHASE
                    });
                }),
            ),
            (
                "a timed out residual lane",
                Box::new(|r| r["residual"] = json!([{"status": "timed_out"}])),
            ),
            (
                "an unavailable python lane",
                Box::new(|r| r["python"] = json!([{"status": "unavailable"}])),
            ),
            (
                "an incomplete desktop lane",
                Box::new(|r| r["desktop"] = json!([{"status": "incomplete"}])),
            ),
            (
                "no residual list",
                Box::new(|r| {
                    r.as_object_mut().unwrap().remove("residual");
                }),
            ),
            (
                "a failed warning gate",
                Box::new(|r| r["warnings"] = json!({"status": "failed", "packages": {}})),
            ),
            (
                "an unmatched filter",
                Box::new(|r| r["unmatched_filters"] = json!(["rsid::missing"])),
            ),
            (
                "no unmatched filter list",
                Box::new(|r| {
                    r.as_object_mut().unwrap().remove("unmatched_filters");
                }),
            ),
            (
                "an execution failure that is not zero tests",
                Box::new(|r| {
                    r["test_execution"][1] =
                        json!({"package": "other", "status": "failed", "reason": "no_inventory"});
                }),
            ),
            (
                "an unverified source",
                Box::new(|r| r["source_verified"] = json!(false)),
            ),
            (
                "no source verification",
                Box::new(|r| {
                    r.as_object_mut().unwrap().remove("source_verified");
                }),
            ),
            (
                "a missing required guard",
                Box::new(|r| {
                    let name = crate::static_guards::REQUIRED[0];
                    r["static_guards"].as_object_mut().unwrap().remove(name);
                }),
            ),
            (
                "no static guards",
                Box::new(|r| {
                    r.as_object_mut().unwrap().remove("static_guards");
                }),
            ),
            (
                "no base",
                Box::new(|r| {
                    r["base_behind_rolling"]
                        .as_object_mut()
                        .unwrap()
                        .remove("base");
                }),
            ),
            (
                "an input the receipt does not record",
                Box::new(|r| {
                    r["base_behind_rolling"]["inputs"] = json!(["crates/rsid/src/other.rs"]);
                }),
            ),
            (
                "a block package with no recorded inputs",
                Box::new(|r| {
                    r["changed_package_inputs"] = json!({});
                }),
            ),
            (
                "an input total the receipt does not record",
                Box::new(|r| r["base_behind_rolling"]["inputs_total"] = json!(2)),
            ),
        ];
        for (name, edit) in cases {
            let mut receipt = behind();
            edit(&mut receipt);
            assert!(!base_behind_rolling(&receipt), "{name}");
            assert!(
                problems(&receipt, Origin::Stored)
                    .iter()
                    .any(|p| p.starts_with("failure_class: base_behind_rolling")),
                "{name}: {:?}",
                problems(&receipt, Origin::Stored)
            );
        }
    }

    #[test]
    fn a_green_verdict_with_a_browser_infrastructure_red_contradicts_itself_4762() {
        let mut receipt = green();
        receipt["failure_class"] = json!(FAILURE_CLASS_BROWSER_INFRASTRUCTURE);
        assert_eq!(
            problems(&receipt, Origin::Runner),
            ["ok: true with failure_class infrastructure_browser"]
        );
        receipt["ok"] = json!(false);
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn a_green_verdict_with_a_network_red_contradicts_itself_8859() {
        let mut receipt = green();
        receipt["failure_class"] = json!(FAILURE_CLASS_NETWORK_INFRASTRUCTURE);
        assert_eq!(
            problems(&receipt, Origin::Runner),
            ["ok: true with failure_class infrastructure_network"]
        );
        receipt["ok"] = json!(false);
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn a_green_verdict_with_a_midrun_admission_timeout_contradicts_itself_6661() {
        let mut receipt = green();
        receipt["failure_class"] = json!(FAILURE_CLASS_MIDRUN_ADMISSION_TIMEOUT);
        assert_eq!(
            problems(&receipt, Origin::Runner),
            ["ok: true with failure_class infrastructure_midrun_admission_timeout"]
        );
        receipt["ok"] = json!(false);
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn a_green_verdict_with_an_exhausted_budget_contradicts_itself_754() {
        let mut receipt = green();
        receipt["failure_class"] = json!(FAILURE_CLASS_BUDGET_EXHAUSTED);
        assert_eq!(
            problems(&receipt, Origin::Runner),
            ["ok: true with failure_class infrastructure_budget_exhausted"]
        );
        receipt["ok"] = json!(false);
        assert!(problems(&receipt, Origin::Runner).is_empty());
    }

    #[test]
    fn the_projection_keeps_contract_fields_in_canonical_order_only() {
        let mut receipt = green();
        receipt["failures"] = json!([
            {"package": "rsid", "kind": "lib", "target": "", "test": "z", "log": "x"},
            {"package": "rsi", "kind": "lib", "target": "", "test": "a"}
        ]);
        receipt["queue_wait_sec"] = json!(9);
        let projection = consumer_projection(&receipt);
        assert_eq!(
            projection["failures"],
            json!([
                {"package": "rsi", "kind": "lib", "target": "", "test": "a"},
                {"package": "rsid", "kind": "lib", "target": "", "test": "z"}
            ])
        );
        assert_eq!(projection["warnings"], json!({"status": "ok"}));
        let keys: Vec<&str> = projection
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected: Vec<&str> = FIELDS
            .iter()
            .filter(|field| field.writer == Writer::Runner)
            .map(|field| field.key)
            .filter(|key| receipt.get(*key).is_some() || absent_as(key).is_some())
            .collect();
        let mut expected_sorted = expected.clone();
        expected_sorted.sort_unstable();
        assert_eq!(keys, expected_sorted);
        assert_eq!(check(&projection, Origin::Runner), Vec::new());
    }

    /// #3651: the Python dry run omits the failure lists, the Rust one prints them
    /// empty; consumers read both alike, so the runners agree.
    #[test]
    fn absent_failure_lists_compare_equal_to_the_empty_ones_consumers_read() {
        let mut python = green();
        for key in [
            "failures",
            "new_failures",
            "baseline_reds",
            "gate_covers_rest",
        ] {
            python.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(compare(&python, &green()), Vec::new());
        let mut precise = green();
        precise["gate_covers_rest"] = json!(false);
        assert_eq!(compare(&python, &precise), Vec::new());
        let mut red = green();
        red["baseline_reds"] =
            json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a"}]);
        let differences: Vec<&str> = compare(&python, &red).iter().map(|d| d.field).collect();
        assert_eq!(differences, ["baseline_reds"]);
    }

    /// #3651: each runner words its derive failure for its own cause; the reader acts
    /// on presence only.
    #[test]
    fn derive_failures_compare_by_presence_not_by_wording() {
        let mut python = green();
        python["derive_failure"] = json!(["check-touched-shards exited 1"]);
        let mut rust = green();
        rust["derive_failure"] = json!(["source ref \"x\" did not resolve"]);
        assert_eq!(compare(&python, &rust), Vec::new());
        let fields: Vec<&str> = compare(&python, &green()).iter().map(|d| d.field).collect();
        assert_eq!(fields, ["derive_failure"]);
    }

    #[test]
    fn compare_names_each_disagreeing_field_and_ignores_diagnostics_and_order() {
        let python = green();
        let mut rust = green();
        rust["tool"] = json!({"source": "rust"});
        rust["log_dir"] = json!("/tmp/elsewhere");
        assert_eq!(compare(&python, &rust), Vec::new());
        rust["packages"] = json!([{"package": "rsid", "status": "passed", "completed": 2}]);
        rust.as_object_mut().unwrap().remove("plan");
        let differences: Vec<String> = compare(&python, &rust)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            differences,
            [
                "packages: expected [{\"completed\":3,\"package\":\"rsid\",\"status\":\"passed\"}], found [{\"completed\":2,\"package\":\"rsid\",\"status\":\"passed\"}]",
                "plan: expected \"precise\", found absent",
            ]
        );
    }

    #[test]
    fn every_field_is_listed_once_and_daemon_fields_are_never_required() {
        for (index, field) in FIELDS.iter().enumerate() {
            assert_eq!(
                FIELDS.iter().position(|other| other.key == field.key),
                Some(index),
                "{} is listed twice",
                field.key
            );
            if field.writer == Writer::Daemon {
                assert!(
                    !field.required,
                    "{} is daemon-owned and required",
                    field.key
                );
            }
        }
        assert_eq!(
            field_named("new_failures").map(|field| field.nullable),
            Some(true)
        );
    }

    fn guard_red() -> Value {
        json!({
            "schema": 1, "ok": false, "exit_code": 1, "dry_run": false, "packages": [],
            "failures": [], "new_failures": null, "failure_class": "static_guard_only",
            "static_guards": {"whitespace": {"status": "fail"}, "crate_size": {"status": "ok"}},
        })
    }

    #[test]
    fn a_red_receipt_with_only_a_static_guard_failure_is_static_guard_only() {
        let receipt = guard_red();
        assert!(static_guard_only(&receipt));
        let found = problems(&receipt, Origin::Stored);
        assert!(
            !found.iter().any(|p| p.starts_with("failure_class")),
            "{found:?}"
        );
    }

    #[test]
    fn a_red_receipt_with_no_package_evidence_is_pre_compile_refused_and_anything_else_is_not() {
        let refused = json!({
            "schema": 1, "ok": false, "exit_code": 2, "dry_run": false, "packages": [],
            "failures": [], "new_failures": null, "failure_class": "pre_compile_refused",
        });
        assert!(pre_compile_refused(&refused));
        let found = problems(&refused, Origin::Stored);
        assert!(
            !found.iter().any(|p| p.starts_with("failure_class")),
            "{found:?}"
        );
        let compiled = json!([{"package": "rsid", "status": "failed", "phase": "build_failed"}]);
        for (name, key, value) in [
            ("a compile failure", "packages", compiled),
            ("a green flag", "ok", json!(true)),
            ("a named failure", "failures", json!([{"test": "a::b"}])),
        ] {
            let mut receipt = refused.clone();
            receipt[key] = value;
            assert!(!pre_compile_refused(&receipt), "{name}");
            let found = problems(&receipt, Origin::Stored);
            assert!(
                found.iter().any(|p| p.starts_with("failure_class")),
                "{name}: {found:?}"
            );
        }
    }

    #[test]
    fn a_compile_failure_a_test_failure_or_a_mixed_run_is_never_static_guard_only() {
        let compile = json!([{"package": "rsid", "status": "failed", "phase": "build_failed"}]);
        let test = json!([{"package": "rsid", "status": "failed", "phase": "test_failed"}]);
        let named = json!([{"package": "rsid", "kind": "lib", "target": "", "test": "a::b"}]);
        let cases: [(&str, &str, Value); 6] = [
            ("compile failure", "packages", compile.clone()),
            ("test failure", "packages", test),
            ("failures named", "failures", named),
            ("mixed with a compile failure", "packages", compile),
            (
                "residual lane ran",
                "residual",
                json!([{"status": "failed"}]),
            ),
            ("green flag", "ok", json!(true)),
        ];
        for (name, key, value) in cases {
            let mut receipt = guard_red();
            receipt[key] = value;
            assert!(!static_guard_only(&receipt), "{name}");
            let found = problems(&receipt, Origin::Stored);
            assert!(
                found.iter().any(|p| p.starts_with("failure_class")),
                "{name}: {found:?}"
            );
        }
        // No red guard at all, or a dry run: nothing makes it a guard red.
        let mut clean = guard_red();
        clean["static_guards"] = json!({"whitespace": {"status": "ok"}});
        assert!(!static_guard_only(&clean));
        let mut dry = guard_red();
        dry["dry_run"] = json!(true);
        assert!(!static_guard_only(&dry));
    }

    /// Hub #7123 review: a rerun takes a finished set only from a run that
    /// stopped inside the package loop on a source it still vouches for.
    #[test]
    fn only_a_run_that_stopped_in_the_loop_on_a_vouched_source_is_resumable_from() {
        let cut = json!({"ok": false, "failure_class": "infrastructure_budget_exhausted",
                         "packages": []});
        assert!(stopped_in_the_loop(&cut));
        assert!(stopped_in_the_loop(&json!({"ok": false})));
        for edit in [
            ("warnings", json!({"status": "new_warnings"})),
            ("source_dirtied", json!({"paths": ["stray.log"]})),
            ("failure_class", json!("source_dirtied_during_run")),
            (
                "failure_class",
                json!("infrastructure_provenance_unverified"),
            ),
        ] {
            let mut receipt = cut.clone();
            receipt[edit.0] = edit.1;
            assert!(!stopped_in_the_loop(&receipt), "{receipt}");
        }
    }

    #[test]
    fn the_warning_gate_passes_only_on_the_three_non_failing_statuses_8661() {
        for status in ["ok", "not_measured", "not_applicable"] {
            assert!(warning_gate_passes(status), "{status}");
        }
        for status in [
            "failed",
            "new_warnings",
            "baseline_raised",
            "unavailable",
            "",
        ] {
            assert!(!warning_gate_passes(status), "{status}");
        }
    }
}
