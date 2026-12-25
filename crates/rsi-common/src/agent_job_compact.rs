//! hub #3852: the compact `AgentGetJob` view.
//!
//! A finished `scoped_test` job stores a receipt with per-package warning
//! tables, filter selections and tool blobs; `AgentGetJob` returned all of it
//! (about 130,000 characters), which the agent harness refuses as over its
//! token limit. `fields:"compact"` returns what a worker reads after a run
//! (verdict, head, merge state, failures, per-package status, the warnings
//! verdict) in a bounded shape. Every list is capped and reports how many
//! entries it dropped; `result.dropped` names the result keys left out, and
//! `fields:"full"` (the default) restores the whole job.

use serde_json::{Map, Value, json};

use crate::agent_jobs::{AgentJobFieldsV1, AgentJobResultV1, AgentJobV1};

/// Entries kept in each failure list (`failures`, `new_failures`,
/// `baseline_reds`, `failing_tests`).
pub const COMPACT_MAX_FAILURES: usize = 25;
/// Packages kept in the per-package table.
pub const COMPACT_MAX_PACKAGES: usize = 64;
/// Conflicting paths kept.
pub const COMPACT_MAX_CONFLICT_PATHS: usize = 25;
/// Characters kept from the end of the job log tail (`result.detail`).
pub const COMPACT_MAX_DETAIL_CHARS: usize = 2_000;
/// Characters kept from one package's compile diagnostic.
pub const COMPACT_MAX_DIAGNOSTIC_CHARS: usize = 300;
/// Characters kept from one failure entry given as plain text.
const MAX_TEXT_CHARS: usize = 300;
/// #1025: characters kept from the end of one test's output excerpt.
pub const COMPACT_MAX_EXCERPT_CHARS: usize = 800;
/// Output excerpts kept per package (the tests that never reached a verdict).
const COMPACT_MAX_PACKAGE_EXCERPTS: usize = 3;

/// Failure-entry keys kept (the keys the receipt contract names).
const FAILURE_KEYS: &[&str] = &["package", "kind", "target", "test"];
/// Package-entry keys kept.
const PACKAGE_KEYS: &[&str] = &["package", "status", "completed", "phase"];
const EXECUTION_KEYS: &[&str] = &["package", "status", "reason", "completed", "remediation"];
/// Residual-suite entries kept (hub #4176): which suite ran, its verdict and its case counts.
const RESIDUAL_KEYS: &[&str] = &[
    "test_file",
    "runner",
    "status",
    "completed",
    "executed_tests",
    "failed_tests",
    "skipped_tests",
    "exit_code",
    "reason",
];

impl AgentJobV1 {
    /// The wire value `AgentGetJob` returns for `fields` (#5962): the whole
    /// stored job by default, the compact view or the summary view.
    ///
    /// # Errors
    /// Serializing the whole job fails (never for a stored job).
    pub fn render_view(&self, fields: AgentJobFieldsV1) -> Result<Value, serde_json::Error> {
        match fields {
            AgentJobFieldsV1::Full => serde_json::to_value(self),
            AgentJobFieldsV1::Compact => Ok(self.compact_view()),
            AgentJobFieldsV1::Summary => Ok(self.summary_view()),
        }
    }

    /// #5962: the verdict-only view `AgentGetJob` returns for
    /// `fields:"summary"`: the job header and, from the receipt, the verdict,
    /// `failure_class`, `failing_tests`, per-package status, the baseline
    /// comparison status, `new_failures` and `baseline_reds`. It is cut from
    /// [`compact_receipt`] (same bounds and `*_omitted` counts), so it is never
    /// larger than the compact view.
    #[must_use]
    pub fn summary_view(&self) -> Value {
        let mut view = self.compact_header();
        view.insert("view".into(), json!("summary"));
        if let Some(result) = &self.result {
            view.insert("result".into(), summary_result(result));
        }
        Value::Object(view)
    }

    /// The bounded view `AgentGetJob` returns for `fields:"compact"`.
    #[must_use]
    pub fn compact_view(&self) -> Value {
        let mut view = self.compact_header();
        view.insert("view".into(), json!("compact"));
        if let Some(result) = &self.result {
            view.insert("result".into(), compact_result(result));
        }
        Value::Object(view)
    }

    /// hub #3889: the one-line row `AgentListJobs` returns by default. It
    /// shares [`Self::compact_header`] with [`Self::compact_view`] and carries
    /// no `result` payload: the verdict fields a lister needs (`refusal`,
    /// `receipt_head`) are lifted out of it instead. `AgentGetJob` reads the
    /// whole result.
    #[must_use]
    pub fn compact_row(&self) -> Value {
        let mut row = self.compact_header();
        row.insert("wake".into(), json!(self.wake));
        if let Some(result) = &self.result {
            insert_some(&mut row, "refusal", &result.refusal);
        }
        if let Some(head) = crate::agent_landing_candidate::receipt_head(self) {
            row.insert("receipt_head".into(), json!(head));
        }
        Value::Object(row)
    }

    /// The fields every compact form of a job carries.
    fn compact_header(&self) -> Map<String, Value> {
        let mut view = Map::new();
        view.insert("id".into(), json!(self.id));
        view.insert("kind".into(), json!(self.kind));
        view.insert("name".into(), json!(self.name));
        view.insert("state".into(), json!(self.state));
        view.insert("exit_code".into(), json!(self.exit_code));
        view.insert("log_path".into(), json!(self.log_path));
        view.insert("created_at".into(), json!(self.created_at));
        view.insert("finished_at".into(), json!(self.finished_at));
        if let Some(started_at) = &self.started_at {
            view.insert("started_at".into(), json!(started_at));
        }
        if let Some(held) = &self.held {
            view.insert("held".into(), json!(held));
        }
        view
    }
}

fn summary_result(result: &AgentJobResultV1) -> Value {
    let mut out = Map::new();
    out.insert("exit_code".into(), json!(result.exit_code));
    insert_some(&mut out, "failure_class", &result.failure_class);
    insert_some(&mut out, "refusal", &result.refusal);
    insert_some(&mut out, "retry_of", &result.retry_of);
    insert_some(&mut out, "interruption", &result.interruption);
    if !result.failing_tests.is_empty() || result.failing_tests_omitted > 0 {
        let (kept, omitted) = bounded_texts(&result.failing_tests);
        out.insert("failing_tests".into(), json!(kept));
        out.insert(
            "failing_tests_omitted".into(),
            json!(omitted + u64::from(result.failing_tests_omitted)),
        );
    }
    if let Some(receipt) = &result.receipt {
        out.insert("receipt".into(), summary_receipt(receipt));
    }
    insert_toolchain(&mut out, result);
    Value::Object(out)
}

fn insert_toolchain(out: &mut Map<String, Value>, result: &AgentJobResultV1) {
    insert_some(out, "toolchain", &result.toolchain);
    insert_some(out, "toolchain_unavailable", &result.toolchain_unavailable);
}

