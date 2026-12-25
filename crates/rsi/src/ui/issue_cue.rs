//! #8681: the resumption cue above an Issue body in the inspector, derived from reads the TUI already holds.

use rsi_common::issue_workspace::{IssueBoardCardV1, IssueBoardLiveSourceKindV1, IssueBoardV1};
use rsi_common::types::{Issue, IssueHandoffV1, IssueStatus};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumptionCue {
    pub source: String,
    pub owner: String,
    pub waits_on: String,
    pub next_actor: String,
}

const UNKNOWN: &str = "unknown";
const NOT_LOADED: &str = "unknown (live state not loaded)";

fn is_commit_token(token: &str) -> bool {
    (7..=40).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn newest_result_commit(handoffs: &[IssueHandoffV1]) -> Option<(String, i64)> {
    let mut ordered: Vec<&IssueHandoffV1> = handoffs.iter().collect();
    ordered.sort_by_key(|handoff| std::cmp::Reverse(handoff.sequence));
    ordered.into_iter().find_map(|handoff| {
        handoff.body.lines().rev().find_map(|line| {
            let token = line
                .trim()
                .strip_prefix("RESULT ")?
                .split_whitespace()
                .next()?;
            is_commit_token(token).then(|| (token.to_string(), handoff.sequence))
        })
    })
}

fn live_worker_status(status: &str) -> bool {
    !matches!(
        status.to_ascii_lowercase().as_str(),
        "completed" | "failed" | "interrupted" | "archived" | "deleted"
    )
}

fn live_job_state(state: &str) -> bool {
    matches!(state, "queued" | "running")
}

fn short_id(id: Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

pub(crate) fn board_card(
    board: Option<&IssueBoardV1>,
    issue_id: Uuid,
) -> Option<&IssueBoardCardV1> {
    board?
        .columns
        .iter()
        .flat_map(|page| page.cards.iter())
        .find(|card| card.issue_id == issue_id)
}

fn source_text(handoffs: &[IssueHandoffV1]) -> String {
    match newest_result_commit(handoffs) {
        Some((commit, sequence)) => format!("{commit} · RESULT in handoff #{sequence}"),
        None => UNKNOWN.to_string(),
    }
}

fn owner_text(card: &IssueBoardCardV1) -> String {
    if let Some(worker) = card
        .worker
        .as_ref()
        .filter(|worker| live_worker_status(&worker.status))
    {
        return format!(
            "worker {} · {} · {}",
            short_id(worker.session_id),
            worker.provider,
            worker.status
        );
    }
    match &card.source {
        Some(source) => match source.kind {
            IssueBoardLiveSourceKindV1::Pipeline => format!("execution · {}", source.label),
            IssueBoardLiveSourceKindV1::Satellite => format!("satellite · {}", source.label),
        },
        None => "nothing live".to_string(),
    }
}

fn waits_text(issue: &Issue, card: &IssueBoardCardV1) -> String {
    let mut waits = Vec::new();
    if let Some(queue) = &card.queue {
        waits.push(format!("queue entry #{} ({})", queue.sequence, queue.state));
    }
    if let Some(job) = card.job.as_ref().filter(|job| live_job_state(&job.state)) {
        let kind = if job.scoped_test {
            "scoped_test"
        } else {
            job.kind.as_str()
        };
        waits.push(format!("job {kind} ({})", job.state));
    }
    if card.open_blockers > 0 {
        waits.push(format!("{} open blockers", card.open_blockers));
    }
    if super::issue_detail::operator_kind(&issue.labels)
        == Some(super::issue_detail::OperatorKind::Decision)
    {
        waits.push("an operator decision".to_string());
    }
    if issue.labels.iter().any(|label| label == "review-required") {
        waits.push("review".to_string());
    }
    if waits.is_empty() {
        "nothing".to_string()
    } else {
        waits.join(" · ")
    }
}

fn next_actor_text(issue: &Issue, card: &IssueBoardCardV1, owner_live: bool) -> String {
    if matches!(issue.status, IssueStatus::Closed | IssueStatus::Cancelled) {
        return "nobody (Issue is closed)".to_string();
    }
    if card.queue.is_some() {
        return "the merge queue".to_string();
    }
    if owner_live {
        return "the live owner".to_string();
    }
    if super::issue_detail::operator_kind(&issue.labels)
        == Some(super::issue_detail::OperatorKind::Decision)
    {
        return "the operator".to_string();
    }
    if card.open_blockers > 0 {
        return "whoever clears the blockers".to_string();
    }
    "the manager (dispatch or reassign)".to_string()
}

pub(crate) fn resumption_cue(
    issue: &Issue,
    handoffs: &[IssueHandoffV1],
    card: Option<&IssueBoardCardV1>,
) -> ResumptionCue {
    let source = source_text(handoffs);
    let Some(card) = card else {
        return ResumptionCue {
            source,
            owner: NOT_LOADED.to_string(),
            waits_on: NOT_LOADED.to_string(),
            next_actor: UNKNOWN.to_string(),
        };
    };
    let owner = owner_text(card);
    let owner_live = owner != "nothing live";
    ResumptionCue {
        source,
        owner,
        waits_on: waits_text(issue, card),
        next_actor: next_actor_text(issue, card, owner_live),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::issue_workspace::{
        IssueBoardColumnV1, IssueBoardQueueEntryV1, IssueBoardStageV1,
    };

    fn issue(labels: &[&str], status: IssueStatus) -> Issue {
        let now = chrono::Utc::now();
        Issue {
            id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            display_number: 8681,
            title: "cue".to_string(),
            body: String::new(),
            priority: None,
            labels: labels.iter().map(|label| label.to_string()).collect(),
            assignee: None,
            status,
            created_by_session_id: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            created_at: now,
            updated_at: now,
            closed_at: None,
            archived_at: None,
            row_version: 1,
        }
    }

    fn card(issue: &Issue) -> IssueBoardCardV1 {
        IssueBoardCardV1 {
            project_id: issue.project_id,
            issue_id: issue.id,
            display_number: issue.display_number,
            title: issue.title.clone(),
            status: issue.status,
            priority: None,
            labels: issue.labels.clone(),
            row_version: 1,
            column: IssueBoardColumnV1::Backlog,
            rank: "m3".to_string(),
            rank_explicit: false,
            stage: IssueBoardStageV1::Backlog,
            stage_explicit: false,
            open_blockers: 0,
            updated_at: issue.updated_at,
            closed_at: None,
            worker: None,
            job: None,
            queue: None,
            source: None,
        }
    }

    fn handoff(sequence: i64, body: &str) -> IssueHandoffV1 {
        IssueHandoffV1 {
            sequence,
            author_session_id: Uuid::nil(),
            body: body.to_string(),
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn newest_result_commit_prefers_the_highest_sequence_and_ignores_non_commits() {
        let handoffs = [
            handoff(3, "RESULT notacommit status=green"),
            handoff(2, "  RESULT abcdef1234 issue=#1 status=green"),
            handoff(1, "RESULT 1111111 status=green"),
        ];
        assert_eq!(
            newest_result_commit(&handoffs),
            Some(("abcdef1234".to_string(), 2))
        );
        assert_eq!(newest_result_commit(&[handoff(1, "RESULT abc12 x")]), None);
        assert_eq!(newest_result_commit(&[]), None);
    }

    #[test]
    fn a_finished_job_and_a_terminal_worker_are_not_live() {
        let issue = issue(&[], IssueStatus::InProgress);
        let mut card = card(&issue);
        card.worker = Some(rsi_common::issue_workspace::IssueBoardWorkerV1 {
            session_id: Uuid::nil(),
            provider: "Claude".to_string(),
            model: None,
            status: "Failed".to_string(),
        });
        card.job = Some(rsi_common::issue_workspace::IssueBoardJobV1 {
            job_id: Uuid::nil(),
            kind: "test".to_string(),
            state: "succeeded".to_string(),
            scoped_test: true,
        });
        let cue = resumption_cue(&issue, &[], Some(&card));
        assert_eq!(cue.owner, "nothing live");
        assert_eq!(cue.waits_on, "nothing");
    }

    #[test]
    fn a_queue_entry_makes_the_queue_the_next_actor() {
        let issue = issue(&[], IssueStatus::InProgress);
        let mut card = card(&issue);
        card.queue = Some(IssueBoardQueueEntryV1 {
            entry_id: Uuid::nil(),
            state: "queued".to_string(),
            sequence: 4,
        });
        let cue = resumption_cue(&issue, &[], Some(&card));
        assert_eq!(cue.waits_on, "queue entry #4 (queued)");
        assert_eq!(cue.next_actor, "the merge queue");
    }

    #[test]
    fn a_closed_issue_has_no_next_actor() {
        let issue = issue(&[], IssueStatus::Closed);
        let card = card(&issue);
        let cue = resumption_cue(&issue, &[], Some(&card));
        assert_eq!(cue.next_actor, "nobody (Issue is closed)");
    }
}
