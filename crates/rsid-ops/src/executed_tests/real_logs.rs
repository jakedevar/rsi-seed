//! `executed_tests` against output captured from the real tools (#773), not
//! hand-written fixtures. `real/` holds: nextest 0.9.146 and cargo runs of a
//! two-package workspace with each stream saved apart (`.stdout`, `.stderr`),
//! and excerpts of the retained local job logs under `~/.rsi-seed/jobs` (home paths
//! rewritten). Hub logs cited by #773 (the queue gate log with `--no-tests warn`
//! and the cloud `rsid-other-01` SKIP log) are not on every host; the zero-run and
//! all-skipped fixtures here are the same nextest Summary format captured locally.

use super::tests::count;
use super::*;
use crate::integration::GuardStatus;
use std::time::Duration;

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn pair() -> Vec<String> {
    strings(&["pkg-a", "pkg-b"])
}

const ZERO: &str = include_str!("real/nextest_zero_no_tests_warn.txt");
const ALL_SKIPPED: &str = include_str!("real/nextest_all_skipped.txt");
const RAN: &str = include_str!("real/nextest_two_packages_ran.txt");
const JOB_LOG: &str = include_str!("real/nextest_job_log_one_package.txt");
const TWO_OUT: &str = include_str!("real/libtest_two_packages.stdout");
const TWO_ERR: &str = include_str!("real/libtest_two_packages.stderr");
const TWO_PER_UNIT_OUT: &str = include_str!("real/libtest_two_packages_per_unit.stdout");
const TWO_PER_UNIT_ERR: &str = include_str!("real/libtest_two_packages_per_unit.stderr");
const ONE_OUT: &str = include_str!("real/libtest_one_package.stdout");
const ONE_ERR: &str = include_str!("real/libtest_one_package.stderr");
const MERGED: &str = include_str!("real/libtest_job_log_merged_stream.txt");

fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
}

#[test]
fn a_complete_zero_nextest_summary_is_proven_zero_not_unknown() {
    // `--no-tests warn` with a filter that selects nothing, and with only skipped tests.
    for output in [ZERO, ALL_SKIPPED] {
        assert!(output.contains("0 tests run: 0 passed"), "{output}");
        assert_eq!(count(&pair(), &[output], false), (counts(&[]), true));
        assert_eq!(count(&pair(), &["", output], true), (counts(&[]), true));
    }
}

#[test]
fn the_record_of_a_zero_nextest_run_is_attributed_with_no_counts() {
    use crate::integration::{GuardCommand, GuardCommandReport};
    let args = strings(&[
        "nextest",
        "run",
        "-p",
        "pkg-a",
        "-p",
        "pkg-b",
        "--no-tests",
        "warn",
    ]);
    let command = GuardCommand {
        program: "cargo".into(),
        args: args.clone(),
        timeout: Duration::from_secs(1),
    };
    let report = GuardCommandReport {
        program: "cargo".into(),
        args,
        status: GuardStatus::Passed,
        stdout_tail: String::new(),
        stderr_tail: ZERO.into(),
        output_truncated: false,
        duration: Duration::ZERO,
    };
    let run = observe(&command, &report);
    assert_eq!(run["covers"], json!(["pkg-a", "pkg-b"]));
    assert_eq!(run["counts"], json!({}));
    assert_eq!(run["attributed"], true);
}

#[test]
fn a_summary_that_proves_nothing_stays_unknown() {
    // Cancelled (`N/M`), tests run without outcome lines (a quiet status level),
    // and a custom runner's own words: explicit unattributed, never a zero.
    for output in [
        "     Summary [   1.0s] 2/5 tests run: 2 passed, 0 skipped\n",
        "     Summary [   1.0s] 4 tests run: 4 passed, 0 skipped\n",
        "custom-runner: all good\n",
        "",
    ] {
        assert_eq!(
            count(&pair(), &[output], false),
            (counts(&[]), false),
            "{output}"
        );
    }
}

