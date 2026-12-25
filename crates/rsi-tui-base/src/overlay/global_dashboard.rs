//! Global Dashboard state (#4228 slice 4): the snapshot, sort, window, focus,
//! the column layout and the cell text. `rsi::overlay::global_dashboard`
//! re-exports it and keeps the daemon reads, the seat pane and the keys.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rsi_common::global_dashboard::{
    DashboardAgents, DashboardIssues, DashboardLandings, DashboardModelUsage, DashboardUsage,
    DashboardWindow, GlobalDashboard, ProjectDashboard,
};
use uuid::Uuid;

/// While the dashboard is open, re-read the snapshot at most this often (a
/// bounded poll, never a busy loop).
pub const AUTO_REFRESH: Duration = Duration::from_secs(10);

/// At or above this inner width the conversation pane is shown by default.
pub const PANE_AUTO_MIN_WIDTH: u16 = 160;

/// Shown in the pane when no top-level manager seat is live.
pub const START_HINT: &str = "press n to start one";

/// What orders the project rows (the home project always leads).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardSort {
    /// Live agents, then name (the default).
    #[default]
    Agents,
    /// Tokens in plus out.
    Tokens,
    Cost,
    /// Issues open plus in progress.
    Issues,
}

impl DashboardSort {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Agents => Self::Tokens,
            Self::Tokens => Self::Cost,
            Self::Cost => Self::Issues,
            Self::Issues => Self::Agents,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Tokens => "tokens",
            Self::Cost => "metered",
            Self::Issues => "Issues",
        }
    }
}

/// The window after `window` in the `w` cycle: 1h, 24h, 7d, back to 1h.
#[must_use]
pub const fn next_window(window: DashboardWindow) -> DashboardWindow {
    match window {
        DashboardWindow::Hour => DashboardWindow::Day,
        DashboardWindow::Day => DashboardWindow::Week,
        DashboardWindow::Week => DashboardWindow::Hour,
    }
}

/// Where keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardFocus {
    /// The project table.
    #[default]
    Table,
    /// The conversation transcript (j/k scroll).
    Conversation,
    /// The conversation's input bar (typing).
    Input,
}

/// The top-level manager seat, from the global manager grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TopSeat {
    /// Not read yet.
    #[default]
    Unknown,
    /// No grant, a revoked grant, or a seat session that is gone.
    Absent,
    /// The seat's session.
    Seat(Uuid),
}

#[derive(Debug, Default)]
pub struct GlobalDashboardState {
    /// `None` until the first snapshot arrives.
    pub snapshot: Option<GlobalDashboard>,
    pub window: DashboardWindow,
    pub sort: DashboardSort,
    /// Index into the display rows: the sorted projects, then TOTAL.
    pub selected: usize,
    /// The last refresh failure; the previous snapshot stays on screen.
    pub error: Option<String>,
    pub notice: Option<String>,
    pub loaded_at: Option<DateTime<Utc>>,
    pub last_attempt: Option<Instant>,
    pub focus: DashboardFocus,
    /// `t`: `Some(true)` forces the pane, `Some(false)` hides it, `None` shows
    /// it when the terminal is wide enough.
    pub pane_override: Option<bool>,
    pub seat: TopSeat,
    /// A `g` was pressed: `m` next opens the manager workspace (`gm`).
    pub pending_g: bool,
    /// The inner width of the last frame drawn, which decides whether `t`
    /// hides or shows the pane.
    pub inner_width: u16,
    /// #5232: `c` shows the weekly scorecard in place of the table.
    pub scorecard: Option<ScorecardView>,
}

/// Which pieces of a row the table renders; one value per column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    Project,
    Pm,
    Agents,
    Managers,
    Leads,
    Workers,
    Reviewers,
    Providers,
    TokensIn,
    TokensOut,
    Cost,
    Open,
    InProgress,
    Created,
    Closed,
    Requests,
    Landings,
    Qa,
}

