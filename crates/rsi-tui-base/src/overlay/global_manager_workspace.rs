//! Manager workspace (`gm`) state (#4228 slice 4): the seat rows, health,
//! columns and summaries. `rsi::overlay::global_manager_workspace` re-exports
//! it and keeps the reads, the seat conversation and the keys.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rsi_common::global_manager::{
    GlobalManagerGrantV1, GlobalManagerWorkspaceV1, GlobalSeatSessionV1, GlobalWorkspaceProjectV1,
    SeatPredecessorV1,
};
use rsi_common::manager_node_workspace::{ManagerNodeChildV1, ManagerNodeWorkspaceV1};
use rsi_common::manager_tier_routing::ManagerNodeRefV1;
use rsi_common::types::SessionStatus;
use uuid::Uuid;

use crate::overlay::global_manager_workspace_launch::LaunchForm;

/// While the workspace is open, re-read the snapshot this often.
pub const AUTO_REFRESH: Duration = Duration::from_secs(15);

/// The in-view way to fill a seat; shown in the empty, missing and revoked
/// states.
pub const LAUNCH_HINT: &str = "press n to launch and appoint a manager";

/// The command that appoints an existing session as the seat.
pub const APPOINT_HINT: &str = ":manager global appoint [project names...]";

/// Below this inner width the seat list and the conversation take turns
/// (Tab switches) instead of sitting side by side.
pub const SPLIT_MIN_WIDTH: u16 = 96;

/// One seat's health, worst first. Shared by the global seat and each PM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatHealth {
    /// The grant or scope was revoked: the seat holds no authority.
    Revoked,
    /// No seat appointed, or its session no longer exists.
    Missing,
    /// The PM's policy is paused by the operator.
    Paused,
    /// Waiting on the operator (an approval or a pending question).
    Waiting,
    /// Failed or interrupted.
    Stopped,
    /// Starting or running a turn.
    Active,
    /// Between turns; mail and wakes resume it.
    Idle,
}

impl SeatHealth {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Revoked => "REVOKED",
            Self::Missing => "MISSING",
            Self::Paused => "PAUSED",
            Self::Waiting => "WAITING",
            Self::Stopped => "STOPPED",
            Self::Active => "ACTIVE",
            Self::Idle => "IDLE",
        }
    }

    pub const fn from_status(status: SessionStatus, pending_question: bool) -> Self {
        if pending_question {
            return Self::Waiting;
        }
        match status {
            SessionStatus::WaitingApproval => Self::Waiting,
            SessionStatus::Starting | SessionStatus::Running => Self::Active,
            SessionStatus::Completed => Self::Idle,
            SessionStatus::Failed | SessionStatus::Interrupted => Self::Stopped,
            SessionStatus::Archived | SessionStatus::Deleted => Self::Missing,
            _ => Self::Idle,
        }
    }

    /// What the operator can do about a seat in this state, if anything.
    #[must_use]
    pub const fn action(self) -> Option<&'static str> {
        match self {
            Self::Revoked => Some(
                "Revoked: this seat holds no authority. Press n to launch and appoint a new manager.",
            ),
            Self::Missing => {
                Some("No live manager in this seat. Press n to launch and appoint one.")
            }
            Self::Paused => {
                Some("Paused by the operator's policy; resume it with :manager policy.")
            }
            Self::Waiting => Some("Waiting on the operator: answer its question or approval."),
            Self::Stopped => {
                Some("The seat session stopped. Press i to resume it, or n to replace it.")
            }
            Self::Active | Self::Idle => None,
        }
    }
}

/// The global seat's health under `grant`.
#[must_use]
pub fn seat_health(grant: &GlobalManagerGrantV1, seat: Option<&GlobalSeatSessionV1>) -> SeatHealth {
    if grant.state != "active" {
        return SeatHealth::Revoked;
    }
    seat.map_or(SeatHealth::Missing, |seat| {
        SeatHealth::from_status(seat.status, seat.pending_question)
    })
}

/// One granted project's PM health.
#[must_use]
pub fn pm_health(project: &GlobalWorkspaceProjectV1) -> SeatHealth {
    let overview = &project.overview;
    let policy = overview.policy.as_ref();
    if project.scope_revoked || policy.is_some_and(|policy| policy.revoked) {
        return SeatHealth::Revoked;
    }
    let Some(manager) = &overview.manager else {
        return SeatHealth::Missing;
    };
    if policy.is_some_and(|policy| policy.paused) {
        return SeatHealth::Paused;
    }
    SeatHealth::from_status(manager.status, manager.pending_question)
}

/// A selectable row of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRow {
    /// The global manager seat.
    Seat,
    /// `projects[index]`.
    Project(usize),
    /// `missing_project_ids[index]`: granted, but the project is gone.
    MissingProject(usize),
    /// #1240: `node.children[index]`: a child portfolio node or area.
    Child(usize),
    /// #1627: an earlier session of a seat (a rotation or succession), read
    /// only. `child` is `None` for the console's own seat, else the child
    /// whose seat it belonged to; `index` is into that seat's `predecessors`.
    Predecessor { child: Option<usize>, index: usize },
}

/// The manager level a seat sits at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatLevel {
    /// The global seat above every project.
    Global,
    /// A project's manager (PM).
    Project,
    /// #1240: a portfolio node of any tier (`SeatEntry::tier` names it).
    Portfolio,
    /// #1240: an area node inside a project.
    Area,
}

