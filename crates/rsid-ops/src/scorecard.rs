//! #5232 (part 1 of #5231): the weekly scorecard read. Read-only, no schema:
//! every number comes from a table the daemon already writes.
//!
//! Sources, one per column (the wire doc is `rsi_common::scorecard`):
//! - Issues opened, closed, cancelled: `issue_events` through
//!   `idx_issue_events_project_time`, one capped statement per project.
//! - Landings, refusals by cause, withdrawals, queue wait and gate wall time:
//!   `rolling_queue_entries` settled in the window (one capped statement; no
//!   index covers `finished_at`, so it scans the append-only table, which
//!   grows by about a hundred rows a day).
//! - Tokens per landed Issue: the published entries' `issue` numbers resolve
//!   to Issue ids (`idx_issues_project_display`); the Issue-worker binding
//!   (`harness_manager_v2_operations`, the predicate of
//!   `bound_issue_for_worker_on` read in reverse) names the sessions; the
//!   `sessions.continued_from` lineage (`idx_sessions_continued_from`, depth
//!   capped) adds their rotation successors; `sessions.total_*_tokens` are
//!   the lifetime provider totals.
//! - Manager turns: the current appointment (`harness_manager_scopes`) and
//!   appointments retired in the window
//!   (`harness_manager_retired_appointments`), each followed through
//!   `manager_lineage_hops_on`, then foreground `session_lifecycle`
//!   `model_invocations` of those seats in the window.
//! - Hub: `agent_deploys`, `daemon_restart_records` (watchdog) and
//!   `friction_events` `forced_shutdown:*`.
//!
//! No reader of `conversation_events` (the cold archive's reader classes are
//! unaffected).
use crate::error::Result;
use crate::store::Store;
use crate::store::efficiency_publications::percentile;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rsi_common::agent_jobs::SCOPED_TEST_RUST_TOOL_BUILD_FAILED;
use rsi_common::rolling_queue::{
    PROVISIONAL_PROBE_INCONCLUSIVE, PROVISIONAL_UNPROVABLE, QUEUE_BASE_RED,
    QUEUE_BATCH_MERGE_CONFLICT, QUEUE_BATCH_POLICY_REFUSED, QUEUE_CLAIMED_FIX_STILL_RED,
    QUEUE_COMPILE_CONFLICT, QUEUE_CONFLICTS_WITH_ROLLING, QUEUE_ESCAPE_SET_RETRY_UNAVAILABLE,
    QUEUE_FILTER_DERIVATION_FAILED, QUEUE_FILTER_MATCHES_NO_TESTS, QUEUE_HOST_INFRASTRUCTURE,
    QUEUE_REGATE_EXHAUSTED, QUEUE_RELEASE_BUILD_FAILED, QUEUE_REMOTE_READ_UNAVAILABLE,
    QUEUE_TIP_READ_TIMEOUT, RollingQueueGate,
};
use rsi_common::scorecard::{
    GetWeeklyScorecardParams, SCORECARD_CALLER_UNAVAILABLE, SCORECARD_DEFAULT_DAYS,
    SCORECARD_NOT_AUTHORIZED, ScorecardDiskHolds, ScorecardDurations, ScorecardHub,
    ScorecardOperatorTodos, ScorecardProjectRow, ScorecardQueueHealth, ScorecardQueueRefusals,
    ScorecardTokens, WeeklyScorecard, render_markdown, scorecard_columns,
};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use uuid::Uuid;

mod rolling_qa;

/// Row caps of one scorecard read. A capped statement names itself in
/// `incomplete_reasons`; its numbers are then a lower bound.
#[derive(Debug, Clone, Copy)]
pub struct ScorecardLimits {
    pub projects: usize,
    /// Queue entries settled in the window, all projects.
    pub queue_entries: usize,
    /// Issue events read per project.
    pub issue_events: usize,
    /// Bound `(Issue, session)` pairs read per project.
    pub bound_sessions: usize,
    /// `continued_from` hops followed from a bound session.
    pub lineage_depth: usize,
    /// Manager seat sessions per project.
    pub manager_sessions: usize,
    /// Deploys touching the window.
    pub deploys: usize,
}

impl Default for ScorecardLimits {
    fn default() -> Self {
        Self {
            projects: 256,
            queue_entries: 50_000,
            issue_events: 200_000,
            bound_sessions: 20_000,
            lineage_depth: 16,
            manager_sessions: 4_096,
            deploys: 10_000,
        }
    }
}

