//! #7219 slice 1: what a queue entry records at enqueue so the decisions about
//! the queue (will this entry pass its gate; does it overlap in-flight work) can
//! be evaluated later: the session that produced the commit, the `scoped_test`
//! receipt that verified it, and the changed files with line counts and crates.
//!
//! Recording is observation only. A field the daemon cannot determine is stored
//! as `None` beside a short typed reason code (`no_receipt_found`,
//! `diff_unavailable`, ...); it is never a refusal, a retry or a wait, and no
//! admission, batching, filter derivation, gate verdict or publication reads it.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Most changed files one recorded diff lists; the totals and crates still
/// cover every path.
pub const QUEUE_PROVENANCE_MAX_FILES: usize = 200;
/// Most changed crates one recorded diff lists.
pub const QUEUE_PROVENANCE_MAX_CRATES: usize = 64;
/// Longest recorded path, in bytes (a longer one is cut on a char boundary).
pub const QUEUE_PROVENANCE_MAX_PATH_BYTES: usize = 240;

/// No `scoped_test` (or profile verification) job exists for the producing
/// session.
pub const PROVENANCE_NO_RECEIPT_FOUND: &str = "no_receipt_found";
/// The jobs of the producing session could not be read.
pub const PROVENANCE_RECEIPT_UNREADABLE: &str = "receipt_unreadable";
/// The source arrived in a satellite report: the hub holds no receipt and does
/// not know the producing session.
pub const PROVENANCE_SATELLITE_REPORT: &str = "satellite_report";
/// The changed paths could not be read (git failed or was cut short).
pub const PROVENANCE_DIFF_UNAVAILABLE: &str = "diff_unavailable";
/// The source has no merge base with rolling to diff against.
pub const PROVENANCE_NO_MERGE_BASE: &str = "no_merge_base";
/// A generic Cargo entry records no RSI diff facts.
pub const PROVENANCE_GATE_NOT_RSI: &str = "gate_not_rsi";

/// One changed file: line counts from `git diff --numstat`. A binary file has
/// no counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueFileStatV1 {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
}

/// The source's diff against its merge base with rolling, bounded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueDiffStatV1 {
    /// The first [`QUEUE_PROVENANCE_MAX_FILES`] changed files, in git's order.
    pub files: Vec<QueueFileStatV1>,
    /// Every changed file, listed or not.
    pub files_total: u64,
    pub added_total: u64,
    pub deleted_total: u64,
    /// `files` (or `crates`) is shorter than the diff.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The `crates/<name>` directories the changed paths fall in, sorted.
    pub crates: Vec<String>,
}

/// The `scoped_test` job the queue found for the source and its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueScopedTestV1 {
    pub job_id: Uuid,
    /// The session that owns the job (a manager's own run in the producer's
    /// worktree counts, so it can differ from `producer_session_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_owner_session_id: Option<Uuid>,
    /// `green`, or the stable `candidate_*` refusal code of the receipt verdict
    /// (a head mismatch, a red run, ...).
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

pub const QUEUE_CLAIM_VERSION: u32 = 1;

/// Format: `{"v": 1, "completes": [8510, 8511], "stated": true}`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueClaimV1 {
    pub v: u32,
    pub completes: Vec<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stated: bool,
    // #9144: the daemon's own mark that an approved independent review of exactly this source released the review-label hold.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewed: bool,
}

impl QueueClaimV1 {
    // #8510: `stated` is a manager's own list; a producer's claim (false) never releases a manager-acknowledgement hold.
    #[must_use]
    pub fn new(mut completes: Vec<i64>, stated: bool) -> Self {
        completes.sort_unstable();
        completes.dedup();
        Self {
            v: QUEUE_CLAIM_VERSION,
            completes,
            stated,
            reviewed: false,
        }
    }

    #[must_use]
    pub fn reviewed(mut self, reviewed: bool) -> Self {
        self.reviewed = reviewed;
        self
    }

