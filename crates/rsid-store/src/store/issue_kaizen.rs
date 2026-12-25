//! #5859: lossless, transactionally capped AgentCreateIssue kaizen intake.
//! No general cross-Issue update authority is granted: only this create path
//! may append the authenticated filing to a daemon-selected destination.

use super::*;
use chrono::{DateTime, Days};

const DAILY_KAIZEN_LIMIT: i64 = 5;
const KAIZEN_REPORT: (&str, &str) = ("Kaizen intake", "kaizen-intake:v1");
// #8215: model intake is filer evidence in the reserved intake family, never a control record or citation authority.
const DECISION_REPORT: (&str, &str) = ("Duplicate-at-filing", "kaizen-intake:v1:decision-attach");

pub(super) fn is_kaizen(new: &NewIssue) -> bool {
    new.labels.iter().any(|label| label == "kaizen")
        && !new.labels.iter().any(|label| label == "andon")
}

use rsid_config::store_support::issue_rows::kaizen_strong_match as strong_match;

impl Store {
    /// The daemon has already resolved harness routing. This entry point still
    /// checks the authenticated creator and target project in the transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn create_agent_issue_with_kaizen_intake(
        &self,
        caller: Uuid,
        id: Uuid,
        new: &NewIssue,
        key: &str,
        harness_target: bool,
        distinct_from: &[u32],
        source_issue: Option<u32>,
    ) -> Result<IdempotentIssueCreate> {
        self.create_agent_issue_idempotent_inner(
            caller,
            id,
            new,
            key,
            harness_target,
            !harness_target,
            Some(distinct_from),
            None,
            source_issue,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_agent_issue_with_decision(
        &self,
        caller: Uuid,
        id: Uuid,
        new: &NewIssue,
        key: &str,
        harness_target: bool,
        distinct_from: &[u32],
        attach: &mut DecisionAttach,
        source_issue: Option<u32>,
    ) -> Result<IdempotentIssueCreate> {
        self.create_agent_issue_idempotent_inner(
            caller,
            id,
            new,
            key,
            harness_target,
            !harness_target,
            Some(distinct_from),
            Some(attach),
            source_issue,
        )
    }

    pub(super) fn record_kaizen_receipt_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        id: Uuid,
        new: &NewIssue,
        key: &str,
        outcome: &IdempotentIssueCreate,
        model_attached: bool,
    ) -> Result<()> {
        let receipt = AgentIssueDedupeReceipt {
            issue_id: outcome.issue.id,
            fingerprint: issue_create_semantic_request(id, new)
                .fingerprint_unvalidated()
                .map_err(DaemonError::InvalidParam)?,
            issue_snapshot: Some(outcome.issue.clone()),
            evidence_added_to: outcome.evidence_added_to,
            recorded_in_overflow: outcome.recorded_in_overflow,
            model_attached,
        };
        tx.execute(
            "INSERT INTO daemon_settings (key,value,updated_at) VALUES (?1,?2,?3)",
            params![
                format!("agent_issue_dedupe:v1:{caller}:{key}"),
                serde_json::to_string(&receipt)?,
                now_nanos(),
            ],
        )?;
        Ok(())
    }

    pub(super) fn kaizen_intake_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        id: Uuid,
        new: &NewIssue,
        key: &str,
        distinct_from: &[u32],
        attach: Option<&mut DecisionAttach>,
        now: DateTime<Utc>,
    ) -> Result<Option<IdempotentIssueCreate>> {
        let overflow_id = Uuid::new_v5(&new.project_id, b"rsi:kaizen-overflow:v1");
        // #8526: a Closed match is a root cause that came back; active matches still come first.
        let mut statement = tx.prepare(
            "SELECT id,title,display_number FROM issues
             WHERE project_id=?1 AND id<>?2 AND status IN ('Open','InProgress','Closed')
               AND archived_at IS NULL
               AND EXISTS(SELECT 1 FROM json_each(issues.labels) WHERE value='kaizen')
               AND NOT EXISTS(SELECT 1 FROM json_each(issues.labels) WHERE value='andon')
             ORDER BY status='Closed', CASE WHEN status='Closed' THEN closed_at END DESC,
                      display_number",
        )?;
        let ids = [new.project_id.to_string(), overflow_id.to_string()];
        let candidates = statement.query_map(ids, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })?;
        let mut matched = None;
        for row in candidates {
            let (candidate, title, number) = row?;
            if !distinct_from.contains(&number) && strong_match(&new.title, &title) {
                matched = Some(
                    Uuid::parse_str(&candidate).map_err(|e| DaemonError::Store(e.to_string()))?,
                );
                break;
            }
        }
        let suggested = match (matched, attach) {
            (None, Some(attach)) => {
                Self::decision_destination_tx(tx, caller, new, distinct_from, attach)?
            }
            _ => None,
        };
        let report = match suggested {
            Some(_) => DECISION_REPORT,
            None => KAIZEN_REPORT,
        };
        let destination = if let Some(matched) = matched.or(suggested) {
            matched
        } else {
            if issue_create_semantic_request(id, new).validate().is_ok()
                && (new.priority == Some(1)
                    || Self::kaizen_count_on_day(tx, new.project_id, now)? < DAILY_KAIZEN_LIMIT)
            {
                return Ok(None);
            }
            if Self::get_issue_tx(tx, overflow_id)?.is_none() {
                // Infrastructure container, not a sixth kaizen defect. Original
                // report labels and priority are retained in every handoff.
                let overflow = NewIssue {
                    project_id: new.project_id,
                    title: "Kaizen intake overflow".into(),
                    body: "Standing lossless kaizen intake. Managers review these reports in their kaizen lane and promote distinct root causes through AgentCreateIssue when budget permits (P1 is exempt).".into(),
                    labels: vec!["standing".into(), "kaizen-overflow".into()],
                    priority: Some(3),
                    created_by_session_id: None,
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                };
                Self::idempotent_issue_in_tx(
                    tx,
                    overflow_id,
                    &overflow,
                    IssueWriteActor::System {
                        label: "rsi:kaizen-overflow:v1".into(),
                    },
                )?;
            }
            overflow_id
        };
        Self::append_intake_report_tx(
            tx,
            (caller, id),
            new,
            key,
            destination,
            destination == overflow_id,
            report,
            now,
        )
        .map(Some)
    }

    pub(super) fn decision_attach_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        id: Uuid,
        new: &NewIssue,
        key: &str,
        distinct_from: &[u32],
        attach: &mut DecisionAttach,
    ) -> Result<Option<IdempotentIssueCreate>> {
        if issue_create_semantic_request(id, new).validate().is_err() {
            return Ok(None);
        }
        let Some(destination) =
            Self::decision_destination_tx(tx, caller, new, distinct_from, attach)?
        else {
            return Ok(None);
        };
        Self::append_intake_report_tx(
            tx,
            (caller, id),
            new,
            key,
            destination,
            false,
            DECISION_REPORT,
            Utc::now(),
        )
        .map(Some)
    }

    // #8213: a filing decision reads, attaches to or returns only an Issue its filer may get, and append to, by hand.
    pub(super) fn filer_reaches_issue_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        project: Uuid,
        issue: Uuid,
        append: bool,
    ) -> bool {
        let request = rsi_common::rpc::AgentGetIssueRequestV1 {
            issue_id: Some(issue),
            display_number: None,
            project_id: Some(project),
            handoffs_before_sequence: None,
            review_assignment_id: None,
        };
        Self::agent_get_issue_scope_tx(tx, caller, &request)
            .is_ok_and(|scope| scope == (project, issue))
            && (!append
                || Self::issue_handoff_scope_tx(tx, caller, Some(project), Some(issue), None)
                    .is_ok_and(|(p, i, _)| (p, i) == (project, issue)))
    }

    // #8230: one transaction and one authority resolution for all of `issues`, each an Issue of `project`.
    pub fn agent_reads_issues(
        &self,
        caller: Uuid,
        project: Uuid,
        issues: &[Uuid],
    ) -> Result<HashSet<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let reached =
            Self::agent_issue_reach_tx(&tx, caller, Some(project)).and_then(|reach| match reach {
                AgentIssueReach::Project(p)
                | AgentIssueReach::Worker { project: p, .. }
                | AgentIssueReach::TopologyNode { project: p, .. }
                    if p == project =>
                {
                    Self::reached_issues_tx(&tx, caller, &reach, issues)
                }
                _ => Ok(HashSet::new()),
            });
        // #8213: a caller whose scope does not resolve reads nothing.
        Ok(reached.unwrap_or_default())
    }

    // #8214: a model-attachment replay keeps its receipt but names only the destination's number to a caller who lost read access.
    pub(super) fn decision_receipt_issue_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        issue: Issue,
    ) -> Issue {
        if Self::filer_reaches_issue_tx(tx, caller, issue.project_id, issue.id, false) {
            return issue;
        }
        Issue {
            title: String::new(),
            body: String::new(),
            priority: None,
            labels: Vec::new(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
            ..issue
        }
    }

    fn decision_destination_tx(
        tx: &Transaction<'_>,
        caller: Uuid,
        new: &NewIssue,
        distinct_from: &[u32],
        attach: &mut DecisionAttach,
    ) -> Result<Option<Uuid>> {
        if !attach.permits(new, distinct_from) {
            return Ok(None);
        }
        let destination: Option<String> = tx
            .query_row(
                "SELECT id FROM issues
                 WHERE project_id=?1 AND display_number=?2 AND status IN ('Open','InProgress')
                   AND archived_at IS NULL
                   AND NOT EXISTS(SELECT 1 FROM json_each(issues.labels)
                                  WHERE value IN ('andon','kaizen-overflow'))",
                params![new.project_id.to_string(), attach.number],
                |row| row.get(0),
            )
            .optional()?;
        let destination = destination
            .map(|id| Uuid::parse_str(&id).map_err(|e| DaemonError::Store(e.to_string())))
            .transpose()?
            .filter(|issue| Self::filer_reaches_issue_tx(tx, caller, new.project_id, *issue, true));
        attach.applied = destination.is_some();
        Ok(destination)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_intake_report_tx(
        tx: &Transaction<'_>,
        (caller, id): (Uuid, Uuid),
        new: &NewIssue,
        key: &str,
        destination: Uuid,
        overflow: bool,
        (heading, handoff_prefix): (&str, &str),
        now: DateTime<Utc>,
    ) -> Result<IdempotentIssueCreate> {
        let issue = Self::get_issue_tx(tx, destination)?
            .ok_or_else(|| DaemonError::Store("kaizen destination missing".into()))?;
        let report = format!(
            "{heading} report by session {caller}\nTitle: {}\nPriority: {:?}\nLabels: {}\nAssignee: {:?}\n\n{}",
            new.title,
            new.priority,
            serde_json::to_string(&new.labels)?,
            new.assignee,
            new.body,
        );
        // A full-size filing plus metadata exceeds the existing 64 KiB handoff
        // ceiling. Link UTF-8-safe chunks as one report, atomically with its
        // receipt, rather than truncate, refuse, or require a migration.
        let report_id = Uuid::new_v4();
        let mut remaining = report.as_str();
        let mut part = 0;
        while !remaining.is_empty() {
            let mut end = remaining.len().min(65_000);
            while !remaining.is_char_boundary(end) {
                end -= 1;
            }
            part += 1;
            let chunk = format!(
                "{heading} evidence {report_id} part {part}\n\n{}",
                &remaining[..end]
            );
            tx.execute(
            "INSERT INTO issue_handoffs
             (issue_id,sequence,project_id,author_session_id,idempotency_key,body,created_at)
             SELECT ?1,COALESCE(MAX(sequence),0)+1,?2,?3,?4,?5,?6 FROM issue_handoffs WHERE issue_id=?1",
            params![destination.to_string(), new.project_id.to_string(), caller.to_string(), format!("{handoff_prefix}:{report_id}:{part}"), chunk, canonical_timestamp(now)],
            )?;
            remaining = &remaining[end..];
        }
        let outcome = IdempotentIssueCreate {
            evidence_added_to: (!overflow).then_some(issue.display_number),
            recorded_in_overflow: overflow.then_some(issue.display_number),
            issue,
            deduplicated: true,
            create_fields_match: true,
        };
        let model_attached = handoff_prefix == DECISION_REPORT.1;
        Self::record_kaizen_receipt_tx(tx, caller, id, new, key, &outcome, model_attached)?;
        Ok(outcome)
    }

    fn kaizen_count_on_day(tx: &Transaction<'_>, project: Uuid, now: DateTime<Utc>) -> Result<i64> {
        let start = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
        let end = start
            .checked_add_days(Days::new(1))
            .ok_or_else(|| DaemonError::Store("kaizen day overflow".into()))?;
        // Original create snapshots survive closure, relabelling and priority
        // edits. Thus none can release a consumed slot. Include operator filings
        // and old imported rows as well as this agent path.
        Ok(tx.query_row(
            "SELECT COUNT(*) FROM issue_events e WHERE project_id=?1
             AND operation IN ('created','baseline_imported')
             AND json_extract(result_json,'$.created_at')>=?2
             AND json_extract(result_json,'$.created_at')<?3
             AND COALESCE(json_extract(result_json,'$.priority'),0)<>1
             AND EXISTS(SELECT 1 FROM json_each(e.result_json,'$.labels') WHERE value='kaizen')
             AND NOT EXISTS(SELECT 1 FROM json_each(e.result_json,'$.labels') WHERE value='andon')",
            params![
                project.to_string(),
                canonical_timestamp(start),
                canonical_timestamp(end)
            ],
            |row| row.get(0),
        )?)
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
#[path = "issue_kaizen_tests.rs"]
mod tests;

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
#[path = "issue_kaizen_decision_tests.rs"]
mod decision_tests;
