//! Harness-manager scope picker state (#4228 slice 4): the Epic and Group rows,
//! the selection and the configure request it builds.
//! `rsi::overlay::harness_manager` re-exports it and keeps the daemon calls.

use std::collections::HashSet;

use rsi_common::harness_manager::{
    ConfigureHarnessManagerRequestV1, HARNESS_MANAGER_MAX_EPICS, HARNESS_MANAGER_MAX_GROUPS,
    HarnessManagerScopeModeV1,
};
use rsi_common::harness_manager_v2::{
    ConfigureHarnessManagerWithPolicyRequestV2, ManagerOperatingModeV2, ManagerPolicyV2,
};

use super::grant_editor::GrantEditor;
use rsi_common::types::SessionKind;
use uuid::Uuid;

#[derive(Debug)]
pub struct HarnessManagerScopeRow {
    pub id: Uuid,
    pub name: String,
    pub group_name: String,
    pub group_id: Option<Uuid>,
    pub kind: SessionKind,
    pub available: bool,
}

#[derive(Debug)]
pub struct HarnessManagerScopeState {
    pub project_id: Uuid,
    pub project_name: String,
    pub manager_name: String,
    pub manager_session_id: Uuid,
    pub expected_row_version: i64,
    pub appointing: bool,
    pub rows: Vec<HarnessManagerScopeRow>,
    pub selected_epics: HashSet<Uuid>,
    pub selected_groups: HashSet<Uuid>,
    pub all_project: bool,
    pub selected: usize,
    pub query: String,
    pub searching: bool,
    pub error: Option<String>,
    /// #6183: the predecessor's grant a seat change carries (`None`: a first
    /// appointment or a scope edit, which keep #1145).
    pub carry: Option<SeatCarry>,
}

/// Where the carried-grant confirmation stands.
#[derive(Debug)]
pub enum SeatCarryStage {
    /// The picker is showing; Enter opens the confirmation.
    Picking,
    /// The grant being carried is shown; Enter saves, `e` edits, Esc cancels.
    Confirming,
    /// The policy editor is open on the carried draft.
    Editing(Box<GrantEditor>),
}

/// #6183: a seat change carries the predecessor's policy through
/// `ConfigureHarnessManagerWithPolicy`, so the new seat lands with a live grant
/// in the same transaction instead of reading "policy revoked".
#[derive(Debug)]
pub struct SeatCarry {
    pub policy: ManagerPolicyV2,
    /// The saved policy row's version (the policy fence of the save).
    pub expected_policy_version: i64,
    /// The saved row read "revoked": it is a draft the save re-grants.
    pub was_revoked: bool,
    pub predecessor_name: String,
    pub stage: SeatCarryStage,
}

impl SeatCarry {
    /// The confirmation text: what is carried, and the keys.
    #[must_use]
    pub fn confirmation_lines(
        &self,
        manager_name: &str,
        project_name: &str,
        scope_mode: HarnessManagerScopeModeV1,
    ) -> Vec<String> {
        let mut lines = vec![format!(
            "Seat of {project_name}: {} → {manager_name}.",
            self.predecessor_name
        )];
        lines.extend(carried_grant_lines(
            &self.policy,
            self.was_revoked,
            scope_mode,
        ));
        lines.push("Enter or y: save the seat with this grant · e: edit the policy first · Esc: cancel, nothing is saved.".into());
        lines
    }
}

/// What a seat change hands the new seat, in words (#6183): the preset and
/// allowances, and whether the seat can run work.
#[must_use]
pub fn carried_grant_lines(
    policy: &ManagerPolicyV2,
    was_revoked: bool,
    scope_mode: HarnessManagerScopeModeV1,
) -> Vec<String> {
    let summary = GrantEditor::for_manager(policy.clone(), scope_mode).summary();
    let mut lines = vec![
        format!("Grant carried to the new seat: {summary}."),
        format!(
            "Mode: {}. {}",
            mode_label(policy.mode),
            if policy.mode == ManagerOperatingModeV2::Execute {
                "The new seat can run work."
            } else {
                "The new seat cannot run work in this mode."
            }
        ),
    ];
    if was_revoked {
        lines.push(
            "The saved policy was revoked; saving re-grants this draft to the new seat.".into(),
        );
    }
    lines
}

fn mode_label(mode: ManagerOperatingModeV2) -> &'static str {
    match mode {
        ManagerOperatingModeV2::Status => "Status",
        ManagerOperatingModeV2::Monitor => "Monitor",
        ManagerOperatingModeV2::Execute => "Execute",
    }
}

