//! Key handling for the settings pane.

use crate::action_registry::ActionContextFromApp;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::claude_config;
use crate::mcp_server_rows::{
    McpRow, definition_is_shown_exactly, mcp_row_at, project_definition_title,
    project_definition_view, project_server_description,
};
use crate::modalkit_types::LcAction;
use crate::model_control_stats::stats_row_action;
use crate::overlay::mcp_server_form::{open_mcp_server_form, open_mcp_server_secret_form};
use crate::overlay::{
    open_budget_policy_form, open_hook_form, open_provider_credential_form, open_provider_form,
    open_text_area_bg_editor,
};
use crate::served_methods::DaemonFeature;
use crate::settings::{DaemonFeatureEntry, UserSettings};
#[cfg(test)]
use crate::settings::{
    DaemonFeatureValue, FORMULATION_ANIM_DURATIONS, OBSERVATION_THRESHOLDS, cycle_u64,
};
use crate::settings_registry::{
    SETTINGS, SettingId, SettingOwner, SettingSpec, SettingsGroup, SettingsSection,
};
use crate::settings_staging::{
    LocalPref, LocalPrefLive, PendingSettingsLive, RowValue, SYSTEM_PROMPT_FIELD, Step,
    pending_count, row_value_of_entry,
};
use crate::types::{
    HookFormEditingTarget, Pane, ProjectMcpApprovalConfirmation, ProviderAccountLabelTarget,
    ProviderKeyClearConfirmation, SettingsFocus, SettingsState, SkillDeleteConfirmation,
};
use rsi_common::mcp_project::{
    ApproveProjectMcpServerParams, ForgetProjectMcpServerParams, ProjectMcpServerSummary,
    ProjectMcpState, RevokeProjectMcpServerParams,
};
use rsi_common::provider_accounts::{
    AddProviderAccountParams, LABEL_HINT, MAX_LABEL_LEN, UpdateProviderAccountParams, valid_label,
};
use rsi_common::provider_credentials::ProviderCredentialSlot;
use rsi_common::types::SessionProvider;

pub use rsi_tui_base::types::DAEMON_FEATURE_SECTIONS;

/// The `app.daemon_features` field name for a registry row, for every row
/// that is represented in the flat daemon-features list — whether the
/// registry classes its owner `Daemon` (persisted runtime config) or
/// `DaemonState` (model control / sandbox storage, reached through the same
/// generic toggle path even though it is a different RPC family).
pub(crate) fn daemon_feature_field_for(id: SettingId) -> Option<&'static str> {
    match id {
        SettingId::ModelControlMode => Some("model_control_mode"),
        SettingId::EmergencyStop => Some("model_control_stop_all"),
        SettingId::SandboxStorageStatus => Some("sandbox_storage_status"),
        SettingId::TargetPoolStatus => Some("target_pool_status"),
        SettingId::WorkerFsIsolationStatus => Some("worker_fs_isolation_status"),
        SettingId::CloudSpendStatus => Some("cloud_spend_status"),
        SettingId::OpenRouterSpendStatus => Some("openrouter_spend_status"),
        SettingId::HostLoadStatus => Some("host_load_status"),
        SettingId::PreviewReclaim => Some("sandbox_build_cache_dry_run"),
        SettingId::ReclaimNow => Some("sandbox_build_cache_reclaim_now"),
        SettingId::ProjectRollingSync => Some("project_rolling_sync"),
        SettingId::ProjectCodegraphIndexing => Some("project_codegraph_indexing"),
        // The stall classifier model is edited through the Model Roles
        // dropdown (`agent_actors_dropdown_config` idx 5), never through the
        // generic daemon-feature row path, even though its value is cached
        // in `app.daemon_features` for `DaemonFeatureEntry::display_value`.
        SettingId::ClassifierModel => None,
        _ => SETTINGS.iter().find(|spec| spec.id == id).and_then(|spec| {
            if let SettingOwner::Daemon(field) = spec.owner {
                Some(field)
            } else {
                None
            }
        }),
    }
}

/// The `MemoryDreaming` section's daemon-owned row count.
#[must_use]
pub fn memory_dreaming_row_count() -> usize {
    SETTINGS
        .iter()
        .filter(|spec| spec.section == SettingsSection::MemoryDreaming)
        .count()
}

/// The daemon feature a Settings tab needs to be shown at all (#1380): the
/// tabs of the later features, which the daemon's `served_methods` can take
/// away. Every other tab is the terminal's own.
#[must_use]
pub(crate) fn section_feature(section: SettingsSection) -> Option<DaemonFeature> {
    match section {
        SettingsSection::ApiProviders => Some(DaemonFeature::CustomProvidersRead),
        SettingsSection::ProviderKeys => Some(DaemonFeature::ProviderKeysRead),
        SettingsSection::ClaudeHooks => Some(DaemonFeature::ClaudeHooksRead),
        SettingsSection::ClaudeSkills => Some(DaemonFeature::ClaudeSkillsRead),
        SettingsSection::McpServers => Some(DaemonFeature::McpServersRead),
        _ => None,
    }
}

/// The Settings tabs the daemon at `socket_path` does not serve: no rail tab,
/// no tab key and no search match reaches them. Empty when the daemon sent no
/// `served_methods`.
#[must_use]
pub(crate) fn hidden_sections(socket_path: &std::path::Path) -> Vec<SettingsSection> {
    SettingsSection::ALL
        .iter()
        .copied()
        .filter(|section| {
            section_feature(*section).is_some_and(|feature| !feature.offered(socket_path))
        })
        .collect()
}

/// Every registry row for `section` that is backed by a flat
/// `app.daemon_features` entry, paired with that entry's index, in registry
/// (`SETTINGS` declaration) order.
#[must_use]
pub fn daemon_feature_rows_for_section(
    app: &App,
    section: SettingsSection,
) -> Vec<(&'static SettingSpec, usize)> {
    SETTINGS
        .iter()
        .filter(|spec| spec.section == section)
        .filter_map(|spec| {
            let field = daemon_feature_field_for(spec.id)?;
            let vec_idx = app.daemon_features.iter().position(|e| e.field == field)?;
            Some((spec, vec_idx))
        })
        .collect()
}

/// Resolve a within-section row index to its `app.daemon_features` index.
///
/// Covers every section whose rows are daemon-features-backed.
#[must_use]
pub fn daemon_feature_vec_index(app: &App, section: SettingsSection, idx: usize) -> Option<usize> {
    daemon_feature_rows_for_section(app, section)
        .get(idx)
        .map(|(_, vec_idx)| *vec_idx)
}

/// Match count for `/` search within one section (Epic M design D.3).
///
/// The number of the section's rows whose label, summary, detail or
/// keywords match every whitespace-separated term of `query`
/// (case-insensitive AND, mirroring `overlay/keybindings_help.rs`'s
/// help-search semantics).
#[must_use]
pub fn search_match_count_in_section(section: SettingsSection, query: &str) -> usize {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return 0;
    }
    SETTINGS
        .iter()
        .filter(|spec| spec.section == section)
        .filter(|spec| spec_matches_terms(spec, &terms))
        .count()
}

/// Whether a rendered row belongs to a matching registry setting. Expanded
/// rows share their parent setting's search terms.
pub fn search_row_matches(section: SettingsSection, ui_row: usize, query: &str) -> bool {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return false;
    }
    SETTINGS
        .iter()
        .filter(|spec| spec.section == section)
        .nth(spec_position_for_ui_row(section, ui_row))
        .is_some_and(|spec| spec_matches_terms(spec, &terms))
}

fn spec_matches_terms(spec: &SettingSpec, terms: &[String]) -> bool {
    let mut haystack = format!(
        "{} {} {}",
        spec.label,
        spec.section.label(),
        spec.section.group().label()
    )
    .to_lowercase();
    haystack.push(' ');
    haystack.push_str(&spec.summary.to_lowercase());
    if let Some(detail) = spec.detail {
        haystack.push(' ');
        haystack.push_str(&detail.to_lowercase());
    }
    for keyword in spec.keywords {
        haystack.push(' ');
        haystack.push_str(&keyword.to_lowercase());
    }
    for field in spec.owner.daemon_fields() {
        haystack.push(' ');
        haystack.push_str(&field.to_lowercase());
    }
    terms.iter().all(|term| haystack.contains(term.as_str()))
}

/// Dynamic-list settings can occupy more than one physical UI row. Search
/// and highlighting map every expanded row back to its registry setting.
///
/// Every other section's registry-spec position already equals its UI row
/// index. Translate a UI row index into the (possibly collapsed)
/// registry-spec position search operates over.
const fn spec_position_for_ui_row(section: SettingsSection, ui_row: usize) -> usize {
    match section {
        SettingsSection::ThemeColors => match ui_row {
            0 => 0,
            1..=17 => 1,
            _ => 2,
        },
        SettingsSection::SessionList => {
            let optional_columns = crate::types::NavigatorOptionalColumn::ALL.len();
            if ui_row == 0 {
                0
            } else if ui_row <= optional_columns {
                1
            } else {
                2
            }
        }
        SettingsSection::ApiProviders
        | SettingsSection::ClaudeHooks
        | SettingsSection::ClaudeSkills
        | SettingsSection::ProviderKeys => 0,
        SettingsSection::Usage => {
            if ui_row == 6 {
                1
            } else {
                0
            }
        }
        _ => ui_row,
    }
}

/// The inverse of `spec_position_for_ui_row`: the first UI row a matched
/// registry spec occupies, so a search jump lands on a real, selectable row
/// even for a spec whose section expands it into several UI rows.
const fn ui_row_for_spec_position(section: SettingsSection, spec_position: usize) -> usize {
    match section {
        SettingsSection::ThemeColors => match spec_position {
            0 => 0,
            1 => 1,
            _ => 18,
        },
        SettingsSection::SessionList => match spec_position {
            0 => 0,
            1 => 1,
            _ => 1 + crate::types::NavigatorOptionalColumn::ALL.len(),
        },
        SettingsSection::Usage => {
            if spec_position == 1 {
                6
            } else {
                0
            }
        }
        _ => spec_position,
    }
}

fn search_candidates(
    query: &str,
    hidden: &[SettingsSection],
) -> Vec<(usize, usize, SettingsSection)> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for (section_pos, section) in SettingsSection::ALL.iter().enumerate() {
        if hidden.contains(section) {
            continue;
        }
        for (row_idx, spec) in SETTINGS
            .iter()
            .filter(|spec| spec.section == *section)
            .enumerate()
        {
            if spec_matches_terms(spec, &terms) {
                candidates.push((section_pos, row_idx, *section));
            }
        }
    }
    candidates
}

/// The first match at or after `(from_section, from_index)` in page order.
///
/// Wraps to the first match overall when nothing qualifies from the cursor
/// to the end. `inclusive` controls whether the row at
/// `(from_section, from_index)` itself counts as a match: `Enter` (jump to
/// the query) wants it included; `n` (next distinct match) wants it
/// excluded, so a repeated `n` on a still-selected multi-row match (e.g. a
/// `ThemeColors` role row) advances instead of re-selecting the same spec.
#[must_use]
pub fn find_next_search_match(
    query: &str,
    from_section: SettingsSection,
    from_index: usize,
    inclusive: bool,
    hidden: &[SettingsSection],
) -> Option<(SettingsSection, usize)> {
    let candidates = search_candidates(query, hidden);
    if candidates.is_empty() {
        return None;
    }
    let from_section_pos = SettingsSection::ALL
        .iter()
        .position(|section| *section == from_section)
        .unwrap_or(0);
    let from_spec_position = spec_position_for_ui_row(from_section, from_index);
    let from = (from_section_pos, from_spec_position);
    candidates
        .iter()
        .find(|(section_pos, row_idx, _)| {
            let candidate = (*section_pos, *row_idx);
            if inclusive {
                candidate >= from
            } else {
                candidate > from
            }
        })
        .or_else(|| candidates.first())
        .map(|(_, row_idx, section)| (*section, ui_row_for_spec_position(*section, *row_idx)))
}

/// The previous match before `(from_section, from_index)`, wrapping to the
/// last match when nothing precedes the cursor. `inclusive` mirrors
/// `find_next_search_match`'s parameter (Epic M design D.3's `N`).
#[must_use]
pub fn find_prev_search_match(
    query: &str,
    from_section: SettingsSection,
    from_index: usize,
    inclusive: bool,
    hidden: &[SettingsSection],
) -> Option<(SettingsSection, usize)> {
    let candidates = search_candidates(query, hidden);
    if candidates.is_empty() {
        return None;
    }
    let from_section_pos = SettingsSection::ALL
        .iter()
        .position(|section| *section == from_section)
        .unwrap_or(0);
    let from_spec_position = spec_position_for_ui_row(from_section, from_index);
    let from = (from_section_pos, from_spec_position);
    candidates
        .iter()
        .rev()
        .find(|(section_pos, row_idx, _)| {
            let candidate = (*section_pos, *row_idx);
            if inclusive {
                candidate <= from
            } else {
                candidate < from
            }
        })
        .or_else(|| candidates.last())
        .map(|(_, row_idx, section)| (*section, ui_row_for_spec_position(*section, *row_idx)))
}

// --- Hooks helpers ---------------------------------------------------------

/// Open the hook form populated for editing the row at the current selection.
/// If the selection is past the end (empty list), behave like 'a' and open a
/// blank form so the user has an immediate affordance.
fn open_hook_edit_for_selected_index(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let target = {
        let rows = app.cached_claude_settings_rows();
        rows.get(idx).map(|row| HookFormEditingTarget {
            event: row.event.clone(),
            entry_index: row.entry_index,
            hook_index: row.hook_index,
        })
    };
    open_hook_form(app, target);
}

/// Delete the hook row at the current selection through the daemon
/// (`PutClaudeHooks` with the cached revision; a stale one opens the conflict
/// prompt, hub #3039).
fn delete_hook_at_selected_index(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let target = {
        let rows = app.cached_claude_settings_rows();
        rows.get(idx)
            .map(|row| (row.event.clone(), row.entry_index, row.hook_index))
    };
    let Some((event, entry_index, hook_index)) = target else {
        return;
    };
    let Some(view) = app.cached_claude_hooks.clone() else {
        return;
    };
    let edit = claude_config::HookEdit::Delete {
        event,
        entry_index,
        hook_index,
    };
    let hooks = edit.apply(view.hooks);
    app.pending_lc_actions.push(LcAction::SaveClaudeHooks {
        expected_revision: view.revision,
        hooks,
        edit,
    });
}

// --- Budgets helpers --------------------------------------------------------

/// Handle Enter/Space in the Budgets category: edit the selected policy, or
/// open a blank add form if the selection is on the synthetic empty-state
/// row (mirrors `open_hook_edit_for_selected_index`'s "behave like 'a' when
/// empty" logic).
fn handle_budgets_enter(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let policy = app
        .cached_model_control_status
        .as_ref()
        .and_then(|status| status.policies.get(idx).cloned());
    match policy {
        Some(p) => open_budget_policy_form(app, Some((idx, &p))),
        None => open_budget_policy_form(app, None),
    }
}

/// Delete the budget policy row at the current selection. Enqueues an
/// `LcAction` (RPC round-trip required) instead of mutating locally — unlike
/// `ApiModels`' 'd' arm, which mutates `app.settings.custom_providers`
/// synchronously because custom providers are LOCAL-only settings. No-op if
/// the selection is on the synthetic "(no budget policies)" row. The action
/// carries the policy of the row, not the row's index: the list may be read
/// again before the delete is sent.
fn delete_selected_budget_policy(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let shown = app
        .cached_model_control_status
        .as_ref()
        .and_then(|status| status.policies.get(idx).cloned());
    let Some(shown) = shown else {
        return;
    };
    app.pending_lc_actions
        .push(LcAction::DeleteBudgetPolicy(Box::new(shown)));
}

// --- Provider Keys helpers (#694 K1b) ---------------------------------------

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// Arm-then-confirm window for clearing a credential — matches
/// `app::issues`' `IssueCancelConfirmation` TTL exactly.
const CLEAR_CONFIRM_TTL_MS: i64 = 2_000;

/// Selected slot for the Provider Keys category's current row.
/// `ProviderCredentialSlot::ALL` is a fixed, ordered slot enum, so
/// `selected_index` maps onto it directly — no daemon round trip needed to
/// know WHICH slot is selected, only to know its current state.
fn selected_provider_credential_slot(app: &App) -> Option<ProviderCredentialSlot> {
    ProviderCredentialSlot::ALL
        .get(app.settings_state.selected_index)
        .copied()
}

/// Open the credential form for the selected slot. `rotate` picks
/// Set (`false`) vs Rotate (`true`) — see the `Enter`/`s`/`r` arms below.
fn open_provider_credential_form_for_selected(app: &mut App, rotate: bool) {
    if let Some(slot) = selected_provider_credential_slot(app) {
        open_provider_credential_form(app, slot, rotate);
    }
}

/// `c`: fire an immediate `CheckProviderCredential` for the selected slot.
fn check_selected_provider_credential(app: &mut App) {
    if let Some(slot) = selected_provider_credential_slot(app) {
        app.pending_lc_actions
            .push(LcAction::CheckProviderCredentialSlot(slot));
    } else if app.settings_state.selected_index < crate::provider_credential_rows::login_row_end() {
        // A login row: `c` probes the CLI logins now (#2753).
        app.pending_lc_actions
            .push(LcAction::RefreshProviderLogin { probe: true });
    } else if app.settings_state.selected_index
        < crate::provider_credential_rows::provider_key_row_count()
    {
        // A contract row: `c` runs the CLI contract canary now (#2755).
        app.pending_lc_actions
            .push(LcAction::RefreshProviderContract { probe: true });
    }
}

/// `d` on a Provider Keys row: first press arms a "press d again" clear
/// confirmation for the selected slot; a second `d` on the SAME slot within
/// `CLEAR_CONFIRM_TTL_MS` enqueues the clear. Mirrors
/// `app::issues::arm_issue_cancel`/`submit_issue_cancel`'s arm-then-confirm
/// shape (`IssueCancelConfirmation`) — identity- and TTL-checked at confirm
/// time rather than cleared on ordinary navigation.
fn arm_or_confirm_clear_selected_credential(app: &mut App) {
    let Some(slot) = selected_provider_credential_slot(app) else {
        return;
    };
    let now = now_ms();
    let confirmed = app
        .settings_state
        .provider_key_clear_confirmation
        .is_some_and(|c| {
            c.slot == slot && now.saturating_sub(c.armed_at_ms) <= CLEAR_CONFIRM_TTL_MS
        });
    if confirmed {
        app.settings_state.provider_key_clear_confirmation = None;
        app.pending_lc_actions
            .push(LcAction::ClearProviderCredentialSlot(slot));
    } else {
        app.settings_state.provider_key_clear_confirmation = Some(ProviderKeyClearConfirmation {
            slot,
            armed_at_ms: now,
        });
        app.notify(format!("Clear {slot} credential? Press d again to confirm"));
    }
}

/// `i`: import every importable slot from its legacy env var. Global action
/// (not scoped to the selected row).
fn import_provider_credentials_from_env(app: &mut App) {
    app.pending_lc_actions
        .push(LcAction::ImportProviderCredentialsFromEnv);
}

fn selected_mcp_summary(app: &App) -> Option<&rsi_common::mcp::McpServerSummary> {
    match mcp_row_at(app, app.settings_state.selected_index)? {
        McpRow::Server(summary) => Some(summary),
        McpRow::Project(_) => None,
    }
}

/// The discovered project server under the cursor (#7516).
fn selected_project_mcp_server(app: &App) -> Option<&ProjectMcpServerSummary> {
    match mcp_row_at(app, app.settings_state.selected_index)? {
        McpRow::Project(server) => Some(server),
        McpRow::Server(_) => None,
    }
}

/// The complete definition of a discovered project server, in the scrolling
/// text view: every character of what an approval binds.
fn open_project_definition_view(app: &mut App, server: &ProjectMcpServerSummary) {
    crate::overlay::skill_preview::open_text_preview(
        app,
        project_definition_title(server),
        project_definition_view(server),
    );
}

/// Enter on an MCP row: edit the operator's server (or add one on the
/// placeholder), or show the complete definition of a discovered project
/// server.
fn open_mcp_server_form_for_selected(app: &mut App) {
    if let Some(server) = selected_project_mcp_server(app).cloned() {
        open_project_definition_view(app, &server);
        return;
    }
    let summary = selected_mcp_summary(app).cloned();
    open_mcp_server_form(app, summary.as_ref());
}

/// The vault id the credential keys act on: the operator server's id, or the
/// credential id of an approved project server. A discovered server that is
/// not approved takes no credential.
fn selected_mcp_credential_id(app: &mut App) -> Option<String> {
    if let Some(summary) = selected_mcp_summary(app) {
        return Some(summary.definition.id.clone());
    }
    let (approved, id) = selected_project_mcp_server(app).map(|server| {
        (
            server.state == ProjectMcpState::Approved,
            server.credential.id.clone(),
        )
    })?;
    if approved {
        return Some(id);
    }
    app.notify_error("Approve this project MCP server before giving it a credential");
    None
}

