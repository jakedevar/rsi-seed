//! What one landing-gate test command executed, per package (#5635 slice 3).
//!
//! The lander records one small JSON value per candidate test run and hands the
//! list to the `landing-zero-floor`'s sibling guard `landing-executed-floor`
//! (the guard crate is not linked here, see `repo_guard_call`). Only counts and
//! the covered package names cross that boundary, never the command line. The
//! argument-file transport in `repo_guard_call` also handles a large run count
//! without reaching a command-line limit (#5855).
//!
//! Evidence, in order of strength:
//! * nextest outcome lines (`PASS [ 0.1s] (3/9) rsid mod::test`) name the
//!   package through their binary id, so a command shared by `rsid` and
//!   `rsid-store` credits each package only with the tests it ran;
//! * libtest `test result:` lines of a command with one `-p` package, or of a
//!   unit-test binary named like a covered package;
//! * anything else is `unattributed`: the run is marked not `attributed`, which
//!   the guard reads as "unknown", never as "zero".

use crate::integration::{GuardCommand, GuardCommandReport};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The rsid shard script runs the library tests of these packages.
const SHARD_SCRIPT: &str = "scripts/run-rsid-test-shards.sh";
const SHARD_PACKAGES: [&str; 2] = ["rsid", "rsid-store"];

/// Packages a gate command runs tests of: `cargo test|nextest -p X`, or the
/// rsid shard script. Empty for any other command (a check, a workspace run).
#[must_use]
pub fn covered_packages(program: &str, args: &[String]) -> Vec<String> {
    if desktop_command(program, args) {
        return vec!["desktop".into()];
    }
    if program == SHARD_SCRIPT {
        return SHARD_PACKAGES.map(str::to_owned).to_vec();
    }
    if !args.first().is_some_and(|a| a == "test" || a == "nextest") {
        return Vec::new();
    }
    let named = args
        .windows(2)
        .filter(|w| w[0] == "-p" || w[0] == "--package")
        .map(|w| w[1].clone());
    named.collect::<BTreeSet<_>>().into_iter().collect()
}

fn desktop_command(program: &str, args: &[String]) -> bool {
    std::path::Path::new(program)
        .file_stem()
        .is_some_and(|p| p == "seed-repo-guard")
        && args.first().is_some_and(|a| a == "desktop-test-gate")
        && args.iter().any(|a| a == "--landing")
        && args.iter().any(|a| a == "--run")
}

/// Only the final typed result of the trusted desktop runner credits desktop.
/// Rust summaries printed by its native subprocess cannot masquerade as npm.
fn desktop_count(report: &GuardCommandReport) -> (BTreeMap<String, u64>, bool) {
    let result = report
        .stdout_tail
        .lines()
        .last()
        .and_then(|s| s.strip_prefix("DESKTOP_LANE_RESULT "))
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let count = result
        .filter(|r| r["lane"] == "desktop" && r["status"] == "passed")
        .and_then(|r| {
            let npm = r["npm_tests"].as_u64()?;
            let cargo = r["cargo_tests"].as_u64()?;
            let total = npm.checked_add(cargo)?;
            (npm > 0 && cargo > 0 && r["executed_tests"].as_u64() == Some(total)).then_some(total)
        });
    if report.status == crate::integration::GuardStatus::Passed
        && !report.output_truncated
        && let Some(count) = count
    {
        return (BTreeMap::from([("desktop".into(), count)]), true);
    }
    (BTreeMap::new(), false)
}

fn normalized(name: &str) -> String {
    name.replace('-', "_")
}

