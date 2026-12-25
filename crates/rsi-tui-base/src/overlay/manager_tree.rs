//! `:manager tree` state (#4228 slice 4): the loaded rows, folds, selection,
//! row text and console targets. `rsi::overlay::manager_tree` re-exports it and
//! keeps the snapshot reads, key handlers and in-tree actions.

pub mod actions;

use std::cell::Cell;
use std::collections::HashSet;

use chrono::{DateTime, Utc};
use rsi_common::manager_budget::GlobalManagerBudgetV1;
use rsi_common::manager_tier_routing::ManagerNodeRefV1;
use rsi_common::manager_tree::{GetManagerTreeResultV1, ManagerTreeKindV1, ManagerTreeRowV1};
use rsi_common::types::SessionProvider;
use uuid::Uuid;

pub use actions::{
    ActionAvailability, Candidate, GlobalEditor, NodeEditor, PendingAction, PreparedRequest,
    TreeAction, TreeModal,
};

/// Rows requested per RPC page.
pub const PAGE_LIMIT: u16 = 200;
/// Body rows a page key moves when the view has not been drawn yet.
pub const DEFAULT_VIEWPORT: usize = 10;

pub const HINTS: &str = "j/k move · h/l fold · Space toggle · H/L fold all · PgUp/PgDn page · n more · r refresh · Enter seat · o project · p preview · a appoint · e edit · x revoke · A manager above · m move under · Esc close";

/// Selection and folds kept on [`App`] while the tree is closed, so jumping
/// to a seat and reopening `:manager tree` lands on the same node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeMemory {
    pub selected_key: Option<String>,
    pub collapsed: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Error,
}

/// The outcome of the last action or refresh, shown above the hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub tone: Tone,
}

#[derive(Debug, Default)]
pub struct ManagerTreeState {
    pub rows: Vec<ManagerTreeRowV1>,
    pub total_rows: u64,
    pub complete: bool,
    pub next_after: Option<String>,
    pub global_grant_version: Option<i64>,
    pub selected: usize,
    pub collapsed: HashSet<String>,
    pub error: Option<String>,
    pub notice: Option<Notice>,
    pub modal: Option<TreeModal>,
    /// The session focused behind the overlay: the seat an appoint uses.
    pub candidate: Option<Candidate>,
    /// #1237: the portfolio node a pending "move under" moves (id, label).
    pub move_source: Option<(Uuid, String)>,
    pub loaded_at: Option<DateTime<Utc>>,
    /// #2521: the Budget snapshot read when the tree opened, so a project
    /// row's parent-binds indication uses remaining headroom (`None`: usage
    /// unavailable, the row shows raw limits).
    pub budget: Option<GlobalManagerBudgetV1>,
    /// Body rows drawn last frame (page size); written by the renderer.
    pub viewport: Cell<usize>,
    /// First drawn body row; the renderer keeps the selection inside it.
    pub scroll: Cell<usize>,
}