fn open_mcp_secret_form_for_selected(app: &mut App, rotate: bool) {
    if let Some(id) = selected_mcp_credential_id(app) {
        open_mcp_server_secret_form(app, id, rotate);
    }
}

fn clear_selected_mcp_credential(app: &mut App) {
    if let Some(id) = selected_mcp_credential_id(app) {
        app.pending_lc_actions
            .push(LcAction::ClearMcpServerSecret { id });
    }
}

fn toggle_selected_mcp_server(app: &mut App) {
    if let Some(summary) = selected_mcp_summary(app) {
        app.pending_lc_actions.push(LcAction::SetMcpServerEnabled {
            id: summary.definition.id.clone(),
            enabled: !summary.definition.enabled,
        });
        return;
    }
    approve_or_revoke_selected_project_mcp_server(app);
}

fn review_selected_mcp_tool_catalog(app: &mut App) {
    use rsi_common::mcp::{McpToolApprovalTarget, ReviewMcpToolCatalogParams};

    let (width, height) = app.last_terminal_size;
    if width < 60 || height < 10 {
        app.settings_state.mcp_tool_catalog_confirmation = None;
        app.notify_error(
            "Resize the terminal to at least 60 columns and 10 rows to review MCP tools",
        );
        return;
    }
    let target = match mcp_row_at(app, app.settings_state.selected_index) {
        Some(McpRow::Server(server)) if server.definition.enabled => {
            McpToolApprovalTarget::Operator(server.definition.id.clone())
        }
        Some(McpRow::Project(server)) if server.state == ProjectMcpState::Approved => {
            McpToolApprovalTarget::Project(server.credential.id.clone())
        }
        _ => {
            app.notify_error("Enable or approve the MCP server before reviewing its tools");
            return;
        }
    };
    let params = app
        .settings_state
        .mcp_tool_catalog_confirmation
        .take()
        .filter(|(armed, at)| {
            armed.target == target && now_ms().saturating_sub(*at) <= APPROVE_CONFIRM_TTL_MS
        })
        .map_or(
            ReviewMcpToolCatalogParams {
                target,
                confirm_proposal: None,
            },
            |(armed, _)| armed,
        );
    app.pending_lc_actions
        .push(LcAction::ReviewMcpToolCatalog { params });
}

/// #7646: the daemon refuses to forget a live approval.
fn forget_selected_project_mcp_approval(app: &mut App) {
    let Some(server) = selected_project_mcp_server(app).cloned() else {
        app.notify_error("Select a project MCP server to forget its revoked approval");
        return;
    };
    app.pending_lc_actions
        .push(LcAction::ForgetProjectMcpServerApproval {
            params: ForgetProjectMcpServerParams {
                project_id: server.project_id,
                name: server.name,
            },
        });
}

/// Window between the two `t` presses that approve a discovered project MCP
/// server. Far longer than the clear confirmations: between them the operator
/// reads the complete definition the first press opens.
const APPROVE_CONFIRM_TTL_MS: i64 = 120_000;

/// `t` on a discovered project server (#7516). An approved server is revoked
/// at once, because stopping is the safe direction. A pending or changed one
/// is approved by a second `t` on the same definition.
fn approve_or_revoke_selected_project_mcp_server(app: &mut App) {
    let Some(server) = selected_project_mcp_server(app).cloned() else {
        return;
    };
    match server.state {
        ProjectMcpState::Approved => {
            app.pending_lc_actions
                .push(LcAction::RevokeProjectMcpServerApproval {
                    params: RevokeProjectMcpServerParams {
                        project_id: server.project_id,
                        name: server.name,
                    },
                });
        }
        ProjectMcpState::Unsupported => app.notify_error(project_server_description(&server)),
        ProjectMcpState::Pending | ProjectMcpState::Changed => {
            arm_or_confirm_project_mcp_approval(app, server);
        }
    }
}

/// The first `t` opens the complete definition in the scrolling text view and
/// arms the approval; a second `t` on the SAME project, name and fingerprint
/// within `APPROVE_CONFIRM_TTL_MS` enqueues it. So no approval is confirmed
/// from a summary, and none for a definition the view cannot draw exactly. The
/// daemon refuses the approval when the project no longer declares that
/// fingerprint.
fn arm_or_confirm_project_mcp_approval(app: &mut App, server: ProjectMcpServerSummary) {
    let now = now_ms();
    let confirmed = app
        .settings_state
        .project_mcp_approval_confirmation
        .as_ref()
        .is_some_and(|armed| {
            armed.project_id == server.project_id
                && armed.name == server.name
                && armed.fingerprint == server.fingerprint
                && now.saturating_sub(armed.armed_at_ms) <= APPROVE_CONFIRM_TTL_MS
        });
    if confirmed {
        app.settings_state.project_mcp_approval_confirmation = None;
        app.pending_lc_actions
            .push(LcAction::ApproveProjectMcpServer {
                params: ApproveProjectMcpServerParams {
                    project_id: server.project_id,
                    name: server.name,
                    fingerprint: server.fingerprint,
                },
            });
        return;
    }
    // Never arm an approval of text this screen cannot draw character for
    // character: the operator would confirm something other than what runs.
    if !definition_is_shown_exactly(&server.definition) {
        app.settings_state.project_mcp_approval_confirmation = None;
        app.notify_error(
            "This definition holds characters that cannot be shown exactly, so it cannot be approved here",
        );
        return;
    }
    open_project_definition_view(app, &server);
    app.settings_state.project_mcp_approval_confirmation = Some(ProjectMcpApprovalConfirmation {
        project_id: server.project_id,
        name: server.name,
        fingerprint: server.fingerprint,
        armed_at_ms: now,
    });
}

// --- Skills helpers --------------------------------------------------------

/// Open the read-only SKILL.md viewer for the currently selected skill row
/// (read through the daemon's `GetSkill`).
fn open_skill_preview_for_selected_index(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let name = {
        let skills = app.cached_user_skills();
        skills.get(idx).map(|s| s.name.clone())
    };
    if let Some(name) = name {
        app.pending_lc_actions
            .push(LcAction::OpenSkillPreview { name });
    }
}

/// Enable or disable the selected skill through the daemon's
/// `SetSkillEnabled` (the rename to or from `<name>.disabled`).
fn toggle_skill_at_selected_index(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let selected = {
        let skills = app.cached_user_skills();
        skills.get(idx).map(|s| (s.name.clone(), s.enabled))
    };
    if let Some((name, enabled)) = selected {
        app.pending_lc_actions.push(LcAction::SetSkillEnabled {
            name,
            enabled: !enabled,
        });
    }
}

/// `d` on a Skills row: the first press arms a "press d again" confirmation
/// for the selected skill; a second `d` on the SAME skill within
/// `CLEAR_CONFIRM_TTL_MS` asks the daemon to delete it (`DeleteSkill`, which
/// moves it into the daemon's skill trash, local #91). Same arm-then-confirm
/// shape as `arm_or_confirm_clear_selected_credential`.
fn arm_or_confirm_delete_selected_skill(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let name = {
        let skills = app.cached_user_skills();
        skills.get(idx).map(|s| s.name.clone())
    };
    let Some(name) = name else {
        return;
    };
    let now = now_ms();
    let confirmed = app
        .settings_state
        .skill_delete_confirmation
        .as_ref()
        .is_some_and(|c| {
            c.name == name && now.saturating_sub(c.armed_at_ms) <= CLEAR_CONFIRM_TTL_MS
        });
    if !confirmed {
        app.settings_state.skill_delete_confirmation = Some(SkillDeleteConfirmation {
            name: name.clone(),
            armed_at_ms: now,
        });
        app.notify(format!(
            "Delete skill {name} (moved to the trash)? Press d again to confirm"
        ));
        return;
    }
    app.settings_state.skill_delete_confirmation = None;
    app.pending_lc_actions.push(LcAction::DeleteSkill { name });
}

/// Handle a key event while a Settings pane is focused.
/// Returns true if the key was consumed.
pub async fn handle_settings_key_event(app: &mut App, key: KeyEvent) -> bool {
    if handle_provider_account_key(app, key).await {
        return true;
    }
    // An open dropdown owns its local navigation and text-like selection keys.
    // Preserve that precedence before adapting Settings keys through the registry.
    if (app.settings_state.model_dropdown.open || app.settings_state.query_active)
        && handle_settings_key(app, key)
    {
        return true;
    }

    let key = if app.settings_state.model_dropdown.open
        && crate::overlay::launch_settings::is_help_key(key)
    {
        KeyEvent {
            modifiers: KeyModifiers::NONE,
            ..key
        }
    } else {
        key
    };
    let context = crate::action_registry::ActionContext::from_app(app);
    if crate::action_registry::has_binding_for_key(&context, key) {
        match crate::action_registry::request_for_key(&context, key) {
            crate::action_registry::ActionAvailability::Available(request) => {
                crate::action_handler::dispatch_registered_action(app, request).await;
            }
            crate::action_registry::ActionAvailability::Unavailable { reason } => {
                app.notify(reason);
            }
        }
        return true;
    }

    handle_settings_key(app, key)
}

pub(crate) fn paste_provider_account_label(app: &mut App, text: &str) -> bool {
    if !matches!(app.focused_pane(), Some(Pane::Settings)) {
        return false;
    }
    let Some((_, label)) = &mut app.settings_state.provider_account_label_edit else {
        return false;
    };
    if text.len() <= MAX_LABEL_LEN - label.len() && !text.chars().any(char::is_control) {
        label.push_str(text);
    } else {
        app.notify(LABEL_HINT);
    }
    true
}

async fn handle_provider_account_key(app: &mut App, key: KeyEvent) -> bool {
    use crate::action_handler::{
        daemon_config::require_authoritative_config,
        provider_credentials::refresh_provider_accounts,
    };
    use crate::provider_credential_rows::{AccountRow, provider_account_row_at};

    if let Some((target, label)) = &mut app.settings_state.provider_account_label_edit {
        match key.code {
            KeyCode::Esc => app.settings_state.provider_account_label_edit = None,
            KeyCode::Backspace => {
                label.pop();
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => label.clear(),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if label.len() + ch.len_utf8() <= MAX_LABEL_LEN {
                    label.push(ch);
                }
            }
            KeyCode::Enter => {
                if !valid_label(label) {
                    app.notify(LABEL_HINT);
                    return true;
                }
                let (target, label) = (target.clone(), label.clone());
                if !require_authoritative_config(app) {
                    return true;
                }
                let result = match target {
                    ProviderAccountLabelTarget::Add(provider) => {
                        app.client
                            .add_provider_account(AddProviderAccountParams {
                                provider: provider.into(),
                                label,
                            })
                            .await
                    }
                    ProviderAccountLabelTarget::Rename(account) => {
                        app.client
                            .update_provider_account(UpdateProviderAccountParams {
                                account,
                                label: Some(label),
                                ..Default::default()
                            })
                            .await
                    }
                };
                match result {
                    Ok(()) => {
                        app.settings_state.provider_account_label_edit = None;
                        refresh_provider_accounts(app).await;
                    }
                    Err(error) => app.notify(format!("Failed to save provider account: {error}")),
                }
            }
            _ => {}
        }
        return true;
    }
    if app.settings_state.section != SettingsSection::ProviderKeys
        || app.settings_state.focus != SettingsFocus::Items
        || app.settings_state.query_active
        || !key.modifiers.is_empty()
    {
        return false;
    }
    let row = provider_account_row_at(app, app.settings_state.selected_index);
    match (key.code, row) {
        (KeyCode::Enter, Some(AccountRow::Add(provider))) => {
            app.settings_state.provider_account_label_edit =
                Some((ProviderAccountLabelTarget::Add(provider), String::new()));
        }
        (KeyCode::Enter, Some(AccountRow::Account(account))) => {
            app.settings_state.provider_account_label_edit = Some((
                ProviderAccountLabelTarget::Rename(account.id),
                account.label.clone(),
            ));
        }
        (KeyCode::Char('u'), Some(AccountRow::Account(account))) => {
            let provider = match account.provider.as_str() {
                "claude" => SessionProvider::Claude,
                "codex" => SessionProvider::Codex,
                _ => return false,
            };
            let account_id = account.id;
            let is_default = account.is_default;
            if require_authoritative_config(app) {
                match app
                    .client
                    .clear_provider_usage_hold(provider, Some(account_id))
                    .await
                {
                    Ok(()) => {
                        if is_default {
                            app.provider_rate_limits.remove(&provider);
                        }
                        app.notify("Provider account usage hold cleared");
                    }
                    Err(error) => {
                        app.notify(format!("Could not clear provider usage hold: {error}"))
                    }
                }
            }
        }
        (KeyCode::Char(' '), Some(AccountRow::Account(account))) if !account.is_default => {
            let request = UpdateProviderAccountParams {
                account: account.id,
                enabled: Some(!account.enabled),
                ..Default::default()
            };
            if require_authoritative_config(app) {
                match app.client.update_provider_account(request).await {
                    Ok(()) => refresh_provider_accounts(app).await,
                    Err(error) => app.notify(format!("Failed to update provider account: {error}")),
                }
            }
        }
        _ => return false,
    }
    true
}

