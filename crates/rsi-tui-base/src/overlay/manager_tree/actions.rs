//! In-tree operator actions for `:manager tree` (#1214).
//!
//! Each action is backed by an existing typed operator RPC; nothing here adds
//! an authority path:
//!
//! | row     | `a` appoint/replace            | `e` edit                          | `x` revoke                          |
//! |---------|--------------------------------|-----------------------------------|-------------------------------------|
//! | global  | `ConfigureGlobalManager` (seat)| `ConfigureGlobalManager` (projects)| `RevokeGlobalManager`              |
//! | portfolio | `ConfigurePortfolioNode` (seat) | `ConfigurePortfolioNode` (projects) | `RevokePortfolioNode` (grantor-scoped) |
//! | project | `ConfigureHarnessManager`      | `:manager scope` picker           | `ConfigureHarnessManager` (empty)   |
//! | area    | disabled: no seat-change RPC   | `ConfigureManagerNode` (allowance)| `RevokeManagerNode`                 |
//! | Epic    | disabled                       | disabled                          | disabled                            |
//!
//! #1237: on a portfolio row `A` appoints the focused session as a new
//! manager above the node (`ConfigurePortfolioNode` with `adopt_node_ids`),
//! and `m` marks the node, then `m` on a sibling moves it under that sibling
//! (the sibling widens to cover it and adopts it). Both preview the moved
//! subtree before `y`.
//!
//! `p` previews descendant impact from the loaded snapshot. Before a confirm
//! opens, the action reads the node's current version (`GetGlobalManager`,
//! `GetPortfolioNode`, `GetHarnessManager`, `GetManagerNode`); when it differs from the tree the
//! tree reloads instead of confirming against stale state. The RPC then
//! carries that version, so a change between confirm and commit is refused
//! by the daemon, and every outcome reloads the tree.

use std::collections::HashSet;

use rsi_common::global_manager::{
    ConfigureGlobalManagerRequestV1, GlobalManagerGrantV1, RevokeGlobalManagerRequestV1,
};
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::harness_manager_v2::{ConfigureHarnessManagerWithPolicyRequestV2, ManagerPolicyV2};
use rsi_common::manager_budget::GlobalManagerBudgetV1;
use rsi_common::manager_nodes::{
    ConfigureManagerNodeRequestV1, ManagerNodeViewV1, RevokeManagerNodeRequestV1,
};
use rsi_common::manager_tree::{ManagerTreeKindV1, ManagerTreeRowV1};
use rsi_common::portfolio_nodes::{
    ConfigurePortfolioNodeRequestV1, PortfolioNodeV1, RevokePortfolioNodeRequestV1,
};
use uuid::Uuid;

use super::{ManagerTreeState, kind_tag, load_text};
use crate::overlay::global_manager_command::{CapField, GrantCaps};

/// Affected seats a preview lists before it says how many it left out.
pub const IMPACT_LISTED_SEATS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeAction {
    Preview,
    Appoint,
    Edit,
    Revoke,
    /// #1237: appoint a new portfolio manager above this node.
    Above,
    /// #1237: move this node under a sibling (two presses).
    MoveUnder,
}

impl TreeAction {
    pub const ALL: [Self; 6] = [
        Self::Preview,
        Self::Appoint,
        Self::Edit,
        Self::Revoke,
        Self::Above,
        Self::MoveUnder,
    ];

    #[must_use]
    pub const fn key(self) -> char {
        match self {
            Self::Preview => 'p',
            Self::Appoint => 'a',
            Self::Edit => 'e',
            Self::Revoke => 'x',
            Self::Above => 'A',
            Self::MoveUnder => 'm',
        }
    }
}

/// The tier label a manager appointed above `label` gets: the next named
/// tier, else "above <label>" (display only; authority never reads it).
#[must_use]
pub fn label_above(label: &str) -> String {
    match label {
        "global" => "pinnacle".into(),
        "pinnacle" => "swarm".into(),
        other => format!("above {other}")
            .chars()
            .take(rsi_common::portfolio_nodes::PORTFOLIO_TIER_LABEL_MAX)
            .collect::<String>()
            .trim()
            .to_string(),
    }
}

/// The session focused behind the overlay; `a` appoints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: Uuid,
    pub name: String,
    pub project_id: Option<Uuid>,
    /// An unarchived leaf (the daemon refuses any other seat).
    pub eligible: bool,
}

/// Whether an action applies to a row now, and why not when it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionAvailability {
    pub action: TreeAction,
    pub label: String,
    pub disabled: Option<String>,
}