impl SeatLevel {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::Project => "PM",
            Self::Portfolio => "NODE",
            Self::Area => "AREA",
        }
    }
}

/// One manager seat at any level: what the list shows and what the
/// conversation pane binds to.
#[derive(Debug, Clone, PartialEq)]
pub struct SeatEntry {
    pub row: WorkspaceRow,
    pub level: SeatLevel,
    /// A portfolio seat's tier label ("pinnacle", "global", ...).
    pub tier: Option<String>,
    /// Indentation level in the seat list (0 = top).
    pub depth: usize,
    pub label: String,
    pub health: SeatHealth,
    /// The live seat session, when one exists.
    pub session_id: Option<Uuid>,
    /// The project the seat governs (PM) or lives in (global seat).
    pub project_id: Option<Uuid>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context_fill_pct: Option<f64>,
    pub cost_usd: Option<f64>,
    pub updated_at: Option<DateTime<Utc>>,
    /// Issues open / in progress / operator requests (a sum for the global seat).
    pub issues: Option<(i64, i64, i64)>,
    /// Running, waiting, questions, approvals (a sum for the global seat).
    pub activity: Option<(i64, i64, i64, i64)>,
}

/// Where keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceFocus {
    /// The seat list.
    #[default]
    Seats,
    /// The conversation transcript (j/k scroll).
    Conversation,
    /// The conversation's input bar (typing).
    Input,
}

#[derive(Debug, Default)]
pub struct GlobalManagerWorkspaceState {
    /// `None` until the first snapshot arrives.
    pub snapshot: Option<GlobalManagerWorkspaceV1>,
    pub selected: usize,
    /// The last refresh failure; the previous snapshot stays on screen.
    pub error: Option<String>,
    /// The last success (an appointment), cleared by the next error.
    pub notice: Option<String>,
    pub loaded_at: Option<DateTime<Utc>>,
    pub last_attempt: Option<Instant>,
    pub focus: WorkspaceFocus,
    /// The instantiate-a-manager form, while open.
    pub launch: Option<LaunchForm>,
    pub coverage: Option<super::manager_coverage::CoverageForm>,
    /// #1240: the node this console shows; `None` is the global (`gm`).
    pub target: Option<ManagerNodeRefV1>,
    /// #1240: the node snapshot behind `snapshot` when `target` is set.
    pub node: Option<ManagerNodeWorkspaceV1>,
    /// #2502: the Budget panel (`b`), while open.
    pub budget: Option<crate::overlay::gm_budget::BudgetPanel>,
}

pub fn sum<I: IntoIterator<Item = i64>>(values: I) -> i64 {
    values.into_iter().sum()
}

