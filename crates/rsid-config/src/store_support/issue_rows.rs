//! Store-independent Issue row decoders and the existing lenient timestamp parser.
//! Moved below Store for #5859; checks and persisted representations are unchanged.

use crate::error::{DaemonError, Result};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use rsi_common::issue_related::{
    POSSIBLY_RELATED_SCAN_MAX_ROWS, PossiblyRelatedIssueV1, distinctive_tokens,
    find_possibly_related, issue_match_text, related_window_start, retain_related,
};
use rsi_common::rpc::{AgentListIssuesRequestV1, IssueListOrderV1};
use rsi_common::types::{
    AgentIssuePageV1, AgentIssueSummaryPageV1, AgentIssueSummaryV1, Issue, IssueActorKindV1,
    IssueArchiveFilterV1, IssueDep, IssueEventOperationV1, IssueEventV1, IssueListCursorV1,
    IssueSemanticRequestV1, IssueSourceFindingRef, IssueStatus, NewIssue, canonical_json_bounded,
};
use uuid::Uuid;

/// Parse a timestamp string leniently: tries RFC 3339 first, then the legacy
/// comma-fraction RFC 3339 form, and finally SQLite's `datetime()` format
/// (`YYYY-MM-DD HH:MM:SS`). This prevents a malformed persisted value from
/// bricking session-list loading.
pub fn parse_timestamp(s: &str) -> std::result::Result<DateTime<Utc>, String> {
    // Fast path: well-formed RFC 3339 (what the daemon writes)
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    // Some legacy rows use a comma instead of a period before RFC 3339 fractional
    // seconds (for example `2026-08-02T16:15:11,769711900-07:00`). Normalize
    // only that exact date-time separator shape, never arbitrary commas.
    if let Some((datetime, fraction_and_offset)) = s.split_once(',')
        && NaiveDateTime::parse_from_str(datetime, "%Y-%m-%dT%H:%M:%S").is_ok()
        && fraction_and_offset
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
    {
        let normalized = format!("{datetime}.{fraction_and_offset}");
        if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
            return Ok(dt.with_timezone(&Utc));
        }
    }
    // Fallback: SQLite datetime() format "YYYY-MM-DD HH:MM:SS"
    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Ok(naive.and_utc());
    }
    Err(format!("Invalid timestamp: {s}"))
}

/// Intermediate row for reading issues from the database.
pub struct IssueRow {
    id_str: String,
    project_id_str: String,
    display_number: i64,
    title: String,
    body: String,
    status_str: String,
    priority: Option<u8>,
    labels_json: String,
    created_by_str: Option<String>,
    assignee: Option<String>,
    idea_id_str: Option<String>,
    source_event_id_str: Option<String>,
    source_finding_ref_str: Option<String>,
    created_at_str: String,
    updated_at_str: String,
    closed_at_str: Option<String>,
    row_version: i64,
    archived_at_str: Option<String>,
}

impl IssueRow {
    pub fn into_issue(self) -> Result<Issue> {
        let id = Uuid::parse_str(&self.id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid issue UUID: {}", e)))?;
        let project_id = Uuid::parse_str(&self.project_id_str)
            .map_err(|e| DaemonError::Store(format!("Invalid issue project UUID: {}", e)))?;
        let created_by_session_id = self
            .created_by_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid issue creator UUID: {}", e)))?;
        let status = IssueStatus::parse(&self.status_str).map_err(DaemonError::Store)?;
        let idea_id = self
            .idea_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid linked Idea UUID: {e}")))?;
        let source_event_id = self
            .source_event_id_str
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| DaemonError::Store(format!("Invalid issue source event UUID: {e}")))?;
        let source_finding_ref = self
            .source_finding_ref_str
            .map(IssueSourceFindingRef::parse)
            .transpose()
            .map_err(DaemonError::Store)?;
        let labels: Vec<String> = serde_json::from_str(&self.labels_json)
            .map_err(|e| DaemonError::Store(format!("Invalid issue labels JSON: {}", e)))?;
        let created_at = parse_timestamp(&self.created_at_str).map_err(DaemonError::Store)?;
        let updated_at = parse_timestamp(&self.updated_at_str).map_err(DaemonError::Store)?;
        let closed_at = self
            .closed_at_str
            .as_deref()
            .map(parse_timestamp)
            .transpose()
            .map_err(DaemonError::Store)?;
        let archived_at = self
            .archived_at_str
            .as_deref()
            .map(parse_timestamp)
            .transpose()
            .map_err(DaemonError::Store)?;
        if self.row_version < 1 {
            return Err(DaemonError::Store("Invalid Issue row version".to_string()));
        }

        Ok(Issue {
            id,
            project_id,
            display_number: self.display_number,
            title: self.title,
            body: self.body,
            status,
            priority: self.priority,
            labels,
            created_by_session_id,
            assignee: self.assignee,
            idea_id,
            source_event_id,
            source_finding_ref,
            created_at,
            updated_at,
            closed_at,
            row_version: self.row_version,
            archived_at,
        })
    }
}