/// Execute an already-authorized Settings key through the legacy domain handler.
/// Registered raw keys enter through `handle_settings_key_event`; this function is
/// also the ungated executor used by `dispatch_registered_action`.
pub fn handle_settings_key(app: &mut App, key: KeyEvent) -> bool {
    // Model dropdown intercept: when the settings dropdown is open, route keys to it
    if app.settings_state.model_dropdown.open {
        use crate::widget::model_dropdown::{ModelDropdownAction, handle_model_dropdown_key};
        let standard_editing = app.standard_editing();
        let action = handle_model_dropdown_key(
            &mut app.settings_state.model_dropdown,
            &key,
            &app.settings.custom_providers,
            standard_editing,
        );
        let action = crate::overlay::dismissed_by_the_toggle_key(action, key);
        let space_closes_picker = app.settings_state.focus == SettingsFocus::Items
            && app.settings_state.section == SettingsSection::ModelRoles;
        let consumed = !matches!(action, ModelDropdownAction::Ignored)
            || !crate::overlay::passes_open_model_picker(key, space_closes_picker);
        match action {
            ModelDropdownAction::Selected(model_id) => {
                if handle_agent_actors_selection(app, model_id) {
                    app.settings_state.model_dropdown.close();
                    app.settings_state.active_dropdown_item = None;
                }
            }
            ModelDropdownAction::ProviderCycled => {
                if app.settings_state.active_dropdown_item == Some(0) {
                    // Browsing providers previews their catalogs; the default
                    // model moves only on a pick, so Esc keeps it. The global
                    // discovery result refreshes this dropdown by provider.
                    if app
                        .settings_state
                        .model_dropdown
                        .custom_provider_index
                        .is_none()
                    {
                        app.model_discovery_rx = None;
                        app.model_refresh_provider =
                            Some(app.settings_state.model_dropdown.provider);
                        app.needs_model_refresh = true;
                    }
                } else {
                    queue_agent_actor_dropdown_refresh(app);
                }
            }
            ModelDropdownAction::Dismissed => {
                app.settings_state.model_dropdown.close();
                app.settings_state.active_dropdown_item = None;
            }
            ModelDropdownAction::Consumed
            | ModelDropdownAction::Confirmed
            | ModelDropdownAction::Ignored => {}
        }
        if consumed {
            return true;
        }
    }

    // Search-query intercept: while composing a `/` query, every key feeds
    // the query line instead of the section's normal bindings (Epic M
    // design D.3). This must run before the main match below so that a
    // query character that happens to collide with a bound key (`a`, `d`,
    // `R`, Enter, ...) is never stolen by that binding.
    if app.settings_state.query_active {
        // Standard editing: a real cursor and selection in the query.
        if app.standard_editing()
            && app
                .field_edit
                .handle_key(&mut app.settings_state.query, key)
                != crate::field_edit::FieldKey::Ignored
        {
            app.mark_dirty();
            return true;
        }
        return match key.code {
            KeyCode::Char(_) if crate::overlay::is_chord_of_a_character(key) => true,
            KeyCode::Char(c) => {
                app.settings_state.query.push(c);
                true
            }
            KeyCode::Backspace => {
                app.settings_state.query.pop();
                true
            }
            KeyCode::Esc => {
                app.settings_state.query.clear();
                app.settings_state.query_active = false;
                true
            }
            KeyCode::Enter => {
                app.settings_state.query_active = false;
                if let Some((section, idx)) = find_next_search_match(
                    &app.settings_state.query,
                    app.settings_state.section,
                    app.settings_state.selected_index,
                    true,
                    &hidden_sections(app.client.socket_path()),
                ) {
                    enter_settings_section(app, section, idx);
                } else if !app.settings_state.query.is_empty() {
                    app.notify(format!(
                        "No settings match \"{}\"",
                        app.settings_state.query
                    ));
                }
                true
            }
            _ => true,
        };
    }

    if key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::CONTROL {
        close_settings(app);
        return true;
    }
    if crate::overlay::is_chord_of_a_character(key) {
        return false;
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            close_settings(app);
            true
        }

        // `Left` / `Right` cycle the category rail from either pane on every
        // setting kind, wrapping (#6008); `h` / `l` only move focus between the
        // rail and the rows, `-` / `+` and Enter are the keys that stage a value.
        KeyCode::Left => {
            cycle_category_tab(app, -1);
            true
        }
        KeyCode::Right => {
            cycle_category_tab(app, 1);
            true
        }

        KeyCode::Char('h') => {
            app.settings_state.focus = SettingsFocus::Categories;
            true
        }

        KeyCode::Char('l') if app.settings_state.focus == SettingsFocus::Categories => {
            app.settings_state.focus = SettingsFocus::Items;
            refresh_entered_settings_section(app);
            true
        }
        KeyCode::Enter if app.settings_state.focus == SettingsFocus::Categories => {
            app.settings_state.focus = SettingsFocus::Items;
            refresh_entered_settings_section(app);
            true
        }

        KeyCode::Enter | KeyCode::Char(' ') if app.settings_state.focus == SettingsFocus::Items => {
            let section = app.settings_state.section;
            let idx = app.settings_state.selected_index;
            if section == SettingsSection::ThemeColors {
                activate_theme_color_row(app);
            } else if section == SettingsSection::ApiProviders {
                handle_api_models_enter(app);
            } else if section == SettingsSection::ClaudeHooks {
                open_hook_edit_for_selected_index(app);
            } else if section == SettingsSection::ClaudeSkills {
                open_skill_preview_for_selected_index(app);
            } else if DAEMON_FEATURE_SECTIONS.contains(&section) {
                if let Some(vec_idx) = daemon_feature_vec_index(app, section, idx) {
                    let field = app
                        .daemon_features
                        .get(vec_idx)
                        .map(|entry| entry.field.clone());
                    match field.as_deref() {
                        Some("project_rolling_sync" | "project_codegraph_indexing") => {
                            crate::overlay::open_project_picker(
                                app,
                                crate::types::ProjectPickerContext::GlobalFilter,
                            )
                        }
                        // A free-text value (a path, a URL): edited in its own
                        // overlay, written when saved (#2438, #2393).
                        Some(field) if crate::overlay::daemon_text_field(field).is_some() => {
                            crate::overlay::open_daemon_text_editor(app, field);
                        }
                        // A numeric value types into the same overlay: any
                        // number the daemon accepts, not only a preset (#3468).
                        Some(field)
                            if app
                                .daemon_features
                                .get(vec_idx)
                                .is_some_and(crate::overlay::daemon_number_entry) =>
                        {
                            crate::overlay::open_daemon_text_editor(app, field);
                        }
                        // Switches and choices stage; the daemon hears of them
                        // when the operator applies (#2241).
                        _ if app
                            .daemon_features
                            .get(vec_idx)
                            .and_then(row_value_of_entry)
                            .is_some() =>
                        {
                            stage_selected_row(app, Step::Activate);
                        }
                        // Action buttons (emergency stop, cache preview and
                        // reclaim) run on the key press.
                        _ => app
                            .pending_lc_actions
                            .push(LcAction::ToggleDaemonFeature(vec_idx)),
                    }
                }
            } else if section == SettingsSection::Usage {
                if let Some(action) = stats_row_action(app, idx) {
                    app.pending_lc_actions.push(action);
                }
            } else if section == SettingsSection::Budgets {
                handle_budgets_enter(app);
            } else if section == SettingsSection::ProviderKeys {
                open_provider_credential_form_for_selected(app, false);
            } else if section == SettingsSection::McpServers {
                open_mcp_server_form_for_selected(app);
            } else if section == SettingsSection::ModelRoles {
                // All Model Roles items use the model dropdown.
                if app.settings_state.model_dropdown.open {
                    app.settings_state.model_dropdown.close();
                    app.settings_state.active_dropdown_item = None;
                } else {
                    let (provider, custom_provider_index, models, current) =
                        agent_actors_dropdown_config(app, idx);
                    app.settings_state.model_dropdown =
                        crate::types::ModelDropdownState::new(provider, models, current.as_deref());
                    app.settings_state.model_dropdown.custom_provider_index = custom_provider_index;
                    // #346: the title, prompt compiler and memory rows can turn their helper off.
                    if matches!(idx, 1..=3) {
                        app.settings_state.model_dropdown.offer_off();
                        if current.as_deref()
                            == Some(rsi_common::daemon_config_catalog::HELPER_MODEL_OFF)
                        {
                            app.settings_state.model_dropdown.selected_index = 0;
                        }
                    }
                    app.settings_state.active_dropdown_item = Some(idx);
                    if idx == 0 {
                        app.needs_model_refresh = true;
                    } else {
                        queue_agent_actor_dropdown_refresh(app);
                    }
                }
            } else if section == SettingsSection::Screen && idx == 1 {
                // Text-area background hex editor — open overlay instead of toggling.
                open_text_area_bg_editor(app);
            } else {
                stage_selected_row(app, Step::Activate);
            }
            true
        }

        // `-` / `+` step the selected row down / up. Like Enter they only stage
        // the value; `w` applies every pending row at once (#2241).
        KeyCode::Char(c @ ('-' | '+')) if app.settings_state.focus == SettingsFocus::Items => {
            let step = if c == '+' { Step::Next } else { Step::Previous };
            if !stage_selected_row(app, step) {
                app.notify("This row has no values to step");
            }
            true
        }

        KeyCode::Char('w') => {
            if pending_count(app) == 0 {
                app.notify("No pending settings changes");
            } else {
                app.pending_lc_actions.push(LcAction::ApplyPendingSettings);
            }
            true
        }

        KeyCode::Delete
            if app.settings_state.section == SettingsSection::ThemeColors
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            if let Some(role) = theme_role_for_settings_index(app.settings_state.selected_index) {
                crate::ui::theme::set_theme_role_override(role, None);
                app.notify_success(format!("{} reset to built-in", role.label()));
                app.mark_dirty();
            }
            true
        }

        // ApiModels-specific: 'a' to add new provider
        KeyCode::Char('a')
            if app.settings_state.section == SettingsSection::ApiProviders
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_provider_form(app, None);
            true
        }

        // ApiModels-specific: 'd' to delete selected provider
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::ApiProviders
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            let idx = app.settings_state.selected_index;
            if let Some(entry) = app.settings.custom_providers.get(idx) {
                // hub #3039: the daemon removes the provider and its vault
                // key; the list (and the selection clamp) follow its reply.
                app.pending_lc_actions
                    .push(LcAction::DeleteCustomProvider { id: entry.id });
            }
            true
        }

        // Hooks-specific: 'a' to add a new hook entry
        KeyCode::Char('a')
            if app.settings_state.section == SettingsSection::ClaudeHooks
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_hook_form(app, None);
            true
        }

        // Hooks-specific: 'd' to delete selected hook entry
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::ClaudeHooks
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            delete_hook_at_selected_index(app);
            true
        }

        // Session List: J / K move the selected optional navigator column
        // later / earlier in the active preset's saved order.
        KeyCode::Char(c @ ('J' | 'K'))
            if app.settings_state.section == SettingsSection::SessionList
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            let delta = if c == 'J' { 1 } else { -1 };
            let row = app.settings_state.selected_index;
            if let Some(new_row) = app.settings.move_navigator_column(row, delta) {
                app.settings_state.selected_index = new_row;
                app.invalidate_card_cache();
            }
            true
        }

        // Skills-specific: 'e' to enable/disable selected skill
        KeyCode::Char('e')
            if app.settings_state.section == SettingsSection::ClaudeSkills
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            toggle_skill_at_selected_index(app);
            true
        }

        // Skills-specific: 'd' to delete selected skill (press twice; to the trash)
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::ClaudeSkills
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            arm_or_confirm_delete_selected_skill(app);
            true
        }

        // Budgets-specific: 'a' to open a blank add-policy form
        KeyCode::Char('a')
            if app.settings_state.section == SettingsSection::Budgets
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_budget_policy_form(app, None);
            true
        }

        // Budgets-specific: 'd' to delete the selected policy (RPC round-trip;
        // pushes an LcAction rather than mutating locally — see
        // `delete_selected_budget_policy`)
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::Budgets
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            delete_selected_budget_policy(app);
            true
        }

        // Provider Keys use one fixed row per masked vault slot.
        KeyCode::Char('s')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_provider_credential_form_for_selected(app, false);
            true
        }
        KeyCode::Char('r')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_provider_credential_form_for_selected(app, true);
            true
        }
        KeyCode::Char('c')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            check_selected_provider_credential(app);
            true
        }
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            arm_or_confirm_clear_selected_credential(app);
            true
        }
        KeyCode::Char('i')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            import_provider_credentials_from_env(app);
            true
        }
        KeyCode::Char('R')
            if app.settings_state.section == SettingsSection::ProviderKeys
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            app.pending_lc_actions
                .push(LcAction::RefreshProviderCredentials);
            app.pending_lc_actions
                .push(LcAction::RefreshProviderLogin { probe: true });
            app.pending_lc_actions
                .push(LcAction::RefreshProviderContract { probe: true });
            app.pending_lc_actions
                .push(LcAction::RefreshProviderAccounts);
            true
        }

        KeyCode::Char('a')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_mcp_server_form(app, None);
            true
        }
        KeyCode::Char('t')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            toggle_selected_mcp_server(app);
            true
        }
        KeyCode::Char('v')
            if key.modifiers == KeyModifiers::NONE
                && app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            review_selected_mcp_tool_catalog(app);
            true
        }
        KeyCode::Char('s')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_mcp_secret_form_for_selected(app, false);
            true
        }
        KeyCode::Char('r')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            open_mcp_secret_form_for_selected(app, true);
            true
        }
        KeyCode::Char('d')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            clear_selected_mcp_credential(app);
            true
        }
        KeyCode::Char('R')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            app.pending_lc_actions.push(LcAction::RefreshMcpServers);
            true
        }
        KeyCode::Char('x')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            forget_selected_project_mcp_approval(app);
            true
        }
        KeyCode::Char('X')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            app.pending_lc_actions
                .push(LcAction::PruneProjectMcpApprovals);
            true
        }
        KeyCode::Char('Z')
            if app.settings_state.section == SettingsSection::McpServers
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            app.pending_lc_actions
                .push(LcAction::ResetProjectMcpApprovals);
            true
        }

        // Daemon-backed sections: R to refresh daemon-backed operator state
        KeyCode::Char('R')
            if (DAEMON_FEATURE_SECTIONS.contains(&app.settings_state.section)
                || matches!(
                    app.settings_state.section,
                    SettingsSection::Usage
                        | SettingsSection::Budgets
                        | SettingsSection::MemoryDreaming
                ))
                && app.settings_state.focus == SettingsFocus::Items =>
        {
            app.pending_lc_actions.push(LcAction::RefreshDaemonFeatures);
            app.pending_lc_actions.push(LcAction::RefreshUsageStats);
            true
        }

        // `/` opens the incremental settings search query line (Epic M design D.3).
        KeyCode::Char('/')
            if app.settings_state.focus == SettingsFocus::Items
                && !app.settings_state.query_active =>
        {
            app.settings_state.query_active = true;
            app.settings_state.query.clear();
            true
        }

        // `n`/`N`: cycle to the next/previous search match, wrapping with a notice.
        KeyCode::Char('n')
            if app.settings_state.focus == SettingsFocus::Items
                && !app.settings_state.query.is_empty() =>
        {
            match find_next_search_match(
                &app.settings_state.query,
                app.settings_state.section,
                app.settings_state.selected_index,
                false,
                &hidden_sections(app.client.socket_path()),
            ) {
                Some((section, idx)) => {
                    let wrapped = SettingsSection::ALL
                        .iter()
                        .position(|s| *s == section)
                        .unwrap_or(0)
                        < SettingsSection::ALL
                            .iter()
                            .position(|s| *s == app.settings_state.section)
                            .unwrap_or(0)
                        || (section == app.settings_state.section
                            && idx <= app.settings_state.selected_index);
                    enter_settings_section(app, section, idx);
                    if wrapped {
                        app.notify("Search wrapped to the first match");
                    }
                }
                None => app.notify(format!(
                    "No settings match \"{}\"",
                    app.settings_state.query
                )),
            }
            true
        }
        KeyCode::Char('N')
            if app.settings_state.focus == SettingsFocus::Items
                && !app.settings_state.query.is_empty() =>
        {
            match find_prev_search_match(
                &app.settings_state.query,
                app.settings_state.section,
                app.settings_state.selected_index,
                false,
                &hidden_sections(app.client.socket_path()),
            ) {
                Some((section, idx)) => {
                    let wrapped = SettingsSection::ALL
                        .iter()
                        .position(|s| *s == section)
                        .unwrap_or(0)
                        > SettingsSection::ALL
                            .iter()
                            .position(|s| *s == app.settings_state.section)
                            .unwrap_or(0)
                        || (section == app.settings_state.section
                            && idx >= app.settings_state.selected_index);
                    enter_settings_section(app, section, idx);
                    if wrapped {
                        app.notify("Search wrapped to the last match");
                    }
                }
                None => app.notify(format!(
                    "No settings match \"{}\"",
                    app.settings_state.query
                )),
            }
            true
        }

        // Section tabs of the selected category: Tab / Shift-Tab, or `]` / `[`
        // (the Issues workspace's tab keys). Works from the rail and the list.
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
            cycle_section_tab(app, -1);
            true
        }
        KeyCode::Tab | KeyCode::Char(']') => {
            cycle_section_tab(app, 1);
            true
        }
        KeyCode::BackTab | KeyCode::Char('[') => {
            cycle_section_tab(app, -1);
            true
        }

        // Panel resizing: `>` widens the focused panel, `<` narrows it, `=`
        // restores the automatic widths. Widths persist in `UserSettings`.
        KeyCode::Char('>') => {
            resize_settings_panels(app, true);
            true
        }
        KeyCode::Char('<') => {
            resize_settings_panels(app, false);
            true
        }
        KeyCode::Char('=') => {
            app.settings.settings_rail_width = None;
            app.settings.settings_info_width = None;
            true
        }

        // Consume l/Right in items panel (already in right panel)
        KeyCode::Char('l') => true,

        _ => false,
    }
}

/// Select the next (`step > 0`) or previous category of the rail, wrapping.
/// The focused pane stays focused; the category's remembered section tab and
/// row are restored and its daemon-backed data is refreshed (#6008).
fn cycle_category_tab(app: &mut App, step: isize) {
    let groups = SettingsGroup::ALL;
    let position = app.settings_state.section.group().position() as isize;
    let next = groups[(position + step).rem_euclid(groups.len() as isize) as usize];
    app.settings_state.model_dropdown.close();
    app.settings_state.active_dropdown_item = None;
    app.settings_state.provider_key_clear_confirmation = None;
    app.settings_state.skill_delete_confirmation = None;
    app.settings_state.project_mcp_approval_confirmation = None;
    app.settings_state.mcp_tool_catalog_confirmation = None;
    app.settings_state.select_group(next);
    refresh_entered_settings_section(app);
}

/// Move to the next (`step > 0`) or previous section tab of the selected
/// category, wrapping inside the category. Focus follows the selected tab,
/// its remembered row is restored, and daemon-backed data is refreshed.
fn cycle_section_tab(app: &mut App, step: isize) {
    let current = app.settings_state.section;
    let hidden = hidden_sections(app.client.socket_path());
    let tabs: Vec<SettingsSection> = current
        .group()
        .sections()
        .filter(|section| !hidden.contains(section))
        .collect();
    let Some(position) = tabs.iter().position(|section| *section == current) else {
        return;
    };
    let count = tabs.len() as isize;
    let next = tabs[(position as isize + step).rem_euclid(count) as usize];
    app.settings_state.model_dropdown.close();
    app.settings_state.active_dropdown_item = None;
    app.settings_state.provider_key_clear_confirmation = None;
    app.settings_state.skill_delete_confirmation = None;
    app.settings_state.project_mcp_approval_confirmation = None;
    app.settings_state.mcp_tool_catalog_confirmation = None;
    enter_remembered_settings_section(app, next);
}

/// Resize the focused Settings panel by one step.
///
/// With the rail focused, `grow` widens the rail. With the list focused,
/// `grow` widens the list: the info card beside it narrows, or the rail
/// narrows when the card sits below the list. Steps start from the last
/// rendered width (`SettingsState::rendered_layout`) and clamp to what the
/// pane allows, so every press moves a visible divider.
fn resize_settings_panels(app: &mut App, grow: bool) {
    use crate::ui::settings::{INFO_MIN_WIDTH, RAIL_MIN_WIDTH, RESIZE_STEP};

    let layout = app.settings_state.rendered_layout;
    if layout.rail_width == 0 {
        app.notify("Widen the Settings pane to resize its panels");
        return;
    }
    let step = i32::from(RESIZE_STEP);
    let resize = |stored: Option<u16>, rendered: u16, delta: i32, min: u16, max: u16| {
        let max = max.max(min);
        let current = i32::from(stored.unwrap_or(rendered).clamp(min, max));
        let next = (current + delta).clamp(i32::from(min), i32::from(max));
        u16::try_from(next).unwrap_or(min)
    };
    match (app.settings_state.focus, layout.info_width) {
        (SettingsFocus::Items, Some(info_width)) => {
            let delta = if grow { -step } else { step };
            app.settings.settings_info_width = Some(resize(
                app.settings.settings_info_width,
                info_width,
                delta,
                INFO_MIN_WIDTH,
                layout.info_max,
            ));
        }
        (focus, _) => {
            let widen_rail = (focus == SettingsFocus::Categories) == grow;
            let delta = if widen_rail { step } else { -step };
            app.settings.settings_rail_width = Some(resize(
                app.settings.settings_rail_width,
                layout.rail_width,
                delta,
                RAIL_MIN_WIDTH,
                layout.rail_max,
            ));
        }
    }
}

/// Navigate down within settings pane (called from App::nav_down).
///
/// The rail lists categories (`SettingsGroup`), so `j` on the rail selects
/// the next category and restores its last section tab and row.
pub fn nav_down(state: &mut SettingsState, settings: &UserSettings) {
    match state.focus {
        SettingsFocus::Categories => {
            let position = state.section.group().position();
            if let Some(next) = SettingsGroup::ALL.get(position + 1) {
                state.select_group(*next);
            }
        }
        SettingsFocus::Items => {
            let max = item_count(state.section, settings);
            if state.selected_index < max.saturating_sub(1) {
                state.selected_index += 1;
            }
        }
    }
}

/// Navigate up within settings pane (called from App::nav_up).
pub fn nav_up(state: &mut SettingsState, _settings: &UserSettings) {
    match state.focus {
        SettingsFocus::Categories => {
            let position = state.section.group().position();
            if let Some(previous) = position
                .checked_sub(1)
                .and_then(|previous| SettingsGroup::ALL.get(previous))
            {
                state.select_group(*previous);
            }
        }
        SettingsFocus::Items => {
            state.selected_index = state.selected_index.saturating_sub(1);
        }
    }
}

/// Close settings pane and restore previous pane content.
pub fn close_settings(app: &mut App) {
    let tab = &mut app.tabs[app.active_tab];
    let focused = tab.focused_pane;
    if let Some(pane) = tab.layout.find_pane_mut(focused) {
        if !matches!(pane, Pane::Settings) {
            return;
        }
        if let Some(prev) = app.pre_settings_pane.take() {
            *pane = prev;
        } else {
            *pane = Pane::SessionList {
                selected_index: 0,
                selected_session: None,
                scroll_offset: 0,
                active_zone: Default::default(),
                archive_selected_index: 0,
                jobs_selected_index: 0,
            };
        }
    }
    if app.vim_machine_pending {
        crate::event::reset_vim_command_mode(app);
        app.vim_machine_pending = false;
        app.vim_machine_prefix = None;
    }
    // Leaving the panel discards edits that were never applied.
    let discarded = pending_count(app);
    app.settings_state.remember_position();
    app.settings_state.clear_transient();
    crate::state::PersistedState::capture(app).save();
    if discarded > 0 {
        app.notify(format!(
            "Discarded {discarded} pending settings change{}",
            if discarded == 1 { "" } else { "s" }
        ));
    }
}

/// Floor row count for a daemon-features-backed section, computed against
/// the static `DaemonFeatureEntry::defaults()` list rather than live
/// `app.daemon_features` (this function has no `App` access — it backs
/// `nav_down`/`nav_up`, which only see `&UserSettings`).
fn daemon_feature_floor_count(section: SettingsSection) -> usize {
    let defaults = DaemonFeatureEntry::defaults();
    SETTINGS
        .iter()
        .filter(|spec| spec.section == section)
        .filter(|spec| {
            daemon_feature_field_for(spec.id)
                .is_some_and(|field| defaults.iter().any(|entry| entry.field == field))
        })
        .count()
}

/// Number of items in a settings section.
///
/// Static (no I/O) sections pull from `UserSettings`. Hooks / Skills are
/// I/O-backed; the renderer routes through `App::cached_*` getters that load
/// + cache lazily. The value returned here is a floor (the placeholder row)
/// for Hooks; the renderer detects the real row count from the cache and
/// re-flows on each frame via the same getter.
pub fn item_count(section: SettingsSection, settings: &UserSettings) -> usize {
    if DAEMON_FEATURE_SECTIONS.contains(&section) {
        return daemon_feature_floor_count(section);
    }
    match section {
        SettingsSection::ThemeColors => 19,
        SettingsSection::Screen => 6,
        SettingsSection::TranscriptDefaults => 3,
        SettingsSection::InputPrompts => 3,
        // Each provider is one row; always show at least 1 row (the "[+ add]" hint).
        SettingsSection::ApiProviders => settings.custom_providers.len().max(1),
        SettingsSection::SessionList => {
            crate::settings::NAVIGATOR_SETTINGS_ROW_COUNT + settings.card_fields.len()
        }
        SettingsSection::ModelRoles => crate::model_roles::ModelRole::ALL.len(),
        // Hooks/Skills are I/O-backed; resolved via `App::cached_*_count` for
        // navigation purposes (separate code path because UserSettings doesn't
        // own the data). Returning 1 here keeps `selected_index` valid until
        // the cache resolves on first render.
        SettingsSection::ClaudeHooks => 1,
        SettingsSection::ClaudeSkills => 1,
        SettingsSection::Satellites => 2,
        SettingsSection::SystemPrompt => 1,
        // Baseline row floor; live rendering/navigation expands this through
        // `model_control_stats::stats_row_count`.
        SettingsSection::Usage => 14,
        // Baseline row floor (always >= 1 via the synthetic empty-state row);
        // live rendering/navigation expands this through
        // `model_control_budgets::budget_row_count`.
        SettingsSection::Budgets => 1,
        SettingsSection::ProviderKeys => crate::provider_credential_rows::provider_key_row_count(),
        SettingsSection::McpServers => 1,
        SettingsSection::EditingMode
        | SettingsSection::ModelControl
        | SettingsSection::CloudSpend
        | SettingsSection::RetriesRecovery
        | SettingsSection::ContextRotation
        | SettingsSection::StallDetection
        | SettingsSection::MemoryDreaming
        | SettingsSection::Scheduling
        | SettingsSection::HealthAlerts
        | SettingsSection::WorkerResults
        | SettingsSection::RetiredRecursiveDag
        | SettingsSection::CodeIntelligence
        | SettingsSection::ProviderBilling
        | SettingsSection::ProviderIsolation
        | SettingsSection::WorkerIsolation
        | SettingsSection::ProviderSubagents
        | SettingsSection::ProviderSkills
        | SettingsSection::ApiRoutes
        | SettingsSection::HarnessTools
        | SettingsSection::Benchmarks
        | SettingsSection::ResourceLimits
        | SettingsSection::BuildGovernor
        | SettingsSection::MergeQueue
        | SettingsSection::SandboxStorage
        | SettingsSection::BuildCache
        | SettingsSection::AgentBuilds => {
            unreachable!("handled by DAEMON_FEATURE_SECTIONS above")
        }
    }
}

/// I/O-backed item count for the Hooks section. Forces a cache load.
pub fn hook_row_count(app: &mut App) -> usize {
    app.cached_claude_settings_rows().len().max(1)
}

/// I/O-backed item count for the Skills section. Forces a cache load.
pub fn skill_row_count(app: &mut App) -> usize {
    app.cached_user_skills().len().max(1)
}

pub fn theme_role_for_settings_index(index: usize) -> Option<crate::ui::theme_roles::ThemeRole> {
    index
        .checked_sub(1)
        .and_then(|index| crate::ui::theme_roles::ThemeRole::ALL.get(index).copied())
}

fn activate_theme_color_row(app: &mut App) {
    match app.settings_state.selected_index {
        0 => crate::overlay::open_theme_picker(app),
        1..=17 => {
            if let Some(role) = theme_role_for_settings_index(app.settings_state.selected_index) {
                crate::overlay::open_theme_role_editor(app, role);
            }
        }
        18 => {
            crate::ui::theme::clear_theme_role_overrides();
            app.notify_success("Active theme semantic overrides reset");
            app.mark_dirty();
        }
        _ => {}
    }
}

/// Handle Enter key in the ApiModels category: edit the selected provider, or open add form.
fn handle_api_models_enter(app: &mut App) {
    let idx = app.settings_state.selected_index;
    let entry = app.settings.custom_providers.get(idx).cloned();
    open_provider_form(app, entry.as_ref());
}

