//! Red scent (hub #7221, research T3): what the daemon has seen of one failing
//! test, exported to a `scoped_test` run beside the known-failure records.
//!
//! The rule lives here, once, so the daemon's export and the runner's verdict
//! read the same words. It is code, not a model:
//!
//! * A failing test counts as a baseline red through the scent only when the
//!   daemon saw it **red on the rolling base** inside [`RED_SCENT_WINDOW_SECS`]
//!   and has seen no green on the rolling base since. The runner additionally
//!   requires that its own exact replay on the base reproduced the failure, so
//!   a test red only on the worker's own source is never excused (G4).
//! * Co-occurrence is annotation only. `other_session_reds` (the same test red
//!   in worker receipts of other sessions) never reaches [`judge`]: four of the
//!   most shared failing tests are contract guards each change tripped itself.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How long a red sighting on the rolling base stays fresh. A constant, not a
/// setting: it equals the known-failure snapshot's own 24 h age bound
/// (hub #7221 design choice, no operator surface needed).
pub const RED_SCENT_WINDOW_SECS: i64 = 24 * 3600;

/// Most tests one export carries (newest sightings first), so a mass failure
/// cannot grow the sidecar past its 8 MiB read bound.
pub const RED_SCENT_MAX_TESTS: usize = 2000;

/// Most distinct session ids one entry names.
pub const RED_SCENT_MAX_SESSIONS: usize = 16;

/// A source of a sighting. The storage `CHECK` repeats this list.
pub const SOURCE_WORKER_RECEIPT: &str = "worker_receipt";
pub const SOURCE_BASE_RUN: &str = "base_run";
pub const SOURCE_GATE_BASE_RED: &str = "gate_base_red";

/// One observation of a test on the rolling base.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RollingSighting {
    pub sha: String,
    /// RFC3339.
    pub observed_at: String,
    pub source: String,
}

/// Everything the daemon knows about one test inside the window.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScentEntry {
    /// The newest red the rolling base showed.
    #[serde(default)]
    pub red_on_rolling: Option<RollingSighting>,
    /// The newest green the rolling base showed.
    #[serde(default)]
    pub green_on_rolling: Option<RollingSighting>,
    /// Distinct other sessions whose worker receipts showed it red (annotation
    /// only; the session that asked is excluded by the exporter).
    #[serde(default)]
    pub other_session_reds: u32,
    /// Sightings in the window by source (annotation only).
    #[serde(default)]
    pub counts: BTreeMap<String, u32>,
}

/// The rule's verdict for one test.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    /// Red on rolling inside the window and not green since.
    RollingRed { sha: String, age_secs: i64 },
    /// No red sighting on the rolling base at all.
    NoRollingRed,
    /// The newest red on rolling is older than the window (or in the future).
    Stale { age_secs: i64 },
    /// The rolling base was green at or after the newest red.
    GreenAfterRed { red_sha: String, green_sha: String },
    /// The entry could not be read; never an excuse.
    Unreadable,
}