pub fn map_issue_row(row: &rusqlite::Row) -> rusqlite::Result<IssueRow> {
    Ok(IssueRow {
        id_str: row.get(0)?,
        project_id_str: row.get(1)?,
        display_number: row.get(2)?,
        title: row.get(3)?,
        body: row.get(4)?,
        status_str: row.get(5)?,
        priority: row.get(6)?,
        labels_json: row.get(7)?,
        created_by_str: row.get(8)?,
        assignee: row.get(9)?,
        idea_id_str: row.get(10)?,
        source_event_id_str: row.get(11)?,
        source_finding_ref_str: row.get(12)?,
        created_at_str: row.get(13)?,
        updated_at_str: row.get(14)?,
        closed_at_str: row.get(15)?,
        row_version: row.get(16)?,
        archived_at_str: row.get(17)?,
    })
}

pub fn dep_from_row(row: (String, String, String, String)) -> Result<IssueDep> {
    let (project_id_str, issue_id_str, depends_on_str, created_at_str) = row;
    let project_id = Uuid::parse_str(&project_id_str)
        .map_err(|e| DaemonError::Store(format!("Invalid dep project UUID: {e}")))?;
    let issue_id = Uuid::parse_str(&issue_id_str)
        .map_err(|e| DaemonError::Store(format!("Invalid dep issue UUID: {}", e)))?;
    let depends_on_id = Uuid::parse_str(&depends_on_str)
        .map_err(|e| DaemonError::Store(format!("Invalid dep blocker UUID: {}", e)))?;
    let created_at = parse_timestamp(&created_at_str).map_err(DaemonError::Store)?;
    Ok(IssueDep {
        project_id,
        issue_id,
        depends_on_id,
        created_at,
    })
}

fn issue_row_conversion_error(error: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            error.to_string(),
        )),
    )
}

pub fn issue_event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<IssueEventV1> {
    let id_str: String = row.get(0)?;
    let project_id_str: String = row.get(1)?;
    let issue_id_str: String = row.get(2)?;
    let operation: String = row.get(4)?;
    let actor_kind: String = row.get(5)?;
    let actor_session_id: Option<String> = row.get(6)?;
    let owning_epic_id: Option<String> = row.get(7)?;
    let request_json: String = row.get(13)?;
    let result_json: String = row.get(14)?;
    let occurred_at: String = row.get(15)?;
    let id = Uuid::parse_str(&id_str).map_err(issue_row_conversion_error)?;
    let project_id = Uuid::parse_str(&project_id_str).map_err(issue_row_conversion_error)?;
    let issue_id = Uuid::parse_str(&issue_id_str).map_err(issue_row_conversion_error)?;
    let actor_session_id = actor_session_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(issue_row_conversion_error)?;
    let owning_epic_id = owning_epic_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(issue_row_conversion_error)?;
    let operation = IssueEventOperationV1::parse(&operation).map_err(issue_row_conversion_error)?;
    let actor_kind = IssueActorKindV1::parse(&actor_kind).map_err(issue_row_conversion_error)?;
    let request: IssueSemanticRequestV1 =
        serde_json::from_str(&request_json).map_err(issue_row_conversion_error)?;
    request.validate().map_err(issue_row_conversion_error)?;
    if request
        .canonical_json()
        .map_err(issue_row_conversion_error)?
        != request_json
    {
        return Err(issue_row_conversion_error(
            "Issue event request JSON is not canonical",
        ));
    }
    let issue: Issue = serde_json::from_str(&result_json).map_err(issue_row_conversion_error)?;
    if canonical_json_bounded(&issue).map_err(issue_row_conversion_error)? != result_json {
        return Err(issue_row_conversion_error(
            "Issue event result JSON is not canonical",
        ));
    }
    let resulting_row_version: i64 = row.get(10)?;
    let request_fingerprint: String = row.get(12)?;
    if request.fingerprint().map_err(issue_row_conversion_error)? != request_fingerprint {
        return Err(issue_row_conversion_error(
            "Issue event request fingerprint is invalid",
        ));
    }
    let occurred_at_value = parse_timestamp(&occurred_at).map_err(issue_row_conversion_error)?;
    if occurred_at_value.to_rfc3339_opts(SecondsFormat::Nanos, true) != occurred_at {
        return Err(issue_row_conversion_error(
            "Issue event occurred_at is not canonical nanosecond RFC3339",
        ));
    }
    if issue.id != issue_id
        || issue.project_id != project_id
        || issue.row_version != resulting_row_version
    {
        return Err(issue_row_conversion_error(
            "Issue event result snapshot does not match event identity/version",
        ));
    }
    Ok(IssueEventV1 {
        id,
        project_id,
        issue_id,
        sequence: row.get(3)?,
        operation,
        actor_kind,
        actor_session_id,
        owning_epic_id,
        actor_label: row.get(8)?,
        expected_row_version: row.get(9)?,
        resulting_row_version,
        idempotency_key: row.get(11)?,
        request_fingerprint,
        occurred_at: occurred_at_value,
        request,
        issue,
    })
}

