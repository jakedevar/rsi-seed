// #8687: a review of a work Issue at an exact commit, without a review Issue.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::harness_manager_v2::{
    ManagerLaunchChoiceV2, ManagerReviewFindingV1, ManagerReviewVerdictV1, text,
};

/// Format: `issue-review:<issue display number>:<kind>:<source commit>`.
pub const ISSUE_REVIEW_WORK_PREFIX: &str = "issue-review:";
pub const ISSUE_REVIEW_SUMMARY_LIMIT: usize = 8;
pub const ISSUE_REVIEW_QUERY_MAX_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueReviewKindV1 {
    PreMerge,
    PostLand,
}

impl IssueReviewKindV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreMerge => "pre_merge",
            Self::PostLand => "post_land",
        }
    }
}

#[must_use]
pub fn issue_review_work_key(issue: i64, kind: IssueReviewKindV1, source_commit: &str) -> String {
    format!(
        "{ISSUE_REVIEW_WORK_PREFIX}{issue}:{}:{source_commit}",
        kind.as_str()
    )
}

const ISSUE_REVIEW_RECORD_MAX_BYTES: usize = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueReviewSubjectV1 {
    pub issue_id: Uuid,
    pub display_number: i64,
    pub kind: IssueReviewKindV1,
}

// #8678: a verdict opens with one of three words; an accepted review with a blocker is `changes`.
fn verdict_word(notice: &Value) -> &'static str {
    let blocking = notice["blocking_finding_count"].as_i64().unwrap_or(0) > 0;
    match notice["verdict"].as_str() {
        Some("accepted") if !blocking => "approve",
        Some("accepted" | "changes_requested") => "changes",
        _ => "blocked",
    }
}

// #8687: `notice` is the manager's review-terminal notice, so both name the same verdict.
#[must_use]
pub fn issue_review_record_body(subject: &IssueReviewSubjectV1, notice: &Value) -> String {
    let field = |value: &Value| value.as_str().unwrap_or("none").to_owned();
    let mut body = format!(
        "{}: {} review of Issue #{number} (daemon review record).\nOperator: none\nREVIEW {} issue=#{number} verdict={}\nassignment={} reviewer={} failure={}\nfindings={} blocking={}",
        verdict_word(notice),
        subject.kind.as_str(),
        field(&notice["source_commit"]),
        field(&notice["verdict"]),
        field(&notice["assignment_id"]),
        field(&notice["reviewer_session_id"]),
        field(&notice["failure_code"]),
        notice["finding_count"].as_i64().unwrap_or(0),
        notice["blocking_finding_count"].as_i64().unwrap_or(0),
        number = subject.display_number,
    );
    let mut truncated = notice["findings_truncated"] == true;
    for finding in notice["findings"].as_array().into_iter().flatten() {
        let line = format!(
            "\n- {} {} {}: {} {}",
            if finding["blocking"] == true {
                "blocking"
            } else {
                "advisory"
            },
            field(&finding["severity"]),
            field(&finding["key"]),
            field(&finding["summary"]),
            finding["location"].as_str().unwrap_or_default(),
        );
        if body.len() + line.len() > ISSUE_REVIEW_RECORD_MAX_BYTES {
            truncated = true;
            break;
        }
        body.push_str(&line);
    }
    if truncated {
        body.push_str("\nMore findings: read them with AgentGetIssue review_assignment_id.");
    }
    body
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentManagerLaunchIssueReviewRequestV1 {
    pub issue: i64,
    pub kind: IssueReviewKindV1,
    pub source_commit: String,
    pub launch: ManagerLaunchChoiceV2,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

impl AgentManagerLaunchIssueReviewRequestV1 {
    /// # Errors
    /// A stable code naming the invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.issue < 1 {
            return Err("issue_review_invalid_issue");
        }
        if self.source_commit.len() != 40
            || !self
                .source_commit
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("issue_review_full_source_commit_required");
        }
        text(&self.idempotency_key, 128).map_err(|_| "issue_review_invalid_idempotency_key")?;
        if let Some(query) = &self.query {
            text(query, ISSUE_REVIEW_QUERY_MAX_BYTES).map_err(|_| "issue_review_invalid_query")?;
        }
        self.launch.validate()
    }
}

// #9268: the laptop session that produced a reviewed commit, as its satellite attested and the hub accepted it, recorded in place of a local author session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueReviewRemoteAuthorV1 {
    pub peer_id: Uuid,
    pub installation_id: Uuid,
    pub job_id: Uuid,
    pub session_id: Uuid,
    pub provider: crate::types::SessionProvider,
    pub model: String,
}