#[derive(Debug)]
pub enum TreeModal {
    Preview { title: String, lines: Vec<String> },
    Confirm(Box<PendingAction>),
    EditGlobal(Box<GlobalEditor>),
    EditNode(Box<NodeEditor>),
}

/// A prepared RPC waiting for the operator's explicit confirm.
#[derive(Debug, Clone)]
pub struct PendingAction {
    pub title: String,
    pub destructive: bool,
    /// What changes and the descendant impact, shown before confirming.
    pub lines: Vec<String>,
    /// The RPC and the versions it expects.
    pub rpc: String,
    pub request: PreparedRequest,
}

#[derive(Debug, Clone)]
pub enum PreparedRequest {
    ConfigureGlobal(ConfigureGlobalManagerRequestV1),
    ConfirmGlobalCaps(ConfigureGlobalManagerRequestV1),
    RevokeGlobal(RevokeGlobalManagerRequestV1),
    ConfigurePortfolio(Box<ConfigurePortfolioNodeRequestV1>),
    ConfirmPortfolioCaps(Box<ConfigurePortfolioNodeRequestV1>),
    RevokePortfolio(RevokePortfolioNodeRequestV1),
    ConfigureProject {
        request: ConfigureHarnessManagerRequestV1,
        revoke: bool,
    },
    /// #6183: a seat change that carries the predecessor's policy in one
    /// transaction (`ConfigureHarnessManagerWithPolicy`).
    ConfigureProjectWithPolicy(Box<ConfigureHarnessManagerWithPolicyRequestV2>),
    ConfigureNode(Box<ConfigureManagerNodeRequestV1>),
    RevokeNode(RevokeManagerNodeRequestV1),
}

/// `e` on the global or a portfolio row: toggle the projects the grant covers
/// and edit the per-project caps (#1401). The cursor walks the projects, then
/// the cap rows.
#[derive(Debug)]
pub struct GlobalEditor {
    pub grant: GlobalManagerGrantV1,
    /// The portfolio node being edited (#1236); `None` for a pre-#1236
    /// global row, which saves through `ConfigureGlobalManager`.
    pub node: Option<Box<PortfolioNodeV1>>,
    /// (project, display name, granted)
    pub projects: Vec<(Uuid, String, bool)>,
    pub caps: GrantCaps,
    pub original_caps: GrantCaps,
    /// #2502: the parent portfolio node's label and caps (`None`: a root).
    /// A parent cap below this node's binds first, so the editor shows it
    /// beside each field.
    pub parent: Option<(String, GrantCaps)>,
    /// #2521: the Budget snapshot the editor reads parent headroom from
    /// (`None`: usage unavailable, so the parent caps show as raw limits).
    pub budget: Option<GlobalManagerBudgetV1>,
    pub cursor: usize,
    pub error: Option<String>,
}

impl GlobalEditor {
    #[must_use]
    pub fn new(
        grant: GlobalManagerGrantV1,
        node: Option<Box<PortfolioNodeV1>>,
        projects: Vec<(Uuid, String, bool)>,
    ) -> Self {
        let caps = GrantCaps::from_policy(&grant.project_policy);
        Self {
            grant,
            node,
            projects,
            caps,
            original_caps: caps,
            parent: None,
            budget: None,
            cursor: 0,
            error: None,
        }
    }

    /// The cap row under the cursor, once it is past the projects.
    #[must_use]
    pub fn cap_field(&self) -> Option<CapField> {
        CapField::ALL
            .get(self.cursor.checked_sub(self.projects.len())?)
            .copied()
    }

    pub fn rows(&self) -> usize {
        self.projects.len() + CapField::ALL.len()
    }

    /// The policy this editor would save: the grant's with the edited caps.
    pub fn policy(&self) -> ManagerPolicyV2 {
        let mut policy = self.grant.project_policy.clone();
        self.caps.apply(&mut policy);
        policy
    }
}

pub const NODE_FIELDS: [&str; 3] = [
    "max active sessions",
    "max created sessions",
    "max direct reports",
];
pub const NODE_BOUNDS: [(u16, u16); 3] = [(1, 100), (0, 1024), (1, 64)];

/// `e` on an area node: carve its allowance (the daemon checks it stays
/// strictly narrower than the parent's).
#[derive(Debug)]
pub struct NodeEditor {
    pub row_label: String,
    pub node: ManagerNodeViewV1,
    pub parent: ManagerNodeViewV1,
    pub values: [u16; 3],
    pub original: [u16; 3],
    pub cursor: usize,
    pub error: Option<String>,
}

