//! Parity of the filter derivation (#3651, H4 of #3621): the fields of a
//! `check-touched-shards --filters-only --json` receipt that the merge queue and
//! the runner consume, compared between the Python bridge (expected) and the Rust
//! port (actual) for the same `(base, head)` pair.
//!
//! A difference in a [`FIELDS`] entry is a decision difference: the port is wrong
//! unless the PM accepts it as an intended fix. Free text the queue never reads
//! (the `reason` of a broad entry) is reported as a note and never fails a pair.
//! Output is bounded: at most [`SHOWN`] items per side and [`TEXT_LIMIT`] bytes
//! per value, so a 5,000-filter difference stays readable in a job log.

use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::fmt;

/// The derivation fields two implementations must agree on, in report order:
/// the queue-consumed selection (#3651), plus the observer metadata that decides
/// worker coverage (#4121): direct observer hints and each broad entry's stop,
/// `worker_bounded` flag and trace counts.
pub const FIELDS: &[&str] = &[
    "merge_base",
    "merge_bases",
    "changed_modules",
    "suggested_filters",
    "worker_filters",
    "priority_filters",
    "slow_tier",
    "desktop",
    "migrations",
    "broad_filters",
    "direct_observer_filters",
    "direct_observers",
];

/// Diagnostic text inside a broad entry: compared, but only reported as a note.
const BROAD_TEXT_KEYS: &[&str] = &["reason"];

/// Items shown for each side of a list difference.
pub const SHOWN: usize = 5;
/// Bytes shown of one value.
pub const TEXT_LIMIT: usize = 240;

/// One difference between the expected and the actual derivation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// The field, with a key or entry path for nested differences.
    pub field: String,
    /// What differs, already bounded for a log.
    pub detail: String,
    /// True when a consumer decides on it; false for a diagnostic note.
    pub decision: bool,
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.decision { "differs" } else { "note" };
        write!(f, "{kind} {}: {}", self.field, self.detail)
    }
}

/// Every difference between `expected` (the Python derivation) and `actual` (the
/// Rust derivation) on [`FIELDS`], decision differences and notes together, in
/// field order.
#[must_use]
pub fn compare(expected: &Value, actual: &Value) -> Vec<Difference> {
    let mut found = Vec::new();
    for field in FIELDS {
        let (left, right) = (expected.get(*field), actual.get(*field));
        match (left, right) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => found.push(Difference {
                field: (*field).to_owned(),
                detail: format!("expected {}, found {}", shown(left), shown(right)),
                decision: true,
            }),
            (Some(left), Some(right)) if *field == "broad_filters" => {
                broad(left, right, &mut found);
            }
            (Some(left), Some(right)) => value(field, left, right, &mut found),
        }
    }
    found
}

/// The decision differences of [`compare`] only.
#[must_use]
pub fn decision_differences(differences: &[Difference]) -> usize {
    differences.iter().filter(|d| d.decision).count()
}

fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "absent".to_owned(), clip)
}

fn clip(value: &Value) -> String {
    let text = value.to_string();
    if text.len() <= TEXT_LIMIT {
        return text;
    }
    let mut end = TEXT_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &text[..end], text.len())
}

fn value(field: &str, left: &Value, right: &Value, found: &mut Vec<Difference>) {
    if left == right {
        return;
    }
    match (left, right) {
        (Value::Array(left), Value::Array(right)) => {
            if let Some(detail) = list(left, right) {
                found.push(Difference {
                    field: field.to_owned(),
                    detail,
                    decision: true,
                });
            }
        }
        (Value::Object(left), Value::Object(right)) => object(field, left, right, found),
        _ => found.push(Difference {
            field: field.to_owned(),
            detail: format!("expected {}, found {}", clip(left), clip(right)),
            decision: true,
        }),
    }
}