impl GlobalManagerWorkspaceState {
    /// Rows in display order: the seat, then each project, then each granted
    /// project that no longer exists. Empty without a grant.
    #[must_use]
    pub fn rows(&self) -> Vec<WorkspaceRow> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        if let Some(node) = &self.node {
            return node_rows(node);
        }
        if snapshot.grant.is_none() {
            return Vec::new();
        }
        std::iter::once(WorkspaceRow::Seat)
            .chain(predecessor_rows(snapshot.seat.as_ref(), None))
            .chain((0..snapshot.projects.len()).map(WorkspaceRow::Project))
            .chain((0..snapshot.missing_project_ids.len()).map(WorkspaceRow::MissingProject))
            .collect()
    }

    #[must_use]
    pub fn selected_row(&self) -> Option<WorkspaceRow> {
        self.rows().get(self.selected).copied()
    }

    /// Whether there is a seat list to show (a grant, or any node snapshot).
    #[must_use]
    pub fn has_seats(&self) -> bool {
        self.node.is_some() || self.grant().is_some()
    }

    #[must_use]
    pub fn child(&self, index: usize) -> Option<&ManagerNodeChildV1> {
        self.node.as_ref().and_then(|node| node.children.get(index))
    }

    #[must_use]
    pub fn grant(&self) -> Option<&GlobalManagerGrantV1> {
        self.snapshot.as_ref().and_then(|s| s.grant.as_ref())
    }

    #[must_use]
    pub fn project(&self, index: usize) -> Option<&GlobalWorkspaceProjectV1> {
        self.snapshot.as_ref().and_then(|s| s.projects.get(index))
    }

    /// The global seat's session id, when the seat session still exists.
    #[must_use]
    pub fn seat_session_id(&self) -> Option<Uuid> {
        self.snapshot
            .as_ref()
            .and_then(|s| s.seat.as_ref())
            .map(|seat| seat.session_id)
    }

    /// The seat behind `row`.
    #[must_use]
    pub fn seat(&self, row: WorkspaceRow) -> Option<SeatEntry> {
        let snapshot = self.snapshot.as_ref()?;
        if let Some(node) = &self.node {
            match row {
                WorkspaceRow::Seat => return node_seat(node),
                WorkspaceRow::Child(index) => return child_seat(node.children.get(index)?, index),
                WorkspaceRow::Project(index) => {
                    let mut entry = self.project_seat(row, snapshot.projects.get(index)?);
                    entry.depth = node_project_depth(node, entry.project_id);
                    return Some(entry);
                }
                WorkspaceRow::Predecessor { child, index } => {
                    return predecessor_seat(self, node, child, index);
                }
                WorkspaceRow::MissingProject(_) => {}
            }
        }
        match row {
            WorkspaceRow::Child(_) => None,
            WorkspaceRow::Predecessor { child: None, index } => {
                let owner = self.seat(WorkspaceRow::Seat)?;
                let prior = snapshot.seat.as_ref()?.predecessors.get(index)?;
                Some(predecessor_entry(&owner, row, prior))
            }
            WorkspaceRow::Predecessor { .. } => None,
            WorkspaceRow::Seat => {
                let grant = snapshot.grant.as_ref()?;
                let seat = snapshot.seat.as_ref();
                let overviews = || snapshot.projects.iter().map(|p| &p.overview);
                Some(SeatEntry {
                    row,
                    level: SeatLevel::Global,
                    tier: None,
                    depth: 0,
                    label: "global manager".into(),
                    health: seat_health(grant, seat),
                    session_id: seat.map(|s| s.session_id),
                    project_id: seat.and_then(|s| s.project_id),
                    model: seat.and_then(|s| s.model.clone()),
                    effort: None,
                    context_fill_pct: seat.and_then(|s| s.context_fill_pct),
                    cost_usd: seat.and_then(|s| s.cost_usd),
                    updated_at: seat.map(|s| s.updated_at),
                    issues: Some((
                        sum(overviews().map(|o| o.issues.open)),
                        sum(overviews().map(|o| o.issues.in_progress)),
                        sum(overviews().map(|o| o.issues.open_operator_requests)),
                    )),
                    activity: Some((
                        sum(overviews().map(|o| o.running_sessions)),
                        sum(overviews().map(|o| o.waiting_approval_sessions)),
                        sum(overviews().map(|o| o.pending_questions)),
                        sum(overviews().map(|o| o.pending_approvals)),
                    )),
                })
            }
            WorkspaceRow::Project(index) => {
                Some(self.project_seat(row, snapshot.projects.get(index)?))
            }
            WorkspaceRow::MissingProject(index) => {
                let id = *snapshot.missing_project_ids.get(index)?;
                Some(SeatEntry {
                    row,
                    level: SeatLevel::Project,
                    tier: None,
                    depth: 1,
                    label: format!("deleted {}", short(id)),
                    health: SeatHealth::Missing,
                    session_id: None,
                    project_id: None,
                    model: None,
                    effort: None,
                    context_fill_pct: None,
                    cost_usd: None,
                    updated_at: None,
                    issues: None,
                    activity: None,
                })
            }
        }
    }

    /// A project's PM seat row.
    pub fn project_seat(&self, row: WorkspaceRow, project: &GlobalWorkspaceProjectV1) -> SeatEntry {
        let mut entry = pm_entry(project);
        entry.row = row;
        entry
    }

    /// Every seat in display order.
    #[must_use]
    pub fn seats(&self) -> Vec<SeatEntry> {
        self.rows()
            .into_iter()
            .filter_map(|row| self.seat(row))
            .collect()
    }

    #[must_use]
    pub fn selected_seat(&self) -> Option<SeatEntry> {
        self.selected_row().and_then(|row| self.seat(row))
    }

    /// The selected project's live effective ceilings, supplied by the daemon.
    #[must_use]
    pub fn selected_cap_line(&self) -> Option<String> {
        let seat = self.selected_seat()?;
        if seat.level != SeatLevel::Project {
            return None;
        }
        let project_id = seat.project_id?;
        let caps = self
            .snapshot
            .as_ref()?
            .projects
            .iter()
            .find(|project| project.overview.project_id == project_id)?
            .overview
            .policy
            .as_ref()?
            .effective_caps
            .as_ref()?;
        let providers = caps
            .provider_limits
            .iter()
            .map(|limit| format!("{:?} {}", limit.provider, limit.max_active))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "Effective caps · active {} · created sessions {} · containers {} · spend {} · provider ceilings [{}]",
            caps.max_active_sessions,
            caps.created_windows_label(),
            caps.max_created_containers,
            caps.max_spend_usd
                .map_or_else(|| "uncapped".into(), |spend| format!("${spend}")),
            providers,
        ))
    }

    /// The session the conversation pane shows: the selected seat's.
    #[must_use]
    pub fn conversation_session_id(&self) -> Option<Uuid> {
        self.selected_seat().and_then(|seat| seat.session_id)
    }

    /// Select the first row matching `pred`; false when none does.
    pub fn select_where(&mut self, pred: impl Fn(&SeatEntry) -> bool) -> bool {
        match self.seats().iter().position(pred) {
            Some(index) => {
                self.selected = index;
                true
            }
            None => false,
        }
    }

    /// Install a fresh snapshot, keeping the selection on the same row kind
    /// and project where it still exists.
    /// #1240: install a node snapshot (`target` must name it).
    pub fn install_node(&mut self, node: ManagerNodeWorkspaceV1, now: DateTime<Utc>) {
        let keep_child = match self.selected_row() {
            Some(WorkspaceRow::Child(index)) => self.child(index).map(|child| child.node),
            _ => None,
        };
        self.node = Some(node.clone());
        self.install(node.into_global(), now);
        if let Some(keep) = keep_child {
            let rows = self.rows();
            if let Some(position) = rows.iter().position(|row| {
                matches!(row, WorkspaceRow::Child(index)
                    if self.child(*index).is_some_and(|child| child.node == keep))
            }) {
                self.selected = position;
            }
        }
    }

    pub fn install(&mut self, snapshot: GlobalManagerWorkspaceV1, now: DateTime<Utc>) {
        let keep_project = match self.selected_row() {
            Some(WorkspaceRow::Project(index)) => {
                self.project(index).map(|p| p.overview.project_id)
            }
            _ => None,
        };
        self.snapshot = Some(snapshot);
        self.loaded_at = Some(now);
        self.error = None;
        let rows = self.rows();
        let target = keep_project.and_then(|id| {
            rows.iter().position(|row| {
                matches!(row, WorkspaceRow::Project(index)
                    if self.project(*index).is_some_and(|p| p.overview.project_id == id))
            })
        });
        self.selected = target
            .unwrap_or(self.selected)
            .min(rows.len().saturating_sub(1));
    }

    /// One line describing the grant (or its absence): `grant_lines` joined.
    #[must_use]
    pub fn grant_line(&self, projects: &[rsi_common::types::Project]) -> String {
        self.grant_lines(projects).join(" · ")
    }

    /// The grant as two facts rows: what the seat may do (version, state, PM
    /// policy, launches), then the projects it oversees. Facts are separated by
    /// ` · ` so a renderer can wrap between them, never inside one.
    #[must_use]
    pub fn grant_lines(&self, projects: &[rsi_common::types::Project]) -> Vec<String> {
        let Some(grant) = self.grant() else {
            return vec!["No global manager is appointed.".into()];
        };
        let names: Vec<String> = grant
            .project_ids
            .iter()
            .map(|id| {
                projects
                    .iter()
                    .find(|project| project.id == *id)
                    .map_or_else(|| short(*id), |project| project.name.clone())
            })
            .collect();
        let launches: Vec<String> = grant
            .allowed_launches
            .iter()
            .map(|launch| {
                format!(
                    "{:?}/{}/{}",
                    launch.provider,
                    launch.model,
                    launch.effort_label()
                )
            })
            .collect();
        let launches = if launches.is_empty() {
            "none".to_string()
        } else {
            launches.join(", ")
        };
        let count = grant.project_ids.len();
        vec![
            format!(
                "Grant v{} {} · PM policy {:?} · launches {launches}",
                grant.grant_version, grant.state, grant.project_policy.mode,
            ),
            format!(
                "{count} project{} · {}",
                if count == 1 { "" } else { "s" },
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                },
            ),
        ]
    }
}