impl NodeEditor {
    pub fn adjust(&mut self, delta: i32) {
        let (low, high) = NODE_BOUNDS[self.cursor];
        let value = i32::from(self.values[self.cursor]) + delta;
        self.values[self.cursor] =
            u16::try_from(value.clamp(i32::from(low), i32::from(high))).unwrap_or(low);
        self.error = None;
    }
}

pub fn candidate_problem(
    candidate: Option<&Candidate>,
    current: Option<Uuid>,
    project: Option<Uuid>,
) -> Option<String> {
    let Some(candidate) = candidate else {
        return Some("focus the session to appoint in the session list first".into());
    };
    if !candidate.eligible {
        return Some(format!(
            "focused session \"{}\" is not an unarchived leaf",
            candidate.name
        ));
    }
    if current == Some(candidate.id) {
        return Some(format!("\"{}\" already holds this seat", candidate.name));
    }
    if project.is_some() && candidate.project_id != project {
        return Some(format!(
            "focused session \"{}\" belongs to another project",
            candidate.name
        ));
    }
    None
}

pub fn seat_label(base: &str, candidate: Option<&Candidate>, problem: Option<&String>) -> String {
    match (candidate, problem) {
        (Some(candidate), None) => format!("{base} → {}", candidate.name),
        _ => base.to_string(),
    }
}

/// What each action does on `row`, and why it is unavailable when it is.
#[must_use]
pub fn availability(
    row: &ManagerTreeRowV1,
    candidate: Option<&Candidate>,
) -> Vec<ActionAvailability> {
    let entry = |action, label: String, disabled: Option<String>| ActionAvailability {
        action,
        label,
        disabled,
    };
    let preview = entry(TreeAction::Preview, "preview impact".into(), None);
    let mut entries = match row.kind {
        ManagerTreeKindV1::Global | ManagerTreeKindV1::Portfolio => {
            let problem = candidate_problem(candidate, row.focus_session_id, None);
            let revoke = if row.kind == ManagerTreeKindV1::Global {
                "revoke global grant".to_string()
            } else {
                format!(
                    "revoke {} node",
                    row.tier_label.as_deref().unwrap_or("portfolio")
                )
            };
            vec![
                preview,
                entry(
                    TreeAction::Appoint,
                    seat_label("replace seat", candidate, problem.as_ref()),
                    problem,
                ),
                entry(TreeAction::Edit, "edit granted projects".into(), None),
                entry(TreeAction::Revoke, revoke, None),
            ]
        }
        ManagerTreeKindV1::Project => {
            let seated = row.focus_session_id.is_some();
            let problem = candidate_problem(candidate, row.focus_session_id, row.project_id);
            let no_manager = (!seated).then(|| "no manager appointed: appoint a seat first".into());
            vec![
                preview,
                entry(
                    TreeAction::Appoint,
                    seat_label(
                        if seated {
                            "replace seat"
                        } else {
                            "appoint seat"
                        },
                        candidate,
                        problem.as_ref(),
                    ),
                    problem,
                ),
                entry(TreeAction::Edit, "edit scope".into(), no_manager.clone()),
                entry(TreeAction::Revoke, "revoke supervision".into(), no_manager),
            ]
        }
        ManagerTreeKindV1::Area => {
            let revoked = row
                .grant
                .is_none()
                .then(|| "node is revoked: nothing to change".to_string());
            let edit = revoked.clone().or_else(|| {
                row.load
                    .direct_reports
                    .filter(|reports| *reports > 0)
                    .map(|reports| {
                        format!(
                            "node has {reports} direct report(s); the daemon only edits a childless node's grant"
                        )
                    })
            });
            vec![
                preview,
                entry(
                    TreeAction::Appoint,
                    "replace seat".into(),
                    Some("no RPC moves an area seat: revoke, then delegate anew".into()),
                ),
                entry(TreeAction::Edit, "edit allowance".into(), edit),
                entry(TreeAction::Revoke, "revoke subtree".into(), revoked),
            ]
        }
        ManagerTreeKindV1::Epic => {
            let none = |what: &str| Some(format!("an Epic lead is not a manager seat: {what}"));
            vec![
                preview,
                entry(
                    TreeAction::Appoint,
                    "replace lead".into(),
                    none("change the lead on the Epic"),
                ),
                entry(
                    TreeAction::Edit,
                    "edit".into(),
                    none("it has no grant or scope"),
                ),
                entry(
                    TreeAction::Revoke,
                    "revoke".into(),
                    none("revoke the manager above it"),
                ),
            ]
        }
    };
    // #1237: levels above a portfolio node are operator-created here.
    if row.kind == ManagerTreeKindV1::Portfolio {
        let problem = candidate_problem(candidate, row.focus_session_id, None);
        let label = format!(
            "appoint a {} manager above",
            label_above(row.tier_label.as_deref().unwrap_or("portfolio"))
        );
        entries.push(entry(
            TreeAction::Above,
            seat_label(&label, candidate, problem.as_ref()),
            problem,
        ));
        entries.push(entry(
            TreeAction::MoveUnder,
            "move under a sibling (m here, then m on the new parent)".into(),
            None,
        ));
    } else {
        let reason = || Some("only a portfolio node gains a manager above or moves".to_string());
        entries.push(entry(
            TreeAction::Above,
            "appoint a manager above".into(),
            reason(),
        ));
        entries.push(entry(TreeAction::MoveUnder, "move under".into(), reason()));
    }
    entries
}

