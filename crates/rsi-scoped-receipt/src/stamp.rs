//! [`stamp`]: the one writer of the fields the daemon adds to a stored
//! `scoped_test` receipt after the run (#3649).
//!
//! Every key written here is a [`crate::contract::FIELDS`] entry. The daemon
//! owns the [`crate::contract::Writer::Daemon`] fields outright; it also
//! overrides two runner fields when it settles a run the runner could not
//! finish (`ok` false, `failure_class`), and adds `blocked_by` inside the
//! runner's own diagnostic `admission` object. A runner never prints a daemon
//! field ([`crate::contract::check`] with `Origin::Runner` refuses one).

use serde_json::{Map, Value, json};

/// One thing the daemon records on a stored receipt.
#[derive(Debug, Clone)]
pub enum Stamp<'a> {
    /// The job timeout the run was held to, in minutes (#1979):
    /// `job_timeout_minutes`.
    JobTimeout { minutes: u64 },
    /// Seconds the job waited in the daemon queue before its unit started
    /// (deploy and capacity holds): `queue_wait_sec`, never negative.
    QueueWait { seconds: i64 },
    /// The run was cut short (its job timed out): `ok` false, `partial` true.
    Partial,
    /// The unit was stopped outside the daemon (#2121): `ok` false, `partial`
    /// true and `termination` naming the unit and its systemd result.
    Terminated {
        unit: &'a str,
        result: &'a str,
        exec_main_status: i32,
    },
    /// The run never got a build slot (#618): `ok` false, `failure_class`, and
    /// `admission.blocked_by` naming what the governor said last, if known.
    AdmissionTimedOut {
        failure_class: &'a str,
        blocked_by: Option<&'a str>,
    },
    /// The unit died with the host (hub #4848): `ok` false, `partial` true and
    /// the infrastructure `failure_class`, which does not count toward the
    /// worker's two-run limit.
    HostRestarted { failure_class: &'a str },
    /// The job was cancelled (#594): `ok` and `acceptance` false, `partial`
    /// true, `verdict` `cancelled_incomplete` and `cancellation` naming who
    /// stopped it.
    Cancelled { cancellation: Value },
    /// The unit was stopped at the job's own deadline (hub #7123, #1030): `ok`
    /// false, `partial` true and the `failure_class` the receipt's finished lanes
    /// earn, which replaces the `infrastructure_interrupted` the runner typed on
    /// the stop it took for an outside signal.
    DeadlineStop { failure_class: &'a str },
}

fn set(receipt: &mut Map<String, Value>, key: &'static str, value: Value) {
    debug_assert!(
        crate::contract::field_named(key).is_some() || key == "admission",
        "the daemon stamps {key}, which is not a contract field"
    );
    receipt.insert(key.into(), value);
}

/// Retype the receipt: the top-level `failure_class` and, when the runner left a
/// `resumable` block, the class that block records (it copies the class the run
/// ended with, hub #7102), so the two never disagree about why the run stopped
/// (hub #7128). A receipt without the block gains none.
fn set_failure_class(receipt: &mut Map<String, Value>, failure_class: &str) {
    set(receipt, "failure_class", failure_class.into());
    // #9444: the empty-finished cut block keeps the same class.
    for key in ["resumable", crate::contract::RESUMABLE_CUT_KEY] {
        if let Some(block) = receipt.get_mut(key).and_then(Value::as_object_mut) {
            block.insert("failure_class".into(), failure_class.into());
        }
    }
}

/// Record `stamp` on `receipt`; a receipt that is not a JSON object is left
/// unchanged, as the daemon always did.
pub fn stamp(receipt: &mut Value, stamp: Stamp<'_>) {
    let Some(object) = receipt.as_object_mut() else {
        return;
    };
    match stamp {
        Stamp::JobTimeout { minutes } => set(object, "job_timeout_minutes", minutes.into()),
        Stamp::QueueWait { seconds } => set(object, "queue_wait_sec", seconds.max(0).into()),
        Stamp::Partial => {
            set(object, "ok", false.into());
            set(object, "partial", true.into());
        }
        Stamp::Terminated {
            unit,
            result,
            exec_main_status,
        } => {
            set(object, "ok", false.into());
            set(object, "partial", true.into());
            set(
                object,
                "termination",
                json!({"unit": unit, "result": result, "exec_main_status": exec_main_status}),
            );
        }
        Stamp::AdmissionTimedOut {
            failure_class,
            blocked_by,
        } => {
            set(object, "ok", false.into());
            set_failure_class(object, failure_class);
            if let Some(reason) = blocked_by
                && let Some(admission) = object
                    .entry("admission")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
            {
                admission.insert("blocked_by".into(), reason.into());
            }
        }
        Stamp::HostRestarted { failure_class } | Stamp::DeadlineStop { failure_class } => {
            set(object, "ok", false.into());
            set(object, "partial", true.into());
            set_failure_class(object, failure_class);
        }
        Stamp::Cancelled { cancellation } => {
            set(object, "ok", false.into());
            set(object, "acceptance", false.into());
            set(object, "partial", true.into());
            set(object, "verdict", "cancelled_incomplete".into());
            set(object, "cancellation", cancellation);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::contract::{FIELDS, Origin, Writer, check};

    fn red() -> Value {
        json!({
            "schema": 1, "ok": true, "exit_code": 0, "head": "a".repeat(40),
            "base": "origin/rolling", "dry_run": false, "packages": [],
            "admission": {"waited_sec": 1.5}
        })
    }

    #[test]
    fn each_stamp_writes_its_fields_and_the_stored_receipt_still_conforms() {
        let mut receipt = red();
        stamp(&mut receipt, Stamp::JobTimeout { minutes: 60 });
        stamp(&mut receipt, Stamp::QueueWait { seconds: -4 });
        assert_eq!(receipt["job_timeout_minutes"], 60);
        assert_eq!(receipt["queue_wait_sec"], 0);
        stamp(
            &mut receipt,
            Stamp::AdmissionTimedOut {
                failure_class: "infrastructure_admission_timeout",
                blocked_by: Some("lease 7"),
            },
        );
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["failure_class"], "infrastructure_admission_timeout");
        assert_eq!(
            receipt["admission"],
            json!({"waited_sec": 1.5, "blocked_by": "lease 7"})
        );
        stamp(
            &mut receipt,
            Stamp::Terminated {
                unit: "seed-job-1",
                result: "signal",
                exec_main_status: 15,
            },
        );
        assert_eq!(receipt["partial"], true);
        assert_eq!(
            receipt["termination"],
            json!({"unit": "seed-job-1", "result": "signal", "exec_main_status": 15})
        );
        stamp(
            &mut receipt,
            Stamp::HostRestarted {
                failure_class: "infrastructure_host_restart",
            },
        );
        assert_eq!(receipt["failure_class"], "infrastructure_host_restart");
        assert_eq!(receipt["partial"], true);
        stamp(
            &mut receipt,
            Stamp::DeadlineStop {
                failure_class: "infrastructure_budget_exhausted",
            },
        );
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["failure_class"], "infrastructure_budget_exhausted");
        assert_eq!(receipt["partial"], true);
        stamp(
            &mut receipt,
            Stamp::Cancelled {
                cancellation: json!({"kind": "owner"}),
            },
        );
        assert_eq!(receipt["acceptance"], false);
        assert_eq!(receipt["verdict"], "cancelled_incomplete");
        assert_eq!(check(&receipt, Origin::Stored), Vec::new());
        // Every daemon-owned field the table lists is one this helper writes,
        // so a runner printing it is refused.
        let runner_problems: Vec<String> = check(&receipt, Origin::Runner)
            .iter()
            .map(|violation| violation.path.clone())
            .collect();
        let daemon: Vec<String> = FIELDS
            .iter()
            .filter(|field| field.writer == Writer::Daemon)
            .map(|field| field.key.to_owned())
            .collect();
        let mut sorted = runner_problems;
        sorted.sort();
        let mut expected = daemon;
        expected.sort();
        assert_eq!(sorted, expected);
    }

    /// Hub #7128: the runner copies the class its run ended with into `resumable`;
    /// a stamp that retypes the receipt retypes that copy with it, so the two agree
    /// on why the run stopped. A receipt with no block gains none.
    #[test]
    fn a_retyping_stamp_restamps_the_resumable_block_with_the_top_level_class_7128() {
        let resumable = |class: &str| {
            json!({
                "ok": false, "failure_class": class,
                "resumable": {"head": "h", "failure_class": class, "rerun_packages": ["b"]}
            })
        };
        for (stamp_of, class) in [
            (
                Stamp::DeadlineStop {
                    failure_class: "infrastructure_budget_exhausted",
                },
                "infrastructure_budget_exhausted",
            ),
            (
                Stamp::HostRestarted {
                    failure_class: "infrastructure_host_restart",
                },
                "infrastructure_host_restart",
            ),
            (
                Stamp::AdmissionTimedOut {
                    failure_class: "infrastructure_admission_timeout",
                    blocked_by: None,
                },
                "infrastructure_admission_timeout",
            ),
        ] {
            let mut receipt = resumable("infrastructure_interrupted");
            stamp(&mut receipt, stamp_of.clone());
            assert_eq!(receipt["failure_class"], class);
            assert_eq!(receipt["resumable"]["failure_class"], class);
            // The rest of the block is the runner's and stays.
            assert_eq!(receipt["resumable"]["head"], "h");
            assert_eq!(receipt["resumable"]["rerun_packages"], json!(["b"]));
            let mut bare = json!({"ok": false, "failure_class": "infrastructure_interrupted"});
            stamp(&mut bare, stamp_of);
            assert_eq!(bare["failure_class"], class);
            assert!(bare.get("resumable").is_none(), "{bare}");
        }
        // A stamp that does not retype leaves the block as the runner wrote it.
        let mut receipt = resumable("infrastructure_interrupted");
        stamp(&mut receipt, Stamp::Partial);
        assert_eq!(
            receipt["resumable"]["failure_class"],
            "infrastructure_interrupted"
        );
        // A block that is not an object is not the runner's: left alone.
        let mut odd = json!({"resumable": "n/a"});
        stamp(
            &mut odd,
            Stamp::DeadlineStop {
                failure_class: "infrastructure_budget_exhausted",
            },
        );
        assert_eq!(odd["resumable"], "n/a");
    }

    #[test]
    fn a_retyping_stamp_restamps_the_empty_finished_cut_block_9444() {
        let key = crate::contract::RESUMABLE_CUT_KEY;
        let mut receipt = json!({
            "ok": false, "failure_class": "infrastructure_interrupted",
            key: {"head": "h", "failure_class": "infrastructure_interrupted"}
        });
        stamp(
            &mut receipt,
            Stamp::DeadlineStop {
                failure_class: "infrastructure_budget_exhausted",
            },
        );
        assert_eq!(
            receipt[key]["failure_class"],
            "infrastructure_budget_exhausted"
        );
        assert!(receipt.get("resumable").is_none(), "{receipt}");
    }

    #[test]
    fn a_receipt_that_is_not_an_object_is_left_alone_and_admission_without_a_reason_is_untouched() {
        let mut list = json!([1]);
        stamp(&mut list, Stamp::Partial);
        assert_eq!(list, json!([1]));
        let mut receipt = json!({"ok": true});
        stamp(
            &mut receipt,
            Stamp::AdmissionTimedOut {
                failure_class: "infrastructure_admission_timeout",
                blocked_by: None,
            },
        );
        assert_eq!(
            receipt,
            json!({"ok": false, "failure_class": "infrastructure_admission_timeout"})
        );
    }
}