/// #2677: the comparison key of an Issue title for duplicate detection:
/// lowercase alphanumeric words joined by one space.
pub fn equivalent_title_key(title: &str) -> String {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

// Reuse the title-dedupe key, but also require punctuation-preserving equality:
// paths, flags and error codes that differ only by punctuation can be distinct
// causes. No substring, shared-label, token-overlap or embedding match is safe
// enough to silently choose a root cause. A conventional kaizen prefix is metadata.
fn title_key(title: &str) -> String {
    let title = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    title.strip_prefix("kaizen: ").unwrap_or(&title).to_owned()
}

pub fn kaizen_strong_match(left: &str, right: &str) -> bool {
    let left = title_key(left);
    let right = title_key(right);
    !equivalent_title_key(&left).is_empty()
        && equivalent_title_key(&left) == equivalent_title_key(&right)
        && left == right
}

/// #2679: the durable caller/key -> Issue record of a title dedupe, stored as
/// the `daemon_settings` value `agent_issue_dedupe:v1:<caller>:<key>` in the
/// transaction that deduped. `fingerprint` is the create request's semantic
/// fingerprint, so a changed payload under the key is a conflict.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AgentIssueDedupeReceipt {
    pub issue_id: Uuid,
    pub fingerprint: String,
    #[serde(default)]
    pub issue_snapshot: Option<Issue>,
    #[serde(default)]
    pub evidence_added_to: Option<i64>,
    #[serde(default)]
    pub recorded_in_overflow: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_attached: bool,
}

/// Result of deterministic issue creation. The existing row is returned on a
/// replay; callers decide whether a mismatched replay is a conflict.
#[derive(Debug, Clone)]
pub struct IdempotentIssueCreate {
    pub evidence_added_to: Option<i64>,
    pub recorded_in_overflow: Option<i64>,
    pub issue: Issue,
    pub deduplicated: bool,
    pub create_fields_match: bool,
}

