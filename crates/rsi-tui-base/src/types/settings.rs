//! Settings storage and durable navigation, independent of the application.

use super::{
    ModelDropdownState, ProviderKeyClearConfirmation, SettingsFocus, SettingsRenderedLayout,
    SkillDeleteConfirmation,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Which settings section is selected in the settings pane. The section is
/// the registry's single source of truth for the page's information
/// architecture (Epic M design D.1); `types/mod.rs` no longer owns a
/// separate `SettingsCategory` enum.
pub use crate::settings_registry::SettingsSection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderAccountLabelTarget {
    Add(&'static str),
    Rename(uuid::Uuid),
}

/// Armed approval of one discovered project MCP server (Settings -> MCP
/// Servers, `t`, #7516). The first `t` arms it and shows the exact definition;
/// a second `t` on the same project, name and fingerprint within the TTL
/// approves. Same shape as `ProviderKeyClearConfirmation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMcpApprovalConfirmation {
    pub project_id: uuid::Uuid,
    pub name: String,
    pub fingerprint: String,
    pub armed_at_ms: i64,
}

/// Durable navigation only; search, dropdowns and destructive confirmations
/// remain runtime state and are never restored when Settings reopens.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsNavigation {
    pub section: SettingsSection,
    pub selected_index: usize,
    pub focus: SettingsFocus,
    pub section_rows: HashMap<SettingsSection, usize>,
    pub group_sections: HashMap<crate::settings_registry::SettingsGroup, SettingsSection>,
}

impl Default for SettingsNavigation {
    fn default() -> Self {
        SettingsState::default().navigation()
    }
}

/// Settings pane navigation state.
#[derive(Debug, Clone)]
pub struct SettingsState {
    /// Active section tab within the selected category.
    pub section: SettingsSection,
    /// Selected item index in right panel (within current section).
    pub selected_index: usize,
    /// Whether the category rail or settings items have focus.
    pub focus: SettingsFocus,
    /// Last selected row in each section and last tab in each category.
    pub section_rows: HashMap<SettingsSection, usize>,
    pub group_sections: HashMap<crate::settings_registry::SettingsGroup, SettingsSection>,
    /// Model dropdown for model selection settings (Model Roles section).
    pub model_dropdown: ModelDropdownState,
    /// Which Model Roles item has the dropdown open (None = no dropdown active).
    pub active_dropdown_item: Option<usize>,
    /// Live incremental search query (Epic M design D.3), entered via `/`.
    pub query: String,
    /// Whether the query line is actively accepting input.
    pub query_active: bool,
    /// Armed clear of one provider credential slot.
    pub provider_key_clear_confirmation: Option<ProviderKeyClearConfirmation>,
    pub provider_account_label_edit: Option<(ProviderAccountLabelTarget, String)>,
    /// Armed permanent delete of one user skill (Settings -> Skills, `d`).
    pub skill_delete_confirmation: Option<SkillDeleteConfirmation>,
    /// Armed approval of one discovered project MCP server (`t`, #7516).
    pub project_mcp_approval_confirmation: Option<ProjectMcpApprovalConfirmation>,
    pub mcp_tool_catalog_confirmation: Option<(rsi_common::mcp::ReviewMcpToolCatalogParams, i64)>,
    /// Panel geometry of the last rendered frame; the resize keys (`<` /
    /// `>`) step from what the operator actually sees.
    pub rendered_layout: SettingsRenderedLayout,
    /// Edits staged by the step keys and not yet applied (#2241). Leaving the
    /// panel discards them.
    pub pending: crate::settings_staging::PendingSettings,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            section: SettingsSection::ThemeColors,
            selected_index: 0,
            focus: SettingsFocus::default(),
            section_rows: HashMap::new(),
            group_sections: HashMap::new(),
            model_dropdown: ModelDropdownState::default(),
            active_dropdown_item: None,
            query: String::new(),
            query_active: false,
            provider_key_clear_confirmation: None,
            provider_account_label_edit: None,
            skill_delete_confirmation: None,
            project_mcp_approval_confirmation: None,
            mcp_tool_catalog_confirmation: None,
            rendered_layout: SettingsRenderedLayout::default(),
            pending: crate::settings_staging::PendingSettings::default(),
        }
    }
}

impl SettingsState {
    pub fn remember_position(&mut self) {
        self.section_rows.insert(self.section, self.selected_index);
        self.group_sections
            .insert(self.section.group(), self.section);
    }

    pub fn select_section(&mut self, section: SettingsSection) {
        self.remember_position();
        self.section = section;
        self.selected_index = self.section_rows.get(&section).copied().unwrap_or(0);
        self.group_sections.insert(section.group(), section);
    }