impl Col {
    pub const ALL: [Self; 18] = [
        Self::Project,
        Self::Pm,
        Self::Agents,
        Self::Managers,
        Self::Leads,
        Self::Workers,
        Self::Reviewers,
        Self::Providers,
        Self::TokensIn,
        Self::TokensOut,
        Self::Cost,
        Self::Open,
        Self::InProgress,
        Self::Created,
        Self::Closed,
        Self::Requests,
        Self::Landings,
        Self::Qa,
    ];

    /// Columns dropped first when the table is narrow, first to last.
    pub const DROP_ORDER: [Self; 14] = [
        Self::Reviewers,
        Self::Workers,
        Self::Leads,
        Self::Managers,
        Self::Providers,
        Self::Landings,
        Self::Closed,
        Self::Created,
        Self::Pm,
        Self::Requests,
        Self::Qa,
        Self::InProgress,
        Self::TokensOut,
        Self::TokensIn,
    ];

    #[must_use]
    pub const fn header(self, window: DashboardWindow) -> &'static str {
        match self {
            Self::Project => "PROJECT",
            Self::Pm => "PM",
            Self::Agents => "AGT",
            Self::Managers => "MGR",
            Self::Leads => "LEAD",
            Self::Workers => "WRK",
            Self::Reviewers => "REV",
            Self::Providers => "PROVIDERS",
            Self::TokensIn => "TOK IN",
            Self::TokensOut => "TOK OUT",
            Self::Cost => "METERED",
            Self::Open => "OPEN",
            Self::InProgress => "WIP",
            Self::Created => match window {
                DashboardWindow::Hour => "NEW1H",
                DashboardWindow::Day => "NEW24",
                DashboardWindow::Week => "NEW7D",
            },
            Self::Closed => match window {
                DashboardWindow::Hour => "DON1H",
                DashboardWindow::Day => "DON24",
                DashboardWindow::Week => "DON7D",
            },
            Self::Requests => "REQ",
            Self::Landings => "LAND",
            Self::Qa => "QA",
        }
    }

    /// Fixed width; `Project` is flexible and reports its minimum.
    #[must_use]
    pub const fn width(self) -> usize {
        match self {
            Self::Project => 14,
            Self::Pm => 2,
            Self::Agents | Self::Open | Self::InProgress | Self::Landings => 4,
            Self::Managers | Self::Workers | Self::Reviewers | Self::Requests => 3,
            Self::Leads => 4,
            Self::Providers => 20,
            Self::TokensIn | Self::Qa => 6,
            Self::TokensOut | Self::Cost => 7,
            Self::Created | Self::Closed => 5,
        }
    }

    #[must_use]
    pub const fn right_aligned(self) -> bool {
        !matches!(self, Self::Project | Self::Providers | Self::Pm | Self::Qa)
    }
}

/// The widest the project column grows.
pub const PROJECT_MAX_WIDTH: usize = 30;

/// The columns that fit `width` cells (a rail and a gap lead each row), each
/// with its width. Narrow tables drop the least important columns first; the
/// project column takes the spare room.
#[must_use]
pub fn layout(width: usize) -> Vec<(Col, usize)> {
    let mut cols: Vec<Col> = Col::ALL.to_vec();
    let used = |cols: &[Col]| {
        // The rail and a gap, then one gap between columns.
        2 + cols.iter().map(|c| c.width()).sum::<usize>() + cols.len().saturating_sub(1)
    };
    for drop in Col::DROP_ORDER {
        if used(&cols) <= width {
            break;
        }
        cols.retain(|c| *c != drop);
    }
    let spare = width.saturating_sub(used(&cols));
    cols.into_iter()
        .map(|c| {
            if c == Col::Project {
                (c, (Col::Project.width() + spare).min(PROJECT_MAX_WIDTH))
            } else {
                (c, c.width())
            }
        })
        .collect()
}

/// One table row: a project, or the TOTAL row.
#[derive(Debug, Clone, Copy)]
pub struct RowView<'a> {
    pub name: &'a str,
    pub is_home: bool,
    pub is_total: bool,
    /// The PM seat's session status, when the project has one.
    pub pm_status: Option<&'a str>,
    pub agents: &'a DashboardAgents,
    pub usage: &'a DashboardUsage,
    pub issues: &'a DashboardIssues,
    pub landings: &'a DashboardLandings,
    pub red_qa: u32,
    pub green_age_secs: Option<i64>,
    pub has_rolling: bool,
}