const PROJECTS_SQL: &str = "SELECT id, name FROM projects ORDER BY name LIMIT ?1";
/// Queue entries settled in `[?1, ?2)`, newest first, capped.
const QUEUE_SQL: &str = "SELECT COALESCE(project_id,''), state,
    json_extract(outcome_json,'$.refusal'), issue, enqueued_at, admitted_at, finished_at,
    gate, batch_id IS NOT NULL
    FROM rolling_queue_entries
    WHERE finished_at >= ?1 AND finished_at < ?2
      AND state IN ('published','refused','failed','superseded')
    ORDER BY sequence DESC LIMIT ?3";
/// One project's Issue flow in `[?2, ?3)` through `idx_issue_events_project_time`.
const ISSUE_EVENTS_SQL: &str = "SELECT
    COUNT(DISTINCT CASE WHEN NOT is_review AND operation='created' THEN issue_id END),
    COUNT(DISTINCT CASE WHEN NOT is_review AND operation='status_updated'
        AND json_extract(result_json,'$.status')='Closed' THEN issue_id END),
    COUNT(DISTINCT CASE WHEN NOT is_review AND operation='status_updated'
        AND json_extract(result_json,'$.status')='Cancelled' THEN issue_id END),
    COUNT(*)
    FROM (SELECT issue_id, operation, result_json,
            EXISTS(SELECT 1 FROM issues i, json_each(i.labels) r
                   WHERE i.id=issue_events.issue_id AND r.value='review')
              AND NOT EXISTS(SELECT 1 FROM issues i, json_each(i.labels) o
                   WHERE i.id=issue_events.issue_id AND o.value='operator-request') AS is_review
          FROM issue_events
          WHERE project_id = ?1 AND occurred_at >= ?2 AND occurred_at < ?3
          ORDER BY occurred_at, id LIMIT ?4)";
const PUBLISHED_ISSUES_SQL: &str = "SELECT issue FROM rolling_queue_entries
    WHERE project_id = ?1 AND state = 'published' AND issue IS NOT NULL
      AND finished_at >= ?2 AND finished_at < ?3
    ORDER BY sequence DESC LIMIT ?4";
// #9365: a hold filed for the unmeasured-filesystem sentinel is a pending probe, never a measured disk hold, so it never counts. #9379: the sentinels sit above i64::MAX, which json_extract reads as a REAL while every measured id is an INTEGER, so the filter matches the type, never a rounded value.
const DISK_HOLDS_SQL: &str = "SELECT
    COUNT(CASE WHEN first_held_at < ?2 AND last_held_at >= ?1 THEN 1 END),
    (SELECT COALESCE(MIN(first_sample_at) <= ?1, 0) FROM disk_reserve_hours)
        AND (COUNT(*) < 1024 OR MIN(first_held_at) < ?1)
    FROM disk_reserve_job_holds
    WHERE typeof(json_extract(hold_json,'$.filesystem_id')) <> 'real'";
// #1747: reopening copies `(scope, created_at)`, so that pair is one to-do.
const OPERATOR_TODOS_SQL: &str = "SELECT
    COUNT(CASE WHEN raised AND by_agent THEN 1 END),
    COUNT(CASE WHEN raised AND NOT by_agent THEN 1 END),
    COUNT(CASE WHEN open THEN 1 END)
    FROM (SELECT created_at >= ?1 AS raised,
                 added_by LIKE 'session:%' AS by_agent,
                 MAX(closed_at IS NULL OR closed_at >= ?2) AS open
          FROM operator_todos WHERE created_at < ?2
          GROUP BY scope, created_at)";
/// Issue ids of one project's landed display numbers (`?2`, a JSON array).
const LANDED_ISSUE_IDS_SQL: &str = "SELECT id FROM issues
    WHERE project_id = ?1 AND display_number IN (SELECT value FROM json_each(?2))";
/// `(Issue, session)` of every live or finished Issue-worker binding of the
/// Issues in `?2` (a JSON array of ids): the predicate of
/// `bound_issue_for_worker_on`, read from the Issue side.
// #5264: the UNION arm adds the node sessions of topology executions naming the Issue.
const BOUND_SESSIONS_SQL: &str = "SELECT issue_id, session_id FROM (
      SELECT json_extract(o.payload_json,'$.issue_binding.issue_id') AS issue_id,
             o.target_session_id AS session_id
      FROM harness_manager_v2_operations o
      WHERE o.project_id = ?1 AND o.kind = 'lifecycle_action'
        AND o.state IN ('running','succeeded') AND o.target_session_id IS NOT NULL
        AND json_extract(o.payload_json,'$.issue_binding.issue_id') IN (SELECT value FROM json_each(?2))
      UNION
      SELECT i.id, a.session_id
      FROM topology_executions x
      JOIN issues i ON i.project_id = ?1
        AND i.display_number = json_extract(x.input_json,'$.issue.display_number')
      JOIN topology_node_attempts a ON a.execution_id = x.id
      WHERE x.project_id = ?1
        AND json_extract(x.input_json,'$.issue.project_id') = ?1
        AND a.session_id IS NOT NULL
        AND i.id IN (SELECT value FROM json_each(?2)))
    LIMIT ?3";
