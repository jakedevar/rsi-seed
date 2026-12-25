//! #3442: advisory "possibly related" matching between a new (or described)
//! incident and recently created Issues of the same project.
//!
//! Title-substring dedupe misses a second reporter who words the same incident
//! differently. This module finds recent Issues that share a label and a
//! *distinctive token* with the text: a unit name, a pid, a 40-hex commit SHA,
//! an RFC3339 minute or a test/file path. The result is advice only; nothing
//! here refuses or merges a create.

use crate::types::{Issue, IssueStatus};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Only Issues created within this many hours are candidates.
pub const POSSIBLY_RELATED_WINDOW_HOURS: i64 = 24;
/// At most this many rows are returned.
pub const POSSIBLY_RELATED_MAX_ROWS: usize = 8;
/// At most this many shared tokens are listed per row.
pub const POSSIBLY_RELATED_MAX_TOKENS: usize = 5;
/// Rows scanned from the 24 h window before the token filter.
pub const POSSIBLY_RELATED_SCAN_MAX_ROWS: i64 = 2048;
/// Upper bound on distinctive tokens read from one text (bounds the work).
const MAX_TOKENS_PER_TEXT: usize = 256;
/// Upper bound on the bytes of text scanned.
const MAX_SCAN_BYTES: usize = 65_536;

const UNIT_SUFFIXES: &[&str] = &[
    ".service", ".socket", ".timer", ".scope", ".slice", ".target", ".path", ".mount",
];

/// One advisory row: a recent Issue that shares a label and distinctive
/// evidence with the text under comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PossiblyRelatedIssueV1 {
    pub display_number: i64,
    pub title: String,
    pub status: IssueStatus,
    pub labels: Vec<String>,
    pub created_at: DateTime<Utc>,
    /// Labels present on both sides, sorted.
    pub shared_labels: Vec<String>,
    /// Distinctive tokens present in both texts, sorted, at most
    /// [`POSSIBLY_RELATED_MAX_TOKENS`].
    pub shared_tokens: Vec<String>,
}

fn is_hex40(word: &str) -> bool {
    word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `YYYY-MM-DDTHH:MM` prefix of an RFC3339 timestamp, as the matching token.
fn rfc3339_minute(word: &str) -> Option<&str> {
    let bytes = word.as_bytes();
    if bytes.len() < 16 {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    let shape = digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && (bytes[10] == b'T' || bytes[10] == b't')
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16);
    shape.then(|| &word[..16])
}

fn is_unit_name(word: &str) -> bool {
    UNIT_SUFFIXES.iter().any(|suffix| {
        word.len() > suffix.len()
            && word.ends_with(suffix)
            && word[..word.len() - suffix.len()]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@' | '.' | '\\'))
    })
}

/// `a::b::c` with at least two nonempty identifier segments.
fn is_rust_test_path(word: &str) -> bool {
    let segments: Vec<&str> = word.split("::").collect();
    segments.len() >= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// `dir/file.ext` with at least one directory component.
fn is_file_path(word: &str) -> bool {
    let Some((dirs, file)) = word.rsplit_once('/') else {
        return false;
    };
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    !dirs.is_empty()
        && !stem.is_empty()
        && (1..=8).contains(&ext.len())
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '@'))
}

/// The distinctive tokens of `text`, lowercase, with a kind prefix
/// (`sha:`, `minute:`, `unit:`, `pid:`, `test:`, `path:`).
pub fn distinctive_tokens(text: &str) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    let mut end = text.len().min(MAX_SCAN_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut previous_was_pid = false;
    for raw in text[..end].split(|c: char| c.is_whitespace() || c == '=') {
        let word = raw
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '(' | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | ','
                        | ';'
                        | '"'
                        | '\''
                        | '`'
                        | '*'
                )
            })
            .trim_end_matches(['.', ':']);
        if word.is_empty() {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        let after_pid = std::mem::take(&mut previous_was_pid);
        if lower == "pid" {
            previous_was_pid = true;
            continue;
        }
        if after_pid && lower.len() >= 2 && lower.bytes().all(|b| b.is_ascii_digit()) {
            tokens.insert(format!("pid:{lower}"));
        } else if let Some(rest) = lower.strip_prefix("pid:")
            && rest.len() >= 2
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            tokens.insert(format!("pid:{rest}"));
        } else if is_hex40(&lower) {
            tokens.insert(format!("sha:{lower}"));
        } else if let Some(minute) = rfc3339_minute(&lower) {
            tokens.insert(format!("minute:{minute}"));
        } else if is_unit_name(&lower) {
            tokens.insert(format!("unit:{lower}"));
        } else if is_rust_test_path(&lower) {
            tokens.insert(format!("test:{lower}"));
        } else if is_file_path(&lower) {
            tokens.insert(format!("path:{lower}"));
        }
        if tokens.len() >= MAX_TOKENS_PER_TEXT {
            break;
        }
    }
    tokens
}