    pub fn select_group(&mut self, group: crate::settings_registry::SettingsGroup) {
        let section = self
            .group_sections
            .get(&group)
            .copied()
            .filter(|section| section.group() == group)
            .unwrap_or_else(|| group.first_section());
        self.select_section(section);
    }

    pub fn clear_transient(&mut self) {
        self.model_dropdown.close();
        self.active_dropdown_item = None;
        self.query.clear();
        self.query_active = false;
        self.provider_key_clear_confirmation = None;
        self.provider_account_label_edit = None;
        self.skill_delete_confirmation = None;
        self.project_mcp_approval_confirmation = None;
        self.mcp_tool_catalog_confirmation = None;
        self.rendered_layout = SettingsRenderedLayout::default();
        self.pending.clear();
    }

    pub fn navigation(&self) -> SettingsNavigation {
        let mut section_rows = self.section_rows.clone();
        section_rows.insert(self.section, self.selected_index);
        let mut group_sections = self.group_sections.clone();
        group_sections.insert(self.section.group(), self.section);
        SettingsNavigation {
            section: self.section,
            selected_index: self.selected_index,
            focus: self.focus,
            section_rows,
            group_sections,
        }
    }

    pub fn from_navigation(mut navigation: SettingsNavigation) -> Self {
        navigation
            .section_rows
            .remove(&SettingsSection::RetiredRecursiveDag);
        for section in navigation.group_sections.values_mut() {
            if *section == SettingsSection::RetiredRecursiveDag {
                *section = SettingsSection::WorkerResults;
            }
        }
        if navigation.section == SettingsSection::RetiredRecursiveDag {
            navigation.section = SettingsSection::WorkerResults;
            navigation.selected_index = navigation
                .section_rows
                .get(&navigation.section)
                .copied()
                .unwrap_or(0);
        }
        Self {
            section: navigation.section,
            selected_index: navigation.selected_index,
            focus: navigation.focus,
            section_rows: navigation.section_rows,
            group_sections: navigation.group_sections,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_registry::SettingsGroup;
    use crate::settings_staging::{LocalPref, StagedValue};

    #[test]
    fn retired_recursive_dag_navigation_restores_worker_results_position() {
        let navigation: SettingsNavigation = serde_json::from_value(serde_json::json!({
            "section": "recursive_dag",
            "selected_index": 4,
            "section_rows": { "recursive_dag": 4, "worker_results": 1, "screen": 1 },
            "group_sections": { "agent_automation": "recursive_dag" },
        }))
        .unwrap();
        let state = SettingsState::from_navigation(navigation);

        assert_eq!(state.section, SettingsSection::WorkerResults);
        assert_eq!(state.selected_index, 1);
        assert_eq!(
            state.section_rows,
            HashMap::from([
                (SettingsSection::WorkerResults, 1),
                (SettingsSection::Screen, 1)
            ])
        );
        assert_eq!(
            state.group_sections[&SettingsGroup::AgentAutomation],
            SettingsSection::WorkerResults
        );
    }

    fn with_transient_edits() -> SettingsState {
        let mut state = SettingsState::default();
        state.select_section(SettingsSection::Screen);
        state.selected_index = 4;
        state.focus = SettingsFocus::Items;
        state.model_dropdown.open = true;
        state.model_dropdown.filter_query = "model".into();
        state.model_dropdown.filter_editing = true;
        state.active_dropdown_item = Some(2);
        state.query = "screen".into();
        state.query_active = true;
        state.provider_key_clear_confirmation = Some(ProviderKeyClearConfirmation {
            slot: rsi_common::provider_credentials::ProviderCredentialSlot::Openai,
            armed_at_ms: 123,
        });
        state.skill_delete_confirmation = Some(SkillDeleteConfirmation {
            name: "fixture-skill".into(),
            armed_at_ms: 456,
        });
        state.project_mcp_approval_confirmation = Some(ProjectMcpApprovalConfirmation {
            project_id: uuid::Uuid::nil(),
            name: "fixture-server".into(),
            fingerprint: "0".repeat(64),
            armed_at_ms: 789,
        });
        state.rendered_layout = SettingsRenderedLayout {
            rail_width: 22,
            rail_max: 40,
            info_width: Some(30),
            info_max: 50,
        };
        state.pending.stage_daemon(
            "editing_mode",
            StagedValue::Choice(0),
            StagedValue::Choice(1),
        );
        state.pending.stage_local_value(
            LocalPref::SubmitOnEnter,
            StagedValue::Bool(false),
            StagedValue::Bool(true),
        );
        state
    }

    fn assert_transient_defaults(state: &SettingsState) {
        assert!(!state.model_dropdown.open);
        assert_eq!(state.model_dropdown.filter_query, "");
        assert!(!state.model_dropdown.filter_editing);
        assert_eq!(state.active_dropdown_item, None);
        assert_eq!(state.query, "");
        assert!(!state.query_active);
        assert_eq!(state.provider_key_clear_confirmation, None);
        assert_eq!(state.skill_delete_confirmation, None);
        assert_eq!(state.project_mcp_approval_confirmation, None);
        assert_eq!(state.rendered_layout, SettingsRenderedLayout::default());
        assert!(state.pending.is_empty());
    }

    #[test]
    fn default_and_remembered_section_group_positions() {
        let mut state = SettingsState::default();
        assert_eq!(state.section, SettingsSection::ThemeColors);
        assert_eq!(state.selected_index, 0);
        assert_eq!(state.focus, SettingsFocus::Categories);
        assert!(state.section_rows.is_empty());
        assert!(state.group_sections.is_empty());
        assert_transient_defaults(&state);
        assert_eq!(SettingsNavigation::default().section, state.section);

        state.select_section(SettingsSection::Screen);
        state.selected_index = 4;
        state.select_section(SettingsSection::InputPrompts);
        state.selected_index = 2;
        state.select_group(SettingsGroup::Appearance);
        assert_eq!(
            (state.section, state.selected_index),
            (SettingsSection::Screen, 4)
        );
        state.select_group(SettingsSection::InputPrompts.group());
        assert_eq!(
            (state.section, state.selected_index),
            (SettingsSection::InputPrompts, 2)
        );
        // A stale remembered tab from another group falls back to that group's first section.
        state
            .group_sections
            .insert(SettingsGroup::Models, SettingsSection::Screen);
        state.select_group(SettingsGroup::Models);
        assert_eq!(state.section, SettingsGroup::Models.first_section());
        assert_eq!(state.selected_index, 0);
    }

    #[test]
    fn clear_transient_discards_edits_and_keeps_navigation() {
        let mut state = with_transient_edits();
        let navigation = serde_json::to_value(state.navigation()).unwrap();
        assert_eq!(state.pending.daemon_edits().len(), 1);
        assert_eq!(state.pending.local_edits().len(), 1);
        state.clear_transient();
        assert_transient_defaults(&state);
        assert_eq!(
            serde_json::to_value(state.navigation()).unwrap(),
            navigation
        );
    }

    #[test]
    fn navigation_serialization_roundtrip_restores_only_durable_state() {
        let state = with_transient_edits();
        let encoded = serde_json::to_value(state.navigation()).unwrap();
        assert_eq!(
            encoded
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "focus",
                "group_sections",
                "section",
                "section_rows",
                "selected_index"
            ]
            .map(String::from)
            .into_iter()
            .collect()
        );
        let restored =
            SettingsState::from_navigation(serde_json::from_value(encoded.clone()).unwrap());
        assert_eq!(
            serde_json::to_value(restored.navigation()).unwrap(),
            encoded
        );
        assert_eq!(restored.section_rows[&SettingsSection::ThemeColors], 0);
        assert_eq!(restored.section_rows[&SettingsSection::Screen], 4);
        assert_eq!(
            restored.group_sections[&SettingsGroup::Appearance],
            SettingsSection::Screen
        );
        assert_transient_defaults(&restored);
        let old: SettingsNavigation = serde_json::from_str("{}").unwrap();
        assert_eq!(
            serde_json::to_value(old).unwrap(),
            serde_json::to_value(SettingsNavigation::default()).unwrap()
        );
    }
}

/// Sections whose rows are entirely fanned out of the flat
/// `app.daemon_features` list (Epic M design D.1's daemon-owned buckets).
///
pub const DAEMON_FEATURE_SECTIONS: &[SettingsSection] = &[
    SettingsSection::EditingMode,
    SettingsSection::ModelControl,
    SettingsSection::CloudSpend,
    SettingsSection::RetriesRecovery,
    SettingsSection::ContextRotation,
    SettingsSection::StallDetection,
    SettingsSection::MemoryDreaming,
    SettingsSection::Scheduling,
    SettingsSection::HealthAlerts,
    SettingsSection::WorkerResults,
    SettingsSection::CodeIntelligence,
    SettingsSection::ProviderBilling,
    SettingsSection::ProviderIsolation,
    SettingsSection::WorkerIsolation,
    SettingsSection::ProviderSubagents,
    SettingsSection::ProviderSkills,
    SettingsSection::ApiRoutes,
    SettingsSection::HarnessTools,
    SettingsSection::Benchmarks,
    SettingsSection::ResourceLimits,
    SettingsSection::BuildGovernor,
    SettingsSection::MergeQueue,
    SettingsSection::SandboxStorage,
    SettingsSection::BuildCache,
    SettingsSection::AgentBuilds,
];