/// An object's differing keys, each reported on its own.
fn object(
    field: &str,
    left: &Map<String, Value>,
    right: &Map<String, Value>,
    found: &mut Vec<Difference>,
) {
    let mut keys: Vec<&String> = left.keys().chain(right.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        let (l, r) = (left.get(key), right.get(key));
        if l != r {
            let path = format!("{field}.{key}");
            match (l, r) {
                (Some(Value::Array(l)), Some(Value::Array(r))) => {
                    if let Some(detail) = list(l, r) {
                        found.push(Difference {
                            field: path,
                            detail,
                            decision: true,
                        });
                    }
                }
                _ => found.push(Difference {
                    field: path,
                    detail: format!("expected {}, found {}", shown(l), shown(r)),
                    decision: true,
                }),
            }
        }
    }
}

fn order(a: &Value, b: &Value) -> Ordering {
    a.to_string().cmp(&b.to_string())
}

/// How two unequal lists differ: only in order, or by members (each side's
/// extra members as a multiset, the first [`SHOWN`] of each).
fn list(left: &[Value], right: &[Value]) -> Option<String> {
    if left == right {
        return None;
    }
    let (mut l, mut r) = (left.to_vec(), right.to_vec());
    l.sort_by(order);
    r.sort_by(order);
    if l == r {
        let first = left
            .iter()
            .zip(right)
            .position(|(a, b)| a != b)
            .unwrap_or_default();
        return Some(format!(
            "same {} members, order differs from index {first}: expected {}, found {}",
            left.len(),
            clip(&left[first]),
            clip(&right[first])
        ));
    }
    let (only_left, only_right) = multiset_difference(&l, &r);
    let side = |items: &[Value]| {
        let mut text: Vec<String> = items.iter().take(SHOWN).map(clip).collect();
        if items.len() > SHOWN {
            text.push(format!("... {} more", items.len() - SHOWN));
        }
        format!("[{}]", text.join(", "))
    };
    Some(format!(
        "expected {} items, found {}; only expected ({}): {}; only found ({}): {}",
        left.len(),
        right.len(),
        only_left.len(),
        side(&only_left),
        only_right.len(),
        side(&only_right)
    ))
}