/// The text a new Issue is compared on: its title and body.
pub fn issue_match_text(title: &str, body: &str) -> String {
    format!("{title}\n{body}")
}

/// Recent Issues of the same project that share at least one label and one
/// distinctive token with `text`. `candidates` need not be pre-filtered: the
/// 24 h window, the excluded Issue and archived rows are applied here. Rows
/// sort by shared-token count (most first), then newest first.
pub fn find_possibly_related(
    labels: &[String],
    text: &str,
    candidates: &[Issue],
    exclude_issue_number: Option<i64>,
    now: DateTime<Utc>,
) -> Vec<PossiblyRelatedIssueV1> {
    related_rows(
        &distinctive_tokens(text),
        labels,
        candidates,
        exclude_issue_number,
        now,
    )
}

/// Start of the candidate window for a comparison made at `now`.
pub fn related_window_start(now: DateTime<Utc>) -> DateTime<Utc> {
    now - Duration::hours(POSSIBLY_RELATED_WINDOW_HOURS)
}

/// Keep only the Issues that share a distinctive token with `wanted` and were
/// created no later than `now` (`AgentListIssues related_to`).
pub fn retain_related(issues: &mut Vec<Issue>, wanted: &BTreeSet<String>, now: DateTime<Utc>) {
    issues.retain(|issue| issue.created_at <= now && issue_shares_token(wanted, issue));
}

/// Whether `issue`'s title or body holds any of the `wanted` distinctive
/// tokens (`AgentListIssues related_to`; the label condition is left to the
/// list request's own `labels` filter).
pub fn issue_shares_token(wanted: &BTreeSet<String>, issue: &Issue) -> bool {
    !wanted.is_disjoint(&distinctive_tokens(&issue_match_text(
        &issue.title,
        &issue.body,
    )))
}

