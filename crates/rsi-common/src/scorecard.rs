//! #5232 (part 1 of #5231): the weekly scorecard of RSI's delivery, one row
//! per registered project, computed from daemon data with no manual entry.
//!
//! The operator reads it through `GetWeeklyScorecard` (and the Global
//! Dashboard's scorecard view, `rsi scorecard`); a session reads the projects
//! it may see through `AgentGetScorecard`. Both carry one Markdown edition
//! ([`render_markdown`]) so a manager can paste it into a report.
//!
//! Every column names its source table on its field below and in
//! [`SCORECARD_COLUMNS`]. A metric with no durable source is `None` (rendered
//! `n/a`), never `0`. Contract: `docs/agents/rsid-rpc-contracts.md`
//! ("Weekly scorecard").
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use uuid::Uuid;

/// The window when `days` is omitted.
pub const SCORECARD_DEFAULT_DAYS: u32 = 7;
/// #5264: the share of landed Issues that must have a bound session before tokens per landed Issue is graded.
pub const SCORECARD_MIN_TOKEN_COVERAGE_PERCENT: u64 = 80;
pub const ROLLING_QA_WINDOW_NANOS: u64 = 7 * 24 * 3600 * 1_000_000_000;
/// The widest window one read may ask for.
pub const SCORECARD_MAX_DAYS: u32 = 31;
/// Refusal: `days` outside `1..=31` or a nil `project_id`.
pub const SCORECARD_INVALID_REQUEST: &str = "scorecard_invalid_request";
/// Refusal (agent read): `project_id` names a project outside the caller's view.
pub const SCORECARD_NOT_AUTHORIZED: &str = "scorecard_not_authorized";
/// Refusal (agent read): the caller is not a live session in a project.
pub const SCORECARD_CALLER_UNAVAILABLE: &str = "scorecard_caller_unavailable";

/// Params of `GetWeeklyScorecard` and of the agent read `AgentGetScorecard`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetWeeklyScorecardParams {
    /// Window length in days, 1..=31; default 7.
    #[serde(default)]
    pub days: Option<u32>,
    /// Only this project's row (the hub line is always included).
    #[serde(default)]
    pub project_id: Option<Uuid>,
    /// Exclusive end of the window; default now. Reproduces an edition.
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
}

/// The agent read takes the operator read's params.
pub type AgentGetScorecardRequestV1 = GetWeeklyScorecardParams;

impl GetWeeklyScorecardParams {
    /// The window length after defaulting.
    #[must_use]
    pub fn window_days(&self) -> u32 {
        self.days.unwrap_or(SCORECARD_DEFAULT_DAYS)
    }

    /// Decode RPC params; `null` is the default.
    ///
    /// # Errors
    /// [`SCORECARD_INVALID_REQUEST`] for params that do not decode.
    pub fn from_rpc(value: &serde_json::Value) -> Result<Self, &'static str> {
        if value.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(value.clone()).map_err(|_| SCORECARD_INVALID_REQUEST)
    }

    /// # Errors
    /// [`SCORECARD_INVALID_REQUEST`] for `days` outside `1..=31` or a nil
    /// `project_id`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=SCORECARD_MAX_DAYS).contains(&self.window_days())
            || self.project_id.is_some_and(|id| id.is_nil())
        {
            return Err(SCORECARD_INVALID_REQUEST);
        }
        Ok(())
    }
}

