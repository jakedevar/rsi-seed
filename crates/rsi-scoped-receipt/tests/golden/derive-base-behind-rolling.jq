# Derives the `failure_class=base_behind_rolling` golden (#1005, #1010) from the
# red captured golden of class
#   ok=false;exit=1;plan=targeted_subset;new_failures=empty;baseline_reds=none;merge=true;derive_failure=no;warnings=ok
# (corpus.rs names the recipe). From the repository root:
#
#   jq -S -c --rawfile guards crates/rsi-scoped-receipt/src/static_guards.rs \
#     -f crates/rsi-scoped-receipt/tests/golden/derive-base-behind-rolling.jq SOURCE_LINE
#
# The output replaces the derived line; it sits right after SOURCE_LINE. The
# REQUIRED static guard names are read from static_guards.rs, so the golden cannot
# drift from the table the contract checks them against.
#
# The captured receipt is a Python-runner one; the derived one is what the Rust
# runner writes for the class: the run's one failed package becomes a
# `changed_package_zero_tests` entry, `finish` types a red run's empty failure list
# null, and the lanes, guards and verdict inputs the contract holds the class to
# (contract::base_behind_rolling) are present and green.

def required_guards:
  ($guards | split("pub const REQUIRED: &[&str] = &[")[1] | split("];")[0])
  | [scan("\"([^\"]+)\"") | .[0]];

(.receipt.packages | map(select(.status == "failed")) | first | .package) as $package
| .class |= (sub("new_failures=empty"; "new_failures=null") + ";failure_class=base_behind_rolling")
| .job_id = "00000000-0000-4000-8000-000000001005"
| .receipt.failure_class = "base_behind_rolling"
| .receipt.failures = []
| .receipt.new_failures = null
| .receipt.packages |= map(
    if .status == "failed" then
      del(.log)
      | .completed = 0
      | .phase = "changed_package_zero_tests"
      | .slot_wait_sec = 0
    else . end)
| .receipt.changed_package_inputs = {($package): ["crates/rsi-common/src/lib.rs"]}
| .receipt.diagnostic = "base_behind_rolling: \($package) has changed inputs without executed test coverage, but none is in this head's own change over origin/rolling: derived golden (#1005)"
| .receipt.base_behind_rolling = {
    rolling: ("b" * 40),
    base: ("c" * 40),
    packages: [$package],
    inputs: ["crates/rsi-common/src/lib.rs"],
    inputs_total: 1
  }
| .receipt.source_verified = true
| .receipt.unmatched_filters = []
| .receipt.residual = []
| .receipt.desktop = []
| .receipt.test_execution = [{package: $package, status: "failed", reason: "changed_package_zero_tests"}]
| .receipt.static_guards = (required_guards | map({key: ., value: {status: "ok"}}) | from_entries)