/// How a node is named in the console: its tier, project or area.
pub fn node_ref_text(node: ManagerNodeRefV1, projects: &[rsi_common::types::Project]) -> String {
    match node {
        ManagerNodeRefV1::Portfolio { node_id } => format!("portfolio node {}", short(node_id)),
        ManagerNodeRefV1::Project { project_id } => projects
            .iter()
            .find(|project| project.id == project_id)
            .map_or_else(
                || format!("project {}", short(project_id)),
                |project| format!("project {}", project.name),
            ),
        ManagerNodeRefV1::Area { node_id } => format!("area {}", short(node_id)),
    }
}

/// `tokens/min $/h` of one fleet window.
pub fn rate(usage: &rsi_common::fleet::FleetUsage, seconds: i64) -> String {
    let tpm = usage.tokens_per_minute(seconds);
    let tokens = if tpm >= 1000.0 {
        format!("{:.1}k", tpm / 1000.0)
    } else {
        format!("{tpm:.0}")
    };
    format!("{tokens} tok/min ${:.2}/h", usage.cost_per_hour(seconds))
}

impl GlobalManagerWorkspaceState {
    /// #1240: the console title (`None` for the global's `gm` console).
    #[must_use]
    pub fn node_title(&self) -> Option<String> {
        self.target?;
        let Some(node) = self.node.as_ref() else {
            return Some("Manager console".into());
        };
        Some(match node.node {
            ManagerNodeRefV1::Portfolio { .. } => format!("{} manager console", node.label),
            ManagerNodeRefV1::Project { .. } => format!("Project manager console · {}", node.label),
            ManagerNodeRefV1::Area { node_id } => {
                format!("Area manager console · {}", short(node_id))
            }
        })
    }

