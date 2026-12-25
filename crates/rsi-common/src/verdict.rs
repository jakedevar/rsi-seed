//! #8504: one total function from a finished verification job row to its verdict; status is computed from it, never from prose.

use std::collections::BTreeMap;

pub use rsi_scoped_receipt::contract::warning_gate_passes;
use rsi_scoped_receipt::{Failure, Receipt};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent_failure_signatures::SignatureIssueSource;
use crate::agent_jobs::{AgentJobV1, JobParams, JobState};
use crate::agent_landing_candidate::{assess_candidate, has_rolling_provenance};
use crate::failure_signature::{parse_issue_blocks, status_is_live};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Failures,
    NoVerdict,
}

pub const NEW_FAILURES: &str = "new_failures";
pub const UNATTRIBUTED_RED: &str = "unattributed_red";
pub const BUILD_FAILED: &str = "build_failed";
pub const LIST_FAILED: &str = "list_failed";
pub const NO_TESTS_SELECTED: &str = "no_tests_selected";
pub const DERIVE_FAILURE: &str = "derive_failure";
pub const MALFORMED_RECEIPT: &str = "malformed_receipt";
pub const MERGE_CONFLICT: &str = "conflicts_with_rolling";
pub const BASELINE_REDS_ONLY: &str = "baseline_reds_only";
pub const BASELINE_COMPARISON_MISSING: &str = "baseline_comparison_missing";
pub const NODE_CONTROL_DAEMON_VERIFIED: &str = "node_control_daemon_verified";
pub const PARTIAL: &str = "partial";
pub const UNFINISHED: &str = "unfinished";
pub const NOT_SCOPED_TEST: &str = "not_scoped_test";
pub const RECEIPT_MISSING: &str = "scoped_test_receipt_missing";
pub const RECEIPT_HEAD_MISSING: &str = "receipt_head_missing";
pub const JOB_LOST: &str = "job_lost";
pub const TOOL_UNTRUSTED: &str = "candidate_tool_untrusted";
pub const SCOPED_TEST_TIMEOUT: &str = "scoped_test_timeout";
pub const EXIT_CODE_MISMATCH: &str = "exit_code_mismatch";
pub const TIME_BOX_CUT: &str = "time_box_cut";

pub const CLASSES: [(&str, Kind); 11] = [
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_STATIC_GUARD_ONLY,
        Kind::Failures,
    ),
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_PRE_COMPILE_REFUSED,
        Kind::Failures,
    ),
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_MERGE_DRIFT,
        Kind::Failures,
    ),
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_BASE_BEHIND_ROLLING,
        Kind::Failures,
    ),
    (SCOPED_TEST_TIMEOUT, Kind::Failures),
    ("changed_tests_not_run", Kind::Failures),
    ("warning_gate_failed", Kind::Failures),
    ("offline_resolution_source_error", Kind::Failures),
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_SOURCE_DIRTIED,
        Kind::NoVerdict,
    ),
    (
        rsi_scoped_receipt::contract::FAILURE_CLASS_CRATE_WIDE_TRUNCATED,
        Kind::NoVerdict,
    ),
    ("runner_unavailable", Kind::NoVerdict),
];

pub const NO_VERDICT_PREFIXES: [&str; 2] = ["infrastructure_", "scoped_test_rust_tool_"];

#[must_use]
pub fn class_rule(class: &str) -> Option<Kind> {
    if NO_VERDICT_PREFIXES
        .iter()
        .any(|prefix| class.starts_with(prefix))
    {
        return Some(Kind::NoVerdict);
    }
    CLASSES
        .iter()
        .find(|(name, _)| *name == class)
        .map(|(_, kind)| *kind)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Evidence {
    pub job_id: Uuid,
    pub head: String,
    pub exit_code: Option<i32>,
    pub plan: Option<String>,
    pub class: Option<String>,
    pub failing_tests: Vec<String>,
    pub known_failures: Vec<(String, u64)>,
    pub baseline_reds: Vec<String>,
    pub new_failures: Vec<String>,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Green(Evidence),
    Failures(Evidence),
    NoVerdict(Evidence),
}

impl Verdict {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Green(_) => "green",
            Self::Failures(_) => "failures",
            Self::NoVerdict(_) => "no_verdict",
        }
    }

    #[must_use]
    pub const fn evidence(&self) -> &Evidence {
        match self {
            Self::Green(evidence) | Self::Failures(evidence) | Self::NoVerdict(evidence) => {
                evidence
            }
        }
    }

    #[must_use]
    pub fn green_at(&self, head: &str) -> bool {
        matches!(self, Self::Green(evidence) if evidence.head == head)
    }
}

