// #9254: typed known-red policy and the `qa_deployable` mark.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const KNOWN_RED_MAX_AGE_HOURS: i64 = 72;
// #9258: most entries one line-health report lists; the rest are counted.
pub const KNOWN_RED_MAX_LISTED: usize = 8;
pub const KNOWN_RED_REQUEST_INVALID: &str = "known_red_request_invalid";
pub const KNOWN_RED_NOT_FOUND: &str = "known_red_not_found";
pub const KNOWN_RED_NOT_FAILS_SAFE: &str = "known_red_not_fails_safe";
pub const KNOWN_RED_MAX_REASON_BYTES: usize = 1024;
pub const KNOWN_RED_MAX_TEST_ID_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownRedPolicyActionV1 {
    SetFailsSafe,
    ClearFailsSafe,
    Renew,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSetKnownRedPolicyRequestV1 {
    pub owner_issue: i64,
    pub test_id: String,
    pub action: KnownRedPolicyActionV1,
    pub reason: String,
}

impl AgentSetKnownRedPolicyRequestV1 {
    /// # Errors
    /// `known_red_request_invalid` for a non-positive Issue number, an empty, oversized or control-character test id or reason.
    pub fn validate(&self) -> Result<(), &'static str> {
        let text_ok = |text: &str, max: usize| {
            !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
        };
        if self.owner_issue <= 0
            || !text_ok(&self.test_id, KNOWN_RED_MAX_TEST_ID_BYTES)
            || !text_ok(&self.reason, KNOWN_RED_MAX_REASON_BYTES)
        {
            return Err(KNOWN_RED_REQUEST_INVALID);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownRedRenewalV1 {
    pub manager_session: Uuid,
    pub reason: String,
    pub renewed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownRedEntryV1 {
    pub owner_issue: i64,
    pub test_id: String,
    pub fails_safe: bool,
    pub reason: String,
    pub set_by_session: Uuid,
    pub recorded_at: String,
    pub renewals: Vec<KnownRedRenewalV1>,
}

impl KnownRedEntryV1 {
    #[must_use]
    pub fn fresh_since(&self) -> Option<DateTime<Utc>> {
        std::iter::once(self.recorded_at.as_str())
            .chain(self.renewals.iter().map(|r| r.renewed_at.as_str()))
            .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc))
            .max()
    }

    #[must_use]
    pub fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.fresh_since()
            .map(|at| at + Duration::hours(KNOWN_RED_MAX_AGE_HOURS))
    }

    /// #9258: how old the entry is at `now`, from its newest stamp; `None` when no stamp parses.
    #[must_use]
    pub fn age_at(&self, now: DateTime<Utc>) -> Option<Duration> {
        self.fresh_since().map(|at| now - at)
    }

    /// #9258: whether the entry blocks at `now`: past its 72 h limit, or undatable so never provably fresh (the same reading as [`known_red_refusal`]).
    #[must_use]
    pub fn blocks_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at().is_none_or(|expires| expires < now)
    }
}