impl ManagerTreeState {
    /// Indices into `rows` of rows not hidden by a collapsed ancestor.
    pub fn visible(&self) -> Vec<usize> {
        let mut hidden: HashSet<&str> = HashSet::new();
        let mut out = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            if row
                .parent_key
                .as_deref()
                .is_some_and(|parent| hidden.contains(parent))
            {
                hidden.insert(row.key.as_str());
                continue;
            }
            if self.collapsed.contains(&row.key) {
                hidden.insert(row.key.as_str());
            }
            out.push(index);
        }
        // A collapsed row's own descendants are skipped above; the row stays.
        out
    }

    pub fn has_children(&self, index: usize) -> bool {
        let key = &self.rows[index].key;
        self.rows
            .iter()
            .any(|row| row.parent_key.as_deref() == Some(key.as_str()))
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.visible().get(self.selected).copied()
    }

    pub fn selected_row(&self) -> Option<&ManagerTreeRowV1> {
        self.selected_index().and_then(|index| self.rows.get(index))
    }

    pub fn select_key(&mut self, key: &str) -> bool {
        match self
            .visible()
            .iter()
            .position(|index| self.rows[*index].key == key)
        {
            Some(position) => {
                self.selected = position;
                true
            }
            None => false,
        }
    }

    /// Replace the loaded rows, keeping the selection on the same row key.
    pub fn install(&mut self, rows: Vec<ManagerTreeRowV1>, page: &GetManagerTreeResultV1) {
        let keep = self.selected_row().map(|row| row.key.clone());
        self.rows = rows;
        self.total_rows = page.total_rows;
        self.complete = page.complete;
        self.next_after = page.next_after.clone();
        self.global_grant_version = page.global_grant_version;
        self.loaded_at = Some(Utc::now());
        // A fold on a key that vanished is meaningless; drop it.
        let keys: HashSet<&str> = self.rows.iter().map(|row| row.key.as_str()).collect();
        self.collapsed.retain(|key| keys.contains(key.as_str()));
        let visible_len = self.visible().len();
        if !keep.is_some_and(|key| self.select_key(&key)) {
            self.selected = self.selected.min(visible_len.saturating_sub(1));
        }
    }

    pub fn memory(&self) -> TreeMemory {
        TreeMemory {
            selected_key: self.selected_row().map(|row| row.key.clone()),
            collapsed: self.collapsed.clone(),
        }
    }

    /// Restore folds and selection saved when the tree last closed.
    pub fn restore(&mut self, memory: &TreeMemory) {
        self.collapsed = memory.collapsed.clone();
        let keys: HashSet<&str> = self.rows.iter().map(|row| row.key.as_str()).collect();
        self.collapsed.retain(|key| keys.contains(key.as_str()));
        if let Some(key) = &memory.selected_key {
            self.select_key(key);
        }
    }

    /// Rows not yet fetched (`total_rows` is exact for the snapshot).
    pub fn unloaded_rows(&self) -> u64 {
        self.total_rows.saturating_sub(self.rows.len() as u64)
    }

    pub fn count_line(&self) -> String {
        let loaded = self.rows.len() as u64;
        let mut line = if loaded < self.total_rows {
            format!("{loaded} of {} nodes loaded (n: more)", self.total_rows)
        } else {
            format!("{} nodes", self.total_rows)
        };
        if !self.complete {
            line.push_str(" · traversal incomplete: counts marked ? are unknown");
        }
        if let Some(version) = self.global_grant_version {
            line.push_str(&format!(" · global grant v{version}"));
        }
        line
    }

    pub fn collapse_all(&mut self) {
        let keep = self.selected_row().map(|row| row.key.clone());
        let parents: Vec<String> = (0..self.rows.len())
            .filter(|index| self.has_children(*index))
            .map(|index| self.rows[index].key.clone())
            .collect();
        self.collapsed.extend(parents);
        // Select the visible top-level ancestor of the previous selection.
        let mut target = keep;
        while let Some(key) = target.clone() {
            if self.select_key(&key) {
                return;
            }
            target = self
                .rows
                .iter()
                .find(|row| row.key == key)
                .and_then(|row| row.parent_key.clone());
        }
        self.selected = 0;
    }

    pub fn expand_all(&mut self) {
        let keep = self.selected_row().map(|row| row.key.clone());
        self.collapsed.clear();
        if let Some(key) = keep {
            self.select_key(&key);
        }
    }

    pub fn page_size(&self) -> usize {
        match self.viewport.get() {
            0 => DEFAULT_VIEWPORT,
            rows => rows,
        }
    }
}

pub fn count(value: Option<i64>) -> String {
    value.map_or_else(|| "?".into(), |n| n.to_string())
}

pub fn kind_tag(kind: ManagerTreeKindV1) -> &'static str {
    match kind {
        ManagerTreeKindV1::Global => "GLOBAL",
        ManagerTreeKindV1::Portfolio => "PORTFOLIO",
        ManagerTreeKindV1::Project => "PROJECT",
        ManagerTreeKindV1::Area => "AREA",
        ManagerTreeKindV1::Epic => "EPIC",
    }
}

/// Seat health as text: status, model, context fill and last activity.
pub fn seat_text(row: &ManagerTreeRowV1) -> String {
    match &row.seat {
        Some(seat) => {
            let mut text = format!("{:?}", seat.status);
            if let Some(model) = &seat.model {
                text.push_str(&format!(" {model}"));
            }
            text.push_str(&match seat.context_fill_pct {
                Some(pct) => format!(" ctx {pct:.0}%"),
                None => " ctx ?".into(),
            });
            text.push_str(&format!(" {}", seat.updated_at.format("%m-%d %H:%M")));
            text
        }
        None if row.focus_session_id.is_some() => "seat session missing".into(),
        None => "no seat".into(),
    }
}