impl Evidence {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "job_id": self.job_id.to_string(),
            "head": self.head,
            "exit_code": self.exit_code,
            "plan": self.plan,
            "class": self.class,
            "failing_tests": self.failing_tests,
            "known_failures": self
                .known_failures
                .iter()
                .map(|(test, issue)| json!({"test": test, "issue": issue}))
                .collect::<Vec<_>>(),
            "baseline_reds": self.baseline_reds,
            "new_failures": self.new_failures,
            "items": self.items,
        })
    }
}

#[must_use]
pub fn known_failures(sources: &[SignatureIssueSource]) -> BTreeMap<String, u64> {
    let mut known: BTreeMap<String, u64> = BTreeMap::new();
    for source in sources
        .iter()
        .filter(|source| status_is_live(&source.status))
    {
        let Ok(records) = parse_issue_blocks(&source.body, source.display_number) else {
            continue;
        };
        for record in records {
            let issue = known.entry(record.test_id).or_insert(record.issue);
            *issue = (*issue).min(record.issue);
        }
    }
    known
}

#[must_use]
pub fn verdict(job: &AgentJobV1, known: &BTreeMap<String, u64>) -> Option<Verdict> {
    if !job.state.is_terminal() {
        return None;
    }
    let result = job.result.as_ref();
    let value = result.and_then(|result| result.receipt.as_ref());
    let no_verdict = |class: &str| {
        let mut evidence = evidence_of(job, value.filter(|value| well_formed(value)));
        evidence.class = Some(class.to_owned());
        Some(Verdict::NoVerdict(evidence))
    };
    let failures = |mut evidence: Evidence, class: &str| {
        evidence.class = Some(class.to_owned());
        Some(Verdict::Failures(evidence))
    };
    let refusal = result.and_then(|result| result.refusal.as_deref());
    if let Some(profile) = result.and_then(|result| result.profile_verification.as_ref()) {
        return Some(profile_verdict(job, &profile.binding.head, refusal));
    }
    if !matches!(&job.params, JobParams::Test(test) if test.is_scoped_test()) {
        return no_verdict(NOT_SCOPED_TEST);
    }
    let Some(value) = value else {
        return no_verdict(refusal.unwrap_or(if job.state == JobState::Lost {
            JOB_LOST
        } else {
            RECEIPT_MISSING
        }));
    };
    if !well_formed(value) {
        return no_verdict(MALFORMED_RECEIPT);
    }
    if !has_rolling_provenance(job) {
        return no_verdict(TOOL_UNTRUSTED);
    }
    let receipt = Receipt::new(value);
    let mut evidence = evidence_of(job, Some(value));
    let class = receipt
        .failure_class()
        .or_else(|| result.and_then(|result| result.failure_class.as_deref()));
    let merges = receipt.merges_cleanly_onto_rolling();
    let unfinished = if receipt.partial() == Some(true) {
        Some(PARTIAL)
    } else if receipt
        .packages()
        .into_iter()
        .flatten()
        .any(|package| package.status() == Some("running"))
    {
        Some(UNFINISHED)
    } else {
        None
    };
    let raw_new = value["new_failures"].as_array().map_or(0, Vec::len);
    let code = agreed_exit_code(job, value).filter(|_| exit_code(job).is_some());
    let passed = match code {
        Some(0) => job.state == JobState::Succeeded,
        Some(1) => {
            job.state != JobState::Lost
                && value["ok_reason"].as_str().is_some_and(|reason| {
                    rsi_scoped_receipt::contract::BASELINE_ONLY_OK_REASONS.contains(&reason)
                })
        }
        _ => false,
    };
    let runner_ok = receipt.ok() == Some(true) && passed;
    attribute(&mut evidence, job, receipt, known);
    if runner_ok
        && unfinished.is_none()
        && raw_new == 0
        && refusal.is_none()
        && class.is_none()
        && merges != Some(false)
        && !evidence.head.is_empty()
        && assess_candidate(job, &evidence.head).ok
    {
        evidence.new_failures.clear();
        return Some(Verdict::Green(evidence));
    }
    // #8943: a run the time box cut, whose every red is named by a record, resumes the unrun packages.
    if merges != Some(false)
        && refusal.is_none()
        && receipt.derive_failure().is_none()
        && evidence.items.is_empty()
        && unfinished.is_none()
        && matches!(failed_package(receipt), None | Some(SCOPED_TEST_TIMEOUT))
        && time_box_cut(value, receipt, class)
        && lanes_clean(value)
        && every_red_named(&evidence, receipt)
    {
        evidence.new_failures.clear();
        evidence.class = Some(TIME_BOX_CUT.to_owned());
        return Some(Verdict::NoVerdict(evidence));
    }
    if raw_new > 0 {
        return failures(evidence, NEW_FAILURES);
    }
    if !evidence.new_failures.is_empty() {
        return failures(evidence, class.unwrap_or(NEW_FAILURES));
    }
    if let Some(class) = failed_package(receipt) {
        return failures(evidence, class);
    }
    if merges == Some(false) {
        return failures(evidence, MERGE_CONFLICT);
    }
    if let Some(class) = class {
        return match class_rule(class) {
            Some(Kind::NoVerdict) => no_verdict(class),
            Some(Kind::Failures) | None => failures(evidence, class),
        };
    }
    if let Some(class) = unfinished {
        return no_verdict(class);
    }
    if let Some(refusal) = refusal {
        return no_verdict(refusal);
    }
    if receipt.derive_failure().is_some() {
        return failures(evidence, DERIVE_FAILURE);
    }
    if job.state == JobState::Lost {
        return no_verdict(JOB_LOST);
    }
    if code.is_none()
        || (code == Some(0) && receipt.ok() == Some(true) && job.state != JobState::Succeeded)
    {
        return no_verdict(EXIT_CODE_MISMATCH);
    }
    if !evidence.known_failures.is_empty() || !evidence.baseline_reds.is_empty() {
        if !value["new_failures"].is_array() {
            return failures(evidence, BASELINE_COMPARISON_MISSING);
        }
        return failures(evidence, BASELINE_REDS_ONLY);
    }
    if runner_ok {
        let candidate = assess_candidate(job, &evidence.head);
        let code = candidate.refusal.as_deref().unwrap_or(UNATTRIBUTED_RED);
        if code == crate::agent_landing_candidate::CANDIDATE_ADMISSION_TIMEOUT {
            return no_verdict(code);
        }
        return failures(evidence, code);
    }
    // #8943: a run red only on the warning gate names it instead of an empty unattributed red.
    if let Some(status) = receipt
        .warning_status()
        .filter(|status| !rsi_scoped_receipt::contract::warning_gate_passes(status))
    {
        evidence.items.push(format!("warnings: {status}"));
        return failures(
            evidence,
            crate::agent_landing_candidate::CANDIDATE_WARNING_GATE_FAILED,
        );
    }
    failures(evidence, UNATTRIBUTED_RED)
}