/// Lifetime provider tokens of the sessions in `?1` (a JSON array) and of
/// their same-project rotation successors up to `?2` hops.
// #9344: the unary + keeps the project filter off an index, so each recursion step probes `continued_from` instead of scanning every project session per lineage row (100 s on the hub).
const LINEAGE_TOKENS_SQL: &str = "WITH RECURSIVE lineage(id, depth) AS (
        SELECT value, 0 FROM json_each(?1)
        UNION
        SELECT s.id, l.depth + 1 FROM sessions s JOIN lineage l ON s.continued_from = l.id
        WHERE l.depth < ?2 AND +s.project_id = ?3)
    SELECT COUNT(*),
        COALESCE(SUM(MAX(COALESCE(total_input_tokens,0),0)),0),
        COALESCE(SUM(MAX(COALESCE(total_output_tokens,0),0)),0),
        COALESCE(SUM(MAX(COALESCE(total_cache_creation_tokens,0),0)),0),
        COALESCE(SUM(MAX(COALESCE(total_cache_read_tokens,0),0)),0)
    FROM sessions WHERE id IN (SELECT id FROM lineage)";
/// Appointment anchors of one project that held the seat in the window: the
/// current one and those retired at or after `?2`.
const MANAGER_ANCHORS_SQL: &str = "SELECT manager_session_id FROM harness_manager_scopes
    WHERE project_id = ?1
    UNION
    SELECT manager_session_id FROM harness_manager_retired_appointments
    WHERE project_id = ?1 AND retired_at >= ?2";
/// Foreground turns of the seat sessions in `?1` (a JSON array) in `[?2, ?3)`.
const MANAGER_TURNS_SQL: &str = "SELECT COUNT(*) FROM model_invocations
    WHERE session_id IN (SELECT value FROM json_each(?1))
      AND created_at >= ?2 AND created_at < ?3
      AND foreground = 'foreground' AND invocation_kind = 'session_lifecycle'";
/// Deploys that restarted or settled in `[?1, ?2)`.
const DEPLOYS_SQL: &str = "SELECT state, reason, restarted_at, settled_at FROM agent_deploys
    WHERE (settled_at >= ?1 AND settled_at < ?2) OR (restarted_at >= ?1 AND restarted_at < ?2)
    ORDER BY created_at DESC LIMIT ?3";
/// Watchdog restarts through `daemon_restart_records_latest`.
const WATCHDOG_SQL: &str =
    "SELECT COUNT(*) FROM daemon_restart_records WHERE observed_at >= ?1 AND observed_at < ?2";
/// Forced shutdowns through `friction_events_by_time`.
const FORCED_SHUTDOWNS_SQL: &str = "SELECT COUNT(*) FROM friction_events
    WHERE recorded_at >= ?1 AND recorded_at < ?2 AND signature LIKE 'forced_shutdown:%'";

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn seconds_between(start: &str, end: &str) -> Option<f64> {
    let (start, end) = (parse(start)?, parse(end)?);
    Some(((end - start).num_milliseconds() as f64 / 1000.0).max(0.0))
}

fn durations(samples: &[f64]) -> ScorecardDurations {
    ScorecardDurations {
        samples: samples.len() as u64,
        median_secs: percentile(samples, 0.5),
        p90_secs: percentile(samples, 0.9),
    }
}

/// The code a deploy failure reports: the first `snake_case` token of its
/// reason (`Policy denied: deploy_not_authorized` -> `deploy_not_authorized`),
/// else `other`. Free text never reaches the key.
fn deploy_reason_key(reason: Option<&str>) -> String {
    reason
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ':' || c == ',' || c == ';')
        .find(|token| {
            token.contains('_')
                && token.len() <= 64
                && token
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                && token.starts_with(|c: char| c.is_ascii_lowercase())
        })
        .unwrap_or("other")
        .to_string()
}

#[derive(Default)]
struct QueueAcc {
    landings: u64,
    landed: BTreeSet<i64>,
    refusals: u64,
    causes: BTreeMap<String, u64>,
    withdrawn: u64,
    waits: Vec<f64>,
    gates: Vec<f64>,
    publication_lead_times: Vec<f64>,
}

const TOOL_BUILD_INFRASTRUCTURE: &str = "queue_tool_build_infrastructure";

#[derive(Default)]
struct QueueHealthAcc {
    gate_wall: Vec<f64>,
    pre_admission: u64,
    missing_timing: u64,
    refusals: ScorecardQueueRefusals,
}