/// #3442: the project's Issues created at or after `since`, oldest first, at
/// most [`POSSIBLY_RELATED_SCAN_MAX_ROWS`]; `status` and `archive` narrow as in
/// `AgentListIssues`.
fn window_issues(
    conn: &rusqlite::Connection,
    project_id: Uuid,
    since: DateTime<Utc>,
    status: Option<IssueStatus>,
    archive: IssueArchiveFilterV1,
) -> Result<Vec<Issue>> {
    let archive = match archive {
        IssueArchiveFilterV1::Active => 0,
        IssueArchiveFilterV1::Archived => 1,
        IssueArchiveFilterV1::All => 2,
    };
    conn.prepare(
        "SELECT id, project_id, display_number, title, body, status, priority, labels, \
         created_by_session_id, assignee, idea_id, source_event_id, source_finding_ref, created_at, updated_at, closed_at, \
         row_version, archived_at FROM issues
         WHERE project_id=?1 AND created_at>=?2 AND (?3 IS NULL OR status=?3)
           AND (?4=2 OR (?4=0 AND archived_at IS NULL) OR (?4=1 AND archived_at IS NOT NULL))
         ORDER BY display_number ASC LIMIT ?5",
    )?
    .query_map(
        rusqlite::params![
            project_id.to_string(),
            since.to_rfc3339_opts(SecondsFormat::Nanos, true),
            status.map(|status| status.as_str().to_string()),
            archive,
            POSSIBLY_RELATED_SCAN_MAX_ROWS
        ],
        map_issue_row,
    )?
    .collect::<rusqlite::Result<Vec<_>>>()?
    .into_iter()
    .map(IssueRow::into_issue)
    .collect()
}

/// Short name of the advisory row type for the Store wrapper.
pub type RelatedIssue = PossiblyRelatedIssueV1;

/// #3442: advisory `possibly_related` rows for a fresh `AgentCreateIssue`.
/// A replay, a kaizen evidence append or an overflow record yields none, and a
/// failed lookup yields none: the advice never fails a create.
pub fn possibly_related_for_create(
    conn: &rusqlite::Connection,
    new: &NewIssue,
    outcome: &IdempotentIssueCreate,
) -> Vec<PossiblyRelatedIssueV1> {
    if outcome.deduplicated
        || outcome.evidence_added_to.is_some()
        || outcome.recorded_in_overflow.is_some()
    {
        return Vec::new();
    }
    let now = Utc::now();
    let archive = IssueArchiveFilterV1::Active;
    let Ok(candidates) = window_issues(
        conn,
        new.project_id,
        related_window_start(now),
        None,
        archive,
    ) else {
        return Vec::new();
    };
    find_possibly_related(
        &new.labels,
        &issue_match_text(&new.title, &new.body),
        &candidates,
        Some(outcome.issue.display_number),
        now,
    )
}

/// #3442: one summary page of `AgentListIssues related_to`: Issues of the last
/// 24 h sharing a distinctive token with `text`, narrowed by the request's
/// `status`, `archive` and `labels` (all must be present), in its `order`, past
/// its `cursor`. `ready` is not applied.
pub fn related_summary_page(
    conn: &rusqlite::Connection,
    project_id: Uuid,
    request: &AgentListIssuesRequestV1,
    text: &str,
    limit: u32,
    eligible: Option<&std::collections::HashSet<Uuid>>,
) -> Result<AgentIssuePageV1> {
    let now = Utc::now();
    let wanted = distinctive_tokens(text);
    let mut issues = window_issues(
        conn,
        project_id,
        related_window_start(now),
        request.status,
        request.archive,
    )?;
    retain_related(&mut issues, &wanted, now);
    if let Some(ids) = eligible {
        issues.retain(|issue| ids.contains(&issue.id));
    }
    issues.retain(|issue| {
        request
            .labels
            .iter()
            .all(|label| issue.labels.contains(label))
    });
    let desc = request.order == IssueListOrderV1::Desc;
    if desc {
        issues.reverse();
    }
    if let Some(cursor) = &request.cursor {
        issues.retain(|issue| (issue.display_number > cursor.display_number) != desc);
    }
    let next_cursor = (issues.len() > limit as usize).then(|| IssueListCursorV1 {
        display_number: issues[limit as usize - 1].display_number,
        issue_id: issues[limit as usize - 1].id,
    });
    issues.truncate(limit as usize);
    Ok(AgentIssuePageV1::Summary(AgentIssueSummaryPageV1 {
        issues: issues
            .into_iter()
            .map(|issue| AgentIssueSummaryV1 {
                display_number: issue.display_number,
                id: issue.id,
                row_version: issue.row_version,
                title: issue.title,
                labels: issue.labels,
                status: issue.status,
                priority: issue.priority,
                created_at: issue.created_at,
                updated_at: issue.updated_at,
            })
            .collect(),
        next_cursor,
    }))
}