impl<'a> RowView<'a> {
    pub fn project(project: &'a ProjectDashboard) -> Self {
        Self {
            name: &project.name,
            is_home: project.is_home,
            is_total: false,
            pm_status: project.pm_seat.as_ref().map(|seat| seat.status.as_str()),
            agents: &project.agents,
            usage: &project.usage,
            issues: &project.issues,
            landings: &project.landings,
            red_qa: project.rolling.as_ref().map_or(0, |r| r.open_qa_issues),
            green_age_secs: project.rolling.as_ref().and_then(|r| r.qa_green_age_secs),
            has_rolling: project.rolling.is_some(),
        }
    }
}

/// Compact count: `812`, `1.2k`, `340k`, `1.2M`, `12M`, `1.2B`.
#[must_use]
pub fn fmt_count(value: u64) -> String {
    pub fn scaled(value: u64, unit: f64, suffix: &str) -> String {
        let n = value as f64 / unit;
        if n < 10.0 {
            format!("{n:.1}{suffix}")
        } else {
            format!("{n:.0}{suffix}")
        }
    }
    match value {
        0..=999 => value.to_string(),
        1_000..=999_499 => scaled(value, 1e3, "k"),
        999_500..=999_499_999 => scaled(value, 1e6, "M"),
        _ => scaled(value, 1e9, "B"),
    }
}

/// Dollars: `$0`, `$3.20`, `$123`, `$1.2k`.
#[must_use]
pub fn fmt_cost(usd: f64) -> String {
    if usd <= 0.0 {
        "$0".to_string()
    } else if usd < 10.0 {
        format!("${usd:.2}")
    } else if usd < 1000.0 {
        format!("${usd:.0}")
    } else {
        format!("${:.1}k", usd / 1000.0)
    }
}

/// `45s`, `12m`, `3h`, `2d`.
#[must_use]
pub fn fmt_age(secs: i64) -> String {
    let secs = secs.max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// The top providers, `Claude 4 · Codex 2`, busiest first; `+n` when more
/// exist than `limit`.
#[must_use]
pub fn providers_text(agents: &DashboardAgents, limit: usize) -> String {
    let mut providers: Vec<(&str, u64)> = agents
        .by_provider
        .iter()
        .filter(|p| p.count > 0)
        .map(|p| (p.provider.as_str(), p.count))
        .collect();
    providers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    if providers.is_empty() {
        return "-".to_string();
    }
    let extra = providers.len().saturating_sub(limit);
    let mut text = providers
        .iter()
        .take(limit)
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>()
        .join(" · ");
    if extra > 0 {
        text.push_str(&format!(" +{extra}"));
    }
    text
}

/// The QA cell: a red count when `qa` Issues are open, else the age of the
/// last full-library green, else `-`.
#[must_use]
pub fn qa_text(row: &RowView<'_>) -> String {
    if row.red_qa > 0 {
        format!("{} red", row.red_qa)
    } else if let Some(age) = row.green_age_secs {
        fmt_age(age)
    } else {
        "-".to_string()
    }
}

/// The PM seat glyph source: `Some(true)` live, `Some(false)` stopped.
#[must_use]
pub fn pm_glyph(status: Option<&str>) -> &'static str {
    match status {
        None => "○",
        Some("Starting" | "Running") => "●",
        Some("WaitingApproval") => crate::ui::glyphs::NEEDS_YOU,
        Some("Failed" | "Interrupted") => crate::ui::glyphs::FAILED,
        Some(_) => crate::ui::glyphs::DONE,
    }
}