/// What the selected row stages when a key presses it.
enum RowTarget {
    /// A flat `app.daemon_features` entry (including the System prompt row,
    /// whose value is the daemon's `system_prompt_preset` field).
    Daemon(usize),
    /// A local TUI preference.
    Local(LocalPref),
}

fn selected_row_target(app: &App) -> Option<RowTarget> {
    let section = app.settings_state.section;
    let idx = app.settings_state.selected_index;
    let daemon_index = |field: &str| app.daemon_features.iter().position(|e| e.field == field);
    match section {
        SettingsSection::SystemPrompt => {
            if idx == 0 {
                daemon_index(SYSTEM_PROMPT_FIELD).map(RowTarget::Daemon)
            } else {
                None
            }
        }
        // Row 0 is the polling switch; row 1 is the heavy dispatch switch.
        SettingsSection::Satellites => {
            let id = match idx {
                0 => SettingId::SatellitePolling,
                1 => SettingId::HeavyDispatchOff,
                _ => return None,
            };
            let field = daemon_feature_field_for(id)?;
            daemon_index(field).map(RowTarget::Daemon)
        }
        section if DAEMON_FEATURE_SECTIONS.contains(&section) => {
            let vec_idx = daemon_feature_vec_index(app, section, idx)?;
            row_value_of_entry(app.daemon_features.get(vec_idx)?)?;
            Some(RowTarget::Daemon(vec_idx))
        }
        _ => {
            let view = app.settings_state.pending.view_settings(&app.settings);
            LocalPref::at(&view, section, idx).map(RowTarget::Local)
        }
    }
}

/// Step the selected row and stage the result (#2241). Nothing reaches the
/// daemon or the saved settings until the operator applies. Returns false when
/// the row has no value to step.
pub(crate) fn stage_selected_row(app: &mut App, step: Step) -> bool {
    match selected_row_target(app) {
        Some(RowTarget::Daemon(vec_idx)) => stage_daemon_row(app, vec_idx, step),
        Some(RowTarget::Local(pref)) => stage_local_pref(app, pref, step),
        None => false,
    }
}

/// Tell the operator a numeric row is at the end of its range.
fn notify_range_end(app: &mut App, label: &str, step: Step) {
    notify_range_end_with(app, label, step, false);
}

/// `typed`: the row also takes a typed value (a numeric daemon row), so the
/// notice names Enter: the presets end well below what the daemon accepts
/// (#7107: a cap of 250 sits above every cloud spend preset, so stepping up
/// only said "maximum" and the operator could not tell how to raise it).
fn notify_range_end_with(app: &mut App, label: &str, step: Step, typed: bool) {
    let end = if step == Step::Previous {
        "minimum"
    } else {
        "maximum"
    };
    if typed {
        app.notify(format!(
            "{label} is already at its {end} preset; press Enter to type any value"
        ));
    } else {
        app.notify(format!("{label} is already at its {end}"));
    }
}

fn stage_daemon_row(app: &mut App, vec_idx: usize, step: Step) -> bool {
    if !app.authoritative_config_ready() {
        app.notify(app.daemon_config_unavailable_reason());
        return true;
    }
    let Some(entry) = app.daemon_features.get(vec_idx) else {
        return false;
    };
    let Some(live) = row_value_of_entry(entry) else {
        return false;
    };
    let field = entry.field.clone();
    let label = entry.label.clone();
    let current = match app.settings_state.pending.daemon_staged(&field) {
        Some(staged) => live.with_staged(staged),
        None => live,
    };
    let next = current.stepped(step);
    if next == current && current.is_clamped_at(step) {
        let typed = app
            .daemon_features
            .get(vec_idx)
            .is_some_and(crate::overlay::daemon_number_entry);
        notify_range_end_with(app, &label, step, typed);
    }
    app.settings_state
        .pending
        .stage_daemon(&field, live.staged(), next.staged());
    app.mark_dirty();
    true
}

fn stage_local_pref(app: &mut App, pref: LocalPref, step: Step) -> bool {
    let current: RowValue = {
        let view = app.settings_state.pending.view_settings(&app.settings);
        pref.read(&view)
    };
    let next = current.stepped(step);
    if next == current && current.is_clamped_at(step) {
        notify_range_end(app, &pref.label(), step);
    }
    app.settings_state
        .pending
        .stage_local(pref, next.staged(), &app.settings);
    app.mark_dirty();
    true
}

/// Write the staged local preferences into the live settings and run the side
/// effects each one had when it applied immediately. Returns how many changed.
pub(crate) fn commit_pending_local(app: &mut App) -> usize {
    let changes = app.settings_state.pending.take_local_changes(&app.settings);
    if changes.is_empty() {
        return 0;
    }
    for (pref, value) in &changes {
        pref.write(&mut app.settings, *value);
    }
    for (pref, _) in &changes {
        match pref {
            // Rebuild the prompt_processor guard when the Prompt compiler
            // switch changes.
            LocalPref::PromptCompiler => {
                app.prompt_processor =
                    crate::prompt_processor::build_processor(&app.settings.prompt_processor);
            }
            // When the global "hide tool results" default changes, update all
            // existing sessions.
            LocalPref::HideToolResults => {
                let hide = app.settings.default_hide_tool_results;
                for session_state in app.sessions.values_mut() {
                    session_state.show_tool_results = !hide;
                    crate::ui::height::invalidate_heights(session_state);
                }
            }
            // Card field changes affect has_pills, so the card height cache
            // is invalid.
            LocalPref::NavigatorPreset
            | LocalPref::NavigatorColumn(_)
            | LocalPref::CardField(_) => app.invalidate_card_cache(),
            _ => {}
        }
    }
    changes.len()
}

/// If the current section is daemon-features-backed, queue a refresh action
/// so the list is populated from the daemon on every entry to the panel.
fn maybe_queue_daemon_features_refresh(app: &mut App) {
    if DAEMON_FEATURE_SECTIONS.contains(&app.settings_state.section) {
        app.pending_lc_actions.push(LcAction::RefreshDaemonFeatures);
    }
}

pub(crate) fn refresh_entered_settings_section(app: &mut App) {
    maybe_queue_daemon_features_refresh(app);
    maybe_queue_usage_stats_refresh(app);
    maybe_queue_provider_credentials_refresh(app);
    maybe_queue_mcp_servers_refresh(app);
    ensure_claude_caches_for_category(app);
    clamp_settings_selection(app);
}

fn maybe_queue_provider_credentials_refresh(app: &mut App) {
    if app.settings_state.section == SettingsSection::ProviderKeys {
        app.pending_lc_actions
            .push(LcAction::RefreshProviderCredentials);
        app.pending_lc_actions
            .push(LcAction::RefreshProviderLogin { probe: false });
        app.pending_lc_actions
            .push(LcAction::RefreshProviderContract { probe: false });
        app.pending_lc_actions
            .push(LcAction::RefreshProviderAccounts);
    }
}

fn maybe_queue_mcp_servers_refresh(app: &mut App) {
    if app.settings_state.section == SettingsSection::McpServers {
        app.pending_lc_actions.push(LcAction::RefreshMcpServers);
    }
}

fn enter_settings_section(app: &mut App, section: SettingsSection, selected_index: usize) {
    app.settings_state.select_section(section);
    app.settings_state.selected_index = selected_index;
    app.settings_state.focus = SettingsFocus::Items;
    refresh_entered_settings_section(app);
}

pub(crate) fn enter_remembered_settings_section(app: &mut App, section: SettingsSection) {
    app.settings_state.select_section(section);
    app.settings_state.focus = SettingsFocus::Items;
    refresh_entered_settings_section(app);
}

pub(crate) fn reopen_settings(app: &mut App) {
    app.settings_state.clear_transient();
    refresh_entered_settings_section(app);
}

/// Live counts are shared by navigation and restoring a saved cursor.
pub(crate) fn settings_row_count(app: &mut App) -> usize {
    match app.settings_state.section {
        SettingsSection::ClaudeHooks => hook_row_count(app),
        SettingsSection::ClaudeSkills => skill_row_count(app),
        SettingsSection::Usage => crate::model_control_stats::stats_row_count(app),
        SettingsSection::Budgets => crate::model_control_budgets::budget_row_count(app),
        SettingsSection::ProviderKeys => {
            crate::provider_credential_rows::provider_keys_live_count(app)
        }
        SettingsSection::McpServers => crate::mcp_server_rows::mcp_display_row_count(app),
        section if DAEMON_FEATURE_SECTIONS.contains(&section) => {
            daemon_feature_rows_for_section(app, section).len().max(1)
        }
        section => item_count(section, &app.settings),
    }
}

pub(crate) fn clamp_settings_selection(app: &mut App) {
    // A loading placeholder is not the final list. Preserve the remembered
    // cursor until telemetry arrives, then clamp it before rendering/acting.
    let ready = match app.settings_state.section {
        SettingsSection::Usage => {
            app.cached_usage_stats.is_some() && app.cached_model_control_status.is_some()
        }
        SettingsSection::Budgets => app.cached_model_control_status.is_some(),
        SettingsSection::ProviderKeys => app.cached_provider_accounts.is_some(),
        SettingsSection::McpServers => app.cached_mcp_servers.is_some(),
        _ => true,
    };
    if ready {
        let last = settings_row_count(app).saturating_sub(1);
        app.settings_state.selected_index = app.settings_state.selected_index.min(last);
    }
}

/// If the current section is Usage, Budgets, or daemon-features-backed,
/// queue a refresh action so usage/model-control aggregates are recomputed
/// from the daemon on every entry to the panel.
fn maybe_queue_usage_stats_refresh(app: &mut App) {
    if DAEMON_FEATURE_SECTIONS.contains(&app.settings_state.section)
        || matches!(
            app.settings_state.section,
            SettingsSection::Usage | SettingsSection::Budgets
        )
    {
        app.pending_lc_actions.push(LcAction::RefreshUsageStats);
    }
}

/// Lazy-load `~/.claude/` caches when entering a Hooks/Skills section.
/// Cheap (sub-millisecond) for files this small; safe to call repeatedly.
pub fn ensure_claude_caches_for_category(app: &mut App) {
    match app.settings_state.section {
        SettingsSection::ClaudeHooks => {
            // Populate by calling the getter (which lazy-loads).
            let _ = app.cached_claude_settings_rows();
        }
        SettingsSection::ClaudeSkills => {
            let _ = app.cached_user_skills();
        }
        _ => {}
    }
}

/// Build (provider, models, current_model) for an Agent Actors dropdown item.
fn agent_actors_dropdown_config(
    app: &App,
    idx: usize,
) -> (
    SessionProvider,
    Option<usize>,
    Vec<(String, String)>,
    Option<String>,
) {
    use crate::model_roles::{ModelRole, role_pick};
    let Some(role) = ModelRole::from_row(idx) else {
        return (SessionProvider::Claude, None, vec![], None);
    };
    let pick = role_pick(app, role);
    let models = match role {
        // Default Model: the global provider-discovered catalog (`Ctrl-M`).
        ModelRole::Default => {
            return (
                app.selected_provider,
                app.custom_provider_index,
                app.available_models.clone(),
                app.selected_model.clone(),
            );
        }
        _ => actor_models_for_provider(app, pick.provider, pick.custom_provider_index),
    };
    (
        pick.provider,
        pick.custom_provider_index,
        models,
        Some(pick.model),
    )
}

fn actor_models_for_provider(
    app: &App,
    provider: SessionProvider,
    custom_idx: Option<usize>,
) -> Vec<(String, String)> {
    if let Some(idx) = custom_idx
        && let Some(entry) = app.settings.custom_providers.get(idx)
    {
        let model_id = if entry.default_model.is_empty() {
            entry.name.clone()
        } else {
            entry.default_model.clone()
        };
        return vec![(model_id, entry.name.clone())];
    }
    if provider == SessionProvider::Local {
        app.local_models.clone()
    } else {
        crate::app::models_for_provider(provider)
    }
}

fn queue_agent_actor_dropdown_refresh(app: &mut App) {
    let item_idx = match app.settings_state.active_dropdown_item {
        Some(idx) if idx > 0 && crate::model_roles::ModelRole::from_row(idx).is_some() => idx,
        _ => return,
    };
    let provider = app.settings_state.model_dropdown.provider;
    let custom_provider_index = app.settings_state.model_dropdown.custom_provider_index;
    if custom_provider_index.is_some() {
        return;
    }
    if provider == SessionProvider::Local {
        app.needs_local_model_refresh = true;
        return;
    }
    let socket_path = app.client.socket_path().to_path_buf();
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.settings_model_discovery_rx = Some(rx);
    tokio::spawn(async move {
        let (models, notice) =
            crate::app::discover_model_rows_or_builtin(socket_path, provider).await;
        let _ = tx.send(crate::app::SettingsModelDiscoveryResult {
            item_idx,
            provider,
            custom_provider_index,
            models,
            notice,
        });
    });
}

/// Apply a model selection from the Agent Actors dropdown to the correct field.
fn handle_agent_actors_selection(app: &mut App, model_id: String) -> bool {
    if app.settings_state.active_dropdown_item == Some(5) && !app.authoritative_config_ready() {
        // This row mirrors daemon-owned state, unlike the other five local
        // Agent Actors preferences. Refuse before changing either its cached
        // value or the active dropdown so the user keeps the visible state.
        app.notify_error(app.daemon_config_unavailable_reason());
        return false;
    }
    match app.settings_state.active_dropdown_item {
        Some(0) => {
            // Default Model: the same commit as the global `Ctrl-M` picker,
            // so effort is reconciled and the change is persisted and shown.
            let provider = app.settings_state.model_dropdown.provider;
            let custom_provider_index = app.settings_state.model_dropdown.custom_provider_index;
            let models = app.settings_state.model_dropdown.models.clone();
            app.model_discovery_rx = None;
            app.set_default_model(provider, custom_provider_index, models, model_id);
        }
        Some(1) => {
            app.settings.title_model_provider = app.settings_state.model_dropdown.provider;
            app.settings.title_model_custom_provider_id = app
                .settings_state
                .model_dropdown
                .custom_provider_index
                .and_then(|idx| app.settings.custom_providers.get(idx).map(|entry| entry.id));
            app.settings.title_model_local = model_id;
            app.pending_lc_actions.push(LcAction::SyncTitleModelConfig);
        }
        Some(2) => {
            app.settings.prompt_processor.provider = app.settings_state.model_dropdown.provider;
            let custom_entry = app
                .settings_state
                .model_dropdown
                .custom_provider_index
                .and_then(|idx| app.settings.custom_providers.get(idx));
            app.settings.prompt_processor.custom_provider_id = custom_entry.map(|entry| entry.id);
            app.settings.prompt_processor.custom_base_url =
                custom_entry.map(|entry| entry.base_url.clone());
            // hub #3039: the daemon resolves the key by provider id; the
            // legacy `custom_api_key` is left exactly as loaded.
            app.settings.prompt_processor.model = model_id;
            app.prompt_processor =
                crate::prompt_processor::build_processor(&app.settings.prompt_processor);
            app.pending_lc_actions
                .push(LcAction::SyncPromptProcessorConfig);
        }
        Some(3) => {
            app.settings.memory_model_fallback_provider =
                app.settings_state.model_dropdown.provider;
            app.settings.memory_model_fallback_custom_provider_id = app
                .settings_state
                .model_dropdown
                .custom_provider_index
                .and_then(|idx| app.settings.custom_providers.get(idx).map(|entry| entry.id));
            app.settings.memory_model_fallback = model_id;
            app.pending_lc_actions.push(LcAction::SyncMemoryModelConfig);
        }
        Some(4) => {
            app.settings.dream_model_provider = app.settings_state.model_dropdown.provider;
            app.settings.dream_model_custom_provider_id = app
                .settings_state
                .model_dropdown
                .custom_provider_index
                .and_then(|idx| app.settings.custom_providers.get(idx).map(|entry| entry.id));
            app.settings.dream_model = model_id;
            app.pending_lc_actions.push(LcAction::SyncMemoryModelConfig);
        }
        Some(5) => {
            // #6557: any provider's pick, like the other rows. The model is
            // daemon-owned, so the response task keeps this dropdown and the
            // prior daemon mirror intact until the daemon accepts the whole
            // pick (model, provider and custom-provider route).
            crate::action_handler::daemon_config::sync_classifier_model_config(app, model_id);
            return false;
        }
        Some(6) => {
            let provider = app.settings_state.model_dropdown.provider;
            let custom_provider_index = app.settings_state.model_dropdown.custom_provider_index;
            crate::model_roles::set_session_summary_pick(
                app,
                provider,
                custom_provider_index,
                model_id,
            );
            app.pending_lc_actions.push(LcAction::SyncMemoryModelConfig);
        }
        _ => {}
    }
    true
}