impl HarnessManagerScopeState {
    /// The one-transaction seat-and-policy save, when a grant is carried.
    #[must_use]
    pub fn carried_request(&self) -> Option<ConfigureHarnessManagerWithPolicyRequestV2> {
        let carry = self.carry.as_ref()?;
        Some(ConfigureHarnessManagerWithPolicyRequestV2 {
            scope: self.request(),
            expected_policy_version: carry.expected_policy_version,
            idempotency_key: Uuid::new_v4().to_string(),
            policy: carry.policy.clone(),
            // The whole policy is sent, so nothing is inherited (#4300).
            inherit: Default::default(),
        })
    }

    /// The scope mode the draft selection saves under.
    #[must_use]
    pub fn scope_mode(&self) -> HarnessManagerScopeModeV1 {
        self.request().scope_mode()
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, epic)| {
                epic.name.to_lowercase().contains(&query)
                    || epic.group_name.to_lowercase().contains(&query)
                    || epic.id.to_string().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub fn request(&self) -> ConfigureHarnessManagerRequestV1 {
        let mut epic_ids: Vec<_> = self.selected_epics.iter().copied().collect();
        epic_ids.sort_unstable();
        let mut group_ids: Vec<_> = self.selected_groups.iter().copied().collect();
        group_ids.sort_unstable();
        ConfigureHarnessManagerRequestV1 {
            project_id: self.project_id,
            session_id: self.manager_session_id,
            epic_ids: (!self.all_project).then_some(epic_ids),
            group_ids,
            expected_row_version: self.expected_row_version,
        }
    }

    pub fn inherited(&self, row: &HarnessManagerScopeRow) -> bool {
        self.all_project
            || row
                .group_id
                .is_some_and(|id| self.selected_groups.contains(&id))
    }

    pub fn chosen(&self, row: &HarnessManagerScopeRow) -> bool {
        if row.kind == SessionKind::Group {
            self.selected_groups.contains(&row.id)
        } else {
            self.selected_epics.contains(&row.id)
        }
    }

    pub fn select_project(&mut self) {
        self.all_project = true;
        self.selected_epics.clear();
        self.selected_groups.clear();
        self.error = None;
    }

    pub fn toggle_selected(&mut self) {
        let Some(&index) = self.visible_indices().get(self.selected) else {
            return;
        };
        let row = &self.rows[index];
        let groups = row.kind == SessionKind::Group;
        let selected = if groups {
            &mut self.selected_groups
        } else {
            &mut self.selected_epics
        };
        if selected.remove(&row.id) {
            self.error = None;
            return;
        }
        if !row.available {
            self.error = Some("Selection unavailable. Reopen :manager scope to refresh.".into());
            return;
        }
        if !groups
            && row
                .group_id
                .is_some_and(|id| self.selected_groups.contains(&id))
        {
            self.error = Some(
                "Covered by selected Group. Deselect Group to choose individual Epics.".into(),
            );
            return;
        }
        let (count, limit, label) = if groups {
            (
                self.selected_groups.len(),
                HARNESS_MANAGER_MAX_GROUPS,
                "Groups",
            )
        } else {
            (
                self.selected_epics.len(),
                HARNESS_MANAGER_MAX_EPICS,
                "individual Epics",
            )
        };
        if count >= limit {
            self.error = Some(format!("Select up to {limit} {label}. Deselect one first."));
            return;
        }
        self.all_project = false;
        if groups {
            self.selected_groups.insert(row.id);
            for epic in &self.rows {
                if epic.group_id == Some(row.id) {
                    self.selected_epics.remove(&epic.id);
                }
            }
        } else {
            self.selected_epics.insert(row.id);
        }
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_indices_filter_rows_by_name_group_or_id() {
        let row = |name: &str, group: &str| HarnessManagerScopeRow {
            id: Uuid::new_v4(),
            name: name.into(),
            group_name: group.into(),
            group_id: None,
            kind: SessionKind::Epic,
            available: true,
        };
        let mut state = HarnessManagerScopeState {
            project_id: Uuid::new_v4(),
            project_name: "Project".into(),
            manager_name: "Manager".into(),
            manager_session_id: Uuid::new_v4(),
            expected_row_version: 1,
            appointing: false,
            rows: vec![row("Alpha", "Core"), row("Beta", "Edge")],
            selected_epics: HashSet::new(),
            selected_groups: HashSet::new(),
            all_project: false,
            selected: 0,
            query: String::new(),
            searching: false,
            error: None,
            carry: None,
        };
        assert_eq!(state.visible_indices(), vec![0, 1]);
        state.query = "edge".into();
        assert_eq!(state.visible_indices(), vec![1]);
    }
}
