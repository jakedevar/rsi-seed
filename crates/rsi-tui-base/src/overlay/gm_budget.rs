//! #2502: the Budget panel of the global manager workspace (`gm`, then `b`).
//!
//! One obvious place to see and raise a manager chain's budget: every cap
//! (created sessions, active sessions, containers, spend) of every node along
//! each covered project's chain (the portfolio nodes, then the project
//! manager) as used / limit, with the binding node per cap marked. `+` raises
//! the selected cap one step and a typed number sets it; both open a review
//! that names the grant it edits, and Enter saves through the existing
//! operator RPC (`ConfigurePortfolioNode` for a portfolio node,
//! `ConfigureHarnessManagerPolicy` for a PM) and reads the panel back.
//!
//! #4228 slice 4: the panel state lives here; `rsi::overlay::gm_budget`
//! re-exports it and keeps the reads, commits and keys.

use chrono::{DateTime, Utc};
use rsi_common::manager_budget::{
    BudgetCapFieldV1, BudgetCapV1, BudgetNodeKindV1, BudgetNodeV1, GlobalManagerBudgetV1,
};
use uuid::Uuid;

/// One selectable cap row: project, node in its chain, cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetRow {
    pub project: usize,
    pub node: usize,
    pub field: BudgetCapFieldV1,
}

/// A raise waiting for the operator's Enter.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRaise {
    pub project_name: String,
    pub kind: BudgetNodeKindV1,
    pub node_id: Uuid,
    pub node_label: String,
    pub field: BudgetCapFieldV1,
    pub from: Option<f64>,
    /// The limit as the daemon will store it (`None`: no cap, spend only):
    /// already normalized, so the review and the read-back compare the same
    /// value (#2523).
    pub to: Option<f64>,
    /// The fences the panel showed: grant/policy version and epoch/scope.
    pub version: i64,
    pub epoch: i64,
}

#[derive(Debug, Default)]
pub struct BudgetPanel {
    pub snapshot: Option<GlobalManagerBudgetV1>,
    pub selected: usize,
    /// A number being typed for the selected cap.
    pub entry: Option<String>,
    pub pending: Option<PendingRaise>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub loaded_at: Option<DateTime<Utc>>,
}

impl BudgetPanel {
    /// Every cap row, in display order.
    #[must_use]
    pub fn rows(&self) -> Vec<BudgetRow> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for (project, budget) in snapshot.projects.iter().enumerate() {
            for (node, entry) in budget.chain.iter().enumerate() {
                for cap in &entry.caps {
                    rows.push(BudgetRow {
                        project,
                        node,
                        field: cap.field,
                    });
                }
            }
        }
        rows
    }

    #[must_use]
    pub fn selected_row(&self) -> Option<BudgetRow> {
        self.rows().get(self.selected).copied()
    }

    /// The node and cap behind a row.
    #[must_use]
    pub fn resolve(&self, row: BudgetRow) -> Option<(&str, &BudgetNodeV1, &BudgetCapV1)> {
        let project = self.snapshot.as_ref()?.projects.get(row.project)?;
        let node = project.chain.get(row.node)?;
        Some((project.project_name.as_str(), node, node.cap(row.field)?))
    }

    /// Open the review of setting the selected cap to `to`.
    pub fn stage(&mut self, to: f64) {
        let Some(row) = self.selected_row() else {
            self.error = Some("No cap selected; press r to reload the panel".into());
            return;
        };
        let Some((project_name, node, cap)) = self.resolve(row) else {
            return;
        };
        let to = row.field.normalize(to);
        self.pending = Some(PendingRaise {
            project_name: project_name.to_string(),
            kind: node.kind,
            node_id: node.node_id,
            node_label: node.label.clone(),
            field: row.field,
            from: cap.limit,
            to,
            version: node.version,
            epoch: node.epoch,
        });
        self.entry = None;
        self.error = None;
    }

    /// `+`: one step above the current (or pending) limit. `+` is monotonic:
    /// an unlimited spend stays unlimited (a finite cap would reduce the
    /// allowance); type a number to install a finite cap (#2522).
    pub fn step_up(&mut self) {
        if let Some(pending) = self.pending.as_mut() {
            match pending.to {
                Some(to) => {
                    pending.to = pending
                        .field
                        .normalize((to + pending.field.step()).min(pending.field.max()));
                }
                None => self.notice = Some(UNLIMITED_SPEND_NOTICE.into()),
            }
            return;
        }
        let Some(row) = self.selected_row() else {
            return;
        };
        let Some(limit) = self.resolve(row).map(|(_, _, cap)| cap.limit) else {
            return;
        };
        match limit {
            Some(limit) => self.stage(limit + row.field.step()),
            None => {
                self.notice = Some(UNLIMITED_SPEND_NOTICE.into());
                self.error = None;
            }
        }
    }
}

pub const UNLIMITED_SPEND_NOTICE: &str = "Spend is unlimited here, and + never lowers an allowance: it is left unchanged. Type a number, then Enter, to install a finite cap";

#[must_use]
pub fn describe(field: BudgetCapFieldV1, value: Option<f64>) -> String {
    match (field, value) {
        (_, None) => "none".to_string(),
        (BudgetCapFieldV1::SpendUsd, Some(value)) => format!("{value:.2}"),
        (_, Some(value)) => format!("{value:.0}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_prints_spend_with_cents_and_counts_whole() {
        assert_eq!(describe(BudgetCapFieldV1::SpendUsd, Some(2.5)), "2.50");
        assert_eq!(describe(BudgetCapFieldV1::SpendUsd, None), "none");
    }
}