/// The text of one cell, untruncated and unpadded.
#[must_use]
pub fn cell_text(col: Col, row: &RowView<'_>) -> String {
    match col {
        Col::Project => {
            if row.is_home {
                format!("{} (home)", row.name)
            } else {
                row.name.to_string()
            }
        }
        Col::Pm => {
            if row.is_total {
                String::new()
            } else {
                pm_glyph(row.pm_status).to_string()
            }
        }
        Col::Agents => row.agents.total.to_string(),
        Col::Managers => row.agents.managers.to_string(),
        Col::Leads => row.agents.leads.to_string(),
        Col::Workers => row.agents.workers.to_string(),
        Col::Reviewers => row.agents.reviewers.to_string(),
        Col::Providers => providers_text(row.agents, 2),
        Col::TokensIn => fmt_count(row.usage.input_tokens),
        Col::TokensOut => fmt_count(row.usage.output_tokens),
        Col::Cost => {
            if row.usage.estimated_cost_usd == 0.0 {
                "—".into()
            } else {
                fmt_cost(row.usage.estimated_cost_usd)
            }
        }
        Col::Open => row.issues.open.to_string(),
        Col::InProgress => row.issues.in_progress.to_string(),
        Col::Created => row.issues.created_in_window.to_string(),
        Col::Closed => row.issues.closed_in_window.to_string(),
        Col::Requests => row.issues.open_operator_requests.to_string(),
        Col::Landings => row.landings.published.to_string(),
        Col::Qa => {
            if row.is_total {
                if row.red_qa > 0 {
                    format!("{} red", row.red_qa)
                } else {
                    String::new()
                }
            } else if row.has_rolling {
                qa_text(row)
            } else {
                "-".to_string()
            }
        }
    }
}

/// `text` cut to `width` characters (an ellipsis marks a cut) and padded.
#[must_use]
pub fn fit(text: &str, width: usize, right: bool) -> String {
    let count = text.chars().count();
    let text: String = if count > width {
        if width == 0 {
            String::new()
        } else {
            let mut cut: String = text.chars().take(width - 1).collect();
            cut.push('…');
            cut
        }
    } else {
        text.to_string()
    };
    if right {
        format!("{text:>width$}")
    } else {
        format!("{text:<width$}")
    }
}

pub fn model_usage_line(entry: &DashboardModelUsage) -> String {
    format!(
        "{} {} {} in {} out {}",
        entry.provider,
        entry.model,
        fmt_count(entry.usage.input_tokens),
        fmt_count(entry.usage.output_tokens),
        fmt_cost(entry.usage.estimated_cost_usd)
    )
}

/// `items` joined by ` · `, at most `limit`, with a `+n more` tail.
pub fn joined(items: Vec<String>, limit: usize) -> String {
    let extra = items.len().saturating_sub(limit);
    let mut text = items
        .into_iter()
        .take(limit)
        .collect::<Vec<_>>()
        .join(" · ");
    if extra > 0 {
        text.push_str(&format!(" · +{extra} more"));
    }
    text
}

/// #5232: the weekly scorecard view (`c` in the dashboard). Read on open and
/// on `w`/`r` only, never on the dashboard's auto-refresh tick: it is a
/// heavier read than the live snapshot.
#[derive(Debug, Default)]
pub struct ScorecardView {
    /// `None` until the first read arrives.
    pub card: Option<rsi_common::scorecard::WeeklyScorecard>,
    /// The window asked for, in days.
    pub days: u32,
    /// The last read failure; the previous edition stays on screen.
    pub error: Option<String>,
    /// First line shown.
    pub scroll: usize,
}

impl ScorecardView {
    #[must_use]
    pub fn new() -> Self {
        Self {
            days: rsi_common::scorecard::SCORECARD_DEFAULT_DAYS,
            ..Self::default()
        }
    }
}

/// The scorecard window after `days` in the `w` cycle: 7, 14, 28, back to 7.
#[must_use]
pub const fn next_scorecard_days(days: u32) -> u32 {
    match days {
        7 => 14,
        14 => 28,
        _ => 7,
    }
}

pub use rsi_common::scorecard::health_card_lines;