/// The receipt fields a worker reads for a verdict: [`compact_receipt`] cut to
/// the verdict, class, head, per-package status and phase, failure lists, plus
/// the baseline comparison's status.
fn summary_receipt(receipt: &Value) -> Value {
    let compact = compact_receipt(receipt);
    let Some(compact) = compact.as_object() else {
        return compact;
    };
    let mut out = Map::new();
    for key in ["ok", "exit_code", "head", "failure_class"] {
        if let Some(value) = compact.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for key in [
        "new_failures",
        "new_failures_omitted",
        "baseline_reds",
        "baseline_reds_omitted",
        "packages_omitted",
    ] {
        if let Some(value) = compact.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(packages) = compact.get("packages").and_then(Value::as_array) {
        let kept = packages
            .iter()
            .map(|package| keep_keys(package, &["package", "status", "phase"]))
            .collect();
        out.insert("packages".into(), Value::Array(kept));
    }
    if let Some(status) = receipt
        .get("baseline_comparison")
        .and_then(|comparison| comparison.get("status"))
    {
        out.insert("baseline_comparison".into(), json!({ "status": status }));
    }
    Value::Object(out)
}

fn compact_result(result: &AgentJobResultV1) -> Value {
    let mut out = Map::new();
    out.insert("exit_code".into(), json!(result.exit_code));
    insert_some(&mut out, "failure_class", &result.failure_class);
    insert_some(&mut out, "landed_sha", &result.landed_sha);
    insert_some(&mut out, "refusal", &result.refusal);
    insert_some(&mut out, "retry_of", &result.retry_of);
    insert_some(&mut out, "interruption", &result.interruption);
    insert_some(&mut out, "slot_wait_secs", &result.slot_wait_secs);
    insert_some(&mut out, "slot_hold_secs", &result.slot_hold_secs);
    insert_some(&mut out, "test_pool_wait_secs", &result.test_pool_wait_secs);
    insert_some(
        &mut out,
        "granted_test_threads",
        &result.granted_test_threads,
    );
    if let Some(comparison) = &result.comparison {
        let mut value = json!(comparison);
        for key in [
            "baseline_reds",
            "new_failures",
            "baseline_jobs",
            "head_jobs",
        ] {
            if let Some(items) = value[key].as_array_mut() {
                let omitted = items.len().saturating_sub(COMPACT_MAX_FAILURES);
                items.truncate(COMPACT_MAX_FAILURES);
                if omitted > 0 {
                    value[format!("{key}_omitted")] = json!(omitted);
                }
            }
        }
        out.insert("comparison".into(), value);
    }
    insert_some(&mut out, "baseline_probe", &result.baseline_probe);
    if !result.failing_tests.is_empty() || result.failing_tests_omitted > 0 {
        let (kept, omitted) = bounded_texts(&result.failing_tests);
        out.insert("failing_tests".into(), json!(kept));
        out.insert(
            "failing_tests_omitted".into(),
            json!(omitted + u64::from(result.failing_tests_omitted)),
        );
    }
    if let Some(detail) = &result.detail {
        out.insert(
            "detail".into(),
            json!(tail_chars(detail, COMPACT_MAX_DETAIL_CHARS)),
        );
    }
    if let Some(receipt) = &result.receipt {
        out.insert("receipt".into(), compact_receipt(receipt));
    }
    if let Some(tool) = &result.scoped_tool {
        // Runner receipts and logs are not daemon provenance and may omit lag.
        out.insert(
            "provenance_notice".into(),
            json!("Standalone receipts and logs may omit verifier lag; see daemon job provenance."),
        );
        if let Some(lag) = &tool.behind_rolling {
            out.insert(
                "behind_rolling".into(),
                json!({
                    "used_rev": head_chars(&lag.used_rev, 40),
                    "rolling_rev": head_chars(&lag.rolling_rev, 40),
                }),
            );
        }
    }
    if let Some(bench) = &result.bench {
        out.insert("bench".into(), json!(bench));
    }
    insert_toolchain(&mut out, result);
    let dropped = dropped_result_keys(result);
    if !dropped.is_empty() {
        out.insert("dropped".into(), json!(dropped));
    }
    Value::Object(out)
}

/// The result keys present on `result` that the compact view leaves out.
fn dropped_result_keys(result: &AgentJobResultV1) -> Vec<&'static str> {
    [
        ("sweep", result.sweep.is_some()),
        ("scoped_tool", result.scoped_tool.is_some()),
        ("deploy_id", result.deploy_id.is_some()),
        ("source_head", result.source_head.is_some()),
        ("source_dirty", result.source_dirty.is_some()),
        ("target_dir", result.target_dir.is_some()),
        ("disk_growth", result.disk_growth.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, present)| present.then_some(key))
    .collect()
}

fn insert_some<T: serde::Serialize>(out: &mut Map<String, Value>, key: &str, value: &Option<T>) {
    if let Some(value) = value {
        out.insert(key.into(), json!(value));
    }
}

/// The receipt fields a worker reads after a run. Keys the receipt does not
/// carry are left out; a bounded list reports `<key>_omitted` when it was cut.
#[must_use]
pub fn compact_receipt(receipt: &Value) -> Value {
    let Some(object) = receipt.as_object() else {
        return receipt.clone();
    };
    let mut out = Map::new();
    for key in [
        "schema",
        "ok",
        "exit_code",
        "base",
        "head",
        "failure_class",
        "merges_cleanly_onto_rolling",
        "partial",
        // #6814: bounded by the runner (a count and up to 8 named filters).
        "selected_not_run",
    ] {
        if let Some(value) = object.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for key in ["failures", "new_failures", "baseline_reds"] {
        let Some(value) = object.get(key) else {
            continue;
        };
        insert_bounded(&mut out, key, value, COMPACT_MAX_FAILURES, FAILURE_KEYS);
        copy_failure_excerpts(&mut out, key, value);
    }
    if let Some(value) = object.get("conflict_paths") {
        insert_bounded(
            &mut out,
            "conflict_paths",
            value,
            COMPACT_MAX_CONFLICT_PATHS,
            &[],
        );
    }
    if let Some(value) = object.get("packages") {
        insert_packages(&mut out, value);
    }
    // hub #4176: the residual (TAP) suites and their case counts, so a changed shell suite
    // that did not run is visible here and not only in the full receipt. The Rust tool writes
    // `residual`; the Python bridge names the same lane `python`.
    if let Some(value) = object.get("residual").or_else(|| object.get("python")) {
        insert_bounded(
            &mut out,
            "residual",
            value,
            COMPACT_MAX_FAILURES,
            RESIDUAL_KEYS,
        );
    }
    // hub #5635: why each package did or did not execute a test, so a dependency
    // deferred as `not run` reads differently from a changed package that ran none.
    if let Some(value) = object.get("test_execution") {
        insert_bounded(
            &mut out,
            "test_execution",
            value,
            COMPACT_MAX_PACKAGES,
            EXECUTION_KEYS,
        );
    }
    if let Some(status) = object.get("warnings").and_then(|w| w.get("status")) {
        out.insert("warnings".into(), json!({ "status": status }));
    }
    Value::Object(out)
}

/// #6506: bytes of receipt a job-completion wake carries.
pub const WAKE_RECEIPT_MAX_BYTES: usize = 4 * 1024;
/// A receipt key outside the compact set rides in a wake only when this small.
const WAKE_EXTRA_KEY_MAX_BYTES: usize = 512;
/// Failing test names a job wake names (the compact view and the job keep all).
pub const WAKE_MAX_FAILING_TESTS: usize = 10;
/// Characters of the job log tail a job wake carries.
pub const WAKE_MAX_DETAIL_CHARS: usize = COMPACT_MAX_DETAIL_CHARS;

/// #6506: the receipt a job-completion wake carries: [`compact_receipt`] plus
/// every other top-level key small enough to read at a glance, with the names
/// of the keys left out under `receipt_dropped`. A result still over
/// [`WAKE_RECEIPT_MAX_BYTES`] loses its extras, then shortens its lists, then
/// keeps only the verdict scalars; the full receipt stays in the job
/// (`AgentGetJob`).
#[must_use]
pub fn wake_receipt(receipt: &Value) -> Value {
    let Some(object) = receipt.as_object() else {
        return receipt.clone();
    };
    let mut out = compact_receipt(receipt);
    let Some(compact) = out.as_object_mut() else {
        return out;
    };
    let mut dropped: Vec<&str> = Vec::new();
    for (key, value) in object {
        if compact.contains_key(key) {
            continue;
        }
        let mut value = value.clone();
        if key == "shards"
            && let Some(shards) = value.as_object_mut()
        {
            shards.remove("map");
        }
        if value.to_string().len() <= WAKE_EXTRA_KEY_MAX_BYTES {
            compact.insert(key.clone(), value);
        } else {
            dropped.push(key);
        }
    }
    let fits = |compact: &Map<String, Value>| {
        Value::Object(compact.clone()).to_string().len() <= WAKE_RECEIPT_MAX_BYTES
    };
    if !fits(compact) {
        // Stage 1: lists keep a handful of entries.
        for key in [
            "failures",
            "new_failures",
            "baseline_reds",
            "packages",
            "residual",
            "test_execution",
            "conflict_paths",
        ] {
            if let Some(items) = compact.get_mut(key).and_then(Value::as_array_mut) {
                let cut = items.len().saturating_sub(5);
                items.truncate(5);
                if cut > 0 {
                    let marker = format!("{key}_omitted");
                    let before = compact.get(&marker).and_then(Value::as_u64).unwrap_or(0);
                    compact.insert(marker, json!(before + cut as u64));
                }
            }
        }
    }
    if !fits(compact) && shorten_excerpts(compact) {
        // Stage 1b (#7121): output excerpts are the largest part of a red run's
        // receipt and the least needed to read the verdict, so they shrink to their
        // status, panic location and last lines before anything structural goes:
        // otherwise stage 3 drops `packages[]` (phase and all) and keeps the excerpt.
        dropped.push("excerpt text (shortened)");
    }
    if !fits(compact) && strip_excerpts(compact) {
        // Stage 1c: the failures and packages keep their names, status and phase only.
        dropped.push("failures[].excerpt");
        dropped.push("packages[].excerpts");
    }
    if !fits(compact) {
        // Stage 2: extras go, named.
        let extras: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|key| compact.contains_key(*key) && !is_compact_key(key))
            .collect();
        for key in &extras {
            compact.remove(*key);
        }
        dropped.extend(extras);
    }
    if !fits(compact) {
        // Stage 3: the verdict scalars and the first failures only.
        compact.retain(|key, value| {
            matches!(key.as_str(), "failures" | "new_failures" | "baseline_reds")
                || !(value.is_array() || value.is_object())
        });
        for key in ["failures", "new_failures", "baseline_reds"] {
            if let Some(items) = compact.get_mut(key).and_then(Value::as_array_mut) {
                items.truncate(3);
            }
        }
    }
    if !dropped.is_empty() {
        dropped.truncate(20);
        compact.insert("receipt_dropped".into(), json!(dropped));
    }
    out
}

/// Characters of an excerpt's text and of its panic location a job wake keeps when
/// the receipt does not fit with the compact view's longer ones.
const WAKE_EXCERPT_CHARS: usize = 160;

/// Apply `apply` to every excerpt object of a compact receipt: each
/// `failures[].excerpt` and each entry of `packages[].excerpts`.
fn for_each_excerpt(
    compact: &mut Map<String, Value>,
    mut apply: impl FnMut(&mut Map<String, Value>),
) {
    let failures = compact.get_mut("failures").and_then(Value::as_array_mut);
    failures
        .into_iter()
        .flatten()
        .filter_map(|failure| failure.get_mut("excerpt")?.as_object_mut())
        .for_each(&mut apply);
    let packages = compact.get_mut("packages").and_then(Value::as_array_mut);
    packages
        .into_iter()
        .flatten()
        .filter_map(|package| package.get_mut("excerpts")?.as_array_mut())
        .flatten()
        .filter_map(Value::as_object_mut)
        .for_each(&mut apply);
}

/// Replace the string `excerpt[key]` by `keep` of it; whether that made it shorter.
fn shorten_field(
    excerpt: &mut Map<String, Value>,
    key: &str,
    keep: impl Fn(&str) -> String,
) -> bool {
    let Some(Value::String(text)) = excerpt.get_mut(key) else {
        return false;
    };
    let kept = keep(text);
    if kept.len() == text.len() {
        return false;
    }
    *text = kept;
    true
}

/// Cut every excerpt's text to its last [`WAKE_EXCERPT_CHARS`] characters and its
/// panic location to the first; whether any excerpt was longer.
fn shorten_excerpts(compact: &mut Map<String, Value>) -> bool {
    let mut cut = false;
    for_each_excerpt(compact, |excerpt| {
        cut |= shorten_field(excerpt, "text", |text| {
            tail_chars(text, WAKE_EXCERPT_CHARS).to_owned()
        });
        cut |= shorten_field(excerpt, "panic", |panic| {
            head_chars(panic, WAKE_EXCERPT_CHARS)
        });
    });
    cut
}

/// Remove every failure's `excerpt` and every package's `excerpts`, adding what a
/// package lost to its `excerpts_omitted`; whether any was there.
fn strip_excerpts(compact: &mut Map<String, Value>) -> bool {
    let mut cut = false;
    let failures = compact.get_mut("failures").and_then(Value::as_array_mut);
    for failure in failures.into_iter().flatten() {
        let Some(map) = failure.as_object_mut() else {
            continue;
        };
        cut |= map.remove("excerpt").is_some();
    }
    let packages = compact.get_mut("packages").and_then(Value::as_array_mut);
    for package in packages.into_iter().flatten() {
        let Some(map) = package.as_object_mut() else {
            continue;
        };
        let Some(Value::Array(lost)) = map.remove("excerpts") else {
            continue;
        };
        let before = map.get("excerpts_omitted").and_then(Value::as_u64);
        // Saturating: the receipt's count can come from test output (hub #7138).
        let omitted = before.unwrap_or(0).saturating_add(lost.len() as u64);
        map.insert("excerpts_omitted".into(), json!(omitted));
        cut = true;
    }
    cut
}

fn is_compact_key(key: &str) -> bool {
    matches!(
        key,
        "schema"
            | "ok"
            | "exit_code"
            | "base"
            | "head"
            | "failure_class"
            | "merges_cleanly_onto_rolling"
            | "partial"
            | "selected_not_run"
            | "failures"
            | "new_failures"
            | "baseline_reds"
            | "conflict_paths"
            | "packages"
            | "residual"
            | "test_execution"
            | "warnings"
    ) || key.ends_with("_omitted")
}

fn insert_packages(out: &mut Map<String, Value>, value: &Value) {
    let Some(items) = value.as_array() else {
        out.insert("packages".into(), value.clone());
        return;
    };
    let kept: Vec<Value> = items
        .iter()
        .take(COMPACT_MAX_PACKAGES)
        .map(|item| {
            let mut entry = keep_keys(item, PACKAGE_KEYS);
            copy_package_excerpts(&mut entry, item);
            let diagnostic = item.get("diagnostic").and_then(Value::as_str);
            if let (Some(diagnostic), Some(map)) = (diagnostic, entry.as_object_mut()) {
                let head: String = diagnostic
                    .chars()
                    .take(COMPACT_MAX_DIAGNOSTIC_CHARS)
                    .collect();
                map.insert("diagnostic".into(), json!(head));
            }
            entry
        })
        .collect();
    out.insert("packages".into(), Value::Array(kept));
    let omitted = items.len().saturating_sub(COMPACT_MAX_PACKAGES);
    if omitted > 0 {
        out.insert("packages_omitted".into(), json!(omitted));
    }
}

/// `value` as a list capped at `max` entries; objects keep only `keys` (all of
/// their fields when `keys` is empty), text is cut to a few hundred characters.
fn insert_bounded(
    out: &mut Map<String, Value>,
    key: &str,
    value: &Value,
    max: usize,
    keys: &[&str],
) {
    let Some(items) = value.as_array() else {
        // `new_failures: null` means "not measured"; keep that distinction.
        out.insert(key.into(), value.clone());
        return;
    };
    let kept: Vec<Value> = items
        .iter()
        .take(max)
        .map(|item| match item {
            Value::String(text) => json!(head_chars(text, MAX_TEXT_CHARS)),
            _ if keys.is_empty() => item.clone(),
            _ => keep_keys(item, keys),
        })
        .collect();
    out.insert(key.into(), Value::Array(kept));
    let omitted = items.len().saturating_sub(max);
    if omitted > 0 {
        out.insert(format!("{key}_omitted"), json!(omitted));
    }
}

/// One output excerpt in its compact form: the status, the timeout flag, the panic
/// location and the end of the text.
fn compact_excerpt(excerpt: &Value) -> Value {
    let mut out = keep_keys(
        excerpt,
        &[
            "test",
            "state",
            "status",
            "timed_out",
            "truncated",
            "omitted",
        ],
    );
    let Some(map) = out.as_object_mut() else {
        return out;
    };
    if let Some(panic) = excerpt["panic"].as_str() {
        map.insert("panic".into(), json!(head_chars(panic, MAX_TEXT_CHARS)));
    }
    let text = excerpt["text"].as_str().unwrap_or_default();
    map.insert(
        "text".into(),
        json!(tail_chars(text, COMPACT_MAX_EXCERPT_CHARS)),
    );
    out
}

/// #1025: each kept failure also carries its bounded `excerpt`.
fn copy_failure_excerpts(out: &mut Map<String, Value>, key: &str, value: &Value) {
    let sources = value.as_array().into_iter().flatten();
    let kept = out
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten();
    for (kept, source) in kept.zip(sources) {
        let (Some(map), true) = (kept.as_object_mut(), source["excerpt"].is_object()) else {
            continue;
        };
        map.insert("excerpt".into(), compact_excerpt(&source["excerpt"]));
    }
}

/// #1025: a package keeps its first few excerpts of tests that never reached a verdict.
fn copy_package_excerpts(entry: &mut Value, item: &Value) {
    let (Some(map), Some(excerpts)) = (entry.as_object_mut(), item["excerpts"].as_array()) else {
        return;
    };
    if excerpts.is_empty() {
        return;
    }
    let kept: Vec<Value> = excerpts
        .iter()
        .take(COMPACT_MAX_PACKAGE_EXCERPTS)
        .map(compact_excerpt)
        .collect();
    map.insert("excerpts".into(), Value::Array(kept));
    let omitted = excerpts.len().saturating_sub(COMPACT_MAX_PACKAGE_EXCERPTS);
    if omitted > 0 {
        map.insert("excerpts_omitted".into(), json!(omitted));
    }
}

fn keep_keys(item: &Value, keys: &[&str]) -> Value {
    let Some(entry) = item.as_object() else {
        return item.clone();
    };
    Value::Object(
        keys.iter()
            .filter_map(|key| Some(((*key).to_owned(), entry.get(*key)?.clone())))
            .collect(),
    )
}

/// The first [`COMPACT_MAX_FAILURES`] texts and how many were left out.
fn bounded_texts(items: &[String]) -> (Vec<&str>, u64) {
    let kept = items
        .iter()
        .take(COMPACT_MAX_FAILURES)
        .map(String::as_str)
        .collect();
    let omitted = items.len().saturating_sub(COMPACT_MAX_FAILURES);
    (kept, u64::try_from(omitted).unwrap_or(u64::MAX))
}

fn head_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The last `max` characters of `text`.
pub fn tail_chars(text: &str, max: usize) -> &str {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let skip = count - max;
    let start = text.char_indices().nth(skip).map_or(0, |(index, _)| index);
    &text[start..]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::agent_jobs::{JobKind, JobState};
    use uuid::Uuid;

    /// A finished `scoped_test` receipt the size of a real one: sixty
    /// packages with warning tables, a long filter selection and tool blobs.
    fn big_receipt() -> Value {
        let packages: Vec<Value> = (0..60)
            .map(|n| {
                json!({
                    "package": format!("pkg-{n}"), "status": "passed", "completed": 100 + n,
                    "failed_tests": [], "new_failures": [], "baseline_reds": [],
                    "log": format!("/tmp/rsi-scoped-test-xyz/pkg-{n}.log"),
                    "run_sec": 12.5, "slot_wait_sec": 0.7,
                })
            })
            .collect();
        let warning_packages: Value = (0..60)
            .map(|n| {
                (
                    format!("pkg-{n}"),
                    json!({
                        "baseline": 0, "complete": true, "configs": ["bin", "lib", "lib test"],
                        "fixed": [], "fixed_total": 0, "new": [], "new_total": 0,
                        "observed": 0, "status": "ok",
                        "places": (0..40).map(|p| format!("crates/pkg-{n}/src/file_{p}.rs:{p}")).collect::<Vec<_>>(),
                    }),
                )
            })
            .collect::<Map<String, Value>>()
            .into();
        let filters: Vec<String> = (0..600)
            .map(|n| format!("rsid::session::module_{n}::tests::a_long_test_name_{n}"))
            .collect();
        json!({
            "schema": 1, "ok": true, "exit_code": 0, "dry_run": false,
            "base": "origin/rolling", "head": "abc123def4567890",
            "merges_cleanly_onto_rolling": true, "conflict_paths": [],
            "new_failures": [], "baseline_reds": [], "failures": [],
            "packages": packages,
            "warnings": {"base_baseline": "present", "status": "ok", "packages": warning_packages},
            "filters": filters, "selected_filters": filters, "run_filters": filters,
            "tool": {"blob": "x".repeat(20_000)},
            "baseline_comparison": {"blob": "y".repeat(10_000)},
        })
    }

    fn job(result: AgentJobResultV1) -> AgentJobV1 {
        let mut job: AgentJobV1 = serde_json::from_value(json!({
            "id": Uuid::nil(), "kind": "test", "name": null, "state": "succeeded",
            "owner_session_id": Uuid::nil(), "unit_name": "u", "cwd": "/tmp/x",
            "log_path": "/tmp/x.log",
            "params": {"kind": "test", "scoped_test": {"base": "origin/rolling"}},
            "exit_code": 0, "result": null, "created_at": "2026-10-23T00:00:00Z",
            "finished_at": "2026-10-23T01:00:00Z", "wake": "owner",
        }))
        .expect("job shape");
        job.kind = JobKind::Test;
        job.state = JobState::Succeeded;
        job.result = Some(result);
        job
    }

    /// Hub #6644/#6609: the compact view carries the lease accounting beside
    /// `slot_wait_secs`, and omits it when the result has none.
    #[test]
    fn the_compact_view_carries_the_lease_accounting_when_present_6644() {
        let compact = job(AgentJobResultV1 {
            exit_code: Some(0),
            slot_wait_secs: Some(30),
            slot_hold_secs: Some(1235),
            test_pool_wait_secs: Some(12),
            granted_test_threads: Some(4),
            ..AgentJobResultV1::default()
        })
        .compact_view();
        assert_eq!(compact["result"]["slot_hold_secs"], 1235, "{compact}");
        assert_eq!(compact["result"]["test_pool_wait_secs"], 12, "{compact}");
        assert_eq!(compact["result"]["granted_test_threads"], 4, "{compact}");
        let older = job(AgentJobResultV1 {
            exit_code: Some(0),
            slot_wait_secs: Some(30),
            ..AgentJobResultV1::default()
        })
        .compact_view();
        assert_eq!(older["result"]["slot_wait_secs"], 30, "{older}");
        for key in [
            "slot_hold_secs",
            "test_pool_wait_secs",
            "granted_test_threads",
        ] {
            assert!(older["result"].get(key).is_none(), "{key}: {older}");
        }
    }

    #[test]
    fn a_real_sized_finished_scoped_test_receipt_stays_under_the_bound() {
        let receipt = big_receipt();
        let full = serde_json::to_string(&job(AgentJobResultV1 {
            exit_code: Some(0),
            receipt: Some(receipt.clone()),
            detail: Some("z".repeat(60_000)),
            ..AgentJobResultV1::default()
        }))
        .unwrap();
        assert!(
            full.len() > 100_000,
            "fixture is receipt-sized: {}",
            full.len()
        );
        let compact = job(AgentJobResultV1 {
            exit_code: Some(0),
            receipt: Some(receipt),
            detail: Some("z".repeat(60_000)),
            ..AgentJobResultV1::default()
        })
        .compact_view();
        let text = compact.to_string();
        assert!(text.len() < 20_000, "compact view is {} chars", text.len());
        assert!(text.len() < full.len() / 10);
    }

    /// #5962: `fields:"summary"` of a receipt-sized red job carries the verdict
    /// fields a worker reads and is far smaller than the whole job.
    #[test]
    fn the_summary_view_carries_the_verdict_fields_and_is_far_smaller_than_full_5962() {
        let mut receipt = big_receipt();
        receipt["ok"] = json!(false);
        receipt["exit_code"] = json!(1);
        receipt["failure_class"] = json!("new_test_failures");
        let new_failure =
            json!({"package": "rsid", "kind": "lib", "target": "rsid", "test": "a::b::t1"});
        receipt["new_failures"] = json!([new_failure]);
        receipt["failures"] = json!([new_failure]);
        receipt["baseline_reds"] =
            json!([{"package": "rsid", "kind": "lib", "target": "rsid", "test": "old::red"}]);
        receipt["packages"][0]["status"] = json!("failed");
        receipt["packages"][0]["phase"] = json!("test_failed");
        receipt["baseline_comparison"] = json!({"status": "complete", "blob": "y".repeat(10_000)});
        let build = || {
            job(AgentJobResultV1 {
                exit_code: Some(1),
                failure_class: Some("new_test_failures".into()),
                failing_tests: vec!["rsid a::b::t1".into()],
                receipt: Some(receipt.clone()),
                detail: Some("z".repeat(60_000)),
                ..AgentJobResultV1::default()
            })
        };
        let job = build();
        let full = job.render_view(AgentJobFieldsV1::Full).unwrap();
        let summary = job.render_view(AgentJobFieldsV1::Summary).unwrap();
        assert_eq!(
            full,
            serde_json::to_value(&job).unwrap(),
            "default stays full"
        );
        let result = &summary["result"];
        assert_eq!(summary["view"], "summary");
        assert_eq!(result["exit_code"], 1);
        assert_eq!(result["failure_class"], "new_test_failures");
        assert_eq!(result["failing_tests"], json!(["rsid a::b::t1"]));
        let receipt = &result["receipt"];
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["head"], "abc123def4567890");
        assert_eq!(receipt["failure_class"], "new_test_failures");
        assert_eq!(
            receipt["baseline_comparison"],
            json!({"status": "complete"})
        );
        assert_eq!(receipt["new_failures"], json!([new_failure]));
        assert_eq!(receipt["baseline_reds"][0]["test"], "old::red");
        let packages = receipt["packages"].as_array().unwrap();
        assert_eq!(packages.len(), 60);
        assert_eq!(
            packages[0],
            json!({"package": "pkg-0", "status": "failed", "phase": "test_failed"})
        );
        assert_eq!(packages[1], json!({"package": "pkg-1", "status": "passed"}));
        assert!(result.get("detail").is_none());
        assert!(receipt.get("filters").is_none());
        let (full_len, summary_len) = (full.to_string().len(), summary.to_string().len());
        assert!(full_len > 100_000, "fixture is receipt-sized: {full_len}");
        assert!(summary_len < 4_000, "summary is {summary_len} chars");
        assert!(summary_len < full_len / 25);
        assert!(summary_len <= job.compact_view().to_string().len());
    }

    #[test]
    fn the_wake_receipt_of_a_huge_receipt_is_bounded_and_keeps_the_verdict() {
        let mut receipt = big_receipt();
        receipt["ok"] = json!(false);
        receipt["failure_class"] = json!("test_failed");
        receipt["failures"] = (0..300)
            .map(|n| json!({"package": "p", "kind": "test", "test": format!("t{n}"), "log": "x".repeat(2000)}))
            .collect();
        receipt["filters_not_run"] = json!((0..2000).map(|n| format!("f{n}")).collect::<Vec<_>>());
        receipt["compiled_ok"] = json!(["store-02"]);
        assert!(receipt.to_string().len() > 100_000);
        let wake = wake_receipt(&receipt);
        let text = wake.to_string();
        assert!(text.len() <= WAKE_RECEIPT_MAX_BYTES + 400, "{}", text.len());
        assert_eq!(wake["ok"], false);
        assert_eq!(wake["head"], "abc123def4567890");
        assert_eq!(wake["failure_class"], "test_failed");
        assert_eq!(wake["failures"][0]["test"], "t0");
        assert_eq!(wake["compiled_ok"], json!(["store-02"]));
        let dropped = wake["receipt_dropped"].to_string();
        assert!(dropped.contains("filters_not_run"), "{dropped}");
        assert!(dropped.contains("tool"), "{dropped}");
    }

    #[test]
    fn the_compact_receipt_keeps_the_verdict_fields_a_worker_reads() {
        let compact = compact_receipt(&big_receipt());
        assert_eq!(compact["ok"], true);
        assert_eq!(compact["exit_code"], 0);
        assert_eq!(compact["base"], "origin/rolling");
        assert_eq!(compact["head"], "abc123def4567890");
        assert_eq!(compact["merges_cleanly_onto_rolling"], true);
        assert_eq!(compact["new_failures"], json!([]));
        assert_eq!(compact["baseline_reds"], json!([]));
        assert_eq!(compact["warnings"], json!({"status": "ok"}));
        let packages = compact["packages"].as_array().unwrap();
        assert_eq!(packages.len(), 60);
        assert_eq!(
            packages[3],
            json!({"package": "pkg-3", "status": "passed", "completed": 103})
        );
        assert!(compact.get("filters").is_none());
        assert!(compact.get("tool").is_none());
    }

    /// #6814: a selected filter the box cut to 0 executed stays visible in the
    /// compact view and the wake, not only in the full receipt.
    #[test]
    fn the_compact_receipt_and_wake_keep_selected_not_run_6814() {
        let mut receipt = big_receipt();
        let cut = json!({"filters": 1, "tests": 207,
            "named": [{"filter": "rsid=test:it", "selected": 207, "executed": 0}]});
        receipt["selected_not_run"] = cut.clone();
        assert_eq!(compact_receipt(&receipt)["selected_not_run"], cut);
        let small = json!({"schema": 1, "ok": true, "exit_code": 0, "selected_not_run": cut});
        assert_eq!(wake_receipt(&small)["selected_not_run"], cut);
    }

    #[test]
    fn the_compact_receipt_tells_a_deferred_dependency_from_a_changed_package_that_ran_nothing() {
        let compact = compact_receipt(&json!({
            "ok": false,
            "packages": [
                {"package": "rsid-store", "status": "not run", "phase": "time_box_expired"},
                {"package": "rsid-ops", "status": "failed", "phase": "changed_package_zero_tests"},
            ],
            "test_execution": [
                {"package": "rsid-store", "status": "satisfied", "reason": "dependency_only", "completed": 0,
                 "test_targets": null, "remediation": null},
                {"package": "rsid-ops", "status": "failed", "reason": "changed_package_zero_tests", "completed": 0,
                 "test_targets": 3, "remediation": "Select a nonempty test filter"},
            ],
        }));
        let entries = compact["test_execution"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["reason"], "dependency_only");
        assert_eq!(entries[0]["status"], "satisfied");
        assert_eq!(entries[1]["reason"], "changed_package_zero_tests");
        assert_eq!(entries[1]["remediation"], "Select a nonempty test filter");
        assert!(entries[1].get("test_targets").is_none());
    }

    #[test]
    fn red_lists_are_bounded_and_say_how_many_were_cut() {
        let failures: Vec<Value> = (0..COMPACT_MAX_FAILURES + 7)
            .map(|n| json!({"package": "rsid", "kind": "lib", "target": "rsid", "test": format!("t{n}"), "extra": "x"}))
            .collect();
        let compact = compact_receipt(&json!({
            "ok": false, "new_failures": failures, "failures": failures, "baseline_reds": null,
        }));
        let kept = compact["new_failures"].as_array().unwrap();
        assert_eq!(kept.len(), COMPACT_MAX_FAILURES);
        assert_eq!(
            kept[0],
            json!({"package": "rsid", "kind": "lib", "target": "rsid", "test": "t0"})
        );
        assert_eq!(compact["new_failures_omitted"], 7);
        assert_eq!(compact["failures_omitted"], 7);
        // null means "not measured" and stays null.
        assert_eq!(compact["baseline_reds"], Value::Null);
    }

    #[test]
    fn the_residual_tap_suites_keep_their_verdict_and_case_counts() {
        let compact = compact_receipt(&json!({"ok": true, "residual": [{
            "lane": "residual", "test_file": "scripts/tests/test_cargo_slot.sh", "runner": "bash",
            "status": "passed", "completed": true, "executed_tests": 36, "failed_tests": 0,
            "skipped_tests": 0, "tap_violations": 0, "exit_code": 0, "log": "/tmp/r.log",
        }]}));
        assert_eq!(
            compact["residual"],
            json!([{
                "test_file": "scripts/tests/test_cargo_slot.sh", "runner": "bash",
                "status": "passed", "completed": true, "executed_tests": 36,
                "failed_tests": 0, "skipped_tests": 0, "exit_code": 0,
            }])
        );
        // The Python bridge writes the same lane as `python`; the view names it `residual`.
        let bridge = compact_receipt(&json!({"python": [{
            "test_file": "scripts/tests/test_scoped_test.py", "status": "passed",
        }]}));
        assert_eq!(
            bridge["residual"][0]["test_file"],
            "scripts/tests/test_scoped_test.py"
        );
    }

    #[test]
    fn a_failed_package_keeps_its_phase_and_a_cut_diagnostic() {
        let compact = compact_receipt(&json!({"packages": [{
            "package": "rsi", "status": "failed", "completed": 0, "phase": "build_failed",
            "diagnostic": "e".repeat(5_000), "log": "/tmp/x.log",
        }]}));
        let entry = &compact["packages"][0];
        assert_eq!(entry["phase"], "build_failed");
        assert_eq!(
            entry["diagnostic"].as_str().unwrap().chars().count(),
            COMPACT_MAX_DIAGNOSTIC_CHARS
        );
        assert!(entry.get("log").is_none());
    }

    #[test]
    fn the_request_defaults_to_full_and_accepts_only_the_three_views() {
        use crate::agent_control_schema::AgentControlVerbV1;
        use crate::agent_jobs::{AgentGetJobRequestV1, AgentJobFieldsV1};
        let id = Uuid::nil().to_string();
        let plain: AgentGetJobRequestV1 = serde_json::from_value(json!({"job_id": id})).unwrap();
        assert_eq!(plain.fields, AgentJobFieldsV1::Full);
        let compact: AgentGetJobRequestV1 =
            serde_json::from_value(json!({"job_id": id, "fields": "compact"})).unwrap();
        assert_eq!(compact.fields, AgentJobFieldsV1::Compact);
        let summary: AgentGetJobRequestV1 =
            serde_json::from_value(json!({"job_id": id, "fields": "summary"})).unwrap();
        assert_eq!(summary.fields, AgentJobFieldsV1::Summary);
        let bad = json!({"job_id": id, "fields": "tiny"});
        assert!(serde_json::from_value::<AgentGetJobRequestV1>(bad.clone()).is_err());
        assert!(AgentControlVerbV1::GetJob.validate_params(&bad).is_err());
        assert!(
            AgentControlVerbV1::GetJob
                .validate_params(&json!({"job_id": id, "fields": "compact"}))
                .is_ok()
        );
    }

    #[test]
    fn the_request_accepts_a_bounded_log_window_8165() {
        use crate::agent_control_schema::AgentControlVerbV1;
        use crate::agent_jobs::{AgentGetJobRequestV1, JOB_LOG_WINDOW_MAX_BYTES};
        let id = Uuid::nil().to_string();
        let ask = json!({"job_id": id, "log": {"offset": 10, "limit": 1_000_000}});
        assert!(AgentControlVerbV1::GetJob.validate_params(&ask).is_ok());
        let request: AgentGetJobRequestV1 = serde_json::from_value(ask).unwrap();
        let window = request.log.unwrap();
        assert_eq!(window.offset, 10);
        assert_eq!(window.byte_limit(), JOB_LOG_WINDOW_MAX_BYTES as usize);
        let plain: AgentGetJobRequestV1 = serde_json::from_value(json!({"job_id": id})).unwrap();
        assert!(plain.log.is_none());
        let bad = json!({"job_id": id, "log": {"path": "/etc/passwd"}});
        assert!(AgentControlVerbV1::GetJob.validate_params(&bad).is_err());
    }

    #[test]
    fn the_job_envelope_keeps_state_and_names_what_it_dropped() {
        let mut view = job(AgentJobResultV1 {
            exit_code: Some(1),
            failing_tests: (0..COMPACT_MAX_FAILURES + 3)
                .map(|n| format!("t{n}"))
                .collect(),
            failing_tests_omitted: 2,
            detail: Some("é".repeat(COMPACT_MAX_DETAIL_CHARS + 50)),
            source_head: Some("abc".into()),
            ..AgentJobResultV1::default()
        })
        .compact_view();
        assert_eq!(view["view"], "compact");
        assert_eq!(view["state"], "succeeded");
        assert_eq!(view["log_path"], "/tmp/x.log");
        assert!(view.get("params").is_none());
        assert!(view.get("cwd").is_none());
        let result = view["result"].as_object_mut().unwrap();
        assert_eq!(
            result["failing_tests"].as_array().unwrap().len(),
            COMPACT_MAX_FAILURES
        );
        assert_eq!(result["failing_tests_omitted"], 5);
        assert_eq!(
            result["detail"].as_str().unwrap().chars().count(),
            COMPACT_MAX_DETAIL_CHARS
        );
        assert_eq!(result["dropped"], json!(["source_head"]));
    }

    #[test]
    fn every_view_and_a_stored_row_keep_the_release_toolchain_or_why_not_7843() {
        use crate::agent_jobs::ReleaseToolchainV1;
        let named = ReleaseToolchainV1 {
            rustc: "rustc 1.98.0-nightly (ab12)".into(),
            cargo: "cargo 1.98.0-nightly (c4f0 2026-07-01)".into(),
        };
        for (toolchain, why) in [
            (Some(named), None),
            (None, Some("rustc -vV exited 1".to_string())),
        ] {
            let result = AgentJobResultV1 {
                toolchain: Some(toolchain.clone()),
                toolchain_unavailable: why.clone(),
                ..AgentJobResultV1::default()
            };
            let stored = serde_json::to_value(&result).unwrap();
            assert_eq!(
                serde_json::from_value::<AgentJobResultV1>(stored).unwrap(),
                result
            );
            let job = job(result);
            for fields in [
                AgentJobFieldsV1::Full,
                AgentJobFieldsV1::Compact,
                AgentJobFieldsV1::Summary,
            ] {
                let view = job.render_view(fields).unwrap();
                let result = view["result"].as_object().unwrap();
                assert_eq!(result.get("toolchain"), Some(&json!(toolchain)), "{view}");
                assert_eq!(
                    result.get("toolchain_unavailable"),
                    why.as_ref().map(|why| json!(why)).as_ref(),
                    "{view}"
                );
            }
        }
    }

    #[test]
    fn compact_job_keeps_daemon_fallback_provenance() {
        use crate::agent_jobs::{BehindRollingV1, ScopedToolProvenanceV1, ScopedToolSource};
        let used = "a".repeat(40);
        let rolling = "b".repeat(40);
        let view = job(AgentJobResultV1 {
            receipt: Some(json!({"ok": true, "tool": {"behind_rolling": "untrusted"}})),
            scoped_tool: Some(ScopedToolProvenanceV1 {
                source: ScopedToolSource::Rolling,
                path: "/tool".into(),
                rev: Some(used.clone()),
                files: vec![],
                behind_rolling: Some(BehindRollingV1 {
                    used_rev: used.clone(),
                    rolling_rev: rolling.clone(),
                }),
            }),
            ..AgentJobResultV1::default()
        })
        .compact_view();
        assert_eq!(
            view["result"]["behind_rolling"],
            json!({"used_rev": used, "rolling_rev": rolling})
        );
        assert!(
            view["result"]["provenance_notice"]
                .as_str()
                .unwrap()
                .contains("Standalone receipts and logs")
        );
        assert_eq!(view["result"]["dropped"], json!(["scoped_tool"]));
    }

    /// hub #3889: the default listing row carries no `result` payload but the
    /// state, exit code and receipt head; `fields:"full"` is unchanged.
    #[test]
    fn the_listing_row_drops_the_result_and_keeps_the_verdict_fields() {
        use crate::agent_jobs::{
            AgentJobListFieldsV1, AgentListJobsRequestV1, AgentListJobsResultV1,
        };
        let result = AgentJobResultV1 {
            exit_code: Some(0),
            receipt: Some(big_receipt()),
            detail: Some("z".repeat(60_000)),
            refusal: Some("job_cancelled".into()),
            ..AgentJobResultV1::default()
        };
        let listed = AgentListJobsResultV1 {
            jobs: vec![job(result)],
        };
        let full_job = serde_json::to_value(&listed.jobs[0]).unwrap();

        assert_eq!(
            serde_json::from_value::<AgentListJobsRequestV1>(json!({}))
                .unwrap()
                .fields,
            AgentJobListFieldsV1::Compact
        );
        let compact = listed.render(AgentJobListFieldsV1::Compact);
        let text = compact.to_string();
        assert!(
            text.len() < 1_000,
            "compact listing is {} chars",
            text.len()
        );
        let row = &compact["jobs"][0];
        assert!(row.get("result").is_none());
        assert_eq!(row["state"], "succeeded");
        assert_eq!(row["exit_code"], 0);
        assert_eq!(row["receipt_head"], "abc123def4567890");
        assert_eq!(row["refusal"], "job_cancelled");
        assert_eq!(row["wake"], "owner");
        assert_eq!(row["log_path"], "/tmp/x.log");

        let full = listed.render(AgentJobListFieldsV1::Full);
        assert_eq!(full["jobs"][0], full_job);
        assert!(full["jobs"][0]["result"]["receipt"].is_object());
    }

    /// #1025: the compact view carries each failed test's bounded excerpt and the
    /// excerpts of tests that never reached a verdict, and a wake that cannot fit
    /// them keeps the failure names.
    #[test]
    fn the_compact_view_shows_bounded_excerpts_and_the_wake_stays_bounded() {
        let long = format!("{}end of output\n", "x".repeat(5000));
        let mut receipt = big_receipt();
        receipt["ok"] = json!(false);
        receipt["failures"] = (0..40)
            .map(|n| {
                json!({"package": "p", "kind": "lib", "target": "p", "test": format!("t{n}"),
                "excerpt": {"status": "FAILED", "timed_out": false, "truncated": true,
                            "panic": "thread 't' panicked at src/lib.rs:1:1:", "text": long}})
            })
            .collect();
        receipt["packages"] = json!([{"package": "p", "status": "failed", "completed": 1,
            "phase": "timed_out", "excerpts": (0..5).map(|n| json!({
                "test": format!("hang{n}"), "state": "unfinished", "status": "unfinished",
                "timed_out": true, "truncated": false, "text": long})).collect::<Vec<_>>()}]);
        let compact = compact_receipt(&receipt);
        let first = &compact["failures"][0]["excerpt"];
        assert_eq!(first["status"], "FAILED");
        assert_eq!(first["panic"], "thread 't' panicked at src/lib.rs:1:1:");
        let text = first["text"].as_str().unwrap();
        assert_eq!(text.chars().count(), COMPACT_MAX_EXCERPT_CHARS);
        assert!(text.ends_with("end of output\n"));
        assert_eq!(
            compact["failures"].as_array().unwrap().len(),
            COMPACT_MAX_FAILURES
        );
        let hang = &compact["packages"][0]["excerpts"];
        assert_eq!(hang.as_array().unwrap().len(), COMPACT_MAX_PACKAGE_EXCERPTS);
        assert_eq!(hang[0]["timed_out"], true);
        assert_eq!(compact["packages"][0]["excerpts_omitted"], 2);
        let wake = wake_receipt(&receipt);
        assert!(wake.to_string().len() <= WAKE_RECEIPT_MAX_BYTES + 400);
        assert_eq!(wake["failures"][0]["test"], "t0");
        // An excerpt shorter than the compact view's, or gone, is named: never
        // silently lost (#1025, #7121). The package keeps its phase either way.
        let kept = wake["failures"][0]["excerpt"]["text"]
            .as_str()
            .map_or(0, |text| text.chars().count());
        let named = wake["receipt_dropped"].to_string().contains("excerpt");
        assert!(
            named || kept == COMPACT_MAX_EXCERPT_CHARS,
            "an excerpt is kept whole or named as cut, never silently lost: {wake}"
        );
        assert_eq!(wake["packages"][0]["phase"], "timed_out", "{wake}");
    }

    /// A red receipt shaped like the hub #7121 case: one failure excerpt and several
    /// hang excerpts in `packages[]`, over the wake bound with them and well under it
    /// without. `excerpts` is the number of hang excerpts, `failures` the failures
    /// (each with an excerpt).
    fn red_receipt_with_excerpts(failures: usize, packages: usize, excerpts: usize) -> Value {
        let text = format!("{}end of output\n", "x".repeat(2_000));
        let panic = format!(
            "thread 't' panicked at src/lib.rs:1:1: | {}",
            "m".repeat(400)
        );
        let excerpt = |test: String, state: &str| {
            json!({"test": test, "state": state, "status": state, "timed_out": true,
                   "truncated": true, "panic": panic, "text": text})
        };
        let names: Vec<Value> = (0..failures)
            .map(|n| json!({"package": "p0", "kind": "lib", "target": "p0", "test": format!("t{n}")}))
            .collect();
        json!({
            "schema": 1, "ok": false, "exit_code": 1, "base": "origin/rolling",
            "head": "abc123def4567890", "merges_cleanly_onto_rolling": true,
            "failure_class": "new_test_failures", "run_tests": 41,
            "new_failures": names, "baseline_reds": [],
            "failures": names.iter().enumerate().map(|(n, name)| {
                let mut failure = name.clone();
                failure["excerpt"] = excerpt(format!("t{n}"), "failed");
                failure
            }).collect::<Vec<_>>(),
            "packages": (0..packages).map(|p| json!({
                "package": format!("p{p}"), "status": "failed", "completed": 1,
                "phase": "timed_out",
                "excerpts": (0..excerpts).map(|n| excerpt(format!("hang{n}"), "unfinished"))
                    .collect::<Vec<_>>()})).collect::<Vec<_>>(),
        })
    }

    /// Hub #7121 (1): `wake_receipt` stripped `failures[].excerpt` only after it had
    /// dropped the extras and then every non-verdict array, so a red run whose
    /// excerpts alone overflowed the wake lost `packages[]` (the phase and the hang
    /// excerpt) and kept the failure's. Excerpts now shrink first.
    #[test]
    fn a_wake_shortens_excerpts_before_it_drops_extras_or_packages_7121() {
        let receipt = red_receipt_with_excerpts(1, 1, 3);
        assert!(
            compact_receipt(&receipt).to_string().len() > WAKE_RECEIPT_MAX_BYTES,
            "the excerpts alone overflow the wake bound"
        );
        let wake = wake_receipt(&receipt);
        assert!(
            wake.to_string().len() <= WAKE_RECEIPT_MAX_BYTES + 400,
            "{wake}"
        );
        assert_eq!(wake["packages"][0]["phase"], "timed_out", "{wake}");
        assert_eq!(
            wake["run_tests"], 41,
            "an extra outlives the excerpts: {wake}"
        );
        let failure = &wake["failures"][0]["excerpt"];
        let hangs = wake["packages"][0]["excerpts"].as_array().unwrap();
        assert_eq!(hangs.len(), 3, "{wake}");
        for excerpt in hangs.iter().chain([failure]) {
            let text = excerpt["text"].as_str().unwrap();
            assert_eq!(text.chars().count(), WAKE_EXCERPT_CHARS, "{excerpt}");
            assert!(text.ends_with("end of output\n"), "{excerpt}");
            let panic = excerpt["panic"].as_str().unwrap();
            assert_eq!(panic.chars().count(), WAKE_EXCERPT_CHARS, "{excerpt}");
            assert!(panic.starts_with("thread 't' panicked at"), "{excerpt}");
        }
        let dropped = wake["receipt_dropped"].to_string();
        assert!(dropped.contains("excerpt text (shortened)"), "{dropped}");
        assert!(!dropped.contains("packages"), "{dropped}");
        assert!(!dropped.contains("run_tests"), "{dropped}");
    }

    /// When even the short excerpts overflow, they go (named) and the packages keep
    /// their phase, with `excerpts_omitted` counting every excerpt the wake lacks.
    #[test]
    fn a_wake_strips_excerpts_before_it_drops_packages_when_shortening_is_not_enough_7121() {
        let receipt = red_receipt_with_excerpts(5, 5, 5);
        let wake = wake_receipt(&receipt);
        assert!(
            wake.to_string().len() <= WAKE_RECEIPT_MAX_BYTES + 400,
            "{wake}"
        );
        assert_eq!(wake["run_tests"], 41, "{wake}");
        for failure in wake["failures"].as_array().unwrap() {
            assert!(failure.get("excerpt").is_none(), "{wake}");
        }
        let packages = wake["packages"].as_array().unwrap();
        assert_eq!(packages.len(), 5, "{wake}");
        for package in packages {
            assert_eq!(package["phase"], "timed_out", "{wake}");
            assert!(package.get("excerpts").is_none(), "{wake}");
            assert_eq!(
                package["excerpts_omitted"], 5,
                "all five are not shown: {wake}"
            );
        }
        let dropped = wake["receipt_dropped"].to_string();
        assert!(dropped.contains("failures[].excerpt"), "{dropped}");
        assert!(dropped.contains("packages[].excerpts"), "{dropped}");
    }

    /// A package's `excerpts_omitted` can come from test output, so adding what the
    /// wake strips must not overflow (a panic in debug and test builds, a wrap in
    /// release; hub #7138).
    #[test]
    fn stripping_excerpts_saturates_a_forged_omitted_count_7138() {
        let mut compact = json!({"packages": [
            {"package": "p", "excerpts_omitted": u64::MAX, "excerpts": [{"test": "a"}]},
            {"package": "q", "excerpts_omitted": 4, "excerpts": [{"test": "a"}, {"test": "b"}]},
        ]})
        .as_object()
        .unwrap()
        .clone();
        assert!(strip_excerpts(&mut compact));
        assert_eq!(compact["packages"][0]["excerpts_omitted"], u64::MAX);
        assert_eq!(compact["packages"][1]["excerpts_omitted"], 6);
        assert!(compact["packages"][0].get("excerpts").is_none());
    }

    /// A receipt that fits, or whose excerpts are already short, is left alone.
    #[test]
    fn a_wake_that_fits_keeps_its_excerpts_whole_7121() {
        let mut receipt = red_receipt_with_excerpts(1, 1, 0);
        receipt["failures"][0]["excerpt"]["text"] = json!("short\n");
        receipt["failures"][0]["excerpt"]["panic"] = json!("panicked at x.rs:1:1:");
        let wake = wake_receipt(&receipt);
        assert_eq!(wake["failures"][0]["excerpt"]["text"], "short\n");
        assert_eq!(
            wake["failures"][0]["excerpt"]["panic"],
            "panicked at x.rs:1:1:"
        );
        assert!(wake.get("receipt_dropped").is_none(), "{wake}");
    }

    #[test]
    fn compact_and_summary_views_keep_retry_of_and_interruption_7313() {
        let prior = Uuid::new_v4();
        let interruption = crate::agent_jobs::JobInterruptionV1 {
            job_id: prior,
            refusal: crate::agent_jobs::JOB_HOST_RESTARTED.into(),
            failure_class: crate::agent_jobs::FAILURE_CLASS_HOST_RESTART.into(),
            booted_at: "2026-12-15T12:00:00Z".into(),
            boot_id: Some("boot-abc".into()),
            last_activity_at: Some("2026-12-15T11:55:00Z".into()),
            detail: Some("host restarted".into()),
        };
        let item = job(AgentJobResultV1 {
            exit_code: Some(0),
            retry_of: Some(prior),
            interruption: Some(interruption.clone()),
            ..AgentJobResultV1::default()
        });
        for view in [item.compact_view(), item.summary_view()] {
            assert_eq!(view["result"]["retry_of"], json!(prior));
            assert_eq!(view["result"]["interruption"], json!(interruption));
        }
    }
}