/// Members of each sorted list the other lacks, counting repeats.
fn multiset_difference(left: &[Value], right: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let (mut only_left, mut only_right) = (Vec::new(), Vec::new());
    let (mut i, mut j) = (0, 0);
    while i < left.len() || j < right.len() {
        let step = match (left.get(i), right.get(j)) {
            (Some(a), Some(b)) => order(a, b),
            (Some(_), None) => Ordering::Less,
            (None, _) => Ordering::Greater,
        };
        match step {
            Ordering::Less => {
                only_left.push(left[i].clone());
                i += 1;
            }
            Ordering::Greater => {
                only_right.push(right[j].clone());
                j += 1;
            }
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    (only_left, only_right)
}

/// Broad entries: everything but their free text decides (stop, `worker_bounded`,
/// trace layers, direct tests, hubs, ...); the free text is a note, matched by
/// filter.
fn broad(left: &Value, right: &Value, found: &mut Vec<Difference>) {
    let (Some(left), Some(right)) = (left.as_array(), right.as_array()) else {
        value("broad_filters", left, right, found);
        return;
    };
    let decided = |entries: &[Value]| -> Vec<Value> {
        entries
            .iter()
            .map(|entry| {
                entry.as_object().map_or_else(
                    || entry.clone(),
                    |object| {
                        Value::Object(
                            object
                                .iter()
                                .filter(|(key, _)| !BROAD_TEXT_KEYS.contains(&key.as_str()))
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect(),
                        )
                    },
                )
            })
            .collect()
    };
    if let Some(detail) = list(&decided(left), &decided(right)) {
        found.push(Difference {
            field: "broad_filters".into(),
            detail,
            decision: true,
        });
    }
    for entry in left {
        let filter = entry.get("filter");
        let Some(other) = right
            .iter()
            .find(|candidate| candidate.get("filter") == filter)
        else {
            continue;
        };
        for key in BROAD_TEXT_KEYS {
            let (l, r) = (entry.get(*key), other.get(*key));
            if l != r {
                found.push(Difference {
                    field: format!("broad_filters[{}].{key}", shown(filter)),
                    detail: format!("expected {}, found {}", shown(l), shown(r)),
                    decision: false,
                });
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt() -> Value {
        json!({
            "merge_base": "a", "merge_bases": ["a"], "changed_modules": [{"path": "x.rs"}],
            "suggested_filters": ["rsid=shard:s:test(a)", "rsid=shard:s:test(b)"],
            "worker_filters": ["rsid=shard:s:test(a)"], "priority_filters": [],
            "slow_tier": {"status": "excluded", "tests": 138}, "desktop": {"selected": false},
            "migrations": {"new": [], "numbering_conflict": false},
            "broad_filters": [{"filter": "rsid=shard:s:launch", "stop": "function bound",
                               "worker_bounded": true, "layers": 3, "reason": "at line 9"}],
            "direct_observer_filters": [{"filter": "rsid=shard:s:test(a)", "distance": 1}],
            "direct_observers": {"tests": 1}, "timings": {"filters": 12.5}
        })
    }

    #[test]
    fn identical_derivations_agree_and_fields_outside_the_table_are_ignored() {
        let mut actual = receipt();
        actual["timings"] = json!({"filters": 99});
        assert_eq!(compare(&receipt(), &actual), Vec::new());
    }

    #[test]
    fn a_reordered_selection_is_a_decision_difference_named_as_order_only() {
        let mut actual = receipt();
        actual["suggested_filters"] = json!(["rsid=shard:s:test(b)", "rsid=shard:s:test(a)"]);
        let found = compare(&receipt(), &actual);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].field, "suggested_filters");
        assert!(found[0].decision);
        assert!(
            found[0]
                .detail
                .starts_with("same 2 members, order differs from index 0")
        );
    }

    #[test]
    fn a_member_difference_names_each_side_bounded() {
        let mut actual = receipt();
        let many: Vec<String> = (0..9).map(|i| format!("rsid=shard:s:test(n{i})")).collect();
        actual["worker_filters"] = json!(many);
        let found = compare(&receipt(), &actual);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].detail,
            "expected 1 items, found 9; only expected (1): [\"rsid=shard:s:test(a)\"]; only found (9): [\"rsid=shard:s:test(n0)\", \"rsid=shard:s:test(n1)\", \"rsid=shard:s:test(n2)\", \"rsid=shard:s:test(n3)\", \"rsid=shard:s:test(n4)\", ... 4 more]"
        );
    }

    #[test]
    fn object_fields_report_each_differing_key_and_absent_fields_differ() {
        let mut actual = receipt();
        actual["slow_tier"]["status"] = json!("selected");
        actual["migrations"]["new"] = json!([191]);
        actual.as_object_mut().unwrap().remove("desktop");
        let found: Vec<String> = compare(&receipt(), &actual)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            found,
            [
                "differs slow_tier.status: expected \"excluded\", found \"selected\"",
                "differs desktop: expected {\"selected\":false}, found absent",
                "differs migrations.new: expected 0 items, found 1; only expected (0): []; only found (1): [191]",
            ]
        );
    }

    #[test]
    fn broad_entry_metadata_decides_but_its_reason_text_is_a_note() {
        let mut actual = receipt();
        actual["broad_filters"][0]["reason"] = json!("at line 10");
        let found = compare(&receipt(), &actual);
        assert_eq!(found.len(), 1);
        assert!(!found[0].decision);
        assert_eq!(decision_differences(&found), 0);
        assert_eq!(
            found[0].field,
            "broad_filters[\"rsid=shard:s:launch\"].reason"
        );

        actual["broad_filters"][0]["worker_bounded"] = json!(false);
        actual["direct_observers"]["tests"] = json!(2);
        let found = compare(&receipt(), &actual);
        assert_eq!(decision_differences(&found), 2);
        assert_eq!(found[0].field, "broad_filters");
        assert_eq!(found[2].field, "direct_observers.tests");
    }

    #[test]
    fn long_values_are_clipped_on_a_character_boundary() {
        let long = Value::String("é".repeat(400));
        let text = clip(&long);
        assert!(text.ends_with("(802 bytes)"));
        assert!(text.len() < TEXT_LIMIT + 30);
    }
}