fn related_rows(
    wanted: &BTreeSet<String>,
    labels: &[String],
    candidates: &[Issue],
    exclude_issue_number: Option<i64>,
    now: DateTime<Utc>,
) -> Vec<PossiblyRelatedIssueV1> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let cutoff = related_window_start(now);
    let mut rows: Vec<PossiblyRelatedIssueV1> = candidates
        .iter()
        .filter(|issue| {
            issue.created_at >= cutoff
                && issue.created_at <= now
                && issue.archived_at.is_none()
                && Some(issue.display_number) != exclude_issue_number
        })
        .filter_map(|issue| {
            let shared: BTreeSet<String> = issue
                .labels
                .iter()
                .filter(|label| labels.contains(label))
                .cloned()
                .collect();
            if shared.is_empty() {
                return None;
            }
            let shared_labels: Vec<String> = shared.into_iter().collect();
            let theirs = distinctive_tokens(&issue_match_text(&issue.title, &issue.body));
            let shared_tokens: Vec<String> = wanted.intersection(&theirs).cloned().collect();
            if shared_tokens.is_empty() {
                return None;
            }
            Some((issue, shared_labels, shared_tokens))
        })
        .map(
            |(issue, shared_labels, shared_tokens)| PossiblyRelatedIssueV1 {
                display_number: issue.display_number,
                title: issue.title.clone(),
                status: issue.status,
                labels: issue.labels.clone(),
                created_at: issue.created_at,
                shared_labels,
                shared_tokens,
            },
        )
        .collect();
    rows.sort_by(|a, b| {
        b.shared_tokens
            .len()
            .cmp(&a.shared_tokens.len())
            .then(b.display_number.cmp(&a.display_number))
    });
    rows.truncate(POSSIBLY_RELATED_MAX_ROWS);
    for row in &mut rows {
        row.shared_tokens.truncate(POSSIBLY_RELATED_MAX_TOKENS);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn issue(number: i64, title: &str, body: &str, labels: &[&str], age_hours: i64) -> Issue {
        let now = Utc::now();
        Issue {
            id: Uuid::new_v4(),
            project_id: Uuid::nil(),
            display_number: number,
            title: title.into(),
            body: body.into(),
            status: IssueStatus::Open,
            priority: None,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            created_at: now - Duration::hours(age_hours),
            updated_at: now,
            closed_at: None,
            row_version: 1,
            archived_at: None,
        }
    }

    #[test]
    fn extracts_each_distinctive_token_kind() {
        let text = format!(
            "rsid.service stopped at 2026-11-02T01:55:12Z, pid 4242 (pid=77) {SHA}. \
             failing: store::tests::it_works in crates/rsid/src/main.rs"
        );
        let tokens = distinctive_tokens(&text);
        for want in [
            "unit:rsid.service".to_string(),
            "minute:2026-11-02t01:55".to_string(),
            "pid:4242".to_string(),
            "pid:77".to_string(),
            format!("sha:{SHA}"),
            "test:store::tests::it_works".to_string(),
            "path:crates/rsid/src/main.rs".to_string(),
        ] {
            assert!(tokens.contains(&want), "{want} missing from {tokens:?}");
        }
        assert!(distinctive_tokens("the daemon stayed down for a while").is_empty());
    }

    #[test]
    fn reworded_incident_matches_on_shared_evidence_not_title_words() {
        // #3433 vs #3437: different title words, same unit and minute.
        let recent = issue(
            3433,
            "kaizen: daemon stopped and stayed down 43 min",
            "rsid.service stopped 2026-11-02T01:55Z",
            &["kaizen", "restart"],
            1,
        );
        let hits = find_possibly_related(
            &["kaizen".to_string()],
            "Ctrl-C must not quit; rsid.service exited at 2026-11-02T01:55:40Z",
            &[recent],
            None,
            Utc::now(),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].display_number, 3433);
        assert_eq!(hits[0].shared_labels, vec!["kaizen".to_string()]);
        assert_eq!(
            hits[0].shared_tokens,
            vec![
                "minute:2026-11-02t01:55".to_string(),
                "unit:rsid.service".to_string()
            ]
        );
    }

    #[test]
    fn requires_a_shared_label_a_shared_token_and_the_24h_window() {
        let body = "rsid.service down";
        let now = Utc::now();
        let labels = vec!["kaizen".to_string()];
        let text = "rsid.service is down";
        let no_label = issue(1, "a", body, &["bug"], 1);
        let no_token = issue(2, "b", "nothing special", &["kaizen"], 1);
        let too_old = issue(3, "c", body, &["kaizen"], 25);
        let own = issue(4, "d", body, &["kaizen"], 1);
        let mut archived = issue(5, "e", body, &["kaizen"], 1);
        archived.archived_at = Some(now);
        let ok = issue(6, "f", body, &["kaizen"], 2);
        let hits = find_possibly_related(
            &labels,
            text,
            &[no_label, no_token, too_old, own, archived, ok],
            Some(4),
            now,
        );
        let numbers: Vec<i64> = hits.iter().map(|h| h.display_number).collect();
        assert_eq!(numbers, vec![6]);
        assert!(
            find_possibly_related(&[], text, &[issue(7, "g", body, &["kaizen"], 1)], None, now)
                .is_empty()
        );
    }

    #[test]
    fn issue_shares_token_ignores_labels() {
        let wanted = distinctive_tokens(&format!("sha {SHA}"));
        assert!(issue_shares_token(
            &wanted,
            &issue(1, "t", &format!("see {SHA}"), &[], 1)
        ));
        assert!(!issue_shares_token(
            &wanted,
            &issue(2, "t", "nothing", &["kaizen"], 1)
        ));
        assert!(!issue_shares_token(
            &distinctive_tokens("no evidence"),
            &issue(3, "t", SHA, &[], 1)
        ));
    }

    #[test]
    fn rows_are_bounded_and_ranked_newest_first_on_equal_evidence() {
        let candidates: Vec<Issue> = (1..=20)
            .map(|n| issue(n, "t", &format!("see {SHA}"), &["kaizen"], 1))
            .collect();
        let hits = find_possibly_related(
            &["kaizen".to_string()],
            &format!("sha {SHA}"),
            &candidates,
            None,
            Utc::now(),
        );
        assert_eq!(hits.len(), POSSIBLY_RELATED_MAX_ROWS);
        assert_eq!(hits[0].display_number, 20);
    }
}
