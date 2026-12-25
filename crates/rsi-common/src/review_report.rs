use uuid::Uuid;

const MIN_REVIEW_SHA: usize = 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreMergeReviewHold {
    Open {
        issue_id: Uuid,
        display_number: i64,
    },
    Changes {
        display_number: i64,
    },
    Assignment {
        assignment_id: Uuid,
        outcome: String,
        submitted: bool,
    },
}

impl PreMergeReviewHold {
    // #8825: only a submitted, accepted assignment releases; `verdict` is the effective one.
    #[must_use]
    pub fn from_assignment(
        assignment_id: Uuid,
        state: String,
        verdict: Option<&str>,
    ) -> Option<Self> {
        let submitted = state == "submitted";
        let outcome = match verdict {
            Some(verdict) if submitted => verdict.to_owned(),
            _ => state,
        };
        (!(submitted && outcome == "accepted")).then_some(Self::Assignment {
            assignment_id,
            outcome,
            submitted,
        })
    }
}

fn is_commit_id(token: &str) -> bool {
    (MIN_REVIEW_SHA..=40).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

#[must_use]
pub fn names_commit(text: &str, sha: &str) -> bool {
    let sha = sha.to_ascii_lowercase();
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| is_commit_id(token) && sha.starts_with(&token.to_ascii_lowercase()))
}

// #8825: a REVIEW line starts with that word, markdown aside, and its first commit id is `sha`; `None` is prose.
fn review_line_holds(line: &str, sha: &str) -> Option<bool> {
    let mut parts = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .skip_while(|part| part.bytes().all(|b| b.is_ascii_digit()));
    let lead = parts.next()?;
    let review = lead == "REVIEW"
        || (lead.eq_ignore_ascii_case("review") && line.to_ascii_lowercase().contains("verdict"));
    if !review || !names_commit(parts.find(|part| is_commit_id(part))?, sha) {
        return None;
    }
    let mut verdicts = line.split_whitespace().filter_map(|word| {
        let word = word
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '=')
            .to_ascii_lowercase();
        word.strip_prefix("verdict=").map(str::to_owned)
    });
    let releases = matches!(verdicts.next().as_deref(), Some("approve" | "approved"))
        && verdicts.next().is_none();
    Some(!releases)
}