fn parse(stamp: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Apply the rule. Only [`Verdict::RollingRed`] excuses anything.
#[must_use]
pub fn judge(entry: &ScentEntry, now: DateTime<Utc>) -> Verdict {
    let Some(red) = &entry.red_on_rolling else {
        return Verdict::NoRollingRed;
    };
    let Some(red_at) = parse(&red.observed_at) else {
        return Verdict::Unreadable;
    };
    let age_secs = (now - red_at).num_seconds();
    if !(0..RED_SCENT_WINDOW_SECS).contains(&age_secs) {
        return Verdict::Stale { age_secs };
    }
    if let Some(green) = &entry.green_on_rolling {
        match parse(&green.observed_at) {
            Some(green_at) if green_at >= red_at => {
                return Verdict::GreenAfterRed {
                    red_sha: red.sha.clone(),
                    green_sha: green.sha.clone(),
                };
            }
            Some(_) => {}
            // A green that cannot be dated cannot be ruled out: no excuse.
            None => return Verdict::Unreadable,
        }
    }
    Verdict::RollingRed {
        sha: red.sha.clone(),
        age_secs,
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn age(secs: i64) -> String {
    match secs {
        s if s < 90 => format!("{s}s ago"),
        s if s < 5400 => format!("{}m ago", s / 60),
        s => format!("{}h ago", s / 3600),
    }
}

/// The receipt annotation for one failing test, or none: "red on rolling at
/// <sha>, <age>", or "red in N other sessions in 24 h, green on rolling".
#[must_use]
pub fn annotation(entry: &ScentEntry, now: DateTime<Utc>) -> Option<String> {
    match judge(entry, now) {
        Verdict::RollingRed { sha, age_secs } => {
            return Some(format!(
                "red on rolling at {}, {}",
                short(&sha),
                age(age_secs)
            ));
        }
        Verdict::Unreadable => return None,
        Verdict::GreenAfterRed { .. } | Verdict::NoRollingRed | Verdict::Stale { .. } => {}
    }
    if entry.other_session_reds == 0 {
        return None;
    }
    let mut text = format!("red in {} other sessions in 24 h", entry.other_session_reds);
    match entry.green_on_rolling.as_ref().filter(|g| {
        parse(&g.observed_at).is_some_and(|t| (now - t).num_seconds() < RED_SCENT_WINDOW_SECS)
    }) {
        Some(green) => text.push_str(&format!(", green on rolling at {}", short(&green.sha))),
        None => text.push_str(", not seen red on rolling"),
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-17T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn at(secs_ago: i64, now: DateTime<Utc>) -> String {
        (now - chrono::Duration::seconds(secs_ago)).to_rfc3339()
    }

    fn sighting(sha: &str, secs_ago: i64, now: DateTime<Utc>) -> RollingSighting {
        RollingSighting {
            sha: sha.into(),
            observed_at: at(secs_ago, now),
            source: SOURCE_BASE_RUN.into(),
        }
    }

    #[test]
    fn a_fresh_red_on_rolling_is_the_only_verdict_that_excuses() {
        let now = fixed();
        let entry = ScentEntry {
            red_on_rolling: Some(sighting(&"a".repeat(40), 600, now)),
            ..ScentEntry::default()
        };
        assert_eq!(
            judge(&entry, now),
            Verdict::RollingRed {
                sha: "a".repeat(40),
                age_secs: 600
            }
        );
        assert_eq!(
            annotation(&entry, now).as_deref(),
            Some("red on rolling at aaaaaaaaaaaa, 10m ago")
        );
    }

    #[test]
    fn co_occurrence_alone_never_excuses() {
        let now = fixed();
        let entry = ScentEntry {
            other_session_reds: 7,
            counts: BTreeMap::from([(SOURCE_WORKER_RECEIPT.to_string(), 7)]),
            ..ScentEntry::default()
        };
        assert_eq!(judge(&entry, now), Verdict::NoRollingRed);
        assert_eq!(
            annotation(&entry, now).as_deref(),
            Some("red in 7 other sessions in 24 h, not seen red on rolling")
        );
    }

    #[test]
    fn a_red_outside_the_window_is_stale_and_never_excuses() {
        let now = fixed();
        let entry = ScentEntry {
            red_on_rolling: Some(sighting("b", RED_SCENT_WINDOW_SECS + 1, now)),
            ..ScentEntry::default()
        };
        assert!(matches!(judge(&entry, now), Verdict::Stale { .. }));
        assert_eq!(annotation(&entry, now), None);
        // A red stamped in the future is not a sighting either.
        let future = ScentEntry {
            red_on_rolling: Some(sighting("b", -60, now)),
            ..ScentEntry::default()
        };
        assert!(matches!(judge(&future, now), Verdict::Stale { .. }));
    }

    #[test]
    fn a_green_on_rolling_after_the_red_cancels_it() {
        let now = fixed();
        let entry = ScentEntry {
            red_on_rolling: Some(sighting("red", 3600, now)),
            green_on_rolling: Some(sighting("green", 60, now)),
            other_session_reds: 2,
            ..ScentEntry::default()
        };
        assert_eq!(
            judge(&entry, now),
            Verdict::GreenAfterRed {
                red_sha: "red".into(),
                green_sha: "green".into()
            }
        );
        assert_eq!(
            annotation(&entry, now).as_deref(),
            Some("red in 2 other sessions in 24 h, green on rolling at green")
        );
    }

    #[test]
    fn a_green_older_than_the_red_does_not_cancel_it() {
        let now = fixed();
        let entry = ScentEntry {
            red_on_rolling: Some(sighting("red", 60, now)),
            green_on_rolling: Some(sighting("green", 3600, now)),
            ..ScentEntry::default()
        };
        assert!(matches!(judge(&entry, now), Verdict::RollingRed { .. }));
    }

    #[test]
    fn an_unreadable_stamp_is_never_an_excuse() {
        let now = fixed();
        let bad = RollingSighting {
            sha: "x".into(),
            observed_at: "soon".into(),
            source: SOURCE_BASE_RUN.into(),
        };
        let entry = ScentEntry {
            red_on_rolling: Some(bad.clone()),
            ..ScentEntry::default()
        };
        assert_eq!(judge(&entry, now), Verdict::Unreadable);
        let entry = ScentEntry {
            red_on_rolling: Some(sighting("red", 60, now)),
            green_on_rolling: Some(bad),
            ..ScentEntry::default()
        };
        assert_eq!(judge(&entry, now), Verdict::Unreadable);
    }
}