/// #9123: the packages a run's receipt names finished, the resume chain's taken packages included.
#[must_use]
pub fn finished_packages(job: &AgentJobV1) -> std::collections::BTreeSet<String> {
    job.result
        .as_ref()
        .and_then(|result| result.receipt.as_ref())
        .and_then(|receipt| receipt["resumable"]["finished_packages"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().or_else(|| entry["package"].as_str()))
        .map(str::to_owned)
        .collect()
}

fn profile_verdict(job: &AgentJobV1, head: &str, refusal: Option<&str>) -> Verdict {
    let candidate = assess_candidate(job, head);
    let mut evidence = evidence_of(job, None);
    evidence.head = head.to_owned();
    if candidate.ok {
        return Verdict::Green(evidence);
    }
    let code = candidate.refusal.as_deref().unwrap_or(UNATTRIBUTED_RED);
    let untrusted = code == crate::agent_landing_candidate::CANDIDATE_TOOL_UNTRUSTED;
    evidence.class = Some(refusal.unwrap_or(code).to_owned());
    if refusal.is_some() || untrusted {
        Verdict::NoVerdict(evidence)
    } else {
        Verdict::Failures(evidence)
    }
}

fn agreed_exit_code(job: &AgentJobV1, receipt: &Value) -> Option<i64> {
    let mut codes = [
        job.exit_code.map(i64::from),
        job.result
            .as_ref()
            .and_then(|result| result.exit_code)
            .map(i64::from),
        receipt["exit_code"].as_i64(),
    ]
    .into_iter()
    .flatten();
    let first = codes.next()?;
    codes.all(|code| code == first).then_some(first)
}

fn well_formed(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let entries_are_objects = |key: &str| match object.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(entries)) => entries.iter().all(Value::is_object),
        Some(_) => false,
    };
    let new_failures_parse = object
        .get("new_failures")
        .and_then(Value::as_array)
        .is_none_or(|entries| {
            entries.iter().all(|entry| {
                serde_json::from_value::<crate::agent_landing_candidate::CandidateFailureV1>(
                    entry.clone(),
                )
                .is_ok()
            })
        });
    object.get("ok").is_some_and(Value::is_boolean)
        && object.get("exit_code").is_some_and(Value::is_i64)
        && object
            .get("head")
            .and_then(Value::as_str)
            .is_some_and(|head| !head.is_empty())
        && ["failures", "new_failures", "baseline_reds", "packages"]
            .into_iter()
            .all(entries_are_objects)
        && new_failures_parse
        && matches!(
            object.get("merges_cleanly_onto_rolling"),
            None | Some(Value::Null | Value::Bool(_))
        )
}

