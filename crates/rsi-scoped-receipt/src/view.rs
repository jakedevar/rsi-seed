//! [`Receipt`]: the typed, read-only view every daemon consumer reads a stored
//! `scoped_test` receipt through (#3649).
//!
//! Every accessor reads one [`crate::contract::FIELDS`] entry, so the table is
//! the only list of receipt fields the daemon reads; a test pins that each key
//! an accessor reads is listed, and that each listed field with a daemon reader
//! has an accessor. The reads are lenient, exactly as the consumers read the
//! JSON before (#3649 "no behaviour change"): a missing field, a `null` and a
//! value of another JSON type all read as `None`, and list entries of the wrong
//! shape are kept as entries whose keys read as `None`. Judging what an absent
//! field means stays with each consumer.

use crate::contract::{FAILURE_KEYS, PACKAGE_KEYS};
use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub struct PlatformUnresolved<'a>(&'a Value);

impl<'a> PlatformUnresolved<'a> {
    pub fn filter(self) -> Option<&'a str> {
        self.0.get("filter")?.as_str()
    }

    pub fn host(self) -> Option<&'a str> {
        self.0.get("host")?.as_str()
    }

    pub fn reason(self) -> Option<&'a str> {
        self.0.get("reason")?.as_str()
    }
}

/// A stored or runner-printed receipt, read through the contract.
#[derive(Debug, Clone, Copy)]
pub struct Receipt<'a> {
    value: &'a Value,
}

impl<'a> Receipt<'a> {
    /// The view of `value` (any JSON; a non-object reads as an empty receipt).
    #[must_use]
    pub const fn new(value: &'a Value) -> Self {
        Self { value }
    }

    /// The receipt JSON itself, for storing or echoing it unchanged.
    #[must_use]
    pub const fn value(self) -> &'a Value {
        self.value
    }

    /// The only way an accessor reads a top-level field.
    fn field(self, key: &'static str) -> Option<&'a Value> {
        debug_assert!(
            crate::contract::field_named(key).is_some(),
            "{key} is read but not a contract field"
        );
        #[cfg(test)]
        reads::record(key);
        self.value.get(key)
    }

    fn text(self, key: &'static str) -> Option<&'a str> {
        self.field(key)?.as_str()
    }

    fn flag(self, key: &'static str) -> Option<bool> {
        self.field(key)?.as_bool()
    }

    fn count(self, key: &'static str) -> Option<u64> {
        self.field(key)?.as_u64()
    }

    fn entries<T>(self, key: &'static str, view: fn(&'a Value) -> T) -> Option<Vec<T>> {
        Some(self.field(key)?.as_array()?.iter().map(view).collect())
    }

    /// The verdict (`ok`); `None` when absent or not a bool.
    #[must_use]
    pub fn ok(self) -> Option<bool> {
        self.flag("ok")
    }

    /// Whether the verdict is exactly `true`.
    #[must_use]
    pub fn is_green(self) -> bool {
        self.ok() == Some(true)
    }

    /// The commit the run verified (`head`).
    #[must_use]
    pub fn head(self) -> Option<&'a str> {
        self.text("head")
    }

    /// The package outcomes; `None` when `packages` is not an array.
    #[must_use]
    pub fn packages(self) -> Option<Vec<Package<'a>>> {
        self.entries("packages", Package::new)
    }

    /// Every failure the run saw; `None` when `failures` is not an array.
    #[must_use]
    pub fn failures(self) -> Option<Vec<Failure<'a>>> {
        self.entries("failures", Failure::new)
    }

    /// The failures the baseline comparison found new; `None` when absent,
    /// `null` (no comparison ran) or not an array.
    #[must_use]
    pub fn new_failures(self) -> Option<Vec<Failure<'a>>> {
        self.entries("new_failures", Failure::new)
    }

    /// The failures that are red on the base too; `None` when not an array.
    #[must_use]
    pub fn baseline_reds(self) -> Option<Vec<Failure<'a>>> {
        self.entries("baseline_reds", Failure::new)
    }

    /// `failure_class`, such as `infrastructure_interrupted`.
    #[must_use]
    pub fn failure_class(self) -> Option<&'a str> {
        self.text("failure_class")
    }

    /// The coverage plan (`precise`, `targeted_subset`, ...).
    #[must_use]
    pub fn plan(self) -> Option<&'a str> {
        self.text("plan")
    }

    /// Why the plan is uncertain.
    #[must_use]
    pub fn uncertain(self) -> Option<&'a str> {
        self.text("uncertain")
    }

    /// Why the base was stale.
    #[must_use]
    pub fn stale_base(self) -> Option<&'a str> {
        self.text("stale_base")
    }

    /// Whether a later gate covers the tests the plan left out.
    #[must_use]
    pub fn gate_covers_rest(self) -> Option<bool> {
        self.flag("gate_covers_rest")
    }

    /// How many tests the plan selected.
    #[must_use]
    pub fn selected_tests(self) -> Option<u64> {
        self.count("selected_tests")
    }

    /// How many tests ran.
    #[must_use]
    pub fn run_tests(self) -> Option<u64> {
        self.count("run_tests")
    }

    /// Per-package execution diagnostics; presence does not change acceptance.
    #[must_use]
    pub fn test_execution(self) -> Option<&'a Vec<Value>> {
        self.field("test_execution")?.as_array()
    }

    #[must_use]
    pub fn deferred_lanes(self) -> Option<&'a Vec<Value>> {
        self.field("deferred_lanes")?.as_array()
    }

    /// Changed files no test on this host could cover because only another
    /// OS compiles them (#6220): `{package, status, host, compiles_on, files}`
    /// entries. Never a pass; a consumer names them instead of a zero-test red.
    #[must_use]
    pub fn platform_untestable(self) -> Option<&'a Vec<Value>> {
        self.field("platform_untestable")?.as_array()
    }

    #[must_use]
    pub fn platform_unresolved(self) -> Option<Vec<PlatformUnresolved<'a>>> {
        self.entries("platform_unresolved", PlatformUnresolved)
    }

    /// Selected filters whose listing matched tests but executed none (#6814):
    /// `{filters, tests, named: [{filter, selected, executed}]}`. Diagnostic;
    /// a consumer names it, it does not change acceptance.
    #[must_use]
    pub fn selected_not_run(self) -> Option<&'a serde_json::Map<String, Value>> {
        self.field("selected_not_run")?.as_object()
    }

    /// The trial merge onto `origin/rolling`; `None` when it was not tried.
    #[must_use]
    pub fn merges_cleanly_onto_rolling(self) -> Option<bool> {
        self.flag("merges_cleanly_onto_rolling")
    }

    /// The paths the trial merge conflicted on (string entries only); `None`
    /// when `conflict_paths` is not an array.
    #[must_use]
    pub fn conflict_paths(self) -> Option<Vec<&'a str>> {
        Some(
            self.field("conflict_paths")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect(),
        )
    }

    /// Why the plan could not be derived; `None` when absent or `null`.
    #[must_use]
    pub fn derive_failure(self) -> Option<&'a Value> {
        self.field("derive_failure")
            .filter(|value| !value.is_null())
    }

    /// The warning gate's verdict (`warnings.status`).
    #[must_use]
    pub fn warning_status(self) -> Option<&'a str> {
        self.field("warnings")?.get("status")?.as_str()
    }

    /// Static guard verdicts and their original diagnostics.
    #[must_use]
    pub fn static_guards(self) -> Option<&'a serde_json::Map<String, Value>> {
        self.field("static_guards")?.as_object()
    }

    /// The daemon's mark that the run was cut short (`partial`).
    #[must_use]
    pub fn partial(self) -> Option<bool> {
        self.flag("partial")
    }
}

