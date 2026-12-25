//! Leaf enums that `rsi::app` names but that hold no `App` state (#4228
//! slice 4): the session-list sort order and the sandbox-storage status the
//! settings pane summarises, plus the `:manual` open mode. `rsi::app::SortOrder`,
//! `rsi::app::bootstrap::SandboxStorageStatus` and
//! `rsi::manual::open::ManualMode` re-export them.

use chrono::{DateTime, Utc};
use rsi_common::sandbox_storage::SandboxBuildCacheReclaimReport;

/// Session list sort order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortOrder {
    /// Oldest updated_at first (longest without attention at top).
    #[default]
    StalestFirst,
    /// Newest updated_at first (most recently active at top).
    #[serde(alias = "NewestFirst")]
    FreshestFirst,
    /// Oldest created_at first (earliest created sessions at top).
    OldestCreated,
    /// Newest created_at first (most recently created sessions at top).
    NewestCreated,
    /// Group sessions under a header per stream (session label), streams sorted by
    /// name with ungrouped sessions last. Other sorts show the stream as a badge
    /// on each grouped row (#6674).
    ByLabel,
}

impl SortOrder {
    pub const ALL: [SortOrder; 5] = [
        SortOrder::StalestFirst,
        SortOrder::FreshestFirst,
        SortOrder::OldestCreated,
        SortOrder::NewestCreated,
        SortOrder::ByLabel,
    ];

    /// Operator-facing name, shown in the sort picker and the session-list
    /// scope header. Variant names stay as they are: they are the persisted
    /// serde values.
    pub fn label(self) -> &'static str {
        match self {
            SortOrder::StalestFirst => "Longest idle",
            SortOrder::FreshestFirst => "Recently active",
            SortOrder::OldestCreated => "Oldest first",
            SortOrder::NewestCreated => "Newest first",
            SortOrder::ByLabel => "Grouped by label",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SortOrder::StalestFirst => "Idle the longest at the top",
            SortOrder::FreshestFirst => "Latest activity at the top",
            SortOrder::OldestCreated => "Earliest created at the top",
            SortOrder::NewestCreated => "Most recently created at the top",
            SortOrder::ByLabel => "Gathered under each label",
        }
    }
}

/// How `:manual` opens the rendered manual (`rsi::manual::open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualMode {
    Browser,
    Pager,
    Pdf,
}

/// The sandbox build-cache storage preview the settings pane shows.
#[derive(Debug, Clone)]
pub enum SandboxStorageStatus {
    Unknown,
    RefreshingUnknown,
    Fresh {
        report: SandboxBuildCacheReclaimReport,
        observed_at: DateTime<Utc>,
    },
    RefreshingStale {
        report: SandboxBuildCacheReclaimReport,
        observed_at: DateTime<Utc>,
    },
    Error {
        message: String,
        last_success_at: Option<DateTime<Utc>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_order_all_lists_every_variant_with_a_label_and_description() {
        assert_eq!(SortOrder::ALL.len(), 5);
        assert_eq!(SortOrder::default(), SortOrder::StalestFirst);
        for order in SortOrder::ALL {
            assert!(!order.label().is_empty());
            assert!(!order.description().is_empty());
        }
        let parsed: SortOrder = serde_json::from_str("\"NewestFirst\"").unwrap();
        assert_eq!(parsed, SortOrder::FreshestFirst);
    }

    /// #6674: the sort picker names the label sort "Grouped by label"; other
    /// sorts show the stream as a row badge instead.
    #[test]
    fn by_label_sort_keeps_its_picker_name() {
        assert_eq!(SortOrder::ByLabel.label(), "Grouped by label");
        assert!(SortOrder::ALL.contains(&SortOrder::ByLabel));
    }
}
