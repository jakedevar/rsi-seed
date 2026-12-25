//! The `scoped_test` receipt contract (#3621, Epic #3482 slice A).
//!
//! A worker's verification tool (today the Python `scripts/scoped-test`, later
//! the Rust runner of `crates/rsi-repo-guards`, #423) ends its log with one
//! `SCOPED_TEST_RECEIPT <json>` line. The daemon stores that object as the job's
//! typed receipt, and `AgentCheckLandingCandidate`, topology verification and
//! review read their decisions from it. Replacing the tool must not change any
//! of those decisions, so this crate states what they read:
//!
//! - [`contract::FIELDS`]: every field a daemon decision reads, its JSON shape,
//!   who writes it (the runner, or the daemon after the run) and its readers;
//! - [`view::Receipt`]: the typed view every daemon consumer reads a stored
//!   receipt through (#3649); it reads nothing outside the table;
//! - [`stamp::stamp`]: the one writer of the fields the daemon adds after the run;
//! - [`contract::check`]: whether a receipt conforms to that table;
//! - [`contract::consumer_projection`] and [`contract::compare`]: the part of a
//!   receipt two runners must agree on for the same inputs, and the differences;
//! - [`parse_line`]: the receipt line the daemon reads from a job log;
//! - [`corpus`]: the conformance corpus, receipts the Python runner printed in
//!   real `scoped_test` jobs, captured by a job (never written by hand).
//! - [`derivation`]: parity of the filter derivation, the fields of a
//!   `check-touched-shards --filters-only --json` receipt the queue consumes;
//! - [`parity`]: the runner differences the PM accepted as intended (#3651).
//! - [`runner_inputs`]: the source inputs of the Rust runner's build stamp,
//!   shared by the runner and the daemon (#4147, #4189).
//!
//! The crate depends on `serde_json` alone and builds on Linux, macOS and
//! Windows. Plan: `thoughts/shared/plans/2026-10-22-scoped-test-rust-port.md`.

pub mod contract;
pub mod corpus;
pub mod derivation;
pub mod parity;
pub mod runner_inputs;
pub mod stamp;
pub mod static_guards;
pub mod test_dylib;
pub mod test_guard;
pub mod view;

pub use stamp::{Stamp, stamp};
pub use view::{Failure, Package, Receipt};

use serde_json::Value;

/// The receipt schema this contract describes (the receipt's `schema` field).
pub const SCHEMA: u64 = 1;

/// The prefix of the receipt line (#1638): `SCOPED_TEST_RECEIPT <compact JSON>`.
pub const LINE_PREFIX: &str = "SCOPED_TEST_RECEIPT ";

/// The receipt a `scoped_test` run printed: the last complete
/// `SCOPED_TEST_RECEIPT ` line of `log` whose JSON is an object.
///
/// The daemon reads a job log with exactly this (`agent_jobs::parse_scoped_receipt_line`).
///
/// Only newline-terminated lines count, and a receipt line that does not parse
/// is skipped (#561): an interrupted final write must not hide the complete
/// receipt printed before it. A runner prints its final receipt last, so the
/// last complete one is the verdict.
#[must_use]
pub fn parse_line(log: &str) -> Option<Value> {
    log.rsplit_once('\n')?
        .0
        .lines()
        .rev()
        .filter_map(|line| line.trim_end().strip_prefix(LINE_PREFIX))
        .find_map(|json| {
            serde_json::from_str::<Value>(json)
                .ok()
                .filter(Value::is_object)
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn two_phase_budget_and_changed_test_diagnostics_survive_log_transport() {
        // These additive runner fields are outside the consumer projection.
        // The stored receipt must retain them verbatim for the worker handoff.
        let receipt = serde_json::json!({
            "ok":false,"exit_code":124,
            "failure_class":"infrastructure_budget_exhausted",
            "budget_exhausted":{
                "interrupted_package":"omega","unrun_packages":["omega"],
                "lanes":[{"package":"alpha","elapsed_sec":2.0},
                         {"package":"omega","elapsed_sec":3.0}]
            },
            "changed_tests":{
                "alpha":{"selected":1,"executed":1,"not_run":[]},
                "omega":{"selected":1,"executed":1,"not_run":[]}
            },
            "changed_test_budget":{"limit_sec":0.001,"measured_sec":1.0,
                                   "needed_sec":1.0,"basis":"measured"},
            "test_time_box":{"limit_sec":600.0,"spent_sec":5.0,"left_sec":595.0,
                             "lanes":[{"package":"alpha","box_before_sec":600.0,
                                       "spent_sec":2.0,"elapsed_sec":2.0,"box_expired":false},
                                      {"package":"omega","box_before_sec":598.0,
                                       "spent_sec":3.0,"elapsed_sec":3.0,"box_expired":false}],
                             "not_run":[]}
        });
        let log = format!("SCOPED_SUBSET {{}}\n{LINE_PREFIX}{receipt}\n");
        let stored = parse_line(&log).unwrap();
        assert_eq!(stored, receipt);
        assert_eq!(
            stored["budget_exhausted"]["unrun_packages"],
            serde_json::json!(["omega"])
        );
        assert_eq!(stored["changed_tests"]["alpha"]["executed"], 1);
        assert_eq!(stored["changed_test_budget"]["basis"], "measured");
        // Hub #7156: the shared test time box's per-lane spend rides in every
        // receipt, additive like the fields above (no daemon decision reads it).
        assert_eq!(stored["test_time_box"]["lanes"][1]["package"], "omega");
        assert_eq!(stored["test_time_box"]["left_sec"], 595.0);
    }

    #[test]
    fn the_last_receipt_line_is_the_receipt() {
        let log = "noise\nSCOPED_TEST_RECEIPT {\"ok\":false}\nscoped-test: rsid passed\nSCOPED_TEST_RECEIPT {\"ok\":true}  \ntail\n";
        assert_eq!(parse_line(log).unwrap()["ok"], true);
    }

    #[test]
    fn a_broken_or_unterminated_last_line_does_not_hide_the_complete_receipt() {
        let log = "SCOPED_TEST_RECEIPT {\"ok\":true}\nSCOPED_TEST_RECEIPT {\"ok\":\n";
        assert_eq!(parse_line(log).unwrap()["ok"], true);
        let unterminated = "SCOPED_TEST_RECEIPT {\"ok\":false}\nSCOPED_TEST_RECEIPT {\"ok\":true}";
        assert_eq!(parse_line(unterminated).unwrap()["ok"], false);
        assert_eq!(parse_line("SCOPED_TEST_RECEIPT {\"ok\":true}"), None);
        assert_eq!(parse_line("SCOPED_TEST_RECEIPT [1]\n"), None);
        assert_eq!(parse_line("no receipt here\n"), None);
    }
}