    // #9252: `reviewed` is daemon-derived, so idempotency replay compares only the caller-owned claim fields.
    #[must_use]
    pub fn same_request(left: Option<&Self>, right: Option<&Self>) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => {
                left.v == right.v
                    && left.completes == right.completes
                    && left.stated == right.stated
            }
            (None, None) => true,
            _ => false,
        }
    }

    #[must_use]
    pub fn release(&self) -> crate::issue_closure::ClaimRelease {
        use crate::issue_closure::ClaimRelease;
        match (self.stated, self.reviewed) {
            (true, _) => ClaimRelease::Stated,
            (false, true) => ClaimRelease::Reviewed,
            (false, false) => ClaimRelease::Held,
        }
    }

    // #8510: a member of another version, or one that does not parse, is no claim and closes nothing.
    #[must_use]
    pub fn read(member: Option<&str>) -> Option<Self> {
        member
            .and_then(|text| serde_json::from_str::<Self>(text).ok())
            .filter(|claim| claim.v == QUEUE_CLAIM_VERSION)
    }

    // #8510: a producer's claim names its linked Issue only when it holds the typed green.
    #[must_use]
    pub fn produced(issue: Option<i64>, held: bool) -> Self {
        Self::new(issue.filter(|_| held).into_iter().collect(), false)
    }

    // #8510: X8, a manager states the claim; a producer's claim comes only from the typed green it holds.
    /// # Errors
    /// `queue_completes_required` when a manager links an Issue and states no claim.
    pub fn for_entry(by: Claimant<'_>, issue: Option<i64>) -> Result<Option<Self>, String> {
        Ok(match (by, issue) {
            (Claimant::Manager(Some(completes), appointed), _) => {
                Some(Self::new(completes.to_vec(), appointed))
            }
            (Claimant::Manager(None, _), Some(issue)) => {
                return Err(super::completes_required_refusal(issue));
            }
            (Claimant::Manager(None, _), None) => None,
            (Claimant::GreenReport, _) => Some(Self::produced(issue, true)),
            (Claimant::Satellite { attested }, _) => Some(Self::produced(issue, attested)),
        })
    }
}

/// Format: `Manager(completes, appointed)`
pub enum Claimant<'a> {
    Manager(Option<&'a [i64]>, bool),
    GreenReport,
    Satellite { attested: bool },
}

// #8688: the typed pre-merge receipt that admitted this entry; revalidated at queue claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueReviewProofV1 {
    pub issue: i64,
    pub assignment_id: Uuid,
    pub receipt_fingerprint: String,
}

/// What the queue recorded about an entry's source at enqueue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueProvenanceV1 {
    /// The worker or topology node session whose sandbox produced the commit
    /// (not the enqueuing manager).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_test: Option<QueueScopedTestV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_test_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<QueueDiffStatV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<QueueClaimV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<QueueReviewProofV1>,
}

fn cut(path: &str) -> String {
    if path.len() <= QUEUE_PROVENANCE_MAX_PATH_BYTES {
        return path.to_owned();
    }
    let mut end = QUEUE_PROVENANCE_MAX_PATH_BYTES;
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    path[..end].to_owned()
}

/// The crate directory of `path` (`crates/<name>/...`), if it is in one.
fn crate_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("crates/")?;
    let (name, _) = rest.split_once('/')?;
    (!name.is_empty()).then_some(name)
}