// #9268: one pin per laptop commit under the topology namespace the review fork accepts.
#[must_use]
pub fn remote_review_pin_ref(commit: &str) -> String {
    format!("refs/seed/topology/remote-review/{commit}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentManagerLaunchIssueReviewReceiptV1 {
    pub assignment_id: Uuid,
    pub issue: i64,
    pub issue_id: Uuid,
    pub kind: IssueReviewKindV1,
    pub source_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_author: Option<IssueReviewRemoteAuthorV1>,
    pub epic_id: Uuid,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueReviewSummaryV1 {
    pub assignment_id: Uuid,
    pub kind: IssueReviewKindV1,
    pub source_commit: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ManagerReviewVerdictV1>,
    pub finding_count: i64,
    pub blocking_finding_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_session_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueReviewDetailV1 {
    // #8687: `review.assignment_id` is the current successor of this selected id.
    pub requested_assignment_id: Uuid,
    pub review: IssueReviewSummaryV1,
    pub findings: Vec<ManagerReviewFindingV1>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> serde_json::Value {
        serde_json::json!({
            "issue": 12,
            "kind": "pre_merge",
            "source_commit": "a".repeat(40),
            "launch": {"provider": "Codex", "model": "gpt-6-astra", "effort": "high"},
            "idempotency_key": "review-12",
        })
    }

    #[test]
    fn the_launch_request_needs_an_exact_full_commit_8687() {
        let ok: AgentManagerLaunchIssueReviewRequestV1 = serde_json::from_value(request()).unwrap();
        assert_eq!(ok.validate(), Ok(()));
        for bad in [
            "abc1234".to_string(),
            "A".repeat(40),
            "origin/rolling".into(),
        ] {
            let mut value = request();
            value["source_commit"] = serde_json::json!(bad);
            let parsed: AgentManagerLaunchIssueReviewRequestV1 =
                serde_json::from_value(value).unwrap();
            assert_eq!(
                parsed.validate(),
                Err("issue_review_full_source_commit_required")
            );
        }
        let mut foreign = request();
        foreign["project_id"] = serde_json::json!(Uuid::new_v4());
        assert!(serde_json::from_value::<AgentManagerLaunchIssueReviewRequestV1>(foreign).is_err());
    }

    #[test]
    fn the_record_names_the_verdict_and_findings_and_stays_bounded_8687() {
        let subject = IssueReviewSubjectV1 {
            issue_id: Uuid::new_v4(),
            display_number: 12,
            kind: IssueReviewKindV1::PreMerge,
        };
        let finding = serde_json::json!({"key": "gap", "severity": "error", "blocking": true,
            "summary": "No test.", "location": "é".repeat(1024)});
        let notice = serde_json::json!({"source_commit": "a".repeat(40),
            "verdict": "changes_requested", "findings": vec![finding; 64]});
        let body = issue_review_record_body(&subject, &notice);
        assert!(body.contains(&format!(
            "REVIEW {} issue=#12 verdict=changes_requested",
            "a".repeat(40)
        )));
        assert!(body.contains("- blocking error gap: No test."));
        assert!(body.ends_with("read them with AgentGetIssue review_assignment_id."));
        assert!(body.len() <= crate::types::ISSUE_HANDOFF_MAX_BYTES_V1);
    }

    #[test]
    fn the_record_opens_with_one_of_three_verdict_words_8678() {
        let subject = IssueReviewSubjectV1 {
            issue_id: Uuid::new_v4(),
            display_number: 12,
            kind: IssueReviewKindV1::PreMerge,
        };
        for (verdict, blocking, word) in [
            (serde_json::json!("accepted"), 0, "approve"),
            (serde_json::json!("accepted"), 1, "changes"),
            (serde_json::json!("changes_requested"), 1, "changes"),
            (serde_json::json!("blocked"), 0, "blocked"),
            (serde_json::Value::Null, 0, "blocked"),
        ] {
            let notice =
                serde_json::json!({"verdict": verdict, "blocking_finding_count": blocking});
            let body = issue_review_record_body(&subject, &notice);
            let mut lines = body.lines();
            assert_eq!(
                lines.next(),
                Some(
                    format!("{word}: pre_merge review of Issue #12 (daemon review record).")
                        .as_str()
                )
            );
            assert_eq!(lines.next(), Some("Operator: none"));
            assert_eq!(crate::manager_report::check_report_opening(&body), Ok(()));
        }
    }

    #[test]
    fn one_work_key_names_one_issue_kind_and_commit_8687() {
        let sha = "b".repeat(40);
        assert_eq!(
            issue_review_work_key(12, IssueReviewKindV1::PostLand, &sha),
            format!("issue-review:12:post_land:{sha}")
        );
    }
}