/// The scorecard as plain-text lines: a fixed-width table (the Markdown
/// edition's columns), idle projects, refusal causes, the hub line.
#[must_use]
pub fn scorecard_lines(card: &rsi_common::scorecard::WeeklyScorecard) -> Vec<String> {
    use rsi_common::scorecard::{
        format_durations, format_hub, format_refusal_causes, format_tokens_per_issue,
    };
    let mut lines = vec![format!(
        "{} to {} ({} days)",
        card.from.format("%Y-%m-%d %H:%MZ"),
        card.to.format("%Y-%m-%d %H:%MZ"),
        card.days
    )];
    let (active, idle): (Vec<_>, Vec<_>) = card.rows.iter().partition(|row| !row.is_idle());
    let mut table: Vec<[String; 9]> = vec![[
        "Project".into(),
        "Closed (opened)".into(),
        "Landed (Issues)".into(),
        "Refused".into(),
        "Withdrawn".into(),
        "Wait p50/p90".into(),
        "Gate p50/p90".into(),
        "Tokens/landed Issue".into(),
        "Mgr turns".into(),
    ]];
    for row in &active {
        let name = if row.is_harness {
            format!("{} (harness)", row.name)
        } else {
            row.name.clone()
        };
        table.push([
            name,
            format!("{} ({})", row.issues_closed, row.issues_opened),
            format!("{} ({})", row.landings, row.landed_issues),
            row.refusals.to_string(),
            row.withdrawn.to_string(),
            format_durations(&row.queue_wait),
            format_durations(&row.gate_wall),
            format_tokens_per_issue(row),
            row.manager_turns
                .map_or_else(|| "n/a".to_string(), |turns| turns.to_string()),
        ]);
    }
    lines.push(String::new());
    if active.is_empty() {
        lines.push("No project had activity in this window.".into());
    } else {
        let mut widths = [0usize; 9];
        for cells in &table {
            for (width, cell) in widths.iter_mut().zip(cells) {
                *width = (*width).max(cell.chars().count());
            }
        }
        for cells in &table {
            let line = cells
                .iter()
                .zip(widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect::<Vec<_>>()
                .join("  ");
            lines.push(line.trim_end().to_string());
        }
    }
    if !idle.is_empty() {
        let names: Vec<&str> = idle.iter().map(|row| row.name.as_str()).collect();
        lines.push(String::new());
        lines.push(format!("No activity: {}", names.join(", ")));
    }
    let refused: Vec<_> = active.iter().filter(|row| row.refusals > 0).collect();
    if !refused.is_empty() {
        lines.push(String::new());
        lines.push("Queue refusals by cause".into());
        for row in refused {
            lines.push(format!(
                "  {}: {}",
                row.name,
                format_refusal_causes(&row.refusals_by_cause)
            ));
        }
    }
    lines.push(String::new());
    lines.push(format!("Hub (daemon-wide): {}", format_hub(&card.hub)));
    if !card.incomplete_reasons.is_empty() {
        lines.push(format!(
            "Incomplete: capped reads ({}); those numbers are lower bounds",
            card.incomplete_reasons.join(", ")
        ));
    }
    lines.push(String::new());
    lines.push("Sources".into());
    for column in &card.columns {
        lines.push(format!("  {}: {}", column.key, column.source));
    }
    lines
}

impl GlobalDashboardState {
    /// The projects in display order: the home project first, then by the
    /// chosen sort (largest first), then by name.
    #[must_use]
    pub fn sorted_projects(&self) -> Vec<&ProjectDashboard> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut projects: Vec<&ProjectDashboard> = snapshot.projects.iter().collect();
        let sort = self.sort;
        let key = move |p: &ProjectDashboard| -> f64 {
            match sort {
                DashboardSort::Agents => p.agents.total as f64,
                DashboardSort::Tokens => (p.usage.input_tokens + p.usage.output_tokens) as f64,
                DashboardSort::Cost => p.usage.estimated_cost_usd,
                DashboardSort::Issues => (p.issues.open + p.issues.in_progress) as f64,
            }
        };
        projects.sort_by(|a, b| {
            b.is_home
                .cmp(&a.is_home)
                .then_with(|| key(b).total_cmp(&key(a)))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        projects
    }

    /// Rows shown: the sorted projects, then TOTAL.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.projects.len() + 1)
    }

    /// The selected project; `None` on the TOTAL row.
    #[must_use]
    pub fn selected_project(&self) -> Option<&ProjectDashboard> {
        self.sorted_projects().get(self.selected).copied()
    }

    /// Whether the TOTAL row is selected.
    #[must_use]
    pub fn total_selected(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| self.selected == snapshot.projects.len())
    }

    /// Install a snapshot, keeping the selection on the same project.
    pub fn install(&mut self, snapshot: GlobalDashboard, now: DateTime<Utc>) {
        let keep = self.selected_project().map(|p| p.id);
        let keep_total = self.total_selected();
        self.snapshot = Some(snapshot);
        self.loaded_at = Some(now);
        self.error = None;
        self.reselect(keep, keep_total);
    }

    /// Cycle the sort, keeping the selection on the same project.
    pub fn cycle_sort(&mut self) {
        let keep = self.selected_project().map(|p| p.id);
        let keep_total = self.total_selected();
        self.sort = self.sort.next();
        self.reselect(keep, keep_total);
    }

    pub fn reselect(&mut self, keep: Option<Uuid>, keep_total: bool) {
        let rows = self.row_count();
        if keep_total && rows > 0 {
            self.selected = rows - 1;
            return;
        }
        if let Some(id) = keep
            && let Some(index) = self.sorted_projects().iter().position(|p| p.id == id)
        {
            self.selected = index;
            return;
        }
        self.selected = self.selected.min(rows.saturating_sub(1));
    }

    /// The table rows in display order, TOTAL last.
    pub fn rows(&self) -> Vec<RowView<'_>> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut rows: Vec<RowView<'_>> = self
            .sorted_projects()
            .into_iter()
            .map(RowView::project)
            .collect();
        let red_total: u32 = snapshot
            .projects
            .iter()
            .filter_map(|p| p.rolling.as_ref())
            .map(|r| r.open_qa_issues)
            .sum();
        rows.push(RowView {
            name: "TOTAL",
            is_home: false,
            is_total: true,
            pm_status: None,
            agents: &snapshot.totals.agents,
            usage: &snapshot.totals.usage,
            issues: &snapshot.totals.issues,
            landings: &snapshot.totals.landings,
            red_qa: red_total,
            green_age_secs: None,
            has_rolling: false,
        });
        rows
    }

    /// Whether the RPC reported a capped (lower-bound) snapshot.
    #[must_use]
    pub fn incomplete(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.totals.incomplete
                || snapshot.projects_incomplete
                || !snapshot.incomplete_reasons.is_empty()
        })
    }

    /// The detail band for the selected row: agents by provider × model
    /// (× effort), tokens and cost by provider × model, and Issue flow.
    #[must_use]
    pub fn detail_lines(&self) -> Vec<String> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let window = snapshot.window.as_str();
        let (name, agents, usage_by_model, issues, reviews, landings, extra) =
            if let Some(project) = self.selected_project() {
                let seat = project.pm_seat.as_ref().map_or_else(
                    || "no PM seat".to_string(),
                    |seat| format!("PM seat {}", seat.status),
                );
                let home = if project.is_home {
                    " · home project"
                } else {
                    ""
                };
                (
                    format!("{}{home} · {seat}", project.name),
                    &project.agents,
                    &project.usage_by_model,
                    &project.issues,
                    project.reviews,
                    &project.landings,
                    project.rolling.as_ref().map(|rolling| {
                        match (rolling.open_qa_issues, rolling.qa_green_age_secs) {
                            (0, Some(age)) => format!("QA green {} ago", fmt_age(age)),
                            (0, None) => "QA no full-library green yet".to_string(),
                            (n, _) => format!("QA {n} red"),
                        }
                    }),
                )
            } else {
                let totals = &snapshot.totals;
                let mut extra = None;
                if !snapshot.incomplete_reasons.is_empty() {
                    extra = Some(format!(
                        "Incomplete (lower bound): {}",
                        snapshot.incomplete_reasons.join(", ")
                    ));
                }
                (
                    "TOTAL · every project".to_string(),
                    &totals.agents,
                    &totals.usage_by_model,
                    &totals.issues,
                    totals.reviews,
                    &totals.landings,
                    extra,
                )
            };
        let mut lines = vec![name];
        let mut roles = format!(
            "Agents {} live · {} mgr · {} lead · {} wrk · {} rev",
            agents.total, agents.managers, agents.leads, agents.workers, agents.reviewers
        );
        if agents.other > 0 {
            roles.push_str(&format!(" · {} other", agents.other));
        }
        lines.push(roles);
        let by_model: Vec<String> = agents
            .by_model
            .iter()
            .filter(|g| g.count > 0)
            .map(|g| match g.effort.as_deref().filter(|e| !e.is_empty()) {
                Some(effort) => format!("{} {} {} ×{}", g.provider, g.model, effort, g.count),
                None => format!("{} {} ×{}", g.provider, g.model, g.count),
            })
            .collect();
        if by_model.is_empty() {
            lines.push("By model: no live agents".to_string());
        } else {
            lines.push(format!("By model: {}", joined(by_model, 6)));
        }
        let usage: Vec<String> = usage_by_model.iter().map(model_usage_line).collect();
        if usage.is_empty() {
            lines.push(format!("Usage {window}: none"));
        } else {
            lines.push(format!("Usage {window}: {}", joined(usage, 4)));
        }
        lines.push(format!(
            "Issues: {} open · {} in progress · {} created · {} closed in {window} · {} operator request{} · landings {} published, {} refused",
            issues.open,
            issues.in_progress,
            issues.created_in_window,
            issues.closed_in_window,
            issues.open_operator_requests,
            if issues.open_operator_requests == 1 { "" } else { "s" },
            landings.published,
            landings.refused,
        ));
        if reviews != Default::default() {
            lines.push(reviews.to_string());
        }
        if let Some(extra) = extra {
            lines.push(extra);
        }
        lines
    }

    /// The pane is shown when forced on, or by default at a wide terminal.
    #[must_use]
    pub fn pane_visible(&self, inner_width: u16) -> bool {
        self.pane_override
            .unwrap_or(inner_width >= PANE_AUTO_MIN_WIDTH)
    }
}