/// The outcome of one nextest result line: `(package, test)`.
fn nextest_outcome(line: &str) -> Option<(String, String)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let status = words.first()?;
    // nextest's reporter/displayer::status_str and write_status_line_prefix:
    // terminal results include leaky/slow successes and completed retry attempts.
    let done = matches!(
        *status,
        "PASS"
            | "FAIL"
            | "FLAKY"
            | "FLKY-FL"
            | "TIMEOUT"
            | "TIMEOUT-PASS"
            | "LEAK"
            | "LEAK-FAIL"
            | "ABORT"
            | "XFAIL"
            | "SLOW"
            | "SLOW+TMPASS"
            | "TRY"
    ) || status.starts_with("SIG");
    if !done {
        return None;
    }
    // Live SLOW/TRY n SLOW/TRMNTG use `[> ...]`; TRY n START uses `[ ]`.
    // Only completed outcomes have a numeric elapsed duration.
    if !line
        .split_once('[')?
        .1
        .trim_start()
        .starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    // After the `[ 0.012s]` timing (it may split into two words) and the optional
    // `(  3/9)` progress counter come the binary id and the test name.
    let after = |words: &[&'_ str], close: char| -> Option<usize> {
        words.iter().position(|w| w.ends_with(close)).map(|i| i + 1)
    };
    let rest = &words[after(&words, ']')?..];
    let rest = match rest.first() {
        Some(w) if w.starts_with('(') => &rest[after(rest, ')')?..],
        _ => rest,
    };
    let (binary, test) = (rest.first()?, rest.get(1)?);
    Some((binary.split("::").next()?.to_owned(), (*test).to_owned()))
}

/// The binary name inside `Running ... (target/debug/deps/<name>-<hash>)`.
fn running_binary(line: &str) -> Option<String> {
    let path = line.trim_start().strip_prefix("Running ")?;
    let inner = path.rsplit_once('(')?.1.strip_suffix(')')?;
    let file = inner.rsplit('/').next()?;
    Some(file.rsplit_once('-')?.0.to_owned())
}