/// Read one key of a list entry; `keys` is the contract's list of that entry.
fn entry_text<'a>(entry: &'a Value, keys: &[&str], key: &'static str) -> Option<&'a str> {
    debug_assert!(keys.contains(&key), "{key} is not a contract entry key");
    entry.get(key)?.as_str()
}

/// One entry of `packages`.
#[derive(Debug, Clone, Copy)]
pub struct Package<'a> {
    value: &'a Value,
}

impl<'a> Package<'a> {
    const fn new(value: &'a Value) -> Self {
        Self { value }
    }

    /// The entry JSON itself.
    #[must_use]
    pub const fn value(self) -> &'a Value {
        self.value
    }

    #[must_use]
    pub fn package(self) -> Option<&'a str> {
        entry_text(self.value, PACKAGE_KEYS, "package")
    }

    #[must_use]
    pub fn status(self) -> Option<&'a str> {
        entry_text(self.value, PACKAGE_KEYS, "status")
    }

    #[must_use]
    pub fn phase(self) -> Option<&'a str> {
        entry_text(self.value, PACKAGE_KEYS, "phase")
    }

    /// How many tests of the package completed.
    #[must_use]
    pub fn completed(self) -> Option<u64> {
        debug_assert!(PACKAGE_KEYS.contains(&"completed"));
        self.value.get("completed")?.as_u64()
    }
}

/// One entry of `failures`, `new_failures` or `baseline_reds`.
#[derive(Debug, Clone, Copy)]
pub struct Failure<'a> {
    value: &'a Value,
}

impl<'a> Failure<'a> {
    const fn new(value: &'a Value) -> Self {
        Self { value }
    }

