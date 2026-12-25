//! Hub-side storage for the external harness-report intake (#3789).
//!
//! The mapping from a GitHub report to its hub Issue lives in
//! `daemon_settings` (no schema migration):
//! - `external_report:gh:<repo>#<number>` -> `{"issue_id", "linked", "pending_write_back"}`:
//!   imports nothing on replay, but retries the receipt until acknowledged;
//! - `external_report:sig:<signature>` -> the hub Issue id the first report of that
//!   failure signature became, so a duplicate links to it instead of filing again;
//! - `external_report:status:v1` -> the last-run [`SyncStatusV1`].
//!
//! A hand-triaged hub Issue claims a report with a body line
//! `external-report: <owner>/<repo>#<number>` (or the `Source:` form triage
//! already writes); the import links a claimed report instead of mirroring it
//! (#7321, `rsi_common::external_report::body_claims_report`).
//!
//! One IMMEDIATE transaction covers the dedupe lookup, the Issue create and both
//! mapping rows, so a crash cannot leave an Issue without its mapping.

use super::Store;
use crate::error::{DaemonError, Result};
use crate::issue_worker_landing::intake_evidence_key_sql;
use chrono::{SecondsFormat, Utc};
use rsi_common::agent_contract::{PipelineStatusV2, parse_pipeline_handoff_v2};
use rsi_common::agent_failure_signatures::is_fix_sha;
use rsi_common::external_report::{
    ExternalReportResolution, GhCloseReason, HUB_LABEL, HeldExternalReportClosure, HubIssueDraft,
    SyncStatusV1, body_claims_report,
};
use rsi_common::rolling_queue::provenance::QUEUE_CLAIM_VERSION;
use rsi_common::types::{Issue, IssueStatus, NewIssue};
use rsid_store::store::{IssueWriteActor, issue_write_before_commit};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

const STATUS_KEY: &str = "external_report:status:v1";
/// #9459: the held-signal list of already-closed reports, beside the status so a quiet pass still raises it.
const CLOSED_HELD_KEY: &str = "external_report:closed_held:v1:";
const EXTERNAL_REPORT_NAMESPACE: Uuid = Uuid::from_u128(0x3789_e7e2_0001_4a5b_9c1d_5e1f_a0b0_c0d1);
const MAX_COVERING_ISSUES: usize = 64;
const REPORT_REFERENCES_SQL: &str = "SELECT id, body FROM issues WHERE project_id = ?1 AND body LIKE ?2 ESCAPE '\\' \
     ORDER BY display_number ASC";
const DUPLICATE_TARGET_PHRASES: [&str; 11] = [
    "duplicate",
    "dup of",
    "dup #",
    "dup:",
    "merged into",
    "covered by",
    "folded into",
    "superseded by",
    "same as",
    "consolidated into",
    "subsumed by",
];
const HANDOFF_WATERMARK_SQL: &str = concat!(
    "SELECT COALESCE(MAX(created_at), '') FROM issue_handoffs WHERE project_id = ?1 AND NOT ",
    intake_evidence_key_sql!()
);
const ALREADY_SATISFIED_HANDOFFS_SQL: &str = concat!(
    "SELECT body FROM issue_handoffs WHERE issue_id=?1 AND NOT ",
    intake_evidence_key_sql!(),
    " ORDER BY sequence DESC LIMIT 8"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalReportClosureReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commented_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<GhCloseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_numbers: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correction_commented_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected_at: Option<String>,
}

/// #9459: one pass's decision about an already-closed report, cached under the fingerprint of its inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedReportClassification {
    pub fingerprint: String,
    pub verdict: ClosedReportVerdict,
    #[serde(default)]
    pub mirror_number: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_numbers: Vec<i64>,
    pub classified_at: String,
}

/// #9459: resolved (nothing to do until its inputs move) or inconclusive, the held signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosedReportVerdict {
    Resolved,
    HoldClosedWithoutLanding,
    HoldOpenSlices,
}

impl ClosedReportVerdict {
    const fn holds(self) -> bool {
        matches!(self, Self::HoldClosedWithoutLanding | Self::HoldOpenSlices)
    }
}