    /// #1240: the node console's header: where the node sits, its grant,
    /// its fleet rollup and the escalations waiting on it.
    #[must_use]
    pub fn node_lines(&self, projects: &[rsi_common::types::Project]) -> Vec<String> {
        let Some(node) = &self.node else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        let above = node.parent.map_or_else(
            || "the operator".to_string(),
            |p| node_ref_text(p, projects),
        );
        let below = node.children.len();
        lines.push(format!(
            "Reports to {above} · {below} child{} · {} project{} covered",
            if below == 1 { "" } else { "ren" },
            node.projects.len() + node.missing_project_ids.len(),
            if node.projects.len() + node.missing_project_ids.len() == 1 {
                ""
            } else {
                "s"
            },
        ));
        match node.node {
            ManagerNodeRefV1::Portfolio { .. } => {
                let mut line = self.grant_line(projects);
                if let Some(grantor) = &node.grantor {
                    line.push_str(&format!(" · granted by {grantor}"));
                }
                lines.push(line);
                if let Some(handoff) = &node.last_seat_handoff {
                    let reference = handoff.handoff.as_deref().map_or_else(String::new, |text| {
                        format!(" · handoff {}", text.chars().take(80).collect::<String>())
                    });
                    let changed = if handoff.handoff_changed_after_appointment {
                        " · handoff edited after the handover"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "Seat handed on {} -> {} at {}{reference}{changed}",
                        short(handoff.old_seat),
                        short(handoff.new_seat),
                        handoff.handed_at.format("%Y-%m-%d %H:%MZ"),
                    ));
                }
            }
            ManagerNodeRefV1::Project { .. } => {
                if let Some(project) = node.projects.first() {
                    let scope = project.overview.manager.as_ref().map_or_else(
                        || "no PM seat".into(),
                        |m| format!("PM scope v{}", m.scope_version),
                    );
                    let policy = project.overview.policy.as_ref().map_or_else(
                        || "no policy".into(),
                        |policy| {
                            format!(
                                "policy v{} {:?}{}{}",
                                policy.policy_version,
                                policy.mode,
                                if policy.paused { " paused" } else { "" },
                                if policy.revoked { " revoked" } else { "" },
                            )
                        },
                    );
                    lines.push(format!("{scope} · {policy}"));
                }
            }
            ManagerNodeRefV1::Area { .. } => {
                if let Some(area) = &node.area {
                    let selector = match &area.selector {
                        Some(rsi_common::manager_nodes::ManagerNodeSelectorV1::Selected {
                            group_ids,
                            epic_ids,
                        }) => format!(
                            "{} group{}, {} epic{}",
                            group_ids.len(),
                            if group_ids.len() == 1 { "" } else { "s" },
                            epic_ids.len(),
                            if epic_ids.len() == 1 { "" } else { "s" },
                        ),
                        _ => "whole project".into(),
                    };
                    lines.push(format!(
                        "Area grant v{} {} · {selector} in {}",
                        area.grant_version,
                        if area.active { "active" } else { "revoked" },
                        node_ref_text(
                            ManagerNodeRefV1::Project {
                                project_id: area.project_id
                            },
                            projects
                        ),
                    ));
                }
            }
        }
        let fleet = &node.fleet;
        lines.push(format!(
            "Fleet {} active · 5m {} · 1h {} · 24h {} invocations{}",
            fleet.active,
            rate(&fleet.totals[0], rsi_common::fleet::FLEET_WINDOWS[0]),
            rate(&fleet.totals[1], rsi_common::fleet::FLEET_WINDOWS[1]),
            fleet.totals[2].invocations,
            if fleet.agents_truncated || fleet.usage_truncated {
                " (partial)"
            } else {
                ""
            },
        ));
        if let Some(first) = node.escalations.first() {
            lines.push(format!(
                "{} escalation{} waiting on this node{}: {}",
                node.escalations.len(),
                if node.escalations.len() == 1 { "" } else { "s" },
                if node.escalations_truncated { "+" } else { "" },
                first.reason
            ));
        }
        lines
    }
}

/// The predecessor rows listed under a seat.
pub fn predecessor_rows(
    seat: Option<&GlobalSeatSessionV1>,
    child: Option<usize>,
) -> impl Iterator<Item = WorkspaceRow> {
    (0..seat.map_or(0, |seat| seat.predecessors.len()))
        .map(move |index| WorkspaceRow::Predecessor { child, index })
}

/// #1627: a predecessor row: the owner's level one step deeper, bound to the
/// earlier session so the conversation pane shows it read only.
pub fn predecessor_entry(
    owner: &SeatEntry,
    row: WorkspaceRow,
    prior: &SeatPredecessorV1,
) -> SeatEntry {
    let health = match SeatHealth::from_status(prior.status, false) {
        SeatHealth::Missing => SeatHealth::Idle,
        health => health,
    };
    SeatEntry {
        row,
        level: owner.level,
        tier: owner.tier.clone(),
        depth: owner.depth + 1,
        label: format!("↳ prior {}", short(prior.session_id)),
        health,
        session_id: Some(prior.session_id),
        project_id: prior.project_id,
        model: prior.model.clone(),
        effort: None,
        context_fill_pct: prior.context_fill_pct,
        cost_usd: prior.cost_usd,
        updated_at: Some(prior.updated_at),
        issues: None,
        activity: None,
    }
}

pub fn predecessor_seat(
    state: &GlobalManagerWorkspaceState,
    node: &ManagerNodeWorkspaceV1,
    child: Option<usize>,
    index: usize,
) -> Option<SeatEntry> {
    let row = WorkspaceRow::Predecessor { child, index };
    let (owner, seat) = match child {
        None => (state.seat(WorkspaceRow::Seat)?, node.seat.as_ref()?),
        Some(child) => (
            state.seat(WorkspaceRow::Child(child))?,
            node.children.get(child)?.seat.as_ref()?,
        ),
    };
    Some(predecessor_entry(
        &owner,
        row,
        seat.predecessors.get(index)?,
    ))
}

pub fn short(id: Uuid) -> String {
    id.to_string()[..8].to_string()
}