/// Descendants of one row in the loaded snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Impact {
    /// Indices into `rows`, depth-first.
    pub descendants: Vec<usize>,
    pub projects: usize,
    pub areas: usize,
    pub epics: usize,
    /// Descendants holding a live seat session.
    pub seated: usize,
    /// The row or a descendant could not be traversed completely.
    pub incomplete: bool,
    /// The subtree reaches the end of the loaded pages while more rows exist.
    pub unloaded: bool,
}

impl ManagerTreeState {
    #[must_use]
    pub fn impact(&self, index: usize) -> Impact {
        let mut impact = Impact {
            incomplete: !self.rows[index].complete,
            ..Impact::default()
        };
        let mut members: HashSet<&str> = HashSet::from([self.rows[index].key.as_str()]);
        // Rows are a depth-first page: a subtree is contiguous.
        for (offset, row) in self.rows.iter().enumerate().skip(index + 1) {
            if !row
                .parent_key
                .as_deref()
                .is_some_and(|parent| members.contains(parent))
            {
                break;
            }
            members.insert(row.key.as_str());
            impact.descendants.push(offset);
            match row.kind {
                ManagerTreeKindV1::Project => impact.projects += 1,
                ManagerTreeKindV1::Area => impact.areas += 1,
                ManagerTreeKindV1::Epic => impact.epics += 1,
                ManagerTreeKindV1::Global | ManagerTreeKindV1::Portfolio => {}
            }
            impact.seated += usize::from(row.seat.is_some());
            impact.incomplete |= !row.complete;
        }
        let last = impact.descendants.last().copied().unwrap_or(index);
        impact.unloaded = self.next_after.is_some() && last + 1 == self.rows.len();
        impact
    }

    /// The descendant-impact text a preview and every confirm show.
    #[must_use]
    pub fn impact_lines(&self, index: usize) -> Vec<String> {
        let row = &self.rows[index];
        let impact = self.impact(index);
        let mut lines = vec![
            format!(
                "{} {}: {} descendant node(s) loaded: {} project(s), {} area node(s), {} Epic(s); {} with a live seat",
                kind_tag(row.kind),
                row.label,
                impact.descendants.len(),
                impact.projects,
                impact.areas,
                impact.epics,
                impact.seated,
            ),
            format!("This node: {}", load_text(row)),
        ];
        let seats: Vec<usize> = std::iter::once(index)
            .chain(impact.descendants.iter().copied())
            .filter(|i| self.rows[*i].seat.is_some())
            .collect();
        if seats.is_empty() {
            lines.push("Affected seats: none".into());
        } else {
            lines.push(format!("Affected seats ({}):", seats.len()));
            for i in seats.iter().take(IMPACT_LISTED_SEATS) {
                let seat_row = &self.rows[*i];
                lines.push(format!(
                    "  {} {} · {}",
                    kind_tag(seat_row.kind),
                    seat_row.label,
                    super::seat_text(seat_row)
                ));
            }
            if seats.len() > IMPACT_LISTED_SEATS {
                lines.push(format!(
                    "  … {} more affected seat(s) not listed",
                    seats.len() - IMPACT_LISTED_SEATS
                ));
            }
        }
        if impact.incomplete {
            lines.push("! Traversal incomplete under this node: counts are lower bounds.".into());
        }
        if impact.unloaded {
            lines.push(format!(
                "! {} more node(s) not loaded yet (n): this subtree may continue.",
                self.unloaded_rows()
            ));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_above_names_the_new_manager_seat() {
        assert!(!label_above("Project").is_empty());
    }
}