/// Capabilities and allowance of a node grant.
pub fn grant_text(row: &ManagerTreeRowV1) -> Option<String> {
    let grant = row.grant.as_ref()?;
    let caps: Vec<String> = grant
        .capabilities
        .iter()
        .map(|c| format!("{c:?}"))
        .collect();
    let mut text = format!(
        "v{} caps {} · allow active {} sessions {} reports {}",
        grant.grant_version,
        if caps.is_empty() {
            "none".into()
        } else {
            caps.join("+")
        },
        grant.max_active_sessions,
        grant.max_created_sessions,
        grant.max_direct_reports
    );
    for reserved in &grant.reserved {
        text.push_str(&format!(
            " reserved {}={}",
            reserved.resource_kind, reserved.amount
        ));
    }
    Some(text)
}

/// #1412: the launches a row's manager may make now, as `model/effort` pairs
/// (provider shown only when it is not Claude). `None` when the row carries
/// no restriction to show.
pub fn launches_text(row: &ManagerTreeRowV1) -> Option<String> {
    if row.launches.is_empty() {
        return None;
    }
    let launches: Vec<String> = row
        .launches
        .iter()
        .map(|launch| {
            let model = launch
                .model
                .strip_prefix("claude-")
                .unwrap_or(&launch.model);
            let provider = match launch.provider {
                SessionProvider::Claude => String::new(),
                other => format!("{other:?}:"),
            };
            match &launch.effort {
                Some(effort) => format!("{provider}{model}/{effort}"),
                None => format!("{provider}{model}/any effort"),
            }
        })
        .collect();
    Some(format!("launches {}", launches.join(" ")))
}

/// #2031: a portfolio row's latest seat self-handoff, bounded for one line.
pub fn handoff_text(row: &ManagerTreeRowV1) -> Option<String> {
    let handoff = row.last_seat_handoff.as_ref()?;
    let short = |id: Uuid| id.to_string()[..8].to_string();
    let reference = handoff.handoff.as_deref().map_or_else(String::new, |text| {
        format!(" · handoff {}", text.chars().take(80).collect::<String>())
    });
    Some(format!(
        "seat handed on {} -> {} at {}{reference}",
        short(handoff.old_seat),
        short(handoff.new_seat),
        handoff.handed_at.format("%Y-%m-%d %H:%MZ"),
    ))
}

/// Workload counts; `?` marks a count the daemon could not traverse.
pub fn load_text(row: &ManagerTreeRowV1) -> String {
    format!(
        "run {} reports {} esc {} dec {}",
        count(row.load.running_workers),
        count(row.load.direct_reports),
        count(row.load.pending_escalations),
        count(row.load.pending_decisions),
    )
}

/// One row as plain text (no indentation or fold marker).
pub fn row_text(row: &ManagerTreeRowV1) -> String {
    let mut parts = vec![format!("{} {}", kind_tag(row.kind), row.label)];
    parts.push(seat_text(row));
    if let Some(scope) = &row.scope {
        parts.push(scope.clone());
    }
    if let Some(grant) = grant_text(row) {
        parts.push(grant);
    }
    if let Some(launches) = launches_text(row) {
        parts.push(launches);
    }
    if let Some(handoff) = handoff_text(row) {
        parts.push(handoff);
    }
    parts.push(load_text(row));
    if !row.complete {
        parts.push("children incomplete".into());
    }
    parts.join(" · ")
}

/// Which console Enter opens for a tree row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Console {
    /// A pre-#1236 daemon's global row: the `gm` console.
    Global,
    Node(ManagerNodeRefV1),
}

/// #1240: the manager node a row stands for (`None` for an Epic row).
#[must_use]
pub fn console_target(row: &ManagerTreeRowV1) -> Option<Console> {
    match row.kind {
        ManagerTreeKindV1::Global => Some(Console::Global),
        ManagerTreeKindV1::Portfolio => row
            .node_id
            .map(|node_id| Console::Node(ManagerNodeRefV1::Portfolio { node_id })),
        ManagerTreeKindV1::Project => row
            .project_id
            .map(|project_id| Console::Node(ManagerNodeRefV1::Project { project_id })),
        ManagerTreeKindV1::Area => row
            .node_id
            .map(|node_id| Console::Node(ManagerNodeRefV1::Area { node_id })),
        ManagerTreeKindV1::Epic => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_tree_has_no_visible_rows_and_labels_every_kind() {
        let state = ManagerTreeState::default();
        assert!(state.visible().is_empty());
        for kind in [
            ManagerTreeKindV1::Global,
            ManagerTreeKindV1::Portfolio,
            ManagerTreeKindV1::Project,
            ManagerTreeKindV1::Area,
            ManagerTreeKindV1::Epic,
        ] {
            assert!(!kind_tag(kind).is_empty());
        }
    }
}
