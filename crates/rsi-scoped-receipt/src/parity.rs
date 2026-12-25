//! The runner differences the PM accepted as intended for the paired dry-run
//! parity report (#3651, H4 of #3621): the Python bridge's receipt is expected,
//! the Rust runner's is actual. Each accepted class is narrow. It applies only to
//! the named fields, and only when the actual receipt shows the cause the ruling
//! names. Any other difference stays a difference.
//!
//! Rulings of PM b1895326 on the classes the first report found:
//! - A (accepted): the Rust runner never marks a dry run ok (a dry run is never
//!   acceptance evidence).
//! - B (accepted): a Rust dry run lists each planned package; the bridge lists none.
//! - C (accepted until #366 ports them): a residual suite that is still Python is
//!   `incomplete_contract` (owner #366) under the Rust runner, so its dry run is red
//!   (exit 1) where the bridge plans the suite.
//! - D (rejected, fixed in the runner): an unresolvable ref is a derive failure, not
//!   `runner_unavailable`; it is no accepted class.

use crate::contract::Difference;
use serde_json::Value;

/// One accepted class of runner difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accepted {
    /// The class letter of the ruling.
    pub class: &'static str,
    /// What was accepted, by whom, and until when.
    pub ruling: &'static str,
}

pub const DRY_RUN_NEVER_OK: Accepted = Accepted {
    class: "A",
    ruling: "a Rust dry run is never ok (PM b1895326, #3651)",
};
pub const PLANNED_PACKAGES: Accepted = Accepted {
    class: "B",
    ruling: "a Rust dry run lists its planned packages (PM b1895326, #3651)",
};
pub const RESIDUAL_PYTHON_SUITES: Accepted = Accepted {
    class: "C",
    ruling: "residual Python suites are incomplete_contract under the Rust runner until #366 ports them (PM b1895326, #3651)",
};

/// The owner of the residual-suite ports.
pub const RESIDUAL_OWNER: &str = "#366";

/// The accepted class that explains `difference`, or `None` when it is a real one.
#[must_use]
pub fn accepted(expected: &Value, actual: &Value, difference: &Difference) -> Option<Accepted> {
    let dry_run = actual["dry_run"] == true && expected["dry_run"] == true;
    if !dry_run {
        return None;
    }
    let residual_red = residual_python_only(actual) && expected["exit_code"] == 0;
    match difference.field {
        "ok" if difference.expected == Some(Value::Bool(true))
            && difference.actual == Some(Value::Bool(false)) =>
        {
            // A covers every dry run; name C when the residual lane is the cause too.
            Some(if residual_red {
                RESIDUAL_PYTHON_SUITES
            } else {
                DRY_RUN_NEVER_OK
            })
        }
        "exit_code"
            if residual_red
                && difference.expected == Some(Value::from(0))
                && difference.actual == Some(Value::from(1)) =>
        {
            Some(RESIDUAL_PYTHON_SUITES)
        }
        // The residual lane itself: the Rust runner lists the suites it cannot run
        // (#1010: the contract now compares the lane list, so the cause is named).
        "residual" if residual_red => Some(RESIDUAL_PYTHON_SUITES),
        "packages" if only_planned(difference) => Some(PLANNED_PACKAGES),
        _ => None,
    }
}

/// The actual receipt's residual lane is red only because suites still in Python
/// cannot run: at least one such entry, every other entry merely planned.
fn residual_python_only(actual: &Value) -> bool {
    let Some(entries) = actual["residual"].as_array() else {
        return false;
    };
    let unported = |entry: &Value| {
        entry["status"] == "incomplete_contract"
            && entry["owner"] == RESIDUAL_OWNER
            && entry["test_file"]
                .as_str()
                .is_some_and(|file| file.ends_with(".py"))
    };
    entries.iter().any(unported)
        && entries
            .iter()
            .all(|entry| unported(entry) || entry["status"] == "planned")
}

/// The bridge listed no package and every Rust package is only planned.
fn only_planned(difference: &Difference) -> bool {
    let empty = difference
        .expected
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let planned = difference
        .actual
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|packages| {
            !packages.is_empty()
                && packages
                    .iter()
                    .all(|package| package["status"] == "planned" && package["completed"] == 0)
        });
    empty && planned
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::contract::compare;
    use serde_json::json;

    fn python() -> Value {
        json!({"schema": 1, "ok": true, "exit_code": 0, "head": "h", "base": "b",
               "dry_run": true, "packages": [], "plan": "precise"})
    }

    fn classes(expected: &Value, actual: &Value) -> Vec<(String, Option<&'static str>)> {
        compare(expected, actual)
            .iter()
            .map(|d| {
                (
                    d.field.to_owned(),
                    accepted(expected, actual, d).map(|a| a.class),
                )
            })
            .collect()
    }

    #[test]
    fn a_dry_run_that_is_never_ok_and_lists_planned_packages_is_accepted() {
        let mut rust = python();
        rust["ok"] = json!(false);
        rust["packages"] = json!([{"package": "rsid", "status": "planned", "completed": 0,
                                   "phase": "incomplete"}]);
        assert_eq!(
            classes(&python(), &rust),
            [("ok".into(), Some("A")), ("packages".into(), Some("B"))]
        );
    }

    #[test]
    fn residual_python_suites_red_only_for_366_are_accepted() {
        let mut rust = python();
        rust["ok"] = json!(false);
        rust["exit_code"] = json!(1);
        rust["residual"] = json!([
            {"status": "incomplete_contract", "owner": "#366", "test_file": "scripts/tests/test_a.py"},
            {"status": "planned", "test_file": "scripts/tests/test_b.sh"}
        ]);
        assert_eq!(
            classes(&python(), &rust),
            [
                ("ok".into(), Some("C")),
                ("exit_code".into(), Some("C")),
                ("residual".into(), Some("C"))
            ]
        );
    }

    #[test]
    fn anything_beyond_the_rulings_stays_a_difference() {
        // Another lane cause, a real run, an executed package, or another field.
        let mut rust = python();
        rust["ok"] = json!(false);
        rust["exit_code"] = json!(1);
        rust["residual"] = json!([{"status": "failed", "owner": "#366", "test_file": "t.py"}]);
        assert_eq!(
            classes(&python(), &rust),
            [
                ("ok".into(), Some("A")),
                ("exit_code".into(), None),
                ("residual".into(), None)
            ]
        );
        let (mut real_python, mut real_rust) = (python(), python());
        real_python["dry_run"] = json!(false);
        real_rust["dry_run"] = json!(false);
        real_rust["ok"] = json!(false);
        assert_eq!(classes(&real_python, &real_rust), [("ok".into(), None)]);
        let mut ran = python();
        ran["packages"] = json!([{"package": "rsid", "status": "passed", "completed": 3}]);
        assert_eq!(classes(&python(), &ran), [("packages".into(), None)]);
        let mut plan = python();
        plan["plan"] = json!("targeted_subset");
        assert_eq!(classes(&python(), &plan), [("plan".into(), None)]);
    }
}