    /// The entry JSON itself, for a typed decode of the contract keys.
    #[must_use]
    pub const fn value(self) -> &'a Value {
        self.value
    }

    #[must_use]
    pub fn package(self) -> Option<&'a str> {
        entry_text(self.value, FAILURE_KEYS, "package")
    }

    /// The target kind (`lib`, `test`, `bin`, ...).
    #[must_use]
    pub fn kind(self) -> Option<&'a str> {
        entry_text(self.value, FAILURE_KEYS, "kind")
    }

    #[must_use]
    pub fn target(self) -> Option<&'a str> {
        entry_text(self.value, FAILURE_KEYS, "target")
    }

    /// The full test path.
    #[must_use]
    pub fn test(self) -> Option<&'a str> {
        entry_text(self.value, FAILURE_KEYS, "test")
    }
}

#[cfg(test)]
mod reads {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    thread_local! {
        static READ: RefCell<BTreeSet<&'static str>> = const { RefCell::new(BTreeSet::new()) };
    }

    pub(super) fn record(key: &'static str) {
        READ.with(|read| read.borrow_mut().insert(key));
    }

    pub(super) fn take() -> BTreeSet<&'static str> {
        READ.with(|read| std::mem::take(&mut *read.borrow_mut()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::contract::FIELDS;
    use serde_json::json;

    /// Call every accessor of the view (and of its entries) once.
    fn read_everything(receipt: Receipt<'_>) {
        let _ = (receipt.ok(), receipt.is_green(), receipt.head());
        for package in receipt.packages().into_iter().flatten() {
            let _ = (
                package.package(),
                package.status(),
                package.phase(),
                package.completed(),
            );
        }
        for list in [
            receipt.failures(),
            receipt.new_failures(),
            receipt.baseline_reds(),
        ] {
            for failure in list.into_iter().flatten() {
                let _ = (
                    failure.package(),
                    failure.kind(),
                    failure.target(),
                    failure.test(),
                );
            }
        }
        let _ = (
            receipt.failure_class(),
            receipt.plan(),
            receipt.uncertain(),
            receipt.stale_base(),
            receipt.gate_covers_rest(),
            receipt.selected_tests(),
            receipt.run_tests(),
            receipt.test_execution().map(|_| "test_execution"),
            receipt.deferred_lanes().map(|_| "deferred_lanes"),
            receipt.platform_untestable().map(|_| "platform_untestable"),
            receipt.platform_unresolved().map(|_| "platform_unresolved"),
            receipt.selected_not_run().map(|_| "selected_not_run"),
            receipt.merges_cleanly_onto_rolling(),
            receipt.conflict_paths(),
            receipt.derive_failure(),
            receipt.warning_status(),
            receipt.static_guards().map(|_| "static_guards"),
            receipt.partial(),
        );
    }

    #[test]
    fn every_key_the_view_reads_is_a_contract_field_and_every_daemon_read_field_has_an_accessor() {
        let _ = reads::take();
        read_everything(Receipt::new(&json!({})));
        let read = reads::take();
        for key in &read {
            assert!(
                crate::contract::field_named(key).is_some(),
                "{key} is read but not in contract::FIELDS"
            );
        }
        // Each field the table says a daemon decision reads has an accessor;
        // `schema` is read by the contract's own check.
        for field in FIELDS {
            let daemon_read = field
                .readers
                .iter()
                .any(|reader| !reader.starts_with("rsi_scoped_receipt::"));
            assert_eq!(
                read.contains(field.key),
                daemon_read,
                "{}: readers {:?} (writer {:?})",
                field.key,
                field.readers,
                field.writer
            );
        }
    }

    #[test]
    fn reads_are_lenient_like_the_consumers_were() {
        let receipt = json!({
            "ok": "yes", "head": 7, "packages": {"rsid": 1},
            "failures": [{"test": 5, "package": "rsid"}, "loose"],
            "new_failures": null, "selected_tests": -1, "conflict_paths": ["a.rs", 3],
            "derive_failure": null, "warnings": {"status": false}, "partial": true
        });
        let view = Receipt::new(&receipt);
        assert_eq!(view.ok(), None);
        assert!(!view.is_green());
        assert_eq!(view.head(), None);
        assert!(view.packages().is_none());
        let failures = view.failures().unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].test(), None);
        assert_eq!(failures[0].package(), Some("rsid"));
        assert_eq!(failures[1].package(), None);
        assert!(view.new_failures().is_none());
        assert!(view.baseline_reds().is_none());
        assert_eq!(view.selected_tests(), None);
        assert_eq!(view.conflict_paths(), Some(vec!["a.rs"]));
        assert!(view.derive_failure().is_none());
        assert_eq!(view.warning_status(), None);
        assert_eq!(view.partial(), Some(true));
        let none = json!([1]);
        assert!(Receipt::new(&none).packages().is_none());
    }

    #[test]
    fn every_golden_receipt_reads_without_panicking() {
        for golden in crate::corpus::goldens() {
            read_everything(Receipt::new(&golden.receipt));
            assert_eq!(
                Receipt::new(&golden.receipt).head(),
                golden.receipt["head"].as_str(),
                "job {}",
                golden.job_id
            );
        }
    }
}