/// The age of a snapshot, `12s ago`.
#[must_use]
pub fn snapshot_age(as_of: DateTime<Utc>, now: DateTime<Utc>) -> String {
    format!("{} ago", fmt_age((now - as_of).num_seconds()))
}

/// The dashboard owns typed text while its input bar is active, so the overlay
/// leader must not take Space.
#[must_use]
pub fn owns_text_entry(state: &GlobalDashboardState) -> bool {
    state.focus == DashboardFocus::Input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_and_window_cycle_back_to_their_start() {
        let mut sort = DashboardSort::default();
        for _ in 0..4 {
            sort = sort.next();
        }
        assert_eq!(sort, DashboardSort::Agents);
        let window = next_window(next_window(next_window(DashboardWindow::Hour)));
        assert_eq!(window, DashboardWindow::Hour);
        assert!(!owns_text_entry(&GlobalDashboardState::default()));
    }

    #[test]
    fn scorecard_view_cycles_its_window_and_renders_an_aligned_table() {
        use rsi_common::scorecard::{ScorecardHub, ScorecardProjectRow, WeeklyScorecard};
        assert_eq!(ScorecardView::new().days, 7);
        assert_eq!(
            next_scorecard_days(next_scorecard_days(next_scorecard_days(7))),
            7
        );
        let from = DateTime::parse_from_rfc3339("2026-10-22T06:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let row = |name: &str, landings: u64| ScorecardProjectRow {
            project_id: Uuid::new_v4(),
            name: name.into(),
            landings,
            ..ScorecardProjectRow::default()
        };
        let mut rsi = row("Rsi", 646);
        rsi.is_harness = true;
        rsi.refusals = 3;
        rsi.refusals_by_cause.insert("gate_failed".into(), 3);
        let card = WeeklyScorecard {
            from,
            to: from + chrono::Duration::days(7),
            days: 7,
            rows: vec![rsi, row("agent-toolkit-for-aws-rs", 15), row("Arena", 0)],
            hub: ScorecardHub {
                restarts_lower_bound: 52,
                ..ScorecardHub::default()
            },
            ..WeeklyScorecard::default()
        };
        let lines = scorecard_lines(&card);
        assert_eq!(lines[0], "2026-10-22 06:30Z to 2026-10-29 06:30Z (7 days)");
        let header = lines
            .iter()
            .position(|line| line.starts_with("Project"))
            .unwrap();
        let landed = lines[header].find("Landed (Issues)").unwrap();
        assert!(lines[header + 1].starts_with("Rsi (harness)"));
        assert_eq!(&lines[header + 1][landed..landed + 7], "646 (0)");
        assert!(lines[header + 2].starts_with("agent-toolkit-for-aws-rs"));
        assert!(lines.contains(&"No activity: Arena".to_string()));
        assert!(lines.contains(&"  Rsi: gate_failed 3".to_string()));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Hub (daemon-wide): daemon restarts at least 52"))
        );
    }

    #[test]
    fn health_card_grades_unrounded_weekly_gate_and_marks_incomplete_data() {
        use rsi_common::scorecard::{
            ScorecardDurations, ScorecardProjectRow, ScorecardQueueHealth, ScorecardTokens,
            WeeklyScorecard, render_markdown,
        };
        let mut card = WeeklyScorecard {
            days: 7,
            rows: vec![ScorecardProjectRow {
                is_harness: true,
                landings: 3,
                issues_closed: 2,
                issues_opened: 3,
                queue_health: Some(ScorecardQueueHealth {
                    gate_wall: ScorecardDurations {
                        samples: 3,
                        median_secs: Some(1200.0),
                        p90_secs: Some(1800.0),
                    },
                    timing_eligible: 3,
                    ..Default::default()
                }),
                tokens: ScorecardTokens {
                    landed_issues_bound: 1,
                    landed_issues_unbound: 2,
                    sessions: 2,
                    per_landed_issue: Some(1000),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let render =
            |card: &WeeklyScorecard, stale| health_card_lines(card, None, stale, false).join("\n");
        let text = render(&card, false);
        assert!(text.contains("Gate wall per admitted entry p50/p90: 20m / 30m — PASS"));
        assert!(text.contains("3 / 3 timed, 0 pre-admission, 0 missing"));
        let markdown = render_markdown(&card);
        for line in text.lines() {
            assert!(markdown.contains(line), "{line}");
        }
        assert!(text.contains("2 closed / 3 opened"));
        assert!(text.contains("1 of 3 bound"));
        assert!(text.contains("Rolling full-QA coverage (daemon queue confirmation clock): UNGRADED; evidence unavailable"));
        card.rows[0]
            .queue_health
            .as_mut()
            .unwrap()
            .gate_wall
            .median_secs = Some(1200.1);
        assert!(render(&card, false).contains("OVER TARGET"));
        card.days = 14;
        assert!(render(&card, false).contains("UNGRADED"));
        card.days = 7;
        card.incomplete_reasons.push("queue_entries".into());
        assert!(render(&card, false).contains("CAPPED / UNGRADED"));
        assert!(render(&card, true).contains("STALE"));
        let health = card.rows[0].queue_health.as_mut().unwrap();
        health.gate_wall = ScorecardDurations::default();
        health.missing_timing = 3;
        assert!(render(&card, false).contains("n/a — UNGRADED (target ≤20m)"));
        assert!(render(&card, false).contains("0 / 3 timed, 0 pre-admission, 3 missing"));
        card.rows[0].tokens = ScorecardTokens::default();
        assert!(render(&card, false).contains("n/a (0 of 0 bound)"));
        card.rows.clear();
        assert!(render(&card, false).contains("RSI project: unavailable"));
    }
}