fn exit_code(job: &AgentJobV1) -> Option<i32> {
    job.exit_code
        .or_else(|| job.result.as_ref().and_then(|result| result.exit_code))
}

fn evidence_of(job: &AgentJobV1, value: Option<&Value>) -> Evidence {
    let receipt = value.map(Receipt::new);
    let mut items: Vec<String> = receipt
        .and_then(Receipt::conflict_paths)
        .into_iter()
        .flatten()
        .map(|path| format!("conflict: {path}"))
        .collect();
    if let Some(guards) = receipt.and_then(Receipt::static_guards) {
        for (name, guard) in guards {
            if !matches!(guard["status"].as_str(), Some("ok" | "skipped")) {
                items.push(format!("guard: {name}"));
            }
        }
    }
    for package in receipt.and_then(Receipt::packages).into_iter().flatten() {
        if let Some(phase @ (BUILD_FAILED | LIST_FAILED | NO_TESTS_SELECTED)) = package.phase() {
            items.push(format!(
                "{phase}: {}",
                package.package().unwrap_or_default()
            ));
        }
    }
    Evidence {
        job_id: job.id,
        head: receipt
            .and_then(Receipt::head)
            .unwrap_or_default()
            .to_owned(),
        exit_code: exit_code(job),
        plan: receipt.and_then(Receipt::plan).map(str::to_owned),
        failing_tests: job
            .result
            .as_ref()
            .map(|result| result.failing_tests.clone())
            .unwrap_or_default(),
        items,
        ..Evidence::default()
    }
}

fn attribute(
    evidence: &mut Evidence,
    job: &AgentJobV1,
    receipt: Receipt<'_>,
    known: &BTreeMap<String, u64>,
) {
    let fixed = fixed_after_base_reds(receipt);
    let base: Vec<&str> = receipt
        .baseline_reds()
        .into_iter()
        .flatten()
        .filter_map(Failure::test)
        .collect();
    let reported_new: Vec<String> = receipt
        .new_failures()
        .into_iter()
        .flatten()
        .map(|failure| match failure.test() {
            Some(test) if !test.is_empty() => test.to_owned(),
            _ => format!(
                "{}:{}",
                failure.value()["kind"].as_str().unwrap_or("unnamed"),
                failure.value()["package"].as_str().unwrap_or("unnamed")
            ),
        })
        .collect();
    let mut ids = failing_test_ids(job, receipt);
    ids.extend(reported_new.iter().cloned());
    ids.sort();
    ids.dedup();
    for id in ids {
        let named = known.get(&id).or_else(|| fixed.get(&id)).copied();
        let reported = reported_new.contains(&id);
        if let Some(issue) = named {
            evidence.known_failures.push((id.clone(), issue));
        }
        if reported {
            evidence.new_failures.push(id);
        } else if named.is_none() {
            if base.contains(&id.as_str()) {
                evidence.baseline_reds.push(id);
            } else {
                evidence.new_failures.push(id);
            }
        }
    }
}

fn failing_test_ids(job: &AgentJobV1, receipt: Receipt<'_>) -> Vec<String> {
    let mut ids: Vec<String> = receipt
        .failures()
        .into_iter()
        .flatten()
        .filter_map(Failure::test)
        .filter(|test| !test.is_empty())
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        ids = package_failed_tests(receipt)
            .into_iter()
            .map(str::to_owned)
            .filter(|test| !test.is_empty())
            .collect();
    }
    if ids.is_empty() {
        ids = job
            .result
            .iter()
            .flat_map(|result| &result.failing_tests)
            .filter_map(|name| name.split_whitespace().last())
            .map(str::to_owned)
            .collect();
    }
    ids.sort();
    ids.dedup();
    ids
}

