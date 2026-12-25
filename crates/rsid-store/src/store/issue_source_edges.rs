use rsi_common::types::Issue;
use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use crate::error::Result;
use crate::store::Store;

const REVIEW_FOLLOW_UP_LABELS: [&str; 3] =
    ["review-followup", "review-follow-up", "review-finding"];

const FOLLOW_UP_WORDS: [&str; 6] = [
    "follow-up",
    "follow-ups",
    "followup",
    "followups",
    "residual",
    "residuals",
];

// #8625: no landing closes these, so an edge on one would hold the follow-up forever.
const NEVER_CLOSED_BY_LANDING: [&str; 11] = [
    "chronic",
    "standing",
    "efficiency-plan",
    "e19",
    "multi-slice",
    "tracking",
    "tracker",
    "epic",
    "umbrella",
    "meta",
    "review",
];

const MAX_SOURCES: usize = 8;

const MAX_LINK_BYTES: usize = 2_048;

fn issue_number(word: &str) -> Option<i64> {
    let digits = word.strip_suffix("'s").unwrap_or(word).strip_prefix('#')?;
    digits.parse().ok().filter(|number| *number > 0)
}

fn labelled(labels: &[String], set: &[&str]) -> bool {
    labels
        .iter()
        .any(|label| set.contains(&label.trim().to_ascii_lowercase().as_str()))
}

// Format: `text` starts with `open`; the result is the length through its matching `close`.
fn bracketed(text: &str, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, byte) in text.bytes().take(MAX_LINK_BYTES).enumerate() {
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at + 1);
            }
        }
    }
    None
}

fn link_length(from: &str, defined: &[&str]) -> Option<usize> {
    let label_end = bracketed(from, b'[', b']')?;
    let rest = &from[label_end..];
    let destination = match rest.bytes().next() {
        Some(b'(') => bracketed(rest, b'(', b')'),
        Some(b'[') => bracketed(rest, b'[', b']'),
        _ => None,
    };
    match destination {
        Some(length) => Some(label_end + length),
        None => defined
            .contains(&&from[1..label_end - 1])
            .then_some(label_end),
    }
}

// #8625: a linked number belongs to the link's destination, which may be another tracker.
fn without_links(text: &str) -> String {
    let defined: Vec<&str> = text
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix('[')?.split_once("]:"))
        .map(|(label, _)| label)
        .collect();
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        kept.push_str(&rest[..open]);
        let from = &rest[open..];
        if let Some(length) = link_length(from, &defined) {
            kept.push_str(" link ");
            rest = &from[length..];
        } else {
            kept.push('[');
            rest = &from[1..];
        }
    }
    kept.push_str(rest);
    kept
}

// #8631: a query, a fragment or a deeper page of an Issue URL is still that tracker's Issue.
fn tracker_page(word: &str, number: i64) -> bool {
    let path = word.split(['?', '#']).next().unwrap_or(word);
    ["issues", "pull"].iter().any(|kind| {
        let page = format!("/{kind}/{number}");
        path.match_indices(&page).any(|(at, _)| {
            let rest = &path[at + page.len()..];
            rest.is_empty() || rest.starts_with('/')
        })
    })
}