/// Median and p90 (nearest rank) of a duration sample, in seconds. `None`
/// when the window holds no sample.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScorecardDurations {
    pub samples: u64,
    pub median_secs: Option<f64>,
    pub p90_secs: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScorecardQueueHealth {
    pub future_window: bool,
    pub gate_wall: ScorecardDurations,
    pub timing_eligible: u64,
    pub pre_admission: u64,
    pub missing_timing: u64,
    pub refusals: ScorecardQueueRefusals,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardQueueRefusals {
    pub settled: u64,
    pub withdrawn: u64,
    pub infrastructure: u64,
    pub rolling_base_red: u64,
    pub external_tip_movement: u64,
    pub proved_flake: u64,
    pub source_or_policy: u64,
    pub unknown_conflict: u64,
    pub other_unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardRollingQa {
    pub window_nanos: u64,
    pub green_nanos: u64,
    pub red_nanos: u64,
    pub pending_nanos: u64,
    pub unknown_nanos: u64,
    pub reasons: Vec<ScorecardQaGap>,
    pub proofs: Vec<ScorecardQaProof>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScorecardQaGap {
    OpeningTipUnknown,
    PublicationHistory,
    ConflictingVerdicts,
    NoVerifiedVerdict,
    FutureWindow,
    RowLimit,
    SqlBudget,
    EvidenceUnavailable,
}

impl ScorecardQaGap {
    fn label(self) -> &'static str {
        match self {
            Self::OpeningTipUnknown => "opening tip unknown",
            Self::PublicationHistory => "publication history gap",
            Self::ConflictingVerdicts => "conflicting verdicts",
            Self::NoVerifiedVerdict => "no verified verdict",
            Self::FutureWindow => "end is in the future",
            Self::RowLimit => "evidence row limit",
            Self::SqlBudget => "evidence SQL budget",
            Self::EvidenceUnavailable => "evidence unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScorecardQaVerdict {
    Green,
    Red,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScorecardQaSource {
    QueueEvent(i64),
    CloudSweep,
    CloudSweepSettled(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardQaProof {
    pub from: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub tested_sha: String,
    pub verdict_at: DateTime<Utc>,
    pub verdict: ScorecardQaVerdict,
    pub job_id: Option<Uuid>,
    pub source: ScorecardQaSource,
}

/// Provider token usage of the sessions bound to the Issues that landed in
/// the window. Sources: `rolling_queue_entries` (published, `issue`) names
/// the landed Issues; `harness_manager_v2_operations` (`lifecycle_action`
/// with `payload_json.issue_binding.issue_id`) names the sessions launched
/// for them; `sessions.continued_from` adds their rotation successors; the
/// `sessions.total_*_tokens` columns are the lifetime provider totals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardTokens {
    /// Landed Issues with at least one bound session.
    pub landed_issues_bound: u64,
    /// Landed Issues no session was launched for (landed by a manager or an
    /// unbound worker): their cost is not attributable.
    pub landed_issues_unbound: u64,
    /// Distinct sessions summed (bound sessions plus rotation successors).
    pub sessions: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    /// All four token kinds over `landed_issues_bound`; `None` when no
    /// landed Issue had a bound session.
    pub per_landed_issue: Option<u64>,
}

impl ScorecardTokens {
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_creation_tokens)
            .saturating_add(self.cache_read_tokens)
    }
}

/// One project's row.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScorecardProjectRow {
    /// `projects.id`.
    pub project_id: Uuid,
    /// `projects.name`.
    pub name: String,
    /// The project whose path is the daemon's own harness checkout (RSI).
    pub is_harness: bool,
    /// `issue_events` `created` in the window (distinct Issues).
    pub issues_opened: u64,
    /// `issue_events` `status_updated` to `Closed` in the window (distinct Issues).
    pub issues_closed: u64,
    /// `issue_events` `status_updated` to `Cancelled` in the window (distinct Issues).
    pub issues_cancelled: u64,
    // #8349: review receipts in the window; the Issue counts above exclude review Issues.
    #[serde(default)]
    pub reviews_accepted: u64,
    #[serde(default)]
    pub reviews_changes_requested: u64,
    /// `rolling_queue_entries` settled `published` in the window.
    pub landings: u64,
    /// Distinct `rolling_queue_entries.issue` among those landings.
    pub landed_issues: u64,
    /// `rolling_queue_entries` settled `refused` or `failed` in the window.
    pub refusals: u64,
    /// Those refusals by `outcome_json.refusal` (`unknown` when absent).
    pub refusals_by_cause: BTreeMap<String, u64>,
    /// `rolling_queue_entries` settled `superseded` (cancelled or replaced by
    /// a newer source): withdrawals, not refusals.
    pub withdrawn: u64,
    /// `admitted_at - enqueued_at` of entries settled in the window.
    pub queue_wait: ScorecardDurations,
    /// `finished_at - admitted_at` of entries settled in the window
    /// (published, refused or failed; bisection included).
    pub gate_wall: ScorecardDurations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_lead_time: Option<ScorecardDurations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_qa: Option<ScorecardRollingQa>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_qa_green: Option<crate::rolling_queue::RollingQaGreenV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_health: Option<ScorecardQueueHealth>,
    pub tokens: ScorecardTokens,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_tokens: Option<ScorecardTokens>,
    /// Foreground provider turns (`model_invocations`, `session_lifecycle`)
    /// of the project's manager seats in the window: the sessions of the
    /// current appointment (`harness_manager_scopes`) and of appointments
    /// retired in the window (`harness_manager_retired_appointments`),
    /// followed through their published rotation lineage. `None` when the
    /// read was capped.
    pub manager_turns: Option<u64>,
    /// Seat sessions those turns were counted over.
    pub manager_sessions: u64,
}

impl ScorecardProjectRow {
    /// Nothing happened in the window.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.issues_opened == 0
            && self.issues_closed == 0
            && self.issues_cancelled == 0
            && self.reviews_accepted == 0
            && self.reviews_changes_requested == 0
            && self.landings == 0
            && self.refusals == 0
            && self.withdrawn == 0
            && self.manager_turns.unwrap_or(0) == 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardDiskHolds {
    pub jobs: u64,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardOperatorTodos {
    pub raised_by_agents: u64,
    pub raised_otherwise: u64,
    pub open_at_cutoff: u64,
}

/// Daemon-wide reliability: one daemon serves every project, so restarts and
/// deploys are one hub line, not per-project numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardHub {
    /// Every daemon start in the window, from the daemon lifecycle journal
    /// (`daemon-lifecycle.jsonl` beside the socket, its newest 64 records).
    /// `None` when the journal does not reach back to the window start: it
    /// is trimmed, and nothing else records a manual or crash restart. See
    /// `restarts_lower_bound`.
    pub daemon_restarts: Option<u64>,
    /// The most of `deploy_restarts + watchdog_restarts` and the journal's
    /// starts in the window.
    pub restarts_lower_bound: u64,
    /// `agent_deploys` whose `restarted_at` is in the window.
    pub deploy_restarts: u64,
    /// `daemon_restart_records` observed in the window (watchdog trips).
    pub watchdog_restarts: u64,
    /// `friction_events` `forced_shutdown:*` in the window (shutdowns past
    /// the supervisor grace).
    pub forced_shutdowns: u64,
    /// Stops the lifecycle journal holds no reason for (a crash or SIGKILL)
    /// in the window; `None` under the same coverage rule as `daemon_restarts`.
    pub crash_stops: Option<u64>,
    /// `agent_deploys` settled `succeeded` in the window.
    pub deploys_succeeded: u64,
    /// `agent_deploys` settled `failed` in the window.
    pub deploys_failed: u64,
    /// `agent_deploys` settled `timed_out` in the window.
    pub deploys_timed_out: u64,
    /// `deploys_failed + deploys_timed_out + watchdog_restarts + forced_shutdowns`,
    /// plus `crash_stops` when known.
    pub incidents: u64,
    /// Failed and timed-out deploys by the leading token of
    /// `agent_deploys.reason`. Operator read only: the agent read omits it.
    pub deploy_failures_by_reason: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_holds: Option<ScorecardDiskHolds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_todos: Option<ScorecardOperatorTodos>,
}

/// What a column means and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorecardColumn {
    pub key: String,
    pub source: String,
    pub note: String,
}

/// One edition.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WeeklyScorecard {
    /// Inclusive start of the window.
    pub from: DateTime<Utc>,
    /// Exclusive end of the window.
    pub to: DateTime<Utc>,
    pub days: u32,
    /// The harness project first, then by landings, Issues closed and name.
    pub rows: Vec<ScorecardProjectRow>,
    pub hub: ScorecardHub,
    pub columns: Vec<ScorecardColumn>,
    /// Non-empty when a capped read stopped early; the named numbers are a
    /// lower bound.
    pub incomplete_reasons: Vec<String>,
    /// [`render_markdown`] of this edition.
    pub markdown: String,
}

/// `(key, source, note)` of every column, in table order.
pub const SCORECARD_COLUMNS: &[(&str, &str, &str)] = &[
    (
        "issues_closed",
        "issue_events (status_updated -> Closed)",
        "distinct work Issues closed in the window; opened = distinct `created` events; Issues labelled `review` are excluded unless `operator-request`",
    ),
    (
        "reviews_accepted",
        "manager_review_receipts (created_at in the window)",
        "accepted / changes requested (an accepted receipt with a blocking finding is changes); only assignments created at most 7 days before the window are read, so a later answer to an older one is not counted",
    ),
    (
        "landings",
        "rolling_queue_entries (published)",
        "merge-queue publications only; a commit pushed to rolling outside the queue is not counted",
    ),
    (
        "refusals",
        "rolling_queue_entries (refused, failed; outcome_json.refusal)",
        "by cause; superseded entries are withdrawals and counted apart",
    ),
    (
        "queue_wait",
        "rolling_queue_entries (enqueued_at -> admitted_at)",
        "entries settled in the window that were admitted; p50/p90 nearest rank",
    ),
    (
        "gate_wall",
        "rolling_queue_entries (admitted_at -> finished_at)",
        "batch gate plus any bisection, same entries as queue_wait",
    ),
    (
        "publication_lead_time",
        "rolling_queue_entries (enqueued_at -> finished_at, published)",
        "one sample per published entry with valid ordered timestamps; finished_at records queue confirmation; p50/p90 nearest rank",
    ),
    (
        "tokens_per_landed_issue",
        "rolling_queue_entries.issue -> harness_manager_v2_operations (issue_binding) -> sessions (+ continued_from) total_*_tokens",
        "lifetime input + output + cache creation + cache read tokens of the bound sessions over landed Issues that had one; cache reads dominate",
    ),
    (
        "manager_turns",
        "harness_manager_scopes + harness_manager_retired_appointments -> rotation lineage -> model_invocations",
        "foreground session_lifecycle turns of project manager seats; portfolio and global seats are not project rows",
    ),
    (
        "daemon_restarts",
        "daemon-lifecycle.jsonl starts; agent_deploys (restarted_at) + daemon_restart_records as the floor",
        "exact only when the journal (trimmed to its newest 64 records) reaches back to the window start, else a lower bound",
    ),
    (
        "deploy_incidents",
        "agent_deploys (failed, timed_out) + daemon_restart_records + friction_events (forced_shutdown:*) + daemon-lifecycle.jsonl crash stops",
        "hub-wide, not per project",
    ),
    (
        "disk_holds",
        "disk_reserve_job_holds (newest 1024 jobs) + disk_reserve_hours",
        "hub-wide distinct jobs held for disk space at any time in the window, a pending probe on an unmeasured filesystem excepted (#9365); a lower bound unless sampling began before the window and the ring reaches back to it; manual reclaims are not recorded",
    ),
    (
        "operator_todos",
        "operator_todos (created_at, added_by, closed_at)",
        "hub-wide to-dos raised in the window, a reopened item once; an approximation of operator interventions",
    ),
];

/// The column notes as wire rows.
#[must_use]
pub fn scorecard_columns() -> Vec<ScorecardColumn> {
    SCORECARD_COLUMNS
        .iter()
        .map(|(key, source, note)| ScorecardColumn {
            key: (*key).to_string(),
            source: (*source).to_string(),
            note: (*note).to_string(),
        })
        .collect()
}

/// `45s`, `12m`, `3.4h`, `2.1d`; `n/a` for no sample.
#[must_use]
pub fn format_duration(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds else {
        return "n/a".to_string();
    };
    let seconds = seconds.max(0.0);
    if seconds < 90.0 {
        format!("{seconds:.0}s")
    } else if seconds < 90.0 * 60.0 {
        format!("{:.0}m", seconds / 60.0)
    } else if seconds < 48.0 * 3600.0 {
        format!("{:.1}h", seconds / 3600.0)
    } else {
        format!("{:.1}d", seconds / 86400.0)
    }
}

/// `850`, `12.4k`, `3.1M`, `2.0B`; `n/a` for none.
#[must_use]
pub fn format_tokens(tokens: Option<u64>) -> String {
    let Some(tokens) = tokens else {
        return "n/a".to_string();
    };
    let value = tokens as f64;
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{:.1}k", value / 1e3)
    } else if tokens < 1_000_000_000 {
        format!("{:.1}M", value / 1e6)
    } else {
        format!("{:.1}B", value / 1e9)
    }
}

/// `p50 / p90` of a duration sample.
#[must_use]
pub fn format_durations(durations: &ScorecardDurations) -> String {
    if durations.samples == 0 {
        return "n/a".to_string();
    }
    format!(
        "{} / {}",
        format_duration(durations.median_secs),
        format_duration(durations.p90_secs)
    )
}

/// `per Issue (bound of landed)`, or `n/a (0 of N bound)`.
#[must_use]
pub fn format_tokens_per_issue(row: &ScorecardProjectRow) -> String {
    let tokens = &row.tokens;
    let landed = tokens.landed_issues_bound + tokens.landed_issues_unbound;
    if landed == 0 {
        return "n/a".to_string();
    }
    format!(
        "{} ({} of {landed} bound)",
        format_tokens(tokens.per_landed_issue),
        tokens.landed_issues_bound
    )
}

/// Refusal causes, most frequent first: `gate_failed 57, ...`.
#[must_use]
pub fn format_refusal_causes(causes: &BTreeMap<String, u64>) -> String {
    let mut sorted: Vec<(&String, &u64)> = causes.iter().collect();
    sorted.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
    sorted
        .into_iter()
        .map(|(cause, count)| format!("{cause} {count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn markdown_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn timestamp_label(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%MZ").to_string()
}

/// The hub line: restarts, deploys and incidents.
#[must_use]
pub fn format_hub(hub: &ScorecardHub) -> String {
    let restarts = match hub.daemon_restarts {
        Some(count) => count.to_string(),
        None => format!("at least {}", hub.restarts_lower_bound),
    };
    let crashes = hub
        .crash_stops
        .map(|count| format!(", {count} crash stops"))
        .unwrap_or_default();
    let mut line = format!(
        "daemon restarts {restarts} ({} deploy, {} watchdog; {} forced shutdowns{crashes}); deploys {} succeeded, {} failed, {} timed out; incidents {}",
        hub.deploy_restarts,
        hub.watchdog_restarts,
        hub.forced_shutdowns,
        hub.deploys_succeeded,
        hub.deploys_failed,
        hub.deploys_timed_out,
        hub.incidents
    );
    if !hub.deploy_failures_by_reason.is_empty() {
        let _ = write!(
            line,
            " (deploy failures: {})",
            format_refusal_causes(&hub.deploy_failures_by_reason)
        );
    }
    line
}

fn publication_lead_time_line(row: &ScorecardProjectRow, grade_edition: bool) -> String {
    let published = row.landings;
    let (timing, coverage, status) = match &row.publication_lead_time {
        Some(durations) => {
            let percentiles = durations.median_secs.zip(durations.p90_secs);
            let partial =
                durations.samples != published || (published > 0 && percentiles.is_none());
            let status = match percentiles {
                Some((p50, p90)) if grade_edition && !partial && durations.samples > 0 => {
                    if p50 <= 3600.0 && p90 <= 10800.0 {
                        "PASS"
                    } else {
                        "OVER TARGET"
                    }
                }
                _ => "UNGRADED",
            };
            let coverage = format!(
                "{} samples / {published} published{}",
                durations.samples,
                if partial { ", partial" } else { "" },
            );
            (format_durations(durations), coverage, status)
        }
        None => (
            "n/a".into(),
            format!("samples unavailable / {published} published"),
            "UNGRADED",
        ),
    };
    format!(
        "Enqueue to publication p50/p90: {timing} — {status}; {coverage}; 7-day targets ≤1h / ≤3h"
    )
}

fn rolling_qa_line(coverage: Option<&ScorecardRollingQa>, days: u32, stale: bool) -> String {
    let label = "Rolling full-QA coverage (daemon queue confirmation clock)";
    if days != SCORECARD_DEFAULT_DAYS {
        return format!("{label}: UNGRADED; select a 7-day edition");
    }
    let Some(coverage) = coverage else {
        return format!("{label}: UNGRADED; evidence unavailable");
    };
    let mut reasons: Vec<_> = coverage
        .reasons
        .iter()
        .map(|reason| reason.label())
        .collect();
    if stale {
        reasons.push("stale edition");
    }
    if coverage.unknown_nanos > 0 && reasons.is_empty() {
        reasons.push("unknown time");
    }
    if coverage.window_nanos != ROLLING_QA_WINDOW_NANOS {
        reasons.push("incomplete window");
    }
    let status = if !reasons.is_empty() {
        format!("UNGRADED (evidence floor; {})", reasons.join(", "))
    } else if coverage.green_nanos >= ROLLING_QA_WINDOW_NANOS * 9 / 10 {
        "PASS".into()
    } else {
        "BELOW TARGET".into()
    };
    let hours = |nanos: u64| nanos as f64 / 3_600_000_000_000.0;
    let percent = if !reasons.is_empty() {
        "unknown".to_string()
    } else {
        format!(
            "{:.2}%",
            100.0 * coverage.green_nanos as f64 / ROLLING_QA_WINDOW_NANOS as f64
        )
    };
    format!(
        "{label}: {percent} — {status}; {:.2}h green / 168h, {:.2}h pending, {:.2}h red, {:.2}h unknown; 7-day target ≥90%",
        hours(coverage.green_nanos),
        hours(coverage.pending_nanos),
        hours(coverage.red_nanos),
        hours(coverage.unknown_nanos),
    )
}

fn queue_health_lines(
    lines: &mut Vec<String>,
    health: Option<&ScorecardQueueHealth>,
    card: &WeeklyScorecard,
    stale: bool,
) {
    let gate_label = "Gate wall per admitted entry p50/p90";
    let refusal_label = "Non-change refusals";
    let Some(health) = health else {
        lines.push(format!("{gate_label}: UNGRADED; evidence unavailable"));
        lines.push(format!("{refusal_label}: UNGRADED; evidence unavailable"));
        return;
    };
    let edition_gap = if stale {
        Some("stale edition")
    } else if health.future_window {
        Some("future cutoff")
    } else if card.days != SCORECARD_DEFAULT_DAYS {
        Some("select a 7-day edition")
    } else if card.incomplete_reasons.iter().any(|r| r == "queue_entries") {
        Some("queue read capped")
    } else {
        None
    };
    let wall = &health.gate_wall;
    let gate_status = match (wall.median_secs, wall.p90_secs) {
        _ if edition_gap.is_some() => "UNGRADED",
        (Some(p50), Some(_))
            if wall.samples > 0
                && wall.samples == health.timing_eligible
                && health.missing_timing == 0 =>
        {
            if p50 <= 1200.0 {
                "PASS"
            } else {
                "OVER TARGET"
            }
        }
        _ => "UNGRADED",
    };
    lines.push(format!(
        "{gate_label}: {} — {gate_status} (target ≤20m)",
        format_durations(wall),
    ));
    let gap = edition_gap.map_or_else(String::new, |reason| format!("; {reason}"));
    let cutoff = card.to.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    lines.push(format!(
        "  {} / {} timed, {} pre-admission, {} missing; cutoff {cutoff}{gap}",
        wall.samples, health.timing_eligible, health.pre_admission, health.missing_timing,
    ));

    let r = &health.refusals;
    let known = r.infrastructure + r.rolling_base_red + r.external_tip_movement + r.proved_flake;
    let unknown = r.unknown_conflict + r.other_unknown;
    let upper = known + unknown;
    let (range, status) = if r.settled == 0 {
        ("n/a".into(), "UNGRADED")
    } else {
        let status = if edition_gap.is_some() {
            "UNGRADED"
        } else if u128::from(upper) * 10 <= u128::from(r.settled) {
            "PASS"
        } else if u128::from(known) * 10 > u128::from(r.settled) {
            "OVER TARGET"
        } else {
            "UNGRADED"
        };
        let percent = |n| n as f64 * 100.0 / r.settled as f64;
        (
            format!("{:.2}%–{:.2}%", percent(known), percent(upper)),
            status,
        )
    };
    lines.push(format!("{refusal_label}: {range} — {status} (target ≤10%)"));
    lines.push(format!(
        "  {known} known, {unknown} unknown ({} conflicts) / {} settled; {} withdrawn",
        r.unknown_conflict, r.settled, r.withdrawn,
    ));
    lines.push(format!(
        "  {} infra, {} rolling baseline red, {} external tip, {} proved flake, {} source/policy",
        r.infrastructure,
        r.rolling_base_red,
        r.external_tip_movement,
        r.proved_flake,
        r.source_or_policy,
    ));
}

fn issue_flow_line(card: &WeeklyScorecard, row: &ScorecardProjectRow, stale: bool) -> String {
    let capped = card
        .incomplete_reasons
        .iter()
        .any(|reason| *reason == format!("issue_events:{}", row.name));
    let future = row
        .queue_health
        .as_ref()
        .is_some_and(|health| health.future_window);
    let status = if stale || capped || future || card.days != SCORECARD_DEFAULT_DAYS {
        "UNGRADED"
    } else if row.issues_closed >= row.issues_opened {
        "PASS"
    } else {
        "BELOW TARGET"
    };
    format!(
        "Issues: {} closed / {} opened (distinct) — {status}; 7-day target closed ≥ opened",
        row.issues_closed, row.issues_opened
    )
}

fn token_trend_line(card: &WeeklyScorecard, row: &ScorecardProjectRow, stale: bool) -> String {
    let current = if row.tokens.landed_issues_bound + row.tokens.landed_issues_unbound == 0 {
        "n/a (0 of 0 bound)".to_string()
    } else {
        format_tokens_per_issue(row)
    };
    let previous = row
        .previous_tokens
        .as_ref()
        .and_then(|tokens| tokens.per_landed_issue);
    let evidence = [
        "queue_entries".to_string(),
        "previous_queue_entries".to_string(),
        format!("bound_sessions:{}", row.name),
        format!("bound_sessions:previous:{}", row.name),
    ];
    let capped = card
        .incomplete_reasons
        .iter()
        .any(|reason| evidence.contains(reason));
    let landed = row.tokens.landed_issues_bound + row.tokens.landed_issues_unbound;
    let thin = landed > 0
        && row.tokens.landed_issues_bound * 100 < landed * SCORECARD_MIN_TOKEN_COVERAGE_PERCENT;
    let status = match row.tokens.per_landed_issue.zip(previous) {
        _ if stale || capped || card.days != SCORECARD_DEFAULT_DAYS => "UNGRADED".to_string(),
        _ if thin => format!(
            "UNGRADED (coverage {} of {landed} Issues bound, need {SCORECARD_MIN_TOKEN_COVERAGE_PERCENT}%)",
            row.tokens.landed_issues_bound
        ),
        Some((now, before)) if now < before => "PASS".to_string(),
        Some(_) => "NOT DOWN".to_string(),
        None => "UNGRADED".to_string(),
    };
    format!(
        "Tokens per landed Issue: {current}; {} sessions; previous window {} — {status}; target trend down",
        row.tokens.sessions,
        format_tokens(previous)
    )
}

fn disk_hold_line(card: &WeeklyScorecard, stale: bool) -> String {
    let label = "Disk-held jobs (hub)";
    let tail = "7-day target 0; manual reclaims not recorded";
    let Some(holds) = card.hub.disk_holds else {
        return format!("{label}: n/a — UNGRADED; {tail}");
    };
    let status = if stale || card.days != SCORECARD_DEFAULT_DAYS {
        "UNGRADED"
    } else if holds.jobs > 0 {
        "OVER TARGET"
    } else if holds.complete {
        "PASS"
    } else {
        "UNGRADED"
    };
    let floor = if holds.complete { "" } else { "at least " };
    format!("{label}: {floor}{} — {status}; {tail}", holds.jobs)
}

fn operator_load_line(todos: Option<ScorecardOperatorTodos>) -> String {
    let label = "Operator to-dos raised (hub)";
    let tail = "target only the real gates (ungraded)";
    match todos {
        Some(todos) => format!(
            "{label}: {} by agents, {} by the daemon or operator; {} open at the cutoff; {tail}",
            todos.raised_by_agents, todos.raised_otherwise, todos.open_at_cutoff
        ),
        None => format!("{label}: n/a; {tail}"),
    }
}

#[must_use]
pub fn health_line_passes(line: &str) -> Option<bool> {
    let status = line.split_once(" — ")?.1;
    if status.starts_with("PASS") {
        return Some(true);
    }
    ["OVER TARGET", "BELOW TARGET", "NOT DOWN"]
        .iter()
        .any(|miss| status.starts_with(miss))
        .then_some(false)
}

#[must_use]
pub fn health_card_lines(
    card: &WeeklyScorecard,
    snapshot: Option<&crate::global_dashboard::GlobalDashboard>,
    stale: bool,
    snapshot_stale: bool,
) -> Vec<String> {
    let mut lines = vec![format!(
        "RSI health{} — {} to {} ({} days, UTC; end exclusive)",
        if stale { " — STALE" } else { "" },
        card.from.format("%Y-%m-%d %H:%M:%S"),
        card.to.format("%Y-%m-%d %H:%M:%S"),
        card.days
    )];
    if let Some(row) = card.rows.iter().find(|row| row.is_harness) {
        let capped = !card.incomplete_reasons.is_empty();
        lines.push(publication_lead_time_line(
            row,
            !stale && !capped && card.days == SCORECARD_DEFAULT_DAYS,
        ));
        queue_health_lines(&mut lines, row.queue_health.as_ref(), card, stale);
        lines.push(issue_flow_line(card, row, stale));
        lines.push(format!(
            "Reviews: {} accepted / {} changes requested (not counted as Issues)",
            row.reviews_accepted, row.reviews_changes_requested
        ));
        lines.push(token_trend_line(card, row, stale));
        if capped {
            lines.push(format!(
                "CAPPED / UNGRADED: {}",
                card.incomplete_reasons.join(", ")
            ));
        }
        let qa = snapshot.and_then(|snapshot| {
            snapshot
                .projects
                .iter()
                .find(|project| project.id == row.project_id)
                .and_then(|project| project.rolling.as_ref())
                .and_then(|health| {
                    health
                        .qa_green_sha
                        .as_ref()
                        .map(|sha| (snapshot, health, sha))
                })
        });
        match qa {
            Some((snapshot, health, sha)) => lines.push(format!(
                "Latest full QA green: {sha}; receipt {} (dashboard as of {}{}; ungraded)",
                health
                    .qa_green_passed_at
                    .as_deref()
                    .unwrap_or("time unavailable"),
                snapshot.as_of.format("%Y-%m-%d %H:%M:%SZ"),
                if snapshot_stale { ", STALE" } else { "" }
            )),
            None => match &row.latest_qa_green {
                Some(green) => lines.push(format!(
                    "Latest full QA green: {}; receipt {} (scorecard read; ungraded)",
                    green.sha, green.passed_at
                )),
                None => lines.push("Latest full QA green: unavailable (ungraded)".into()),
            },
        }
        lines.push(rolling_qa_line(row.rolling_qa.as_ref(), card.days, stale));
    } else {
        lines.push("RSI project: unavailable (ungraded)".into());
    }
    lines.push(disk_hold_line(card, stale));
    lines.push(operator_load_line(card.hub.operator_todos));
    lines.push(String::new());
    lines
}

/// One Markdown edition: the project table, the refusal causes, the hub
/// line and the column sources. Idle projects are named on one line.
#[must_use]
pub fn render_markdown(card: &WeeklyScorecard) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## RSI weekly scorecard: {} to {} ({} days)\n",
        timestamp_label(card.from),
        timestamp_label(card.to),
        card.days
    );
    out.push_str(&health_card_lines(card, None, false, false).join("  \n"));
    out.push_str("\n");
    let (active, idle): (Vec<&ScorecardProjectRow>, Vec<&ScorecardProjectRow>) =
        card.rows.iter().partition(|row| !row.is_idle());
    if active.is_empty() {
        out.push_str("No project had activity in this window.\n");
    } else {
        out.push_str(
            "| Project | Issues closed (opened) | Reviews accepted / changes requested | Landings (Issues) | Refusals | Withdrawn | Queue wait p50 / p90 | Gate p50 / p90 | Tokens / landed Issue | Manager turns |\n",
        );
        out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for row in &active {
            let name = if row.is_harness {
                format!("{} (harness)", row.name)
            } else {
                row.name.clone()
            };
            let turns = row
                .manager_turns
                .map_or_else(|| "n/a".to_string(), |turns| turns.to_string());
            let _ = writeln!(
                out,
                "| {} | {} ({}) | {} / {} | {} ({}) | {} | {} | {} | {} | {} | {} |",
                markdown_cell(&name),
                row.issues_closed,
                row.issues_opened,
                row.reviews_accepted,
                row.reviews_changes_requested,
                row.landings,
                row.landed_issues,
                row.refusals,
                row.withdrawn,
                format_durations(&row.queue_wait),
                format_durations(&row.gate_wall),
                format_tokens_per_issue(row),
                turns
            );
        }
    }
    if !idle.is_empty() {
        let names: Vec<&str> = idle.iter().map(|row| row.name.as_str()).collect();
        let _ = writeln!(out, "\nNo activity: {}.", names.join(", "));
    }
    let refused: Vec<&&ScorecardProjectRow> =
        active.iter().filter(|row| row.refusals > 0).collect();
    if !refused.is_empty() {
        out.push_str("\n**Queue refusals by cause**\n\n");
        for row in refused {
            let _ = writeln!(
                out,
                "- {}: {}",
                row.name,
                format_refusal_causes(&row.refusals_by_cause)
            );
        }
    }
    let _ = writeln!(out, "\n**Hub (daemon-wide)**: {}", format_hub(&card.hub));
    if !card.incomplete_reasons.is_empty() {
        let _ = writeln!(
            out,
            "\n**Incomplete**: capped reads ({}); those numbers are lower bounds.",
            card.incomplete_reasons.join(", ")
        );
    }
    out.push_str("\n**Sources**\n\n");
    for column in &card.columns {
        let _ = writeln!(
            out,
            "- `{}`: {}. {}",
            column.key, column.source, column.note
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str) -> ScorecardProjectRow {
        ScorecardProjectRow {
            project_id: Uuid::new_v4(),
            name: name.into(),
            ..ScorecardProjectRow::default()
        }
    }

    #[test]
    fn params_default_to_seven_days_and_refuse_a_wider_window() {
        let params: GetWeeklyScorecardParams =
            serde_json::from_value(serde_json::json!({})).expect("empty params decode");
        assert_eq!(params.window_days(), 7);
        assert_eq!(params.validate(), Ok(()));
        for days in [0, 32] {
            let params = GetWeeklyScorecardParams {
                days: Some(days),
                ..GetWeeklyScorecardParams::default()
            };
            assert_eq!(params.validate(), Err(SCORECARD_INVALID_REQUEST));
        }
        let nil = GetWeeklyScorecardParams {
            project_id: Some(Uuid::nil()),
            ..GetWeeklyScorecardParams::default()
        };
        assert_eq!(nil.validate(), Err(SCORECARD_INVALID_REQUEST));
        assert!(
            serde_json::from_value::<GetWeeklyScorecardParams>(serde_json::json!({"window": 7}))
                .is_err()
        );
    }

    #[test]
    fn formats_durations_tokens_and_unknowns() {
        assert_eq!(format_duration(None), "n/a");
        assert_eq!(format_duration(Some(45.0)), "45s");
        assert_eq!(format_duration(Some(720.0)), "12m");
        assert_eq!(format_duration(Some(5746.0)), "1.6h");
        assert_eq!(format_duration(Some(3.0 * 86400.0)), "3.0d");
        assert_eq!(format_tokens(None), "n/a");
        assert_eq!(format_tokens(Some(850)), "850");
        assert_eq!(format_tokens(Some(12_400)), "12.4k");
        assert_eq!(format_tokens(Some(38_700_000)), "38.7M");
        let mut causes = BTreeMap::new();
        causes.insert("queue_conflicts_with_rolling".to_string(), 34);
        causes.insert("gate_failed".to_string(), 57);
        causes.insert("claimed_fix_still_red".to_string(), 6);
        assert_eq!(
            format_refusal_causes(&causes),
            "gate_failed 57, queue_conflicts_with_rolling 34, claimed_fix_still_red 6"
        );
    }

    #[test]
    fn tokens_per_issue_names_the_bound_share_and_unknown_is_not_zero() {
        let mut landed = row("p");
        landed.tokens = ScorecardTokens {
            landed_issues_bound: 3,
            landed_issues_unbound: 1,
            per_landed_issue: Some(2_500_000),
            ..ScorecardTokens::default()
        };
        assert_eq!(format_tokens_per_issue(&landed), "2.5M (3 of 4 bound)");
        let mut unbound = row("q");
        unbound.tokens.landed_issues_unbound = 2;
        assert_eq!(format_tokens_per_issue(&unbound), "n/a (0 of 2 bound)");
        assert_eq!(format_tokens_per_issue(&row("r")), "n/a");
    }

    #[test]
    fn markdown_edition_has_the_table_causes_hub_and_sources() {
        let from = DateTime::parse_from_rfc3339("2026-10-22T06:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut rsi = row("Rsi");
        rsi.is_harness = true;
        rsi.issues_closed = 724;
        rsi.issues_opened = 600;
        rsi.landings = 646;
        rsi.landed_issues = 406;
        rsi.refusals = 2;
        rsi.refusals_by_cause.insert("gate_failed".into(), 2);
        rsi.queue_wait = ScorecardDurations {
            samples: 3,
            median_secs: Some(600.0),
            p90_secs: Some(7200.0),
        };
        rsi.manager_turns = Some(812);
        let mut toolkit = row("agent-toolkit|rs");
        toolkit.landings = 15;
        let mut reviewed = row("reviews-only");
        reviewed.reviews_accepted = 3;
        reviewed.reviews_changes_requested = 2;
        let idle = row("Arena");
        let mut card = WeeklyScorecard {
            from,
            to: from + chrono::Duration::days(7),
            days: 7,
            rows: vec![rsi, toolkit, reviewed, idle],
            hub: ScorecardHub {
                restarts_lower_bound: 52,
                deploy_restarts: 47,
                watchdog_restarts: 5,
                deploys_succeeded: 47,
                deploys_failed: 8,
                incidents: 13,
                ..ScorecardHub::default()
            },
            columns: scorecard_columns(),
            ..WeeklyScorecard::default()
        };
        card.markdown = render_markdown(&card);
        let text = &card.markdown;
        assert!(text.starts_with(
            "## RSI weekly scorecard: 2026-10-22 06:30Z to 2026-10-29 06:30Z (7 days)"
        ));
        assert!(text.contains(
            "| Rsi (harness) | 724 (600) | 0 / 0 | 646 (406) | 2 | 0 | 10m / 2.0h | n/a | n/a | 812 |"
        ));
        assert!(text.contains("| agent-toolkit\\|rs | 0 (0) | 0 / 0 | 15 (0) |"));
        assert!(text.contains("| reviews-only | 0 (0) | 3 / 2 | 0 (0) |"));
        assert!(text.contains("No activity: Arena."));
        assert!(text.contains("- Rsi: gate_failed 2"));
        assert!(text.contains(
            "**Hub (daemon-wide)**: daemon restarts at least 52 (47 deploy, 5 watchdog; 0 forced shutdowns)"
        ));
        assert!(text.contains("- `manager_turns`: harness_manager_scopes"));
    }

    #[test]
    fn publication_lead_time_health_row_grades_both_unrounded_targets() {
        let mut card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                landings: 2,
                publication_lead_time: Some(ScorecardDurations {
                    samples: 2,
                    median_secs: Some(3600.0),
                    p90_secs: Some(10800.0),
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let lines = health_card_lines(&card, None, false, false);
        let expected = "Enqueue to publication p50/p90: 60m / 3.0h — PASS; 2 samples / 2 published; 7-day targets ≤1h / ≤3h";
        assert!(lines.iter().any(|line| line == expected));
        assert!(render_markdown(&card).contains(expected));

        for (p50, p90) in [(3600.000_000_001, 10800.0), (3600.0, 10800.000_000_001)] {
            let timing = card.rows[0].publication_lead_time.as_mut().unwrap();
            timing.median_secs = Some(p50);
            timing.p90_secs = Some(p90);
            assert!(
                render_markdown(&card)
                    .contains("60m / 3.0h — OVER TARGET; 2 samples / 2 published")
            );
        }
    }

    #[test]
    fn publication_lead_time_health_row_leaves_incomplete_editions_ungraded() {
        let mut card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                landings: 1,
                publication_lead_time: Some(ScorecardDurations {
                    samples: 1,
                    median_secs: Some(60.0),
                    p90_secs: Some(60.0),
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let timing = "60s / 60s — UNGRADED; 1 samples / 1 published";
        let stale = health_card_lines(&card, None, true, false).join("\n");
        assert!(stale.contains("RSI health — STALE"));
        assert!(stale.contains(timing));
        card.days = 14;
        assert!(render_markdown(&card).contains(timing));
        card.days = 7;
        card.incomplete_reasons.push("queue_entries".into());
        let capped = render_markdown(&card);
        assert!(capped.contains(timing));
        assert!(capped.contains("CAPPED / UNGRADED: queue_entries"));

        card.incomplete_reasons.clear();
        card.rows[0]
            .publication_lead_time
            .as_mut()
            .unwrap()
            .p90_secs = None;
        assert!(
            render_markdown(&card)
                .contains("60s / n/a — UNGRADED; 1 samples / 1 published, partial")
        );
        card.rows[0].publication_lead_time = Some(ScorecardDurations::default());
        assert!(
            render_markdown(&card).contains("n/a — UNGRADED; 0 samples / 1 published, partial")
        );
        card.rows[0].landings = 0;
        assert!(render_markdown(&card).contains("n/a — UNGRADED; 0 samples / 0 published;"));
    }

    #[test]
    fn legacy_scorecard_rows_decode_without_publication_lead_time() {
        let mut rsi = row("Rsi");
        rsi.landings = 5;
        rsi.is_harness = true;
        let legacy_json = serde_json::to_value(&rsi).unwrap();
        assert_eq!(legacy_json.get("publication_lead_time"), None);
        let legacy: ScorecardProjectRow = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy, rsi);
        let card = WeeklyScorecard {
            days: 7,
            rows: vec![legacy],
            ..Default::default()
        };
        assert!(
            render_markdown(&card).contains("n/a — UNGRADED; samples unavailable / 5 published")
        );
    }

    #[test]
    fn fixed_edition_report_uses_health_projection_and_marks_coverage() {
        let to = DateTime::parse_from_rfc3339("2026-11-28T14:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut card = WeeklyScorecard {
            from: to - chrono::Duration::days(7),
            to,
            days: 7,
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                landings: 2,
                queue_health: Some(ScorecardQueueHealth {
                    gate_wall: ScorecardDurations {
                        samples: 2,
                        median_secs: Some(1200.0),
                        p90_secs: Some(1200.0),
                    },
                    timing_eligible: 2,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let report = render_markdown(&card);
        for line in health_card_lines(&card, None, false, false) {
            assert!(report.contains(&line));
        }
        assert!(report.contains("Gate wall per admitted entry p50/p90: 20m / 20m — PASS"));
        assert!(
            report.contains("2 / 2 timed, 0 pre-admission, 0 missing; cutoff 2026-11-28T14:30:00Z")
        );
        assert!(report.contains("Latest full QA green: unavailable (ungraded)"));
        assert!(report.contains("Rolling full-QA coverage (daemon queue confirmation clock): UNGRADED; evidence unavailable"));
        assert!(report.contains("Disk-held jobs (hub): n/a — UNGRADED"));
        assert!(report.contains("Operator to-dos raised (hub): n/a"));
        let health = card.rows[0].queue_health.as_mut().unwrap();
        health.gate_wall.median_secs = Some(1200.000_000_001);
        assert!(render_markdown(&card).contains("OVER TARGET"));
        let health = card.rows[0].queue_health.as_mut().unwrap();
        health.gate_wall.samples = 1;
        health.missing_timing = 1;
        card.incomplete_reasons.push("queue_entries".into());
        let report = render_markdown(&card);
        assert!(report.contains("20m / 20m — UNGRADED"));
        assert!(report.contains("1 / 2 timed, 0 pre-admission, 1 missing; cutoff 2026-11-28T14:30:00Z; queue read capped"));
        assert!(report.contains("CAPPED / UNGRADED: queue_entries"));
        let snapshot = crate::global_dashboard::GlobalDashboard {
            as_of: to,
            window: "7d".into(),
            window_seconds: 604800,
            projects: vec![crate::global_dashboard::ProjectDashboard {
                id: card.rows[0].project_id,
                name: "RSI".into(),
                path: None,
                is_home: true,
                agents: Default::default(),
                pm_seat: None,
                usage: Default::default(),
                usage_by_model: vec![],
                issues: Default::default(),
                reviews: Default::default(),
                landings: Default::default(),
                rolling: Some(crate::global_dashboard::DashboardRollingHealth {
                    qa_green_sha: Some("abc".into()),
                    qa_green_passed_at: Some("2026-11-27T10:00:00Z".into()),
                    ..Default::default()
                }),
            }],
            totals: Default::default(),
            projects_incomplete: false,
            incomplete_reasons: vec![],
        };
        let stale = health_card_lines(&card, Some(&snapshot), false, true).join("\n");
        assert!(stale.contains("abc; receipt 2026-11-27T10:00:00Z (dashboard as of 2026-11-28 14:30:00Z, STALE; ungraded)"));
        let exact = ROLLING_QA_WINDOW_NANOS * 9 / 10;
        card.rows[0].rolling_qa = Some(ScorecardRollingQa {
            window_nanos: ROLLING_QA_WINDOW_NANOS,
            green_nanos: exact,
            pending_nanos: ROLLING_QA_WINDOW_NANOS - exact,
            ..Default::default()
        });
        let historical = |lines: Vec<String>| {
            lines
                .into_iter()
                .find(|line| line.starts_with("Rolling full-QA coverage"))
                .unwrap()
        };
        let fresh = historical(health_card_lines(&card, None, false, false));
        assert!(fresh.contains("90.00% — PASS; 151.20h green / 168h"));
        assert!(render_markdown(&card).contains(&fresh));
        assert_eq!(
            historical(health_card_lines(&card, Some(&snapshot), false, true)),
            fresh
        );
        assert!(
            historical(health_card_lines(&card, Some(&snapshot), true, false))
                .contains("UNGRADED (evidence floor; stale edition)")
        );

        let coverage = card.rows[0].rolling_qa.as_mut().unwrap();
        coverage.green_nanos -= 1;
        coverage.pending_nanos += 1;
        assert!(render_markdown(&card).contains("90.00% — BELOW TARGET"));
    }

    #[test]
    fn historical_qa_wire_is_optional_and_gaps_do_not_ungrade_gate_timing() {
        let legacy = row("RSI");
        let wire = serde_json::to_value(&legacy).unwrap();
        let reopened: ScorecardProjectRow = serde_json::from_value(wire).unwrap();
        assert_eq!(legacy, reopened);
        assert_eq!(reopened.rolling_qa, None);
        assert_eq!(reopened.queue_health, None);
        let legacy_card = WeeklyScorecard {
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                ..reopened
            }],
            ..Default::default()
        };
        assert!(
            render_markdown(&legacy_card)
                .contains("Gate wall per admitted entry p50/p90: UNGRADED; evidence unavailable")
        );
        assert!(
            render_markdown(&legacy_card)
                .contains("Non-change refusals: UNGRADED; evidence unavailable")
        );
        let card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                landings: 1,
                queue_health: Some(ScorecardQueueHealth {
                    gate_wall: ScorecardDurations {
                        samples: 1,
                        median_secs: Some(60.0),
                        p90_secs: Some(60.0),
                    },
                    timing_eligible: 1,
                    ..Default::default()
                }),
                publication_lead_time: Some(ScorecardDurations {
                    samples: 1,
                    median_secs: Some(60.0),
                    p90_secs: Some(60.0),
                }),
                rolling_qa: Some(ScorecardRollingQa {
                    window_nanos: ROLLING_QA_WINDOW_NANOS,
                    unknown_nanos: ROLLING_QA_WINDOW_NANOS,
                    reasons: vec![ScorecardQaGap::SqlBudget],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let encoded = serde_json::to_value(&card).unwrap();
        assert_eq!(
            serde_json::from_value::<WeeklyScorecard>(encoded).unwrap(),
            card
        );
        let report = render_markdown(&card);
        assert!(report.contains("unknown — UNGRADED (evidence floor; evidence SQL budget)"));
        assert!(report.contains("168.00h unknown"));
        assert!(report.contains("Gate wall per admitted entry p50/p90: 60s / 60s — PASS"));
        assert!(report.contains("60s / 60s — PASS; 1 samples / 1 published"));
    }

    #[test]
    fn scorecard_displays_the_recorded_latest_qa_green_without_a_dashboard() {
        let card = WeeklyScorecard {
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                latest_qa_green: Some(crate::rolling_queue::RollingQaGreenV1 {
                    sha: "abc".into(),
                    passed_at: "2026-11-27T10:00:00Z".into(),
                    job_id: None,
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(render_markdown(&card).contains(
            "Latest full QA green: abc; receipt 2026-11-27T10:00:00Z (scorecard read; ungraded)"
        ));
    }

    #[test]
    fn issue_flow_and_token_trend_rows_grade_against_their_targets() {
        let tokens = |per: u64| ScorecardTokens {
            landed_issues_bound: 1,
            per_landed_issue: Some(per),
            ..Default::default()
        };
        let mut card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                name: "Rsi".into(),
                is_harness: true,
                issues_closed: 5,
                issues_opened: 5,
                tokens: tokens(30_000_000),
                previous_tokens: Some(tokens(39_000_000)),
                ..Default::default()
            }],
            ..Default::default()
        };
        let line = |card: &WeeklyScorecard, prefix: &str, stale| {
            health_card_lines(card, None, stale, false)
                .into_iter()
                .find(|line| line.starts_with(prefix))
                .unwrap()
        };
        let issues = line(&card, "Issues:", false);
        assert!(issues.contains("5 closed / 5 opened (distinct) — PASS"));
        assert_eq!(health_line_passes(&issues), Some(true));
        let trend = line(&card, "Tokens", false);
        assert!(trend.contains("30.0M (1 of 1 bound)"));
        assert!(trend.contains("previous window 39.0M — PASS"));

        card.rows[0].issues_opened = 6;
        card.rows[0].tokens = tokens(39_000_000);
        let issues = line(&card, "Issues:", false);
        assert!(issues.contains("— BELOW TARGET"));
        assert_eq!(health_line_passes(&issues), Some(false));
        let trend = line(&card, "Tokens", false);
        assert!(trend.contains("— NOT DOWN"));
        assert_eq!(health_line_passes(&trend), Some(false));

        let stale = line(&card, "Issues:", true);
        assert!(stale.contains("— UNGRADED"));
        assert_eq!(health_line_passes(&stale), None);
        card.incomplete_reasons = vec!["issue_events:Rsi".into(), "bound_sessions:Rsi".into()];
        assert!(line(&card, "Issues:", false).contains("— UNGRADED"));
        assert!(line(&card, "Tokens", false).contains("— UNGRADED"));
        card.incomplete_reasons.clear();
        card.rows[0].previous_tokens = Some(ScorecardTokens::default());
        assert!(line(&card, "Tokens", false).contains("previous window n/a — UNGRADED"));
    }

    #[test]
    fn token_trend_row_is_ungraded_below_eighty_percent_bound_coverage() {
        let tokens = |bound: u64, unbound: u64, per: u64| ScorecardTokens {
            landed_issues_bound: bound,
            landed_issues_unbound: unbound,
            per_landed_issue: Some(per),
            ..Default::default()
        };
        let mut card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                name: "Rsi".into(),
                is_harness: true,
                tokens: tokens(7, 298, 4_800_000),
                previous_tokens: Some(tokens(317, 88, 27_300_000)),
                ..Default::default()
            }],
            ..Default::default()
        };
        let trend = |card: &WeeklyScorecard| {
            health_card_lines(card, None, false, false)
                .into_iter()
                .find(|line| line.starts_with("Tokens"))
                .unwrap()
        };
        let thin = trend(&card);
        assert!(thin.contains("7 of 305 bound"), "{thin}");
        assert!(
            thin.contains("— UNGRADED (coverage 7 of 305 Issues bound, need 80%)"),
            "{thin}"
        );
        assert_eq!(health_line_passes(&thin), None);

        card.rows[0].tokens = tokens(79, 21, 4_800_000);
        assert!(trend(&card).contains("— UNGRADED (coverage 79 of 100"));
        card.rows[0].tokens = tokens(80, 20, 4_800_000);
        let graded = trend(&card);
        assert!(graded.contains("— PASS"), "{graded}");
        assert_eq!(health_line_passes(&graded), Some(true));
    }

    #[test]
    fn disk_and_operator_rows_show_hub_counts_and_never_pass_on_missing_evidence() {
        let mut card = WeeklyScorecard {
            days: 7,
            ..Default::default()
        };
        let disk = |card: &WeeklyScorecard| {
            health_card_lines(card, None, false, false)
                .into_iter()
                .find(|line| line.starts_with("Disk-held jobs"))
                .unwrap()
        };
        for (jobs, complete, shown, grade) in [
            (0, true, ": 0 — PASS", Some(true)),
            (0, false, ": at least 0 — UNGRADED", None),
            (3, true, ": 3 — OVER TARGET", Some(false)),
            (3, false, ": at least 3 — OVER TARGET", Some(false)),
        ] {
            card.hub.disk_holds = Some(ScorecardDiskHolds { jobs, complete });
            let line = disk(&card);
            assert!(line.contains(shown), "{line}");
            assert_eq!(health_line_passes(&line), grade, "{line}");
        }
        card.days = 14;
        assert!(disk(&card).contains("— UNGRADED"));

        card.hub.operator_todos = Some(ScorecardOperatorTodos {
            raised_by_agents: 4,
            raised_otherwise: 2,
            open_at_cutoff: 7,
        });
        assert!(render_markdown(&card).contains(
            "Operator to-dos raised (hub): 4 by agents, 2 by the daemon or operator; 7 open at the cutoff; target only the real gates (ungraded)"
        ));
    }

    #[test]
    fn queue_health_grades_refusal_bounds_before_display_rounding() {
        let cases = [
            ((10, 1, 0), "10.00%–10.00% — PASS"),
            ((10, 0, 1), "0.00%–10.00% — PASS"),
            ((10, 1, 1), "10.00%–20.00% — UNGRADED"),
            ((10, 2, 0), "20.00%–20.00% — OVER TARGET"),
            ((49_999, 5_000, 0), "10.00%–10.00% — OVER TARGET"),
            ((49_999, 4_999, 1), "10.00%–10.00% — UNGRADED"),
            ((0, 0, 0), "n/a — UNGRADED"),
        ];
        for ((settled, known, unknown), expected) in cases {
            let card = WeeklyScorecard {
                days: 7,
                rows: vec![ScorecardProjectRow {
                    is_harness: true,
                    queue_health: Some(ScorecardQueueHealth {
                        refusals: ScorecardQueueRefusals {
                            settled,
                            rolling_base_red: known,
                            unknown_conflict: unknown,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let report = render_markdown(&card);
            assert!(report.contains(&format!("Non-change refusals: {expected}")));
            assert!(report.contains(&format!("{known} rolling baseline red")));
            assert!(report.contains(&format!("{unknown} unknown ({unknown} conflicts)")));
            assert!(report.contains("Gate wall per admitted entry p50/p90: n/a — UNGRADED"));
        }
    }

    #[test]
    fn queue_health_only_uses_queue_evidence_for_grades() {
        let mut card = WeeklyScorecard {
            days: 7,
            incomplete_reasons: vec!["issue_events:RSI".into()],
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                queue_health: Some(ScorecardQueueHealth {
                    gate_wall: ScorecardDurations {
                        samples: 1,
                        median_secs: Some(1199.999_999_999),
                        p90_secs: Some(1199.999_999_999),
                    },
                    timing_eligible: 1,
                    refusals: ScorecardQueueRefusals {
                        settled: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let check = |card: &WeeklyScorecard, stale, gate, refusal, reason: &str| {
            let lines = health_card_lines(card, None, stale, false).join("\n");
            assert!(lines.contains(&format!("20m / 20m — {gate}")), "{lines}");
            assert!(
                lines.contains(&format!("0.00%–0.00% — {refusal}")),
                "{lines}"
            );
            assert!(lines.contains(reason), "{lines}");
        };
        check(&card, false, "PASS", "PASS", "1 / 1 timed");
        check(&card, true, "UNGRADED", "UNGRADED", "stale edition");
        card.days = 8;
        check(
            &card,
            false,
            "UNGRADED",
            "UNGRADED",
            "select a 7-day edition",
        );
        card.days = 7;
        card.incomplete_reasons.push("queue_entries".into());
        check(&card, false, "UNGRADED", "UNGRADED", "queue read capped");
        card.incomplete_reasons.pop();
        card.rows[0].queue_health.as_mut().unwrap().future_window = true;
        check(&card, false, "UNGRADED", "UNGRADED", "future cutoff");
        let health = card.rows[0].queue_health.as_mut().unwrap();
        health.future_window = false;
        health.timing_eligible += 1;
        health.missing_timing += 1;
        health.refusals.settled += 1;
        check(&card, false, "UNGRADED", "PASS", "1 missing");
    }
}