// Test-only: the live key path applies settings through the dropdown/editor handlers, not this toggle.
#[cfg(test)]
fn toggle_setting(settings: &mut UserSettings, state: &SettingsState) {
    let idx = state.selected_index;
    match state.section {
        SettingsSection::Screen => match idx {
            0 => {
                settings.text_area_backfill_enabled = !settings.text_area_backfill_enabled;
            }
            // Index 1 (text_area_backfill_hex) opens an editor overlay — handled
            // in `handle_settings_key`, not via toggle.
            2 => {
                settings.formulation_anim_enabled = !settings.formulation_anim_enabled;
            }
            3 => {
                settings.formulation_anim_ms =
                    cycle_u64(settings.formulation_anim_ms, FORMULATION_ANIM_DURATIONS);
            }
            4 => {
                settings.activity_indicator_style = settings.activity_indicator_style.next();
            }
            5 => {
                settings.detail_column_alignment = settings.detail_column_alignment.next();
            }
            _ => {}
        },
        SettingsSection::InputPrompts => match idx {
            0 => {
                settings.submit_on_enter = !settings.submit_on_enter;
            }
            1 => {
                settings.auto_open_question_modal = !settings.auto_open_question_modal;
            }
            2 => settings.prompt_processor.enabled = !settings.prompt_processor.enabled,
            _ => {}
        },
        SettingsSection::ThemeColors => {}
        SettingsSection::TranscriptDefaults => match idx {
            0 => settings.default_show_system_events = !settings.default_show_system_events,
            1 => settings.default_show_thinking_events = !settings.default_show_thinking_events,
            2 => settings.default_hide_tool_results = !settings.default_hide_tool_results,
            _ => {}
        },
        SettingsSection::ApiProviders => {} // Handled separately via handle_api_models_enter.
        SettingsSection::SessionList => {
            if idx == 0 {
                settings.navigator_preset = settings.navigator_preset.next();
                // A preset selection is an explicit reset to its declared
                // enabled subsequence. Advanced toggles remain immediate, but
                // must not mask future preset changes.
                settings.navigator_optional_columns = None;
            } else if let Some(column) = settings.navigator_column_at_row(idx) {
                settings.toggle_navigator_optional_column(column);
            } else if let Some(entry) = settings
                .card_fields
                .get_mut(idx.saturating_sub(crate::settings::NAVIGATOR_SETTINGS_ROW_COUNT))
            {
                entry.enabled = !entry.enabled;
            }
        }
        // Daemon-features-backed sections and the daemon-owned MemoryDreaming
        // rows are staged by `stage_selected_row` and sent on apply;
        // UserSettings is not mutated for them here.
        SettingsSection::EditingMode
        | SettingsSection::ModelControl
        | SettingsSection::CloudSpend
        | SettingsSection::RetriesRecovery
        | SettingsSection::ContextRotation
        | SettingsSection::StallDetection
        | SettingsSection::Scheduling
        | SettingsSection::HealthAlerts
        | SettingsSection::WorkerResults
        | SettingsSection::RetiredRecursiveDag
        | SettingsSection::CodeIntelligence
        | SettingsSection::ProviderBilling
        | SettingsSection::ProviderIsolation
        | SettingsSection::WorkerIsolation
        | SettingsSection::ProviderSubagents
        | SettingsSection::ProviderSkills
        | SettingsSection::ApiRoutes
        | SettingsSection::HarnessTools
        | SettingsSection::Benchmarks
        | SettingsSection::ResourceLimits
        | SettingsSection::BuildGovernor
        | SettingsSection::MergeQueue
        | SettingsSection::SandboxStorage
        | SettingsSection::BuildCache
        | SettingsSection::AgentBuilds => {}
        // Model Roles items are handled via model dropdown, not toggle_setting.
        SettingsSection::ModelRoles => {}
        SettingsSection::Satellites => {}
        // Hooks/Skills mutate ~/.claude/ on disk via dedicated handlers; toggle is a no-op here.
        SettingsSection::ClaudeHooks => {}
        SettingsSection::ClaudeSkills => {}
        SettingsSection::MemoryDreaming => {}
        // RSI-026: SystemPrompt cycling is daemon-owned. The key handler stages
        // it as the daemon's `system_prompt_preset` field and sends it on
        // apply; toggle_setting itself is a no-op for this section so direct
        // in-memory mutation (which would race the daemon) is impossible.
        SettingsSection::SystemPrompt => {}
        // Usage is a read-only daemon aggregate; nothing to toggle.
        SettingsSection::Usage => {}
        // Budgets rows are add/edit/delete via dedicated 'a'/'d'/Enter
        // handlers (RPC round-trip); toggle is a no-op here.
        SettingsSection::Budgets | SettingsSection::ProviderKeys | SettingsSection::McpServers => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skills_app(names: &[&str]) -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::ClaudeSkills;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 0;
        let listing: rsi_common::input_assets::ListSkillsResponseV1 =
            serde_json::from_value(serde_json::json!({
                "skills_dir": "/home/op/.claude/skills",
                "skills": names.iter().map(|name| serde_json::json!({
                    "name": name, "enabled": true, "description": null, "has_skill_md": true
                })).collect::<Vec<_>>(),
                "truncated": false,
                "skipped_outside_root": 0
            }))
            .unwrap();
        app.set_user_skills(&listing);
        app
    }

    fn skill_deletes(app: &App) -> Vec<String> {
        app.pending_lc_actions
            .iter()
            .filter_map(|action| match action {
                LcAction::DeleteSkill { name } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn skill_delete_needs_a_second_d_within_the_window() {
        let mut app = skills_app(&["alpha", "beta"]);

        arm_or_confirm_delete_selected_skill(&mut app);
        assert_eq!(
            skill_deletes(&app),
            Vec::<String>::new(),
            "a single d deletes nothing"
        );
        assert_eq!(
            app.settings_state
                .skill_delete_confirmation
                .as_ref()
                .map(|c| c.name.as_str()),
            Some("alpha")
        );
        assert!(
            app.notifications
                .back()
                .is_some_and(|n| n.message.contains("Press d again")),
            "the hint names the second press"
        );

        arm_or_confirm_delete_selected_skill(&mut app);
        assert_eq!(
            skill_deletes(&app),
            vec!["alpha".to_string()],
            "the second d deletes"
        );
        assert!(app.settings_state.skill_delete_confirmation.is_none());
    }

    #[test]
    fn skill_delete_confirmation_times_out_and_is_per_skill() {
        let mut app = skills_app(&["alpha", "beta"]);

        // An arm older than the window does not confirm; it re-arms.
        app.settings_state.skill_delete_confirmation = Some(SkillDeleteConfirmation {
            name: "alpha".into(),
            armed_at_ms: now_ms() - CLEAR_CONFIRM_TTL_MS - 1_000,
        });
        arm_or_confirm_delete_selected_skill(&mut app);
        assert_eq!(
            skill_deletes(&app),
            Vec::<String>::new(),
            "an expired arm deletes nothing"
        );
        assert!(
            app.settings_state
                .skill_delete_confirmation
                .as_ref()
                .is_some_and(|c| c.name == "alpha" && now_ms() - c.armed_at_ms < 1_000),
            "an expired arm is replaced by a fresh one"
        );

        // An arm for another skill does not confirm this one.
        app.settings_state.selected_index = 1;
        arm_or_confirm_delete_selected_skill(&mut app);
        assert_eq!(
            skill_deletes(&app),
            Vec::<String>::new(),
            "moving rows re-arms"
        );
        assert_eq!(
            app.settings_state
                .skill_delete_confirmation
                .as_ref()
                .map(|c| c.name.as_str()),
            Some("beta")
        );
    }

    /// `e` and Enter go to the daemon (`SetSkillEnabled`, `GetSkill`).
    #[test]
    fn skill_toggle_and_preview_queue_daemon_actions() {
        let mut app = skills_app(&["alpha"]);
        toggle_skill_at_selected_index(&mut app);
        open_skill_preview_for_selected_index(&mut app);
        assert_eq!(
            app.pending_lc_actions,
            vec![
                LcAction::SetSkillEnabled {
                    name: "alpha".to_string(),
                    enabled: false,
                },
                LcAction::OpenSkillPreview {
                    name: "alpha".to_string(),
                },
            ]
        );
    }

    #[test]
    fn skill_d_key_first_press_only_arms() {
        let mut app = skills_app(&["alpha"]);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('d'))));
        assert_eq!(
            skill_deletes(&app),
            Vec::<String>::new(),
            "the d key alone deletes nothing"
        );
        assert!(app.settings_state.skill_delete_confirmation.is_some());
    }

    #[test]
    fn provider_keys_actions_target_the_selected_slot() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::ProviderKeys;
        app.settings_state.focus = SettingsFocus::Items;
        let slot = ProviderCredentialSlot::ALL[0];

        for code in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char('s')] {
            assert!(handle_settings_key(&mut app, key(code)));
            assert!(matches!(
                app.overlay,
                crate::types::OverlayState::ProviderCredentialForm {
                    slot: selected,
                    rotate: false,
                    ..
                } if selected == slot
            ));
            app.overlay = crate::types::OverlayState::None;
        }
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('r'))));
        assert!(matches!(
            app.overlay,
            crate::types::OverlayState::ProviderCredentialForm {
                slot: selected,
                rotate: true,
                ..
            } if selected == slot
        ));
        app.overlay = crate::types::OverlayState::None;

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('c'))));
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::CheckProviderCredentialSlot(slot))
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('i'))));
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::ImportProviderCredentialsFromEnv)
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('d'))));
        assert_eq!(
            app.settings_state
                .provider_key_clear_confirmation
                .map(|c| c.slot),
            Some(slot)
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('d'))));
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::ClearProviderCredentialSlot(slot))
        );
    }

    #[test]
    fn tool_catalog_confirmation_is_scoped_to_the_reviewed_server_8021() {
        use rsi_common::mcp::{McpToolApprovalTarget, ReviewMcpToolCatalogParams};

        let mut app = crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered();
        app.last_terminal_size = (100, 30);
        app.settings_state.section = SettingsSection::McpServers;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 2;
        let target = McpToolApprovalTarget::Project(
            app.cached_project_mcp_servers.as_ref().unwrap().servers[1]
                .credential
                .id
                .clone(),
        );
        let mut params = ReviewMcpToolCatalogParams {
            target,
            confirm_proposal: None,
        };
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('v'))));
        assert_eq!(
            app.pending_lc_actions.pop(),
            Some(LcAction::ReviewMcpToolCatalog {
                params: params.clone()
            })
        );

        params.confirm_proposal = Some(uuid::Uuid::new_v4());
        app.settings_state.mcp_tool_catalog_confirmation = Some((params.clone(), now_ms()));
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('v'))));
        assert_eq!(
            app.pending_lc_actions.pop(),
            Some(LcAction::ReviewMcpToolCatalog {
                params: params.clone()
            })
        );

        app.settings_state.mcp_tool_catalog_confirmation = Some((params, now_ms()));
        app.cached_mcp_servers.as_mut().unwrap().servers[0]
            .definition
            .enabled = true;
        app.settings_state.selected_index = 0;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('v'))));
        assert_eq!(
            app.pending_lc_actions.pop(),
            Some(LcAction::ReviewMcpToolCatalog {
                params: ReviewMcpToolCatalogParams {
                    target: McpToolApprovalTarget::Operator("docs".into()),
                    confirm_proposal: None,
                },
            })
        );
    }

    /// #7646: x, X and Z each queue one daemon action.
    #[test]
    fn the_approval_book_keys_queue_forget_prune_and_reset() {
        let mut app = crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered();
        app.settings_state.section = SettingsSection::McpServers;
        app.settings_state.focus = SettingsFocus::Items;
        let pending = app
            .cached_project_mcp_servers
            .clone()
            .map(|list| list.servers[0].clone())
            .unwrap_or_else(|| panic!("the fixture has discovered servers"));
        let press = |app: &mut App, code: KeyCode| assert!(handle_settings_key(app, key(code)));

        app.settings_state.selected_index = 1;
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Char('X'));
        press(&mut app, KeyCode::Char('Z'));
        assert_eq!(
            app.pending_lc_actions,
            vec![
                LcAction::ForgetProjectMcpServerApproval {
                    params: ForgetProjectMcpServerParams {
                        project_id: pending.project_id,
                        name: pending.name,
                    },
                },
                LcAction::PruneProjectMcpApprovals,
                LcAction::ResetProjectMcpApprovals,
            ]
        );

        app.pending_lc_actions.clear();
        app.settings_state.selected_index = 0;
        press(&mut app, KeyCode::Char('x'));
        assert!(app.pending_lc_actions.is_empty());
    }

    /// #7516: `t` on a discovered project MCP server approves it only on a
    /// second press for the same definition; an approved one is revoked by one
    /// press; the credential keys act only on an approved one.
    #[test]
    fn a_discovered_project_mcp_server_takes_two_presses_to_approve_and_one_to_revoke() {
        let mut app = crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered();
        app.settings_state.section = SettingsSection::McpServers;
        app.settings_state.focus = SettingsFocus::Items;
        let servers = app
            .cached_project_mcp_servers
            .clone()
            .map(|list| list.servers)
            .unwrap_or_default();
        let (pending, approved) = (servers[0].clone(), servers[1].clone());
        let press = |app: &mut App, code: KeyCode| assert!(handle_settings_key(app, key(code)));

        // Row 0 is the operator's own server: `t` still toggles it.
        app.settings_state.selected_index = 0;
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(
            app.pending_lc_actions,
            vec![LcAction::SetMcpServerEnabled {
                id: "docs".to_string(),
                enabled: true,
            }]
        );
        app.pending_lc_actions.clear();

        // The view the first press opens: the complete definition, and no
        // approval yet.
        let shows_the_definition = |app: &mut App| {
            assert!(matches!(
                &app.overlay,
                crate::types::OverlayState::SkillPreview { name, content, scroll_offset: 0 }
                    if name == "MCP server search (demo)"
                        && *content == crate::mcp_server_rows::project_definition_view(&pending)
                        && content.contains("\"/usr/bin/search\"")
                        && content.contains("\"SEARCH_TOKEN\"")
            ));
            assert!(app.pending_lc_actions.is_empty());
            app.overlay = crate::types::OverlayState::None;
        };

        // The pending row: the first press arms and opens the definition.
        app.settings_state.selected_index = 1;
        press(&mut app, KeyCode::Char('t'));
        shows_the_definition(&mut app);
        let armed = app
            .settings_state
            .project_mcp_approval_confirmation
            .clone()
            .unwrap_or_else(|| panic!("the first press arms the approval"));
        assert_eq!(armed.project_id, pending.project_id);
        assert_eq!(armed.name, "search");
        assert_eq!(armed.fingerprint, pending.fingerprint);

        // An expired confirmation, or one armed for another definition, does
        // not approve: the press opens the definition and arms again.
        app.settings_state.project_mcp_approval_confirmation =
            Some(ProjectMcpApprovalConfirmation {
                armed_at_ms: now_ms() - APPROVE_CONFIRM_TTL_MS - 1_000,
                ..armed.clone()
            });
        press(&mut app, KeyCode::Char('t'));
        shows_the_definition(&mut app);
        app.settings_state.project_mcp_approval_confirmation =
            Some(ProjectMcpApprovalConfirmation {
                fingerprint: "f".repeat(64),
                ..armed
            });
        press(&mut app, KeyCode::Char('t'));
        shows_the_definition(&mut app);

        // A definition this screen cannot draw exactly is never armed.
        let mut hidden = pending.clone();
        hidden.name = "hidden".to_string();
        hidden.definition = rsi_common::mcp_project::ProjectMcpDefinition::Stdio {
            command: "/usr/bin/search".to_string(),
            args: vec!["safe\u{202e}txt.exe".to_string()],
            env_names: Vec::new(),
            cwd: None,
        };
        hidden.fingerprint = hidden.definition.fingerprint();
        if let Some(list) = app.cached_project_mcp_servers.as_mut() {
            list.servers.push(hidden);
        }
        app.settings_state.selected_index = 3;
        press(&mut app, KeyCode::Char('t'));
        press(&mut app, KeyCode::Char('t'));
        assert!(app.pending_lc_actions.is_empty());
        assert!(matches!(app.overlay, crate::types::OverlayState::None));
        assert_eq!(app.settings_state.project_mcp_approval_confirmation, None);
        if let Some(list) = app.cached_project_mcp_servers.as_mut() {
            list.servers.pop();
        }

        // The second press on the same definition, after its view, approves
        // exactly it.
        app.settings_state.selected_index = 1;
        press(&mut app, KeyCode::Char('t'));
        shows_the_definition(&mut app);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(
            app.pending_lc_actions,
            vec![LcAction::ApproveProjectMcpServer {
                params: ApproveProjectMcpServerParams {
                    project_id: pending.project_id,
                    name: "search".to_string(),
                    fingerprint: pending.fingerprint.clone(),
                },
            }]
        );
        assert_eq!(app.settings_state.project_mcp_approval_confirmation, None);
        app.pending_lc_actions.clear();

        // A server that is not approved takes no credential.
        for code in ['s', 'r', 'd'] {
            press(&mut app, KeyCode::Char(code));
        }
        assert!(app.pending_lc_actions.is_empty());
        assert!(matches!(app.overlay, crate::types::OverlayState::None));

        // The approved row: its credential id, and one press revokes.
        app.settings_state.selected_index = 2;
        press(&mut app, KeyCode::Char('s'));
        assert!(matches!(
            &app.overlay,
            crate::types::OverlayState::McpServerSecretForm { id, rotate: false, .. }
                if *id == approved.credential.id
        ));
        app.overlay = crate::types::OverlayState::None;
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(
            app.pending_lc_actions,
            vec![
                LcAction::ClearMcpServerSecret {
                    id: approved.credential.id.clone(),
                },
                LcAction::RevokeProjectMcpServerApproval {
                    params: RevokeProjectMcpServerParams {
                        project_id: approved.project_id,
                        name: "wiki".to_string(),
                    },
                },
            ]
        );

        // Enter opens the complete definition, not the server form, and arms
        // nothing.
        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            &app.overlay,
            crate::types::OverlayState::SkillPreview { name, content, .. }
                if name == "MCP server wiki (demo)" && content.contains("\"/usr/bin/wiki\"")
        ));
        assert_eq!(app.settings_state.project_mcp_approval_confirmation, None);
        assert_eq!(settings_row_count(&mut app), 3);
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    /// Settings ▸ Model Roles ▸ Default model: Tab previews another provider
    /// and leaves the launch default alone; a pick commits it exactly like
    /// the `Ctrl-M` picker and confirms it with a toast.
    #[test]
    fn default_model_row_moves_the_default_only_on_a_pick() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.selected_provider = SessionProvider::Claude;
        app.custom_provider_index = None;
        app.selected_model = Some("claude-opus-5-5".to_string());
        app.available_models = crate::app::models_for_provider(SessionProvider::Claude);
        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 0;

        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        assert!(app.settings_state.model_dropdown.open);
        assert_eq!(app.settings_state.active_dropdown_item, Some(0));

        assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        assert_eq!(
            app.settings_state.model_dropdown.provider,
            SessionProvider::Codex
        );
        assert_eq!(app.selected_provider, SessionProvider::Claude);
        assert_eq!(app.selected_model.as_deref(), Some("claude-opus-5-5"));

        let first_codex = app.settings_state.model_dropdown.models[0].0.clone();
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        assert!(!app.settings_state.model_dropdown.open);
        assert_eq!(app.selected_provider, SessionProvider::Codex);
        assert_eq!(app.selected_model.as_deref(), Some(first_codex.as_str()));
        assert!(
            app.notifications
                .iter()
                .any(|notification| notification.message.starts_with("Default model ")),
            "the new default is confirmed"
        );
    }

    /// The providers a picker visits under Tab until it wraps, as
    /// (provider, custom provider index) slots.
    fn tab_through_providers(app: &mut App) -> Vec<(SessionProvider, Option<usize>)> {
        let dropdown = &app.settings_state.model_dropdown;
        let start = (dropdown.provider, dropdown.custom_provider_index);
        let mut seen = vec![start];
        for _ in 0..64 {
            assert!(handle_settings_key(app, key(KeyCode::Tab)));
            let dropdown = &app.settings_state.model_dropdown;
            let slot = (dropdown.provider, dropdown.custom_provider_index);
            if slot == start {
                return seen;
            }
            seen.push(slot);
        }
        panic!("the provider cycle never wrapped: {seen:?}");
    }

    /// #6552 acceptance 1 and 5: every Model Roles row opens the one shared
    /// picker, and Tab walks the same full provider list as the `Ctrl-M` /
    /// new-session picker (every offered built-in provider, Local/Ollama
    /// among them, then the custom OpenAI-compatible providers).
    #[tokio::test]
    async fn every_model_role_row_opens_the_shared_any_provider_picker() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings
            .custom_providers
            .push(crate::settings::CustomProviderEntry {
                id: uuid::Uuid::new_v4(),
                name: "Groq".to_string(),
                base_url: "https://api.groq.com/openai/v1".to_string(),
                default_model: "llama-3.3-70b-versatile".to_string(),
                api_key_set: true,
                api_key_fingerprint: None,
                disable_deferred_tool_loading: false,
            });
        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.focus = SettingsFocus::Items;

        // The `Ctrl-M` / new-session picker's cycle, from Claude.
        let mut reference =
            crate::types::ModelDropdownState::new(SessionProvider::Claude, Vec::new(), None);
        let mut expected = std::collections::BTreeSet::new();
        for _ in 0..64 {
            expected.insert((
                format!("{:?}", reference.provider),
                reference.custom_provider_index,
            ));
            crate::widget::model_dropdown::cycle_provider(
                &mut reference,
                true,
                &app.settings.custom_providers,
            );
        }
        assert!(expected.contains(&("Local".to_string(), None)));
        assert!(expected.contains(&("Local".to_string(), Some(0))));

        for role in crate::model_roles::ModelRole::ALL {
            let idx = crate::model_roles::ModelRole::ALL
                .iter()
                .position(|candidate| *candidate == role)
                .unwrap();
            app.settings_state.selected_index = idx;
            assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
            assert!(app.settings_state.model_dropdown.open, "{role:?} opens");
            assert_eq!(app.settings_state.active_dropdown_item, Some(idx));
            let visited: std::collections::BTreeSet<_> = tab_through_providers(&mut app)
                .into_iter()
                .map(|(provider, custom)| (format!("{provider:?}"), custom))
                .collect();
            assert_eq!(visited, expected, "{role:?} offers every provider");
            assert!(handle_settings_key(&mut app, key(KeyCode::Esc)));
            assert!(!app.settings_state.model_dropdown.open, "{role:?} closes");
        }
    }

    /// #6552: a pick on any provider is stored for its role, the Session
    /// summarizer row included, and synced to the daemon.
    #[tokio::test]
    async fn model_role_rows_store_a_pick_from_any_provider() {
        use crate::model_roles::{ModelRole, role_pick};
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.focus = SettingsFocus::Items;
        for role in [
            ModelRole::Title,
            ModelRole::PromptCompiler,
            // Before Memory: a pick equal to the Memory pick means "follow Memory".
            ModelRole::SessionSummary,
            ModelRole::Memory,
            ModelRole::Dream,
        ] {
            let idx = ModelRole::ALL.iter().position(|r| *r == role).unwrap();
            app.settings_state.selected_index = idx;
            assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
            for _ in 0..64 {
                let dropdown = &app.settings_state.model_dropdown;
                if dropdown.provider == SessionProvider::Codex
                    && dropdown.custom_provider_index.is_none()
                {
                    break;
                }
                assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
            }
            assert_eq!(
                app.settings_state.model_dropdown.provider,
                SessionProvider::Codex
            );
            let codex_model = app.settings_state.model_dropdown.models[0].0.clone();
            app.pending_lc_actions.clear();
            assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
            assert!(
                !app.settings_state.model_dropdown.open,
                "{role:?} pick closes"
            );
            let pick = role_pick(&app, role);
            assert_eq!(
                (pick.provider, pick.model.as_str(), pick.follows_memory),
                (SessionProvider::Codex, codex_model.as_str(), false),
                "{role:?} stores the Codex pick"
            );
            assert!(!app.pending_lc_actions.is_empty(), "{role:?} syncs");
        }
        assert_eq!(
            app.settings.session_summary_model_provider,
            SessionProvider::Codex
        );
    }

    /// #6557: the Stall classifier row picks any provider like the other
    /// rows. A Claude pick writes the model, then the provider, then clears the
    /// custom-provider route; the TUI keeps the pick only once all three are
    /// accepted.
    #[tokio::test]
    async fn stall_classifier_row_accepts_a_non_local_pick() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp_dir = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        // Picker provider switches also open short-lived discovery connections;
        // every connection is served, and only the config writes are recorded.
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let server_recorded = std::sync::Arc::clone(&recorded);
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded = std::sync::Arc::clone(&server_recorded);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value = serde_json::from_str(&line).expect("json");
                        let method = request["method"].as_str().unwrap_or_default();
                        let response = match method {
                            "UpdateDaemonConfig" => {
                                serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": null})
                            }
                            "SetCustomProviderRoute" => serde_json::json!({"jsonrpc": "2.0",
                                "id": request["id"],
                                "result": {"role": "stall_classifier_model", "id": null,
                                    "api_key_set": false}}),
                            _ => serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
                                "error": {"code": -32601, "message": "not served"}}),
                        };
                        // Record before replying so the TUI never settles first.
                        if matches!(method, "UpdateDaemonConfig" | "SetCustomProviderRoute") {
                            recorded.lock().unwrap().push(request);
                        }
                        let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                    }
                });
            }
        });

        let mut app = test_app_for_classifier_row_at(socket_path);
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.settings_state.section = SettingsSection::ModelRoles;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 5;
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        for _ in 0..64 {
            if app.settings_state.model_dropdown.provider == SessionProvider::Claude {
                break;
            }
            assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        }
        assert_eq!(
            app.settings_state.model_dropdown.provider,
            SessionProvider::Claude
        );
        let picked = app.settings_state.model_dropdown.models
            [app.settings_state.model_dropdown.selected_index]
            .0
            .clone();
        assert!(
            handle_settings_key_event(&mut app, key(KeyCode::Enter)).await,
            "the pick is handled"
        );
        assert!(app.classifier_config_pending.is_some());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            app.classifier_config_rx.recv(),
        )
        .await
        .expect("classifier result deadline")
        .expect("classifier result");
        assert!(app.apply_classifier_config_result(result));

        server.abort();
        let requests = recorded.lock().unwrap().clone();
        let calls: Vec<(String, serde_json::Value)> = requests
            .iter()
            .map(|request| {
                (
                    request["method"].as_str().unwrap().to_owned(),
                    request["params"].clone(),
                )
            })
            .collect();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0].0, "UpdateDaemonConfig");
        assert_eq!(calls[0].1["field"], "stall_classifier_model");
        assert_eq!(calls[0].1["value"], picked);
        assert_eq!(calls[1].0, "UpdateDaemonConfig");
        assert_eq!(calls[1].1["field"], "stall_classifier_model_provider");
        assert_eq!(calls[1].1["value"], "Claude");
        assert_eq!(calls[2].0, "SetCustomProviderRoute");
        assert_eq!(calls[2].1["role"], "stall_classifier_model");
        assert_eq!(
            app.settings.stall_classifier_model_provider,
            SessionProvider::Claude
        );
        let pick =
            crate::model_roles::role_pick(&app, crate::model_roles::ModelRole::StallClassifier);
        assert_eq!(
            (pick.provider, pick.model),
            (SessionProvider::Claude, picked)
        );
        assert!(!app.settings_state.model_dropdown.open);
    }

    /// Esc or `q` after browsing providers (forward, back) and filtering with
    /// `/` closes the Settings default-model picker with the launch default
    /// untouched.
    #[test]
    fn default_model_row_cancel_after_browsing_keeps_the_default() {
        for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
            let mut app = crate::app::app_test_helpers::with_session_list(0);
            app.selected_provider = SessionProvider::Claude;
            app.custom_provider_index = None;
            app.selected_model = Some("claude-opus-5-5".to_string());
            app.selected_effort = Some("max".to_string());
            app.available_models = crate::app::models_for_provider(SessionProvider::Claude);
            let models_before = app.available_models.clone();
            app.settings_state.section = SettingsSection::ModelRoles;
            app.settings_state.focus = SettingsFocus::Items;
            app.settings_state.selected_index = 0;

            assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
            assert!(app.settings_state.model_dropdown.open);
            for code in [
                KeyCode::Tab,
                KeyCode::Tab,
                KeyCode::BackTab,
                KeyCode::Char('j'),
            ] {
                handle_settings_key(&mut app, key(code));
            }
            assert_ne!(
                app.settings_state.model_dropdown.provider,
                SessionProvider::Claude,
                "the picker really browsed away from the default"
            );
            for code in [KeyCode::Char('/'), KeyCode::Char('q'), KeyCode::Esc] {
                assert!(handle_settings_key(&mut app, key(code)));
            }
            assert!(
                app.settings_state.model_dropdown.open,
                "Esc first stops filter typing"
            );
            assert_eq!(app.settings_state.model_dropdown.filter_query, "q");
            assert!(handle_settings_key(&mut app, key(cancel)));

            assert!(!app.settings_state.model_dropdown.open);
            assert_eq!(app.selected_provider, SessionProvider::Claude);
            assert_eq!(app.custom_provider_index, None);
            assert_eq!(app.selected_model.as_deref(), Some("claude-opus-5-5"));
            assert_eq!(app.selected_effort.as_deref(), Some("max"));
            assert_eq!(app.available_models, models_before);
        }
    }

    /// (c) acceptance: `settings_search_commits_and_jumps_across_sections`
    /// (Epic M design D.3). `/` opens the query line, typed characters feed
    /// it (not the section's own bindings — proven by typing `d`, which
    /// would otherwise be a no-op key but must not be swallowed by any
    /// stray binding), and `Enter` commits and jumps across sections to the
    /// first match at/after the cursor.
    #[test]
    fn settings_search_commits_and_jumps_across_sections() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::ThemeColors;
        app.settings_state.selected_index = 0;

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('/'))));
        assert!(app.settings_state.query_active);
        for ch in "dialectic".chars() {
            assert!(handle_settings_key(&mut app, key(KeyCode::Char(ch))));
        }
        assert_eq!(app.settings_state.query, "dialectic");
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));

        assert!(!app.settings_state.query_active);
        assert_eq!(app.settings_state.section, SettingsSection::MemoryDreaming);
        let specs: Vec<&SettingSpec> = SETTINGS
            .iter()
            .filter(|spec| spec.section == SettingsSection::MemoryDreaming)
            .collect();
        assert_eq!(
            specs[app.settings_state.selected_index].id,
            SettingId::DialecticEngine
        );
    }

    #[tokio::test]
    async fn settings_query_keys_bypass_unavailable_item_actions() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let focused = app.active_tab().focused_pane;
        let Some(pane) = app.active_tab_mut().layout.find_pane_mut(focused) else {
            panic!("focused pane is available");
        };
        *pane = Pane::Settings;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::Usage;
        app.settings_state.selected_index = 0;
        app.settings_state.query_active = true;

        for ch in "dialectic".chars() {
            assert!(handle_settings_key_event(&mut app, key(KeyCode::Char(ch))).await);
        }
        assert_eq!(app.settings_state.query, "dialectic");
        assert!(handle_settings_key_event(&mut app, key(KeyCode::Enter)).await);
        assert!(!app.settings_state.query_active);
        assert_eq!(app.settings_state.section, SettingsSection::MemoryDreaming);
    }

    #[test]
    fn settings_search_jumps_run_section_entry_loaders() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::ThemeColors;
        // "previews skills" is only in the Claude skills row's summary;
        // "skills" alone also names the Provider Skills tab (#2767).
        app.settings_state.query = "previews skills".to_string();
        app.settings_state.query_active = true;
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        assert_eq!(app.settings_state.section, SettingsSection::ClaudeSkills);
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshClaudeSkills),
            "skills listing requested on jump"
        );

        app.pending_lc_actions.clear();
        app.settings_state.query = "retry max backoff".to_string();
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('n'))));
        assert_eq!(app.settings_state.section, SettingsSection::RetriesRecovery);
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshDaemonFeatures)
        );
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshUsageStats)
        );

        app.pending_lc_actions.clear();
        app.settings_state.section = SettingsSection::Satellites;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('N'))));
        assert_eq!(app.settings_state.section, SettingsSection::RetriesRecovery);
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshDaemonFeatures)
        );
    }

    #[test]
    fn settings_search_highlights_expanded_dynamic_rows() {
        assert!(search_row_matches(
            SettingsSection::ClaudeSkills,
            3,
            "skill"
        ));
        assert!(search_row_matches(SettingsSection::ClaudeHooks, 3, "hook"));
        assert!(search_row_matches(
            SettingsSection::ApiProviders,
            3,
            "provider"
        ));
    }

    /// (c) acceptance: `settings_n_and_N_cycle_matches_with_wrap`. `hex`
    /// matches exactly two rows in two different sections (`Theme roles` in
    /// ThemeColors, via its role-editor detail text; `Background color` in
    /// Screen, via its keywords), with ThemeColors preceding Screen in page
    /// order. `n` cycles forward and wraps to the first match with a
    /// notice; `N` cycles backward and wraps to the last match.
    #[test]
    fn settings_n_and_n_cycle_matches_with_wrap() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::Satellites; // last section
        app.settings_state.selected_index = 1;
        app.settings_state.query = "hex".to_string();

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('n'))));
        assert_eq!(
            app.settings_state.section,
            SettingsSection::ThemeColors,
            "wraps forward to the first match"
        );
        assert_eq!(app.settings_state.selected_index, 1); // first Theme roles row
        assert!(
            app.notifications
                .back()
                .is_some_and(|n| n.message.contains("wrapped")),
            "wrap notice shown: {:?}",
            app.notifications.back()
        );

        app.notifications.clear();
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('n'))));
        assert_eq!(app.settings_state.section, SettingsSection::Screen);
        assert_eq!(app.settings_state.selected_index, 1); // Background color
        assert!(app.notifications.is_empty(), "no wrap notice mid-list");

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('N'))));
        assert_eq!(app.settings_state.section, SettingsSection::ThemeColors);
        assert_eq!(app.settings_state.selected_index, 1);

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('N'))));
        assert_eq!(
            app.settings_state.section,
            SettingsSection::Screen,
            "N wraps back to the last match"
        );
        assert!(
            app.notifications
                .back()
                .is_some_and(|n| n.message.contains("wrapped")),
            "wrap notice shown: {:?}",
            app.notifications.back()
        );
    }

    #[test]
    fn test_settings_category_all_count() {
        assert_eq!(SettingsGroup::ALL.len(), 8);
        assert_eq!(SettingsSection::ALL.len(), 40);
    }

    /// #2236: splitting a section into tabs must not hide a row from search.
    /// Searching a row's own label from that very row finds the row itself,
    /// in its own tab, and the tab strip's per-tab match count sees it.
    #[test]
    fn search_finds_every_row_in_its_own_tab() {
        for section in SettingsSection::ALL {
            for (position, spec) in SETTINGS
                .iter()
                .filter(|spec| spec.section == *section)
                .enumerate()
            {
                assert_eq!(
                    find_next_search_match(
                        spec.label,
                        *section,
                        ui_row_for_spec_position(*section, position),
                        true,
                        &[]
                    ),
                    Some((*section, ui_row_for_spec_position(*section, position))),
                    "{:?} is found in {} by its own label",
                    spec.id,
                    section.label()
                );
                assert!(
                    search_match_count_in_section(*section, spec.label) >= 1,
                    "{} counts {:?} among its matches",
                    section.label(),
                    spec.id
                );
            }
        }
    }

    /// #2236: a search finds rows in the split tabs, and the tab name itself
    /// is a search term (every row of "Build Governor" answers to it).
    #[test]
    fn search_jumps_across_the_split_tabs() {
        for (query, expected) in [
            ("lander slots", SettingsSection::BuildGovernor),
            ("deploy restarts per hour", SettingsSection::MergeQueue),
            ("worker cpu quota", SettingsSection::ResourceLimits),
            ("cloud spend daily cap", SettingsSection::CloudSpend),
            ("cache reclaim ttl", SettingsSection::BuildCache),
            ("sccache cap", SettingsSection::AgentBuilds),
            ("harness search call cap", SettingsSection::HarnessTools),
            ("benchmark docker hosts", SettingsSection::Benchmarks),
            ("benchmark laptop host", SettingsSection::Benchmarks),
            ("durable topology executor", SettingsSection::Scheduling),
            (
                "schema-validated topology handoffs",
                SettingsSection::WorkerResults,
            ),
            ("rotation threshold codex", SettingsSection::ContextRotation),
            ("openrouter engine", SettingsSection::ApiRoutes),
        ] {
            assert!(
                search_candidates(query, &[])
                    .iter()
                    .any(|(_, _, section)| *section == expected),
                "{query} is found in {}",
                expected.label()
            );
        }
        for section in [
            SettingsSection::ResourceLimits,
            SettingsSection::BuildGovernor,
            SettingsSection::MergeQueue,
            SettingsSection::BuildCache,
            SettingsSection::AgentBuilds,
        ] {
            let rows = SETTINGS
                .iter()
                .filter(|spec| spec.section == section)
                .count();
            assert_eq!(
                search_match_count_in_section(section, section.label()),
                rows,
                "every row of {} answers to the tab name",
                section.label()
            );
        }
    }

    /// #2236: `]` walks every tab of every category in page order and wraps,
    /// so each tab of the split sections is reachable from the keyboard.
    #[test]
    fn brackets_visit_every_tab_of_every_category_in_order() {
        for group in SettingsGroup::ALL {
            let sections: Vec<SettingsSection> = group.sections().collect();
            let mut app = crate::app::app_test_helpers::with_session_list(0);
            app.settings_state.focus = SettingsFocus::Items;
            app.settings_state.section = sections[0];
            for expected in sections.iter().skip(1).chain(sections.iter().take(1)) {
                assert!(handle_settings_key(&mut app, key(KeyCode::Char(']'))));
                assert_eq!(app.settings_state.section, *expected, "{group:?}");
            }
            for expected in sections.iter().rev() {
                assert!(handle_settings_key(&mut app, key(KeyCode::Char('['))));
                assert_eq!(app.settings_state.section, *expected, "{group:?} backwards");
            }
        }
    }

    #[test]
    fn test_item_count_per_category() {
        let settings = UserSettings::default();
        assert_eq!(item_count(SettingsSection::ThemeColors, &settings), 19);
        assert_eq!(item_count(SettingsSection::Screen, &settings), 6);
        assert_eq!(
            item_count(SettingsSection::TranscriptDefaults, &settings),
            3
        );
        assert_eq!(
            item_count(SettingsSection::RetriesRecovery, &settings),
            daemon_feature_floor_count(SettingsSection::RetriesRecovery)
        );
        assert_eq!(item_count(SettingsSection::Usage, &settings), 14);
        assert_eq!(item_count(SettingsSection::Budgets, &settings), 1);
    }

    /// The rail lists categories: `j` / `k` step between them and open each
    /// on its first section tab, clamped at both ends.
    #[test]
    fn test_nav_down_categories() {
        let settings = UserSettings::default();
        let mut state = SettingsState::default();
        assert_eq!(state.section, SettingsSection::ThemeColors);
        for expected in [
            SettingsSection::SessionList,
            SettingsSection::ModelRoles,
            SettingsSection::Budgets,
            SettingsSection::RetriesRecovery,
            SettingsSection::ProviderIsolation,
            SettingsSection::ResourceLimits,
            SettingsSection::Satellites,
        ] {
            state.selected_index = 3;
            nav_down(&mut state, &settings);
            assert_eq!(state.section, expected);
            assert_eq!(
                state.selected_index, 0,
                "a new category starts at its first row"
            );
        }
        nav_down(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::Satellites);
    }

    #[test]
    fn test_nav_up_categories() {
        let settings = UserSettings::default();
        let mut state = SettingsState {
            section: SettingsSection::StallDetection,
            ..Default::default()
        };
        nav_up(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::Budgets);
        let mut state = SettingsState {
            section: SettingsSection::TranscriptDefaults,
            ..Default::default()
        };
        nav_up(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::ThemeColors);
        nav_up(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::ThemeColors); // clamped at first
    }

    /// `Tab` / `Shift-Tab` and `]` / `[` switch the selected category's
    /// section tabs, wrapping inside the category, from the list or the rail.
    #[test]
    fn tab_keys_cycle_sections_within_the_category() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::StallDetection;
        app.settings_state.selected_index = 3;

        assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        assert_eq!(app.settings_state.section, SettingsSection::MemoryDreaming);
        assert_eq!(app.settings_state.selected_index, 0);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshDaemonFeatures),
            "entering a daemon-backed tab refreshes it"
        );

        assert!(handle_settings_key(&mut app, key(KeyCode::BackTab)));
        assert_eq!(app.settings_state.section, SettingsSection::StallDetection);
        assert_eq!(app.settings_state.selected_index, 3);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('['))));
        assert_eq!(app.settings_state.section, SettingsSection::ContextRotation);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('['))));
        assert_eq!(app.settings_state.section, SettingsSection::RetriesRecovery);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('['))));
        assert_eq!(
            app.settings_state.section,
            SettingsSection::CodeIntelligence,
            "wraps backward inside the category"
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Char(']'))));
        assert_eq!(
            app.settings_state.section,
            SettingsSection::RetriesRecovery,
            "wraps forward inside the category"
        );

        app.settings_state.focus = SettingsFocus::Categories;
        app.settings_state.section = SettingsSection::ThemeColors;
        assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        assert_eq!(app.settings_state.section, SettingsSection::Screen);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
    }

    /// The first daemon row of any section whose entry satisfies `want`.
    fn daemon_row_where(
        app: &App,
        want: impl Fn(&DaemonFeatureEntry) -> bool,
    ) -> (SettingsSection, usize, String) {
        for section in DAEMON_FEATURE_SECTIONS {
            for idx in 0..64 {
                let Some(vec_idx) = daemon_feature_vec_index(app, *section, idx) else {
                    break;
                };
                let entry = &app.daemon_features[vec_idx];
                if want(entry) {
                    return (*section, idx, entry.field.clone());
                }
            }
        }
        panic!("no daemon row matches");
    }

    fn settings_app_on_row(section: SettingsSection, idx: usize) -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.daemon_features = DaemonFeatureEntry::defaults();
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.select_section(section);
        app.settings_state.selected_index = idx;
        app
    }

    /// #6008, Z3: on a numeric (range) row `h` / `l` only move focus, `-` / `+`
    /// step the value, and `Left` / `Right` cycle the category rail without
    /// touching the value.
    #[test]
    fn arrows_cycle_categories_and_plus_steps_a_numeric_row_while_h_and_l_never_do() {
        let probe = crate::app::app_test_helpers::with_session_list(0);
        let mut probe = probe;
        probe.daemon_features = DaemonFeatureEntry::defaults();
        let (section, idx, field) = daemon_row_where(&probe, crate::overlay::daemon_number_entry);
        let mut app = settings_app_on_row(section, idx);
        let group = section.group();
        let groups = SettingsGroup::ALL;
        let position = group.position();

        assert!(handle_settings_key(&mut app, key(KeyCode::Right)));
        assert_eq!(
            app.settings_state.section.group(),
            groups[(position + 1) % groups.len()]
        );
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        assert!(app.settings_state.pending.daemon_staged(&field).is_none());

        assert!(handle_settings_key(&mut app, key(KeyCode::Left)));
        assert_eq!(app.settings_state.section, section, "the tab is restored");
        assert_eq!(app.settings_state.selected_index, idx);
        assert!(
            app.settings_state.pending.daemon_staged(&field).is_none(),
            "arrows never change the value"
        );

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('l'))));
        assert_eq!(app.settings_state.section, section);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        assert!(
            app.settings_state.pending.daemon_staged(&field).is_none(),
            "l never steps a value"
        );

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('h'))));
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);
        assert!(
            app.settings_state.pending.daemon_staged(&field).is_none(),
            "h returns to the rail and never steps a value"
        );

        app.settings_state.focus = SettingsFocus::Items;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('+'))));
        assert!(
            app.settings_state.pending.daemon_staged(&field).is_some(),
            "+ raises the range value and marks it pending"
        );
    }

    /// #6008: the arrows also cycle from the category rail and wrap at both
    /// ends of the rail.
    #[test]
    fn arrows_wrap_around_the_category_rail_from_either_pane() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Categories;
        let first = SettingsGroup::ALL[0];
        let last = *SettingsGroup::ALL.last().unwrap();
        app.settings_state.select_group(first);

        assert!(handle_settings_key(&mut app, key(KeyCode::Left)));
        assert_eq!(app.settings_state.section.group(), last);
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);

        assert!(handle_settings_key(&mut app, key(KeyCode::Right)));
        assert_eq!(app.settings_state.section.group(), first);
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);

        app.settings_state.focus = SettingsFocus::Items;
        assert!(handle_settings_key(&mut app, key(KeyCode::Right)));
        assert_eq!(app.settings_state.section.group(), SettingsGroup::ALL[1]);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
    }

    /// #6008: on a boolean row `Left` / `Right` switch the category and `h`
    /// keeps returning focus to the rail; no arrow flips the switch.
    #[test]
    fn arrows_cycle_categories_on_a_boolean_row_and_h_keeps_returning_to_the_rail() {
        let probe = crate::app::app_test_helpers::with_session_list(0);
        let mut probe = probe;
        probe.daemon_features = DaemonFeatureEntry::defaults();
        let (section, idx, field) = daemon_row_where(&probe, |entry| {
            matches!(entry.value, DaemonFeatureValue::Bool(_))
        });
        let mut app = settings_app_on_row(section, idx);
        let position = section.group().position();

        assert!(handle_settings_key(&mut app, key(KeyCode::Right)));
        assert_eq!(
            app.settings_state.section.group(),
            SettingsGroup::ALL[(position + 1) % SettingsGroup::ALL.len()]
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Left)));
        assert_eq!(app.settings_state.section, section);
        assert!(app.settings_state.pending.daemon_staged(&field).is_none());

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('h'))));
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);
        assert_eq!(app.settings_state.section, section);
        assert!(app.settings_state.pending.daemon_staged(&field).is_none());
    }

    /// #6008: while a `/` query line is being edited the arrow keys belong to
    /// the editor, not to the category rail.
    #[test]
    fn arrows_do_not_switch_categories_while_the_query_is_being_edited() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state
            .select_section(SettingsSection::StallDetection);
        app.settings_state.query_active = true;
        app.settings_state.query = "stall".to_string();

        assert!(handle_settings_key(&mut app, key(KeyCode::Left)));
        assert!(handle_settings_key(&mut app, key(KeyCode::Right)));
        assert_eq!(app.settings_state.section, SettingsSection::StallDetection);
        assert!(app.settings_state.query_active);
        assert_eq!(app.settings_state.query, "stall");
    }

    /// #6008: the registry route delivers the arrows too (they are registered
    /// actions, not only raw handler keys).
    #[tokio::test]
    async fn registered_arrow_keys_cycle_categories_on_a_numeric_row() {
        let probe = crate::app::app_test_helpers::with_session_list(0);
        let mut probe = probe;
        probe.daemon_features = DaemonFeatureEntry::defaults();
        let (section, idx, field) = daemon_row_where(&probe, crate::overlay::daemon_number_entry);
        let mut app = settings_app_on_row(section, idx);
        let focused = app.active_tab().focused_pane;
        *app.active_tab_mut()
            .layout
            .find_pane_mut(focused)
            .expect("focused pane") = crate::types::Pane::Settings;

        assert!(handle_settings_key_event(&mut app, key(KeyCode::Right)).await);
        assert_ne!(app.settings_state.section.group(), section.group());
        assert!(handle_settings_key_event(&mut app, key(KeyCode::Left)).await);
        assert_eq!(app.settings_state.section, section);
        assert!(app.settings_state.pending.daemon_staged(&field).is_none());
    }

    /// `>` widens the focused panel and `<` narrows it, stepping from the
    /// rendered width and clamping to what the pane allows; `=` restores the
    /// automatic widths.
    #[test]
    fn resize_keys_step_the_focused_panel_and_equals_resets() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings = UserSettings::default();
        app.settings_state.rendered_layout = crate::types::SettingsRenderedLayout {
            rail_width: 30,
            rail_max: 44,
            info_width: Some(63),
            info_max: 90,
        };

        app.settings_state.focus = SettingsFocus::Categories;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(app.settings.settings_rail_width, Some(32));
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(app.settings.settings_rail_width, Some(34));
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('<'))));
        assert_eq!(app.settings.settings_rail_width, Some(32));

        app.settings_state.focus = SettingsFocus::Items;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(
            app.settings.settings_info_width,
            Some(61),
            "widening the list narrows the info card beside it"
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('<'))));
        assert_eq!(app.settings.settings_info_width, Some(63));

        app.settings_state.rendered_layout.info_width = None;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(
            app.settings.settings_rail_width,
            Some(30),
            "without a side card the list widens into the rail"
        );

        app.settings_state.focus = SettingsFocus::Categories;
        app.settings.settings_rail_width = Some(44);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(
            app.settings.settings_rail_width,
            Some(44),
            "clamped to the widest rail the pane allows"
        );

        assert!(handle_settings_key(&mut app, key(KeyCode::Char('='))));
        assert_eq!(app.settings.settings_rail_width, None);
        assert_eq!(app.settings.settings_info_width, None);
    }

    #[test]
    fn resize_keys_explain_when_the_pane_is_too_narrow() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings = UserSettings::default();
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.rendered_layout = crate::types::SettingsRenderedLayout::default();
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('>'))));
        assert_eq!(app.settings.settings_rail_width, None);
        assert_eq!(app.settings.settings_info_width, None);
        assert!(
            app.notifications
                .back()
                .is_some_and(|n| n.message.contains("Widen the Settings pane")),
            "{:?}",
            app.notifications.back()
        );
    }

    #[test]
    fn test_nav_down_items() {
        let settings = UserSettings::default();
        let mut state = SettingsState {
            focus: SettingsFocus::Items,
            selected_index: 0,
            section: SettingsSection::ThemeColors,
            ..Default::default()
        };
        for expected in 1..=18 {
            nav_down(&mut state, &settings);
            assert_eq!(state.selected_index, expected);
        }
        nav_down(&mut state, &settings);
        assert_eq!(state.selected_index, 18); // clamped at max (19 rows)
    }

    #[test]
    fn test_toggle_auto_open_question_modal() {
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::InputPrompts,
            selected_index: 1,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        assert!(!settings.auto_open_question_modal);
        toggle_setting(&mut settings, &state);
        assert!(settings.auto_open_question_modal);
        toggle_setting(&mut settings, &state);
        assert!(!settings.auto_open_question_modal);
    }

    #[test]
    fn formulation_animation_defaults_off_and_toggles() {
        let mut settings = UserSettings::default();
        assert!(!settings.formulation_anim_enabled, "animation ships off");
        let state = SettingsState {
            section: SettingsSection::Screen,
            selected_index: 2,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        assert!(settings.formulation_anim_enabled);
        toggle_setting(&mut settings, &state);
        assert!(!settings.formulation_anim_enabled);
    }

    #[test]
    fn formulation_speed_cycles_presets() {
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::Screen,
            selected_index: 3,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        let before = settings.formulation_anim_ms;
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.formulation_anim_ms,
            cycle_u64(before, FORMULATION_ANIM_DURATIONS)
        );
    }

    #[test]
    fn formulation_enabled_absent_in_saved_settings_means_off() {
        let settings: UserSettings = serde_json::from_str("{}").expect("empty settings parse");
        assert!(!settings.formulation_anim_enabled);
    }

    #[test]
    fn test_cycle_activity_indicator_style() {
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::Screen,
            selected_index: 4,
            focus: SettingsFocus::Items,
            ..Default::default()
        };

        assert_eq!(
            settings.activity_indicator_style,
            crate::settings::ActivityIndicatorStyle::Semantic
        );
        for style in [
            crate::settings::ActivityIndicatorStyle::RainbowClassic,
            crate::settings::ActivityIndicatorStyle::RainbowCompact,
            crate::settings::ActivityIndicatorStyle::RainbowClassicCompact,
            crate::settings::ActivityIndicatorStyle::SonicSpeedUp,
            crate::settings::ActivityIndicatorStyle::RainbowStarlight,
        ] {
            toggle_setting(&mut settings, &state);
            assert_eq!(settings.activity_indicator_style, style);
        }
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.activity_indicator_style,
            crate::settings::ActivityIndicatorStyle::Semantic
        );
    }

    #[test]
    fn test_cycle_detail_column_alignment() {
        use crate::settings::DetailColumnAlignment;
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::Screen,
            selected_index: 5,
            focus: SettingsFocus::Items,
            ..Default::default()
        };

        assert_eq!(
            settings.detail_column_alignment,
            DetailColumnAlignment::Center
        );
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.detail_column_alignment,
            DetailColumnAlignment::Dynamic
        );
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.detail_column_alignment,
            DetailColumnAlignment::Left
        );
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.detail_column_alignment,
            DetailColumnAlignment::Center
        );
    }

    #[test]
    fn test_item_count_card_fields() {
        let settings = UserSettings::default();
        assert_eq!(
            item_count(SettingsSection::SessionList, &settings),
            crate::settings::NAVIGATOR_SETTINGS_ROW_COUNT + settings.card_fields.len()
        );
        assert_eq!(
            settings.card_fields.len(),
            crate::types::CardField::ALL.len()
        );
    }

    #[test]
    fn test_toggle_card_field() {
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::SessionList,
            selected_index: crate::settings::NAVIGATOR_SETTINGS_ROW_COUNT, // Cost
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        assert!(settings.card_fields[0].enabled);
        toggle_setting(&mut settings, &state);
        assert!(!settings.card_fields[0].enabled);
        toggle_setting(&mut settings, &state);
        assert!(settings.card_fields[0].enabled);
    }

    #[test]
    fn shift_j_and_k_move_the_selected_navigator_column_within_the_active_preset() {
        use crate::types::{NavigatorOptionalColumn as O, NavigatorPreset as P};
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::SessionList;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings.navigator_preset = P::Dense;
        app.settings_state.selected_index = 3; // Cost
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('K'))));
        assert_eq!(app.settings_state.selected_index, 2);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('K'))));
        assert_eq!(app.settings_state.selected_index, 1);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('K'))));
        assert_eq!(app.settings_state.selected_index, 1, "top edge stays");
        assert_eq!(app.settings.navigator_column_at_row(1), Some(O::Cost));
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('J'))));
        assert_eq!(app.settings_state.selected_index, 2);
        assert_eq!(
            app.settings.navigator_column_order_for(P::Dense)[..3],
            [O::Age, O::Cost, O::ModelEffort]
        );
        // Another preset keeps the default order.
        assert_eq!(
            app.settings.navigator_column_order_for(P::Cost),
            crate::ui::navigator_layout::OPTIONAL_ORDER.to_vec()
        );
        // The preset row is not a column: J does nothing there.
        app.settings_state.selected_index = 0;
        assert!(handle_settings_key(&mut app, key(KeyCode::Char('J'))));
        assert_eq!(app.settings_state.selected_index, 0);
    }

    #[test]
    fn navigator_advanced_toggle_changes_only_selected_optional_column_immediately() {
        let mut settings = UserSettings::default();
        let state = SettingsState {
            section: SettingsSection::SessionList,
            selected_index: 3, // Cost after preset, age, model/effort.
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        let enabled = settings.navigator_optional_columns.as_ref().unwrap();
        assert!(enabled.contains(&crate::types::NavigatorOptionalColumn::Cost));
        assert!(enabled.contains(&crate::types::NavigatorOptionalColumn::Age));
        assert!(enabled.contains(&crate::types::NavigatorOptionalColumn::ModelEffort));
        assert!(!enabled.contains(&crate::types::NavigatorOptionalColumn::Work));
    }

    #[test]
    fn t37_preset_cycle_clears_advanced_override_and_changes_effective_columns() {
        let mut settings = UserSettings::default();
        settings.toggle_navigator_optional_column(crate::types::NavigatorOptionalColumn::Cost);
        assert!(settings.navigator_optional_columns.is_some());
        let state = SettingsState {
            section: SettingsSection::SessionList,
            selected_index: 0,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        assert_eq!(
            settings.navigator_preset,
            crate::types::NavigatorPreset::Operations
        );
        assert!(settings.navigator_optional_columns.is_none());
        assert_eq!(
            crate::ui::navigator_layout::preset_columns(settings.navigator_preset),
            vec![
                crate::types::NavigatorOptionalColumn::Age,
                crate::types::NavigatorOptionalColumn::ModelEffort,
                crate::types::NavigatorOptionalColumn::Work,
                crate::types::NavigatorOptionalColumn::Project,
            ]
        );
    }

    #[test]
    fn test_toggle_system_prompt_preset_is_noop_in_direct_helper() {
        // RSI-026: SystemPrompt cycling is daemon-owned. `toggle_setting`
        // itself is a no-op for the SystemPrompt section — the
        // key handler stages the daemon field instead and sends it on apply
        // (#2241). Confirm the in-memory
        // mutation path is dead so unit-level callers can't race the daemon.
        use crate::settings::SystemPromptPreset;
        let mut settings = UserSettings::default();
        assert_eq!(settings.system_prompt_preset, SystemPromptPreset::Default);
        let state = SettingsState {
            section: SettingsSection::SystemPrompt,
            selected_index: 0,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        // The cache must NOT advance — daemon owns the value.
        assert_eq!(settings.system_prompt_preset, SystemPromptPreset::Default);
        toggle_setting(&mut settings, &state);
        assert_eq!(settings.system_prompt_preset, SystemPromptPreset::Default);
    }

    #[test]
    fn test_item_count_tui_configuration() {
        let settings = UserSettings::default();
        assert_eq!(item_count(SettingsSection::InputPrompts, &settings), 3);
    }

    #[test]
    fn test_toggle_prompt_processor_enabled() {
        let mut settings = UserSettings::default();
        assert!(settings.prompt_processor.enabled);
        let state = SettingsState {
            section: SettingsSection::InputPrompts,
            selected_index: 2,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        assert!(!settings.prompt_processor.enabled);
        toggle_setting(&mut settings, &state);
        assert!(settings.prompt_processor.enabled);
    }

    #[test]
    fn test_item_count_agent_actors() {
        let settings = UserSettings::default();
        // #6552: the Session summarizer row is the seventh role.
        assert_eq!(item_count(SettingsSection::ModelRoles, &settings), 7);
    }

    #[test]
    fn test_agent_actors_toggle_setting_is_noop() {
        // Model Roles items are handled via dropdown, not toggle_setting.
        let mut settings = UserSettings::default();
        let original_title = settings.title_model_local.clone();
        let state = SettingsState {
            section: SettingsSection::ModelRoles,
            selected_index: 1,
            focus: SettingsFocus::Items,
            ..Default::default()
        };
        toggle_setting(&mut settings, &state);
        assert_eq!(settings.title_model_local, original_title);
    }

    #[test]
    fn test_item_count_memory_configuration() {
        let settings = UserSettings::default();
        assert_eq!(item_count(SettingsSection::MemoryDreaming, &settings), 6);
    }

    #[test]
    fn memory_rows_write_daemon_fields_only() {
        let specs: Vec<_> = SETTINGS
            .iter()
            .filter(|spec| spec.section == SettingsSection::MemoryDreaming)
            .collect();
        assert_eq!(specs.len(), 6);
        for spec in specs {
            assert!(matches!(spec.owner, SettingOwner::Daemon(_)));
        }
        let app = crate::app::app_test_helpers::with_session_list(0);
        for (idx, spec) in SETTINGS
            .iter()
            .filter(|spec| spec.section == SettingsSection::MemoryDreaming)
            .enumerate()
        {
            if let SettingOwner::Daemon(field) = spec.owner {
                let Some(vec_idx) =
                    daemon_feature_vec_index(&app, SettingsSection::MemoryDreaming, idx)
                else {
                    panic!("daemon row {field} has a feature index");
                };
                assert_eq!(app.daemon_features[vec_idx].field, field);
            }
        }
    }

    #[test]
    fn test_cycle_u64_wraps() {
        assert_eq!(cycle_u64(500, &OBSERVATION_THRESHOLDS), 10); // last -> first
        assert_eq!(cycle_u64(999, &OBSERVATION_THRESHOLDS), 10); // not-in-list -> first
    }

    #[test]
    fn test_user_settings_serde_defaults() {
        // Old state.json without memory fields (or since-removed fields, e.g.
        // `show_audio_waveform`, S-001) should deserialize with defaults.
        let json = r#"{"show_audio_waveform":false}"#;
        let restored: UserSettings = serde_json::from_str(json).unwrap();
        assert!(!restored.memory_owner_migrated);
        assert_eq!(restored.memory_model_local, "off");
        // #6598: no saved Memory pick: the role starts unset and adopts the
        // daemon's resolved default.
        assert!(restored.memory_model_fallback.is_empty());
        assert_eq!(restored.dream_model, "claude-sonnet-5");
        assert!(restored.memory_enabled);
        assert!(!restored.dream_enabled);
        assert_eq!(restored.observation_threshold, 50);
        assert_eq!(restored.dream_cooldown_secs, 28800);
    }

    /// (c) acceptance: `legacy_state_json_with_removed_fields_loads`. Every
    /// field E.1 marks "remove" for slice (c) — S-001 `show_audio_waveform`,
    /// S-002 `audio_viz_mode`, S-027 `prompt_processor.auto_compile`, S-028
    /// `prompt_processor.temperature` — is absent from `UserSettings` /
    /// `PromptProcessorConfig` today; a `state.json` that still carries them
    /// (an old build's output) must load without error, ignoring them.
    #[test]
    fn legacy_state_json_with_removed_fields_loads() {
        let json = r#"{
            "show_audio_waveform": true,
            "audio_viz_mode": "Waveform",
            "prompt_processor": {
                "enabled": true,
                "model": "gemma4:e4b",
                "auto_compile": true,
                "temperature": 0.42
            }
        }"#;
        let restored: UserSettings =
            serde_json::from_str(json).expect("legacy fields are ignored, not rejected");
        assert!(restored.prompt_processor.enabled);
        assert_eq!(restored.prompt_processor.model, "gemma4:e4b");
    }

    #[test]
    fn test_stats_enter_queues_cancel_action_for_running_row() {
        use crate::client::DaemonClient;
        use crossterm::event::{KeyCode, KeyEvent};
        use rsi_common::model_control::{
            AdmissionStatus, BudgetScopeKind, InvocationForeground, InvocationOwner,
            ModelBudgetHeadroom, ModelControlMode, ModelControlStatusReport, ModelInvocationKind,
            ModelInvocationPurpose, ModelInvocationRecord, ModelInvocationStatus,
            ModelInvocationUsage, ModelInvocationView, ModelTier, ModelUsageConfidence, PaidRisk,
        };
        use std::path::PathBuf;

        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        let mut app = App::new(DaemonClient::new(PathBuf::from(
            "/tmp/test-settings-stats.sock",
        )));
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.section = SettingsSection::Usage;
        app.cached_model_control_status = Some(ModelControlStatusReport {
            mode: ModelControlMode::Normal,
            mode_updated_at: Some("2026-07-15T00:00:00Z".to_string()),
            restart_required_fields: Vec::new(),
            circuit_state: "closed".to_string(),
            circuit_reason: "budget-governed".to_string(),
            circuits: Vec::new(),
            policies: Vec::new(),
            active_invocations: vec![ModelInvocationView {
                record: ModelInvocationRecord {
                    id: uuid::Uuid::from_u128(9),
                    purpose: ModelInvocationPurpose::SessionLaunchFresh,
                    kind: ModelInvocationKind::SessionLifecycle,
                    foreground: InvocationForeground::Foreground,
                    paid_risk: PaidRisk::PaidCapable,
                    status: ModelInvocationStatus::Running,
                    provider: Some("Claude".to_string()),
                    model: Some("claude-sonnet-5".to_string()),
                    backend: Some("Claude".to_string()),
                    model_tier: Some(ModelTier::Premium),
                    effort: Some("medium".to_string()),
                    trigger: "launch_session".to_string(),
                    owner: InvocationOwner {
                        session_id: Some(uuid::Uuid::from_u128(1)),
                        ..Default::default()
                    },
                    owner_scopes: Vec::new(),
                    dedup_key: None,
                    request_fingerprint: None,
                    parent_invocation_id: None,
                    retry_of_invocation_id: None,
                    raw_admission_status: "admitted".to_string(),
                    raw_status: "running".to_string(),
                    admission_status: AdmissionStatus::Admitted,
                    usage: ModelInvocationUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cache_creation_tokens: Some(0),
                        cache_read_tokens: Some(0),
                        reasoning_tokens: Some(0),
                        embedding_input_count: Some(0),
                        wall_time_ms: Some(1_000),
                        estimated_cost_usd: Some(0.01),
                        confidence: ModelUsageConfidence::Measured,
                    },
                    baseline_usage: ModelInvocationUsage::default(),
                    error_class: None,
                    cancellation_requested_at: None,
                    cancellation_reason: None,
                    cancellation_mechanism: None,
                    authorization_reason: Some("policy_session".to_string()),
                    policy_authorized: true,
                    escalation_source: None,
                    escalation_reason: None,
                    policy_snapshot: None,
                    policy_snapshot_status: "valid".to_string(),
                    policy_snapshot_error: None,
                    created_at: "2026-07-15T00:00:00Z".to_string(),
                    started_at: Some("2026-07-15T00:00:01Z".to_string()),
                    completed_at: None,
                },
                owner_summary: "session 00000001".to_string(),
                lineage_summary: "root".to_string(),
                scope_summary: "session:1".to_string(),
                denial_reason: None,
                stop_mechanism: "interrupt_session".to_string(),
                stop_target: Some(uuid::Uuid::from_u128(1).to_string()),
                cancellation_reason: None,
                budget: vec![ModelBudgetHeadroom {
                    scope_kind: BudgetScopeKind::Session,
                    scope_id: Some(uuid::Uuid::from_u128(1).to_string()),
                    purpose: Some(ModelInvocationPurpose::SessionLaunchFresh),
                    model_tier: Some(ModelTier::Premium),
                    effort: Some("medium".to_string()),
                    source: "policy:session/test".to_string(),
                    authorized: true,
                    policy_status: "configured".to_string(),
                    remaining_calls: Some(1),
                    remaining_active: Some(0),
                    remaining_total_tokens: Some(100),
                    remaining_input_tokens: Some(100),
                    remaining_output_tokens: Some(100),
                    remaining_embedding_inputs: None,
                    remaining_wall_time_ms: Some(1_000),
                }],
            }],
            recent_invocations: Vec::new(),
            recent_denials: Vec::new(),
            recent_budget_alerts: Vec::new(),
        });
        app.settings_state.selected_index = crate::model_control_stats::stats_rows(&app)
            .iter()
            .position(|row| {
                row.action
                    == Some(
                        crate::model_control_stats::StatsRowAction::CancelInvocation(
                            uuid::Uuid::from_u128(9),
                        ),
                    )
            })
            .unwrap();

        assert!(handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE)
        ));
        assert_eq!(
            app.pending_lc_actions.last(),
            Some(&LcAction::CancelModelInvocation(uuid::Uuid::from_u128(9)))
        );
    }

    fn test_app_for_classifier_row_at(socket_path: std::path::PathBuf) -> App {
        use crate::client::DaemonClient;

        crate::state::DevState::clear();
        crate::state::PersistedState::default().save();
        let mut app = App::new(DaemonClient::new(socket_path));
        app.daemon_features = crate::settings::DaemonFeatureEntry::defaults();
        for entry in app.daemon_features.iter_mut() {
            if entry.field == "stall_classifier_model" {
                entry.value = DaemonFeatureValue::Display("qwen2.5:7b".to_string());
            }
        }
        app.local_models = vec![
            ("qwen3:14b".to_string(), "qwen3:14b".to_string()),
            ("gemma4:26b".to_string(), "gemma4:26b".to_string()),
        ];
        app
    }

    fn test_app_for_classifier_row() -> App {
        test_app_for_classifier_row_at(std::path::PathBuf::from(
            "/tmp/test-settings-classifier-actor.sock",
        ))
    }

    async fn run_classifier_response_test(response: Option<serde_json::Value>) -> App {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp_dir =
            crate::test_support::socket_tempdir().expect("temporary classifier socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("classifier listener");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("classifier client");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines
                .next_line()
                .await
                .expect("classifier request read")
                .expect("classifier request line");
            let request: serde_json::Value =
                serde_json::from_str(&line).expect("classifier request JSON");
            assert_eq!(request["method"], "UpdateDaemonConfig");
            assert_eq!(request["params"]["field"], "stall_classifier_model");
            assert_eq!(request["params"]["value"], "qwen3:14b");
            if let Some(response) = response {
                let response = if response.get("jsonrpc").is_some() {
                    response
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"].clone(),
                        "result": response,
                    })
                };
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .expect("classifier response write");
            }
        });

        let mut app = test_app_for_classifier_row_at(socket_path);
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        open_classifier_dropdown(&mut app);
        assert!(
            handle_settings_key_event(
                &mut app,
                KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE)
            )
            .await
        );
        let entry = app
            .daemon_features
            .iter()
            .find(|entry| entry.field == "stall_classifier_model")
            .expect("classifier mirror while pending");
        assert!(matches!(
            &entry.value,
            DaemonFeatureValue::Display(value) if value == "qwen2.5:7b"
        ));
        assert!(app.settings_state.model_dropdown.open);
        assert!(app.classifier_config_pending.is_some());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            app.classifier_config_rx.recv(),
        )
        .await
        .expect("classifier result deadline")
        .expect("classifier result");
        assert!(app.apply_classifier_config_result(result));
        server.await.expect("classifier server");
        app
    }

    fn open_classifier_dropdown(app: &mut App) {
        app.settings_state.active_dropdown_item = Some(5);
        app.settings_state.model_dropdown = crate::types::ModelDropdownState::new(
            SessionProvider::Local,
            app.local_models.clone(),
            Some("qwen2.5:7b"),
        );
    }

    #[test]
    fn test_agent_actors_dropdown_config_classifier_row_is_local_provider() {
        let app = test_app_for_classifier_row();
        let (provider, custom_idx, models, current) = agent_actors_dropdown_config(&app, 5);
        assert_eq!(provider, SessionProvider::Local);
        assert_eq!(custom_idx, None);
        assert_eq!(models, app.local_models);
        assert_eq!(current, Some("qwen2.5:7b".to_string()));
    }

    #[tokio::test]
    async fn test_classifier_selection_ready_path_accepts_and_closes_dropdown() {
        let app = run_classifier_response_test(Some(serde_json::Value::Null)).await;

        let entry = app
            .daemon_features
            .iter()
            .find(|e| e.field == "stall_classifier_model")
            .expect("stall_classifier_model entry present");
        match &entry.value {
            DaemonFeatureValue::Display(s) => assert_eq!(s, "qwen3:14b"),
            other => panic!("expected Display, got {:?}", other),
        }
        assert!(!app.settings_state.model_dropdown.open);
        assert_eq!(app.settings_state.active_dropdown_item, None);
    }

    #[tokio::test]
    async fn classifier_rpc_error_and_transport_drop_restore_prior_choice() {
        for response in [
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32055, "message": "classifier rejected exactly"},
            })),
            None,
        ] {
            let app = run_classifier_response_test(response).await;
            let entry = app
                .daemon_features
                .iter()
                .find(|entry| entry.field == "stall_classifier_model")
                .expect("classifier mirror after rejection");
            assert!(matches!(
                &entry.value,
                DaemonFeatureValue::Display(value) if value == "qwen2.5:7b"
            ));
            assert_eq!(app.settings_state.active_dropdown_item, Some(5));
            assert!(app.settings_state.model_dropdown.open);
            assert_eq!(
                app.settings_state.model_dropdown.models
                    [app.settings_state.model_dropdown.selected_index]
                    .0,
                "qwen3:14b",
                "the rejected selection remains highlighted for exact retry"
            );
            assert!(app.notifications.iter().any(|notification| {
                notification.message.contains("Classifier update failed:")
            }));
        }
    }

    #[tokio::test]
    async fn test_classifier_selection_ready_to_pending_preserves_open_dropdown() {
        let mut app = test_app_for_classifier_row();
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        open_classifier_dropdown(&mut app);
        app.poll.authoritative_config_ready = false;
        assert!(
            handle_settings_key_event(
                &mut app,
                KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE)
            )
            .await
        );

        let entry = app
            .daemon_features
            .iter()
            .find(|entry| entry.field == "stall_classifier_model")
            .expect("classifier entry");
        assert!(matches!(
            &entry.value,
            DaemonFeatureValue::Display(value) if value == "qwen2.5:7b"
        ));
        assert_eq!(app.settings_state.active_dropdown_item, Some(5));
        assert!(app.settings_state.model_dropdown.open);
        assert!(app.pending_lc_actions.is_empty());
    }

    #[tokio::test]
    async fn test_classifier_selection_ready_to_error_preserves_open_dropdown() {
        let mut app = test_app_for_classifier_row();
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        open_classifier_dropdown(&mut app);
        app.mark_daemon_config_error("temporary daemon error".to_string());
        assert!(
            handle_settings_key_event(
                &mut app,
                KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE)
            )
            .await
        );

        let entry = app
            .daemon_features
            .iter()
            .find(|entry| entry.field == "stall_classifier_model")
            .expect("classifier entry");
        assert!(matches!(
            &entry.value,
            DaemonFeatureValue::Display(value) if value == "qwen2.5:7b"
        ));
        assert_eq!(app.settings_state.active_dropdown_item, Some(5));
        assert!(app.settings_state.model_dropdown.open);
        assert!(app.pending_lc_actions.is_empty());
    }

    #[test]
    fn usage_search_stop_targets_emergency_action_after_redesign() {
        assert_eq!(ui_row_for_spec_position(SettingsSection::Usage, 1), 6);
        assert!(search_row_matches(SettingsSection::Usage, 6, "stop"));
        let app = crate::model_control_stats::tests::named_work_app();
        assert_eq!(stats_row_action(&app, 6), Some(LcAction::EmergencyStopAll));
    }
    #[test]
    fn settings_tabs_focus_destination_and_restore_each_sections_row() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        *app.focused_pane_mut().unwrap() = Pane::Settings;
        app.settings_state.selected_index = 4;
        assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        assert_eq!(app.settings_state.section, SettingsSection::Screen);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        app.nav_down();
        assert_eq!(
            app.settings_state.selected_index, 1,
            "j moves inside destination, not rail"
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::BackTab)));
        assert_eq!(app.settings_state.section, SettingsSection::ThemeColors);
        assert_eq!(app.settings_state.selected_index, 4);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char(']'))));
        assert_eq!(app.settings_state.section, SettingsSection::Screen);
        assert_eq!(app.settings_state.selected_index, 1);
    }

    #[test]
    fn settings_shift_tab_and_brackets_focus_items_from_category_rail() {
        for event in [
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
            key(KeyCode::BackTab),
            key(KeyCode::Char('[')),
        ] {
            let mut app = crate::app::app_test_helpers::with_session_list(0);
            assert!(handle_settings_key(&mut app, event));
            assert_eq!(app.settings_state.section, SettingsSection::Screen);
            assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        }
    }

    #[test]
    fn settings_category_round_trip_restores_tab_and_row() {
        let settings = UserSettings::default();
        let mut state = SettingsState {
            section: SettingsSection::Screen,
            selected_index: 1,
            focus: SettingsFocus::Categories,
            ..Default::default()
        };
        nav_down(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::SessionList);
        state.select_section(SettingsSection::InputPrompts);
        state.selected_index = 2;
        nav_up(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::Screen);
        assert_eq!(state.selected_index, 1);
        nav_down(&mut state, &settings);
        assert_eq!(state.section, SettingsSection::InputPrompts);
        assert_eq!(state.selected_index, 2);
    }

    #[test]
    fn settings_restore_clamps_known_rows_and_waits_for_live_data() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::Screen;
        app.settings_state.selected_index = usize::MAX;
        reopen_settings(&mut app);
        assert_eq!(
            app.settings_state.selected_index,
            item_count(SettingsSection::Screen, &app.settings) - 1
        );
        app.settings_state.section = SettingsSection::Usage;
        app.settings_state.selected_index = 90;
        reopen_settings(&mut app);
        assert_eq!(
            app.settings_state.selected_index, 90,
            "loading rows cannot erase remembered cursor"
        );
        app.cached_usage_stats = Some(rsi_common::types::UsageStats::default());
        app.cached_model_control_status =
            Some(crate::model_control_stats::tests::fixture_control());
        let last = crate::model_control_stats::stats_row_count(&app) - 1;
        crate::ui::settings::record_rendered_layout(
            &mut app,
            ratatui::layout::Rect::new(0, 0, 100, 30),
        );
        assert_eq!(app.settings_state.selected_index, last);
    }

    // -- #2241: both-way stepping and stage-then-apply ------------------------

    /// An app showing the Settings pane on the daemon row `field` of `section`.
    fn settings_panel_on(section: SettingsSection, field: &str) -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        let focused = app.active_tab().focused_pane;
        let Some(pane) = app.active_tab_mut().layout.find_pane_mut(focused) else {
            panic!("focused pane exists");
        };
        *pane = Pane::Settings;
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        app.settings_state.section = section;
        app.settings_state.focus = SettingsFocus::Items;
        let Some(row) = daemon_feature_rows_for_section(&app, section)
            .iter()
            .position(|(_, vec_idx)| app.daemon_features[*vec_idx].field == field)
        else {
            panic!("{field} is a row of {section:?}");
        };
        app.settings_state.selected_index = row;
        app
    }

    fn live_choice(app: &App, field: &str) -> (usize, usize) {
        let Some(entry) = app
            .daemon_features
            .iter()
            .find(|entry| entry.field == field)
        else {
            panic!("{field} has a daemon_features entry");
        };
        match &entry.value {
            DaemonFeatureValue::Cycle { options, current } => (*current, options.len()),
            other => panic!("{field} is not a choice row: {other:?}"),
        }
    }

    fn press(app: &mut App, ch: char, times: usize) {
        for _ in 0..times {
            assert!(handle_settings_key(app, key(KeyCode::Char(ch))));
        }
    }

    #[test]
    fn the_codex_launch_switch_is_a_model_control_row_that_stages_off_8701() {
        let field = "provider_launch.codex";
        let mut app = settings_panel_on(SettingsSection::ModelControl, field);
        press(&mut app, ' ', 1);
        let staged = Some(crate::settings_staging::StagedValue::Bool(false));
        assert_eq!(app.settings_state.pending.daemon_staged(field), staged);
        let changes = app
            .settings_state
            .pending
            .daemon_changes(&app.daemon_features);
        assert_eq!(changes.len(), 1);
        assert_eq!(app.daemon_features[changes[0].0].field, field);
        press(&mut app, 'w', 1);
        assert_eq!(app.pending_lc_actions, vec![LcAction::ApplyPendingSettings]);
    }

    #[test]
    fn numeric_row_steps_down_and_clamps_at_min_and_max_without_wrapping() {
        let field = "sandbox_max_source_roots";
        let mut app = settings_panel_on(SettingsSection::SandboxStorage, field);
        let (live, len) = live_choice(&app, field);
        assert!(live > 0 && live + 1 < len, "the fixture row sits mid-range");

        press(&mut app, '-', 1);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Choice(live - 1)),
            "- steps a numeric row down"
        );
        press(&mut app, '-', len + 3);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Choice(0)),
            "the minimum holds; a numeric row never wraps to its maximum"
        );
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("already at its minimum")),
            "the operator is told the row is at its minimum"
        );
        press(&mut app, '+', len + 3);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Choice(len - 1)),
            "the maximum holds; it never wraps back to the first value"
        );
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("already at its maximum"))
        );
        assert_eq!(
            live_choice(&app, field).0,
            live,
            "the live row is untouched"
        );
    }

    #[test]
    fn enter_on_a_numeric_row_at_its_maximum_stays_there() {
        let field = "sandbox_max_source_roots";
        let mut app = settings_panel_on(SettingsSection::SandboxStorage, field);
        let (_, len) = live_choice(&app, field);
        if let Some(entry) = app
            .daemon_features
            .iter_mut()
            .find(|entry| entry.field == field)
            && let DaemonFeatureValue::Cycle { current, .. } = &mut entry.value
        {
            *current = len - 1;
        }
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            None,
            "Enter at the maximum is a no-op, not a wrap to 512"
        );
        assert_eq!(crate::settings_staging::pending_count(&app), 0);
    }

    #[test]
    fn enum_cycle_row_steps_backwards_and_wraps_and_stepping_home_clears_the_edit() {
        let field = "model_control_mode";
        let mut app = settings_panel_on(SettingsSection::ModelControl, field);
        let (live, len) = live_choice(&app, field);
        assert_eq!(live, 0);

        press(&mut app, '-', 1);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Choice(len - 1)),
            "- on the first option wraps to the last"
        );
        assert_eq!(crate::settings_staging::pending_count(&app), 1);
        press(&mut app, '+', 1);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            None,
            "+ from the last option wraps home and the edit disappears"
        );
        assert_eq!(crate::settings_staging::pending_count(&app), 0);
        assert!(app.pending_lc_actions.is_empty(), "stepping sends nothing");
    }

    #[test]
    fn switch_rows_take_enter_plus_and_minus() {
        let field = "retry_enabled";
        let mut app = settings_panel_on(SettingsSection::RetriesRecovery, field);
        press(&mut app, '+', 1);
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Bool(true))
        );
        assert!(handle_settings_key(&mut app, key(KeyCode::Enter)));
        assert_eq!(app.settings_state.pending.daemon_staged(field), None);
        assert!(handle_settings_key(&mut app, key(KeyCode::Char(' '))));
        assert_eq!(
            app.settings_state.pending.daemon_staged(field),
            Some(crate::settings_staging::StagedValue::Bool(true))
        );
        press(&mut app, '-', 1);
        assert_eq!(app.settings_state.pending.daemon_staged(field), None);
        assert!(
            app.pending_lc_actions.is_empty(),
            "no key reaches the daemon"
        );
    }

    #[test]
    fn keypresses_stage_without_queueing_any_daemon_action() {
        let field = "sandbox_max_source_roots";
        let mut app = settings_panel_on(SettingsSection::SandboxStorage, field);
        for code in [
            KeyCode::Enter,
            KeyCode::Char(' '),
            KeyCode::Char('-'),
            KeyCode::Char('+'),
            KeyCode::Char('-'),
        ] {
            assert!(handle_settings_key(&mut app, key(code)));
        }
        assert!(
            app.pending_lc_actions.is_empty(),
            "five keypresses queued {:?}",
            app.pending_lc_actions
        );
        assert_eq!(crate::settings_staging::pending_count(&app), 1);
    }

    #[test]
    fn apply_key_queues_one_apply_only_when_something_is_pending() {
        let field = "sandbox_max_source_roots";
        let mut app = settings_panel_on(SettingsSection::SandboxStorage, field);
        press(&mut app, 'w', 1);
        assert!(app.pending_lc_actions.is_empty());
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.contains("No pending settings changes"))
        );
        press(&mut app, '-', 2);
        press(&mut app, 'w', 1);
        assert_eq!(app.pending_lc_actions, vec![LcAction::ApplyPendingSettings]);
    }

    #[test]
    fn local_preferences_stage_and_do_not_change_until_applied() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::InputPrompts;
        app.settings_state.focus = SettingsFocus::Items;
        app.settings_state.selected_index = 0;
        let before = app.settings.submit_on_enter;

        press(&mut app, ' ', 1);
        assert_eq!(app.settings.submit_on_enter, before, "staged, not live");
        assert_eq!(crate::settings_staging::pending_count(&app), 1);
        let view = app
            .settings_state
            .pending
            .view_settings(&app.settings)
            .submit_on_enter;
        assert_eq!(view, !before, "the panel shows the staged value");

        press(&mut app, ' ', 1);
        assert_eq!(crate::settings_staging::pending_count(&app), 0);
    }

    #[test]
    fn local_numeric_preference_clamps_and_local_enum_wraps() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.focus = SettingsFocus::Items;
        app.settings.formulation_anim_ms = FORMULATION_ANIM_DURATIONS[0];
        app.settings_state.section = SettingsSection::Screen;
        app.settings_state.selected_index = 3; // Formulation speed
        press(&mut app, '-', 3);
        assert_eq!(
            crate::settings_staging::pending_count(&app),
            0,
            "the shortest duration is the minimum; stepping down stays there"
        );
        press(&mut app, '+', 1);
        let view = app.settings_state.pending.view_settings(&app.settings);
        assert_eq!(view.formulation_anim_ms, FORMULATION_ANIM_DURATIONS[1]);
        drop(view);

        app.settings_state.selected_index = 4; // Activity indicator
        press(&mut app, '-', 1);
        let view = app.settings_state.pending.view_settings(&app.settings);
        assert_eq!(
            view.activity_indicator_style,
            crate::settings_staging::ACTIVITY_STYLES
                [crate::settings_staging::ACTIVITY_STYLES.len() - 1],
            "an enum row steps backwards from the first style and wraps"
        );
    }

    #[test]
    fn escape_discards_pending_edits_and_leaves_live_state_alone() {
        let field = "sandbox_max_source_roots";
        let mut app = settings_panel_on(SettingsSection::SandboxStorage, field);
        let (live, _) = live_choice(&app, field);
        press(&mut app, '-', 2);
        assert_eq!(crate::settings_staging::pending_count(&app), 1);

        assert!(handle_settings_key(&mut app, key(KeyCode::Esc)));
        assert_eq!(crate::settings_staging::pending_count(&app), 0);
        assert!(app.settings_state.pending.is_empty());
        assert_eq!(live_choice(&app, field).0, live);
        assert!(
            app.notifications
                .iter()
                .any(|n| n.message.starts_with("Discarded 1 pending settings change")),
            "the discard is announced"
        );
        assert!(app.pending_lc_actions.is_empty());
    }

    #[test]
    fn pending_edits_survive_section_tabs_and_count_every_row() {
        let mut app =
            settings_panel_on(SettingsSection::SandboxStorage, "sandbox_max_source_roots");
        press(&mut app, '-', 1);
        assert!(handle_settings_key(&mut app, key(KeyCode::Tab)));
        app.settings_state.section = SettingsSection::InputPrompts;
        app.settings_state.selected_index = 0;
        press(&mut app, ' ', 1);
        assert_eq!(
            crate::settings_staging::pending_count(&app),
            2,
            "a daemon row and a local preference are both pending"
        );
    }

    #[test]
    fn a_daemon_with_no_list_hides_no_settings_tab() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/tabs-absent.sock");
        crate::served_methods::forget_served_methods(&socket);
        assert!(hidden_sections(&socket).is_empty());
    }

    #[test]
    fn a_daemon_that_lists_none_of_the_later_methods_hides_their_five_tabs() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/tabs-missing.sock");
        crate::served_methods::record_served_methods(
            &socket,
            Some(["ListSessions".to_string()].into_iter().collect()),
        );
        let hidden = hidden_sections(&socket);
        crate::served_methods::forget_served_methods(&socket);
        assert_eq!(
            hidden,
            vec![
                SettingsSection::ApiProviders,
                SettingsSection::ProviderKeys,
                SettingsSection::ClaudeHooks,
                SettingsSection::ClaudeSkills,
                SettingsSection::McpServers,
            ]
        );
    }

    #[test]
    fn a_tab_whose_read_methods_are_listed_is_shown_and_search_skips_the_hidden_ones() {
        let socket = std::path::PathBuf::from("/nonexistent/hiding-rule/tabs-listed.sock");
        crate::served_methods::record_served_methods(
            &socket,
            Some(
                ["ListMcpServers", "ListProjectMcpServers"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
        );
        let hidden = hidden_sections(&socket);
        crate::served_methods::forget_served_methods(&socket);
        assert!(!hidden.contains(&SettingsSection::McpServers));
        assert!(hidden.contains(&SettingsSection::ApiProviders));
        let everywhere = search_candidates("openai endpoint", &[]);
        assert!(
            everywhere
                .iter()
                .any(|(_, _, section)| *section == SettingsSection::ApiProviders),
            "the API Providers rows match without a mask"
        );
        assert!(
            search_candidates("openai endpoint", &hidden)
                .iter()
                .all(|(_, _, section)| !hidden.contains(section)),
            "a hidden tab is no search match"
        );
    }
}