// Format: (number, waits_for_deploy) for each Issue this Issue's own words say it waits for.
fn named_sources(title: &str, body: &str, labels: &[String]) -> Vec<(i64, bool)> {
    let review = labelled(labels, &REVIEW_FOLLOW_UP_LABELS);
    let text = without_links(&format!("{title}\n{body}").to_ascii_lowercase());
    let mut sources: Vec<(i64, bool)> = Vec::new();
    for clause in text.split(['\n', ';']).flat_map(|line| line.split(". ")) {
        let words: Vec<&str> = clause
            .split(|c: char| c.is_whitespace() || "()[],:`*<>".contains(c))
            .map(|word| word.trim_end_matches('.'))
            .filter(|word| !word.is_empty())
            .collect();
        for (at, word) in words.iter().enumerate() {
            let Some(number) = issue_number(word) else {
                continue;
            };
            let before = |back: usize| at.checked_sub(back).map_or("", |index| words[index]);
            let after = |ahead: usize| words.get(at + ahead).copied().unwrap_or("");
            // #8631: the `:` of a port splits the URL, which leaves its path one word later.
            let ported = after(3).starts_with(|c: char| c.is_ascii_digit());
            let located = matches!(after(1), "http" | "https")
                && (tracker_page(after(2), number) || (ported && tracker_page(after(3), number)));
            if located {
                continue;
            }
            let follow_up = |word: &str| FOLLOW_UP_WORDS.contains(&word);
            let waits_for = |event: &str, done: &str| {
                before(1) == "after"
                    && (after(1) == event || (after(1) == "is" && after(2) == done))
            };
            let deploys = waits_for("deploys", "deployed");
            let waits_for_landing =
                deploys || waits_for("lands", "landed") || waits_for("merges", "merged");
            let follows_up = review
                && (before(1) == "after"
                    || follow_up(before(1))
                    || (matches!(before(1), "of" | "to" | "from") && follow_up(before(2)))
                    || (before(1) == "of" && before(2) == "review")
                    || follow_up(after(1))
                    || (after(1) == "review" && follow_up(after(2))));
            if !(waits_for_landing || follows_up) {
                continue;
            }
            if let Some((_, waits)) = sources.iter_mut().find(|(known, _)| *known == number) {
                *waits |= deploys;
            } else if sources.len() < MAX_SOURCES {
                sources.push((number, deploys));
            }
        }
    }
    sources
}

impl Store {
    // #8625: a deploy is not a landing, so closing #N never satisfies this wait.
    #[must_use]
    pub fn source_awaiting_deploy(title: &str, body: &str) -> Option<i64> {
        named_sources(title, body, &[])
            .into_iter()
            .find_map(|(number, deploys)| deploys.then_some(number))
    }