impl QueueDiffStatV1 {
    /// Parse the output of `git diff --numstat --no-renames`: one
    /// `added<TAB>deleted<TAB>path` line per file, `-` counts for a binary
    /// file. A line that does not parse is skipped. The record is bounded
    /// whatever the diff's width.
    #[must_use]
    pub fn parse_numstat(output: &str) -> Self {
        let mut stat = Self::default();
        let mut crates = std::collections::BTreeSet::new();
        for line in output.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(added), Some(deleted), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            let (added, deleted) = (added.parse::<u64>().ok(), deleted.parse::<u64>().ok());
            stat.files_total += 1;
            stat.added_total = stat.added_total.saturating_add(added.unwrap_or(0));
            stat.deleted_total = stat.deleted_total.saturating_add(deleted.unwrap_or(0));
            if let Some(name) = crate_of(path) {
                crates.insert(name.to_owned());
            }
            if stat.files.len() < QUEUE_PROVENANCE_MAX_FILES {
                stat.files.push(QueueFileStatV1 {
                    path: cut(path),
                    added,
                    deleted,
                });
            } else {
                stat.truncated = true;
            }
        }
        if crates.len() > QUEUE_PROVENANCE_MAX_CRATES {
            stat.truncated = true;
        }
        stat.crates = crates
            .into_iter()
            .take(QUEUE_PROVENANCE_MAX_CRATES)
            .collect();
        stat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_enqueue_path_states_its_claim_and_a_manager_link_without_one_is_refused_8510() {
        let claim = |by, issue| {
            let claim = QueueClaimV1::for_entry(by, issue).unwrap();
            claim.map(|claim| (claim.completes, claim.stated))
        };
        let linked = Some(7);
        let stated = Claimant::Manager(Some(&[9, 7]), true);
        assert_eq!(claim(stated, linked), Some((vec![7, 9], true)));
        assert_eq!(
            claim(Claimant::Manager(Some(&[]), true), linked),
            Some((vec![], true))
        );
        assert_eq!(claim(Claimant::Manager(None, true), None), None);
        let lead = Claimant::Manager(Some(&[7]), false);
        assert_eq!(claim(lead, linked), Some((vec![7], false)));
        let refusal = QueueClaimV1::for_entry(Claimant::Manager(None, true), linked).unwrap_err();
        assert!(refusal.starts_with("queue_completes_required"), "{refusal}");
        assert!(refusal.contains("`completes: [7]`") && refusal.contains("`completes: []`"));
        assert_eq!(claim(Claimant::GreenReport, linked), Some((vec![7], false)));
        for (held, completes) in [(true, vec![7]), (false, vec![])] {
            let land = QueueClaimV1::produced(linked, held);
            assert_eq!((land.completes, land.stated), (completes.clone(), false));
            let satellite = Claimant::Satellite { attested: held };
            assert_eq!(claim(satellite, linked), Some((completes, false)));
        }
    }

    #[test]
    fn numstat_records_counts_binary_files_and_crates() {
        let stat = QueueDiffStatV1::parse_numstat(
            "10\t2\tcrates/rsid-store/src/a.rs\n-\t-\tdocs/logo.png\n3\t0\tcrates/rsid/src/b.rs\n4\t1\tcrates/rsid-store/src/c.rs\nnot a line\n",
        );
        assert_eq!(stat.files_total, 4);
        assert_eq!((stat.added_total, stat.deleted_total), (17, 3));
        assert_eq!(stat.crates, ["rsid", "rsid-store"]);
        assert!(!stat.truncated);
        assert_eq!(stat.files[1].added, None);
        assert_eq!(stat.files[1].path, "docs/logo.png");
    }

    #[test]
    fn a_huge_diff_keeps_totals_and_truncates_the_listing() {
        let output: String = (0..QUEUE_PROVENANCE_MAX_FILES + 50)
            .map(|index| format!("1\t1\tcrates/c{index}/f.rs\n"))
            .collect();
        let stat = QueueDiffStatV1::parse_numstat(&output);
        assert_eq!(stat.files.len(), QUEUE_PROVENANCE_MAX_FILES);
        assert_eq!(stat.files_total, (QUEUE_PROVENANCE_MAX_FILES + 50) as u64);
        assert_eq!(stat.crates.len(), QUEUE_PROVENANCE_MAX_CRATES);
        assert!(stat.truncated);
    }

    #[test]
    fn same_request_ignores_daemon_reviewed_bit_9252() {
        let base = QueueClaimV1::produced(Some(42), true);
        let reviewed = base.clone().reviewed(true);
        assert_ne!(base, reviewed);
        assert!(QueueClaimV1::same_request(Some(&base), Some(&reviewed)));
        assert!(QueueClaimV1::same_request(Some(&reviewed), Some(&base)));
        assert!(QueueClaimV1::same_request(None, None));
        assert!(!QueueClaimV1::same_request(Some(&base), None));
        assert!(!QueueClaimV1::same_request(None, Some(&base)));
        let different_issue = QueueClaimV1::produced(Some(43), true);
        assert!(!QueueClaimV1::same_request(
            Some(&base),
            Some(&different_issue)
        ));
        let stated = QueueClaimV1::new(vec![42], true);
        assert!(!QueueClaimV1::same_request(Some(&base), Some(&stated)));
        let mut other_version = base.clone();
        other_version.v = 2;
        assert!(!QueueClaimV1::same_request(
            Some(&base),
            Some(&other_version)
        ));
    }
}