// #8825: the newest handoff with a REVIEW line for `sha` decides, and any holding line in it holds.
#[must_use]
pub fn newest_review_holds(bodies: &[String], sha: &str) -> bool {
    bodies
        .iter()
        .find_map(|body| {
            body.lines()
                .filter_map(|line| review_line_holds(line, sha))
                .reduce(|held, holds| held | holds)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "fd80685722b3239a56663f20087d21ee8e421b13";

    #[test]
    fn a_malformed_or_mixed_review_report_holds_8825() {
        let approve = "REVIEW fd80685722b3 issue=#8825 verdict=approve";
        for held in [
            "REVIEW fd80685722b3 issue=#8825 verdict: blocked",
            "REVIEW fd80685722b3 request_changes",
            "REVIEW fd80685722b3",
            "**REVIEW** fd80685722b3 issue=#8825 verdict=blocked",
            "- `REVIEW fd80685722b3` issue=#8825 verdict=changes",
            "## REVIEW: fd80685722b3 verdict=blocked",
            "1. REVIEW issue=#8825 fd80685722b3 verdict=blocked",
            "Review fd80685722b3 verdict: blocked",
            "REVIEW fd80685722b3 verdict=approve\nREVIEW fd80685722b3 verdict=blocked",
            "REVIEW fd80685722b3 verdict=blocked\nREVIEW fd80685722b3 verdict=approve",
        ] {
            assert!(
                newest_review_holds(&[held.into(), approve.into()], SHA),
                "{held}"
            );
        }
        for released in [
            "**REVIEW** fd80685722b3 issue=#8825 **verdict=approve**",
            "REVIEW fd80685722b3 verdict=approve\nREVIEW fd80685722b3 verdict=approve",
            "REVIEW e6959f25ab3b verdict=blocked\nREVIEW fd80685722b3 verdict=approve",
        ] {
            assert!(!newest_review_holds(&[released.into()], SHA), "{released}");
        }
    }

    #[test]
    fn only_a_submitted_accepted_assignment_releases_8825() {
        let id = Uuid::new_v4();
        assert_eq!(
            PreMergeReviewHold::from_assignment(id, "submitted".into(), Some("accepted")),
            None
        );
        for (state, verdict, outcome, submitted) in [
            ("submitted", Some("blocked"), "blocked", true),
            ("failed", None, "failed", false),
            ("cancelled", None, "cancelled", false),
            ("active", None, "active", false),
        ] {
            assert_eq!(
                PreMergeReviewHold::from_assignment(id, state.into(), verdict),
                Some(PreMergeReviewHold::Assignment {
                    assignment_id: id,
                    outcome: outcome.into(),
                    submitted,
                }),
                "{state}"
            );
        }
    }

    #[test]
    fn a_review_names_the_commit_by_a_hex_prefix_of_at_least_seven_7870() {
        let sha = "fd80685722b3239a56663f20087d21ee8e421b13";
        assert!(names_commit(
            "PRE-MERGE review (fd806857, deletion path)",
            sha
        ));
        assert!(names_commit(
            "at FD80685722B3239A56663F20087D21EE8E421B13.",
            sha
        ));
        assert!(!names_commit(
            "fd80685 is the seven-char form, fd8068 is not",
            "fd80684"
        ));
        assert!(newest_review_holds(
            &[
                "REVIEW fd80685722b3 issue=#7867 verdict=changes".into(),
                "REVIEW fd80685722b3 issue=#7867 verdict=approve".into(),
            ],
            sha
        ));
        assert!(!newest_review_holds(
            &["REVIEW e6959f25ab3b issue=#7867 verdict=changes".into()],
            sha
        ));
        for prose in [
            "The REVIEW of fd80685722b3 is below.",
            "Review fd80685722b3 started.",
            "PRE-MERGE review at fd80685722b3",
        ] {
            for (verdict, held) in [("request_changes", true), ("approve", false)] {
                let report = format!("REVIEW fd80685722b3 issue=#7867 (verdict={verdict})");
                assert_eq!(
                    newest_review_holds(&[prose.into(), report], sha),
                    held,
                    "{prose}"
                );
            }
        }
        assert!(!newest_review_holds(
            &["REVIEW fd80685722b3 verdict=approve previous_verdict=request_changes".into()],
            sha
        ));
        assert!(newest_review_holds(
            &["REVIEW fd80685722b3 previous_verdict=request_changes".into()],
            sha
        ));
        assert!(newest_review_holds(
            &["REVIEW fd80685722b3 issue=#8225 **verdict=request_changes**.".into()],
            sha
        ));
        assert!(!newest_review_holds(
            &["REVIEW fd80685722b3 issue=#8225 verdict=approve after changes".into()],
            sha
        ));
        assert!(newest_review_holds(
            &["REVIEW fd80685722b3 issue=#8789 verdict=blocked".into()],
            sha
        ));
        for held in [
            "REVIEW fd80685722b3 issue=#8819 verdict=partial",
            "REVIEW fd80685722b3 issue=#8819 verdict=none",
            "REVIEW fd80685722b3 issue=#8819 verdict=rejected",
            "REVIEW fd80685722b3 issue=#8819 verdict=",
            "REVIEW fd80685722b3 issue=#8819 verdict=needs_info",
            "REVIEW fd80685722b3 issue=#8819 verdict=approve verdict=blocked",
            "REVIEW fd80685722b3 issue=#8819 verdict=approve verdict=approve",
        ] {
            assert!(newest_review_holds(&[held.into()], sha), "{held}");
        }
        assert!(newest_review_holds(
            &[
                "REVIEW fd80685722b3 issue=#8819 verdict=needs_info".into(),
                "REVIEW fd80685722b3 issue=#8819 verdict=approve".into(),
            ],
            sha
        ));
        assert!(!newest_review_holds(
            &["REVIEW fd80685722b3 issue=#8819 verdict=approve".into()],
            sha
        ));
    }
}