/// A covered project's PM seat row (depth 1).
pub fn pm_entry(project: &GlobalWorkspaceProjectV1) -> SeatEntry {
    let overview = &project.overview;
    let manager = overview.manager.as_ref();
    SeatEntry {
        row: WorkspaceRow::Seat,
        level: SeatLevel::Project,
        tier: None,
        depth: 1,
        label: overview.name.clone(),
        health: pm_health(project),
        session_id: manager.map(|m| m.session_id),
        project_id: Some(overview.project_id),
        model: manager.and_then(|m| m.model.clone()),
        effort: manager.and_then(|m| m.effort.clone()),
        context_fill_pct: manager.and_then(|m| m.context_fill_pct),
        cost_usd: manager.and_then(|m| m.cost_usd),
        updated_at: manager.map(|m| m.updated_at),
        issues: Some((
            overview.issues.open,
            overview.issues.in_progress,
            overview.issues.open_operator_requests,
        )),
        activity: Some((
            overview.running_sessions,
            overview.waiting_approval_sessions,
            overview.pending_questions,
            overview.pending_approvals,
        )),
    }
}

/// The child portfolio node covering `project`, if one is listed.
pub fn covering_child(node: &ManagerNodeWorkspaceV1, project: Uuid) -> Option<usize> {
    node.children.iter().position(|child| {
        matches!(child.node, ManagerNodeRefV1::Portfolio { .. })
            && child.project_ids.contains(&project)
    })
}

/// #1240: a node's rows: its seat; each child portfolio node with the
/// projects it covers beneath it; the projects the node manages directly;
/// child areas; granted projects that are gone.
pub fn node_rows(node: &ManagerNodeWorkspaceV1) -> Vec<WorkspaceRow> {
    let mut rows = vec![WorkspaceRow::Seat];
    rows.extend(predecessor_rows(node.seat.as_ref(), None));
    if !matches!(node.node, ManagerNodeRefV1::Portfolio { .. }) {
        // A project or area node: its own project is the seat row's.
        for index in 0..node.children.len() {
            push_child(&mut rows, node, index);
        }
        return rows;
    }
    for (index, child) in node.children.iter().enumerate() {
        if !matches!(child.node, ManagerNodeRefV1::Portfolio { .. }) {
            continue;
        }
        push_child(&mut rows, node, index);
        rows.extend(
            node.projects
                .iter()
                .enumerate()
                .filter(|(_, project)| child.project_ids.contains(&project.overview.project_id))
                .map(|(position, _)| WorkspaceRow::Project(position)),
        );
    }
    rows.extend(
        node.projects
            .iter()
            .enumerate()
            .filter(|(_, project)| covering_child(node, project.overview.project_id).is_none())
            .map(|(position, _)| WorkspaceRow::Project(position)),
    );
    for (index, child) in node.children.iter().enumerate() {
        if matches!(child.node, ManagerNodeRefV1::Area { .. }) {
            push_child(&mut rows, node, index);
        }
    }
    rows.extend((0..node.missing_project_ids.len()).map(WorkspaceRow::MissingProject));
    rows
}

/// A child's row followed by its seat's predecessors.
pub fn push_child(rows: &mut Vec<WorkspaceRow>, node: &ManagerNodeWorkspaceV1, index: usize) {
    rows.push(WorkspaceRow::Child(index));
    rows.extend(predecessor_rows(
        node.children[index].seat.as_ref(),
        Some(index),
    ));
}

/// A project row sits under the child node covering it (depth 2), else
/// directly under the node (depth 1).
pub fn node_project_depth(node: &ManagerNodeWorkspaceV1, project: Option<Uuid>) -> usize {
    match project {
        Some(id) if covering_child(node, id).is_some() => 2,
        _ => 1,
    }
}

/// Health of a seat that has no PM policy: revoked, missing, else its
/// session's status.
pub fn node_health(state: &str, seat: Option<&GlobalSeatSessionV1>) -> SeatHealth {
    if state == "revoked" {
        return SeatHealth::Revoked;
    }
    seat.map_or(SeatHealth::Missing, |seat| {
        SeatHealth::from_status(seat.status, seat.pending_question)
    })
}

pub fn seat_fields(entry: &mut SeatEntry, seat: Option<&GlobalSeatSessionV1>) {
    entry.session_id = seat.map(|s| s.session_id);
    entry.project_id = seat.and_then(|s| s.project_id);
    entry.model = seat.and_then(|s| s.model.clone());
    entry.context_fill_pct = seat.and_then(|s| s.context_fill_pct);
    entry.cost_usd = seat.and_then(|s| s.cost_usd);
    entry.updated_at = seat.map(|s| s.updated_at);
}

/// #1240: the node's own seat row.
pub fn node_seat(node: &ManagerNodeWorkspaceV1) -> Option<SeatEntry> {
    match node.node {
        ManagerNodeRefV1::Project { .. } => {
            let mut entry = node.projects.first().map(pm_entry)?;
            entry.depth = 0;
            Some(entry)
        }
        ManagerNodeRefV1::Portfolio { .. } => {
            let overviews = || node.projects.iter().map(|p| &p.overview);
            let mut entry = SeatEntry {
                row: WorkspaceRow::Seat,
                level: SeatLevel::Portfolio,
                tier: Some(node.label.clone()),
                depth: 0,
                label: format!("{} manager", node.label),
                health: match &node.grant {
                    Some(grant) => seat_health(grant, node.seat.as_ref()),
                    None => node_health(&node.state, node.seat.as_ref()),
                },
                session_id: None,
                project_id: None,
                model: None,
                effort: None,
                context_fill_pct: None,
                cost_usd: None,
                updated_at: None,
                issues: Some((
                    sum(overviews().map(|o| o.issues.open)),
                    sum(overviews().map(|o| o.issues.in_progress)),
                    sum(overviews().map(|o| o.issues.open_operator_requests)),
                )),
                activity: Some((
                    sum(overviews().map(|o| o.running_sessions)),
                    sum(overviews().map(|o| o.waiting_approval_sessions)),
                    sum(overviews().map(|o| o.pending_questions)),
                    sum(overviews().map(|o| o.pending_approvals)),
                )),
            };
            seat_fields(&mut entry, node.seat.as_ref());
            Some(entry)
        }
        ManagerNodeRefV1::Area { node_id } => {
            let mut entry = SeatEntry {
                row: WorkspaceRow::Seat,
                level: SeatLevel::Area,
                tier: None,
                depth: 0,
                label: format!("area {}", short(node_id)),
                health: node_health(&node.state, node.seat.as_ref()),
                session_id: None,
                project_id: None,
                model: None,
                effort: None,
                context_fill_pct: None,
                cost_usd: None,
                updated_at: None,
                issues: None,
                activity: None,
            };
            seat_fields(&mut entry, node.seat.as_ref());
            Some(entry)
        }
    }
}