/// #9258: the line-health known-red list: each entry with its owner Issue and age, an entry past the 72 h limit marked blocking.
#[must_use]
pub fn known_red_report(entries: &[KnownRedEntryV1], now: DateTime<Utc>) -> String {
    if entries.is_empty() {
        return "known_reds=none".to_owned();
    }
    let blocking = entries.iter().filter(|entry| entry.blocks_at(now)).count();
    let listed = entries
        .iter()
        .take(KNOWN_RED_MAX_LISTED)
        .map(|entry| {
            let age = entry.age_at(now).map_or_else(
                || "unknown".to_owned(),
                |age| format!("{}h", age.num_hours().max(0)),
            );
            format!(
                "#{} {} age={age} fails_safe={} blocking={}",
                entry.owner_issue,
                entry.test_id,
                if entry.fails_safe { "yes" } else { "no" },
                if entry.blocks_at(now) { "yes" } else { "no" },
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!(
        "known_reds={} limit={KNOWN_RED_MAX_AGE_HOURS}h blocking={blocking}: {listed}",
        entries.len()
    );
    if entries.len() > KNOWN_RED_MAX_LISTED {
        text = format!("{text}, and {} more", entries.len() - KNOWN_RED_MAX_LISTED);
    }
    text
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSetKnownRedPolicyReceiptV1 {
    pub entry: KnownRedEntryV1,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownRedFacts {
    pub entry: Option<KnownRedEntryV1>,
    pub owner_status: Option<String>,
    pub owner_priority: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedKnownRedV1 {
    pub owner_issue: i64,
    pub test_id: String,
    /// #9257: the accepted entry's age in seconds, absent on an older mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_age_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingQaDeployableV1 {
    pub sha: String,
    pub passed_at: String,
    pub job_id: Option<Uuid>,
    #[serde(default)]
    pub accepted_known_reds: Vec<AcceptedKnownRedV1>,
}

#[must_use]
pub fn parse_known_failure(entry: &str) -> Option<(i64, String)> {
    let body = entry
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once(" ["))
        .map_or(entry, |(body, _)| body);
    let (issue, identity) = body.strip_prefix('#')?.split_once(' ')?;
    let identity = identity.trim();
    (!identity.is_empty()).then_some(())?;
    Some((issue.parse().ok().filter(|n| *n > 0)?, identity.to_owned()))
}

#[must_use]
pub fn known_red_refusal(facts: &KnownRedFacts, now: DateTime<Utc>) -> Option<&'static str> {
    let Some(entry) = facts.entry.as_ref() else {
        return Some("no_policy_entry");
    };
    if !matches!(facts.owner_status.as_deref(), Some("Open" | "InProgress")) {
        return Some("owner_not_open");
    }
    if !matches!(facts.owner_priority, Some(1 | 2)) {
        return Some("owner_priority_not_p1_p2");
    }
    if !entry.fails_safe {
        return Some("fails_safe_unset");
    }
    match entry.expires_at() {
        Some(expires) if expires >= now => None,
        _ => Some("entry_older_than_72h"),
    }
}

/// # Errors
/// A `(failing entry, refusal code)` pair for the first red that does not qualify.
pub fn accept_known_reds(
    known: &[String],
    now: DateTime<Utc>,
    mut lookup: impl FnMut(i64, &str) -> KnownRedFacts,
) -> Result<Vec<AcceptedKnownRedV1>, (String, &'static str)> {
    let mut accepted = Vec::new();
    for line in known {
        let Some((owner_issue, identity)) = parse_known_failure(line) else {
            return Err((line.clone(), "no_owner_issue"));
        };
        let facts = lookup(owner_issue, &identity);
        if let Some(refusal) = known_red_refusal(&facts, now) {
            return Err((line.clone(), refusal));
        }
        let fresh_since = facts.entry.as_ref().and_then(KnownRedEntryV1::fresh_since);
        let test_id = facts.entry.map_or(identity, |entry| entry.test_id.clone());
        let accepted_red = AcceptedKnownRedV1 {
            owner_issue,
            test_id,
            entry_age_secs: fresh_since.map(|at| (now - at).num_seconds().max(0)),
        };
        if !accepted.contains(&accepted_red) {
            accepted.push(accepted_red);
        }
    }
    Ok(accepted)
}

// #9299: a failed fact lookup is the caller's retryable error, never read as an entry that does not qualify.
///
/// # Errors
/// The first lookup error, before any refusal is judged.
pub fn try_accept_known_reds<E>(
    known: &[String],
    now: DateTime<Utc>,
    mut lookup: impl FnMut(i64, &str) -> Result<KnownRedFacts, E>,
) -> Result<Result<Vec<AcceptedKnownRedV1>, (String, &'static str)>, E> {
    let mut failed = None;
    let verdict = accept_known_reds(known, now, |issue, identity| {
        if failed.is_some() {
            return empty_facts();
        }
        lookup(issue, identity).unwrap_or_else(|error| {
            failed = Some(error);
            empty_facts()
        })
    });
    failed.map_or(Ok(verdict), Err)
}

fn empty_facts() -> KnownRedFacts {
    KnownRedFacts {
        entry: None,
        owner_status: None,
        owner_priority: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hours_ago: i64, now: DateTime<Utc>) -> String {
        (now - Duration::hours(hours_ago)).to_rfc3339()
    }

    fn facts(
        now: DateTime<Utc>,
        fails_safe: bool,
        hours_ago: i64,
        priority: Option<i64>,
        status: &str,
    ) -> KnownRedFacts {
        KnownRedFacts {
            entry: Some(KnownRedEntryV1 {
                owner_issue: 9198,
                test_id: "busy::churn".into(),
                fails_safe,
                reason: "keeps every root".into(),
                set_by_session: Uuid::nil(),
                recorded_at: at(hours_ago, now),
                renewals: Vec::new(),
            }),
            owner_status: Some(status.into()),
            owner_priority: priority,
        }
    }

    #[test]
    fn known_failure_lines_name_owner_and_identity() {
        assert_eq!(
            parse_known_failure("#7 rsid a::known_crash [crash]"),
            Some((7, "rsid a::known_crash".into()))
        );
        assert_eq!(
            parse_known_failure("#1016 rsid a::known"),
            Some((1016, "rsid a::known".into()))
        );
        assert_eq!(parse_known_failure("rsid a::known"), None);
        assert_eq!(parse_known_failure("#0 rsid a::known"), None);
        assert_eq!(parse_known_failure("#7"), None);
    }

    #[test]
    fn a_qualifying_entry_is_accepted_and_each_gap_refuses() {
        let now = Utc::now();
        assert_eq!(
            known_red_refusal(&facts(now, true, 1, Some(1), "Open"), now),
            None
        );
        assert_eq!(
            known_red_refusal(&facts(now, true, 1, Some(2), "InProgress"), now),
            None
        );
        assert_eq!(
            known_red_refusal(&facts(now, true, 1, Some(3), "Open"), now),
            Some("owner_priority_not_p1_p2")
        );
        assert_eq!(
            known_red_refusal(&facts(now, true, 1, None, "Open"), now),
            Some("owner_priority_not_p1_p2")
        );
        assert_eq!(
            known_red_refusal(&facts(now, true, 1, Some(1), "Closed"), now),
            Some("owner_not_open")
        );
        assert_eq!(
            known_red_refusal(&facts(now, false, 1, Some(1), "Open"), now),
            Some("fails_safe_unset")
        );
        assert_eq!(
            known_red_refusal(&facts(now, true, 73, Some(1), "Open"), now),
            Some("entry_older_than_72h")
        );
        let none = KnownRedFacts {
            entry: None,
            owner_status: Some("Open".into()),
            owner_priority: Some(1),
        };
        assert_eq!(known_red_refusal(&none, now), Some("no_policy_entry"));
    }

    #[test]
    fn a_renewal_restarts_the_72_hour_window() {
        let now = Utc::now();
        let mut old = facts(now, true, 100, Some(1), "Open");
        assert_eq!(known_red_refusal(&old, now), Some("entry_older_than_72h"));
        old.entry
            .as_mut()
            .unwrap()
            .renewals
            .push(KnownRedRenewalV1 {
                manager_session: Uuid::nil(),
                reason: "still fails safe".into(),
                renewed_at: at(2, now),
            });
        assert_eq!(known_red_refusal(&old, now), None);
    }

    #[test]
    fn accept_known_reds_stops_at_the_first_unqualified_red() {
        let now = Utc::now();
        let good = vec!["#9198 rsid busy::churn".to_owned()];
        let accepted =
            accept_known_reds(&good, now, |_, _| facts(now, true, 1, Some(1), "Open")).unwrap();
        assert_eq!(
            accepted,
            vec![AcceptedKnownRedV1 {
                owner_issue: 9198,
                test_id: "busy::churn".into(),
                entry_age_secs: Some(3600)
            }]
        );
        let mixed = vec![
            "#9198 rsid busy::churn".to_owned(),
            "#5 rsid other::red".to_owned(),
        ];
        let refused = accept_known_reds(&mixed, now, |issue, _| {
            if issue == 9198 {
                facts(now, true, 1, Some(1), "Open")
            } else {
                facts(now, true, 1, Some(3), "Open")
            }
        })
        .unwrap_err();
        assert_eq!(
            refused,
            ("#5 rsid other::red".to_owned(), "owner_priority_not_p1_p2")
        );
    }

    // #9299: a failed fact lookup is returned to the caller, never read as a refusal.
    #[test]
    fn try_accept_known_reds_returns_a_lookup_error_9299() {
        let now = Utc::now();
        let known = vec!["#9198 rsid busy::churn".to_owned()];
        let failed: Result<_, &str> = try_accept_known_reds(&known, now, |_, _| Err("io"));
        assert_eq!(failed.unwrap_err(), "io");
        let found: Result<_, &str> =
            try_accept_known_reds(&known, now, |_, _| Ok(facts(now, true, 1, Some(1), "Open")));
        assert_eq!(found.unwrap().unwrap().len(), 1);
    }

    #[test]
    fn request_validation_refuses_empty_and_non_positive_fields() {
        let ok = AgentSetKnownRedPolicyRequestV1 {
            owner_issue: 9198,
            test_id: "busy::churn".into(),
            action: KnownRedPolicyActionV1::SetFailsSafe,
            reason: "keeps every root".into(),
        };
        assert_eq!(ok.validate(), Ok(()));
        for bad in [
            AgentSetKnownRedPolicyRequestV1 {
                owner_issue: 0,
                ..ok.clone()
            },
            AgentSetKnownRedPolicyRequestV1 {
                test_id: " ".into(),
                ..ok.clone()
            },
            AgentSetKnownRedPolicyRequestV1 {
                reason: String::new(),
                ..ok.clone()
            },
        ] {
            assert_eq!(bad.validate(), Err(KNOWN_RED_REQUEST_INVALID));
        }
    }

    #[test]
    fn the_report_lists_each_known_red_with_its_owner_issue_and_age_9258() {
        let now = Utc::now();
        let entry = |owner: i64, test_id: &str, hours: i64| KnownRedEntryV1 {
            owner_issue: owner,
            test_id: test_id.into(),
            fails_safe: true,
            reason: "keeps every root".into(),
            set_by_session: Uuid::nil(),
            recorded_at: at(hours, now),
            renewals: Vec::new(),
        };
        assert_eq!(known_red_report(&[], now), "known_reds=none");

        let report = known_red_report(
            &[
                entry(9198, "busy::churn", 50),
                entry(9100, "other::red", 80),
            ],
            now,
        );
        assert!(
            report.contains("#9198 busy::churn age=50h fails_safe=yes blocking=no"),
            "{report}"
        );
        assert!(
            report.contains("#9100 other::red age=80h fails_safe=yes blocking=yes"),
            "{report}"
        );
        assert!(
            report.contains("known_reds=2 limit=72h blocking=1"),
            "{report}"
        );

        let mut renewed = entry(9198, "busy::churn", 80);
        renewed.renewals.push(KnownRedRenewalV1 {
            manager_session: Uuid::nil(),
            reason: "still fails safe".into(),
            renewed_at: at(1, now),
        });
        let report = known_red_report(&[renewed], now);
        assert!(report.contains("age=1h"), "{report}");
        assert!(report.contains("blocking=no"), "{report}");
    }

    #[test]
    fn an_entry_past_its_limit_blocks_and_an_undatable_one_blocks_too_9258() {
        let now = Utc::now();
        let mut entry = facts(now, true, 1, Some(1), "Open").entry.unwrap();
        assert!(!entry.blocks_at(now));
        assert_eq!(entry.age_at(now).unwrap().num_hours(), 1);
        entry.recorded_at = "not a stamp".into();
        assert!(entry.blocks_at(now));
        assert_eq!(entry.age_at(now), None);
    }
}