/// #9459: the cached classification to write back for one closed report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalReportClassificationUpdate {
    pub number: u64,
    pub classification: ClosedReportClassification,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalReportClosurePlan {
    pub number: u64,
    pub resolution: ExternalReportResolution,
    pub already_commented: bool,
    pub recorded_reason: Option<GhCloseReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalReportCorrectionPlan {
    pub number: u64,
    pub resolution: ExternalReportResolution,
    pub already_commented: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExternalReportClosureBatch {
    pub closures: Vec<ExternalReportClosurePlan>,
    pub held: Vec<HeldExternalReportClosure>,
    pub corrections: Vec<ExternalReportCorrectionPlan>,
    /// #9459: classifications to cache, so the next pass re-reads only what moved.
    pub classifications: Vec<ExternalReportClassificationUpdate>,
    /// #9459: the durable held list of closed reports, a subset of `held`.
    pub closed_held: Vec<HeldExternalReportClosure>,
}

#[derive(Serialize, Deserialize)]
struct ReportLink {
    issue_id: Uuid,
    linked: bool,
    // Old mappings lack a receipt. Retry once rather than lose a failed link.
    #[serde(default = "pending_by_default")]
    pending_write_back: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closure: Option<ExternalReportClosureReceipt>,
    /// #9459: the last classification of an already-closed report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    classification: Option<ClosedReportClassification>,
}

fn pending_by_default() -> bool {
    true
}

/// A durable GitHub receipt still waiting to be posted.
pub struct ExternalReportWriteBack {
    pub number: u64,
    pub hub_number: i64,
    pub linked_duplicate: bool,
}

/// What importing one GitHub report did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalImportOutcome {
    /// A new hub Issue was filed.
    Created(Issue),
    /// A hub Issue already claims this report (#7321) or covers its failure
    /// signature or title; the report was linked to it and nothing was filed.
    LinkedDuplicate(Issue),
    /// This GitHub report was imported or linked by an earlier run.
    AlreadyHandled { issue_id: Uuid },
    /// #7321: nothing covers this report and the caller's cap allows no new
    /// Issue this pass; nothing was written, so a later pass sees it afresh.
    Deferred,
}

fn report_key(repo: &str, number: u64) -> String {
    format!("external_report:gh:{repo}#{number}")
}

fn report_reference_pattern(reference: &str) -> String {
    let escaped = reference
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn signature_key(signature: &str) -> String {
    format!("external_report:sig:{signature}")
}

fn upsert(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    rsid_store::store::daemon_settings::upsert_daemon_setting_on(
        tx,
        key,
        value,
        &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
    )?;
    Ok(())
}

fn read(tx: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

enum ReportLinkKind {
    Imported,
    Duplicate,
    ClaimOnly,
}

fn record_link(
    tx: &Transaction<'_>,
    key: &str,
    issue_id: Uuid,
    kind: ReportLinkKind,
) -> Result<()> {
    let value = ReportLink {
        issue_id,
        linked: !matches!(kind, ReportLinkKind::Imported),
        pending_write_back: !matches!(kind, ReportLinkKind::ClaimOnly),
        closure: None,
        classification: None,
    };
    upsert(tx, key, &serde_json::to_string(&value)?)
}

enum IssueResolution {
    Landed(Vec<String>, Vec<i64>),
    HoldOpenSlices,
    HoldTerminalUnlandedSlices(Vec<i64>),
    AlreadySatisfied(Option<String>),
    Wontfix,
    Duplicate,
    Cancelled,
    ClosedWithoutLanding,
}

enum CoveringOutcome {
    Resolved(ExternalReportResolution),
    HoldOpenSlices,
    HoldClosedWithoutLanding { hub_numbers: Vec<i64> },
}

fn extract_fix_sha(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|token| is_fix_sha(token))
        .map(str::to_owned)
}

fn has_label(issue: &Issue, target: &str) -> bool {
    issue
        .labels
        .iter()
        .any(|label| label.trim().eq_ignore_ascii_case(target))
}

fn note_mentions_already_satisfied(note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    lower.contains("already_satisfied") || lower.contains("already satisfied")
}

fn note_mentions_wontfix(note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    lower.contains("wontfix") || lower.contains("won't fix") || lower.contains("wont fix")
}

fn note_mentions_duplicate(note: &str) -> bool {
    note.to_ascii_lowercase().contains("duplicate")
}

fn is_landing_actor(actor_label: Option<&str>, idempotency_key: Option<&str>) -> bool {
    actor_label.is_some_and(|label| label == "merge-queue" || label.starts_with("topology-land:"))
        || idempotency_key.is_some_and(|key| key.starts_with("topology-land:"))
}

fn parse_hub_issue_ref(text: &str, hash_idx: usize) -> Option<(i64, usize)> {
    if let Some(prev) = text[..hash_idx].chars().next_back()
        && (prev.is_ascii_alphanumeric() || matches!(prev, '/' | '_' | '.' | '-'))
    {
        return None;
    }
    let after_hash = &text[hash_idx + 1..];
    let digit_len = after_hash.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    if after_hash[digit_len..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let number = after_hash[..digit_len].parse::<i64>().ok()?;
    (number > 0).then_some((number, hash_idx + 1 + digit_len))
}

fn is_negated_before(lower_prefix: &str) -> bool {
    let trimmed = lower_prefix.trim_end();
    for phrase in ["not a", "not"] {
        if let Some(before) = trimmed.strip_suffix(phrase)
            && before
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

fn starts_with_slice_word(lower: &str) -> bool {
    lower
        .strip_prefix("slice")
        .is_some_and(|rest| !rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic()))
}

fn line_names_slice_of(line: &str, parent_number: i64) -> bool {
    let lower = line.to_ascii_lowercase();
    for (hash_idx, _) in lower.match_indices('#') {
        let Some((num, end)) = parse_hub_issue_ref(&lower, hash_idx) else {
            continue;
        };
        if num != parent_number || is_negated_before(&lower[..hash_idx]) {
            continue;
        }
        let after = lower[end..].trim_start();
        let after = after
            .strip_prefix(':')
            .or_else(|| after.strip_prefix('-'))
            .or_else(|| after.strip_prefix('—'))
            .or_else(|| after.strip_prefix('–'))
            .or_else(|| after.strip_prefix(','))
            .or_else(|| after.strip_prefix('('))
            .or_else(|| after.strip_prefix('['))
            .unwrap_or(after)
            .trim_start();
        if starts_with_slice_word(after) {
            return true;
        }
    }
    for (idx, _) in lower.match_indices("slice") {
        if lower[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        if is_negated_before(&lower[..idx]) {
            continue;
        }
        let after = &lower[idx + "slice".len()..];
        if after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        let trimmed = after.trim_start();
        let rest = if let Some(rest) = trimmed
            .strip_prefix("of ")
            .or_else(|| trimmed.strip_prefix("for "))
        {
            rest.trim_start()
        } else {
            let label = trimmed.strip_prefix('#').unwrap_or(trimmed);
            let token_len = label
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .count();
            if token_len == 0 || token_len > 12 {
                continue;
            }
            let after_token = label[token_len..].trim_start();
            let Some(rest) = after_token
                .strip_prefix("of ")
                .or_else(|| after_token.strip_prefix("for "))
            else {
                continue;
            };
            rest.trim_start()
        };
        if rest.starts_with('#')
            && parse_hub_issue_ref(rest, 0).is_some_and(|(n, _)| n == parent_number)
        {
            return true;
        }
    }
    false
}

// #9449: match "#N slice" or "slice [id] of/for #N", skipping quoted untrusted report lines in bodies.
fn text_names_slice_of(text: &str, parent_number: i64, skip_quoted: bool) -> bool {
    text.lines().any(|line| {
        if skip_quoted && line.trim_start().starts_with('>') {
            return false;
        }
        line_names_slice_of(line, parent_number)
    })
}

fn close_note_cited_issue_numbers(note: &str, self_number: i64) -> Vec<i64> {
    let lower = note.to_ascii_lowercase();
    let mut numbers = Vec::new();
    for (hash_idx, _) in lower.match_indices('#') {
        let Some((num, _)) = parse_hub_issue_ref(&lower, hash_idx) else {
            continue;
        };
        if num == self_number || is_negated_before(&lower[..hash_idx]) {
            continue;
        }
        if !numbers.contains(&num) {
            numbers.push(num);
        }
    }
    numbers
}

fn direct_slices_for_umbrella(
    store: &Store,
    umbrella: &Issue,
    note_str: &str,
) -> Result<Vec<Issue>> {
    let mut slices = Vec::new();
    let mut seen = HashSet::from([umbrella.id]);

    let needle = format!("%#{}%", umbrella.display_number);
    let mut named_stmt = store.conn.prepare(
        "SELECT id, title, body FROM issues \
         WHERE project_id = ?1 AND id != ?2 \
           AND ((title LIKE ?3 AND LOWER(title) LIKE '%slice%') \
                OR (body LIKE ?3 AND LOWER(body) LIKE '%slice%')) \
         ORDER BY display_number ASC",
    )?;
    let named_rows = named_stmt
        .query_map(
            params![
                umbrella.project_id.to_string(),
                umbrella.id.to_string(),
                needle
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, title, body) in named_rows {
        if !text_names_slice_of(&title, umbrella.display_number, false)
            && !text_names_slice_of(&body, umbrella.display_number, true)
        {
            continue;
        }
        let id = Uuid::parse_str(&id)
            .map_err(|error| DaemonError::Store(format!("Invalid Issue id: {error}")))?;
        if seen.insert(id)
            && let Some(issue) = store.get_issue(id)?
        {
            slices.push(issue);
        }
    }

    let mut blocked_stmt = store.conn.prepare(
        "SELECT d.issue_id FROM issue_deps d \
         WHERE d.project_id = ?1 AND d.depends_on_id = ?2",
    )?;
    let blocked_ids = blocked_stmt
        .query_map(
            params![umbrella.project_id.to_string(), umbrella.id.to_string()],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in blocked_ids {
        let id = Uuid::parse_str(&id)
            .map_err(|error| DaemonError::Store(format!("Invalid Issue id: {error}")))?;
        if seen.insert(id)
            && let Some(issue) = store.get_issue(id)?
            && issue.project_id == umbrella.project_id
        {
            slices.push(issue);
        }
    }

    for cited_number in close_note_cited_issue_numbers(note_str, umbrella.display_number) {
        if let Some(issue) = store.get_issue_by_display_number(umbrella.project_id, cited_number)?
            && issue.project_id == umbrella.project_id
            && seen.insert(issue.id)
        {
            slices.push(issue);
        }
    }

    slices.sort_by_key(|issue| issue.display_number);
    Ok(slices)
}

fn classify_umbrella_slices(
    store: &Store,
    umbrella: &Issue,
    note_str: &str,
) -> Result<IssueResolution> {
    let initial = direct_slices_for_umbrella(store, umbrella, note_str)?;
    if initial.is_empty() {
        return Ok(IssueResolution::ClosedWithoutLanding);
    }
    let mut seen = HashSet::from([umbrella.id]);
    let mut queue = std::collections::VecDeque::new();
    for slice in initial {
        if seen.len() >= MAX_COVERING_ISSUES {
            break;
        }
        if seen.insert(slice.id) {
            queue.push_back(slice);
        }
    }
    let mut shas = Vec::new();
    let mut slice_numbers = Vec::new();
    let mut any_open_unlanded = false;
    let mut any_terminal_unlanded = false;
    while let Some(slice) = queue.pop_front() {
        if !slice_numbers.contains(&slice.display_number) {
            slice_numbers.push(slice.display_number);
        }
        if let Some(sha) = store.published_landed_sha(slice.project_id, slice.display_number)? {
            if !shas.contains(&sha) {
                shas.push(sha);
            }
            continue;
        }
        if !slice.status.is_terminal() {
            any_open_unlanded = true;
            continue;
        }
        let mut expanded = false;
        let dup_targets = duplicate_targets_for_terminal_issue(store, &slice)?;
        for target_number in dup_targets {
            if target_number == slice.display_number || seen.len() >= MAX_COVERING_ISSUES {
                continue;
            }
            if let Some(target) =
                store.get_issue_by_display_number(slice.project_id, target_number)?
                && target.project_id == slice.project_id
                && seen.insert(target.id)
            {
                queue.push_back(target);
                expanded = true;
            }
        }
        if !expanded && slice.status == IssueStatus::Closed {
            let slice_note = store
                .latest_status_event(&slice)?
                .and_then(|(_, _, note)| note);
            let slice_note_str = slice_note.as_deref().map(str::trim).unwrap_or_default();
            let sub_slices = direct_slices_for_umbrella(store, &slice, slice_note_str)?;
            for sub in sub_slices {
                if seen.len() >= MAX_COVERING_ISSUES {
                    break;
                }
                if seen.insert(sub.id) {
                    queue.push_back(sub);
                    expanded = true;
                }
            }
        }
        if !expanded {
            any_terminal_unlanded = true;
        }
    }
    if any_open_unlanded {
        return Ok(IssueResolution::HoldOpenSlices);
    }
    if any_terminal_unlanded || shas.is_empty() {
        return Ok(IssueResolution::HoldTerminalUnlandedSlices(slice_numbers));
    }
    Ok(IssueResolution::Landed(shas, slice_numbers))
}

fn collect_conjoined_issue_refs(text: &str, first_end: usize, targets: &mut Vec<i64>) {
    let mut rest = &text[first_end..];
    loop {
        let trimmed = rest.trim_start();
        let after_sep = if let Some(s) = trimmed.strip_prefix(',') {
            let s = s.trim_start();
            s.strip_prefix("and ")
                .or_else(|| s.strip_prefix('&'))
                .unwrap_or(s)
        } else if let Some(s) = trimmed
            .strip_prefix("and ")
            .or_else(|| trimmed.strip_prefix('/'))
            .or_else(|| trimmed.strip_prefix('&'))
            .or_else(|| trimmed.strip_prefix('+'))
        {
            s
        } else {
            break;
        };
        let after_sep = after_sep.trim_start();
        let after_word = after_sep
            .strip_prefix("issues ")
            .or_else(|| after_sep.strip_prefix("issue "))
            .unwrap_or(after_sep)
            .trim_start();
        if !after_word.starts_with('#') {
            break;
        }
        let Some((number, end)) = parse_hub_issue_ref(after_word, 0) else {
            break;
        };
        if !targets.contains(&number) {
            targets.push(number);
        }
        rest = &after_word[end..];
    }
}

fn duplicate_target_numbers(note: &str, has_duplicate_label: bool) -> Vec<i64> {
    let lower = note.to_ascii_lowercase();
    let search_from = DUPLICATE_TARGET_PHRASES
        .iter()
        .filter_map(|phrase| {
            let mut offset = 0;
            while let Some(rel) = lower[offset..].find(phrase) {
                let at = offset + rel;
                let before = &lower[..at];
                let negated = before.ends_with("not a ") || before.ends_with("not ");
                let word_start_ok = before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_alphanumeric());
                if !negated && word_start_ok {
                    return Some(at + phrase.trim_end_matches('#').len());
                }
                offset = at + phrase.len();
            }
            None
        })
        .min();
    let Some(start) = search_from.or_else(|| has_duplicate_label.then_some(0)) else {
        return Vec::new();
    };
    let tail = &lower[start..];
    let mut targets = Vec::new();
    for (hash_idx, _) in tail.match_indices('#') {
        if hash_idx > 60 {
            break;
        }
        if let Some((number, end)) = parse_hub_issue_ref(tail, hash_idx) {
            targets.push(number);
            collect_conjoined_issue_refs(tail, end, &mut targets);
            break;
        }
    }
    targets
}

struct CoveringIssues {
    issues: Vec<Issue>,
    redirected_duplicates: HashSet<Uuid>,
}

fn duplicate_targets_for_terminal_issue(store: &Store, issue: &Issue) -> Result<Vec<i64>> {
    if !issue.status.is_terminal() {
        return Ok(Vec::new());
    }
    let note = store
        .latest_status_event(issue)?
        .and_then(|(_, _, note)| note);
    let note_str = note.as_deref().map(str::trim).unwrap_or_default();
    if has_label(issue, "wontfix")
        || note_mentions_wontfix(note_str)
        || note_mentions_already_satisfied(note_str)
    {
        return Ok(Vec::new());
    }
    if issue.status == IssueStatus::Closed
        && (is_fix_sha(note_str)
            || store
                .published_landed_sha(issue.project_id, issue.display_number)?
                .is_some()
            || store.already_satisfied_evidence_sha(issue)?.is_some())
    {
        return Ok(Vec::new());
    }
    Ok(duplicate_target_numbers(
        note_str,
        has_label(issue, "duplicate"),
    ))
}

fn covering_issues_for_report(
    store: &Store,
    project_id: Uuid,
    repo: &str,
    number: u64,
    linked_issue_id: Uuid,
) -> Result<CoveringIssues> {
    let mut issues = Vec::new();
    let mut seen = HashSet::new();
    let mut redirected_duplicates = HashSet::new();
    if let Some(linked) = store.get_issue(linked_issue_id)?
        && linked.project_id == project_id
        && seen.insert(linked.id)
    {
        issues.push(linked);
    }
    let pattern = report_reference_pattern(&format!("{repo}#{number}"));
    let mut statement = store.conn.prepare(REPORT_REFERENCES_SQL)?;
    let rows = statement
        .query_map(params![project_id.to_string(), pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, body) in rows {
        if !body_claims_report(&body, repo, number) {
            continue;
        }
        let id = Uuid::parse_str(&id)
            .map_err(|error| DaemonError::Store(format!("Invalid Issue id: {error}")))?;
        if seen.insert(id)
            && let Some(issue) = store.get_issue(id)?
        {
            issues.push(issue);
        }
    }
    // #9435: follow duplicate-of targets so a cancelled mirror waits for its canonical Issue.
    let mut cursor = 0;
    while cursor < issues.len() {
        let cur = issues[cursor].clone();
        cursor += 1;
        let targets = duplicate_targets_for_terminal_issue(store, &cur)?;
        for target_number in targets {
            if target_number == cur.display_number {
                continue;
            }
            if let Some(target) = store.get_issue_by_display_number(project_id, target_number)?
                && target.project_id == project_id
            {
                if seen.contains(&target.id) {
                    redirected_duplicates.insert(cur.id);
                } else if issues.len() < MAX_COVERING_ISSUES {
                    seen.insert(target.id);
                    issues.push(target);
                    redirected_duplicates.insert(cur.id);
                }
            }
        }
    }
    issues.sort_by_key(|issue| issue.display_number);
    Ok(CoveringIssues {
        issues,
        redirected_duplicates,
    })
}

fn unverified_bare_sha_note(store: &Store, issue: &Issue) -> Result<Option<String>> {
    if issue.status != IssueStatus::Closed {
        return Ok(None);
    }
    if store
        .published_landed_sha(issue.project_id, issue.display_number)?
        .is_some()
    {
        return Ok(None);
    }
    let Some((actor_label, idempotency_key, note)) = store.latest_status_event(issue)? else {
        return Ok(None);
    };
    let note_str = note.as_deref().map(str::trim).unwrap_or_default();
    if !is_fix_sha(note_str) {
        return Ok(None);
    }
    if is_landing_actor(actor_label.as_deref(), idempotency_key.as_deref()) {
        return Ok(None);
    }
    if store.already_satisfied_evidence_sha(issue)?.as_deref() == Some(note_str) {
        return Ok(None);
    }
    Ok(Some(note_str.to_owned()))
}

fn ready_closure_candidates(
    store: &Store,
    project_id: Uuid,
    repo: &str,
    open_numbers: &[u64],
    limit: usize,
) -> Result<Vec<(u64, ReportLink, CoveringIssues)>> {
    let mut candidates = Vec::new();
    let mut seen_numbers = HashSet::new();
    for &number in open_numbers {
        if candidates.len() >= limit {
            break;
        }
        if !seen_numbers.insert(number) {
            continue;
        }
        let Some(raw) = store.get_daemon_setting(&report_key(repo, number))? else {
            continue;
        };
        let link: ReportLink = serde_json::from_str(&raw)?;
        if link.pending_write_back {
            continue;
        }
        if link
            .closure
            .as_ref()
            .is_some_and(|receipt| receipt.closed_at.is_some())
        {
            continue;
        }
        let covering = covering_issues_for_report(store, project_id, repo, number, link.issue_id)?;
        if covering.issues.is_empty()
            || covering
                .issues
                .iter()
                .any(|issue| !issue.status.is_terminal())
        {
            continue;
        }
        candidates.push((number, link, covering));
    }
    Ok(candidates)
}

/// #9459: one cheap fingerprint of every classification input of a project, coarse on purpose.
fn closed_report_fingerprint(store: &Store, project_id: Uuid) -> Result<String> {
    let project = project_id.to_string();
    let (issues, issues_at): (i64, String) = store.conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(updated_at), '') FROM issues WHERE project_id = ?1",
        params![project],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let (landings, landed_at): (i64, String) = store.conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(finished_at), '') FROM rolling_queue_entries \
         WHERE project_id = ?1 AND state = 'published'",
        params![project],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let handoffs_at: String =
        store
            .conn
            .query_row(HANDOFF_WATERMARK_SQL, params![project], |row| row.get(0))?;
    let topology_at: String = store.conn.query_row(
        "SELECT COALESCE(MAX(updated_at), '') FROM topology_executions WHERE project_id = ?1",
        params![project],
        |row| row.get(0),
    )?;
    Ok(format!(
        "issues={issues}:{issues_at};landings={landings}:{landed_at};handoffs={handoffs_at};topology={topology_at}"
    ))
}

/// #9459: closed reports whose inputs moved since the cached classification, at most `limit` per pass.
fn closed_correction_candidates(
    store: &Store,
    project_id: Uuid,
    repo: &str,
    fingerprint: &str,
    limit: usize,
) -> Result<Vec<(u64, ReportLink, CoveringIssues)>> {
    let prefix = format!("external_report:gh:{repo}#");
    let mut statement = store.conn.prepare(
        "SELECT key, value FROM daemon_settings \
         WHERE substr(key, 1, length(?1)) = ?1 \
           AND COALESCE(json_extract(value, '$.pending_write_back'), 1) = 0 \
           AND json_extract(value, '$.closure.closed_at') IS NOT NULL \
           AND json_extract(value, '$.closure.corrected_at') IS NULL \
           AND (COALESCE(json_extract(value, '$.classification.fingerprint'), '') <> ?2 \
                OR json_extract(value, '$.closure.correction_commented_at') IS NOT NULL) \
         ORDER BY key ASC LIMIT ?3",
    )?;
    let rows = statement
        .query_map(params![prefix, fingerprint, limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut candidates = Vec::new();
    for (key, raw) in rows {
        let Some(number) = key
            .strip_prefix(&prefix)
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let link: ReportLink = serde_json::from_str(&raw)?;
        let covering = covering_issues_for_report(store, project_id, repo, number, link.issue_id)?;
        if covering.issues.is_empty()
            || covering
                .issues
                .iter()
                .any(|issue| !issue.status.is_terminal())
        {
            continue;
        }
        candidates.push((number, link, covering));
    }
    Ok(candidates)
}

fn closed_held_key(repo: &str) -> String {
    format!("{CLOSED_HELD_KEY}{repo}")
}

fn mirror_number_for(link: &ReportLink, covering: &CoveringIssues, hub_numbers: &[i64]) -> i64 {
    covering
        .issues
        .iter()
        .find(|issue| issue.id == link.issue_id)
        .map(|issue| issue.display_number)
        .or_else(|| hub_numbers.first().copied())
        .unwrap_or(0)
}

/// #9459: drop one report from the durable held list, in the caller's transaction.
fn drop_closed_held(tx: &Transaction<'_>, repo: &str, number: u64) -> Result<()> {
    let key = closed_held_key(repo);
    let Some(raw) = read(tx, &key)? else {
        return Ok(());
    };
    let mut held: Vec<HeldExternalReportClosure> = serde_json::from_str(&raw)?;
    let before = held.len();
    held.retain(|entry| entry.report_number != number);
    if held.len() != before {
        upsert(tx, &key, &serde_json::to_string(&held)?)?;
    }
    Ok(())
}

fn merge_hub_numbers(mut hub_numbers: Vec<i64>, extras: impl IntoIterator<Item = i64>) -> Vec<i64> {
    for number in extras {
        if !hub_numbers.contains(&number) {
            hub_numbers.push(number);
        }
    }
    hub_numbers.sort_unstable();
    hub_numbers
}

fn aggregate_report_resolution(
    mut hub_numbers: Vec<i64>,
    resolutions: Vec<IssueResolution>,
) -> CoveringOutcome {
    let mut landed_shas = Vec::new();
    let mut satisfied_sha = None;
    let mut any_satisfied = false;
    let mut any_wontfix = false;
    let mut any_cancelled = false;
    let mut any_duplicate = false;
    let mut any_open_slices = false;
    let mut any_terminal_unlanded_slices = false;
    for resolution in resolutions {
        match resolution {
            IssueResolution::Landed(shas, slice_numbers) => {
                hub_numbers = merge_hub_numbers(hub_numbers, slice_numbers);
                for sha in shas {
                    if !landed_shas.contains(&sha) {
                        landed_shas.push(sha);
                    }
                }
            }
            IssueResolution::HoldOpenSlices => any_open_slices = true,
            IssueResolution::HoldTerminalUnlandedSlices(slice_numbers) => {
                hub_numbers = merge_hub_numbers(hub_numbers, slice_numbers);
                any_terminal_unlanded_slices = true;
            }
            IssueResolution::AlreadySatisfied(sha) => {
                any_satisfied = true;
                if satisfied_sha.is_none() {
                    satisfied_sha = sha;
                }
            }
            IssueResolution::Wontfix => any_wontfix = true,
            IssueResolution::Cancelled => any_cancelled = true,
            IssueResolution::Duplicate => any_duplicate = true,
            IssueResolution::ClosedWithoutLanding => {}
        }
    }
    if any_open_slices {
        return CoveringOutcome::HoldOpenSlices;
    }
    if any_terminal_unlanded_slices {
        return CoveringOutcome::HoldClosedWithoutLanding { hub_numbers };
    }
    if !landed_shas.is_empty() {
        return CoveringOutcome::Resolved(ExternalReportResolution::Landed {
            hub_numbers,
            landed_shas,
        });
    }
    if any_satisfied {
        return CoveringOutcome::Resolved(ExternalReportResolution::AlreadySatisfied {
            hub_numbers,
            evidence_sha: satisfied_sha,
        });
    }
    if any_wontfix {
        return CoveringOutcome::Resolved(ExternalReportResolution::Wontfix { hub_numbers });
    }
    if any_cancelled {
        return CoveringOutcome::Resolved(ExternalReportResolution::Cancelled { hub_numbers });
    }
    if any_duplicate {
        return CoveringOutcome::Resolved(ExternalReportResolution::Duplicate { hub_numbers });
    }
    CoveringOutcome::HoldClosedWithoutLanding { hub_numbers }
}

fn classify_issue_resolution(
    store: &Store,
    issue: &Issue,
    rolling_ancestor_shas: &HashSet<String>,
) -> Result<IssueResolution> {
    let status_event = store.latest_status_event(issue)?;
    let (actor_label, idempotency_key, note) = match status_event {
        Some((actor_label, idempotency_key, note)) => (actor_label, idempotency_key, note),
        None => (None, None, None),
    };
    let note_str = note.as_deref().map(str::trim).unwrap_or_default();
    if issue.status == IssueStatus::Closed {
        if let Some(sha) = store.published_landed_sha(issue.project_id, issue.display_number)? {
            return Ok(IssueResolution::Landed(vec![sha], Vec::new()));
        }
        if is_fix_sha(note_str) {
            if is_landing_actor(actor_label.as_deref(), idempotency_key.as_deref()) {
                return Ok(IssueResolution::Landed(
                    vec![note_str.to_owned()],
                    Vec::new(),
                ));
            }
            if store.already_satisfied_evidence_sha(issue)?.as_deref() == Some(note_str) {
                return Ok(IssueResolution::AlreadySatisfied(Some(note_str.to_owned())));
            }
            if rolling_ancestor_shas.contains(note_str) {
                return Ok(IssueResolution::Landed(
                    vec![note_str.to_owned()],
                    Vec::new(),
                ));
            }
            return classify_umbrella_slices(store, issue, note_str);
        }
        if note_mentions_already_satisfied(note_str) {
            let sha = match extract_fix_sha(note_str) {
                Some(sha) => Some(sha),
                None => store.already_satisfied_evidence_sha(issue)?,
            };
            return Ok(IssueResolution::AlreadySatisfied(sha));
        }
        if has_label(issue, "wontfix") || note_mentions_wontfix(note_str) {
            return Ok(IssueResolution::Wontfix);
        }
        if let Some(sha) = store.already_satisfied_evidence_sha(issue)? {
            return Ok(IssueResolution::AlreadySatisfied(Some(sha)));
        }
        if has_label(issue, "duplicate") || note_mentions_duplicate(note_str) {
            return Ok(IssueResolution::Duplicate);
        }
        return classify_umbrella_slices(store, issue, note_str);
    }
    if has_label(issue, "wontfix") || note_mentions_wontfix(note_str) {
        return Ok(IssueResolution::Wontfix);
    }
    if note_mentions_already_satisfied(note_str) {
        let sha = match extract_fix_sha(note_str) {
            Some(sha) => Some(sha),
            None => store.already_satisfied_evidence_sha(issue)?,
        };
        return Ok(IssueResolution::AlreadySatisfied(sha));
    }
    if has_label(issue, "duplicate") || note_mentions_duplicate(note_str) {
        return Ok(IssueResolution::Duplicate);
    }
    Ok(IssueResolution::Cancelled)
}

fn classify_covering_outcome(
    store: &Store,
    covering: &CoveringIssues,
    rolling_ancestor_shas: &HashSet<String>,
    checked_shas: Option<&HashSet<String>>,
) -> Result<Option<CoveringOutcome>> {
    let hub_numbers: Vec<i64> = covering
        .issues
        .iter()
        .map(|issue| issue.display_number)
        .collect();
    let non_redirected: Vec<&Issue> = covering
        .issues
        .iter()
        .filter(|issue| !covering.redirected_duplicates.contains(&issue.id))
        .collect();
    if let Some(checked) = checked_shas {
        for issue in &non_redirected {
            if let Some(sha) = unverified_bare_sha_note(store, issue)?
                && !checked.contains(&sha)
            {
                return Ok(None);
            }
        }
    }
    if non_redirected.is_empty() {
        return Ok(Some(CoveringOutcome::Resolved(
            ExternalReportResolution::Duplicate { hub_numbers },
        )));
    }
    let mut per_issue = Vec::with_capacity(non_redirected.len());
    for issue in non_redirected {
        per_issue.push(classify_issue_resolution(
            store,
            issue,
            rolling_ancestor_shas,
        )?);
    }
    Ok(Some(aggregate_report_resolution(hub_numbers, per_issue)))
}

#[rsid_store_ext::store_ext(ExternalReportStore)]
impl Store {
    /// Bounded independently of the open-report listing, so even a report
    /// closed on GitHub after import can receive its pending hub link.
    pub fn pending_external_report_write_backs(
        &self,
        repo: &str,
        limit: u32,
    ) -> Result<Vec<ExternalReportWriteBack>> {
        let prefix = format!("external_report:gh:{repo}#");
        let mut statement = self.conn.prepare(
            "SELECT key, value FROM daemon_settings WHERE substr(key, 1, length(?1)) = ?1 \
             AND COALESCE(json_extract(value, '$.pending_write_back'), 1) = 1 ORDER BY updated_at, key LIMIT ?2"
        )?;
        let rows = statement.query_map(params![prefix, limit.min(25)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut pending = Vec::new();
        for row in rows {
            let (key, raw) = row?;
            let link: ReportLink = serde_json::from_str(&raw)?;
            let number = key
                .strip_prefix(&prefix)
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| DaemonError::Store("invalid external report number".into()))?;
            let issue = self
                .get_issue(link.issue_id)?
                .ok_or_else(|| DaemonError::Store("external report Issue missing".into()))?;
            pending.push(ExternalReportWriteBack {
                number,
                hub_number: issue.display_number,
                linked_duplicate: link.linked,
            });
        }
        Ok(pending)
    }

    /// Clear only after GitHub acknowledged the comment; failures leave it pending.
    pub fn complete_external_report_write_back(&self, repo: &str, number: u64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        let raw = read(&tx, &key)?
            .ok_or_else(|| DaemonError::Store("external report link missing".into()))?;
        let mut link: ReportLink = serde_json::from_str(&raw)?;
        link.pending_write_back = false;
        upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        tx.commit()?;
        Ok(())
    }

    /// #7321: the oldest Issue of `project_id`, in any status and archived or
    /// not, whose body claims report `repo#number` with a claim line
    /// (`body_claims_report`). SQL prefilters on the reference text; the
    /// line rule is applied here.
    fn find_issue_claiming_report(
        tx: &Transaction<'_>,
        project_id: Uuid,
        repo: &str,
        number: u64,
    ) -> Result<Option<Issue>> {
        let pattern = report_reference_pattern(&format!("{repo}#{number}"));
        let mut statement = tx.prepare(REPORT_REFERENCES_SQL)?;
        let rows = statement
            .query_map(params![project_id.to_string(), pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, body) in rows {
            if body_claims_report(&body, repo, number) {
                let id = Uuid::parse_str(&id)
                    .map_err(|error| DaemonError::Store(format!("Invalid Issue id: {error}")))?;
                return Self::get_issue_tx(tx, id);
            }
        }
        Ok(None)
    }

    // #9500: scan the project once for unclaimed numbers that can recur on every listing.
    pub fn link_claimed_external_reports(
        &self,
        project_id: Uuid,
        repo: &str,
        numbers: &[u64],
    ) -> Result<u32> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut unmapped = HashSet::new();
        for &number in numbers {
            if read(&tx, &report_key(repo, number))?.is_none() {
                unmapped.insert(number);
            }
        }
        if unmapped.is_empty() {
            return Ok(0);
        }
        let mut linked = 0;
        {
            let pattern = report_reference_pattern(&format!("{repo}#"));
            let mut statement = tx.prepare(REPORT_REFERENCES_SQL)?;
            let mut rows = statement.query(params![project_id.to_string(), pattern])?;
            while let Some(row) = rows.next()? {
                let body: String = row.get(1)?;
                for number in unmapped.extract_if(|&n| body_claims_report(&body, repo, n)) {
                    let id = Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
                        DaemonError::Store(format!("Invalid Issue id: {error}"))
                    })?;
                    record_link(
                        &tx,
                        &report_key(repo, number),
                        id,
                        ReportLinkKind::ClaimOnly,
                    )?;
                    linked += 1;
                }
                if unmapped.is_empty() {
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(linked)
    }

    /// Import one GitHub report as a hub Issue, or link it to the Issue that
    /// already covers it. `draft` is built by `hub_issue_from_report`, which
    /// fixes priority, labels and assignee; this function files exactly those.
    ///
    /// The `repo#number` mapping is checked first and survives title edits and
    /// the closure or cancellation of the Issue it names. A report no mapping
    /// names is linked, in order, to a hand-written Issue that claims it
    /// (#7321), the first Issue of its failure signature, or an open Issue with
    /// an equivalent title. Only then is a new Issue filed, and only when
    /// `may_create` (the caller's per-pass caps) allows it; otherwise the
    /// outcome is [`ExternalImportOutcome::Deferred`] and nothing is written.
    pub fn import_external_report(
        &self,
        project_id: Uuid,
        repo: &str,
        number: u64,
        draft: &HubIssueDraft,
        may_create: bool,
    ) -> Result<ExternalImportOutcome> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        if let Some(raw) = read(&tx, &key)? {
            let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
                DaemonError::Store(format!("bad external report link: {error}"))
            })?;
            let issue_id = value["issue_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| DaemonError::Store("external report link names no Issue".into()))?;
            return Ok(ExternalImportOutcome::AlreadyHandled { issue_id });
        }
        let issue_id = Uuid::new_v5(
            &EXTERNAL_REPORT_NAMESPACE,
            format!("{repo}#{number}").as_bytes(),
        );
        // 1. A hand-written Issue that claims this report (#7321).
        let mut existing = Self::find_issue_claiming_report(&tx, project_id, repo, number)?;
        // 2. The first report of this failure signature.
        if existing.is_none() {
            existing = read(&tx, &signature_key(&draft.signature))?
                .and_then(|id| Uuid::parse_str(&id).ok())
                .map(|id| Self::get_issue_tx(&tx, id))
                .transpose()?
                .flatten();
        }
        // 3. Any open Issue with an equivalent title (a hand-filed one).
        if existing.is_none() {
            let raw_title = draft
                .title
                .strip_prefix(&format!("[{HUB_LABEL}] "))
                .unwrap_or(&draft.title);
            existing =
                Self::find_open_issue_with_equivalent_title(&tx, project_id, raw_title, issue_id)?;
        }
        if let Some(existing) = existing {
            record_link(&tx, &key, existing.id, ReportLinkKind::Duplicate)?;
            tx.commit()?;
            return Ok(ExternalImportOutcome::LinkedDuplicate(existing));
        }
        if !may_create {
            return Ok(ExternalImportOutcome::Deferred);
        }
        let new = NewIssue {
            project_id,
            title: draft.title.clone(),
            body: draft.body.clone(),
            priority: Some(draft.priority),
            labels: draft.labels.clone(),
            created_by_session_id: None,
            assignee: draft.assignee.clone(),
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        };
        let created = Self::idempotent_issue_in_tx(
            &tx,
            issue_id,
            &new,
            IssueWriteActor::System {
                label: "rsi:external-report".to_string(),
            },
        )?;
        record_link(&tx, &key, created.issue.id, ReportLinkKind::Imported)?;
        upsert(
            &tx,
            &signature_key(&draft.signature),
            &created.issue.id.to_string(),
        )?;
        issue_write_before_commit()?;
        tx.commit()?;
        Ok(ExternalImportOutcome::Created(created.issue))
    }

    /// The last recorded sync status; `None` before the first run.
    pub fn external_report_sync_status(&self) -> Result<Option<SyncStatusV1>> {
        self.get_daemon_setting(STATUS_KEY)?
            .map(|raw| {
                serde_json::from_str(&raw)
                    .map_err(|error| DaemonError::Store(format!("bad sync status: {error}")))
            })
            .transpose()
    }

    pub fn set_external_report_sync_status(&self, status: &SyncStatusV1) -> Result<()> {
        let raw = serde_json::to_string(status)?;
        self.set_daemon_setting(STATUS_KEY, &raw)
    }

    /// #9459: the durable held signal for already-closed reports, one small setting.
    fn closed_held_reports(&self, repo: &str) -> Result<Vec<HeldExternalReportClosure>> {
        let Some(raw) = self.get_daemon_setting(&closed_held_key(repo))? else {
            return Ok(Vec::new());
        };
        serde_json::from_str(&raw)
            .map_err(|error| DaemonError::Store(format!("bad held report list: {error}")))
    }

    /// #9459: store this pass's classifications and the held signal; nothing is written when neither moved.
    pub fn record_external_report_classifications(
        &self,
        repo: &str,
        updates: &[ExternalReportClassificationUpdate],
        closed_held: &[HeldExternalReportClosure],
    ) -> Result<()> {
        let held_key = closed_held_key(repo);
        let held_json = serde_json::to_string(closed_held)?;
        let stored_held = self.get_daemon_setting(&held_key)?;
        let held_moved = stored_held.as_deref() != Some(held_json.as_str());
        if updates.is_empty() && !held_moved {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for update in updates {
            let key = report_key(repo, update.number);
            let Some(raw) = read(&tx, &key)? else {
                continue;
            };
            let mut link: ReportLink = serde_json::from_str(&raw)?;
            link.classification = Some(update.classification.clone());
            upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        }
        if held_moved {
            upsert(&tx, &held_key, &held_json)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn published_landed_sha(
        &self,
        project_id: Uuid,
        display_number: i64,
    ) -> Result<Option<String>> {
        let sha: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(r.outcome_json, '$.landed_sha')
                 FROM rolling_queue_entries r
                 WHERE r.project_id = ?1
                   AND r.state = 'published'
                   AND json_extract(r.outcome_json, '$.landed_sha') IS NOT NULL
                   AND (
                     (json_valid(r.provenance_json)
                      AND json_extract(r.provenance_json, '$.claim.v') = ?3
                      AND EXISTS (SELECT 1 FROM json_each(r.provenance_json, '$.claim.completes') WHERE value = ?2))
                     OR (r.issue = ?2
                         AND (r.provenance_json IS NULL
                              OR NOT json_valid(r.provenance_json)
                              OR json_extract(r.provenance_json, '$.claim') IS NULL))
                   )
                 ORDER BY r.finished_at DESC, r.sequence DESC
                 LIMIT 1",
                params![project_id.to_string(), display_number, QUEUE_CLAIM_VERSION],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(sha.map(|s| s.trim().to_owned()).filter(|s| is_fix_sha(s)))
    }

    fn already_satisfied_evidence_sha(&self, issue: &Issue) -> Result<Option<String>> {
        let from_topology: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(na.output_json, '$.fields.evidence_commit')
                 FROM topology_executions x
                 JOIN topology_node_attempts na ON na.execution_id = x.id
                 WHERE x.project_id = ?1
                   AND json_extract(x.input_json, '$.issue.project_id') = ?1
                   AND json_extract(x.input_json, '$.issue.display_number') = ?2
                   AND na.status = 'succeeded'
                   AND json_extract(na.output_json, '$.fields.already_satisfied') = 1
                 ORDER BY na.finished_at DESC, na.rowid DESC
                 LIMIT 1",
                params![issue.project_id.to_string(), issue.display_number],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .map(|sha| sha.trim().to_owned())
            .filter(|sha| is_fix_sha(sha));
        if from_topology.is_some() {
            return Ok(from_topology);
        }
        let mut statement = self.conn.prepare(ALREADY_SATISFIED_HANDOFFS_SQL)?;
        let bodies = statement
            .query_map(params![issue.id.to_string()], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for body in bodies {
            if let Ok(parsed) = parse_pipeline_handoff_v2(&body, "")
                && parsed.strict_status == PipelineStatusV2::AlreadySatisfied
                && let Some(commit) = parsed.evidence_commit.filter(|sha| is_fix_sha(sha))
            {
                return Ok(Some(commit));
            }
        }
        Ok(None)
    }

    fn latest_status_event(
        &self,
        issue: &Issue,
    ) -> Result<Option<(Option<String>, Option<String>, Option<String>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT actor_label, idempotency_key, json_extract(request_json, '$.note')
                 FROM issue_events
                 WHERE project_id = ?1 AND issue_id = ?2 AND operation = 'status_updated'
                 ORDER BY sequence DESC
                 LIMIT 1",
                params![issue.project_id.to_string(), issue.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    pub fn unverified_external_report_closure_shas(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
    ) -> Result<Vec<String>> {
        let fingerprint = closed_report_fingerprint(self, project_id)?;
        let mut candidates = ready_closure_candidates(self, project_id, repo, open_numbers, limit)?;
        candidates.extend(closed_correction_candidates(
            self,
            project_id,
            repo,
            &fingerprint,
            limit,
        )?);
        let mut shas = Vec::new();
        let mut seen = HashSet::new();
        for (_, _, covering) in candidates {
            for issue in &covering.issues {
                if covering.redirected_duplicates.contains(&issue.id) {
                    continue;
                }
                if let Some(sha) = unverified_bare_sha_note(self, issue)?
                    && seen.insert(sha.clone())
                {
                    shas.push(sha);
                }
            }
        }
        Ok(shas)
    }

    pub fn pending_external_report_closures(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
    ) -> Result<Vec<ExternalReportClosurePlan>> {
        self.pending_external_report_closures_with_rolling_shas(
            project_id,
            repo,
            open_numbers,
            limit,
            &HashSet::new(),
        )
    }

    pub fn pending_external_report_closures_with_rolling_shas(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
        rolling_ancestor_shas: &HashSet<String>,
    ) -> Result<Vec<ExternalReportClosurePlan>> {
        Ok(self
            .evaluate_closures_inner(
                project_id,
                repo,
                open_numbers,
                limit,
                rolling_ancestor_shas,
                None,
            )?
            .closures)
    }

    // #9437: a bare-SHA close note outside `checked_shas` holds its report for the next pass.
    pub fn pending_external_report_closures_awaiting_ancestry(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
        rolling_ancestor_shas: &HashSet<String>,
        checked_shas: &HashSet<String>,
    ) -> Result<Vec<ExternalReportClosurePlan>> {
        Ok(self
            .evaluate_closures_inner(
                project_id,
                repo,
                open_numbers,
                limit,
                rolling_ancestor_shas,
                Some(checked_shas),
            )?
            .closures)
    }

    pub fn evaluate_external_report_closures(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
        rolling_ancestor_shas: &HashSet<String>,
        checked_shas: &HashSet<String>,
    ) -> Result<ExternalReportClosureBatch> {
        self.evaluate_closures_inner(
            project_id,
            repo,
            open_numbers,
            limit,
            rolling_ancestor_shas,
            Some(checked_shas),
        )
    }

    fn evaluate_closures_inner(
        &self,
        project_id: Uuid,
        repo: &str,
        open_numbers: &[u64],
        limit: usize,
        rolling_ancestor_shas: &HashSet<String>,
        checked_shas: Option<&HashSet<String>>,
    ) -> Result<ExternalReportClosureBatch> {
        let mut batch = ExternalReportClosureBatch::default();
        let candidates = ready_closure_candidates(self, project_id, repo, open_numbers, limit)?;
        for (number, link, covering) in candidates {
            let Some(outcome) =
                classify_covering_outcome(self, &covering, rolling_ancestor_shas, checked_shas)?
            else {
                continue;
            };
            match outcome {
                CoveringOutcome::HoldOpenSlices => {}
                CoveringOutcome::HoldClosedWithoutLanding { hub_numbers } => {
                    batch.held.push(HeldExternalReportClosure {
                        report_number: number,
                        mirror_number: mirror_number_for(&link, &covering, &hub_numbers),
                        hub_numbers,
                        already_closed: false,
                    });
                }
                CoveringOutcome::Resolved(resolution) if resolution.may_close_public_report() => {
                    if batch.closures.len() >= limit {
                        continue;
                    }
                    let receipt = link.closure.as_ref();
                    let recorded_reason = receipt.and_then(|r| r.state_reason);
                    let same_reason = recorded_reason == Some(resolution.close_reason());
                    let already_commented =
                        same_reason && receipt.is_some_and(|r| r.commented_at.is_some());
                    batch.closures.push(ExternalReportClosurePlan {
                        number,
                        resolution,
                        already_commented,
                        recorded_reason: if same_reason { recorded_reason } else { None },
                    });
                }
                CoveringOutcome::Resolved(resolution) => {
                    let hub_numbers = resolution.hub_numbers().to_vec();
                    batch.held.push(HeldExternalReportClosure {
                        report_number: number,
                        mirror_number: mirror_number_for(&link, &covering, &hub_numbers),
                        hub_numbers,
                        already_closed: false,
                    });
                }
            }
        }
        batch
            .held
            .sort_by_key(|item| (item.mirror_number, item.report_number));

        // #9459: closed reports are classified at most `limit` per pass, only after their inputs moved.
        let fingerprint = closed_report_fingerprint(self, project_id)?;
        let mut closed_held = self.closed_held_reports(repo)?;
        let mut fresh_held = Vec::new();
        let mut classified = HashSet::new();
        let correction_candidates =
            closed_correction_candidates(self, project_id, repo, &fingerprint, limit)?;
        for (number, link, covering) in correction_candidates {
            let Some(receipt) = link.closure.as_ref() else {
                continue;
            };
            let Some(outcome) =
                classify_covering_outcome(self, &covering, rolling_ancestor_shas, checked_shas)?
            else {
                continue;
            };
            classified.insert(number);
            let mut verdict = None;
            match outcome {
                CoveringOutcome::HoldOpenSlices => {
                    verdict = Some(ClosedReportVerdict::HoldOpenSlices);
                }
                CoveringOutcome::HoldClosedWithoutLanding { .. } => {
                    verdict = Some(ClosedReportVerdict::HoldClosedWithoutLanding);
                }
                CoveringOutcome::Resolved(resolution) => {
                    let contradicts = receipt.state_reason != Some(resolution.close_reason());
                    let finishing_correction = receipt.correction_commented_at.is_some();
                    if resolution.may_close_public_report() && (contradicts || finishing_correction)
                    {
                        if batch.corrections.len() < limit {
                            batch.corrections.push(ExternalReportCorrectionPlan {
                                number,
                                resolution,
                                already_commented: finishing_correction,
                            });
                        }
                    } else if resolution.may_close_public_report() {
                        verdict = Some(ClosedReportVerdict::Resolved);
                    } else {
                        verdict = Some(ClosedReportVerdict::HoldClosedWithoutLanding);
                    }
                }
            }
            let Some(verdict) = verdict else {
                continue;
            };
            let hub_numbers = covering
                .issues
                .iter()
                .map(|issue| issue.display_number)
                .collect::<Vec<_>>();
            let mirror_number = mirror_number_for(&link, &covering, &hub_numbers);
            if verdict.holds() {
                fresh_held.push(HeldExternalReportClosure {
                    report_number: number,
                    mirror_number,
                    hub_numbers: hub_numbers.clone(),
                    already_closed: true,
                });
            }
            batch
                .classifications
                .push(ExternalReportClassificationUpdate {
                    number,
                    classification: ClosedReportClassification {
                        fingerprint: fingerprint.clone(),
                        verdict,
                        mirror_number,
                        hub_numbers,
                        classified_at: Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                    },
                });
        }
        closed_held.retain(|entry| !classified.contains(&entry.report_number));
        closed_held.extend(fresh_held);
        closed_held.sort_by_key(|item| (item.mirror_number, item.report_number));
        batch.held.extend(closed_held.iter().cloned());
        batch
            .held
            .sort_by_key(|item| (item.mirror_number, item.report_number));
        batch.closed_held = closed_held;
        Ok(batch)
    }

    pub fn record_external_report_closure_commented(
        &self,
        repo: &str,
        number: u64,
        resolution: &ExternalReportResolution,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        let raw = read(&tx, &key)?
            .ok_or_else(|| DaemonError::Store("external report link missing".into()))?;
        let mut link: ReportLink = serde_json::from_str(&raw)?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let prev = link.closure.as_ref();
        link.closure = Some(ExternalReportClosureReceipt {
            commented_at: Some(now),
            closed_at: prev.and_then(|receipt| receipt.closed_at.clone()),
            state_reason: Some(resolution.close_reason()),
            landed_sha: resolution.landed_sha().map(str::to_owned),
            hub_numbers: resolution.hub_numbers().to_vec(),
            correction_commented_at: prev
                .and_then(|receipt| receipt.correction_commented_at.clone()),
            corrected_at: prev.and_then(|receipt| receipt.corrected_at.clone()),
        });
        upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_external_report_closure_closed(&self, repo: &str, number: u64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        let raw = read(&tx, &key)?
            .ok_or_else(|| DaemonError::Store("external report link missing".into()))?;
        let mut link: ReportLink = serde_json::from_str(&raw)?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut receipt = link.closure.unwrap_or(ExternalReportClosureReceipt {
            commented_at: None,
            closed_at: None,
            state_reason: None,
            landed_sha: None,
            hub_numbers: Vec::new(),
            correction_commented_at: None,
            corrected_at: None,
        });
        receipt.closed_at = Some(now);
        link.closure = Some(receipt);
        upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_external_report_correction_commented(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        let raw = read(&tx, &key)?
            .ok_or_else(|| DaemonError::Store("external report link missing".into()))?;
        let mut link: ReportLink = serde_json::from_str(&raw)?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut receipt = link.closure.unwrap_or(ExternalReportClosureReceipt {
            commented_at: None,
            closed_at: None,
            state_reason: None,
            landed_sha: None,
            hub_numbers: Vec::new(),
            correction_commented_at: None,
            corrected_at: None,
        });
        receipt.correction_commented_at = Some(now);
        link.closure = Some(receipt);
        upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_external_report_correction_completed(
        &self,
        repo: &str,
        number: u64,
        resolution: &ExternalReportResolution,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = report_key(repo, number);
        let raw = read(&tx, &key)?
            .ok_or_else(|| DaemonError::Store("external report link missing".into()))?;
        let mut link: ReportLink = serde_json::from_str(&raw)?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let mut receipt = link.closure.unwrap_or(ExternalReportClosureReceipt {
            commented_at: None,
            closed_at: None,
            state_reason: None,
            landed_sha: None,
            hub_numbers: Vec::new(),
            correction_commented_at: None,
            corrected_at: None,
        });
        receipt.corrected_at = Some(now);
        receipt.state_reason = Some(resolution.close_reason());
        receipt.landed_sha = resolution.landed_sha().map(str::to_owned);
        receipt.hub_numbers = resolution.hub_numbers().to_vec();
        link.closure = Some(receipt);
        link.classification = None;
        upsert(&tx, &key, &serde_json::to_string(&link)?)?;
        drop_closed_held(&tx, repo, number)?;
        tx.commit()?;
        Ok(())
    }

    pub fn external_report_closure_receipt(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Option<ExternalReportClosureReceipt>> {
        let Some(raw) = self.get_daemon_setting(&report_key(repo, number))? else {
            return Ok(None);
        };
        let link: ReportLink = serde_json::from_str(&raw)?;
        Ok(link.closure)
    }
}

#[cfg(test)]
#[path = "external_reports_tests.rs"]
mod tests;