/// #1240: a child node's digest row.
pub fn child_seat(child: &ManagerNodeChildV1, index: usize) -> Option<SeatEntry> {
    let (level, tier, label) = match child.node {
        ManagerNodeRefV1::Portfolio { node_id } => (
            SeatLevel::Portfolio,
            Some(child.label.clone()),
            format!("{} {}", child.label, short(node_id)),
        ),
        ManagerNodeRefV1::Area { node_id } => {
            (SeatLevel::Area, None, format!("area {}", short(node_id)))
        }
        ManagerNodeRefV1::Project { .. } => (SeatLevel::Project, None, child.label.clone()),
    };
    let mut entry = SeatEntry {
        row: WorkspaceRow::Child(index),
        level,
        tier,
        depth: 1,
        label,
        health: if child.state == "vacant" {
            SeatHealth::Missing
        } else {
            node_health(&child.state, child.seat.as_ref())
        },
        session_id: None,
        project_id: None,
        model: None,
        effort: None,
        context_fill_pct: None,
        cost_usd: None,
        updated_at: None,
        issues: child.counts.map(|counts| {
            (
                counts.issues.open,
                counts.issues.in_progress,
                counts.issues.open_operator_requests,
            )
        }),
        activity: child.counts.map(|counts| {
            (
                counts.running_sessions,
                counts.waiting_approval_sessions,
                counts.pending_questions,
                counts.pending_approvals,
            )
        }),
    };
    seat_fields(&mut entry, child.seat.as_ref());
    Some(entry)
}

pub fn pct(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |pct| format!("{pct:.0}%"))
}

pub fn cost(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |usd| format!("${usd:.2}"))
}

pub fn fit(text: &str, width: usize) -> String {
    let mut out: String = text.chars().take(width).collect();
    while out.chars().count() < width {
        out.push(' ');
    }
    out
}

/// `text` padded to `width`; when it is longer it is cut to `width - 1` columns
/// and ends in `…`, so a clipped name reads as clipped.
pub fn fit_ellipsis(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return fit(text, width);
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Optional seat-list columns and the list width each needs; the base
/// columns (seat, health, context, issues) fit in 46. NEEDS (questions plus
/// approvals waiting on the operator) is the first to appear and gives way to
/// the four activity columns, which spell the same counts out.
pub const NEEDS_WIDTH: usize = 54;
pub const MODEL_WIDTH: usize = 73;
pub const ACTIVITY_WIDTH: usize = 83;
pub const UPDATED_WIDTH: usize = 96;

/// The seat list's column header for a list `width` columns wide.
#[must_use]
pub fn seat_header(width: usize) -> String {
    let mut out = format!(
        "  {} {:<8} {:>4}  {:<8}",
        fit("SEAT", 20),
        "HEALTH",
        "CTX",
        "ISSUES"
    );
    if needs_shown(width) {
        out.push_str(&format!(" {:>5}", "NEEDS"));
    }
    if width >= MODEL_WIDTH {
        out.push_str(&format!(" {:<18}", "MODEL"));
    }
    if width >= ACTIVITY_WIDTH {
        out.push_str(&format!(
            " {:>4} {:>4} {:>2} {:>4}",
            "RUN", "WAIT", "Q", "APPR"
        ));
    }
    if width >= UPDATED_WIDTH {
        out.push_str("  UPDATED");
    }
    out.trim_end().to_string()
}

/// Whether the NEEDS column shows at a list `width`.
fn needs_shown(width: usize) -> bool {
    (NEEDS_WIDTH..ACTIVITY_WIDTH).contains(&width)
}

/// A seat-list column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatColumn {
    Name,
    Health,
    Context,
    Issues,
    Needs,
    Model,
    Running,
    Waiting,
    Questions,
    Approvals,
    Updated,
}