#[test]
fn nextest_outcomes_of_real_runs_are_counted_per_package() {
    assert_eq!(
        count(&pair(), &[RAN], false),
        (counts(&[("pkg-a", 2), ("pkg-b", 1)]), true)
    );
    let one = strings(&["rsid-store"]);
    assert_eq!(
        count(&one, &[JOB_LOG], false),
        (counts(&[("rsid-store", 23)]), true)
    );
}

#[test]
fn nextest_outcomes_that_lost_lines_are_a_lower_bound_not_proof() {
    let one = strings(&["rsid-store"]);
    // The head of the capture is gone (a cut tail): the Summary says 23 ran.
    let cut = JOB_LOG
        .lines()
        .filter(|l| !l.contains("( 1/23)") && !l.contains("( 2/23)"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        count(&one, &[&cut], false),
        (counts(&[("rsid-store", 21)]), false)
    );
    assert_eq!(
        count(&one, &[JOB_LOG], true).1,
        false,
        "a truncated capture"
    );
}

#[test]
fn shared_libtest_in_split_streams_is_attributed_by_binary_in_either_stream_order() {
    // Real `cargo test -p pkg-a -p pkg-b`: Running/Doc-tests on stderr, results on stdout.
    let expected = (counts(&[("pkg-a", 2), ("pkg-b", 1)]), true);
    assert_eq!(count(&pair(), &[TWO_OUT, TWO_ERR], false), expected);
    assert_eq!(count(&pair(), &[TWO_ERR, TWO_OUT], false), expected);
}

#[test]
fn libtest_in_the_per_unit_build_dir_layout_is_attributed_by_binary_7839() {
    assert!(TWO_PER_UNIT_ERR.contains("(target/debug/build/pkg-a/"));
    let expected = (counts(&[("pkg-a", 2), ("pkg-b", 1)]), true);
    assert_eq!(
        count(&pair(), &[TWO_PER_UNIT_OUT, TWO_PER_UNIT_ERR], false),
        expected
    );
    assert_eq!(
        count(&pair(), &[TWO_PER_UNIT_ERR, TWO_PER_UNIT_OUT], false),
        expected
    );
    let extra = format!(
        "{TWO_PER_UNIT_ERR}     Running tests/it.rs (target/debug/build/pkg-a/0123456789abcdef/out/it-0123456789abcdef)\n"
    );
    assert!(
        !count(&pair(), &[TWO_PER_UNIT_OUT, &extra], false).1,
        "a binary with no result"
    );
}

#[test]
fn shared_libtest_that_cannot_be_paired_is_unknown() {
    let without_b: String = TWO_ERR
        .lines()
        .filter(|l| !l.contains("pkg_b"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(
        !count(&pair(), &[TWO_OUT, &without_b], false).1,
        "a missing header"
    );
    let extra = format!("{TWO_ERR}     Running tests/it.rs (target/debug/deps/it-9)\n");
    assert!(
        !count(&pair(), &[TWO_OUT, &extra], false).1,
        "a binary with no result"
    );
    assert!(
        !count(&pair(), &[TWO_OUT, TWO_ERR], true).1,
        "a truncated capture"
    );
    assert!(
        !count(&pair(), &[TWO_OUT, ""], false).1,
        "no headers at all"
    );
}

#[test]
fn single_package_libtest_is_countable_in_split_or_merged_streams() {
    let one = strings(&["pkg-a"]);
    let expected = (counts(&[("pkg-a", 2)]), true);
    assert_eq!(count(&one, &[ONE_OUT, ONE_ERR], false), expected);
    assert_eq!(
        count(&one, &[ONE_OUT, ""], false),
        expected,
        "headers not needed"
    );
}

#[test]
fn a_merged_libtest_stream_keeps_its_ordered_attribution() {
    let covers = strings(&["rsi-desktop-lib", "rsi-desktop"]);
    assert_eq!(
        count(&covers, &[MERGED, ""], false),
        (
            counts(&[("rsi-desktop-lib", 260), ("rsi-desktop", 0)]),
            true
        )
    );
}