impl QueueHealthAcc {
    fn record(
        &mut self,
        state: &str,
        refusal: Option<&str>,
        has_batch: bool,
        admitted: Option<&str>,
        finished: &str,
    ) {
        if state == "superseded" {
            self.refusals.withdrawn += 1;
            return;
        }
        self.refusals.settled += 1;
        if matches!(state, "refused" | "failed") {
            self.record_refusal(refusal);
        }
        if state == "refused" && !has_batch && admitted.is_none() && is_queued_refusal(refusal) {
            self.pre_admission += 1;
        } else if let Some(start) = admitted.and_then(parse)
            && let Some(end) = parse(finished)
            && end >= start
        {
            self.gate_wall.push((end - start).as_seconds_f64());
        } else {
            self.missing_timing += 1;
        }
    }

    fn record_refusal(&mut self, refusal: Option<&str>) {
        let r = &mut self.refusals;
        match refusal {
            Some(
                QUEUE_REMOTE_READ_UNAVAILABLE
                | QUEUE_HOST_INFRASTRUCTURE
                | QUEUE_ESCAPE_SET_RETRY_UNAVAILABLE
                | TOOL_BUILD_INFRASTRUCTURE
                | PROVISIONAL_PROBE_INCONCLUSIVE
                | QUEUE_TIP_READ_TIMEOUT
                | "queue_write_fence_unsupported",
            ) => r.infrastructure += 1,
            Some(QUEUE_BASE_RED) => r.rolling_base_red += 1,
            Some(QUEUE_REGATE_EXHAUSTED) => r.external_tip_movement += 1,
            Some(
                QUEUE_CONFLICTS_WITH_ROLLING | QUEUE_BATCH_MERGE_CONFLICT | QUEUE_COMPILE_CONFLICT,
            ) => r.unknown_conflict += 1,
            Some(
                QUEUE_BATCH_POLICY_REFUSED
                | QUEUE_CLAIMED_FIX_STILL_RED
                | QUEUE_FILTER_MATCHES_NO_TESTS
                | PROVISIONAL_UNPROVABLE
                | SCOPED_TEST_RUST_TOOL_BUILD_FAILED,
            ) => r.source_or_policy += 1,
            Some(code)
                if matches!(
                    code.split_once(':'),
                    Some(("policy_refused" | QUEUE_RELEASE_BUILD_FAILED, suffix)) if !suffix.is_empty()
                ) =>
            {
                r.source_or_policy += 1;
            }
            _ => r.other_unknown += 1,
        }
    }

    fn into_health(self, future_window: bool) -> ScorecardQueueHealth {
        let gate_wall = durations(&self.gate_wall);
        ScorecardQueueHealth {
            future_window,
            timing_eligible: gate_wall.samples + self.missing_timing,
            gate_wall,
            pre_admission: self.pre_admission,
            missing_timing: self.missing_timing,
            refusals: self.refusals,
        }
    }
}

fn is_queued_refusal(refusal: Option<&str>) -> bool {
    matches!(
        refusal,
        Some(
            QUEUE_CONFLICTS_WITH_ROLLING
                | QUEUE_COMPILE_CONFLICT
                | PROVISIONAL_UNPROVABLE
                | PROVISIONAL_PROBE_INCONCLUSIVE
                | QUEUE_FILTER_DERIVATION_FAILED
                | QUEUE_TIP_READ_TIMEOUT
                | QUEUE_FILTER_MATCHES_NO_TESTS
                | SCOPED_TEST_RUST_TOOL_BUILD_FAILED
                | TOOL_BUILD_INFRASTRUCTURE
        ),
    )
}

/// The scorecard of the `days` before `to` (exclusive). `projects`
/// restricts the rows (the hub line is daemon-wide and always present);
/// `harness` marks the RSI project and lists it first.
///
/// # Errors
/// A persistence error.
pub fn weekly_scorecard(
    store: &mut Store,
    to: DateTime<Utc>,
    days: u32,
    projects: Option<&[Uuid]>,
    harness: Option<Uuid>,
) -> Result<WeeklyScorecard> {
    weekly_scorecard_with(
        store,
        to,
        days,
        projects,
        harness,
        ScorecardLimits::default(),
    )
}

/// [`Self::weekly_scorecard`] with explicit row caps.
///
/// # Errors
/// A persistence error.
pub fn weekly_scorecard_with(
    store: &mut Store,
    to: DateTime<Utc>,
    days: u32,
    projects: Option<&[Uuid]>,
    harness: Option<Uuid>,
    limits: ScorecardLimits,
) -> Result<WeeklyScorecard> {
    edition(store, to, days, projects, harness, limits, Utc::now())
}