/// `N passed; M failed` of a libtest `test result:` line.
fn libtest_executed(line: &str) -> Option<u64> {
    let rest = line.strip_prefix("test result: ")?;
    let number_before = |word: &str| -> u64 {
        let head = rest.split(word).next().unwrap_or_default();
        head.rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    Some(number_before(" passed") + number_before(" failed"))
}

/// `N` of a complete nextest `Summary [ 0.003s] N tests run: ...` line. A
/// cancelled run prints `N/M tests run`, which is not complete and is `None`.
fn nextest_summary_run(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("Summary [")?;
    let mut words = rest.split_once(']')?.1.split_whitespace();
    let run = words.next()?.parse().ok()?;
    let noun = words.next()?;
    (matches!(noun, "test" | "tests") && words.next()? == "run:").then_some(run)
}

/// One libtest line in stream order: a binary header (`Running ...`,
/// `Doc-tests ...`) naming a covered package or nothing, or a `test result:`.
enum Libtest {
    Header(Option<String>),
    Result(u64),
}

fn libtest_events(stream: &str, by_name: &BTreeMap<String, &String>) -> Vec<Libtest> {
    let owner = |name: &str| Libtest::Header(by_name.get(&normalized(name)).map(|c| (*c).clone()));
    let event = |line: &str| match (running_binary(line), line.strip_prefix("Doc-tests ")) {
        (Some(binary), _) => Some(owner(&binary)),
        (_, Some(name)) => Some(owner(name.trim())),
        _ => libtest_executed(line).map(Libtest::Result),
    };
    stream.lines().map(str::trim).filter_map(event).collect()
}

/// libtest results per package, and whether every result was attributed. One
/// covered package takes every result. Several are told apart by the binary
/// header before each result; cargo prints headers to stderr and libtest prints
/// results to stdout (observed with `cargo test -p a -p b`), so the streams have
/// no common order. A stream holding headers but no result lends them, in order,
/// to the results of a stream without headers (cargo runs one binary at a time
/// and each prints one result). A header left over (a binary that printed no
/// result), a missing one or a capture cut short is unknown, never a count.
fn libtest_counts(
    covers: &[String],
    output: &[&str],
    truncated: bool,
) -> (BTreeMap<String, u64>, bool) {
    let by_name: BTreeMap<String, &String> = covers.iter().map(|c| (normalized(c), c)).collect();
    let streams: Vec<Vec<Libtest>> = output.iter().map(|s| libtest_events(s, &by_name)).collect();
    let has_result = |s: &&Vec<Libtest>| s.iter().any(|e| matches!(e, Libtest::Result(_)));
    let mut apart: std::collections::VecDeque<Option<String>> = streams
        .iter()
        .filter(|s| !has_result(s))
        .flatten()
        .filter_map(|e| match e {
            Libtest::Header(owner) => Some(owner.clone()),
            Libtest::Result(_) => None,
        })
        .collect();
    let (mut counts, mut seen, mut unknown) = (BTreeMap::new(), false, truncated);
    for stream in streams.iter().filter(has_result) {
        let mut current = None::<Option<String>>;
        for event in stream {
            let executed = match event {
                Libtest::Header(owner) => {
                    current = Some(owner.clone());
                    continue;
                }
                Libtest::Result(executed) => *executed,
            };
            seen = true;
            let owner = match (covers, &current) {
                ([only], _) => Some(only.clone()),
                (_, Some(owner)) => owner.clone(),
                _ => apart.pop_front().flatten(),
            };
            unknown |= owner.is_none();
            if let Some(owner) = owner {
                *counts.entry(owner).or_insert(0u64) += executed;
            }
        }
    }
    unknown |= covers.len() > 1 && !apart.is_empty();
    (counts, seen && !unknown)
}

/// Whether any stream holds a libtest `test result:` line.
fn libtest_seen(output: &[&str]) -> bool {
    let mut lines = output.iter().flat_map(|stream| stream.lines());
    lines.any(|line| libtest_executed(line.trim()).is_some())
}

/// Count what `output` (stdout and stderr of the run) executed per package.
///
/// `attributed` is true only for evidence of what ran: nextest outcome lines, a
/// libtest result per named binary, or a complete nextest `Summary` of zero
/// tests run (`--no-tests warn` prints `0 tests run: 0 passed, N skipped` and no
/// outcome line, so that zero is proven, not unknown). Anything else, and any
/// capture that lost its head (`truncated`), is unknown and never a zero.
///
/// It credits no package with a nextest outcome of a test named in
/// `excluded` (#6739 item 2: a QA escape-set test the gate added on top of its
/// selection). Excluded outcomes still count as seen for completeness, so a
/// run of only excluded tests is a proven zero, never unknown.
fn count_excluding(
    covers: &[String],
    output: &[&str],
    truncated: bool,
    excluded: &BTreeSet<String>,
) -> (BTreeMap<String, u64>, bool) {
    let lines = || output.iter().flat_map(|stream| stream.lines());
    let outcomes: BTreeSet<_> = lines().filter_map(nextest_outcome).collect();
    let summaries: Vec<u64> = lines().filter_map(nextest_summary_run).collect();
    if !outcomes.is_empty() {
        let seen = outcomes.len() as u64;
        let mut counts = BTreeMap::new();
        for (package, test) in outcomes {
            if !excluded.contains(&test) {
                *counts.entry(package).or_insert(0u64) += 1;
            }
        }
        // The summary says how many tests ran: fewer outcome lines than that
        // means lines were lost (a cut tail, a quiet status level).
        let complete = !truncated && summaries.iter().sum::<u64>() <= seen;
        return (counts, complete);
    }
    let (counts, attributed) = libtest_counts(covers, output, truncated);
    let proven_zero = !summaries.is_empty() && summaries.iter().all(|run| *run == 0);
    (counts, attributed || (proven_zero && !libtest_seen(output)))
}

/// The record of one candidate test run: `{covers, counts, attributed}`.
#[must_use]
pub fn observe(command: &GuardCommand, report: &GuardCommandReport) -> Value {
    observe_excluding(command, report, &BTreeSet::new())
}

/// [`observe`] crediting no package with a test named in `excluded` (#6739).
#[must_use]
pub fn observe_excluding(
    command: &GuardCommand,
    report: &GuardCommandReport,
    excluded: &BTreeSet<String>,
) -> Value {
    let covers = covered_packages(&command.program, &command.args);
    let streams = [report.stdout_tail.as_str(), report.stderr_tail.as_str()];
    let (counts, attributed) = if desktop_command(&command.program, &command.args) {
        desktop_count(report)
    } else {
        count_excluding(&covers, &streams, report.output_truncated, excluded)
    };
    json!({"covers": covers, "counts": counts, "attributed": attributed})
}

/// The candidate test runs of one landing, scoped to a source identity (#5671).
///
/// One `TestGate` outlives a stale re-gate, which gates a *remade* candidate: a
/// run of the earlier candidate must not satisfy the floor for the new tree.
/// [`begin`](Self::begin) clears the records of a genuinely new gate and keeps
/// them only when the lander's reuse verdict validated them: a reused command
/// is one the advance provably cannot change, and a command that runs again
/// replaces its record. Base runs and isolated retries are never recorded.
#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq, serde::Serialize)]
pub struct ExecutedRuns {
    candidate: String,
    runs: Vec<(String, Value)>,
}

impl ExecutedRuns {
    /// Restore runs only after the lander validates an exact candidate-gate
    /// receipt (tree, base, selection, environment and tool identity). Keep the
    /// current candidate identity: a same-tree retry can have a different SHA.
    pub fn adopt_validated_receipt(&mut self, previous: Self) {
        self.runs = previous.runs;
    }

    /// A gate starts for `candidate`; `reuse` is the lander's validated reuse: a stale re-gate that
    /// keeps the earlier results of the commands it does not run again.
    #[allow(clippy::ref_option)]
    pub fn begin<T>(&mut self, candidate: &str, reuse: &Option<T>) {
        self.candidate = candidate.to_owned();
        if reuse.is_none() {
            self.runs.clear();
        }
    }

    /// Record `command`'s run on the current candidate, replacing its earlier one.
    pub fn record(&mut self, command: &GuardCommand, report: &GuardCommandReport) {
        self.record_excluding(command, report, &BTreeSet::new());
    }

    /// [`record`](Self::record) crediting no package with a test named in
    /// `excluded`: the QA escape-set tests the gate added on top of its
    /// selection never satisfy the floor (#6739 item 2).
    pub fn record_excluding(
        &mut self,
        command: &GuardCommand,
        report: &GuardCommandReport,
        excluded: &BTreeSet<String>,
    ) {
        let key = format!("{}\u{1f}{}", command.program, command.args.join("\u{1f}"));
        let mut run = observe_excluding(command, report, excluded);
        run["source"] = json!(self.candidate);
        self.runs.retain(|(known, _)| *known != key);
        self.runs.push((key, run));
    }

    /// The arguments of the `landing-executed-floor` guard: the diff bounds (`base`
    /// and the current candidate), the
    /// changed packages and the runs' records (`observe` values plus `source`).
    /// Only counts and package names cross the boundary, never a command line.
    #[must_use]
    pub fn floor_args(&self, base: &str, packages: &[String]) -> Vec<String> {
        let runs: Vec<Value> = self.runs.iter().map(|(_, run)| run.clone()).collect();
        vec![
            base.into(),
            self.candidate.clone(),
            packages.join(","),
            Value::Array(runs).to_string(),
        ]
    }

    /// The receipt line naming the evidence's source identity: how many records
    /// ran on the current candidate and how many are reuse-validated carry-overs.
    #[must_use]
    pub fn evidence(&self) -> String {
        let current = json!(self.candidate);
        let fresh = self
            .runs
            .iter()
            .filter(|(_, r)| r["source"] == current)
            .count();
        let reused = self.runs.len() - fresh;
        format!(
            "executed_evidence=candidate:{} fresh={fresh} reused={reused}",
            self.candidate
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn count(
        covers: &[String],
        output: &[&str],
        truncated: bool,
    ) -> (BTreeMap<String, u64>, bool) {
        count_excluding(covers, output, truncated, &BTreeSet::new())
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn covered_packages_follow_the_test_commands_and_the_shard_script() {
        let nextest = strings(&["nextest", "run", "-p", "rsid", "-p", "rsid-store", "--lib"]);
        assert_eq!(
            covered_packages("cargo", &nextest),
            ["rsid", "rsid-store"].map(str::to_owned)
        );
        assert_eq!(
            covered_packages(SHARD_SCRIPT, &strings(&["shard", "store-01"])).len(),
            2
        );
        assert!(covered_packages("cargo", &strings(&["check", "-p", "rsid"])).is_empty());
        assert!(covered_packages("cargo", &strings(&["test", "--workspace"])).is_empty());
    }

    #[test]
    fn a_shared_nextest_command_credits_only_the_package_whose_tests_ran() {
        let covers = strings(&["rsid", "rsid-store"]);
        let output = "        PASS [   0.012s] (  1/3) rsid session::a\n        PASS [ 10.012s] (2/3) rsid session::b\n        FAIL [   0.010s] (3/3) rsid session::c\n        FAIL [   0.010s] rsid session::c\n     Summary [  11.0s] 3 tests run: 2 passed, 1 failed, 0 skipped\n";
        let (counts, attributed) = count(&covers, &[output, ""], false);
        assert!(attributed);
        assert_eq!(counts.get("rsid"), Some(&3), "a repeated line counts once");
        assert_eq!(counts.get("rsid-store"), None, "rsid-store ran nothing");
        let (counts, _) = count(
            &covers,
            &["        PASS [   0.004s] (1/1) rsid-store::bin/tool store::x\n"],
            false,
        );
        assert_eq!(counts.get("rsid-store"), Some(&1));
    }

    /// #6739 item 2: a QA escape-set test that ran in the shared rsid run
    /// credits no package; a run of only escape tests is a proven zero for
    /// the package, never unknown and never a pass of the floor.
    #[test]
    fn an_escape_test_outcome_credits_no_package_6739() {
        let covers = strings(&["rsid", "rsid-store"]);
        let excluded = BTreeSet::from(["store::tests::qa_red".to_owned()]);
        let output = "PASS [ 0.012s] (1/2) rsid session::a\n\
                      PASS [ 0.010s] (2/2) rsid-store store::tests::qa_red\n\
                      Summary [ 1.0s] 2 tests run: 2 passed, 0 skipped\n";
        let (counts, attributed) = count_excluding(&covers, &[output], false, &excluded);
        assert!(attributed);
        assert_eq!(counts, BTreeMap::from([("rsid".into(), 1)]));
        let only = "PASS [ 0.010s] (1/1) rsid-store store::tests::qa_red\n\
                    Summary [ 1.0s] 1 test run: 1 passed, 0 skipped\n";
        let (counts, attributed) = count_excluding(&covers, &[only], false, &excluded);
        assert!(attributed, "a proven zero, not unknown");
        assert!(counts.is_empty(), "{counts:?}");
        // Without the exclusion the same run credits rsid-store (as before).
        let (counts, _) = count(&covers, &[only], false);
        assert_eq!(counts.get("rsid-store"), Some(&1));
    }

    #[test]
    fn a_shared_nextest_command_credits_a_package_with_only_a_leaky_pass() {
        let covers = covered_packages(
            "cargo",
            &strings(&["nextest", "run", "-p", "rsid", "-p", "rsid-store", "--lib"]),
        );
        let output = "PASS [ 0.012s] (1/2) rsid session::a\n\
                      LEAK [ 0.203s] (2/2) rsid-store store::a\n\
                      LEAK [ 0.203s] rsid-store store::a\n\
                      SKIP [       ] rsid-store store::ignored\n";
        let (counts, attributed) = count(&covers, &[output], false);
        assert!(attributed);
        assert_eq!(
            counts,
            BTreeMap::from([("rsid".into(), 1), ("rsid-store".into(), 1)])
        );
    }

    #[test]
    fn nextest_terminal_statuses_count_but_skips_and_live_progress_do_not() {
        // Cross-checked with nextest's status_line_all_variants reporter snapshot.
        for status in [
            "PASS",
            "LEAK",
            "LEAK-FAIL",
            "FAIL",
            "FAIL + LEAK",
            "XFAIL",
            "ABORT",
            "ABORT SIG 99",
            "SIGSEGV",
            "TIMEOUT",
            "TIMEOUT-PASS",
            "SLOW",
            "SLOW + LEAK",
            "SLOW+TMPASS",
            "FLAKY 2/2",
            "FLKY-FL 2/2",
            "TRY 2 PASS",
            "TRY 2 FAIL",
            "TRY 2 FL+LK",
            "TRY 2 LKFAIL",
            "TRY 2 TMPASS",
            "TRY 2 TMT",
            "TRY 2 SEGV",
            "TRY 2 SIG 99",
            "TRY 2 ABORT",
            "TRY 2 XFAIL",
            "TRY 2 LEAK",
        ] {
            let output = format!(
                "{status} [ 0.203s] (1/1) rsid-store store::a\n\
                 SKIP [        ] rsid-store store::ignored\n\
                 SLOW [> 60.000s] rsid-store store::running\n\
                 TRY 2 SLOW [> 60.000s] rsid-store store::retrying\n\
                 TRY 2 TRMNTG [> 60.000s] rsid-store store::terminating\n\
                 TRY 2 START [         ] rsid-store store::starting\n"
            );
            let (counts, attributed) = count(&strings(&["rsid-store"]), &[&output], false);
            assert!(attributed, "{status}");
            assert_eq!(
                counts,
                BTreeMap::from([("rsid-store".into(), 1)]),
                "{status}"
            );
        }
    }

    #[test]
    fn libtest_results_credit_one_package_or_the_named_unit_test_binary() {
        let single = strings(&["rsid-ops"]);
        let output = "     Running unittests src/lib.rs (target/debug/deps/rsid_ops-ab12)\ntest result: ok. 5 passed; 1 failed; 0 ignored\n   Doc-tests rsid_ops\ntest result: ok. 0 passed; 0 failed; 0 ignored\n";
        let (counts, attributed) = count(&single, &[output], false);
        assert!(attributed);
        assert_eq!(counts.get("rsid-ops"), Some(&6));
        let pair = strings(&["rsi", "rsi-tui-base"]);
        let output = "     Running unittests src/lib.rs (target/debug/deps/rsi-1)\ntest result: ok. 4 passed; 0 failed;\n     Running unittests src/lib.rs (target/debug/deps/rsi_tui_base-2)\ntest result: ok. 0 passed; 0 failed;\n";
        let (counts, attributed) = count(&pair, &[output], false);
        assert!(attributed);
        assert_eq!(counts.get("rsi"), Some(&4));
        assert_eq!(counts.get("rsi-tui-base"), Some(&0));
    }

    #[test]
    fn an_output_that_cannot_be_attributed_is_unknown_never_zero() {
        let pair = strings(&["rsi", "rsi-tui-base"]);
        let anonymous = "     Running tests/it/main.rs (target/debug/deps/it-9)\ntest result: ok. 7 passed; 0 failed;\n";
        assert!(!count(&pair, &[anonymous], false).1);
        assert!(
            !count(
                &pair,
                &["Summary [ 1s] 4 tests run: 4 passed, 0 skipped\n"],
                false
            )
            .1
        );
        assert!(!count(&pair, &[""], false).1);
    }

    fn run_of(args: &[&str], stdout: &str) -> (GuardCommand, GuardCommandReport) {
        use crate::integration::GuardStatus;
        let args = strings(args);
        let command = GuardCommand {
            program: "cargo".into(),
            args: args.clone(),
            timeout: std::time::Duration::from_secs(1),
        };
        let report = GuardCommandReport {
            program: "cargo".into(),
            args,
            status: GuardStatus::Passed,
            stdout_tail: stdout.into(),
            stderr_tail: String::new(),
            output_truncated: false,
            duration: std::time::Duration::ZERO,
        };
        (command, report)
    }

    #[test]
    fn desktop_requires_a_complete_positive_typed_result_from_its_runner() {
        let (mut command, mut report) = run_of(&["desktop-test-gate", "--landing", "--run"], "");
        command.program = "/trusted/seed-repo-guard".into();
        for (output, expected) in [
            ("test result: ok. 99 passed; 0 failed;", false),
            (
                "DESKTOP_LANE_RESULT {\"lane\":\"desktop\",\"status\":\"passed\",\"npm_tests\":3,\"cargo_tests\":2,\"executed_tests\":5}",
                true,
            ),
            (
                "DESKTOP_LANE_RESULT {\"lane\":\"desktop\",\"status\":\"passed\",\"npm_tests\":0,\"cargo_tests\":2,\"executed_tests\":2}",
                false,
            ),
            (
                "DESKTOP_LANE_RESULT {\"lane\":\"desktop\",\"status\":\"failed\",\"npm_tests\":3,\"cargo_tests\":2,\"executed_tests\":5}",
                false,
            ),
            (
                "DESKTOP_LANE_RESULT {\"lane\":\"desktop\",\"status\":\"passed\",\"npm_tests\":3,\"cargo_tests\":2,\"executed_tests\":99}",
                false,
            ),
        ] {
            report.stdout_tail = output.into();
            for truncated in [false, true] {
                report.output_truncated = truncated;
                let run = observe(&command, &report);
                assert_eq!(run["covers"], json!(["desktop"]));
                assert_eq!(run["attributed"], expected && !truncated);
                if expected && !truncated {
                    assert_eq!(run["counts"]["desktop"], 5);
                }
            }
        }
    }

    // Real nextest outcome lines (job log format), one per package.
    const SEEDD_RAN: &str = "        PASS [   0.175s] ( 1/2) rsid session::tests::a\n        PASS [   0.266s] ( 2/2) rsid session::tests::b\n";
    const OTHER_RAN: &str = "        PASS [   0.004s] (1/1) rsid-store store::tests::x\n";

    fn counts_of(floor_args: &[String]) -> Vec<Value> {
        serde_json::from_str(&floor_args[3]).unwrap()
    }

    #[test]
    fn a_persisted_receipt_restores_counts_without_changing_the_current_candidate() {
        for output in [
            SEEDD_RAN,
            "",
            "Summary [ 0.01s] 0 tests run: 0 passed, 0 skipped",
        ] {
            let mut original = ExecutedRuns::default();
            original.begin("first", &None::<()>);
            let (command, report) = run_of(&["nextest", "run", "-p", "rsid"], output);
            original.record(&command, &report);
            let serialized = serde_json::to_vec(&original).unwrap();
            let persisted = serde_json::from_slice(&serialized).unwrap();
            let mut retry = ExecutedRuns::default();
            retry.begin("same-tree-retry", &None::<()>);
            retry.adopt_validated_receipt(persisted);
            let args = retry.floor_args("base", &["rsid".into()]);
            assert_eq!(args[1], "same-tree-retry");
            assert_eq!(
                counts_of(&args),
                counts_of(&original.floor_args("base", &[]))
            );
            assert_eq!(
                retry.evidence(),
                "executed_evidence=candidate:same-tree-retry fresh=0 reused=1"
            );
            // A later command replaces carried proof, including its old count.
            let (_, blind) = run_of(&["nextest", "run", "-p", "rsid"], "");
            retry.record(&command, &blind);
            let records = counts_of(&retry.floor_args("base", &[]));
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["source"], "same-tree-retry");
            assert_eq!(records[0]["attributed"], false);
            assert_eq!(records[0]["counts"], json!({}));
        }
    }

    #[test]
    fn a_new_gate_for_a_remade_candidate_drops_the_earlier_candidates_counts() {
        let nextest = ["nextest", "run", "-p", "rsid", "-p", "rsid-store"];
        let mut runs = ExecutedRuns::default();
        runs.begin("first", &None::<()>);
        let (command, report) = run_of(&nextest, SEEDD_RAN);
        runs.record(&command, &report);
        assert_eq!(
            counts_of(&runs.floor_args("b", &[]))[0]["counts"]["rsid"],
            2
        );

        // Stale re-gate with no validated reuse: the remade candidate ran only
        // rsid-store, so rsid reads zero (attributed) and the floor goes red.
        runs.begin("remade", &None::<()>);
        let (command, report) = run_of(&nextest, OTHER_RAN);
        runs.record(&command, &report);
        let records = counts_of(&runs.floor_args("b", &["rsid".into()]));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["source"], "remade");
        assert_eq!(records[0]["counts"]["rsid"], Value::Null);
        assert_eq!(records[0]["attributed"], true);
    }

    #[test]
    fn a_validated_reuse_keeps_the_commands_it_does_not_run_again() {
        let mut runs = ExecutedRuns::default();
        runs.begin("first", &None::<()>);
        let (kept, report) = run_of(&["nextest", "run", "-p", "rsid"], SEEDD_RAN);
        runs.record(&kept, &report);
        let (rerun, report) = run_of(&["nextest", "run", "-p", "rsid-store"], OTHER_RAN);
        runs.record(&rerun, &report);

        runs.begin("remade", &Some(()));
        let (_, report) = run_of(&["nextest", "run", "-p", "rsid-store"], "");
        runs.record(&rerun, &report);
        let records = counts_of(&runs.floor_args("b", &[]));
        assert_eq!(records.len(), 2, "the rerun replaces its own record only");
        assert_eq!(records[0]["source"], "first", "carried by validated reuse");
        assert_eq!(records[0]["counts"]["rsid"], 2);
        assert_eq!(records[1]["source"], "remade");
        assert_eq!(records[1]["attributed"], false, "no output is unknown");
        assert_eq!(
            runs.evidence(),
            "executed_evidence=candidate:remade fresh=1 reused=1"
        );
    }
}

#[cfg(test)]
mod real_logs;