#[cfg(test)]
mod recent_issue_tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn fixture() -> (rusqlite::Connection, Uuid, DateTime<Utc>) {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issues (id TEXT, project_id TEXT, display_number INTEGER, title TEXT,
             body TEXT, status TEXT, priority INTEGER, labels TEXT, created_by_session_id TEXT,
             assignee TEXT, idea_id TEXT, source_event_id TEXT, source_finding_ref TEXT,
             created_at TEXT, updated_at TEXT, closed_at TEXT, row_version INTEGER,
             archived_at TEXT);",
        )
        .unwrap();
        let project = Uuid::new_v4();
        let other = Uuid::new_v4();
        let now = Utc::now();
        let hours_ago =
            |h: i64| (now - chrono::Duration::hours(h)).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let insert = |number: i64, project: Uuid, created: String, body: &str, archived: bool| {
            let archived = archived.then(|| hours_ago(0));
            conn.execute(
                "INSERT INTO issues VALUES (?1,?2,?3,'t',?4,'Open',NULL,'[\"kaizen\"]',NULL,NULL,
                 NULL,NULL,NULL,?5,?5,NULL,1,?6)",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    project.to_string(),
                    number,
                    body,
                    created,
                    archived
                ],
            )
            .unwrap();
        };
        let sha_body = format!("see {SHA}");
        insert(1, project, hours_ago(30), &sha_body, false); // too old
        insert(2, project, hours_ago(5), &sha_body, false);
        insert(3, project, hours_ago(4), "no evidence", false);
        insert(4, project, hours_ago(3), &sha_body, false);
        insert(5, project, hours_ago(2), &sha_body, true); // archived
        insert(6, other, hours_ago(2), &sha_body, false); // other project
        insert(7, project, hours_ago(1), &sha_body, false);
        (conn, project, now)
    }

    #[test]
    fn window_issues_filters_project_age_and_archive_oldest_first() {
        let (conn, project, now) = fixture();
        let numbers: Vec<i64> = window_issues(
            &conn,
            project,
            related_window_start(now),
            None,
            IssueArchiveFilterV1::Active,
        )
        .unwrap()
        .iter()
        .map(|issue| issue.display_number)
        .collect();
        assert_eq!(numbers, vec![2, 3, 4, 7]);
    }

    #[test]
    fn related_search_applies_dispatch_eligibility_before_paging_9014() {
        let (conn, project, _) = fixture();
        let raw: String = conn
            .query_row("SELECT id FROM issues WHERE display_number=7", [], |row| {
                row.get(0)
            })
            .unwrap();
        let ids = std::collections::HashSet::from([Uuid::parse_str(&raw).unwrap()]);
        let request = AgentListIssuesRequestV1 {
            eligible_for_dispatch: true,
            ..Default::default()
        };
        let AgentIssuePageV1::Summary(page) =
            related_summary_page(&conn, project, &request, SHA, 1, Some(&ids)).unwrap()
        else {
            panic!("expected a summary")
        };
        assert_eq!(page.issues[0].display_number, 7);
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn related_summary_page_matches_tokens_orders_and_pages_with_a_cursor() {
        let (conn, project, _) = fixture();
        let page = |order: IssueListOrderV1, cursor: Option<i64>, labels: &[&str]| {
            let request = AgentListIssuesRequestV1 {
                order,
                cursor: cursor.map(|display_number| IssueListCursorV1 {
                    display_number,
                    issue_id: Uuid::new_v4(),
                }),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            };
            let AgentIssuePageV1::Summary(page) =
                related_summary_page(&conn, project, &request, SHA, 2, None).unwrap()
            else {
                panic!("related_to returns summary rows");
            };
            (
                page.issues
                    .iter()
                    .map(|i| i.display_number)
                    .collect::<Vec<_>>(),
                page.next_cursor.map(|c| c.display_number),
            )
        };
        let asc = IssueListOrderV1::Asc;
        assert_eq!(page(asc, None, &[]), (vec![2, 4], Some(4)));
        assert_eq!(page(asc, Some(4), &[]), (vec![7], None));
        assert_eq!(
            page(IssueListOrderV1::Desc, None, &[]),
            (vec![7, 4], Some(4))
        );
        assert_eq!(page(asc, None, &["kaizen"]).0, vec![2, 4]);
        assert!(page(asc, None, &["other"]).0.is_empty());
    }
}