fn edition(
    store: &mut Store,
    to: DateTime<Utc>,
    days: u32,
    projects: Option<&[Uuid]>,
    harness: Option<Uuid>,
    limits: ScorecardLimits,
    now: DateTime<Utc>,
) -> Result<WeeklyScorecard> {
    let from = to - Duration::days(i64::from(days));
    let (from_text, to_text) = (timestamp(from), timestamp(to));
    let mut reasons: Vec<String> = vec![];

    let mut listed: Vec<(Uuid, String)> = vec![];
    {
        let mut stmt = store.conn.prepare(PROJECTS_SQL)?;
        let rows = stmt.query_map(params![limits.projects as i64 + 1], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for (seen, row) in rows.enumerate() {
            if seen == limits.projects {
                reasons.push("projects".into());
                break;
            }
            let (id, name) = row?;
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            if projects.is_none_or(|wanted| wanted.contains(&id)) {
                listed.push((id, name));
            }
        }
    }

    let mut queue: HashMap<String, QueueAcc> = HashMap::new();
    let harness_key = harness.map(|id| id.to_string());
    let mut queue_health = QueueHealthAcc::default();
    {
        let mut stmt = store.conn.prepare(QUEUE_SQL)?;
        let mut rows = stmt.query(params![from_text, to_text, limits.queue_entries as i64 + 1])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == limits.queue_entries {
                reasons.push("queue_entries".into());
                break;
            }
            seen += 1;
            let project: String = row.get(0)?;
            let state: String = row.get(1)?;
            let refusal: Option<String> = row.get(2)?;
            let issue: Option<i64> = row.get(3)?;
            let enqueued: String = row.get(4)?;
            let admitted: Option<String> = row.get(5)?;
            let finished: String = row.get(6)?;
            if harness_key.as_deref() == Some(project.as_str())
                && row.get::<_, String>(7)? == RollingQueueGate::Rsi.as_str()
            {
                queue_health.record(
                    &state,
                    refusal.as_deref(),
                    row.get(8)?,
                    admitted.as_deref(),
                    &finished,
                );
            }
            let acc = queue.entry(project).or_default();
            match state.as_str() {
                "published" => {
                    acc.landings += 1;
                    if let (Some(enqueued), Some(finished)) = (parse(&enqueued), parse(&finished))
                        && finished >= enqueued
                    {
                        acc.publication_lead_times
                            .push((finished - enqueued).as_seconds_f64());
                    }
                    if let Some(issue) = issue {
                        acc.landed.insert(issue);
                    }
                }
                "superseded" => {
                    acc.withdrawn += 1;
                    continue;
                }
                _ => {
                    acc.refusals += 1;
                    *acc.causes
                        .entry(refusal.unwrap_or_else(|| "unknown".into()))
                        .or_default() += 1;
                }
            }
            if let Some(admitted) = admitted {
                if let Some(wait) = seconds_between(&enqueued, &admitted) {
                    acc.waits.push(wait);
                }
                if let Some(gate) = seconds_between(&admitted, &finished) {
                    acc.gates.push(gate);
                }
            }
        }
    }

    let mut queue_health = Some(queue_health.into_health(to > now));
    let mut rows = Vec::with_capacity(listed.len());
    for (id, name) in listed {
        let key = id.to_string();
        let (opened, closed, cancelled, events): (u64, u64, u64, u64) = store.conn.query_row(
            ISSUE_EVENTS_SQL,
            params![key, from_text, to_text, limits.issue_events as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        if events >= limits.issue_events as u64 {
            reasons.push(format!("issue_events:{name}"));
        }
        let (reviews_accepted, reviews_changes) = store.project_review_verdicts(id, from, to)?;
        let acc = queue.remove(&key).unwrap_or_default();
        let tokens = landed_tokens(store, id, &name, &acc.landed, limits, &mut reasons)?;
        let previous_tokens = if harness == Some(id) && days == SCORECARD_DEFAULT_DAYS {
            let start = timestamp(from - Duration::days(i64::from(days)));
            let landed = published_issues(store, id, &start, &from_text, limits, &mut reasons)?;
            let label = format!("previous:{name}");
            Some(landed_tokens(
                store,
                id,
                &label,
                &landed,
                limits,
                &mut reasons,
            )?)
        } else {
            None
        };
        let (manager_turns, manager_sessions) =
            manager_turns(store, id, &name, &from_text, &to_text, limits, &mut reasons)?;
        rows.push(ScorecardProjectRow {
            project_id: id,
            name,
            is_harness: harness == Some(id),
            issues_opened: opened,
            issues_closed: closed,
            issues_cancelled: cancelled,
            reviews_accepted: reviews_accepted.max(0).unsigned_abs(),
            reviews_changes_requested: reviews_changes.max(0).unsigned_abs(),
            landings: acc.landings,
            landed_issues: acc.landed.len() as u64,
            refusals: acc.refusals,
            refusals_by_cause: acc.causes,
            withdrawn: acc.withdrawn,
            queue_wait: durations(&acc.waits),
            gate_wall: durations(&acc.gates),
            publication_lead_time: Some(durations(&acc.publication_lead_times)),
            rolling_qa: (harness == Some(id) && days == SCORECARD_DEFAULT_DAYS)
                .then(|| rolling_qa::read(&mut store.conn, id, from, to, now)),
            latest_qa_green: if harness == Some(id) {
                store.rolling_qa_green_for_project(id)?
            } else {
                None
            },
            queue_health: if harness == Some(id) {
                queue_health.take()
            } else {
                None
            },
            tokens,
            previous_tokens,
            manager_turns,
            manager_sessions,
        });
    }
    rows.sort_by(|left, right| {
        right
            .is_harness
            .cmp(&left.is_harness)
            .then_with(|| right.landings.cmp(&left.landings))
            .then_with(|| right.issues_closed.cmp(&left.issues_closed))
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut hub = hub(store, &from_text, &to_text, limits, &mut reasons)?;
    hub.disk_holds = Some(disk_holds(store, &from_text, &to_text, to > now)?);
    hub.operator_todos = Some(operator_todos(store, &from_text, &to_text)?);
    let mut card = WeeklyScorecard {
        from,
        to,
        days,
        rows,
        hub,
        columns: scorecard_columns(),
        incomplete_reasons: reasons,
        markdown: String::new(),
    };
    card.markdown = render_markdown(&card);
    Ok(card)
}

fn published_issues(
    store: &Store,
    project: Uuid,
    from: &str,
    to: &str,
    limits: ScorecardLimits,
    reasons: &mut Vec<String>,
) -> Result<BTreeSet<i64>> {
    let mut stmt = store.conn.prepare(PUBLISHED_ISSUES_SQL)?;
    let mut rows = stmt.query(params![
        project.to_string(),
        from,
        to,
        limits.queue_entries as i64 + 1
    ])?;
    let mut landed = BTreeSet::new();
    let mut seen = 0;
    while let Some(row) = rows.next()? {
        if seen == limits.queue_entries {
            reasons.push("previous_queue_entries".into());
            break;
        }
        seen += 1;
        landed.insert(row.get(0)?);
    }
    Ok(landed)
}

fn disk_holds(store: &Store, from: &str, to: &str, future: bool) -> Result<ScorecardDiskHolds> {
    let (jobs, covered): (u64, bool) =
        store
            .conn
            .query_row(DISK_HOLDS_SQL, params![from, to], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
    Ok(ScorecardDiskHolds {
        jobs,
        complete: covered && !future,
    })
}

fn operator_todos(store: &Store, from: &str, to: &str) -> Result<ScorecardOperatorTodos> {
    Ok(store
        .conn
        .query_row(OPERATOR_TODOS_SQL, params![from, to], |row| {
            Ok(ScorecardOperatorTodos {
                raised_by_agents: row.get(0)?,
                raised_otherwise: row.get(1)?,
                open_at_cutoff: row.get(2)?,
            })
        })?)
}

/// Token usage of the sessions bound to `landed` (display numbers) in
/// `project`.
fn landed_tokens(
    store: &Store,
    project: Uuid,
    name: &str,
    landed: &BTreeSet<i64>,
    limits: ScorecardLimits,
    reasons: &mut Vec<String>,
) -> Result<ScorecardTokens> {
    let mut tokens = ScorecardTokens::default();
    if landed.is_empty() {
        return Ok(tokens);
    }
    let key = project.to_string();
    let numbers = serde_json::to_string(&landed.iter().collect::<Vec<_>>())?;
    let issue_ids: Vec<String> = store
        .conn
        .prepare(LANDED_ISSUE_IDS_SQL)?
        .query_map(params![key, numbers], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut bound_issues: BTreeSet<String> = BTreeSet::new();
    let mut sessions: BTreeSet<String> = BTreeSet::new();
    if !issue_ids.is_empty() {
        let ids = serde_json::to_string(&issue_ids)?;
        let mut stmt = store.conn.prepare(BOUND_SESSIONS_SQL)?;
        let mut rows = stmt.query(params![key, ids, limits.bound_sessions as i64 + 1])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == limits.bound_sessions {
                reasons.push(format!("bound_sessions:{name}"));
                break;
            }
            seen += 1;
            bound_issues.insert(row.get::<_, String>(0)?);
            sessions.insert(row.get::<_, String>(1)?);
        }
    }
    tokens.landed_issues_bound = bound_issues.len() as u64;
    tokens.landed_issues_unbound = (landed.len() as u64).saturating_sub(tokens.landed_issues_bound);
    if sessions.is_empty() {
        return Ok(tokens);
    }
    let ids = serde_json::to_string(&sessions)?;
    let (count, input, output, creation, read): (u64, i64, i64, i64, i64) = store.conn.query_row(
        LINEAGE_TOKENS_SQL,
        params![ids, limits.lineage_depth as i64, key],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    let unsigned = |value: i64| u64::try_from(value).unwrap_or_default();
    tokens.sessions = count;
    tokens.input_tokens = unsigned(input);
    tokens.output_tokens = unsigned(output);
    tokens.cache_creation_tokens = unsigned(creation);
    tokens.cache_read_tokens = unsigned(read);
    tokens.per_landed_issue =
        (tokens.landed_issues_bound > 0).then(|| tokens.total() / tokens.landed_issues_bound);
    Ok(tokens)
}

/// Foreground turns of `project`'s manager seats in the window, and the
/// number of seat sessions; `None` turns when the seat list was capped.
fn manager_turns(
    store: &Store,
    project: Uuid,
    name: &str,
    from: &str,
    to: &str,
    limits: ScorecardLimits,
    reasons: &mut Vec<String>,
) -> Result<(Option<u64>, u64)> {
    let anchors: Vec<String> = store
        .conn
        .prepare(MANAGER_ANCHORS_SQL)?
        .query_map(params![project.to_string(), from], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut seats: BTreeSet<Uuid> = BTreeSet::new();
    for anchor in anchors {
        let Ok(anchor) = Uuid::parse_str(&anchor) else {
            continue;
        };
        seats.extend(store.manager_lineage_hops(anchor, project));
    }
    let count = seats.len() as u64;
    if seats.len() > limits.manager_sessions {
        reasons.push(format!("manager_sessions:{name}"));
        return Ok((None, count));
    }
    if seats.is_empty() {
        return Ok((Some(0), 0));
    }
    let ids = serde_json::to_string(&seats.iter().map(Uuid::to_string).collect::<Vec<_>>())?;
    let turns: u64 = store
        .conn
        .query_row(MANAGER_TURNS_SQL, params![ids, from, to], |row| row.get(0))?;
    Ok((Some(turns), count))
}

/// Daemon-wide restarts, deploys and incidents in the window.
fn hub(
    store: &Store,
    from: &str,
    to: &str,
    limits: ScorecardLimits,
    reasons: &mut Vec<String>,
) -> Result<ScorecardHub> {
    let mut hub = ScorecardHub::default();
    let in_window = |at: &Option<String>| at.as_deref().is_some_and(|at| at >= from && at < to);
    {
        let mut stmt = store.conn.prepare(DEPLOYS_SQL)?;
        let mut rows = stmt.query(params![from, to, limits.deploys as i64 + 1])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == limits.deploys {
                reasons.push("deploys".into());
                break;
            }
            seen += 1;
            let state: String = row.get(0)?;
            let reason: Option<String> = row.get(1)?;
            let restarted: Option<String> = row.get(2)?;
            let settled: Option<String> = row.get(3)?;
            if in_window(&restarted) {
                hub.deploy_restarts += 1;
            }
            if !in_window(&settled) {
                continue;
            }
            match state.as_str() {
                "succeeded" => hub.deploys_succeeded += 1,
                "failed" | "timed_out" => {
                    if state == "failed" {
                        hub.deploys_failed += 1;
                    } else {
                        hub.deploys_timed_out += 1;
                    }
                    *hub.deploy_failures_by_reason
                        .entry(deploy_reason_key(reason.as_deref()))
                        .or_default() += 1;
                }
                _ => {}
            }
        }
    }
    hub.watchdog_restarts = store
        .conn
        .query_row(WATCHDOG_SQL, params![from, to], |row| row.get(0))?;
    hub.forced_shutdowns =
        store
            .conn
            .query_row(FORCED_SHUTDOWNS_SQL, params![from, to], |row| row.get(0))?;
    hub.restarts_lower_bound = hub.deploy_restarts + hub.watchdog_restarts;
    hub.incidents =
        hub.deploys_failed + hub.deploys_timed_out + hub.watchdog_restarts + hub.forced_shutdowns;
    Ok(hub)
}

/// Fill the hub's daemon restarts and crash stops from the daemon lifecycle
/// journal (`daemon-lifecycle.jsonl` beside the socket, its newest 64
/// records). Both stay `None` unless the journal reaches back to `from`: a
/// trimmed journal cannot say what happened before its oldest record.
pub fn apply_restart_journal(
    hub: &mut ScorecardHub,
    records: &[crate::daemon_lifecycle::JournalRecord],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) {
    use crate::daemon_lifecycle::{
        HOST_REBOOT_UNCLEAN_REASON, JournalRecord, UNRECORDED_REASON, stops_from_journal,
    };
    let at = |record: &JournalRecord| match record {
        JournalRecord::Start { at, .. } | JournalRecord::Stop { at, .. } => parse(at),
    };
    let in_window = |at: DateTime<Utc>| at >= from && at < to;
    let starts = records
        .iter()
        .filter(|record| matches!(record, JournalRecord::Start { .. }))
        .filter_map(at)
        .filter(|at| in_window(*at))
        .count() as u64;
    hub.restarts_lower_bound = hub.restarts_lower_bound.max(starts);
    if !records
        .iter()
        .filter_map(at)
        .min()
        .is_some_and(|oldest| oldest <= from)
    {
        return;
    }
    let crashes = stops_from_journal(records)
        .iter()
        .filter(|stop| {
            (stop.reason == UNRECORDED_REASON || stop.reason == HOST_REBOOT_UNCLEAN_REASON)
                && in_window(stop.stopped_at)
        })
        .count() as u64;
    hub.daemon_restarts = Some(starts);
    hub.crash_stops = Some(crashes);
    hub.incidents += crashes;
}

/// The operator read (`GetWeeklyScorecard`): every project, or the one named.
///
/// # Errors
/// `scorecard_invalid_request` or a persistence error.
pub fn operator_scorecard(
    store: &mut Store,
    params: &GetWeeklyScorecardParams,
    now: DateTime<Utc>,
    harness: Option<Uuid>,
    journal: &[crate::daemon_lifecycle::JournalRecord],
) -> Result<WeeklyScorecard> {
    params.validate().map_err(invalid)?;
    let only = params.project_id.map(|id| vec![id]);
    let mut card = edition(
        store,
        params.until.unwrap_or(now),
        params.window_days(),
        only.as_deref(),
        harness,
        ScorecardLimits::default(),
        now,
    )?;
    apply_restart_journal(&mut card.hub, journal, card.from, card.to);
    card.markdown = render_markdown(&card);
    Ok(card)
}

/// The agent read (`AgentGetScorecard`) for `caller`: its own project plus
/// every project in its portfolio seat's grant, without the operator-only
/// deploy-failure reasons.
///
/// # Errors
/// `scorecard_invalid_request`, `scorecard_caller_unavailable`,
/// `scorecard_not_authorized`, or a persistence error.
pub fn agent_scorecard(
    store: &mut Store,
    caller: Uuid,
    request: &GetWeeklyScorecardParams,
    now: DateTime<Utc>,
    harness: Option<Uuid>,
    journal: &[crate::daemon_lifecycle::JournalRecord],
) -> Result<WeeklyScorecard> {
    request.validate().map_err(invalid)?;
    let mut visible: Vec<Uuid> = store
        .get_session(caller)?
        .and_then(|row| row.project_id)
        .into_iter()
        .collect();
    for project in store
        .portfolio_seat_grant(caller)?
        .map(|grant| grant.project_ids)
        .unwrap_or_default()
    {
        if !visible.contains(&project) {
            visible.push(project);
        }
    }
    if visible.is_empty() {
        return Err(invalid(SCORECARD_CALLER_UNAVAILABLE));
    }
    if let Some(project) = request.project_id {
        if !visible.contains(&project) {
            return Err(invalid(SCORECARD_NOT_AUTHORIZED));
        }
        visible = vec![project];
    }
    let mut card = edition(
        store,
        request.until.unwrap_or(now),
        request.window_days(),
        Some(&visible),
        harness,
        ScorecardLimits::default(),
        now,
    )?;
    apply_restart_journal(&mut card.hub, journal, card.from, card.to);
    card.hub.deploy_failures_by_reason.clear();
    card.markdown = render_markdown(&card);
    Ok(card)
}

/// The daemon's entry: the operator read when `caller` is `None`, else the
/// agent read for `caller`, with the RSI row resolved from `harness_root`.
///
/// # Errors
/// See [`operator_scorecard`] and [`agent_scorecard`].
pub fn read(
    store: &mut Store,
    caller: Option<Uuid>,
    params: &GetWeeklyScorecardParams,
    harness_root: Option<&std::path::Path>,
    journal: &[crate::daemon_lifecycle::JournalRecord],
) -> Result<WeeklyScorecard> {
    let projects = store.load_projects()?;
    let harness = crate::harness_project::resolve_harness_project(&projects, harness_root);
    let now = Utc::now();
    match caller {
        None => operator_scorecard(store, params, now, harness, journal),
        Some(caller) => agent_scorecard(store, caller, params, now, harness, journal),
    }
}

fn invalid(code: &str) -> crate::error::DaemonError {
    crate::error::DaemonError::InvalidParam(code.into())
}

#[cfg(test)]
#[path = "scorecard_tests.rs"]
mod tests;