/// One seat's list cells, aligned under `seat_header(width)`. Each cell
/// carries its own leading separator, so the cells joined are the row text
/// (`seat_row_text`). Columns appear as the width allows.
#[must_use]
pub fn seat_cells(seat: &SeatEntry, width: usize) -> Vec<(SeatColumn, String)> {
    let indent = "  ".repeat(seat.depth);
    let issues = seat.issues.map_or_else(
        || "-".into(),
        |(open, prog, req)| format!("{open}/{prog}/{req}"),
    );
    let mut cells = vec![
        (
            SeatColumn::Name,
            fit_ellipsis(&format!("{indent}{}", seat.label), 20),
        ),
        (SeatColumn::Health, format!(" {:<8}", seat.health.label())),
        (
            SeatColumn::Context,
            format!(" {:>4}", pct(seat.context_fill_pct)),
        ),
        (SeatColumn::Issues, format!("  {issues:<8}")),
    ];
    if needs_shown(width) {
        let needs = seat.activity.map_or_else(
            || "-".to_string(),
            |(_, _, questions, approvals)| (questions + approvals).to_string(),
        );
        cells.push((SeatColumn::Needs, format!(" {needs:>5}")));
    }
    if width >= MODEL_WIDTH {
        cells.push((
            SeatColumn::Model,
            format!(
                " {}",
                fit_ellipsis(seat.model.as_deref().unwrap_or("-"), 18)
            ),
        ));
    }
    if width >= ACTIVITY_WIDTH {
        let (run, wait, q, appr) = match seat.activity {
            Some((run, wait, q, appr)) => (
                run.to_string(),
                wait.to_string(),
                q.to_string(),
                appr.to_string(),
            ),
            None => ("-".into(), "-".into(), "-".into(), "-".into()),
        };
        cells.push((SeatColumn::Running, format!(" {run:>4}")));
        cells.push((SeatColumn::Waiting, format!(" {wait:>4}")));
        cells.push((SeatColumn::Questions, format!(" {q:>2}")));
        cells.push((SeatColumn::Approvals, format!(" {appr:>4}")));
    }
    if width >= UPDATED_WIDTH {
        cells.push((
            SeatColumn::Updated,
            format!(
                "  {}",
                seat.updated_at
                    .map_or_else(|| "-".into(), |at| at.format("%m-%d %H:%M").to_string())
            ),
        ));
    }
    cells
}

/// One seat's list row as plain text (without the rail and status glyph),
/// aligned under `seat_header(width)`.
#[must_use]
pub fn seat_row_text(seat: &SeatEntry, width: usize) -> String {
    let text: String = seat_cells(seat, width)
        .into_iter()
        .map(|(_, cell)| cell)
        .collect();
    text.trim_end().to_string()
}

/// The selected seat's description, shown above its conversation: who it
/// is, then its portfolio signals.
#[must_use]
pub fn seat_summary(seat: &SeatEntry) -> Vec<String> {
    let mut identity = vec![
        match seat.level {
            SeatLevel::Global => "GLOBAL SEAT".to_string(),
            SeatLevel::Project => format!("PM · {}", seat.label),
            SeatLevel::Portfolio => {
                let tier = seat.tier.as_deref().unwrap_or("portfolio").to_uppercase();
                if seat.depth == 0 {
                    format!("{tier} SEAT")
                } else {
                    format!("{tier} SEAT · {}", seat.label)
                }
            }
            SeatLevel::Area => format!("AREA · {}", seat.label),
        },
        seat.health.label().to_string(),
    ];
    if let Some(model) = &seat.model {
        identity.push(match &seat.effort {
            Some(effort) => format!("{model}/{effort}"),
            None => model.clone(),
        });
    }
    // Who it is first, then the figures: two rows, so a narrow pane wraps
    // between them and never inside one.
    let mut figures = Vec::new();
    if let Some(id) = seat.session_id {
        figures.push(format!("session {}", short(id)));
    }
    if seat.context_fill_pct.is_some() {
        figures.push(format!("ctx {}", pct(seat.context_fill_pct)));
    }
    if seat.cost_usd.is_some() {
        figures.push(cost(seat.cost_usd));
    }
    if let Some(at) = seat.updated_at {
        figures.push(format!("updated {}", at.format("%m-%d %H:%M")));
    }
    let mut portfolio = Vec::new();
    if let Some((open, prog, req)) = seat.issues {
        portfolio.push(format!(
            "Issues {open} open, {prog} in progress, {req} operator request{}",
            if req == 1 { "" } else { "s" }
        ));
    }
    if let Some((run, wait, q, appr)) = seat.activity {
        portfolio.push(format!(
            "{run} running, {wait} waiting, {q} question{}, {appr} approval{}",
            if q == 1 { "" } else { "s" },
            if appr == 1 { "" } else { "s" }
        ));
    }
    let mut lines = vec![identity.join(" · ")];
    if !figures.is_empty() {
        lines.push(figures.join(" · "));
    }
    lines.extend(portfolio);
    lines
}

/// The missing-seat line for a granted project that no longer exists.
#[must_use]
pub fn missing_project_text(id: Uuid) -> String {
    format!(
        "{} {:<8} granted project no longer exists; re-appoint the grant without it ({LAUNCH_HINT})",
        short(id),
        SeatHealth::Missing.label()
    )
}

/// The workspace owns typed text (its input bar or the launch form), so the
/// overlay leader must not take Space.
#[must_use]
pub fn owns_text_entry(state: &GlobalManagerWorkspaceState) -> bool {
    state.launch.is_some()
        || state.coverage.is_some()
        || state.focus == WorkspaceFocus::Input
        || state
            .budget
            .as_ref()
            .is_some_and(|budget| budget.entry.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_workspace_owns_no_text_entry() {
        assert!(!owns_text_entry(&GlobalManagerWorkspaceState::default()));
        assert!(missing_project_text(Uuid::nil()).contains("granted project"));
    }
}