    // #8625: a follow-up filed before its source landed must not be ready until the source closes.
    pub(super) fn block_on_named_sources_tx(tx: &Transaction<'_>, issue: &Issue) -> Result<()> {
        for (number, _) in named_sources(&issue.title, &issue.body, &issue.labels) {
            let source: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, labels FROM issues
                     WHERE project_id=?1 AND display_number=?2 AND archived_at IS NULL
                       AND status IN ('Open','InProgress')",
                    params![issue.project_id.to_string(), number],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((id, labels)) = source else {
                continue;
            };
            let labels: Vec<String> = serde_json::from_str(&labels)?;
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            if id != issue.id && !labelled(&labels, &NEVER_CLOSED_BY_LANDING) {
                Self::insert_issue_dep_tx(tx, issue.project_id, issue.id, id)?;
            }
        }
        Ok(())
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests {
    use super::*;
    use crate::test_support::test_session;
    use rsi_common::types::{IssueStatus, NewIssue};
    use std::path::PathBuf;

    fn sources(title: &str, body: &str, labels: &[&str]) -> Vec<i64> {
        let labels: Vec<String> = labels.iter().map(|label| (*label).to_owned()).collect();
        named_sources(title, body, &labels)
            .into_iter()
            .map(|(number, _)| number)
            .collect()
    }

    fn file(store: &Store, caller: Uuid, title: &str, body: &str, labels: &[&str]) -> Issue {
        let new = NewIssue {
            project_id: crate::store::d04_test_project_id(),
            title: title.into(),
            body: body.into(),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            priority: None,
            created_by_session_id: Some(caller),
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        };
        let id = Uuid::new_v5(&caller, title.as_bytes());
        store
            .create_agent_issue_idempotent_with_key(caller, id, &new, title)
            .unwrap()
            .issue
    }

    fn ready(store: &Store) -> Vec<i64> {
        let mut numbers: Vec<i64> = store
            .list_ready_issues(Some(crate::store::d04_test_project_id()), None)
            .unwrap()
            .into_iter()
            .map(|issue| issue.display_number)
            .collect();
        numbers.sort_unstable();
        numbers
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_filed_follow_up_is_not_ready_until_its_source_closes_8625() {
        let store = Store::open_in_memory().unwrap();
        let caller = Uuid::new_v4();
        store
            .insert_session(&test_session(caller, PathBuf::from("/tmp/follow-up")))
            .unwrap();
        let source = file(&store, caller, "source", "evidence", &["bug"]);
        let standing = file(&store, caller, "standing line", "evidence", &["standing"]);
        let title = format!(
            "Residuals after #{} (#{} follow-up)",
            source.display_number, standing.display_number
        );
        let follow_up = file(&store, caller, &title, "evidence", &["review-followup"]);
        assert_eq!(
            ready(&store),
            vec![source.display_number, standing.display_number]
        );

        store
            .update_issue_status(source.id, IssueStatus::Closed)
            .unwrap();
        assert_eq!(
            ready(&store),
            vec![standing.display_number, follow_up.display_number]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_review_follow_up_names_its_source_in_the_phrasings_in_use_8625() {
        for (title, expected) in [
            ("Lander timeout class (#7707 residual)", vec![7707]),
            ("Redaction residuals after #7627: rows overrun", vec![7627]),
            ("Search guard residuals after #8606: dotted dir", vec![8606]),
            ("#7823 residuals: config TOCTOU", vec![7823]),
            ("Grant stays dormant (residual of #8543 D3)", vec![8543]),
            ("Cap deletes by path (#8545 review follow-up)", vec![8545]),
            ("#8538 follow-up: settle-wake repair", vec![8538]),
            (
                "Follow-ups from #8553 review of #8531: shorten",
                vec![8553, 8531],
            ),
        ] {
            assert_eq!(
                sources(title, "", &["review-followup"]),
                expected,
                "{title}"
            );
        }
        assert_eq!(
            sources(
                "t",
                "Follow-up of `#12`. Found beside #13.",
                &["review-finding"]
            ),
            vec![12]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_plain_issue_waits_only_for_an_issue_it_says_must_land_or_deploy_first_8625() {
        assert_eq!(
            sources("follow-up: after #7707 deploys, measure", "", &["bug"]),
            vec![7707]
        );
        assert_eq!(sources("t", "Do this after #9 is landed.", &[]), vec![9]);
        assert!(sources("#7975 follow-up: confirm the arms", "Seen after #5.", &[]).is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_follow_up_of_another_trackers_issue_stays_ready_8625() {
        let store = Store::open_in_memory().unwrap();
        let caller = Uuid::new_v4();
        store
            .insert_session(&test_session(caller, PathBuf::from("/tmp/foreign")))
            .unwrap();
        let local = file(&store, caller, "local", "evidence", &["bug"]);
        let number = local.display_number;
        let url = format!("https://github.com/other/project/issues/{number}");
        let mut expected = vec![number];
        for (at, body) in [
            format!("Follow-up of [#{number}]({url})"),
            format!("Follow-up of [#{number}][upstream]\n\n[upstream]: {url}"),
            format!("Follow-up of [#{number}]\n\n[#{number}]: {url}"),
            format!("Follow-up of #{number} ({url})"),
            format!("Follow-up of other/project#{number}"),
            format!("Follow-up of #{number} ({url}#issuecomment-123)"),
            format!("Follow-up of #{number} ({url}?notification=1&at=12:00)"),
            format!("Follow-up of #{number} {url}/#issuecomment-123."),
            format!(
                "Follow-up of #{number} (https://git.example.com:8443/o/p/-/issues/{number}#note_1)"
            ),
        ]
        .iter()
        .enumerate()
        {
            let title = format!("foreign {at}");
            let filed = file(&store, caller, &title, body, &["review-followup"]);
            expected.push(filed.display_number);
        }
        assert_eq!(ready(&store), expected);
        for body in [
            "Follow-up of [#12] (a note)",
            "Follow-up of #12",
            "Follow-up of #12 (https://github.com/other/project/issues/123#issuecomment-1)",
        ] {
            assert_eq!(sources("t", body, &["review-followup"]), vec![12], "{body}");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn only_a_deploy_wait_outlasts_the_source_landing_8625() {
        for (body, expected) in [
            ("Measure after #9 deploys.", Some(9)),
            ("Run it after #9 is deployed.", Some(9)),
            ("Do this after #9 lands.", None),
            ("Residuals after #9", None),
        ] {
            assert_eq!(Store::source_awaiting_deploy("t", body), expected, "{body}");
        }
    }
}