// #8191: a baseline red matched to a closed record whose fix the tested tree lacks is known.
fn fixed_after_base_reds(receipt: Receipt<'_>) -> BTreeMap<String, u64> {
    let mut fixed = BTreeMap::new();
    let reds: Vec<&str> = receipt
        .baseline_reds()
        .into_iter()
        .flatten()
        .filter_map(Failure::test)
        .collect();
    for record in receipt.value()["baseline_failure_records"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let (Some(test), Some(issue)) = (
            record["test"].as_str(),
            record["fixed_after_base"][0]["issue"].as_u64(),
        ) else {
            continue;
        };
        if record["status"] == "fixed_after_base" && reds.contains(&test) {
            fixed.insert(test.to_owned(), issue);
        }
    }
    fixed
}

fn time_box_cut(value: &Value, receipt: Receipt<'_>, class: Option<&str>) -> bool {
    if !value["resumable"].is_object() || !rsi_scoped_receipt::contract::stopped_in_the_loop(value)
    {
        return false;
    }
    let cut_class = match class {
        None => false,
        Some(class) => {
            if ![
                SCOPED_TEST_TIMEOUT,
                rsi_scoped_receipt::contract::FAILURE_CLASS_BUDGET_EXHAUSTED,
                rsi_scoped_receipt::contract::FAILURE_CLASS_CRATE_WIDE_TRUNCATED,
            ]
            .contains(&class)
            {
                return false;
            }
            true
        }
    };
    cut_class
        || value["budget_exhausted"].is_object()
        || value["test_time_box"]["lanes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|lane| lane["box_expired"] == true)
        || receipt.packages().into_iter().flatten().any(|package| {
            matches!(
                package.phase(),
                Some("time_box_expired" | "budget_exhausted" | "timed_out")
            ) || package.status() == Some("timed out")
        })
}

// #8943: a failed package carries its named reds in `failed_tests`, not in the top-level `failures`.
fn package_failed_tests(receipt: Receipt<'_>) -> Vec<&str> {
    receipt
        .packages()
        .into_iter()
        .flatten()
        .filter(|package| package.status() != Some("passed"))
        .flat_map(|package| entry_failed_tests(package.value()))
        .collect()
}

fn entry_failed_tests(entry: &Value) -> Vec<&str> {
    entry["failed_tests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|failure| failure["test"].as_str().unwrap_or_default())
        .collect()
}

fn named_by_record(evidence: &Evidence, test: &str) -> bool {
    !test.is_empty()
        && (evidence
            .known_failures
            .iter()
            .any(|(known, _)| known == test)
            || evidence.baseline_reds.iter().any(|red| red == test))
}

fn lanes_clean(value: &Value) -> bool {
    ["residual", "python", "desktop"]
        .into_iter()
        .flat_map(|key| value[key].as_array().into_iter().flatten())
        .all(|entry| {
            matches!(
                entry["status"].as_str(),
                Some("passed" | "skipped" | "not run" | "not_run" | "pending" | "planned")
            ) || rsi_scoped_receipt::contract::lane_entry_deferred(entry)
        })
}

fn every_red_named(evidence: &Evidence, receipt: Receipt<'_>) -> bool {
    let top_level = receipt
        .failures()
        .into_iter()
        .chain(receipt.new_failures())
        .flatten()
        .all(|failure| named_by_record(evidence, failure.test().unwrap_or_default()));
    top_level
        && evidence
            .new_failures
            .iter()
            .all(|id| named_by_record(evidence, id))
        && receipt.packages().into_iter().flatten().all(|package| {
            let tests = entry_failed_tests(package.value());
            let named = tests.iter().all(|test| named_by_record(evidence, test));
            let cut = matches!(
                package.phase(),
                Some("time_box_expired" | "budget_exhausted" | "timed_out")
            ) || package.status() == Some("timed out");
            match package.status() {
                Some("passed") => named,
                None | Some("not run" | "not_run" | "pending" | "planned")
                    if package.phase().is_none() || cut =>
                {
                    named
                }
                _ if cut => named,
                _ => {
                    matches!(package.phase(), Some("test_failed" | "incomplete"))
                        && !tests.is_empty()
                        && named
                }
            }
        })
}

fn failed_package(receipt: Receipt<'_>) -> Option<&'static str> {
    receipt
        .packages()
        .into_iter()
        .flatten()
        .find_map(|package| match (package.status(), package.phase()) {
            (_, Some(BUILD_FAILED)) => Some(BUILD_FAILED),
            (_, Some(LIST_FAILED)) => Some(LIST_FAILED),
            (_, Some(NO_TESTS_SELECTED)) => Some(NO_TESTS_SELECTED),
            (Some("timed out"), _) => Some(SCOPED_TEST_TIMEOUT),
            _ => None,
        })
}

#[cfg(test)]
#[path = "verdict_tests.rs"]
mod tests;
